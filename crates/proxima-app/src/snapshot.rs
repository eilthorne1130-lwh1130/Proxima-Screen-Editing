//! Immutable snapshot of a source screenshot file, used to detect external
//! modification before atomically replacing the file on Save.

use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSnapshot {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub mode: u32,
    pub sha256_hex: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("文件不是普通文件：{0}")]
    NotRegular(String),
    #[error("拒绝通过符号链接访问：{0}")]
    Symlink(String),
    #[error("文件超过大小上限（{limit} 字节）：{path}")]
    TooLarge { path: String, limit: usize },
    #[error("文件已被外部修改：{0}")]
    Changed(String),
    #[error("无法读取文件 {path}：{source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// Open a file without following a final symlink and without blocking on a
/// FIFO that may have replaced the path after the `lstat` check.
fn open_nofollow_nonblocking(path: &Path) -> std::io::Result<File> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(flags);
    opts.open(path)
}

/// Reads a regular, non-symlink file up to `max_bytes`, returning its contents
/// and a consistent snapshot of the opened inode. Refuses partial reads that
/// disagree with the file size or metadata changes during the read.
pub fn capture_file(
    path: &Path,
    max_bytes: usize,
) -> Result<(FileSnapshot, Vec<u8>), SnapshotError> {
    let display = || path.display().to_string();
    let lmeta = fs::symlink_metadata(path).map_err(|source| SnapshotError::Io {
        path: display(),
        source,
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(SnapshotError::Symlink(display()));
    }
    if !lmeta.file_type().is_file() {
        return Err(SnapshotError::NotRegular(display()));
    }
    if lmeta.len() > max_bytes as u64 {
        return Err(SnapshotError::TooLarge {
            path: display(),
            limit: max_bytes,
        });
    }

    let mut file = match open_nofollow_nonblocking(path) {
        Ok(file) => file,
        Err(source) if source.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(SnapshotError::Symlink(display()));
        }
        Err(source) => {
            return Err(SnapshotError::Io {
                path: display(),
                source,
            });
        }
    };
    let meta = file.metadata().map_err(|source| SnapshotError::Io {
        path: display(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(SnapshotError::NotRegular(display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(SnapshotError::TooLarge {
            path: display(),
            limit: max_bytes,
        });
    }
    // Same inode as the lstat result: if it changed between calls, report it.
    if meta.dev() != lmeta.dev() || meta.ino() != lmeta.ino() {
        return Err(SnapshotError::Changed("文件在读取前被替换".to_owned()));
    }

    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| SnapshotError::Io {
            path: display(),
            source,
        })?;
    if bytes.len() as u64 > max_bytes as u64 {
        return Err(SnapshotError::TooLarge {
            path: display(),
            limit: max_bytes,
        });
    }
    if bytes.len() as u64 != meta.len() {
        return Err(SnapshotError::Changed(format!(
            "读取长度 {} 与文件大小 {} 不一致",
            bytes.len(),
            meta.len()
        )));
    }
    // Catch in-place writes that keep the same length but change mtime/permissions
    // while we were reading.
    let meta_after = file.metadata().map_err(|source| SnapshotError::Io {
        path: display(),
        source,
    })?;
    if meta_after.dev() != meta.dev()
        || meta_after.ino() != meta.ino()
        || meta_after.len() != meta.len()
        || meta_after.mtime() != meta.mtime()
        || meta_after.mtime_nsec() != meta.mtime_nsec()
        || (meta_after.mode() & 0o7777) != (meta.mode() & 0o7777)
    {
        return Err(SnapshotError::Changed("文件在读取期间被修改".to_owned()));
    }

    let snapshot = FileSnapshot {
        dev: meta_after.dev(),
        ino: meta_after.ino(),
        len: meta_after.len(),
        mtime_sec: meta_after.mtime(),
        mtime_nsec: meta_after.mtime_nsec(),
        mode: meta_after.mode() & 0o7777,
        sha256_hex: sha256_hex(&bytes),
    };
    Ok((snapshot, bytes))
}

/// Verify that `path` still refers to the same regular, unmodified file as the
/// snapshot. Any metadata or content difference (including deletion) is an
/// error; the caller must not overwrite the file in that case.
pub fn verify_file(
    path: &Path,
    snapshot: &FileSnapshot,
    max_bytes: usize,
) -> Result<(), SnapshotError> {
    let lmeta = fs::symlink_metadata(path).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            SnapshotError::Changed("原文件已被删除或移动".to_owned())
        } else {
            SnapshotError::Io {
                path: path.display().to_string(),
                source,
            }
        }
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(SnapshotError::Changed("原路径已变成符号链接".to_owned()));
    }
    if !lmeta.file_type().is_file() {
        return Err(SnapshotError::Changed("原路径不再是普通文件".to_owned()));
    }
    if lmeta.dev() != snapshot.dev
        || lmeta.ino() != snapshot.ino
        || lmeta.len() != snapshot.len
        || lmeta.mtime() != snapshot.mtime_sec
        || lmeta.mtime_nsec() != snapshot.mtime_nsec
        || (lmeta.mode() & 0o7777) != snapshot.mode
    {
        return Err(SnapshotError::Changed(
            "元数据（inode/大小/时间/权限）已变化".to_owned(),
        ));
    }
    // Re-open without following symlinks and compare the full metadata set
    // again; this also checks the content hash.
    let (current, _) = capture_file(path, max_bytes)?;
    if current.sha256_hex != snapshot.sha256_hex {
        return Err(SnapshotError::Changed("内容哈希已变化".to_owned()));
    }
    if current != *snapshot {
        return Err(SnapshotError::Changed(
            "元数据（inode/大小/时间/权限）已变化".to_owned(),
        ));
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    fn write_mode(path: &Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).expect("write");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn capture_rejects_symlink_and_non_regular_files() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real.png");
        write_mode(&real, b"data", 0o644);
        let link = tmp.path().join("link.png");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            capture_file(&link, 1024),
            Err(SnapshotError::Symlink(_))
        ));
        let dir = tmp.path().join("dir");
        fs::create_dir(&dir).unwrap();
        assert!(matches!(
            capture_file(&dir, 1024),
            Err(SnapshotError::NotRegular(_))
        ));
        assert!(matches!(
            capture_file(Path::new("/dev/null"), 1024),
            Err(SnapshotError::NotRegular(_))
        ));
    }

    #[test]
    fn capture_enforces_size_limit_and_boundary() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("shot.png");
        write_mode(&path, b"0123456789", 0o644);
        assert!(matches!(
            capture_file(&path, 9),
            Err(SnapshotError::TooLarge { limit: 9, .. })
        ));
        let (snap, bytes) = capture_file(&path, 10).expect("exact boundary");
        assert_eq!(snap.len, 10);
        assert_eq!(bytes, b"0123456789");
        capture_file(&path, usize::MAX).expect("usize::MAX cap must not overflow");

        let empty = tmp.path().join("empty.png");
        write_mode(&empty, b"", 0o644);
        let (snap, bytes) = capture_file(&empty, 0).expect("zero-byte file with zero cap");
        assert_eq!(snap.len, 0);
        assert!(bytes.is_empty());
    }

    #[test]
    fn capture_keeps_nanosecond_mtime_and_unicode_name() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("截图 结果 #1% 测试.png");
        write_mode(&path, b"png bytes", 0o640);
        let mtime = SystemTime::UNIX_EPOCH
            + Duration::from_secs(1_700_000_000)
            + Duration::from_nanos(123_456_789);
        let file = File::options().write(true).open(&path).unwrap();
        file.set_times(FileTimes::new().set_modified(mtime))
            .unwrap();
        drop(file);
        let sys = fs::metadata(&path).unwrap();
        let (snap, _) = capture_file(&path, 1024).unwrap();
        assert_eq!(snap.mtime_sec, sys.mtime());
        assert_eq!(snap.mtime_nsec, sys.mtime_nsec());
        assert_eq!(snap.mode, 0o640);
        assert_eq!(snap.sha256_hex, sha256_hex(b"png bytes"));
        verify_file(&path, &snap, 1024).expect("unchanged file verifies");
    }

    #[test]
    fn verify_detects_deletion_truncation_append_and_chmod() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("shot.png");
        write_mode(&path, b"original bytes", 0o644);
        let (snap, _) = capture_file(&path, 1024).unwrap();

        // chmod / permission change
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            verify_file(&path, &snap, 1024),
            Err(SnapshotError::Changed(_))
        ));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        // truncation
        fs::write(&path, b"short").unwrap();
        assert!(matches!(
            verify_file(&path, &snap, 1024),
            Err(SnapshotError::Changed(_))
        ));

        // same-length in-place modification with the original mtime restored:
        // the content hash must catch it.
        write_mode(&path, b"original bytes", 0o644);
        let (snap, _) = capture_file(&path, 1024).unwrap();
        fs::write(&path, b"ORIGINAL BYTES").unwrap();
        let orig_time = SystemTime::UNIX_EPOCH
            + Duration::from_secs(snap.mtime_sec as u64)
            + Duration::from_nanos(snap.mtime_nsec as u64);
        let file = File::options().write(true).open(&path).unwrap();
        file.set_times(FileTimes::new().set_modified(orig_time))
            .unwrap();
        drop(file);
        if let Ok((restored, _)) = capture_file(&path, 1024) {
            if restored == snap {
                // Some filesystems cannot restore nanosecond mtimes exactly;
                // only assert the hash path when metadata was restored.
                fs::remove_file(&path).unwrap();
                assert!(matches!(
                    verify_file(&path, &snap, 1024),
                    Err(SnapshotError::Changed(_))
                ));
                return;
            }
        }
        let err = verify_file(&path, &snap, 1024).unwrap_err();
        assert!(
            matches!(err, SnapshotError::Changed(ref m) if m.contains("哈希") || m.contains("元数据")),
            "unexpected: {err}"
        );

        // deletion
        let (snap, _) = capture_file(&path, 1024).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(matches!(
            verify_file(&path, &snap, 1024),
            Err(SnapshotError::Changed(_))
        ));
    }

    #[test]
    fn verify_detects_replacement_with_identical_content_and_symlink() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("shot.png");
        write_mode(&path, b"same bytes", 0o644);
        let (snap, _) = capture_file(&path, 1024).unwrap();

        // Replace with a new inode with identical bytes and mode/mtime.
        let replacement = tmp.path().join("replacement.png");
        write_mode(&replacement, b"same bytes", 0o644);
        let meta = fs::metadata(&path).unwrap();
        let orig_time = SystemTime::UNIX_EPOCH
            + Duration::from_secs(meta.mtime() as u64)
            + Duration::from_nanos(meta.mtime_nsec() as u64);
        let f = File::options().write(true).open(&replacement).unwrap();
        f.set_times(FileTimes::new().set_modified(orig_time))
            .unwrap();
        drop(f);
        fs::rename(&replacement, &path).unwrap();
        assert!(matches!(
            verify_file(&path, &snap, 1024),
            Err(SnapshotError::Changed(_))
        ));

        // Symlink at the source path.
        let victim = tmp.path().join("victim.png");
        write_mode(&victim, b"same bytes", 0o644);
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        assert!(matches!(
            verify_file(&path, &snap, 1024),
            Err(SnapshotError::Changed(_))
        ));
    }
}
