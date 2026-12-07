//! 各平台文件系统行为的差异集中在这里，引擎其余部分不直接碰 Win32。
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use url::Url;

/// 把文件标成（或取消）稀疏文件。NTFS 上普通文件写到“有效数据长度”之后时，文件系统会同步把
/// 中间全部补零；多连接下载从各区段起点同时写入，不标稀疏的话第一次高位写入要先填满前面的空洞。
/// 其它平台的 `set_len` 本来就产生稀疏文件，这里什么都不做。
#[cfg(windows)]
pub(crate) fn set_sparse(file: &File, sparse: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{FILE_SET_SPARSE_BUFFER, FSCTL_SET_SPARSE};

    let buffer = FILE_SET_SPARSE_BUFFER { SetSparse: sparse };
    let mut returned = 0u32;
    // SAFETY: 句柄在 `file` 存活期间有效；输入缓冲区是栈上的定长结构，不要求输出缓冲区。
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            (&raw const buffer).cast(),
            size_of::<FILE_SET_SPARSE_BUFFER>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

#[cfg(not(windows))]
pub(crate) fn set_sparse(_file: &File, _sparse: bool) -> io::Result<()> {
    Ok(())
}

/// 当前用户在 `dir` 所在卷上还能写入的字节数。只在 Windows 上查询：那里的稀疏文件预分配不占空间，
/// 需要自己核对；其它平台和查询失败时返回 None。
#[cfg(windows)]
pub(crate) fn available_space(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0u64;
    // SAFETY: `wide` 以 NUL 结尾且在调用期间有效；只请求第一个输出值，其余两个允许为空。
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(available)
}

#[cfg(not(windows))]
pub(crate) fn available_space(_dir: &Path) -> Option<u64> {
    None
}

/// 文件被别的程序短暂占用。Windows 上杀毒软件和索引器会在文件刚关闭时独占扫描它，
/// 此时改名、删除得到共享冲突（32）、锁冲突（33）或拒绝访问（5），稍等即可成功。
pub(crate) fn is_transient_busy(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// 发布下载结果时的等待节奏，合计约 1.6 秒。
pub(crate) const BUSY_RETRY: &[u64] = &[25, 50, 100, 200, 400, 800];
/// 持有任务状态锁时用的短节奏，合计不到 0.4 秒，界面读取状态不会被长时间挡住。
pub(crate) const BUSY_RETRY_SHORT: &[u64] = &[25, 50, 100, 200];

/// 文件被短暂占用时按 `delays_ms` 等待后重试；其它错误立即返回。重试用尽后的错误说明文件被占用。
/// 会阻塞当前线程，只在阻塞线程池或同步上下文里调用。
pub(crate) fn retry_busy<T>(delays_ms: &[u64], mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for delay in delays_ms {
        match operation() {
            Err(error) if is_transient_busy(&error) => std::thread::sleep(std::time::Duration::from_millis(*delay)),
            result => return result,
        }
    }
    operation().map_err(busy_error)
}

/// 重试用尽：把系统的原始错误换成用户看得懂的说法，保留原错误作为细节。
pub(crate) fn busy_error(error: io::Error) -> io::Error {
    if is_transient_busy(&error) {
        io::Error::new(error.kind(), format!("文件被其他程序占用或无权访问，关闭占用它的程序后继续任务即可（{error}）"))
    } else {
        error
    }
}

/// 不覆盖地把临时文件改名到 `target`，文件被短暂占用时重试。失败时交还临时文件的所有权。
pub(crate) fn persist_noclobber_retrying(
    mut temporary: tempfile::TempPath,
    target: &std::path::Path,
    delays_ms: &[u64],
) -> Result<(), tempfile::PathPersistError> {
    for delay in delays_ms {
        match temporary.persist_noclobber(target) {
            Err(failed) if is_transient_busy(&failed.error) => {
                temporary = failed.path;
                std::thread::sleep(std::time::Duration::from_millis(*delay));
            }
            result => return result,
        }
    }
    temporary
        .persist_noclobber(target)
        .map_err(|failed| tempfile::PathPersistError { error: busy_error(failed.error), path: failed.path })
}

/// “来自互联网”标记（Mark-of-the-Web）的内容，写法与浏览器一致：区域 3 加来源地址。
/// 地址里的用户名、密码和片段不写进去；`Url` 序列化后不含换行，不会被用来伪造别的字段。
pub(crate) fn zone_identifier(host: &Url, referrer: Option<&Url>) -> String {
    fn public(url: &Url) -> String {
        let mut url = url.clone();
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_fragment(None);
        url.into()
    }
    let mut content = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
    if let Some(referrer) = referrer {
        content += &format!("ReferrerUrl={}\r\n", public(referrer));
    }
    content + &format!("HostUrl={}\r\n", public(host))
}

/// 把标记写进文件的 `Zone.Identifier` 附加数据流：SmartScreen、Office 受保护的视图等据此
/// 在打开前提醒用户。标记跟着文件改名走。FAT、exFAT 和多数网络共享没有附加数据流，写入会失败。
#[cfg(windows)]
pub(crate) fn write_zone_identifier(path: &Path, content: &str) -> io::Result<()> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, content)
}

/// 其它系统没有对应的通用机制。
#[cfg(not(windows))]
pub(crate) fn write_zone_identifier(_path: &Path, _content: &str) -> io::Result<()> {
    Ok(())
}

/// 某一时刻的文件身份与修改痕迹，用来判断“还是不是同一个没被动过的文件”。
/// 不跟随链接。Windows 上除大小和时间外还比较卷序列号、文件索引和 ChangeTime：
/// 同名重建的文件会经“文件名隧道”继承旧的创建时间，只看时间和大小认不出它是另一个文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    /// 普通文件，不是目录、符号链接或目录联接
    regular: bool,
    /// (卷, 文件号)：Unix 为设备号与 inode，Windows 为卷序列号与文件索引。
    /// FAT、exFAT 等文件号不稳定的卷上文件号记为 0，只比较卷。
    id: (u64, u64),
    /// 内容或属性最近一次变化的时间（Unix ctime、Windows ChangeTime）；改名也会更新它。
    changed: (i64, i64),
}

impl FileStamp {
    pub fn len(&self) -> u64 {
        self.len
    }

    /// 同一个文件，并且两次快照之间内容和属性都没有变过。
    pub fn unchanged(&self, later: &Self) -> bool {
        self == later
    }

    /// `after` 是 `self` 那个文件改名之后的样子：仍是同一个普通文件，内容没有被改写。
    pub fn same_file_moved(&self, after: &Self) -> bool {
        after.regular
            && self.len == after.len
            && self.modified == after.modified
            && self.created == after.created
            && self.id == after.id
    }

    /// 文件号能否用来证明两个句柄指向同一个文件。
    #[cfg(windows)]
    fn has_stable_id(&self) -> bool {
        self.id.1 != 0
    }
}

#[cfg(unix)]
impl FileStamp {
    fn from_metadata(metadata: &std::fs::Metadata) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            regular: metadata.file_type().is_file(),
            id: (metadata.dev(), metadata.ino()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    pub fn of_path(path: &Path) -> io::Result<Self> {
        Self::from_metadata(&std::fs::symlink_metadata(path)?)
    }

    pub fn of_file(file: &File) -> io::Result<Self> {
        Self::from_metadata(&file.metadata()?)
    }
}

/// 只为查询属性打开：不请求读写权限，别的程序独占打开时也能查；不跟随链接，目录也能打开。
#[cfg(windows)]
fn open_attributes(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
    File::options()
        .access_mode(0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(windows)]
impl FileStamp {
    pub fn of_path(path: &Path) -> io::Result<Self> {
        Self::of_file(&open_attributes(path)?)
    }

    pub fn of_file(file: &File) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
        };
        /// 卷支持按文件号打开文件，文件号在文件存续期间稳定（NTFS、ReFS）。
        const FILE_SUPPORTS_OPEN_BY_FILE_ID: u32 = 0x0100_0000;

        let metadata = file.metadata()?;
        let handle = file.as_raw_handle();
        // SAFETY: 句柄在 `file` 存活期间有效；各输出缓冲区是与调用匹配的定长结构，全零是它们的合法取值。
        let (info, basic, volume_flags) = unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(handle, &mut info) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
            if GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut flags = 0u32;
            let known = GetVolumeInformationByHandleW(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            ) != 0;
            (info, basic, if known { flags } else { 0 })
        };
        let index = if volume_flags & FILE_SUPPORTS_OPEN_BY_FILE_ID != 0 {
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow)
        } else {
            0
        };
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            created: metadata.created().ok(),
            regular: metadata.file_type().is_file(),
            id: (u64::from(info.dwVolumeSerialNumber), index),
            changed: (basic.ChangeTime, 0),
        })
    }
}

/// 重解析点的标签。符号链接、目录联接等把名字指向别处的标签带有“名称代理”位；
/// 云盘占位文件、重复数据删除等标签不带，它们的数据仍属于这个文件，只是由过滤驱动提供。
#[cfg(windows)]
fn reparse_tag(file: &File) -> io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo, GetFileInformationByHandleEx,
    };
    // SAFETY: 句柄有效，输出缓冲区是与信息类匹配的定长结构。
    unsafe {
        let mut info: FILE_ATTRIBUTE_TAG_INFO = std::mem::zeroed();
        if GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ReparseTag)
    }
}

#[cfg(windows)]
fn is_name_surrogate(tag: u32) -> bool {
    tag & 0x2000_0000 != 0
}

/// 路径本身（不跟随）是不是把名字指向别处的链接：符号链接，Windows 上还包括目录联接等名称代理。
pub(crate) fn is_link(path: &Path) -> io::Result<bool> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(is_name_surrogate(reparse_tag(&open_attributes(path)?)?));
        }
    }
    Ok(false)
}

/// 续传只能打开已存在的普通文件；不创建零洞文件，也不跟随链接。
#[cfg(unix)]
pub(crate) fn open_resume_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = File::options().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "续传目标不是普通文件"));
    }
    Ok(file)
}

/// 续传只能打开已存在的普通文件；不创建零洞文件，也不跟随链接。
///
/// 符号链接、目录联接等名称代理一律拒绝。云盘占位文件、重复数据删除等不指向别处的重解析点，
/// 数据要经过滤驱动读写，所以改用普通方式重新打开，并用卷序列号和文件索引确认两次打开的是同一个文件；
/// 无法确认时同样拒绝。
#[cfg(windows)]
pub(crate) fn open_resume_file(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};

    let mut file = File::options().read(true).write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        if metadata.file_type().is_symlink() || is_name_surrogate(reparse_tag(&file)?) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "续传目标不能是链接"));
        }
        let direct = FileStamp::of_file(&file)?;
        let through_filter = File::options().read(true).write(true).open(path)?;
        if !direct.has_stable_id() || FileStamp::of_file(&through_filter)?.id != direct.id {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "续传目标在打开期间被替换，或无法确认它不是链接"));
        }
        file = through_filter;
    }
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "续传目标不是普通文件"));
    }
    Ok(file)
}

/// 解析掉链接之后的真实路径，要求路径存在。
///
/// Windows 的 `std::fs::canonicalize` 返回 `\\?\C:\…` 逐字路径，这里在不改变含义时还原成普通写法，
/// 免得它出现在任务记录和提示信息里。部分内存盘、虚拟文件系统不支持查询真实路径，在那里退回按字面
/// 求绝对路径，并逐级确认路径上没有任何链接——有链接就报错，不放宽“不跟随链接”的保证。
pub(crate) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(resolved) => Ok(simplified(&resolved)),
        Err(error) if resolution_unsupported(&error) => lexical_canonical(path),
        Err(error) => Err(error),
    }
}

fn resolution_unsupported(error: &io::Error) -> bool {
    // ERROR_INVALID_FUNCTION、ERROR_NOT_SUPPORTED：卷的驱动没有实现 GetFinalPathNameByHandle 需要的查询。
    error.kind() == io::ErrorKind::Unsupported || (cfg!(windows) && matches!(error.raw_os_error(), Some(1 | 50)))
}

fn lexical_canonical(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    for ancestor in absolute.ancestors().filter(|ancestor| ancestor.parent().is_some()) {
        if is_link(ancestor)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("路径经过链接 {}，而所在的卷无法解析链接的真实位置", ancestor.display()),
            ));
        }
    }
    Ok(absolute)
}

/// 把 `\\?\C:\dir\file`、`\\?\UNC\server\share\file` 还原成 `C:\dir\file`、`\\server\share\file`。
/// 只有普通写法表示的是同一个文件时才还原：超长路径、保留设备名、以点或空格结尾的名字保持逐字形式。
#[cfg(windows)]
pub(crate) fn simplified(path: &Path) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_owned();
    };
    let mut plain = match prefix.kind() {
        Prefix::VerbatimDisk(letter) => OsString::from(format!("{}:", char::from(letter))),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            unc
        }
        _ => return path.to_owned(),
    };
    let mut names = 0;
    for component in components {
        match component {
            Component::RootDir => {}
            Component::Normal(name) if name.to_str().is_some_and(plain_name) => {
                plain.push(r"\");
                plain.push(name);
                names += 1;
            }
            _ => return path.to_owned(),
        }
    }
    if names == 0 {
        plain.push(r"\");
    }
    // 传统路径上限 260 个 UTF-16 单元，目录还要给 8.3 文件名留出位置。
    if plain.encode_wide().count() >= 248 { path.to_owned() } else { PathBuf::from(plain) }
}

#[cfg(not(windows))]
pub(crate) fn simplified(path: &Path) -> PathBuf {
    path.to_owned()
}

/// 这个名字在普通路径里会不会被 Win32 改写或拒绝。
#[cfg(windows)]
fn plain_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")).is_some_and(|suffix| {
            matches!(suffix, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        });
    !device
        && !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_identifier_names_the_source_without_credentials() {
        let host = Url::parse("ftp://user:secret@files.example.com/pub/a.zip").unwrap();
        assert_eq!(zone_identifier(&host, None), "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=ftp://files.example.com/pub/a.zip\r\n");
        let host = Url::parse("https://cdn.example.com/a.exe?sig=1\r\nZoneId=0#part").unwrap();
        let referrer = Url::parse("https://me:pw@example.com/downloads#top").unwrap();
        assert_eq!(
            zone_identifier(&host, Some(&referrer)),
            "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/downloads\r\nHostUrl=https://cdn.example.com/a.exe?sig=1ZoneId=0\r\n"
        );
    }

    #[test]
    fn stamps_tell_an_untouched_file_from_a_rewritten_or_recreated_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, b"original").unwrap();
        let first = FileStamp::of_path(&path).unwrap();
        assert_eq!(first.len(), 8);
        assert!(first.unchanged(&FileStamp::of_path(&path).unwrap()));
        assert!(first.unchanged(&FileStamp::of_file(&File::open(&path).unwrap()).unwrap()), "按句柄和按路径一致");

        // 改名：还是那个文件。
        let moved = dir.path().join("b.bin");
        std::fs::rename(&path, &moved).unwrap();
        assert!(first.same_file_moved(&FileStamp::of_path(&moved).unwrap()));

        // 同名、同大小、同修改时间重建：不是那个文件。
        let modified = std::fs::metadata(&moved).unwrap().modified().unwrap();
        std::fs::write(&path, b"replaced").unwrap();
        File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
        let recreated = FileStamp::of_path(&path).unwrap();
        assert!(!first.unchanged(&recreated));
        assert!(!first.same_file_moved(&recreated));

        assert!(!first.same_file_moved(&FileStamp::of_path(dir.path()).unwrap()), "目录不是普通文件");
    }

    #[test]
    fn canonical_paths_resolve_and_the_lexical_fallback_accepts_only_link_free_paths() {
        let dir = tempfile::tempdir().unwrap();
        let real = canonicalize(dir.path()).unwrap();
        std::fs::create_dir(real.join("sub")).unwrap();
        std::fs::write(real.join("sub").join("f.bin"), b"x").unwrap();
        assert_eq!(canonicalize(&real.join("sub").join(".").join("f.bin")).unwrap(), real.join("sub").join("f.bin"));
        assert_eq!(lexical_canonical(&real.join("sub").join("f.bin")).unwrap(), real.join("sub").join("f.bin"));
        assert_eq!(
            lexical_canonical(&real.join("missing.bin")).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "与 canonicalize 一样要求路径存在"
        );
        let link = real.join("link");
        if !make_dir_link(&real.join("sub"), &link) {
            return;
        }
        assert!(is_link(&link).unwrap());
        assert!(!is_link(&real.join("sub")).unwrap());
        assert_eq!(canonicalize(&link.join("f.bin")).unwrap(), real.join("sub").join("f.bin"));
        assert!(lexical_canonical(&link.join("f.bin")).unwrap_err().to_string().contains("路径经过链接"));
    }

    /// 建一个指向目录的链接；Windows 用目录联接，不需要特权。
    fn make_dir_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|output| output.status.success())
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};

    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;

    /// 像杀毒软件扫描那样打开文件：允许别人读，不允许改名或删除。
    fn scan(path: &std::path::Path) -> File {
        File::options().read(true).share_mode(1).open(path).unwrap()
    }

    #[test]
    fn verbatim_paths_are_written_plainly_only_when_that_names_the_same_file() {
        for (verbatim, plain) in [
            (r"\\?\C:\Users\下载\file.bin", r"C:\Users\下载\file.bin"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\UNC\nas\share\dir\file.bin", r"\\nas\share\dir\file.bin"),
            (r"C:\already\plain.bin", r"C:\already\plain.bin"),
        ] {
            assert_eq!(simplified(Path::new(verbatim)), Path::new(plain));
        }
        let long = format!(r"\\?\C:\{}\file.bin", "长".repeat(250));
        for kept in [r"\\?\C:\dir\NUL.txt", r"\\?\C:\dir\name. ", r"\\?\C:\dir\COM1", r"\\?\Volume{guid}\file.bin", &long] {
            assert_eq!(simplified(Path::new(kept)), Path::new(kept));
        }
        let dir = tempfile::tempdir().unwrap();
        let resolved = canonicalize(dir.path()).unwrap();
        assert!(!resolved.as_os_str().to_string_lossy().starts_with(r"\\?\"), "{}", resolved.display());
        assert_eq!(std::fs::canonicalize(&resolved).unwrap(), std::fs::canonicalize(dir.path()).unwrap());
    }

    /// 没有创建符号链接的权限（非管理员且未开开发者模式）时返回 false。
    fn symlink_file(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }

    #[test]
    fn resume_opens_ordinary_files_and_refuses_links_without_touching_their_targets() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.bin.swoop");
        std::fs::write(&real, b"partial").unwrap();
        open_resume_file(&real).unwrap().seek_write(b"P", 0).unwrap();
        assert_eq!(std::fs::read(&real).unwrap(), b"Partial");
        assert!(!is_link(&real).unwrap());
        assert!(open_resume_file(dir.path()).is_err(), "目录不是续传目标");

        let link = dir.path().join("link.bin.swoop");
        if !symlink_file(&real, &link) {
            return;
        }
        assert!(is_link(&link).unwrap());
        let error = open_resume_file(&link).unwrap_err();
        assert!(error.to_string().contains("不能是链接"), "{error}");
        assert_eq!(std::fs::read(&real).unwrap(), b"Partial");
        assert!(!FileStamp::of_path(&link).unwrap().same_file_moved(&FileStamp::of_path(&link).unwrap()), "链接不算普通文件");
    }

    #[test]
    fn renames_wait_out_a_brief_scan_and_report_a_lasting_one_as_busy() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.bin.swoop"), dir.path().join("a.bin"));
        std::fs::write(&from, b"data").unwrap();
        let scanner = scan(&from);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(scanner);
        });
        crate::util::rename_noclobber(&from, &to).unwrap();
        release.join().unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"data");

        std::fs::write(&from, b"next").unwrap();
        let scanner = scan(&from);
        let error = crate::util::rename_noclobber(&from, &dir.path().join("b.bin")).unwrap_err();
        assert!(error.to_string().contains("被其他程序占用"), "{error}");
        drop(scanner);
        assert_eq!(std::fs::read(&from).unwrap(), b"next", "失败时临时文件原样保留");
        assert!(!dir.path().join("b.bin").exists());
    }

    #[test]
    fn sparse_files_take_high_offset_writes_without_filling_the_gap_and_can_be_made_ordinary_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = File::options().create_new(true).read(true).write(true).open(dir.path().join("big.swoop")).unwrap();
        if set_sparse(&file, true).is_err() {
            // FAT32、exFAT 等不支持稀疏文件的卷：引擎在那里退回普通预分配。
            return;
        }
        let size = 64u64 * 1024 * 1024 * 1024;
        file.set_len(size).unwrap();
        file.seek_write(b"tail", size - 4).unwrap();
        let metadata = file.metadata().unwrap();
        assert_eq!(metadata.len(), size);
        assert_ne!(metadata.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE, 0);
        // 取消稀疏会把空洞全部分配出来，只对写满的文件做。
        file.set_len(4).unwrap();
        file.seek_write(b"done", 0).unwrap();
        set_sparse(&file, false).unwrap();
        assert_eq!(file.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE, 0);
    }
}
