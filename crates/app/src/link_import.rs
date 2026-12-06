//! 有大小上限的链接文件导入；选中文件后只预填，不自动开始下载。
use std::io::Read;
use std::path::Path;

pub const MAX_IMPORT_BYTES: usize = 2 * 1024 * 1024;

/// 能当链接文件读取的类型：纯文本链接列表和 Windows 网址快捷方式
pub fn is_link_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("txt") || extension.eq_ignore_ascii_case("url"))
}

pub fn read_links(path: &Path, limit: usize) -> Result<String, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take((MAX_IMPORT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    decode_links(&bytes, limit)
}

/// Multiple dropped link files are validated as one draft, never partially imported.
pub fn read_link_files(paths: &[std::path::PathBuf], limit: usize) -> Result<String, String> {
    if paths.is_empty() || paths.len() > 1000 {
        return Err(swoop_i18n::tr!("一次最多导入 1000 个链接文件").into());
    }
    let mut text = String::new();
    let mut total = 0u64;
    for path in paths {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(swoop_i18n::tr!("只接受普通链接文件").into());
        }
        if !is_link_file(path) {
            return Err(swoop_i18n::tr!("请拖入 .txt 或 .url 链接文件，或直接拖入浏览器链接").into());
        }
        total = total.saturating_add(metadata.len());
        if total > MAX_IMPORT_BYTES as u64 {
            return Err(swoop_i18n::tr!("链接文件合计不能超过 2 MB").into());
        }
        text.push_str(&read_links(path, limit)?);
        text.push('\n');
        if text.len() > MAX_IMPORT_BYTES {
            return Err(swoop_i18n::tr!("链接文件合计不能超过 2 MB").into());
        }
    }
    decode_links(text.as_bytes(), limit)
}

pub fn decode_links(bytes: &[u8], limit: usize) -> Result<String, String> {
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err(swoop_i18n::tr!("链接文件不能超过 2 MB").into());
    }
    let text = decode_text(bytes, legacy_encoding())?;
    let text = text.as_ref();
    let input = if text.lines().any(|line| line.trim().eq_ignore_ascii_case("[InternetShortcut]")) {
        text.lines()
            .filter_map(|line| line.trim().split_once('='))
            .find(|(key, _)| key.eq_ignore_ascii_case("URL"))
            .map(|(_, url)| url)
            .ok_or(swoop_i18n::tr!("快捷方式中没有 URL"))?
    } else {
        text
    };
    Ok(crate::batch::parse(input, limit)?.join("\n"))
}

/// 带 BOM 的按 BOM 解码（UTF-8、UTF-16 LE/BE）；没有 BOM 时先按 UTF-8，不是合法 UTF-8 再按本机的
/// 旧式编码（记事本「ANSI」）解码。都解不了就报错，不用替换字符硬凑出链接
fn decode_text<'a>(
    bytes: &'a [u8],
    legacy: &'static encoding_rs::Encoding,
) -> Result<std::borrow::Cow<'a, str>, &'static str> {
    let (encoding, bytes) = match encoding_rs::Encoding::for_bom(bytes) {
        Some((encoding, bom)) => (encoding, &bytes[bom..]),
        None if std::str::from_utf8(bytes).is_ok() => (encoding_rs::UTF_8, bytes),
        None => (legacy, bytes),
    };
    encoding
        .decode_without_bom_handling_and_without_replacement(bytes)
        .ok_or(swoop_i18n::tr!("无法识别链接文件的编码，请另存为 UTF-8"))
}

/// Windows 系统 ANSI 代码页对应的编码
#[cfg_attr(not(windows), allow(dead_code))]
fn ansi_encoding(code_page: u32) -> Option<&'static encoding_rs::Encoding> {
    use encoding_rs::*;
    Some(match code_page {
        936 => GBK,
        950 => BIG5,
        932 => SHIFT_JIS,
        949 => EUC_KR,
        874 => WINDOWS_874,
        1250 => WINDOWS_1250,
        1251 => WINDOWS_1251,
        1252 => WINDOWS_1252,
        1253 => WINDOWS_1253,
        1254 => WINDOWS_1254,
        1255 => WINDOWS_1255,
        1256 => WINDOWS_1256,
        1257 => WINDOWS_1257,
        1258 => WINDOWS_1258,
        _ => return None,
    })
}

/// 非 UTF-8 文本按哪种编码读：Windows 用系统 ANSI 代码页；代码页无法对应或其他平台按 GBK（中文 Windows 记事本的默认）
fn legacy_encoding() -> &'static encoding_rs::Encoding {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetACP() -> u32;
        }
        // SAFETY: GetACP 没有参数，只读取系统设置
        if let Some(encoding) = ansi_encoding(unsafe { GetACP() }) {
            return encoding;
        }
    }
    encoding_rs::GBK
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiple_dropped_files_combine_atomically_with_total_limit() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("first.txt");
        let b = root.path().join("second.url");
        std::fs::write(&a, "https://example.test/one").unwrap();
        std::fs::write(&b, "[InternetShortcut]\nURL=https://example.test/two").unwrap();
        assert_eq!(
            read_link_files(&[a.clone(), b.clone()], 10).unwrap(),
            "https://example.test/one\nhttps://example.test/two"
        );
        assert!(read_link_files(&[a.clone(), b.clone()], 1).is_err());
        std::fs::write(&b, "invalid").unwrap();
        assert!(read_link_files(&[a.clone(), b.clone()], 10).is_err());
        let other = root.path().join("payload.exe");
        std::fs::write(&other, "https://example.test/three").unwrap();
        assert!(read_link_files(&[other], 10).is_err());
        std::fs::write(&b, vec![b'a'; MAX_IMPORT_BYTES]).unwrap();
        assert!(read_link_files(&[a, b], 10).is_err());
    }
    #[test]
    fn imports_bom_plain_ranges_and_windows_shortcut_without_executing_it() {
        assert_eq!(
            decode_links(b"\xef\xbb\xbfhttps://a.test/{01..02}.zip\nhttps://a.test/01.zip", 10).unwrap(),
            "https://a.test/01.zip\nhttps://a.test/02.zip"
        );
        assert_eq!(
            decode_links(b"[InternetShortcut]\r\nURL=https://a.test/f.zip\r\nIconFile=ignored.exe", 10).unwrap(),
            "https://a.test/f.zip"
        );
    }
    #[test]
    fn decodes_utf16_with_bom_and_legacy_ansi_text() {
        let text = "# 下载列表\r\nhttps://a.test/文件.zip";
        let utf16le: Vec<u8> = [0xff, 0xfe].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let utf16be: Vec<u8> = [0xfe, 0xff].into_iter().chain(text.encode_utf16().flat_map(u16::to_be_bytes)).collect();
        let (gbk, _, _) = encoding_rs::GBK.encode(text);
        assert!(std::str::from_utf8(&gbk).is_err());
        for bytes in [&utf16le[..], &utf16be, &gbk, text.as_bytes()] {
            assert_eq!(decode_text(bytes, encoding_rs::GBK).unwrap(), text);
        }
        // 系统代码页不同：同一份字节按对应编码读
        let (big5, _, _) = encoding_rs::BIG5.encode("# 檔案\nhttps://a.test/x");
        assert_eq!(decode_text(&big5, ansi_encoding(950).unwrap()).unwrap(), "# 檔案\nhttps://a.test/x");
        assert_eq!(ansi_encoding(936), Some(encoding_rs::GBK));
        assert_eq!(ansi_encoding(65001), None);
        // 截断的 UTF-16 和非法 GBK 字节报错，不拿替换字符凑
        assert!(decode_text(&utf16le[..utf16le.len() - 1], encoding_rs::GBK).is_err());
        assert!(decode_text(b"\x81\x20", encoding_rs::GBK).is_err());
        assert_eq!(
            decode_links(&utf16le, 10).unwrap(),
            decode_links("https://a.test/文件.zip".as_bytes(), 10).unwrap()
        );
    }
    #[test]
    fn rejects_large_or_invalid_files_atomically() {
        assert!(decode_links(&vec![b'a'; MAX_IMPORT_BYTES + 1], 10).is_err());
        assert!(decode_links(b"https://a.test/ok\nnot a url", 10).is_err());
        assert!(decode_links(b"[InternetShortcut]\nURL=file:///private/file", 10).is_err());
        assert!(decode_links(b"\xff", 10).is_err());
        assert!(decode_links(b"https://a.test/{1..100}", 5).is_err());
    }
}
