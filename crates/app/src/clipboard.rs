//! 剪贴板监听：每秒最多读一次，只对启动后新出现的下载链接做出响应。

use std::time::{Duration, Instant};

pub struct ClipboardWatcher {
    cb: Option<arboard::Clipboard>,
    last: Option<String>,
    last_poll: Instant,
}

impl ClipboardWatcher {
    pub fn new() -> Self {
        let mut cb = match arboard::Clipboard::new() {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!("剪贴板不可用，监听已禁用: {e}");
                None
            }
        };
        // 启动时已有的内容视为"旧"，不提示
        let last = cb.as_mut().and_then(|c| c.get_text().ok());
        Self { cb, last, last_poll: Instant::now() }
    }

    /// 应用自己写入剪贴板的内容，下次轮询时不当作新链接
    pub fn write(&mut self, text: &str) -> Result<(), String> {
        if self.cb.is_none() {
            self.cb = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
        }
        self.cb.as_mut().unwrap().set_text(text).map_err(|e| e.to_string())?;
        self.last = Some(text.to_string());
        Ok(())
    }

    /// 返回剪贴板里新出现的链接（空表示没有变化或没有链接），最多 `max` 个
    pub fn poll(&mut self, max: usize) -> Vec<String> {
        if self.last_poll.elapsed() < Duration::from_secs(1) {
            return Vec::new();
        }
        self.last_poll = Instant::now();
        let Some(cb) = self.cb.as_mut() else { return Vec::new() };
        // 非文本内容（图片等）会返回 Err，直接忽略
        let Ok(text) = cb.get_text() else { return Vec::new() };
        if self.last.as_deref() == Some(text.as_str()) {
            return Vec::new();
        }
        let urls = extract_urls(&text, max);
        self.last = Some(text);
        urls
    }
}

/// 从任意文本里挑出 HTTP(S)/FTP(S) 链接：允许和中文/标点紧挨着，遇到空白、引号、括号或非 ASCII 字符即结束，
/// 再剥掉结尾的句读符号；按出现顺序去重，凑够 `max` 个就停。整段文本只扫一遍（在界面线程上跑，复制大段日志也不卡）。
pub fn extract_urls(text: &str, max: usize) -> Vec<String> {
    const SCHEMES: [&[u8]; 4] = [b"https", b"http", b"ftps", b"ftp"];
    let bytes = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut from = 0;
    while out.len() < max
        && let Some(rel) = text[from..].find("://")
    {
        let colon = from + rel;
        from = colon + 3;
        // 协议名紧挨在 `://` 前面；https / ftps 先于 http / ftp 比较
        let Some(scheme) = SCHEMES
            .iter()
            .find(|scheme| colon >= scheme.len() && bytes[colon - scheme.len()..colon].eq_ignore_ascii_case(scheme))
        else {
            continue;
        };
        let start = colon - scheme.len();
        let body = &text[from..];
        let end = body
            .char_indices()
            .find(|(_, c)| {
                c.is_whitespace()
                    || !c.is_ascii()
                    || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '`')
            })
            .map(|(i, _)| i)
            .unwrap_or(body.len());
        let url = text[start..from + end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
        from += end;
        if url.len() > scheme.len() + 6 && seen.insert(url) && crate::instance::download_url(url).is_ok() {
            out.push(url.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> Vec<String> {
        extract_urls(text, usize::MAX)
    }

    #[test]
    fn extracts_and_cleans_urls() {
        let text = "看这个：<https://a.com/x.zip>，还有 'http://b.org/y?z=1' 以及 https://a.com/x.zip 重复了。";
        assert_eq!(all(text), vec!["https://a.com/x.zip", "http://b.org/y?z=1"]);
        assert_eq!(all("下载 ftp://x.y/z 和 http:/坏的"), vec!["ftp://x.y/z"]);
        assert_eq!(all("FTPS://x.y/a ftp://user:secret@x.y/b"), vec!["FTPS://x.y/a"]);
        assert_eq!(all("file://x/y smb://a/b 前https://a.io/x"), vec!["https://a.io/x"]);
        assert_eq!(all("https:// http://a"), Vec::<String>::new());
    }

    #[test]
    fn handles_cjk_adjacent_and_trailing_punctuation() {
        assert_eq!(all("链接：https://a.com/x.zip，谢谢"), vec!["https://a.com/x.zip"]);
        assert_eq!(all("see https://a.com/x.zip."), vec!["https://a.com/x.zip"]);
        assert_eq!(all("HTTPS://A.com/P%E6%96%87.iso?x=1&y=2"), vec!["HTTPS://A.com/P%E6%96%87.iso?x=1&y=2"]);
        assert_eq!(all("a https://x.io/1\nhttps://x.io/2\n"), vec!["https://x.io/1", "https://x.io/2"]);
        assert_eq!(all("https://x.io/a?next=ftp://y.io/b"), vec!["https://x.io/a?next=ftp://y.io/b"]);
    }

    #[test]
    fn large_clipboard_text_is_scanned_once_and_stops_at_the_limit() {
        let many: String = (0..200_000).map(|i| format!("https://example.com/{i}.bin\n")).collect();
        let started = std::time::Instant::now();
        let urls = extract_urls(&many, 1001);
        assert_eq!(urls.len(), 1001);
        assert_eq!(urls[1000], "https://example.com/1000.bin");
        // 没有链接的长文本、只有重复链接的长文本都只扫一遍
        let noise = "a://b ".repeat(500_000) + &"https://example.com/same.bin ".repeat(100_000);
        assert_eq!(all(&noise), ["https://example.com/same.bin"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
