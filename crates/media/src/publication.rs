//! One-shot, fingerprint-checked publication of completed media files.
use std::{
    fs::{self, File, Metadata},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use tempfile::TempPath;
use tokio_util::sync::CancellationToken;

use crate::MediaError;

struct Fingerprint {
    canonical_path: PathBuf,
    digest: [u8; 32],
    metadata: Metadata,
}

pub(crate) struct Publication {
    requested: PathBuf,
    target: PathBuf,
    parent_metadata: Metadata,
    original: Option<Fingerprint>,
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), MediaError> {
    if cancel.is_cancelled() {
        Err(MediaError::Cancelled)
    } else {
        Ok(())
    }
}

fn regular_path(path: &Path) -> Result<PathBuf, MediaError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(MediaError::UnsafeDestination);
    }
    Ok(fs::canonicalize(path)?)
}

fn same_identity(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        before.dev() == after.dev() && before.ino() == after.ino()
    }
    #[cfg(not(unix))]
    {
        before
            .created()
            .ok()
            .zip(after.created().ok())
            .is_some_and(|(before, after)| before == after)
    }
}

fn same_metadata(before: &Metadata, after: &Metadata) -> Result<bool, MediaError> {
    if !same_metadata_after_move(before, after)? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.ctime() != after.ctime() || before.ctime_nsec() != after.ctime_nsec() {
            return Ok(false);
        }
    }
    Ok(true)
}

// Moving a file can change ctime. Its identity, contents and write time must
// still match the file for which overwrite was authorized.
fn same_metadata_after_move(before: &Metadata, after: &Metadata) -> Result<bool, MediaError> {
    if !after.is_file()
        || after.file_type().is_symlink()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
        || before.created().ok() != after.created().ok()
        || !same_identity(before, after)
    {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // NTFS sets the archive bit on a file when it is renamed.
        const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
        if (before.file_attributes() ^ after.file_attributes()) & !FILE_ATTRIBUTE_ARCHIVE != 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn fingerprint(path: &Path, cancel: &CancellationToken) -> Result<Fingerprint, MediaError> {
    check_cancel(cancel)?;
    let canonical_path = regular_path(path)?;
    let mut file = File::open(path)?;
    let before = file.metadata()?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        check_cancel(cancel)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        bytes += count as u64;
    }
    let after = fs::symlink_metadata(path)?;
    if regular_path(path)? != canonical_path
        || before.len() != bytes
        || !same_metadata(&before, &after)?
    {
        return Err(MediaError::DestinationChanged);
    }
    Ok(Fingerprint {
        canonical_path,
        digest: hash.finalize().into(),
        metadata: after,
    })
}

fn check_fingerprint(path: &Path, expected: &Fingerprint) -> Result<(), MediaError> {
    if regular_path(path).map_err(|_| MediaError::DestinationChanged)? != expected.canonical_path
        || !same_metadata(
            &expected.metadata,
            &fs::symlink_metadata(path).map_err(|_| MediaError::DestinationChanged)?,
        )?
    {
        return Err(MediaError::DestinationChanged);
    }
    Ok(())
}

fn worker_error(_: tokio::task::JoinError) -> MediaError {
    MediaError::Io(std::io::Error::other("媒体文件校验线程失败"))
}

/// Atomic rename that never replaces an existing destination and leaves the
/// file's attributes alone.
#[cfg(windows)]
fn rename_noclobber(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (from, to) = (wide(from), wide(to));
    // Without MOVEFILE_REPLACE_EXISTING an existing destination fails the
    // call. tempfile's persist would first reset the attributes to NORMAL,
    // dropping the read-only/hidden state of a file being moved back.
    // SAFETY: both buffers are NUL-terminated and outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
fn rename_noclobber(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut path = TempPath::try_from_path(from)?;
    // A failed move must not delete the only copy of the file.
    path.disable_cleanup(true);
    path.persist_noclobber(to).map_err(|error| error.error)
}

/// Deletes the replaced file after the new output is installed.
fn remove_replaced(path: &Path) -> std::io::Result<()> {
    let mut attempt = 0;
    loop {
        let error = match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => error,
        };
        // The replaced file keeps its read-only attribute, which blocks
        // deletion on Windows.
        #[cfg(windows)]
        if error.kind() == ErrorKind::PermissionDenied
            && let Ok(metadata) = fs::metadata(path)
            && metadata.permissions().readonly()
        {
            let mut permissions = metadata.permissions();
            // Windows only: this clears FILE_ATTRIBUTE_READONLY, nothing else.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            if fs::set_permissions(path, permissions).is_ok() && fs::remove_file(path).is_ok() {
                return Ok(());
            }
        }
        // Scanners and indexers briefly hold a freshly renamed file open.
        attempt += 1;
        if attempt == 5 {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Moving the occupant aside needs DELETE access, which Windows refuses while
/// another program (a player, an editor) holds the file open without sharing
/// deletion. Find that out before downloading, not after.
#[cfg(windows)]
fn check_replaceable(path: &Path) -> Result<(), MediaError> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    const SHARE_ALL: u32 = 7;
    match fs::OpenOptions::new().access_mode(DELETE).share_mode(SHARE_ALL).open(path) {
        Ok(_) => Ok(()),
        // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
        Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => Err(MediaError::DestinationBusy),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(MediaError::DestinationChanged),
        Err(error) => Err(error.into()),
    }
}
#[cfg(not(windows))]
fn check_replaceable(_: &Path) -> Result<(), MediaError> {
    Ok(())
}

/// `canonicalize` yields verbatim `\\?\C:\…` paths on Windows. They stay the
/// internal identity, but FFmpeg arguments and paths shown to the user get the
/// ordinary form whenever it addresses the same file.
#[cfg(windows)]
pub(crate) fn display_path(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.into();
    };
    let (Prefix::VerbatimDisk(_), Some(text)) = (prefix.kind(), path.to_str()) else {
        return path.into();
    };
    let reserved = |name: &str| {
        let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.ends_with(|c: char| c.is_ascii_digit()))
    };
    // Long paths and names only the verbatim form can address keep the prefix.
    let plain = text.len() < 240
        && components.all(|component| match component {
            Component::RootDir => true,
            Component::Normal(name) => {
                name.to_str().is_some_and(|name| !name.ends_with(['.', ' ']) && !reserved(name))
            }
            _ => false,
        });
    if plain { PathBuf::from(&text[4..]) } else { path.into() }
}
#[cfg(not(windows))]
pub(crate) fn display_path(path: &Path) -> PathBuf {
    path.into()
}

/// The staged FFmpeg output. Deleted unless it is published.
pub(crate) struct Staged(Option<TempPath>);
impl Staged {
    pub fn path(&self) -> &Path {
        self.0.as_deref().expect("staged output")
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        let Some(path) = self.0.take().and_then(|path| path.keep().ok()) else {
            return;
        };
        if fs::remove_file(&path).is_ok() || !path.exists() {
            return;
        }
        // A killed FFmpeg can still hold its output for a moment on Windows
        // when the download future is dropped without awaiting the process.
        // Retry off-thread instead of leaving `.swoop-media-*.part` behind.
        std::thread::spawn(move || {
            for _ in 0..50 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if fs::remove_file(&path).is_ok() || !path.exists() {
                    return;
                }
            }
        });
    }
}

/// Owns a recovery *name*, never automatic deletion of the user's file.
struct RecoveryFile {
    path: PathBuf,
}

impl RecoveryFile {
    fn take(target: &Path) -> Result<Self, MediaError> {
        // Reserve a unique name and finish all fallible TempPath::keep work
        // before it can contain user data (notably Windows file attributes).
        let path = tempfile::Builder::new()
            .prefix(".swoop-media-recovery-")
            .suffix(".bak")
            .tempfile_in(target.parent().ok_or(MediaError::UnsafeDestination)?)?
            .into_temp_path()
            .keep()
            .map_err(|error| MediaError::Io(error.error))?;
        if let Err(error) = fs::rename(target, &path) {
            // The reserved file is still our empty placeholder.
            let _ = fs::remove_file(&path);
            return Err(if error.kind() == ErrorKind::NotFound {
                MediaError::DestinationChanged
            } else {
                error.into()
            });
        }
        Ok(Self { path })
    }

    fn verify(
        &self,
        expected: &Fingerprint,
        cancel: &CancellationToken,
    ) -> Result<Fingerprint, MediaError> {
        let moved = fingerprint(&self.path, cancel).map_err(|error| match error {
            MediaError::Cancelled => MediaError::Cancelled,
            _ => MediaError::DestinationChanged,
        })?;
        if moved.digest != expected.digest
            || !same_metadata_after_move(&expected.metadata, &moved.metadata)?
        {
            return Err(MediaError::DestinationChanged);
        }
        Ok(moved)
    }

    fn restore(self, target: &Path, reason: MediaError) -> MediaError {
        // A late-arriving target belongs to its writer and is never
        // overwritten; a failed move leaves the only copy of the user's file
        // under its recovery name.
        match rename_noclobber(&self.path, target) {
            Ok(()) => reason,
            Err(_) => MediaError::RecoveryRequired(display_path(&self.path)),
        }
    }

    /// Returns the recovery path when the replaced file is still there.
    /// Publication is the commit point: the output is installed, so a late
    /// cancel, a retained file whose identity/write metadata changed, or one
    /// that cannot be deleted is reported, never turned into a failed download.
    fn finish(self, verified: &Fingerprint, cancel: &CancellationToken) -> Option<PathBuf> {
        if cancel.is_cancelled()
            || check_fingerprint(&self.path, verified).is_err()
            || remove_replaced(&self.path).is_err()
        {
            return Some(display_path(&self.path));
        }
        None
    }
}

/// Keeps a finished output that cannot be installed at `target` next to it,
/// as `<name>.swoop-<id>.<ext>`, instead of deleting it with the staged file:
/// a live recording cannot be downloaded again. Never replaces a file.
fn keep_output(mut temporary: TempPath, target: &Path) -> Option<PathBuf> {
    let stem = target.file_stem().unwrap_or_default();
    for _ in 0..4 {
        let mut name = stem.to_os_string();
        name.push(format!(".swoop-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        if let Some(extension) = target.extension() {
            name.push(".");
            name.push(extension);
        }
        let kept = target.with_file_name(name);
        match temporary.persist_noclobber(&kept) {
            Ok(()) => return Some(kept),
            Err(error) => temporary = error.path,
        }
    }
    // Leave the staged file itself rather than delete the only copy.
    temporary.keep().ok()
}

impl Publication {
    pub async fn prepare(
        requested: PathBuf,
        overwrite: bool,
        cancel: CancellationToken,
    ) -> Result<Self, MediaError> {
        tokio::task::spawn_blocking(move || {
            check_cancel(&cancel)?;
            let requested = if requested.is_absolute() {
                requested
            } else {
                std::env::current_dir()?.join(requested)
            };
            let parent = requested.parent().ok_or(MediaError::UnsafeDestination)?;
            let canonical_parent = fs::canonicalize(parent)?;
            let parent_metadata = fs::metadata(&canonical_parent)?;
            if !parent_metadata.is_dir() {
                return Err(MediaError::UnsafeDestination);
            }
            let target =
                canonical_parent.join(requested.file_name().ok_or(MediaError::UnsafeDestination)?);
            let original = match fs::symlink_metadata(&requested) {
                Ok(_) if !overwrite => return Err(MediaError::DestinationExists),
                Ok(_) => {
                    let original = fingerprint(&requested, &cancel)?;
                    check_replaceable(&requested)?;
                    Some(original)
                }
                Err(error) if error.kind() == ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            if original
                .as_ref()
                .is_some_and(|value| value.canonical_path != target)
            {
                return Err(MediaError::DestinationChanged);
            }
            Ok(Self {
                requested,
                target,
                parent_metadata,
                original,
            })
        })
        .await
        .map_err(worker_error)?
    }

    fn parent(&self) -> &Path {
        self.target.parent().expect("resolved parent")
    }

    /// Reserves the file FFmpeg writes, next to the destination.
    pub fn stage(&self) -> std::io::Result<Staged> {
        let file = tempfile::Builder::new()
            .prefix(".swoop-media-")
            .suffix(".part")
            .tempfile_in(display_path(self.parent()))?;
        Ok(Staged(Some(file.into_temp_path())))
    }

    fn check_parent(&self) -> Result<(), MediaError> {
        let requested_parent = self.requested.parent().expect("resolved parent");
        let canonical =
            fs::canonicalize(requested_parent).map_err(|_| MediaError::DestinationChanged)?;
        let metadata = fs::metadata(&canonical).map_err(|_| MediaError::DestinationChanged)?;
        if canonical != self.parent()
            || !metadata.is_dir()
            || !same_identity(&self.parent_metadata, &metadata)
        {
            return Err(MediaError::DestinationChanged);
        }
        Ok(())
    }

    /// Installs the staged output. `Ok(Some(path))` means it is installed and
    /// the replaced file was kept at `path`.
    pub async fn publish(
        self,
        mut staged: Staged,
        cancel: CancellationToken,
    ) -> Result<Option<PathBuf>, MediaError> {
        let temporary = staged.0.take().expect("staged output");
        // Keep all potentially large hashes off the async runtime. Cancellation
        // is checked every 64 KiB, then immediately before publication.
        tokio::task::spawn_blocking(move || {
            check_cancel(&cancel)?;
            self.check_parent()?;
            if let Some(original) = &self.original {
                let replacement = fingerprint(&temporary, &cancel)?;
                let current =
                    fingerprint(&self.requested, &cancel).map_err(|error| match error {
                        MediaError::Cancelled => MediaError::Cancelled,
                        _ => MediaError::DestinationChanged,
                    })?;
                if current.canonical_path != original.canonical_path
                    || current.digest != original.digest
                    || !same_metadata(&original.metadata, &current.metadata)?
                {
                    return Err(MediaError::DestinationChanged);
                }
                self.check_parent()?;
                check_fingerprint(&self.requested, &current)?;
                check_fingerprint(&temporary, &replacement)?;
                check_cancel(&cancel)?;
                if current.digest == replacement.digest
                    && current.metadata.len() == replacement.metadata.len()
                {
                    // Identical output is complete without replacing the inode.
                    return Ok(None);
                }
                // A final path check followed by persist() is insufficient:
                // another application can atomically save between them. Move
                // the actual occupant aside first, then inspect what we moved.
                // A player that opened the old file after prepare() blocks the
                // move; the finished output is then kept under its own name.
                let recovery = match RecoveryFile::take(&self.target) {
                    Ok(recovery) => recovery,
                    Err(error) => {
                        return Err(match keep_output(temporary, &self.target) {
                            Some(kept) => MediaError::OutputKept(display_path(&kept)),
                            None => error,
                        });
                    }
                };
                let ready = (|| {
                    self.check_parent()?;
                    let moved = recovery.verify(original, &cancel)?;
                    check_fingerprint(&temporary, &replacement)?;
                    check_cancel(&cancel)?;
                    Ok(moved)
                })();
                let moved = match ready {
                    Ok(moved) => moved,
                    Err(error) => return Err(recovery.restore(&self.target, error)),
                };
                if let Err(error) = temporary.persist_noclobber(&self.target) {
                    let reason = if error.error.kind() == ErrorKind::AlreadyExists {
                        MediaError::DestinationChanged
                    } else {
                        MediaError::Io(error.error)
                    };
                    return Err(recovery.restore(&self.target, reason));
                }
                return Ok(recovery.finish(&moved, &cancel));
            } else {
                // Authorization never applies to a file that appeared later.
                check_cancel(&cancel)?;
                temporary.persist_noclobber(&self.target).map_err(|error| {
                    if error.error.kind() == ErrorKind::AlreadyExists {
                        MediaError::DestinationExists
                    } else {
                        MediaError::Io(error.error)
                    }
                })?;
            }
            Ok(None)
        })
        .await
        .map_err(worker_error)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stage(dir: &Path, bytes: &[u8]) -> TempPath {
        let file = tempfile::NamedTempFile::new_in(dir)
            .unwrap()
            .into_temp_path();
        fs::write(&file, bytes).unwrap();
        file
    }
    fn staged(dir: &Path, bytes: &[u8]) -> Staged {
        Staged(Some(stage(dir, bytes)))
    }
    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".swoop-media-"))
            .collect()
    }

    #[tokio::test]
    async fn read_only_originals_are_replaced_without_leaving_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        let mut permissions = fs::metadata(&target).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&target, permissions).unwrap();
        let publication = Publication::prepare(target.clone(), true, CancellationToken::new()).await.unwrap();
        let staged = publication.stage().unwrap();
        fs::write(staged.path(), b"replacement").unwrap();
        // The installed output is the result; the replaced read-only file is
        // deleted instead of failing the finished download.
        assert_eq!(publication.publish(staged, CancellationToken::new()).await.unwrap(), None);
        assert_eq!(fs::read(&target).unwrap(), b"replacement");
        assert_eq!(leftovers(dir.path()), Vec::<String>::new());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn rollback_keeps_the_original_file_attributes() {
        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
            SetFileAttributesW,
        };
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        let wide: Vec<u16> = target.as_os_str().encode_wide().chain([0]).collect();
        let set = |attributes| assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), attributes) }, 0);
        set(FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN);
        let before = fs::metadata(&target).unwrap().file_attributes();
        assert_eq!(before, FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN);
        let cancel = CancellationToken::new();
        let publication = Publication::prepare(target.clone(), true, cancel.clone()).await.unwrap();
        let recovery = RecoveryFile::take(&target).unwrap();
        recovery.verify(publication.original.as_ref().unwrap(), &cancel).unwrap();
        assert!(matches!(recovery.restore(&target, MediaError::Cancelled), MediaError::Cancelled));
        assert_eq!(fs::read(&target).unwrap(), b"original");
        // Only the archive bit, which NTFS sets on every rename, may differ.
        assert_eq!(fs::metadata(&target).unwrap().file_attributes() & !FILE_ATTRIBUTE_ARCHIVE, before);
        assert_eq!(leftovers(dir.path()), Vec::<String>::new());
        set(FILE_ATTRIBUTE_NORMAL);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_occupied_overwrite_target_is_reported_before_downloading() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        // A player keeps the file open for reading without sharing deletion.
        let player = fs::OpenOptions::new().read(true).share_mode(1).open(&target).unwrap();
        assert!(matches!(
            Publication::prepare(target.clone(), true, CancellationToken::new()).await,
            Err(MediaError::DestinationBusy)
        ));
        drop(player);
        Publication::prepare(target.clone(), true, CancellationToken::new()).await.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"original");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn output_is_kept_when_the_old_file_is_opened_during_the_download() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("show.mp4");
        fs::write(&target, b"yesterday").unwrap();
        let publication = Publication::prepare(target.clone(), true, CancellationToken::new()).await.unwrap();
        let staged = publication.stage().unwrap();
        fs::write(staged.path(), b"recording").unwrap();
        // A player opens the old file after the start-of-download check.
        let player = fs::OpenOptions::new().read(true).share_mode(1).open(&target).unwrap();
        let result = publication.publish(staged, CancellationToken::new()).await;
        drop(player);
        let Err(MediaError::OutputKept(kept)) = result else {
            panic!("expected the output to be kept, got {result:?}");
        };
        assert_eq!(fs::read(&kept).unwrap(), b"recording");
        assert_eq!(fs::canonicalize(kept.parent().unwrap()).unwrap(), fs::canonicalize(dir.path()).unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"yesterday");
        assert_eq!(leftovers(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_kept_output_gets_its_own_name_and_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("show.mp4");
        fs::write(&target, b"yesterday").unwrap();
        let mut kept = Vec::new();
        for bytes in [b"first".as_slice(), b"second"] {
            let path = keep_output(stage(dir.path(), bytes), &target).unwrap();
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("show.swoop-") && name.ends_with(".mp4"), "{name}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
            kept.push(path);
        }
        assert_ne!(kept[0], kept[1]);
        assert_eq!(fs::read(&target).unwrap(), b"yesterday");
    }

    #[tokio::test]
    async fn staged_output_is_removed_once_a_killed_writer_releases_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        let publication = Publication::prepare(target, false, CancellationToken::new()).await.unwrap();
        let staged = publication.stage().unwrap();
        let path = staged.path().to_path_buf();
        assert!(!path.to_string_lossy().starts_with(r"\\?\"), "FFmpeg receives an ordinary path");
        // FFmpeg opens its output without sharing deletion.
        let mut writer = fs::OpenOptions::new();
        writer.write(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut writer, 1);
        let writer = writer.open(&path).unwrap();
        drop(staged);
        #[cfg(windows)]
        assert!(path.exists(), "the open handle blocks deletion on Windows");
        drop(writer);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while path.exists() {
            assert!(std::time::Instant::now() < deadline, "staged output was left behind");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_paths_are_simplified_only_when_the_plain_form_is_equivalent() {
        for (verbatim, plain) in [
            (r"\\?\C:\Users\me\Videos\movie.mp4", r"C:\Users\me\Videos\movie.mp4"),
            (r"\\?\D:\", r"D:\"),
            (r"\\?\C:\dir\NUL.txt", r"\\?\C:\dir\NUL.txt"),
            (r"\\?\C:\dir\com1", r"\\?\C:\dir\com1"),
            (r"\\?\C:\dir\trailing.", r"\\?\C:\dir\trailing."),
            (r"\\?\UNC\server\share\movie.mp4", r"\\?\UNC\server\share\movie.mp4"),
            (r"C:\already\plain.mp4", r"C:\already\plain.mp4"),
        ] {
            assert_eq!(display_path(Path::new(verbatim)), Path::new(plain));
        }
        let long = format!(r"\\?\C:\{}\movie.mp4", "d".repeat(240));
        assert_eq!(display_path(Path::new(&long)), Path::new(&long));
    }
    #[tokio::test]
    async fn explicit_overwrite_is_checked_and_identical_content_preserves_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        assert!(matches!(
            Publication::prepare(target.clone(), false, CancellationToken::new()).await,
            Err(MediaError::DestinationExists)
        ));
        let before = fs::metadata(&target).unwrap();
        let publication = Publication::prepare(target.clone(), true, CancellationToken::new())
            .await
            .unwrap();
        publication
            .publish(staged(dir.path(), b"original"), CancellationToken::new())
            .await
            .unwrap();
        assert!(same_metadata(&before, &fs::metadata(&target).unwrap()).unwrap());
        let publication = Publication::prepare(target.clone(), true, CancellationToken::new())
            .await
            .unwrap();
        publication
            .publish(staged(dir.path(), b"replacement"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(fs::read(target).unwrap(), b"replacement");
    }
    #[tokio::test]
    async fn changed_late_and_cancelled_destinations_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        for existed in [false, true] {
            if existed {
                fs::write(&target, b"original").unwrap();
            }
            let publication = Publication::prepare(target.clone(), true, CancellationToken::new())
                .await
                .unwrap();
            fs::write(&target, b"user edit").unwrap();
            let result = publication
                .publish(staged(dir.path(), b"replacement"), CancellationToken::new())
                .await;
            assert!(matches!(
                result,
                Err(MediaError::DestinationExists) | Err(MediaError::DestinationChanged)
            ));
            assert_eq!(fs::read(&target).unwrap(), b"user edit");
        }
        let publication = Publication::prepare(target.clone(), true, CancellationToken::new())
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            publication
                .publish(staged(dir.path(), b"replacement"), cancel.clone())
                .await,
            Err(MediaError::Cancelled)
        ));
        assert!(matches!(
            Publication::prepare(target.clone(), true, cancel).await,
            Err(MediaError::Cancelled)
        ));
        assert_eq!(fs::read(target).unwrap(), b"user edit");
    }

    #[tokio::test]
    async fn moved_occupant_is_verified_even_if_saved_after_the_last_path_check() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        let cancel = CancellationToken::new();
        let publication = Publication::prepare(target.clone(), true, cancel.clone())
            .await
            .unwrap();
        let original = publication.original.as_ref().unwrap();
        check_fingerprint(&target, original).unwrap();
        let user_save = stage(dir.path(), b"user atomic save");
        fs::rename(&user_save, &target).unwrap();
        // Exercise exactly the old check/rename race: the occupant moved to
        // recovery is the user's new file, not the authorized original inode.
        let recovery = RecoveryFile::take(&target).unwrap();
        let result = recovery.verify(original, &cancel);
        assert!(matches!(result, Err(MediaError::DestinationChanged)));
        assert!(matches!(
            recovery.restore(&target, MediaError::DestinationChanged),
            MediaError::DestinationChanged
        ));
        assert_eq!(fs::read(target).unwrap(), b"user atomic save");
    }

    #[tokio::test]
    async fn cancellation_after_move_restores_without_clobbering_a_late_save() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        for late_save in [false, true] {
            fs::write(&target, b"original").unwrap();
            let cancel = CancellationToken::new();
            let publication = Publication::prepare(target.clone(), true, cancel.clone())
                .await
                .unwrap();
            let recovery = RecoveryFile::take(&target).unwrap();
            // Rename-induced ctime changes alone must not reject the file.
            recovery
                .verify(publication.original.as_ref().unwrap(), &cancel)
                .unwrap();
            if late_save {
                fs::write(&target, b"late user save").unwrap();
            }
            cancel.cancel();
            assert!(matches!(
                recovery.verify(publication.original.as_ref().unwrap(), &cancel),
                Err(MediaError::Cancelled)
            ));
            let outcome = recovery.restore(&target, MediaError::Cancelled);
            if late_save {
                let MediaError::RecoveryRequired(path) = outcome else {
                    panic!("expected a retained recovery file, got {outcome:?}");
                };
                assert_eq!(fs::read(path).unwrap(), b"original");
                assert_eq!(fs::read(&target).unwrap(), b"late user save");
            } else {
                assert!(matches!(outcome, MediaError::Cancelled));
                assert_eq!(fs::read(&target).unwrap(), b"original");
            }
        }
    }

    #[tokio::test]
    async fn cancellation_after_commit_keeps_output_and_old_recovery_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        let cancel = CancellationToken::new();
        let publication = Publication::prepare(target.clone(), true, cancel.clone())
            .await
            .unwrap();
        let recovery = RecoveryFile::take(&target).unwrap();
        let recovery_path = recovery.path.clone();
        let moved = recovery
            .verify(publication.original.as_ref().unwrap(), &cancel)
            .unwrap();
        stage(dir.path(), b"completed")
            .persist_noclobber(&target)
            .unwrap();
        cancel.cancel();
        assert_eq!(recovery.finish(&moved, &cancel), Some(display_path(&recovery_path)));
        assert_eq!(fs::read(target).unwrap(), b"completed");
        assert_eq!(fs::read(recovery_path).unwrap(), b"original");
    }

    #[tokio::test]
    async fn a_changed_recovery_file_is_never_cleaned_up_after_commit() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        fs::write(&target, b"original").unwrap();
        let cancel = CancellationToken::new();
        let publication = Publication::prepare(target.clone(), true, cancel.clone())
            .await
            .unwrap();
        let recovery = RecoveryFile::take(&target).unwrap();
        let moved = recovery
            .verify(publication.original.as_ref().unwrap(), &cancel)
            .unwrap();
        stage(dir.path(), b"completed")
            .persist_noclobber(&target)
            .unwrap();
        fs::write(&recovery.path, b"user edited retained file").unwrap();
        let Some(path) = recovery.finish(&moved, &cancel) else {
            panic!("changed recovery file must be retained");
        };
        assert_eq!(fs::read(target).unwrap(), b"completed");
        assert_eq!(fs::read(path).unwrap(), b"user edited retained file");
    }

    #[tokio::test]
    async fn atomic_external_saves_are_never_discarded() {
        use std::{sync::mpsc, time::Duration};
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("movie.mp4");
        let writer_target = target.clone();
        let (tx, rx) = mpsc::channel::<(PathBuf, u64)>();
        let (ack_tx, ack_rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            while let Ok((source, delay)) = rx.recv() {
                let until = std::time::Instant::now() + Duration::from_micros(delay);
                while std::time::Instant::now() < until {
                    std::hint::spin_loop();
                }
                fs::rename(source, &writer_target).unwrap();
                ack_tx.send(()).unwrap();
            }
        });
        // This is a real filesystem race, without a publication test hook.
        // Deterministic tests above also cover the formerly vulnerable gap.
        for attempt in 0..2_000 {
            fs::write(&target, b"original").unwrap();
            let publication = Publication::prepare(target.clone(), true, CancellationToken::new())
                .await
                .unwrap();
            let downloaded = stage(dir.path(), b"downloaded");
            let user_save = stage(dir.path(), b"user edit");
            tx.send((user_save.to_path_buf(), attempt % 128)).unwrap();
            let result = publication
                .publish(Staged(Some(downloaded)), CancellationToken::new())
                .await;
            ack_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(
                fs::read(&target).unwrap(),
                b"user edit",
                "external atomic save was lost at attempt {attempt}: {result:?}"
            );
            match result {
                Ok(None) | Err(MediaError::DestinationChanged) => {}
                Ok(Some(path)) | Err(MediaError::RecoveryRequired(path)) => {
                    // A blocked rollback must preserve both versions.
                    assert_eq!(fs::read(&path).unwrap(), b"original");
                    fs::remove_file(path).unwrap();
                }
                Err(error) => panic!("unexpected publication error: {error:?}"),
            }
        }
        drop(tx);
        writer.join().unwrap();
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_directories_and_parent_replacement_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.mp4");
        fs::write(&real, b"user data").unwrap();
        let link = dir.path().join("linked.mp4");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            Publication::prepare(link, true, CancellationToken::new()).await,
            Err(MediaError::UnsafeDestination)
        ));
        assert!(matches!(
            Publication::prepare(dir.path().into(), true, CancellationToken::new()).await,
            Err(MediaError::UnsafeDestination)
        ));
        let parent = dir.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let publication =
            Publication::prepare(parent.join("movie.mp4"), true, CancellationToken::new())
                .await
                .unwrap();
        let temporary = stage(&parent, b"downloaded");
        fs::rename(&parent, dir.path().join("moved-parent")).unwrap();
        fs::create_dir(&parent).unwrap();
        assert!(matches!(
            publication
                .publish(Staged(Some(temporary)), CancellationToken::new())
                .await,
            Err(MediaError::DestinationChanged)
        ));
        assert!(!parent.join("movie.mp4").exists());
        assert_eq!(fs::read(real).unwrap(), b"user data");
    }

    #[tokio::test]
    async fn large_fingerprint_does_not_block_the_runtime_and_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("large.mp4");
        File::create(&target)
            .unwrap()
            .set_len(1024 * 1024 * 1024)
            .unwrap();
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(Publication::prepare(target.clone(), true, cancel.clone()));
        // This timer shares the single-thread runtime with prepare(). A sync
        // hash in the async task would prevent cancellation until completion.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(MediaError::Cancelled)));
        assert_eq!(fs::metadata(target).unwrap().len(), 1024 * 1024 * 1024);
    }
}
