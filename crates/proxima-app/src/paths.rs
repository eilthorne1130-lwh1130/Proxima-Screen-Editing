//! Private runtime paths (socket, lock, sessions, extracted UI).

use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Application directory name under the XDG runtime directory.
pub const APP_DIR: &str = "proxima-screen-editing";
/// Unix socket file inside the app runtime directory.
pub const SOCKET_NAME: &str = "daemon.sock";
/// Single-instance lock file inside the app runtime directory.
pub const LOCK_NAME: &str = "daemon.lock";

const PRIVATE_MODE: u32 = 0o700;

#[derive(Debug, thiserror::Error)]
pub enum PathError {
    #[error("未设置 XDG_RUNTIME_DIR，无法创建私有运行时目录")]
    MissingRuntimeDir,
    #[error("XDG_RUNTIME_DIR 无效：{0}")]
    InvalidRuntimeDir(String),
    #[error("无法准备运行时目录 {path}：{source}")]
    Prepare {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("运行时目录 {0} 不属于当前用户或不是安全目录")]
    Unsafe(PathBuf),
}

/// Returns the private application runtime directory, creating it with mode
/// 0700 if needed and refusing symlinks or directories owned by another user.
pub fn runtime_base() -> Result<PathBuf, PathError> {
    let raw = std::env::var_os("XDG_RUNTIME_DIR").ok_or(PathError::MissingRuntimeDir)?;
    if raw.is_empty() {
        return Err(PathError::MissingRuntimeDir);
    }
    let xdg = strip_trailing_slashes(&PathBuf::from(raw));
    if !xdg.is_absolute() {
        return Err(PathError::InvalidRuntimeDir("不是绝对路径".to_owned()));
    }
    let meta = fs::symlink_metadata(&xdg)
        .map_err(|e| PathError::InvalidRuntimeDir(format!("无法读取：{e}")))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(PathError::InvalidRuntimeDir("不是普通目录".to_owned()));
    }
    let uid = rustix::process::getuid().as_raw();
    if meta.uid() != uid {
        return Err(PathError::Unsafe(xdg));
    }

    // Pin the runtime directory with O_PATH|O_NOFOLLOW so a swap after the
    // check above cannot redirect creation of the private app directory.
    let parent = open_path_dir(&xdg).map_err(|e| match e {
        Errno::LOOP | Errno::NOTDIR => PathError::InvalidRuntimeDir("不是普通目录".to_owned()),
        other => PathError::InvalidRuntimeDir(format!("无法打开：{}", std::io::Error::from(other))),
    })?;
    let opened = parent
        .metadata()
        .map_err(|e| PathError::InvalidRuntimeDir(format!("无法读取：{e}")))?;
    if !opened.is_dir() || opened.file_type().is_symlink() {
        return Err(PathError::InvalidRuntimeDir("不是普通目录".to_owned()));
    }
    if opened.uid() != uid {
        return Err(PathError::Unsafe(xdg));
    }
    if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
        return Err(PathError::InvalidRuntimeDir(
            "目录在检查期间被替换".to_owned(),
        ));
    }

    let base = xdg.join(APP_DIR);
    prepare_private_child(&parent, OsStr::new(APP_DIR), &base)?;
    Ok(base)
}

/// Returns `path` with trailing `/` removed (except for the root `/`).
/// Linux follows a final symlink when the path ends with `/`, even with
/// `O_NOFOLLOW`, so callers normalize before checking for symlinks.
fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(OsStr::from_bytes(&bytes[..end]))
}

fn open_path_dir(path: &Path) -> Result<File, Errno> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty())?;
    Ok(File::from(fd))
}

fn open_dir_nofollow(path: &Path) -> Result<File, Errno> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty())?;
    Ok(File::from(fd))
}

fn io_err(path: &Path, source: impl Into<std::io::Error>) -> PathError {
    PathError::Prepare {
        path: path.to_path_buf(),
        source: source.into(),
    }
}

/// Prepare `APP_DIR` below the pinned runtime directory using `openat`/
/// `mkdirat`, so path resolution stays anchored to the validated directory.
fn prepare_private_child(parent: &File, name: &OsStr, full_path: &Path) -> Result<(), PathError> {
    let uid = rustix::process::getuid().as_raw();
    let open_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut tightened_retry = false;
    loop {
        match rustix::fs::openat(parent, name, open_flags, Mode::empty()) {
            Ok(fd) => {
                let file = File::from(fd);
                let meta = file.metadata().map_err(|e| io_err(full_path, e))?;
                if !meta.is_dir() || meta.uid() != uid {
                    return Err(PathError::Unsafe(full_path.to_path_buf()));
                }
                if (meta.mode() & 0o7777) != PRIVATE_MODE {
                    file.set_permissions(Permissions::from_mode(PRIVATE_MODE))
                        .map_err(|e| io_err(full_path, e))?;
                }
                return Ok(());
            }
            Err(Errno::LOOP) | Err(Errno::NOTDIR) => {
                return Err(PathError::Unsafe(full_path.to_path_buf()))
            }
            Err(Errno::NOENT) => {
                match rustix::fs::mkdirat(parent, name, Mode::from_raw_mode(PRIVATE_MODE)) {
                    Ok(()) | Err(Errno::EXIST) => continue,
                    Err(e) => return Err(io_err(full_path, e)),
                }
            }
            Err(Errno::ACCESS) if !tightened_retry => {
                // An owned directory without read permission (e.g. 0300) can
                // still be validated through an O_PATH handle and tightened
                // relative to the pinned parent.
                tightened_retry = true;
                let path_flags =
                    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                let pfd = match rustix::fs::openat(parent, name, path_flags, Mode::empty()) {
                    Ok(fd) => fd,
                    Err(Errno::LOOP) | Err(Errno::NOTDIR) => {
                        return Err(PathError::Unsafe(full_path.to_path_buf()))
                    }
                    Err(e) => return Err(io_err(full_path, e)),
                };
                let pfile = File::from(pfd);
                let pmeta = pfile.metadata().map_err(|e| io_err(full_path, e))?;
                if !pmeta.is_dir() || pmeta.uid() != uid {
                    return Err(PathError::Unsafe(full_path.to_path_buf()));
                }
                rustix::fs::chmodat(
                    parent,
                    name,
                    Mode::from_raw_mode(PRIVATE_MODE),
                    AtFlags::empty(),
                )
                .map_err(|e| io_err(full_path, e))?;
            }
            Err(e) => return Err(io_err(full_path, e)),
        }
    }
}

pub fn socket_path(base: &Path) -> PathBuf {
    base.join(SOCKET_NAME)
}

pub fn lock_path(base: &Path) -> PathBuf {
    base.join(LOCK_NAME)
}

pub fn sessions_root(base: &Path) -> PathBuf {
    base.join("sessions")
}

pub fn session_dir(base: &Path, id: u64) -> PathBuf {
    sessions_root(base).join(id.to_string())
}

/// Returns `<base>/ui-<hash8>`. Invalid characters are replaced so hostile or
/// malformed input can never escape the runtime base directory.
pub fn ui_asset_dir(base: &Path, hash8: &str) -> PathBuf {
    let mut safe = String::new();
    for ch in hash8.chars().take(64) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            safe.push(ch);
        } else {
            safe.push('_');
        }
    }
    base.join(format!("ui-{safe}"))
}

/// Create `path` (and missing parents) as a 0700 non-symlink directory owned by
/// the current user; tighten permissions if it already exists.
pub fn prepare_private_dir(path: &Path) -> Result<(), PathError> {
    let normalized = strip_trailing_slashes(path);
    let path = normalized.as_path();
    if path.as_os_str().is_empty() {
        return Err(io_err(
            path,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径为空"),
        ));
    }
    if inspect_existing_dir(path)?.is_some() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_existing_parents(parent)?;
    }
    for _ in 0..3 {
        match DirBuilder::new().mode(PRIVATE_MODE).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_err(path, source)),
        }
        if inspect_existing_dir(path)?.is_some() {
            return Ok(());
        }
    }
    Err(io_err(
        path,
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "无法创建私有目录（路径反复消失）",
        ),
    ))
}

/// Create any missing ancestors of `parent`, leaving existing ancestors alone
/// (they may legitimately be root-owned such as `/tmp`).
fn ensure_existing_parents(parent: &Path) -> Result<(), PathError> {
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = parent.to_path_buf();
    loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_dir() {
                    break;
                }
                if meta.file_type().is_symlink()
                    && fs::metadata(&cur).map(|m| m.is_dir()).unwrap_or(false)
                {
                    break;
                }
                return Err(io_err(
                    &cur,
                    std::io::Error::new(std::io::ErrorKind::AlreadyExists, "父路径不是目录"),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur.clone());
                match cur.parent() {
                    Some(p) if !p.as_os_str().is_empty() => cur = p.to_path_buf(),
                    _ => break,
                }
            }
            Err(source) => return Err(io_err(&cur, source)),
        }
    }
    for dir in missing.into_iter().rev() {
        match DirBuilder::new().mode(PRIVATE_MODE).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(io_err(&dir, source)),
        }
        if inspect_existing_dir(&dir)?.is_none() {
            return Err(io_err(
                &dir,
                std::io::Error::new(std::io::ErrorKind::NotFound, "目录创建后消失"),
            ));
        }
    }
    Ok(())
}

/// Validate an existing final directory and tighten it to 0700. Returns
/// `Ok(None)` when the path does not exist.
fn inspect_existing_dir(path: &Path) -> Result<Option<()>, PathError> {
    let uid = rustix::process::getuid().as_raw();
    let lmeta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err(path, source)),
    };
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_dir() || lmeta.uid() != uid {
        return Err(PathError::Unsafe(path.to_path_buf()));
    }
    let file = match open_dir_nofollow(path) {
        Ok(file) => file,
        Err(Errno::LOOP) | Err(Errno::NOTDIR) => return Err(PathError::Unsafe(path.to_path_buf())),
        Err(Errno::ACCESS) => {
            // Owner removed read access; verify the entry again and tighten via
            // path, then reopen without following symlinks.
            let again = fs::symlink_metadata(path).map_err(|e| io_err(path, e))?;
            if again.file_type().is_symlink()
                || !again.file_type().is_dir()
                || again.uid() != uid
                || again.dev() != lmeta.dev()
                || again.ino() != lmeta.ino()
            {
                return Err(PathError::Unsafe(path.to_path_buf()));
            }
            fs::set_permissions(path, Permissions::from_mode(PRIVATE_MODE))
                .map_err(|e| io_err(path, e))?;
            open_dir_nofollow(path).map_err(|e| match e {
                Errno::LOOP | Errno::NOTDIR => PathError::Unsafe(path.to_path_buf()),
                other => io_err(path, other),
            })?
        }
        Err(e) => return Err(io_err(path, e)),
    };
    let meta = file.metadata().map_err(|e| io_err(path, e))?;
    if !meta.is_dir() || meta.uid() != uid {
        return Err(PathError::Unsafe(path.to_path_buf()));
    }
    if meta.dev() != lmeta.dev() || meta.ino() != lmeta.ino() {
        return Err(PathError::Unsafe(path.to_path_buf()));
    }
    if (meta.mode() & 0o7777) != PRIVATE_MODE {
        file.set_permissions(Permissions::from_mode(PRIVATE_MODE))
            .map_err(|e| io_err(path, e))?;
    }
    Ok(Some(()))
}

/// Percent-encode a filesystem path into a `file://` URL suitable for Qt.
pub fn file_url(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// Return the UTF-8 file name for display, falling back to a placeholder.
pub fn display_basename(path: &Path) -> String {
    path.file_name()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("截图")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::test_env::{self, EnvGuard};
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use tempfile::TempDir;

    #[test]
    fn file_url_percent_encodes_special_and_non_utf8_bytes() {
        assert_eq!(
            file_url(Path::new("/tmp/a b/c#d%e.png")),
            "file:///tmp/a%20b/c%23d%25e.png"
        );
        assert_eq!(
            file_url(Path::new("/tmp/截图 1.png")),
            "file:///tmp/%E6%88%AA%E5%9B%BE%201.png"
        );
        assert_eq!(
            file_url(Path::new("/tmp/A-z_0.9~?.png")),
            "file:///tmp/A-z_0.9~%3F.png"
        );
        let raw = OsString::from_vec(b"/tmp/\xff\xfe name.png".to_vec());
        assert_eq!(file_url(Path::new(&raw)), "file:///tmp/%FF%FE%20name.png");
        assert_eq!(file_url(Path::new("/")), "file:///");
    }

    #[test]
    fn display_basename_falls_back_for_empty_invalid_and_special_paths() {
        assert_eq!(display_basename(Path::new("/")), "截图");
        assert_eq!(display_basename(Path::new("")), "截图");
        assert_eq!(display_basename(Path::new(".")), "截图");
        assert_eq!(display_basename(Path::new("..")), "截图");
        let invalid = OsString::from_vec(b"/tmp/bad\xffname.png".to_vec());
        assert_eq!(display_basename(Path::new(&invalid)), "截图");
        assert_eq!(display_basename(Path::new("/tmp/截图 1.png")), "截图 1.png");
        assert_eq!(display_basename(Path::new("/tmp/trailing/")), "trailing");
    }

    #[test]
    fn prepare_private_dir_creates_missing_parents_with_0700() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("a").join("b").join("c");
        prepare_private_dir(&nested).expect("create nested");
        for dir in [tmp.path().join("a"), tmp.path().join("a/b"), nested] {
            let meta = fs::symlink_metadata(&dir).unwrap();
            assert!(meta.is_dir());
            assert_eq!(meta.mode() & 0o7777, 0o700, "mode for {}", dir.display());
        }
    }

    #[test]
    fn prepare_private_dir_tightens_existing_modes() {
        let tmp = TempDir::new().unwrap();
        for mode in [0o755u32, 0o777, 0o750, 0o1755, 0o500, 0o300, 0o000] {
            let dir = tmp.path().join(format!("d{mode:o}"));
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
            if mode & 0o700 != 0o700 && rustix::process::geteuid().as_raw() != 0 {
                // Setting 0o000/0o300 on the directory itself is fine for the
                // owner; we only skip unusual ACL-restricted environments.
            }
            prepare_private_dir(&dir).unwrap_or_else(|e| panic!("prepare {mode:o}: {e}"));
            let got = fs::symlink_metadata(&dir).unwrap().mode() & 0o7777;
            assert_eq!(got, 0o700, "mode {mode:o} -> {got:o}");
        }
    }

    #[test]
    fn prepare_private_dir_rejects_symlinks_and_files() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real_mode_before = fs::symlink_metadata(&real).unwrap().mode() & 0o7777;
        assert!(matches!(
            prepare_private_dir(&link),
            Err(PathError::Unsafe(_))
        ));
        // Linux follows a trailing-slash symlink even with O_NOFOLLOW.
        let link_slash = PathBuf::from(format!("{}/", link.display()));
        assert!(matches!(
            prepare_private_dir(&link_slash),
            Err(PathError::Unsafe(_))
        ));
        assert_eq!(
            fs::symlink_metadata(&real).unwrap().mode() & 0o7777,
            real_mode_before,
            "symlink target must not be chmodded"
        );
        let file = tmp.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(matches!(
            prepare_private_dir(&file),
            Err(PathError::Unsafe(_))
        ));
    }

    #[test]
    fn runtime_base_validates_xdg_runtime_dir() {
        let _lock = test_env::lock();
        let saved_xdg = std::env::var_os("XDG_RUNTIME_DIR");
        let tmp = TempDir::new().unwrap();
        let xdg = tmp.path().join("runtime");
        fs::create_dir(&xdg).unwrap();
        fs::set_permissions(&xdg, Permissions::from_mode(0o755)).unwrap();

        let _unset = EnvGuard::set("XDG_RUNTIME_DIR", "");
        assert!(matches!(runtime_base(), Err(PathError::MissingRuntimeDir)));
        drop(_unset);

        std::env::remove_var("XDG_RUNTIME_DIR");
        assert!(matches!(runtime_base(), Err(PathError::MissingRuntimeDir)));

        let _rel = EnvGuard::set("XDG_RUNTIME_DIR", "relative/runtime");
        assert!(matches!(
            runtime_base(),
            Err(PathError::InvalidRuntimeDir(_))
        ));
        drop(_rel);

        let _missing = EnvGuard::set("XDG_RUNTIME_DIR", tmp.path().join("nope"));
        assert!(matches!(
            runtime_base(),
            Err(PathError::InvalidRuntimeDir(_))
        ));
        drop(_missing);

        let file = tmp.path().join("file");
        fs::write(&file, b"x").unwrap();
        let _file = EnvGuard::set("XDG_RUNTIME_DIR", &file);
        assert!(matches!(
            runtime_base(),
            Err(PathError::InvalidRuntimeDir(_))
        ));
        drop(_file);

        let link = tmp.path().join("runtime-link");
        std::os::unix::fs::symlink(&xdg, &link).unwrap();
        let _link = EnvGuard::set("XDG_RUNTIME_DIR", &link);
        assert!(matches!(
            runtime_base(),
            Err(PathError::InvalidRuntimeDir(_))
        ));
        drop(_link);

        let link_slash = PathBuf::from(format!("{}/", link.display()));
        let _link_slash = EnvGuard::set("XDG_RUNTIME_DIR", &link_slash);
        assert!(matches!(
            runtime_base(),
            Err(PathError::InvalidRuntimeDir(_))
        ));
        drop(_link_slash);

        let trailing_ok = PathBuf::from(format!("{}/", xdg.display()));
        let _trailing_ok = EnvGuard::set("XDG_RUNTIME_DIR", &trailing_ok);
        let base_via_slash = runtime_base().expect("trailing slash on real dir is fine");
        assert_eq!(base_via_slash, xdg.join(APP_DIR));
        drop(_trailing_ok);

        let _ok = EnvGuard::set("XDG_RUNTIME_DIR", &xdg);
        let base = runtime_base().expect("valid runtime dir");
        assert_eq!(base, xdg.join(APP_DIR));
        assert_eq!(fs::symlink_metadata(&base).unwrap().mode() & 0o7777, 0o700);
        // Existing app dir with loose permissions is tightened.
        fs::set_permissions(&base, Permissions::from_mode(0o755)).unwrap();
        let base_again = runtime_base().expect("existing base");
        assert_eq!(base_again, base);
        assert_eq!(fs::symlink_metadata(&base).unwrap().mode() & 0o7777, 0o700);
        // App dir replaced by a symlink is refused.
        fs::remove_dir(&base).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &base).unwrap();
        assert!(matches!(runtime_base(), Err(PathError::Unsafe(_))));
        drop(_ok);
        match saved_xdg {
            Some(value) => std::env::set_var("XDG_RUNTIME_DIR", value),
            None => std::env::remove_var("XDG_RUNTIME_DIR"),
        }
    }

    #[test]
    fn runtime_base_rejects_unwritable_xdg_dir() {
        if rustix::process::geteuid().as_raw() == 0 {
            return; // root bypasses permission checks
        }
        let _lock = test_env::lock();
        let tmp = TempDir::new().unwrap();
        let xdg = tmp.path().join("runtime-ro");
        fs::create_dir(&xdg).unwrap();
        fs::set_permissions(&xdg, Permissions::from_mode(0o500)).unwrap();
        let _guard = EnvGuard::set("XDG_RUNTIME_DIR", &xdg);
        match runtime_base() {
            Err(PathError::Prepare { .. }) => {}
            other => {
                let _ = fs::set_permissions(&xdg, Permissions::from_mode(0o700));
                panic!("expected Prepare error, got {other:?}");
            }
        }
        let _ = fs::set_permissions(&xdg, Permissions::from_mode(0o700));
        assert!(!xdg.join(APP_DIR).exists());
    }

    #[test]
    fn asset_and_session_paths_stay_inside_base() {
        let base = Path::new("/run/user/1000/proxima-screen-editing");
        assert_eq!(ui_asset_dir(base, "deadbeef"), base.join("ui-deadbeef"));
        for hostile in ["../../etc", "/../../etc", "a/b", "..", "a\\b", "bad\0name"] {
            let dir = ui_asset_dir(base, hostile);
            assert_eq!(dir.parent(), Some(base), "escaped for {hostile:?}: {dir:?}");
            assert!(dir.starts_with(base));
        }
        assert_eq!(session_dir(base, 42), base.join("sessions").join("42"));
        assert_eq!(
            session_dir(base, u64::MAX),
            base.join("sessions").join(u64::MAX.to_string())
        );
    }
}
