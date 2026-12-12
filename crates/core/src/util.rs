use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// 定位写入：各 worker 共享同一个 File，无需 seek，也无需加锁。
pub fn write_at(file: &File, buf: &[u8], pos: u64) -> (usize, io::Result<()>) {
    let mut written = 0usize;
    while written < buf.len() {
        #[cfg(unix)]
        let result = {
            use std::os::unix::fs::FileExt;
            file.write_at(&buf[written..], pos + written as u64)
        };
        #[cfg(windows)]
        let result = {
            use std::os::windows::fs::FileExt;
            file.seek_write(&buf[written..], pos + written as u64)
        };
        match result {
            Ok(0) => {
                return (written, Err(io::Error::new(io::ErrorKind::WriteZero, "write returned 0")));
            }
            Ok(n) => written += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return (written, Err(error)),
        }
    }
    (written, Ok(()))
}

/// 常见文件系统单个文件名上限 255 字节（UTF-16 的 NTFS 是 255 个单元），留出 " (n)" 去重后缀和 `.swoop` 的余量
const MAX_FILE_NAME_BYTES: usize = 240;

/// 文件名去掉路径分隔符等危险字符，过长时截断主名、保留扩展名。
pub fn sanitize_file_name(name: &str) -> String {
    let name = truncate_file_name(name);
    let name = name.as_str();
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "download".to_string()
    } else {
        // Windows device names remain reserved even when followed by an extension.
        let stem = trimmed.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let numbered_device = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")).is_some_and(|suffix| {
            matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        });
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered_device {
            format!("_{trimmed}")
        } else {
            trimmed.to_string()
        }
    }
}

fn truncate_file_name(name: &str) -> String {
    if name.len() <= MAX_FILE_NAME_BYTES {
        return name.to_string();
    }
    let ext = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 16 => &name[i..],
        _ => "",
    };
    let mut cut = MAX_FILE_NAME_BYTES - ext.len();
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", name[..cut].trim_end())
}

/// 未完成下载的数据写在目标旁的 `<文件名>.swoop`，完成后再改名为目标文件名。
pub const PART_SUFFIX: &str = ".swoop";

pub fn part_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(PART_SUFFIX);
    PathBuf::from(name)
}

/// 同名顺延编号的上限
pub const MAX_NUMBERED: u32 = 10_000;

/// 第 n 个去重名称：0 为原名，其余为 `主名 (n).扩展名`。
pub fn numbered_name(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_owned();
    }
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({n}){}", &name[..i], &name[i..]),
        _ => format!("{name} ({n})"),
    }
}

/// 为新下载占用名称：目标（含普通文件、目录、断链）不存在，且以 create_new 原子创建
/// `<名称>.swoop` 成功；任一被占用就顺延 " (n)" 编号。返回的文件是临时文件。
pub fn reserve_file(
    dir: &Path,
    name: &str,
    registry: &crate::TargetRegistry,
) -> io::Result<(String, File, crate::TargetLease)> {
    for n in 0..MAX_NUMBERED {
        let candidate = numbered_name(name, n);
        let target = dir.join(&candidate);
        let lease = match registry.reserve(&target) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        };
        match std::fs::symlink_metadata(&target) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let part = part_path(&target);
        match OpenOptions::new().create_new(true).read(true).write(true).open(&part) {
            Ok(file) => return Ok((candidate, file, lease)),
            Err(error) if part_name_taken(&error, &part) => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "同名文件过多，请更换下载文件名"))
}

/// `create_new` 失败是不是因为这个临时文件名已经有主。Windows 上被删除但仍有句柄未关闭的文件
/// （exFAT、网络共享上刚移除的下载）处于“等待删除”，此时新建同名文件得到的是拒绝访问而不是已存在；
/// 目录本身不可写时名字并不存在，仍按错误处理。
pub fn part_name_taken(error: &io::Error, part: &Path) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists
        || (cfg!(windows)
            && error.kind() == io::ErrorKind::PermissionDenied
            && !matches!(std::fs::symlink_metadata(part), Err(missing) if missing.kind() == io::ErrorKind::NotFound))
}

/// 不覆盖地改名；目标已存在返回 `AlreadyExists`，源文件保持原样。
/// 文件被别的程序短暂占用（Windows 上刚关闭的文件常被杀毒软件扫描）时等待后重试，会阻塞当前线程。
pub fn rename_noclobber(from: &Path, to: &Path) -> io::Result<()> {
    crate::platform::retry_busy(crate::platform::BUSY_RETRY, || rename_noclobber_once(from, to))
}

fn rename_noclobber_once(from: &Path, to: &Path) -> io::Result<()> {
    let error = match tempfile::TempPath::try_from_path(from)?.persist_noclobber(to) {
        Ok(()) => return Ok(()),
        Err(error) => {
            // TempPath 析构会删文件，失败时必须交还所有权。
            let _ = error.path.keep();
            error.error
        }
    };
    // 文件被占用不代表文件系统不支持原子改名：交给调用方重试，不走下面会覆盖目标的普通改名。
    if error.kind() == io::ErrorKind::AlreadyExists || crate::platform::is_transient_busy(&error) {
        return Err(error);
    }
    // exFAT 等不支持原子不覆盖改名（也不支持硬链接）的文件系统：先确认目标不存在再普通改名。
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, "目标文件已存在")),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => std::fs::rename(from, to),
        Err(other) => Err(other),
    }
}

pub(crate) use crate::platform::open_resume_file;

/// 用户填写的 SHA-256 统一成小写、无空白；空串视为不校验。
pub(crate) fn normalize_sha256(input: Option<&str>) -> crate::Result<Option<String>> {
    let Some(input) = input else { return Ok(None) };
    let value: String = input.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(crate::Error::InvalidChecksum);
    }
    Ok(Some(value))
}

/// 剩余要写的字节数超过卷上可用空间时拒绝开始，避免下到一半才失败。
pub(crate) fn ensure_space(needed: u64, available: u64) -> crate::Result<()> {
    if needed > available {
        return Err(crate::Error::InsufficientSpace { needed, available });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn sha256_input_is_normalized_or_rejected() {
        use super::normalize_sha256;
        let hex = "AB".repeat(32);
        assert_eq!(normalize_sha256(None).unwrap(), None);
        assert_eq!(normalize_sha256(Some("  \n")).unwrap(), None);
        assert_eq!(normalize_sha256(Some(&format!(" {} {} ", &hex[..10], &hex[10..]))).unwrap(), Some("ab".repeat(32)));
        assert!(normalize_sha256(Some(&hex[..63])).is_err());
        assert!(normalize_sha256(Some(&"zz".repeat(32))).is_err());
    }

    #[test]
    fn space_check_compares_remaining_bytes() {
        use super::ensure_space;
        assert!(ensure_space(0, 0).is_ok());
        assert!(ensure_space(10, 10).is_ok());
        let error = ensure_space(3 << 20, (1 << 20) + 5).unwrap_err();
        assert!(matches!(
            error,
            crate::Error::InsufficientSpace { needed, available } if needed == 3 << 20 && available == (1 << 20) + 5
        ));
        {
            let _locale = crate::test_locale(swoop_i18n::Language::Chinese);
            assert_eq!(error.to_string(), "磁盘空间不足：还需 3 MiB，可用 1 MiB");
        }
        let _locale = crate::test_locale(swoop_i18n::Language::English);
        let rounded = ensure_space((2 << 20) + 1, (2 << 20) - 1).unwrap_err();
        assert_eq!(rounded.to_string(), "Not enough disk space. Need 3 MiB, 1 MiB available.");
    }

    #[test]
    fn long_names_keep_extension() {
        let name = format!("{}.jpg", "壁".repeat(200));
        let cleaned = super::sanitize_file_name(&name);
        assert!(cleaned.len() <= super::MAX_FILE_NAME_BYTES, "{}", cleaned.len());
        assert!(cleaned.ends_with("壁.jpg"));
        assert_eq!(super::sanitize_file_name("a.zip"), "a.zip");
    }

    use super::*;

    #[test]
    fn names_are_portable_to_windows_without_changing_normal_unicode_names() {
        for name in ["CON", "con.txt", "NUL.tar.gz", "COM1.txt", "lpt³.log", "AUX. "] {
            assert!(sanitize_file_name(name).starts_with('_'), "{name}");
        }
        assert_eq!(sanitize_file_name(" 报告 中文.pdf. . "), "报告 中文.pdf");
        assert_eq!(sanitize_file_name("COM10.txt"), "COM10.txt");
        assert_eq!(sanitize_file_name("../bad\\name:stream"), "_bad_name_stream");
    }

    /// 建一个指向文件的符号链接。Windows 上需要管理员权限或开发者模式，没有时返回 false。
    fn symlink_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
            true
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
    }

    #[test]
    fn dangling_links_are_occupied_and_resume_does_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        let external = dir.path().join("missing.bin");
        if !symlink_file(&external, &dir.path().join("file.bin")) {
            return;
        }
        let (name, _, _lease) = reserve_file(dir.path(), "file.bin", &crate::TargetRegistry::default()).unwrap();
        assert_eq!(name, "file (1).bin");
        assert!(dir.path().join("file (1).bin.swoop").is_file());
        assert!(!dir.path().join("file (1).bin").exists());
        assert!(!external.exists());
        std::fs::write(&external, b"preserve").unwrap();
        assert!(open_resume_file(&dir.path().join("file.bin")).is_err());
        assert_eq!(std::fs::read(external).unwrap(), b"preserve");
    }

    /// 目录联接不需要特权，任何 Windows 环境都能验证：名字被联接占着就顺延，续传也不会穿过它。
    #[cfg(windows)]
    #[test]
    fn a_junction_at_the_target_name_is_occupied_and_never_opened_for_resume() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.bin"), b"preserve").unwrap();
        let link = dir.path().join("file.bin");
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(outside.path()).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let (name, _, _lease) = reserve_file(dir.path(), "file.bin", &crate::TargetRegistry::default()).unwrap();
        assert_eq!(name, "file (1).bin");
        assert!(open_resume_file(&link).is_err());
        assert_eq!(std::fs::read(outside.path().join("keep.bin")).unwrap(), b"preserve");
    }

    /// 被删除但句柄未关的临时文件处于“等待删除”：名字仍被占着，新建得到拒绝访问。
    #[cfg(windows)]
    #[test]
    fn a_delete_pending_part_file_counts_as_taken_but_an_unwritable_name_is_still_an_error() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        };
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("file.bin.swoop");
        let still_open = File::create(&part).unwrap();
        {
            const DELETE: u32 = 0x0001_0000;
            let deleter = OpenOptions::new().access_mode(DELETE).open(&part).unwrap();
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            // SAFETY: 句柄有效，缓冲区是与信息类匹配的定长结构。
            let ok = unsafe {
                SetFileInformationByHandle(
                    deleter.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
            assert_ne!(ok, 0, "{}", io::Error::last_os_error());
        }
        let denied = OpenOptions::new().create_new(true).write(true).open(&part).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        let (name, _, _lease) = reserve_file(dir.path(), "file.bin", &crate::TargetRegistry::default()).unwrap();
        assert_eq!(name, "file (1).bin");
        drop(still_open);
        assert!(!part.exists());
        assert!(!part_name_taken(&denied, &part), "名字不存在时的拒绝访问是真正的权限错误");
    }

    #[test]
    fn reserve_skips_part_files_of_other_tasks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.bin.swoop"), b"other task").unwrap();
        let (name, _, _lease) = reserve_file(dir.path(), "file.bin", &crate::TargetRegistry::default()).unwrap();
        assert_eq!(name, "file (1).bin");
        assert_eq!(std::fs::read(dir.path().join("file.bin.swoop")).unwrap(), b"other task");
    }

    #[test]
    fn rename_noclobber_keeps_both_files_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.swoop"), dir.path().join("a"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"user").unwrap();
        assert_eq!(super::rename_noclobber(&from, &to).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&from).unwrap(), b"new");
        assert_eq!(std::fs::read(&to).unwrap(), b"user");
        std::fs::remove_file(&to).unwrap();
        super::rename_noclobber(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
    }
}
