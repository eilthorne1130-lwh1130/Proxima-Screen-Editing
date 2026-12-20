//! Compile-time embedded UI assets and their private runtime extraction.

use crate::paths;
use rustix::fs::{Mode, OFlags};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

include!(concat!(env!("OUT_DIR"), "/ui_assets.rs"));

#[derive(Debug, thiserror::Error)]
pub enum UiAssetError {
    #[error("UI 资源路径非法：{0}")]
    BadPath(String),
    #[error("无法解包 UI 资源到 {path}：{source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("UI 资源目录不安全：{0}")]
    Unsafe(String),
}

fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn io_error(path: &Path, source: impl Into<std::io::Error>) -> UiAssetError {
    UiAssetError::Io {
        path: path.to_path_buf(),
        source: source.into(),
    }
}

/// Hash of all embedded files (names and bytes), independent of order.
pub fn ui_asset_hash() -> String {
    let mut files: Vec<&(&str, &[u8])> = UI_FILES.iter().collect();
    files.sort_by(|a, b| a.0.cmp(b.0));
    let mut h = Sha256::new();
    for (name, data) in files {
        h.update((name.len() as u64).to_le_bytes());
        h.update(name.as_bytes());
        h.update((data.len() as u64).to_le_bytes());
        h.update(data);
    }
    hex::encode(h.finalize())
}

/// Extract the embedded UI into `<base>/ui-<hash8>/` with private permissions.
/// Existing identical files are left untouched (mode tightened to 0600);
/// mismatching files are replaced. Older `ui-*` directories are removed.
pub fn extract_ui(base: &Path) -> Result<PathBuf, UiAssetError> {
    if UI_FILES.is_empty() {
        return Err(UiAssetError::Unsafe("没有嵌入的 UI 资源".to_owned()));
    }
    let hash = ui_asset_hash();
    let dir = paths::ui_asset_dir(base, &hash[..8.min(hash.len())]);
    paths::prepare_private_dir(&dir).map_err(|e| UiAssetError::Unsafe(e.to_string()))?;
    ensure_not_symlink(&dir)?;
    let uid = current_uid();

    for (rel, data) in UI_FILES {
        let safe_rel = validate_rel(rel)?;
        let target = dir.join(&safe_rel);
        if let Some(parent) = target.parent() {
            paths::prepare_private_dir(parent).map_err(|e| UiAssetError::Unsafe(e.to_string()))?;
            ensure_not_symlink(parent)?;
        }
        let mut needs_write = true;
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(UiAssetError::Unsafe(format!(
                        "目标不是普通文件：{}",
                        target.display()
                    )));
                }
                if meta.uid() != uid {
                    return Err(UiAssetError::Unsafe(format!(
                        "目标不属于当前用户：{}",
                        target.display()
                    )));
                }
                if meta.len() == data.len() as u64 && read_matches(&target, data, uid)? {
                    if meta.mode() & 0o7777 != 0o600 {
                        let fd = rustix::fs::open(
                            &target,
                            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                            Mode::empty(),
                        )
                        .map_err(|e| io_error(&target, e))?;
                        rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600))
                            .map_err(|e| io_error(&target, e))?;
                    }
                    needs_write = false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(&target, source)),
        }
        if !needs_write {
            continue;
        }

        // O_NOFOLLOW + post-open checks close the symlink/FIFO swap window;
        // NONBLOCK prevents a swapped-in FIFO from hanging this process.
        let flags = OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::TRUNC
            | OFlags::CLOEXEC
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK;
        let fd = rustix::fs::open(&target, flags, Mode::from_raw_mode(0o600))
            .map_err(|e| io_error(&target, e))?;
        let mut file = File::from(fd);
        let meta = file.metadata().map_err(|e| io_error(&target, e))?;
        if !meta.file_type().is_file() || meta.uid() != uid {
            return Err(UiAssetError::Unsafe(format!(
                "目标不是当前用户的普通文件：{}",
                target.display()
            )));
        }
        rustix::fs::fchmod(&file, Mode::from_raw_mode(0o600)).map_err(|e| io_error(&target, e))?;
        file.write_all(data).map_err(|e| io_error(&target, e))?;
        file.flush().map_err(|e| io_error(&target, e))?;
    }

    if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
        cleanup_extracted_ui_except(base, Some(name));
    }
    Ok(dir)
}

/// Verify an existing target has the expected bytes, opening it with
/// `O_NOFOLLOW` and rejecting a non-regular or foreign-owned inode.
fn read_matches(path: &Path, expected: &[u8], uid: u32) -> Result<bool, UiAssetError> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|e| io_error(path, e))?;
    let mut file = File::from(fd);
    let meta = file.metadata().map_err(|e| io_error(path, e))?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(UiAssetError::Unsafe(format!(
            "目标不是当前用户的普通文件：{}",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(expected.len());
    file.read_to_end(&mut bytes)
        .map_err(|e| io_error(path, e))?;
    Ok(bytes == expected)
}

/// Remove extracted UI directories (`ui-*`) from the private runtime base.
/// Only called after the Quickshell child has exited.
pub fn cleanup_extracted_ui(base: &Path) {
    cleanup_extracted_ui_except(base, None);
}

fn cleanup_extracted_ui_except(base: &Path, keep: Option<&str>) {
    let uid = current_uid();
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if !name.starts_with("ui-") || keep == Some(name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() && meta.uid() == uid {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn ensure_not_symlink(path: &Path) -> Result<(), UiAssetError> {
    let meta = fs::symlink_metadata(path).map_err(|source| UiAssetError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(UiAssetError::Unsafe(path.display().to_string()));
    }
    Ok(())
}

fn validate_rel(rel: &str) -> Result<PathBuf, UiAssetError> {
    let path = Path::new(rel);
    if rel.is_empty() || rel.contains('\0') || path.is_absolute() {
        return Err(UiAssetError::BadPath(rel.to_owned()));
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            _ => return Err(UiAssetError::BadPath(rel.to_owned())),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(UiAssetError::BadPath(rel.to_owned()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn rejects_traversal_paths() {
        assert!(validate_rel("../etc/passwd").is_err());
        assert!(validate_rel("/abs").is_err());
        assert!(validate_rel("a/../../b").is_err());
        assert!(validate_rel("").is_err());
        assert!(validate_rel(".").is_err());
        assert!(validate_rel("nul\0byte").is_err());
        assert!(validate_rel("a/b.qml").is_ok());
    }

    #[test]
    fn extracts_ui_once_and_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = extract_ui(tmp.path()).expect("extract");
        assert!(dir.starts_with(tmp.path()));
        assert!(dir.join("shell.qml").is_file());
        // every extracted file is 0600 and every directory is 0700
        for (rel, data) in UI_FILES {
            let path = dir.join(validate_rel(rel).expect("rel"));
            let meta = fs::metadata(&path).expect("file meta");
            assert_eq!(meta.len() as usize, data.len());
            assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{rel}");
        }
        let again = extract_ui(tmp.path()).expect("extract twice");
        assert_eq!(dir, again);
        let mode = fs::metadata(&dir).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn tightens_permissions_of_matching_files_and_removes_stale_dirs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = extract_ui(tmp.path()).expect("extract");
        let target = dir.join("shell.qml");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).expect("loosen");
        let stale = tmp.path().join("ui-deadbeef");
        fs::create_dir(&stale).expect("stale dir");
        fs::write(stale.join("old.qml"), b"old").expect("stale file");
        // Symlinked stale dir must be left alone, not followed or removed.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).expect("outside");
        let linked = tmp.path().join("ui-cafebabe");
        symlink(&outside, &linked).expect("symlink");

        let again = extract_ui(tmp.path()).expect("extract again");
        assert_eq!(again, dir);
        let mode = fs::metadata(&target).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!stale.exists(), "stale extracted UI dir should be removed");
        assert!(fs::symlink_metadata(&linked)
            .expect("link")
            .file_type()
            .is_symlink());
        assert!(outside.is_dir());
    }

    #[test]
    fn refuses_symlink_or_non_file_targets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = paths::ui_asset_dir(tmp.path(), &ui_asset_hash()[..8]);
        paths::prepare_private_dir(&dir).expect("dir");
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, b"secret").expect("outside");
        // Replace the top-level shell.qml with a symlink to an outside file.
        symlink(&outside, dir.join("shell.qml")).expect("symlink target");
        let err = extract_ui(tmp.path()).expect_err("symlink target must fail");
        assert!(matches!(err, UiAssetError::Unsafe(_)), "{err:?}");
        assert_eq!(fs::read(&outside).expect("outside intact"), b"secret");

        // A symlinked UI directory itself must be rejected as well.
        let tmp2 = tempfile::tempdir().expect("tempdir2");
        let outside_dir = tmp2.path().join("outside-dir");
        fs::create_dir(&outside_dir).expect("outside dir");
        symlink(
            &outside_dir,
            paths::ui_asset_dir(tmp2.path(), &ui_asset_hash()[..8]),
        )
        .expect("symlink dir");
        let err = extract_ui(tmp2.path()).expect_err("symlink dir must fail");
        assert!(matches!(err, UiAssetError::Unsafe(_)), "{err:?}");
        assert!(fs::read_dir(&outside_dir)
            .expect("outside dir intact")
            .next()
            .is_none());
    }

    #[test]
    fn cleanup_never_follows_symlinks_or_removes_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let regular = tmp.path().join("ui-file");
        fs::write(&regular, b"keep").expect("file");
        let other = tmp.path().join("logs");
        fs::create_dir(&other).expect("other");
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).expect("outside");
        let link = tmp.path().join("ui-link");
        symlink(&outside, &link).expect("link");
        let stale = tmp.path().join("ui-12345678");
        fs::create_dir(&stale).expect("stale");
        fs::write(stale.join("x"), b"x").expect("stale content");

        cleanup_extracted_ui(tmp.path());
        assert!(regular.is_file());
        assert!(other.is_dir());
        assert!(fs::symlink_metadata(&link)
            .expect("link")
            .file_type()
            .is_symlink());
        assert!(outside.is_dir());
        assert!(!stale.exists());
    }

    #[test]
    fn hash_is_stable_and_order_independent_shape() {
        let hash = ui_asset_hash();
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(hash, ui_asset_hash());
        assert!(!UI_FILES.is_empty());
    }
}
