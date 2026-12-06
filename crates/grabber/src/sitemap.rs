//! Sitemaps (sitemaps.org protocol): `<urlset>` page locations and
//! `<sitemapindex>` child sitemaps, plain or gzip-compressed.
use std::io::Read;

use quick_xml::{Reader, events::Event};
use url::Url;

use crate::html::{Link, network_reference};

/// Locations read from one sitemap file (the protocol's own per-file limit).
const MAX_ENTRIES: usize = 50_000;

/// Sitemap text: gzip members are inflated up to `max` bytes; XML must be UTF-8.
pub(crate) fn text(bytes: &[u8], max: u64) -> Result<String, String> {
    let bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut inflated = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes)
            .take(max + 1)
            .read_to_end(&mut inflated)
            .map_err(|error| format!("站点地图解压失败：{error}"))?;
        if inflated.len() as u64 > max {
            return Err("解压后的站点地图超过单文件字节上限".into());
        }
        inflated
    } else {
        bytes.to_vec()
    };
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    String::from_utf8(bytes.to_vec()).map_err(|_| "站点地图不是 UTF-8 XML".into())
}

pub(crate) fn links(text: &str, base: &Url) -> Result<Vec<Link>, String> {
    let invalid = |error: &dyn std::fmt::Display| format!("站点地图 XML 无效：{error}");
    let mut reader = Reader::from_str(text);
    let mut path: Vec<Vec<u8>> = Vec::new();
    let mut location: Option<String> = None;
    let mut links = Vec::new();
    loop {
        match reader.read_event().map_err(|error| invalid(&error))? {
            Event::Start(element) => {
                let name = element.local_name().as_ref().to_ascii_lowercase();
                if name == b"loc" {
                    location = Some(String::new());
                }
                path.push(name);
            }
            Event::End(_) => {
                let name = path.pop().ok_or_else(|| invalid(&"unbalanced end tag"))?;
                if name != b"loc" {
                    continue;
                }
                let Some(value) = location.take() else { continue };
                let parent = path.last().map(Vec::as_slice);
                let (page, sitemap) = match parent {
                    Some(b"url") => (true, false),
                    Some(b"sitemap") => (false, true),
                    _ => continue,
                };
                if let Some(url) = network_reference(&value, base) {
                    links.push(Link { url, page, manifest: false, sitemap });
                }
                if links.len() >= MAX_ENTRIES {
                    break;
                }
            }
            Event::Text(value) => {
                if let Some(text) = location.as_mut() {
                    text.push_str(&value.xml_content(quick_xml::XmlVersion::default()).map_err(|error| invalid(&error))?);
                }
            }
            Event::CData(value) => {
                if let Some(text) = location.as_mut() {
                    text.push_str(&value.decode().map_err(|error| invalid(&error))?);
                }
            }
            Event::GeneralRef(reference) => {
                let decoded = match reference.resolve_char_ref().map_err(|error| invalid(&error))? {
                    Some(character) => character,
                    None => match reference.decode().map_err(|error| invalid(&error))?.as_ref() {
                        "amp" => '&',
                        "lt" => '<',
                        "gt" => '>',
                        "apos" => '\'',
                        "quot" => '"',
                        other => return Err(invalid(&format!("unknown entity &{other};"))),
                    },
                };
                if let Some(text) = location.as_mut() {
                    text.push(decoded);
                }
            }
            // No DTDs: no entity expansion from untrusted documents.
            Event::DocType(_) => return Err(invalid(&"DOCTYPE is not allowed")),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn urlset_and_index_locations() {
        let base = Url::parse("https://example.org/sitemap.xml").unwrap();
        let urlset = r#"<?xml version="1.0" encoding="UTF-8"?>
            <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
              <url><loc> https://example.org/a?x=1&amp;y=2 </loc><lastmod>2026-01-01</lastmod></url>
              <url><loc><![CDATA[https://example.org/b]]></loc></url>
              <image:image xmlns:image="x"><image:loc>https://example.org/ignored.png</image:loc></image:image>
            </urlset>"#;
        let links = links(urlset, &base).unwrap();
        assert_eq!(
            links.iter().map(|link| (link.url.as_str(), link.page, link.sitemap)).collect::<Vec<_>>(),
            [("https://example.org/a?x=1&y=2", true, false), ("https://example.org/b", true, false)]
        );
        let index = "<sitemapindex><sitemap><loc>/nested.xml.gz</loc></sitemap></sitemapindex>";
        let links = super::links(index, &base).unwrap();
        assert_eq!(links[0].url.as_str(), "https://example.org/nested.xml.gz");
        assert!(links[0].sitemap && !links[0].page);
        assert!(super::links("<!DOCTYPE x [<!ENTITY a 'b'>]><urlset/>", &base).is_err());
        assert!(super::links("<urlset><url><loc>&bogus;</loc></url></urlset>", &base).is_err());
    }

    #[test]
    fn gzip_is_inflated_within_the_file_limit() {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(b"\xef\xbb\xbf<urlset/>").unwrap();
        let compressed = encoder.finish().unwrap();
        assert_eq!(text(&compressed, 100).unwrap(), "<urlset/>");
        assert!(text(&compressed, 5).is_err());
        assert!(text(b"\xff<urlset/>", 100).is_err());
    }
}
