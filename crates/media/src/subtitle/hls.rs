use super::{Cue, Fetcher, bmff, ttml};
use crate::{MediaError, manifest, network_url};
use url::Url;

#[derive(Clone)]
struct Segment { url: Url, range: Option<(u64, u64)> }
struct Playlist { segments: Vec<Segment>, init: Option<Segment>, ended: bool }
fn resolve(base: &Url, value: &str) -> Result<Url, MediaError> { network_url(base.join(value).map_err(|_| MediaError::InvalidUrl)?.as_str()) }
fn byte_range(raw: &str, previous: u64) -> Result<(u64, u64), MediaError> {
    let (count, offset) = raw.split_once('@').unwrap_or((raw, ""));
    let count: u64 = count.parse().map_err(|_| MediaError::InvalidSubtitle)?;
    let offset = if offset.is_empty() { previous } else { offset.parse().map_err(|_| MediaError::InvalidSubtitle)? };
    if count == 0 { return Err(MediaError::InvalidSubtitle); }
    Ok((offset, offset.checked_add(count - 1).ok_or(MediaError::SubtitleLimit)?))
}
/// Parses a media playlist after EXT-X-DEFINE substitution: `imports` are the
/// multivariant playlist's variables and QUERYPARAM reads `base`.
fn playlist(text: &str, base: &Url, imports: &manifest::Variables, limit: usize) -> Result<Playlist, MediaError> {
    let (text, _) = manifest::substitute_variables(text, base, imports, limit)?;
    let text = text.as_str();
    manifest::parse_hls(text, base)?;
    let mut segments = vec![];
    let mut init = None;
    let mut range = None;
    let mut previous_end = 0;
    let mut previous_url: Option<Url> = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-DISCONTINUITY") || line.starts_with("#EXT-X-STREAM-INF:") { return Err(MediaError::UnsupportedSubtitle); }
        if let Some(raw) = line.strip_prefix("#EXT-X-BYTERANGE:") { range = Some((byte_range(raw, previous_end)?, !raw.contains('@'))); }
        if let Some(raw) = line.strip_prefix("#EXT-X-MAP:") {
            if init.is_some() { return Err(MediaError::UnsupportedSubtitle); }
            let attrs = manifest::attributes(raw)?;
            let value = |name| attrs.iter().find(|(key, _)| *key == name).map(|(_, value)| *value);
            init = Some(Segment { url: resolve(base, value("URI").ok_or(MediaError::InvalidSubtitle)?)?, range: value("BYTERANGE").map(|raw| byte_range(raw, 0)).transpose()? });
        }
        if !line.is_empty() && !line.starts_with('#') {
            let url = resolve(base, line)?;
            if range.is_some_and(|(_, implicit)| implicit && previous_url.as_ref() != Some(&url)) { return Err(MediaError::InvalidSubtitle); }
            let range = range.take().map(|(range, _)| range);
            previous_end = range.map_or(0, |(_, end)| end + 1);
            previous_url = Some(url.clone());
            segments.push(Segment { url, range });
        }
    }
    Ok(Playlist { segments, init, ended: text.lines().any(|line| line.trim() == "#EXT-X-ENDLIST") })
}
/// One MPEG-TS packet: the video PES timestamp, or `None` after noting an audio one.
fn ts_packet(packet: &[u8; 188], audio: &mut Option<f64>) -> Result<Option<f64>, MediaError> {
    if packet[0] != 0x47 || packet[1] & 0x40 == 0 || packet[3] & 0x10 == 0 { return Ok(None); }
    let start = if packet[3] & 0x20 != 0 { 5 + packet[4] as usize } else { 4 };
    let Some(data) = packet.get(start..) else { return Err(MediaError::InvalidSubtitle); };
    if data.len() < 14 || data[..3] != [0, 0, 1] || data[7] & 0x80 == 0 { return Ok(None); }
    let pts = &data[9..14];
    if pts[0] & 1 == 0 || pts[2] & 1 == 0 || pts[4] & 1 == 0 { return Err(MediaError::InvalidSubtitle); }
    let timestamp = (u64::from((pts[0] >> 1) & 7) << 30) | (u64::from(pts[1]) << 22) | (u64::from(pts[2] >> 1) << 15) | (u64::from(pts[3]) << 7) | u64::from(pts[4] >> 1);
    if (0xe0..=0xef).contains(&data[3]) { return Ok(Some(timestamp as f64 / 90_000.0)); }
    if (0xc0..=0xdf).contains(&data[3]) { *audio = Some(timestamp as f64 / 90_000.0); }
    Ok(None)
}
/// Reads an MPEG-TS segment packet by packet as it arrives: the first video
/// timestamp ends the read, otherwise the audio one is used at the end.
#[derive(Default)]
struct TsScan { pending: Vec<u8>, synced: bool, audio: Option<f64> }
impl TsScan {
    fn feed(&mut self, chunk: &[u8]) -> Result<Option<f64>, MediaError> {
        self.pending.extend_from_slice(chunk);
        if !self.synced {
            // Two packets are enough to find the sync byte.
            if self.pending.len() < 2 * 188 { return Ok(None); }
            self.sync()?;
        }
        self.packets()
    }
    fn sync(&mut self) -> Result<(), MediaError> {
        let bytes = &self.pending;
        let offset = (0..188.min(bytes.len())).find(|offset| bytes[*offset] == 0x47 && bytes.get(offset + 188).is_some_and(|byte| *byte == 0x47)).ok_or(MediaError::UnsupportedSubtitle)?;
        self.pending.drain(..offset);
        self.synced = true;
        Ok(())
    }
    fn packets(&mut self) -> Result<Option<f64>, MediaError> {
        let whole = self.pending.len() / 188 * 188;
        for packet in self.pending[..whole].as_chunks::<188>().0 {
            if let Some(video) = ts_packet(packet, &mut self.audio)? { return Ok(Some(video)); }
        }
        self.pending.drain(..whole);
        Ok(None)
    }
    fn finish(mut self) -> Result<f64, MediaError> {
        if !self.synced {
            self.sync()?;
            if let Some(video) = self.packets()? { return Ok(video); }
        }
        self.audio.ok_or(MediaError::UnsupportedSubtitle)
    }
}
/// Keeps the `moof` boxes of an fMP4 segment as it arrives and skips the media
/// data and every other box, so only fragment headers are held in memory.
struct Mp4Scan { limit: usize, header: Vec<u8>, state: Mp4State, moofs: Vec<u8> }
enum Mp4State { Header, Keep(usize), Skip(u64), Rest }
impl Mp4Scan {
    fn new(limit: usize) -> Self { Self { limit, header: vec![], state: Mp4State::Header, moofs: vec![] } }
    fn header_len(&self) -> usize { if self.header.len() >= 4 && self.header[..4] == [0, 0, 0, 1] { 16 } else { 8 } }
    fn feed(&mut self, mut chunk: &[u8]) -> Result<(), MediaError> {
        while !chunk.is_empty() {
            match &mut self.state {
                Mp4State::Rest => return Ok(()),
                Mp4State::Skip(remaining) => {
                    let count = (*remaining).min(chunk.len() as u64);
                    *remaining -= count;
                    chunk = &chunk[count as usize..];
                    if *remaining == 0 { self.state = Mp4State::Header; }
                }
                Mp4State::Keep(remaining) => {
                    let count = (*remaining).min(chunk.len());
                    self.moofs.extend_from_slice(&chunk[..count]);
                    *remaining -= count;
                    chunk = &chunk[count..];
                    if *remaining == 0 { self.state = Mp4State::Header; }
                }
                Mp4State::Header => {
                    let count = (self.header_len() - self.header.len()).min(chunk.len());
                    self.header.extend_from_slice(&chunk[..count]);
                    chunk = &chunk[count..];
                    if self.header.len() == self.header_len() { self.start_box()?; }
                }
            }
        }
        Ok(())
    }
    fn start_box(&mut self) -> Result<(), MediaError> {
        let header = std::mem::take(&mut self.header);
        let size = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
            0 => None,
            1 => Some(u64::from_be_bytes(header[8..16].try_into().unwrap())),
            size => Some(u64::from(size)),
        };
        let body = size.map(|size| size.checked_sub(header.len() as u64).ok_or(MediaError::InvalidSubtitle)).transpose()?;
        self.state = if header[4..8] == *b"moof" {
            let body = usize::try_from(body.ok_or(MediaError::InvalidSubtitle)?).map_err(|_| MediaError::SubtitleLimit)?;
            if self.moofs.len().saturating_add(header.len()).saturating_add(body) > self.limit { return Err(MediaError::SubtitleLimit); }
            self.moofs.extend_from_slice(&header);
            if body == 0 { Mp4State::Header } else { Mp4State::Keep(body) }
        } else {
            match body { None => Mp4State::Rest, Some(0) => Mp4State::Header, Some(body) => Mp4State::Skip(body) }
        };
        Ok(())
    }
    fn finish(self) -> Result<Vec<u8>, MediaError> {
        // A segment that ends inside a box is truncated.
        if !self.header.is_empty() || matches!(self.state, Mp4State::Keep(_) | Mp4State::Skip(_)) { return Err(MediaError::InvalidSubtitle); }
        Ok(self.moofs)
    }
}
/// First presentation time of the selected video playlist: FFmpeg rebases that
/// input to zero, so cue times are made relative to it.
pub(super) async fn anchor(fetcher: &mut Fetcher<'_>, video: &str, imports: &manifest::Variables) -> Result<f64, MediaError> {
    let (bytes, base) = fetcher.get(network_url(video)?, None).await?;
    let list = playlist(std::str::from_utf8(&bytes).map_err(|_| MediaError::InvalidSubtitle)?, &base, imports, fetcher.config.max_resource_bytes)?;
    // Without an end the first listed segment is not where recording starts.
    if !list.ended { return Err(MediaError::LiveSubtitlesUnsupported); }
    let Playlist { segments, init, .. } = list;
    let first = segments.into_iter().next().ok_or(MediaError::InvalidSubtitle)?;
    // The first video segment is scanned, not buffered: an HD segment is far
    // larger than the subtitle resource limit.
    if let Some(init) = init {
        let (init, _) = fetcher.get(init.url, init.range).await?;
        let mut scan = Mp4Scan::new(fetcher.config.max_resource_bytes);
        fetcher.scan(first.url, first.range, |chunk| scan.feed(chunk).map(|()| false)).await?;
        bmff::media_timestamp(&init, &scan.finish()?)
    } else {
        let mut scan = TsScan::default();
        let mut video = None;
        fetcher.scan(first.url, first.range, |chunk| { video = scan.feed(chunk)?; Ok(video.is_some()) }).await?;
        match video { Some(video) => Ok(video), None => scan.finish() }
    }
}
fn timestamp(raw: &str) -> Result<f64, MediaError> {
    let fields = raw.split(':').collect::<Vec<_>>();
    if !(2..=3).contains(&fields.len()) { return Err(MediaError::InvalidSubtitle); }
    let mut seconds = 0.0;
    for (index, raw) in fields.iter().enumerate() {
        let value: f64 = raw.parse().map_err(|_| MediaError::InvalidSubtitle)?;
        if !value.is_finite() || value < 0.0 || (index > 0 && value >= 60.0) { return Err(MediaError::InvalidSubtitle); }
        seconds = seconds * 60.0 + value;
    }
    Ok(seconds)
}
fn webvtt(bytes: &[u8], anchor: f64) -> Result<Vec<Cue>, MediaError> {
    let text = std::str::from_utf8(bytes).map_err(|_| MediaError::InvalidSubtitle)?.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    if !text.starts_with("WEBVTT") { return Err(MediaError::InvalidSubtitle); }
    let mut shift = -anchor;
    for line in text.lines().take_while(|line| !line.is_empty()) {
        if let Some(map) = line.strip_prefix("X-TIMESTAMP-MAP=") {
            let values = map.split(',').filter_map(|field| field.split_once(':')).collect::<Vec<_>>();
            let local = values.iter().find(|(key, _)| *key == "LOCAL").map(|(_, value)| *value).ok_or(MediaError::InvalidSubtitle)?;
            let mpeg: u64 = values.iter().find(|(key, _)| *key == "MPEGTS").map(|(_, value)| *value).ok_or(MediaError::InvalidSubtitle)?.parse().map_err(|_| MediaError::InvalidSubtitle)?;
            if mpeg >= 1u64 << 33 { return Err(MediaError::InvalidSubtitle); }
            let seconds = mpeg as f64 / 90_000.0;
            let wrap = (1u64 << 33) as f64 / 90_000.0;
            shift += seconds + ((anchor - seconds) / wrap).round() * wrap - timestamp(local)?;
        }
    }
    let mut cues = vec![];
    for block in text.split("\n\n").skip(1) {
        if block.starts_with("NOTE") || block.starts_with("STYLE") || block.starts_with("REGION") { continue; }
        let lines = block.lines().collect::<Vec<_>>();
        let Some((index, times)) = lines.iter().enumerate().find(|(_, line)| line.contains(" --> ")) else { if block.trim().is_empty() { continue; } return Err(MediaError::InvalidSubtitle); };
        if index > 1 { return Err(MediaError::InvalidSubtitle); }
        let (start, end) = times.split_once(" --> ").ok_or(MediaError::InvalidSubtitle)?;
        let mut cue = Cue::seconds(timestamp(start)?, timestamp(end.split_whitespace().next().ok_or(MediaError::InvalidSubtitle)?)?, lines[index + 1..].join("\n"))?;
        cue.shift(shift)?;
        if cue.end_ms > cue.start_ms && !cue.text.trim().is_empty() { cues.push(cue); }
    }
    Ok(cues)
}
pub(super) async fn collect(fetcher: &mut Fetcher<'_>, uri: &str, anchor: f64, imports: &manifest::Variables) -> Result<(Vec<Cue>, Option<String>), MediaError> {
    let (bytes, base) = fetcher.get(network_url(uri)?, None).await?;
    let list = playlist(std::str::from_utf8(&bytes).map_err(|_| MediaError::InvalidSubtitle)?, &base, imports, fetcher.config.max_resource_bytes)?;
    if !list.ended { return Err(MediaError::LiveSubtitlesUnsupported); }
    if list.segments.len() > fetcher.config.max_segments { return Err(MediaError::SubtitleLimit); }
    let track = if let Some(init) = list.init {
        let (bytes, _) = fetcher.get(init.url, init.range).await?;
        Some(bmff::init(&bytes)?)
    } else { None };
    let mut language = track.as_ref().and_then(|track| track.language.clone());
    let mut cues = vec![];
    for resource in list.segments {
        let (bytes, _) = fetcher.get(resource.url, resource.range).await?;
        let new_cues = if let Some(track) = &track {
            let mut output = vec![];
            for sample in bmff::samples(&bytes, track, fetcher.config.max_cues)? {
                if track.codec == *b"wvtt" { output.extend(bmff::webvtt(&sample)?); }
                else {
                    let (parsed, lang) = ttml::parse_sample(&sample, fetcher.config)?;
                    language = language.or(lang);
                    output.extend(parsed);
                }
            }
            for cue in &mut output { cue.shift(-anchor)?; }
            output
        } else { webvtt(&bytes, anchor)? };
        cues.extend(new_cues);
        if cues.len() > fetcher.config.max_cues { return Err(MediaError::SubtitleLimit); }
    }
    Ok((cues, language))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::{fixture, tests::{ts_null, ts_pes}};
    #[test]
    fn segment_scanners_find_the_origin_in_any_chunking_while_keeping_only_headers() {
        let init = fixture::init(b"avc1", 1000, "und");
        // A box with a 64-bit size ahead of the fragment, then 4 KiB of media data.
        let mut free = vec![0, 0, 0, 1];
        free.extend_from_slice(b"free");
        free.extend_from_slice(&24u64.to_be_bytes());
        free.extend_from_slice(&[0; 8]);
        let segment = [free, fixture::fragment(10_000, &[(1500, vec![7; 4096])])].concat();
        for size in [1, 7, 188, segment.len()] {
            let mut scan = Mp4Scan::new(1024);
            for chunk in segment.chunks(size) { scan.feed(chunk).unwrap(); }
            let moofs = scan.finish().unwrap();
            assert!(moofs.len() < 1024);
            assert_eq!(bmff::media_timestamp(&init, &moofs).unwrap(), 10.0);
        }
        let mut truncated = Mp4Scan::new(1024);
        truncated.feed(&segment[..segment.len() - 1]).unwrap();
        assert!(matches!(truncated.finish(), Err(MediaError::InvalidSubtitle)));
        assert!(matches!(Mp4Scan::new(64).feed(&segment), Err(MediaError::SubtitleLimit)));
        // TS: the video timestamp wins over an earlier audio one and ends the read.
        let mut ts = [ts_pes(0xc0, 900_900), ts_pes(0xe0, 900_000)].concat();
        ts.extend((0..40).flat_map(|_| ts_null()));
        for size in [1, 100, 188, ts.len()] {
            let mut scan = TsScan::default();
            assert_eq!(ts.chunks(size).find_map(|chunk| scan.feed(chunk).unwrap()), Some(10.0), "{size}");
        }
        // Without video the audio timestamp is used once the segment ends.
        let audio = [ts_pes(0xc0, 900_000), ts_null()].concat();
        let mut scan = TsScan::default();
        assert_eq!(scan.feed(&audio).unwrap(), None);
        assert_eq!(scan.finish().unwrap(), 10.0);
        assert!(matches!(TsScan::default().finish(), Err(MediaError::UnsupportedSubtitle)));
    }
    #[test]
    fn vtt_map_and_pts_wrap_preserve_relative_time() {
        let cues = webvtt(b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:126000\n\n00:00:00.200 --> 00:00:01.200\nhello\n", 1.4).unwrap();
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (200, 1200));
    }
}
