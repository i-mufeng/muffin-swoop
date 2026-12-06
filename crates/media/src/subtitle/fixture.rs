//! Hand-built fragmented MP4 text tracks and TTML documents for tests. Shared
//! by the in-crate conversion tests and `tests/real_media.rs`; FFmpeg cannot
//! mux `wvtt`, so these are assembled box by box.

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut output = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    output.extend_from_slice(kind);
    output.extend_from_slice(body);
    output
}
fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut content = vec![version];
    content.extend_from_slice(&flags.to_be_bytes()[1..]);
    content.extend_from_slice(body);
    boxed(kind, &content)
}

/// An initialization segment with a single track (id 1). `codec` names the
/// sample entry: `wvtt`, `stpp`, or any other tag for a timing-only track.
/// `language` is an ISO 639-2 code such as `zho`.
pub fn init(codec: &[u8; 4], timescale: u32, language: &str) -> Vec<u8> {
    let packed = language.bytes().fold(0u16, |packed, byte| (packed << 5) | u16::from(byte - 0x60));
    let mut mdhd = vec![0; 8];
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&[0; 4]);
    mdhd.extend_from_slice(&packed.to_be_bytes());
    mdhd.extend_from_slice(&[0; 2]);
    let mut tkhd = vec![0; 8];
    tkhd.extend_from_slice(&1u32.to_be_bytes());
    tkhd.extend_from_slice(&[0; 68]);
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1];
    match codec {
        b"wvtt" => entry.extend(boxed(b"vttC", b"WEBVTT")),
        b"stpp" => entry.extend_from_slice(b"http://www.w3.org/ns/ttml\0\0\0"),
        _ => {}
    }
    let mut stsd = 1u32.to_be_bytes().to_vec();
    stsd.extend(boxed(codec, &entry));
    let stbl = boxed(b"stbl", &full(b"stsd", 0, 0, &stsd));
    let mdia = boxed(b"mdia", &[full(b"mdhd", 0, 0, &mdhd), boxed(b"minf", &stbl)].concat());
    let trak = boxed(b"trak", &[full(b"tkhd", 0, 3, &tkhd), mdia].concat());
    let mut trex = 1u32.to_be_bytes().to_vec();
    trex.extend_from_slice(&1u32.to_be_bytes());
    trex.extend_from_slice(&[0; 12]);
    let moov = boxed(b"moov", &[trak, boxed(b"mvex", &full(b"trex", 0, 0, &trex))].concat());
    [boxed(b"ftyp", b"iso6\0\0\0\0iso6dash"), moov].concat()
}

/// One movie fragment for track 1 starting at `decode_time`. Each sample is
/// its duration in track units and its payload.
pub fn fragment(decode_time: u64, samples: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let moof = |data_offset: u32| {
        let mut trun = (samples.len() as u32).to_be_bytes().to_vec();
        trun.extend_from_slice(&data_offset.to_be_bytes());
        for (duration, payload) in samples {
            trun.extend_from_slice(&duration.to_be_bytes());
            trun.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        }
        let traf = [
            // default-base-is-moof
            full(b"tfhd", 0, 0x02_0000, &1u32.to_be_bytes()),
            full(b"tfdt", 1, 0, &decode_time.to_be_bytes()),
            // data-offset, sample-duration and sample-size present
            full(b"trun", 0, 0x301, &trun),
        ]
        .concat();
        boxed(b"moof", &[full(b"mfhd", 0, 0, &1u32.to_be_bytes()), boxed(b"traf", &traf)].concat())
    };
    let size = moof(0).len() as u32;
    let payload: Vec<u8> = samples.iter().flat_map(|(_, payload)| payload.iter().copied()).collect();
    [moof(size + 8), boxed(b"mdat", &payload)].concat()
}

/// A `wvtt` sample showing one cue.
pub fn vtt_cue(text: &str) -> Vec<u8> {
    boxed(b"vttc", &boxed(b"payl", text.as_bytes()))
}
/// A `wvtt` sample during which nothing is shown.
pub fn vtt_gap() -> Vec<u8> {
    boxed(b"vtte", &[])
}

/// A TTML document; cues are `(begin, end, text)` with clock-time values.
/// The text is inserted as XML, so entities and inline elements are allowed.
pub fn ttml(language: &str, cues: &[(&str, &str, &str)]) -> String {
    let paragraphs: String =
        cues.iter().map(|(begin, end, text)| format!("<p begin=\"{begin}\" end=\"{end}\">{text}</p>")).collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tt xmlns=\"http://www.w3.org/ns/ttml\" xml:lang=\"{language}\"><body><div>{paragraphs}</div></body></tt>"
    )
}
