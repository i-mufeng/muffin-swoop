//! 人类可读的格式化辅助

use std::path::Path;
use std::time::SystemTime;

/// 使用引擎写入任务库的原始错误匹配，切换界面语言后也能识别旧任务和保留路径。
pub fn checksum_mismatch(reason: &str) -> Option<(&str, Option<&Path>)> {
    let rest = reason.strip_prefix("SHA-256 校验不符：实际为 ")?;
    let (actual, rest) = rest.split_at_checked(64)?;
    if !actual.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = rest.strip_prefix("，文件已保留")?;
    let kept = match rest.strip_prefix("于 ") {
        Some(path) if !path.is_empty() => Some(Path::new(path)),
        None if rest.is_empty() => None,
        _ => return None,
    };
    Some((actual, kept))
}

pub fn download_failure(reason: &str) -> String {
    if let Some(status) = reason.strip_prefix("HTTP 状态码 ")
        && status.len() == 3
        && status.bytes().all(|b| b.is_ascii_digit())
    {
        return swoop_i18n::trf!("HTTP 状态码 {status}");
    }
    if let Some((actual, kept)) = checksum_mismatch(reason) {
        return match kept {
            Some(path) => swoop_i18n::trf!("SHA-256 校验不符：实际为 {actual}，文件已保留于 {}", path.display()),
            None => swoop_i18n::trf!("SHA-256 校验不符：实际为 {actual}，文件已保留"),
        };
    }
    reason.to_owned()
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[i])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[i])
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

pub fn speed(bps: f64) -> String {
    if bps < 1.0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", bytes(bps as u64))
}

pub fn duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--".to_string();
    }
    let s = secs.round() as u64;
    if s < 60 {
        swoop_i18n::trf!("{s} 秒")
    } else if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else if s < 86_400 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        swoop_i18n::trf!("{} 天 {} 小时", s / 86_400, (s % 86_400) / 3600)
    }
}

/// 相对时间：刚刚 / N 分钟前 / N 小时前 / N 天前
pub fn ago(t: SystemTime) -> String {
    ago_secs(SystemTime::now().duration_since(t).map(|d| d.as_secs()).unwrap_or(0))
}

fn ago_secs(s: u64) -> String {
    if s < 60 {
        swoop_i18n::tr!("刚刚").to_string()
    } else if s < 3600 {
        swoop_i18n::trf!("{} 分钟前", s / 60)
    } else if s < 86_400 {
        swoop_i18n::trf!("{} 小时前", s / 3600)
    } else {
        swoop_i18n::trf!("{} 天前", s / 86_400)
    }
}

/// 家目录缩写成 ~
pub fn tilde(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() { "~".into() } else { format!("~/{}", rest.display()) };
    }
    path.display().to_string()
}

/// MB/s → 字节/秒
pub fn mbps_to_bps(mbps: f64) -> u64 {
    (mbps.max(0.0) * 1024.0 * 1024.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_failure_preserves_the_stored_code_hash_and_path() {
        let status = swoop_core::TaskStatus::Failed(swoop_core::Error::Http(410).to_string());
        let swoop_core::TaskStatus::Failed(reason) = &status else { unreachable!() };
        assert!(download_failure(reason).ends_with("410"));
        assert!(status.is_expired_link());
        let actual = "fa".repeat(32);
        let reason = swoop_core::Error::RetainedDownload {
            mismatch: Box::new(swoop_core::Error::ChecksumMismatch {
                expected: "01".repeat(32),
                actual: actual.clone(),
            }),
            path: "目录/file name.bin.sha256-mismatch".into(),
        }
        .to_string();
        let displayed = download_failure(&reason);
        assert!(displayed.contains(&actual));
        assert!(displayed.ends_with("目录/file name.bin.sha256-mismatch"));
        for other in
            ["HTTP 状态码 4030", "HTTP 状态码 403 with extra details", "SHA-256 校验不符：实际为 zz，文件已保留"]
        {
            assert_eq!(download_failure(other), other);
        }
    }

    #[test]
    fn bytes_format() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1536), "1.50 KB");
        assert_eq!(bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(bytes(250 * 1024 * 1024), "250 MB");
    }

    #[test]
    fn ago_format() {
        assert_eq!(ago_secs(5), "刚刚");
        assert_eq!(ago_secs(125), "2 分钟前");
        assert_eq!(ago_secs(7200), "2 小时前");
        assert_eq!(ago_secs(3 * 86_400 + 5), "3 天前");
    }

    #[test]
    fn tilde_format() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(tilde(&home), "~");
        assert_eq!(tilde(&home.join("Downloads")), "~/Downloads");
        assert_eq!(tilde(Path::new("/tmp/x")), "/tmp/x");
    }

    #[test]
    fn duration_format() {
        assert_eq!(duration(5.0), "5 秒");
        assert_eq!(duration(65.0), "1:05");
        assert_eq!(duration(3665.0), "1:01:05");
    }
}
