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

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::fs::{FileExt, MetadataExt};

    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;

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
