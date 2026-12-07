use super::{fixture, *};
use crate::{SubtitleFormat, network::MediaNetworkConfig};
use std::{collections::HashMap, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const EXPECTED: &str = "WEBVTT\n\n00:00:00.200 --> 00:00:01.200\n中文字幕第一句\n\n00:00:01.500 --> 00:00:02.800\n中文字幕第二句\n\n";

/// Serves fixed files from loopback; unknown paths return 404.
async fn origin(files: Vec<(&'static str, Vec<u8>)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let files: Arc<HashMap<String, Vec<u8>>> =
        Arc::new(files.into_iter().map(|(path, body)| (format!("/{path}"), body)).collect());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let files = files.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    request.push(byte[0]);
                }
                let request = String::from_utf8(request).unwrap();
                let path = request.split(' ').nth(1).unwrap().split('?').next().unwrap();
                let (status, body) = match files.get(path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", Vec::new()),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    base
}
fn transport() -> NetworkTransport {
    NetworkTransport::new(&MediaNetworkConfig { request_retries: 0, ..Default::default() }, Duration::from_secs(5))
        .unwrap()
}
fn track(format: SubtitleFormat, locator: SubtitleLocator) -> SubtitleTrack {
    SubtitleTrack { id: "selected".into(), name: "Chinese".into(), language: None, codecs: None, format, group: None, locator }
}
async fn convert(
    config: &SubtitleConfig,
    track: &SubtitleTrack,
    source: &str,
    video: &str,
) -> Result<Converted, MediaError> {
    convert_importing(config, track, source, video, &Default::default()).await
}
async fn convert_importing(
    config: &SubtitleConfig,
    track: &SubtitleTrack,
    source: &str,
    video: &str,
    imports: &crate::manifest::Variables,
) -> Result<Converted, MediaError> {
    collect(
        &transport(),
        &HeaderMap::new(),
        &MediaSessionAuth::default(),
        config,
        track,
        source,
        video,
        imports,
        None,
        &CancellationToken::new(),
    )
    .await
}
/// Adds a single edit starting at `media_time` to the track of an initialization segment.
fn with_edit(mut init: Vec<u8>, media_time: u32) -> Vec<u8> {
    let position = |tag: &[u8; 4]| init.windows(4).position(|window| window == tag).unwrap() - 4;
    let (moov, trak) = (position(b"moov"), position(b"trak"));
    let size = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    elst.extend_from_slice(&media_time.to_be_bytes());
    elst.extend_from_slice(&[0, 1, 0, 0]);
    let mut edts = ((elst.len() + 16) as u32).to_be_bytes().to_vec();
    edts.extend_from_slice(b"edts");
    edts.extend_from_slice(&((elst.len() + 8) as u32).to_be_bytes());
    edts.extend_from_slice(b"elst");
    edts.extend(elst);
    for at in [moov, trak] {
        let grown = size(&init, at) + edts.len() as u32;
        init[at..at + 4].copy_from_slice(&grown.to_be_bytes());
    }
    let end = trak + size(&init, trak) as usize - edts.len();
    init.splice(end..end, edts);
    init
}
/// An MPEG-TS packet starting a PES of `stream` (0xe0 video, 0xc0 audio) at `pts` (90 kHz).
pub(super) fn ts_pes(stream: u8, pts: u64) -> Vec<u8> {
    let mut packet = vec![
        0x47, 0x41, 0x00, 0x10, 0, 0, 1, stream, 0, 0, 0x80, 0x80, 5,
        0x21 | (((pts >> 30) & 7) as u8) << 1,
        (pts >> 22) as u8,
        1 | (((pts >> 15) & 0x7f) as u8) << 1,
        (pts >> 7) as u8,
        1 | ((pts & 0x7f) as u8) << 1,
    ];
    packet.resize(188, 0xff);
    packet
}
/// A null MPEG-TS packet.
pub(super) fn ts_null() -> Vec<u8> {
    let mut packet = vec![0x47, 0x1f, 0xff, 0x10];
    packet.resize(188, 0xff);
    packet
}
/// Two cues in `wvtt` samples, split over two segments that start at `origin`.
fn boxed_cues(origin: u64) -> [Vec<u8>; 2] {
    [
        fixture::fragment(
            origin,
            &[(200, fixture::vtt_gap()), (1000, fixture::vtt_cue("中文字幕第一句")), (300, fixture::vtt_gap())],
        ),
        fixture::fragment(origin + 1500, &[(1300, fixture::vtt_cue("中文字幕第二句")), (200, fixture::vtt_gap())]),
    ]
}

#[tokio::test]
async fn dash_ttml_documents_stpp_samples_and_boxed_webvtt_become_one_webvtt_document() {
    let [boxed_first, boxed_second] = boxed_cues(10_000);
    let mpd = concat!(
        "<MPD mediaPresentationDuration=\"PT3S\" type=\"static\"><Period>",
        "<AdaptationSet mimeType=\"application/ttml+xml\"><Representation id=\"sidecar\"><BaseURL>zho.ttml</BaseURL></Representation></AdaptationSet>",
        "<AdaptationSet mimeType=\"application/mp4\" codecs=\"stpp\"><Representation id=\"stpp\" bandwidth=\"400\">",
        "<SegmentTemplate timescale=\"1000\" duration=\"1500\" startNumber=\"1\" initialization=\"$RepresentationID$-init.mp4\" media=\"$RepresentationID$-$Number%02d$.m4s\"/>",
        "</Representation></AdaptationSet>",
        "<AdaptationSet mimeType=\"application/mp4\" codecs=\"wvtt\"><Representation id=\"wvtt\">",
        "<SegmentList timescale=\"1000\" presentationTimeOffset=\"10000\"><Initialization sourceURL=\"wvtt-init.mp4\"/>",
        "<SegmentURL media=\"wvtt-1.m4s\"/><SegmentURL media=\"wvtt-2.m4s\"/></SegmentList>",
        "</Representation></AdaptationSet>",
        "</Period></MPD>"
    );
    let cues = [("00:00:00.200", "00:00:01.200", "中文字幕第一句"), ("00:00:01.500", "00:00:02.800", "中文字幕第二句")];
    let base = origin(vec![
        ("stream.mpd", mpd.into()),
        ("zho.ttml", fixture::ttml("zh-Hans", &cues).into_bytes()),
        ("stpp-init.mp4", fixture::init(b"stpp", 1000, "zho")),
        ("stpp-01.m4s", fixture::fragment(0, &[(1500, fixture::ttml("zh", &cues[..1]).into_bytes())])),
        ("stpp-02.m4s", fixture::fragment(1500, &[(1500, fixture::ttml("zh", &cues[1..]).into_bytes())])),
        ("wvtt-init.mp4", fixture::init(b"wvtt", 1000, "zho")),
        ("wvtt-1.m4s", boxed_first),
        ("wvtt-2.m4s", boxed_second),
    ])
    .await;
    let source = format!("{base}/stream.mpd?token=private");
    for (id, format, language) in [
        ("sidecar", SubtitleFormat::Ttml, "zh-Hans"),
        ("stpp", SubtitleFormat::Ttml, "zho"),
        ("wvtt", SubtitleFormat::Mp4WebVtt, "zho"),
    ] {
        let converted = convert(&Default::default(), &track(format, SubtitleLocator::Dash(id.into())), &source, &source)
            .await
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        assert_eq!(converted.text, EXPECTED, "{id}");
        assert_eq!(converted.language.as_deref(), Some(language), "{id}");
        assert!(!converted.text.contains("127.0.0.1") && !converted.text.contains("private"));
    }
    let selected = track(SubtitleFormat::Ttml, SubtitleLocator::Dash("sidecar".into()));
    let disabled = SubtitleConfig { convert_text: false, ..Default::default() };
    assert!(matches!(convert(&disabled, &selected, &source, &source).await, Err(MediaError::UnsupportedSubtitle)));
    let one_cue = SubtitleConfig { max_cues: 1, ..Default::default() };
    assert!(matches!(convert(&one_cue, &selected, &source, &source).await, Err(MediaError::SubtitleLimit)));
    let missing = track(SubtitleFormat::Ttml, SubtitleLocator::Dash("removed".into()));
    assert!(matches!(
        convert(&Default::default(), &missing, &source, &source).await,
        Err(MediaError::InvalidSelection)
    ));
}

#[tokio::test]
async fn ttml_text_is_escaped_and_cannot_break_out_of_its_cue() {
    let cues = [("0.5s", "2s", "A &amp; B &lt;i&gt;<br/><br/>x --&gt; y")];
    let mpd = "<MPD mediaPresentationDuration=\"PT3S\"><Period><AdaptationSet mimeType=\"application/ttml+xml\"><Representation id=\"t\"><BaseURL>t.ttml</BaseURL></Representation></AdaptationSet></Period></MPD>";
    let base = origin(vec![("stream.mpd", mpd.into()), ("t.ttml", fixture::ttml("en", &cues).into_bytes())]).await;
    let source = format!("{base}/stream.mpd");
    let selected = track(SubtitleFormat::Ttml, SubtitleLocator::Dash("t".into()));
    let converted = convert(&Default::default(), &selected, &source, &source).await.unwrap();
    assert_eq!(converted.text, "WEBVTT\n\n00:00:00.500 --> 00:00:02.000\nA &amp; B &lt;i&gt;\nx --&gt; y\n\n");
}

#[tokio::test]
async fn hls_boxed_webvtt_is_rebased_to_the_video_start_and_split_cues_are_joined() {
    let [first, second] = boxed_cues(10_000);
    let playlist = |init: &str, segments: &[&str], ended: bool| {
        let mut text = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{init}\"\n");
        for segment in segments {
            text.push_str(&format!("#EXTINF:1.5,\n{segment}\n"));
        }
        if ended {
            text.push_str("#EXT-X-ENDLIST\n");
        }
        text.into_bytes()
    };
    let base = origin(vec![
        ("video.m3u8", playlist("video-init.mp4", &["video-1.m4s"], true)),
        ("video-init.mp4", fixture::init(b"avc1", 1000, "und")),
        ("video-1.m4s", fixture::fragment(10_000, &[(1500, vec![0; 4])])),
        ("subs.m3u8", playlist("subs-init.mp4", &["subs-1.m4s", "subs-2.m4s"], true)),
        ("subs-init.mp4", fixture::init(b"wvtt", 1000, "zho")),
        ("subs-1.m4s", first),
        ("subs-2.m4s", second),
        ("split.m3u8", playlist("subs-init.mp4", &["split-1.m4s", "split-2.m4s"], true)),
        ("split-1.m4s", fixture::fragment(10_000, &[(1000, fixture::vtt_gap()), (500, fixture::vtt_cue("across"))])),
        ("split-2.m4s", fixture::fragment(11_500, &[(700, fixture::vtt_cue("across")), (800, fixture::vtt_gap())])),
        ("live.m3u8", playlist("subs-init.mp4", &["subs-1.m4s"], false)),
        ("live-video.m3u8", playlist("video-init.mp4", &["video-1.m4s"], false)),
        // Reordering latency: the first frame is stored at 10.5 s and an edit
        // presents it at 10 s, which is where FFmpeg starts the output.
        ("edited.m3u8", playlist("edited-init.mp4", &["edited-1.m4s"], true)),
        ("edited-init.mp4", with_edit(fixture::init(b"avc1", 1000, "und"), 500)),
        ("edited-1.m4s", fixture::fragment(10_500, &[(1500, vec![0; 4])])),
    ])
    .await;
    let hls = |name: &str| {
        track(
            SubtitleFormat::Mp4WebVtt,
            SubtitleLocator::Hls {
                master: format!("{base}/master.m3u8"),
                name: "Chinese".into(),
                uri: format!("{base}/{name}"),
            },
        )
    };
    let video = format!("{base}/video.m3u8");
    let converted = convert(&Default::default(), &hls("subs.m3u8"), &video, &video).await.unwrap();
    assert_eq!(converted.text, EXPECTED);
    assert_eq!(converted.language.as_deref(), Some("zho"));
    let edited = format!("{base}/edited.m3u8");
    assert_eq!(convert(&Default::default(), &hls("subs.m3u8"), &edited, &edited).await.unwrap().text, EXPECTED);
    let joined = convert(&Default::default(), &hls("split.m3u8"), &video, &video).await.unwrap();
    assert_eq!(joined.text, "WEBVTT\n\n00:00:01.000 --> 00:00:02.200\nacross\n\n");
    // An open playlist has no fixed first segment to measure cue times from.
    for (subtitles, video) in [("live.m3u8", "video.m3u8"), ("subs.m3u8", "live-video.m3u8")] {
        let video = format!("{base}/{video}");
        assert!(matches!(
            convert(&Default::default(), &hls(subtitles), &video, &video).await,
            Err(MediaError::LiveSubtitlesUnsupported)
        ));
    }
}

#[tokio::test]
async fn video_segments_that_fix_the_time_origin_are_not_held_to_the_subtitle_limits() {
    let [first, second] = boxed_cues(10_000);
    let mut ts = ts_pes(0xe0, 900_000);
    ts.extend((0..400).flat_map(|_| ts_null()));
    let base = origin(vec![
        (
            "fmp4.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"video-init.mp4\"\n#EXTINF:1.5,\nvideo-1.m4s\n#EXT-X-ENDLIST\n".to_vec(),
        ),
        ("video-init.mp4", fixture::init(b"avc1", 1000, "und")),
        ("video-1.m4s", fixture::fragment(10_000, &[(1500, vec![0; 64 * 1024])])),
        ("ts.m3u8", b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1.5,\nvideo-1.ts\n#EXT-X-ENDLIST\n".to_vec()),
        ("video-1.ts", ts),
        (
            "subs.m3u8",
            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"subs-init.mp4\"\n#EXTINF:1.5,\nsubs-1.m4s\n#EXTINF:1.5,\nsubs-2.m4s\n#EXT-X-ENDLIST\n".to_vec(),
        ),
        ("subs-init.mp4", fixture::init(b"wvtt", 1000, "zho")),
        ("subs-1.m4s", first),
        ("subs-2.m4s", second),
    ])
    .await;
    let track = track(
        SubtitleFormat::Mp4WebVtt,
        SubtitleLocator::Hls { master: format!("{base}/master.m3u8"), name: "Chinese".into(), uri: format!("{base}/subs.m3u8") },
    );
    // Each video segment alone exceeds both limits; the subtitle resources fit.
    let config = SubtitleConfig { max_resource_bytes: 1024, max_total_bytes: 8 * 1024, ..Default::default() };
    for video in ["fmp4.m3u8", "ts.m3u8"] {
        let video = format!("{base}/{video}");
        let converted = convert(&config, &track, &video, &video).await.unwrap_or_else(|error| panic!("{video}: {error}"));
        assert_eq!(converted.text, EXPECTED, "{video}");
    }
}

#[tokio::test]
async fn hls_variables_are_substituted_in_the_video_and_subtitle_playlists() {
    let [first, second] = boxed_cues(10_000);
    let base = origin(vec![
        (
            "video.m3u8",
            concat!(
                "#EXTM3U\n#EXT-X-VERSION:11\n#EXT-X-TARGETDURATION:2\n#EXT-X-DEFINE:IMPORT=\"video\"\n",
                "#EXT-X-MAP:URI=\"{$video}-init.mp4\"\n#EXTINF:1.5,\n{$video}-1.m4s\n#EXT-X-ENDLIST\n"
            )
            .into(),
        ),
        ("video-init.mp4", fixture::init(b"avc1", 1000, "und")),
        ("video-1.m4s", fixture::fragment(10_000, &[(1500, vec![0; 4])])),
        (
            "subs.m3u8",
            concat!(
                "#EXTM3U\n#EXT-X-VERSION:11\n#EXT-X-TARGETDURATION:2\n#EXT-X-DEFINE:IMPORT=\"subs\"\n",
                "#EXT-X-DEFINE:QUERYPARAM=\"token\"\n#EXT-X-MAP:URI=\"{$subs}-init.mp4?token={$token}\"\n",
                "#EXTINF:1.5,\n{$subs}-1.m4s?token={$token}\n#EXTINF:1.5,\n{$subs}-2.m4s?token={$token}\n#EXT-X-ENDLIST\n"
            )
            .into(),
        ),
        ("subs-init.mp4", fixture::init(b"wvtt", 1000, "zho")),
        ("subs-1.m4s", first),
        ("subs-2.m4s", second),
    ])
    .await;
    let track = track(
        SubtitleFormat::Mp4WebVtt,
        SubtitleLocator::Hls {
            master: format!("{base}/master.m3u8"),
            name: "Chinese".into(),
            uri: format!("{base}/subs.m3u8?token=private"),
        },
    );
    let video = format!("{base}/video.m3u8");
    let imports = crate::manifest::Variables::from([("video".into(), "video".into()), ("subs".into(), "subs".into())]);
    let converted = convert_importing(&Default::default(), &track, &video, &video, &imports).await.unwrap();
    assert_eq!(converted.text, EXPECTED);
    // IMPORT needs the multivariant playlist's definition.
    assert!(matches!(
        convert(&Default::default(), &track, &video, &video).await,
        Err(MediaError::InvalidManifest)
    ));
}

#[tokio::test]
async fn gateway_serves_the_converted_document_from_memory_under_a_capability_url() {
    let base = origin(vec![(
        "vod.m3u8",
        b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nmedia.ts\n#EXT-X-ENDLIST\n".to_vec(),
    )])
    .await;
    let mut inputs = vec![format!("{base}/vod.m3u8")];
    let mut gateway = crate::gateway::Gateway::start(
        transport(),
        Arc::new(crate::MediaConfig::default()),
        HeaderMap::new(),
        MediaSessionAuth::default(),
        &mut inputs,
        Default::default(),
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let url = gateway.serve_text(EXPECTED.into());
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/asset.vtt") && url != inputs[0]);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for _ in 0..2 {
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/vtt");
        assert_eq!(response.text().await.unwrap(), EXPECTED);
    }
    assert_eq!(client.get(url.replace("asset.vtt", "other.vtt")).send().await.unwrap().status(), 404);
    assert!(!gateway.failed());
    gateway.shutdown().await;
}
