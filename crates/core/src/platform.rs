//! 各平台文件系统行为的差异集中在这里，引擎其余部分不直接碰 Win32。
use std::fs::File;
use std::io;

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
