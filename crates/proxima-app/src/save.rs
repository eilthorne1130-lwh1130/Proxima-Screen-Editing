//! Atomic save pipeline for Proxima-Screen-editing.
//!
//! Two operations are provided:
//!
//! * [`replace_screenshot_file`] atomically replaces the screenshot file that
//!   was just captured into the watched directory, after proving it is still
//!   the exact file recorded in the [`FileSnapshot`]. The replacement is written to a unique `O_EXCL` temp
//!   file in the same directory, fsynced, given the original permission bits,
//!   re-verified, and finally published with an atomic `rename`.
//! * [`save_new_file`] creates a new, never-overwriting screenshot file in the
//!   save directory, appending ` (2)`, ` (3)`, … before `.png` on collisions.
//!   Publishing uses `renameat2(RENAME_NOREPLACE)` with a hard-link fallback.
//!
//! On every failure path the temp file is removed and any original file is
//! left untouched.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

use crate::snapshot::{verify_file, FileSnapshot, SnapshotError};

/// Maximum source file size accepted by [`replace_screenshot_file`] (128 MiB).
pub const MAX_SOURCE_BYTES: usize = 128 * 1024 * 1024;
/// Highest collision suffix tried by [`save_new_file`].
pub const MAX_COLLISION_SUFFIX: u32 = 9_999;
/// Prefix of in-directory temporary files. All are removed before returning.
const TEMP_PREFIX: &str = ".proxima-save-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveOptions {
    pub save_dir: std::path::PathBuf,
    pub filename_template: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveOutcome {
    pub path: std::path::PathBuf,
    pub replaced: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("文件名模板无效：{0}")]
    Template(String),
    #[error("路径无效：{0}")]
    InvalidPath(String),
    #[error("源文件已被外部修改或不可用：{0}")]
    SourceChanged(String),
    #[error("同名文件已存在：{0}")]
    Exists(std::path::PathBuf),
    #[error("权限不足：{path}：{source}")]
    Permission {
        path: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("保存失败：{path}：{source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
}

impl SaveError {
    /// Stable machine-readable error identifier.
    pub fn code(&self) -> &'static str {
        match self {
            SaveError::Template(_) => "template",
            SaveError::InvalidPath(_) => "invalid_path",
            SaveError::SourceChanged(_) => "source_changed",
            SaveError::Exists(_) => "exists",
            SaveError::Permission { .. } => "permission",
            SaveError::Io { .. } => "io",
        }
    }
}

/// Removes the temporary file on drop unless disarmed.
struct TempGuard {
    dir: std::path::PathBuf,
    name: String,
    armed: bool,
}

impl TempGuard {
    fn new(dir: std::path::PathBuf, name: String) -> Self {
        Self {
            dir,
            name,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(self.dir.join(&self.name));
        }
    }
}

fn is_permission_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

fn map_io(path: &std::path::Path, err: io::Error) -> SaveError {
    if is_permission_error(&err) {
        SaveError::Permission {
            path: path.to_path_buf(),
            source: err,
        }
    } else {
        SaveError::Io {
            path: path.to_path_buf(),
            source: err,
        }
    }
}

fn map_errno(path: &std::path::Path, errno: Errno) -> SaveError {
    map_io(path, io::Error::from(errno))
}

fn map_snapshot_error(err: SnapshotError) -> SaveError {
    match err {
        SnapshotError::Changed(message) => SaveError::SourceChanged(message),
        SnapshotError::Symlink(path) => {
            SaveError::SourceChanged(format!("源路径是符号链接：{path}"))
        }
        SnapshotError::NotRegular(path) => {
            SaveError::SourceChanged(format!("源路径不是普通文件：{path}"))
        }
        SnapshotError::TooLarge { path, limit } => {
            SaveError::SourceChanged(format!("源文件超过大小上限（{limit} 字节）：{path}"))
        }
        SnapshotError::Io { path, source } => {
            if is_permission_error(&source) {
                SaveError::Permission {
                    path: std::path::PathBuf::from(&path),
                    source,
                }
            } else {
                SaveError::Io {
                    path: std::path::PathBuf::from(path),
                    source,
                }
            }
        }
    }
}

/// Strip trailing slashes (except for the root directory) so that
/// `symlink_metadata` / `O_NOFOLLOW` inspect the final component itself.
fn strip_trailing_slashes(path: &std::path::Path) -> std::path::PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    std::path::PathBuf::from(OsStr::from_bytes(&bytes[..end]))
}

fn random_hex8(dir: &std::path::Path) -> Result<String, SaveError> {
    let mut buf = [0u8; 8];
    getrandom::getrandom(&mut buf).map_err(|e| SaveError::Io {
        path: dir.join(TEMP_PREFIX),
        source: io::Error::other(format!("无法生成临时文件名随机数：{e}")),
    })?;
    Ok(hex::encode(buf))
}

fn temp_name(dir: &std::path::Path) -> Result<String, SaveError> {
    Ok(format!(
        "{TEMP_PREFIX}{}-{}.tmp",
        std::process::id(),
        random_hex8(dir)?
    ))
}

fn open_dir(path: &std::path::Path, nofollow: bool) -> Result<rustix::fd::OwnedFd, SaveError> {
    let mut flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if nofollow {
        flags |= OFlags::NOFOLLOW;
    }
    match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(Errno::LOOP) => Err(SaveError::InvalidPath(format!(
            "目录不能是符号链接：{}",
            path.display()
        ))),
        Err(Errno::NOTDIR) => Err(SaveError::InvalidPath(format!(
            "路径不是目录：{}",
            path.display()
        ))),
        Err(e) => Err(map_errno(path, e)),
    }
}

/// Create a unique `O_EXCL` temp file in `dirfd` (mode `mode`, subject to
/// umask) and return its name and open handle.
fn create_temp(
    dirfd: &impl AsFd,
    dir: &std::path::Path,
    mode: Mode,
) -> Result<(String, File), SaveError> {
    for _ in 0..16 {
        let name = temp_name(dir)?;
        match rustix::fs::openat(
            dirfd,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            mode,
        ) {
            Ok(fd) => return Ok((name, File::from(fd))),
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(map_errno(dir, e)),
        }
    }
    Err(SaveError::Io {
        path: dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "无法创建唯一的临时文件（随机名连续冲突）",
        ),
    })
}

/// Validate a filename template and format it with `now`.
///
/// Supported directives: `%Y` (year), `%m` (month), `%d` (day), `%H` (hour),
/// `%M` (minute), `%S` (second), and `%%` for a literal percent sign. Unknown
/// directives, a trailing `%`, path separators, NUL bytes, empty templates and
/// templates not ending in `.png` are rejected.
pub fn format_filename(template: &str, now: time::OffsetDateTime) -> Result<String, SaveError> {
    validate_template(template)?;
    let mut out = String::with_capacity(template.len() + 8);
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(spec) = chars.next() else {
            return Err(SaveError::Template(
                "模板不能以单独的 % 结尾（需要 %% 表示百分号）".to_owned(),
            ));
        };
        match spec {
            '%' => out.push('%'),
            'Y' => out.push_str(&format!("{:04}", now.year())),
            'm' => out.push_str(&format!("{:02}", u8::from(now.month()))),
            'd' => out.push_str(&format!("{:02}", now.day())),
            'H' => out.push_str(&format!("{:02}", now.hour())),
            'M' => out.push_str(&format!("{:02}", now.minute())),
            'S' => out.push_str(&format!("{:02}", now.second())),
            other => {
                return Err(SaveError::Template(format!(
                    "不支持的模板指令 %{other}（仅支持 %Y %m %d %H %M %S 和 %%）"
                )));
            }
        }
    }
    Ok(out)
}

fn validate_template(template: &str) -> Result<(), SaveError> {
    if template.is_empty() {
        return Err(SaveError::Template("文件名模板不能为空".to_owned()));
    }
    if template.contains('/') {
        return Err(SaveError::Template(
            "文件名模板不能包含路径分隔符 /".to_owned(),
        ));
    }
    if template.contains('\0') {
        return Err(SaveError::Template(
            "文件名模板不能包含 NUL 字节".to_owned(),
        ));
    }
    if !template.ends_with(".png") {
        return Err(SaveError::Template("文件名模板必须以 .png 结尾".to_owned()));
    }
    Ok(())
}

/// Atomically replace the captured screenshot file with `png`.
///
/// The source file is verified against `snapshot` before any data is written
/// and again immediately before the atomic rename. The original permission
/// bits are preserved. On error the original file is left intact and the temp
/// file is removed.
pub fn replace_screenshot_file(
    png: &[u8],
    source_path: &std::path::Path,
    snapshot: &FileSnapshot,
) -> Result<SaveOutcome, SaveError> {
    let parent = source_path.parent().ok_or_else(|| {
        SaveError::InvalidPath(format!("源文件路径缺少父目录：{}", source_path.display()))
    })?;
    let file_name = source_path.file_name().ok_or_else(|| {
        SaveError::InvalidPath(format!("源文件路径缺少文件名：{}", source_path.display()))
    })?;
    if file_name == OsStr::new(".") || file_name == OsStr::new("..") {
        return Err(SaveError::InvalidPath(format!(
            "源文件路径无效：{}",
            source_path.display()
        )));
    }
    let dir_path: &std::path::Path = if parent.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        parent
    };

    // 1. Verify the source is still exactly the snapshot file before writing.
    verify_file(source_path, snapshot, MAX_SOURCE_BYTES).map_err(map_snapshot_error)?;

    let dirfd = open_dir(dir_path, false)?;

    // 2. Create the temp file in the same directory with the original mode.
    let mode = Mode::from_raw_mode(snapshot.mode & 0o7777);
    let (tmp_name, mut file) = create_temp(&dirfd, dir_path, mode)?;
    let mut guard = TempGuard::new(dir_path.to_path_buf(), tmp_name.clone());
    let tmp_path = dir_path.join(&tmp_name);

    // 3. Write, enforce the exact original permission bits, and sync. Creation
    //    mode is subject to umask, so fchmod is applied explicitly; it is
    //    applied again after writing in case the kernel cleared set-id bits,
    //    and the final sync_all persists both data and metadata.
    rustix::fs::fchmod(&file, mode).map_err(|e| map_errno(&tmp_path, e))?;
    file.write_all(png).map_err(|e| map_io(&tmp_path, e))?;
    rustix::fs::fchmod(&file, mode).map_err(|e| map_errno(&tmp_path, e))?;
    file.sync_all().map_err(|e| map_io(&tmp_path, e))?;
    drop(file);

    // 4. Re-verify immediately before the atomic replacement.
    verify_file(source_path, snapshot, MAX_SOURCE_BYTES).map_err(map_snapshot_error)?;

    // 5. Atomically rename over the source path. renameat() replaces the
    //    directory entry without following a symlink at the destination.
    rustix::fs::renameat(&dirfd, &tmp_name, &dirfd, file_name)
        .map_err(|e| map_errno(source_path, e))?;
    guard.disarm();

    // 6. Best-effort directory fsync for durability. The replacement has
    //    already happened, so a failure here cannot be rolled back and must
    //    not be reported as a failed save (the new file is visible and valid).
    let _ = rustix::fs::fsync(&dirfd);

    Ok(SaveOutcome {
        path: source_path.to_path_buf(),
        replaced: true,
    })
}

fn validate_save_dir(path: &std::path::Path) -> Result<(), SaveError> {
    if path.as_os_str().is_empty() {
        return Err(SaveError::InvalidPath("保存目录不能为空".to_owned()));
    }
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(SaveError::InvalidPath(
            "保存目录不能包含 NUL 字节".to_owned(),
        ));
    }
    Ok(())
}

/// Ensure `save_dir` exists as a real directory (not a symlink or file),
/// creating it and missing parents when absent.
fn ensure_save_dir(path: &std::path::Path) -> Result<(), SaveError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SaveError::InvalidPath(format!(
                    "保存目录不能是符号链接：{}",
                    path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(SaveError::InvalidPath(format!(
                    "保存路径已存在但不是目录：{}",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path).map_err(|e| map_io(path, e))?;
            // Re-check after creation to close races with a symlink or file.
            let meta = fs::symlink_metadata(path).map_err(|e| map_io(path, e))?;
            if meta.file_type().is_symlink() {
                return Err(SaveError::InvalidPath(format!(
                    "保存目录不能是符号链接：{}",
                    path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(SaveError::InvalidPath(format!(
                    "保存路径不是目录：{}",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) => Err(map_io(path, e)),
    }
}

enum PublishResult {
    Published,
    Exists,
    Unsupported,
    Failed(Errno),
}

/// Fallback no-overwrite publish: hard-link the temp file to the candidate
/// name (fails with `EEXIST` if it exists) and unlink the temp name.
fn link_publish(dirfd: &impl AsFd, tmp: &str, candidate: &str) -> PublishResult {
    match rustix::fs::linkat(dirfd, tmp, dirfd, candidate, AtFlags::empty()) {
        Ok(()) => match rustix::fs::unlinkat(dirfd, tmp, AtFlags::empty()) {
            Ok(()) => PublishResult::Published,
            Err(e) => {
                // Roll back the link so a reported failure leaves no file.
                let _ = rustix::fs::unlinkat(dirfd, candidate, AtFlags::empty());
                PublishResult::Failed(e)
            }
        },
        Err(Errno::EXIST) => PublishResult::Exists,
        Err(e)
            if e == Errno::PERM
                || e == Errno::OPNOTSUPP
                || e == Errno::NOSYS
                || e == Errno::INVAL =>
        {
            PublishResult::Unsupported
        }
        Err(e) => PublishResult::Failed(e),
    }
}

fn noreplace_unsupported(errno: Errno) -> bool {
    errno == Errno::INVAL
        || errno == Errno::NOSYS
        || errno == Errno::OPNOTSUPP
        || errno == Errno::NOTSUP
}

/// Save `png` as a new file in `opts.save_dir`, never overwriting an existing
/// file. Collisions get ` (2)`, ` (3)`, … appended before `.png` (up to 9999).
pub fn save_new_file(png: &[u8], opts: &SaveOptions) -> Result<SaveOutcome, SaveError> {
    validate_save_dir(&opts.save_dir)?;
    let save_dir = strip_trailing_slashes(&opts.save_dir);
    if save_dir.as_os_str().is_empty() {
        return Err(SaveError::InvalidPath("保存目录不能为空".to_owned()));
    }

    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    // Formatting validates the template before touching the filesystem.
    let base = format_filename(&opts.filename_template, now)?;

    ensure_save_dir(&save_dir)?;
    let dirfd = open_dir(&save_dir, true)?;

    // Temp file mode 0666 with the process umask applied by the kernel.
    let (tmp_name, mut file) = create_temp(&dirfd, &save_dir, Mode::from_raw_mode(0o666))?;
    let mut guard = TempGuard::new(save_dir.clone(), tmp_name.clone());
    let tmp_path = save_dir.join(&tmp_name);

    file.write_all(png).map_err(|e| map_io(&tmp_path, e))?;
    file.sync_all().map_err(|e| map_io(&tmp_path, e))?;
    drop(file);

    let stem = base.strip_suffix(".png").unwrap_or(&base);
    let mut use_fallback = false;
    let mut published: Option<String> = None;
    let mut last_error: Option<SaveError> = None;

    for n in 1..=MAX_COLLISION_SUFFIX {
        let candidate = if n == 1 {
            base.clone()
        } else {
            format!("{stem} ({n}).png")
        };
        if !use_fallback {
            match rustix::fs::renameat_with(
                &dirfd,
                &tmp_name,
                &dirfd,
                &candidate,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    published = Some(candidate);
                    break;
                }
                Err(Errno::EXIST) => continue,
                Err(e) if noreplace_unsupported(e) => {
                    use_fallback = true;
                    // Fall through to the hard-link fallback for this name.
                }
                Err(e) => {
                    last_error = Some(map_errno(&save_dir.join(&candidate), e));
                    break;
                }
            }
        }
        if use_fallback {
            match link_publish(&dirfd, &tmp_name, &candidate) {
                PublishResult::Published => {
                    published = Some(candidate);
                    break;
                }
                PublishResult::Exists => continue,
                PublishResult::Unsupported => {
                    last_error = Some(SaveError::Io {
                        path: save_dir.join(&candidate),
                        source: io::Error::new(
                            io::ErrorKind::Unsupported,
                            "文件系统不支持原子无覆盖发布（RENAME_NOREPLACE 与硬链接均不可用）",
                        ),
                    });
                    break;
                }
                PublishResult::Failed(e) => {
                    last_error = Some(map_errno(&save_dir.join(&candidate), e));
                    break;
                }
            }
        }
    }

    let Some(name) = published else {
        return Err(last_error.unwrap_or_else(|| SaveError::Exists(save_dir.join(&base))));
    };
    guard.disarm();

    // Best-effort directory fsync; the new file is already published.
    let _ = rustix::fs::fsync(&dirfd);

    Ok(SaveOutcome {
        path: save_dir.join(name),
        replaced: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;
    use time::{Date, Month, PrimitiveDateTime, Time};

    fn fixed_time() -> time::OffsetDateTime {
        let date = Date::from_calendar_date(2026, Month::December, 20).unwrap();
        let time = Time::from_hms(9, 5, 7).unwrap();
        PrimitiveDateTime::new(date, time).assume_utc()
    }

    fn single_digit_time() -> time::OffsetDateTime {
        let date = Date::from_calendar_date(2026, Month::January, 2).unwrap();
        let time = Time::from_hms(3, 4, 5).unwrap();
        PrimitiveDateTime::new(date, time).assume_utc()
    }

    fn is_root() -> bool {
        rustix::process::getuid().as_raw() == 0
    }

    fn leftover_temps(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with(TEMP_PREFIX) {
                    out.push(name);
                }
            }
        }
        out
    }

    fn write_file_mode(path: &Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Restores directory permissions on drop so TempDir cleanup succeeds.
    struct PermGuard {
        path: PathBuf,
        restore: u32,
    }

    impl PermGuard {
        fn chmod(path: &Path, mode: u32) -> Self {
            let restore = fs::symlink_metadata(path).unwrap().mode() & 0o7777;
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            Self {
                path: path.to_path_buf(),
                restore,
            }
        }
    }

    impl Drop for PermGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore));
        }
    }

    // ---------- format_filename ----------

    #[test]
    fn formats_all_supported_directives() {
        assert_eq!(
            format_filename("Screenshot from %Y-%m-%d %H-%M-%S.png", fixed_time()).unwrap(),
            "Screenshot from 2026-12-20 09-05-07.png"
        );
        assert_eq!(
            format_filename("%Y_%m_%d_%H_%M_%S.png", single_digit_time()).unwrap(),
            "2026_01_02_03_04_05.png"
        );
    }

    #[test]
    fn formats_literal_percent_and_unicode() {
        assert_eq!(
            format_filename("截图 100%% %Y.png", fixed_time()).unwrap(),
            "截图 100% 2026.png"
        );
        assert_eq!(
            format_filename("a%%b.png", fixed_time()).unwrap(),
            "a%b.png"
        );
    }

    #[test]
    fn rejects_invalid_templates() {
        let cases = [
            "",
            "shot.jpg",
            "dir/shot.png",
            "/abs.png",
            "nul\0.png",
            "100%.png",
            "%Q.png",
            "trailing%",
            "%",
        ];
        for template in cases {
            let err = format_filename(template, fixed_time()).unwrap_err();
            assert!(
                matches!(err, SaveError::Template(_)),
                "template {template:?} must be rejected, got {err:?}"
            );
            assert_eq!(err.code(), "template");
        }
    }

    // ---------- save_new_file ----------

    #[test]
    fn save_new_file_creates_file_with_new_directory() {
        let temp = TempDir::new().unwrap();
        let save_dir = temp.path().join("nested").join("shots");
        let opts = SaveOptions {
            save_dir: save_dir.clone(),
            filename_template: "shot.png".to_owned(),
        };
        let payload = b"\x89PNG fake bytes \x00\x01\x02";
        let outcome = save_new_file(payload, &opts).unwrap();
        assert!(!outcome.replaced);
        assert_eq!(outcome.path, save_dir.join("shot.png"));
        assert_eq!(fs::read(&outcome.path).unwrap(), payload);
        assert!(leftover_temps(&save_dir).is_empty());
    }

    #[test]
    fn save_new_file_uses_umask_mode_and_never_overwrites() {
        let temp = TempDir::new().unwrap();
        let save_dir = temp.path().join("截图 目录").join("子 目录");
        fs::create_dir_all(&save_dir).unwrap();
        let opts = SaveOptions {
            save_dir: save_dir.clone(),
            filename_template: "我的 截图.png".to_owned(),
        };
        let first = save_new_file(b"one", &opts).unwrap();
        assert_eq!(first.path, save_dir.join("我的 截图.png"));
        assert_eq!(fs::read(&first.path).unwrap(), b"one");

        let second = save_new_file(b"two", &opts).unwrap();
        assert_eq!(second.path, save_dir.join("我的 截图 (2).png"));
        assert_eq!(fs::read(&second.path).unwrap(), b"two");

        let third = save_new_file(b"three", &opts).unwrap();
        assert_eq!(third.path, save_dir.join("我的 截图 (3).png"));
        assert_eq!(fs::read(&third.path).unwrap(), b"three");

        // Existing files are untouched.
        assert_eq!(fs::read(save_dir.join("我的 截图.png")).unwrap(), b"one");
        assert_eq!(
            fs::read(save_dir.join("我的 截图 (2).png")).unwrap(),
            b"two"
        );
        assert!(leftover_temps(&save_dir).is_empty());

        // File must be readable/writable by owner and not executable.
        let mode = fs::symlink_metadata(&first.path).unwrap().mode() & 0o777;
        assert_eq!(mode & 0o600, 0o600);
        assert_eq!(mode & 0o111, 0);
    }

    #[test]
    fn save_new_file_timestamp_template() {
        let temp = TempDir::new().unwrap();
        let opts = SaveOptions {
            save_dir: temp.path().to_path_buf(),
            filename_template: "Screenshot from %Y-%m-%d %H-%M-%S.png".to_owned(),
        };
        let before =
            time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let outcome = save_new_file(b"png", &opts).unwrap();
        let after =
            time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let name = outcome.path.file_name().unwrap().to_str().unwrap();
        let candidates: Vec<String> = [before, after]
            .into_iter()
            .map(|t| format_filename("Screenshot from %Y-%m-%d %H-%M-%S.png", t).unwrap())
            .collect();
        let matches = candidates.iter().any(|base| {
            name == base
                || (name.starts_with(base.strip_suffix(".png").unwrap()) && name.ends_with(".png"))
        });
        assert!(matches, "unexpected name {name:?} vs {candidates:?}");
        assert!(outcome.path.exists());
    }

    #[test]
    fn save_new_file_invalid_template_does_not_touch_disk() {
        let temp = TempDir::new().unwrap();
        let save_dir = temp.path().join("never-created");
        for template in ["bad.jpg", "a/b.png", ""] {
            let opts = SaveOptions {
                save_dir: save_dir.clone(),
                filename_template: template.to_owned(),
            };
            let err = save_new_file(b"data", &opts).unwrap_err();
            assert_eq!(err.code(), "template");
            assert!(!save_dir.exists());
        }
    }

    #[test]
    fn save_new_file_rejects_symlink_directory() {
        let temp = TempDir::new().unwrap();
        let real = temp.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for dir in [link.clone(), PathBuf::from(format!("{}/", link.display()))] {
            let opts = SaveOptions {
                save_dir: dir,
                filename_template: "shot.png".to_owned(),
            };
            let err = save_new_file(b"data", &opts).unwrap_err();
            assert_eq!(err.code(), "invalid_path");
            assert!(fs::read_dir(&real).unwrap().next().is_none());
        }
    }

    #[test]
    fn save_new_file_rejects_file_as_directory() {
        let temp = TempDir::new().unwrap();
        let file = temp.path().join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        let opts = SaveOptions {
            save_dir: file.clone(),
            filename_template: "shot.png".to_owned(),
        };
        let err = save_new_file(b"data", &opts).unwrap_err();
        assert_eq!(err.code(), "invalid_path");
        assert_eq!(fs::read(&file).unwrap(), b"x");
    }

    #[test]
    fn save_new_file_permission_denied_in_read_only_dir() {
        if is_root() {
            return;
        }
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("ro");
        fs::create_dir(&dir).unwrap();
        let _guard = PermGuard::chmod(&dir, 0o500);
        let opts = SaveOptions {
            save_dir: dir.clone(),
            filename_template: "shot.png".to_owned(),
        };
        let err = save_new_file(b"data", &opts).unwrap_err();
        assert_eq!(err.code(), "permission", "unexpected error: {err}");
        assert!(leftover_temps(&dir).is_empty());
    }

    #[test]
    fn save_new_file_permission_denied_in_unreadable_dir() {
        if is_root() {
            return;
        }
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("unreadable");
        fs::create_dir(&dir).unwrap();
        let _guard = PermGuard::chmod(&dir, 0o000);
        let opts = SaveOptions {
            save_dir: dir.clone(),
            filename_template: "shot.png".to_owned(),
        };
        let err = save_new_file(b"data", &opts).unwrap_err();
        assert_eq!(err.code(), "permission", "unexpected error: {err}");
        drop(_guard);
        assert!(leftover_temps(&dir).is_empty());
    }

    #[test]
    fn save_new_file_concurrent_writers_get_distinct_files() {
        let temp = TempDir::new().unwrap();
        let save_dir = temp.path().join("concurrent");
        fs::create_dir(&save_dir).unwrap();
        let opts = SaveOptions {
            save_dir: save_dir.clone(),
            filename_template: "shot.png".to_owned(),
        };
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for i in 0..threads {
            let opts = opts.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let payload = format!("payload-{i}-").repeat(32).into_bytes();
                barrier.wait();
                let outcome = save_new_file(&payload, &opts).unwrap();
                (i, payload, outcome)
            }));
        }
        let mut paths = Vec::new();
        let mut results = Vec::new();
        for handle in handles {
            let (i, payload, outcome) = handle.join().unwrap();
            assert!(!outcome.replaced);
            paths.push(outcome.path.clone());
            results.push((i, payload, outcome.path));
        }
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), threads);
        for (i, payload, path) in results {
            assert_eq!(
                fs::read(&path).unwrap(),
                payload,
                "thread {i} content mismatch at {}",
                path.display()
            );
        }
        assert!(leftover_temps(&save_dir).is_empty());
    }

    #[test]
    fn link_publish_fallback_is_no_overwrite() {
        let temp = TempDir::new().unwrap();
        let dirfd = open_dir(temp.path(), true).unwrap();
        // First temp file: published under a new name, temp removed.
        fs::write(temp.path().join("tmp1"), b"first").unwrap();
        assert!(matches!(
            link_publish(&dirfd, "tmp1", "shot.png"),
            PublishResult::Published
        ));
        assert_eq!(fs::read(temp.path().join("shot.png")).unwrap(), b"first");
        assert!(!temp.path().join("tmp1").exists());

        // Second temp file colliding with the existing name must not overwrite.
        fs::write(temp.path().join("tmp2"), b"second").unwrap();
        assert!(matches!(
            link_publish(&dirfd, "tmp2", "shot.png"),
            PublishResult::Exists
        ));
        assert_eq!(fs::read(temp.path().join("shot.png")).unwrap(), b"first");
        // The temp file is left for the caller to publish under another name.
        assert!(temp.path().join("tmp2").exists());
        assert!(matches!(
            link_publish(&dirfd, "tmp2", "shot (2).png"),
            PublishResult::Published
        ));
        assert_eq!(
            fs::read(temp.path().join("shot (2).png")).unwrap(),
            b"second"
        );
        assert!(!temp.path().join("tmp2").exists());
    }

    // ---------- replace_screenshot_file ----------

    #[test]
    fn replace_screenshot_file_replaces_atomically_and_preserves_mode() {
        for mode in [0o600u32, 0o640, 0o644, 0o755, 0o444] {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("original.png");
            write_file_mode(&source, b"original bytes", mode);
            let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();
            assert_eq!(snapshot.mode, mode);

            let outcome = replace_screenshot_file(b"edited png bytes", &source, &snapshot).unwrap();
            assert!(outcome.replaced);
            assert_eq!(outcome.path, source);
            assert_eq!(fs::read(&source).unwrap(), b"edited png bytes");
            let meta = fs::symlink_metadata(&source).unwrap();
            assert_eq!(meta.mode() & 0o7777, mode, "mode preserved for {mode:o}");
            assert!(leftover_temps(temp.path()).is_empty());
        }
    }

    #[test]
    fn replace_screenshot_file_rejects_missing_source() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("shot.png");
        write_file_mode(&source, b"original", 0o644);
        let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();
        fs::remove_file(&source).unwrap();

        let err = replace_screenshot_file(b"new", &source, &snapshot).unwrap_err();
        assert_eq!(err.code(), "source_changed");
        assert!(!source.exists());
        assert!(leftover_temps(temp.path()).is_empty());
    }

    #[test]
    fn replace_screenshot_file_rejects_externally_modified_source() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("shot.png");
        write_file_mode(&source, b"original", 0o644);
        let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();
        fs::write(&source, b"external edit").unwrap();

        let err = replace_screenshot_file(b"new", &source, &snapshot).unwrap_err();
        assert_eq!(err.code(), "source_changed");
        assert_eq!(fs::read(&source).unwrap(), b"external edit");
        assert!(leftover_temps(temp.path()).is_empty());
    }

    #[test]
    fn replace_screenshot_file_rejects_symlink_and_other_file_types() {
        let temp = TempDir::new().unwrap();
        let real = temp.path().join("real.png");
        write_file_mode(&real, b"original", 0o644);
        let (snapshot, _) = crate::snapshot::capture_file(&real, MAX_SOURCE_BYTES).unwrap();

        // Replace the source path with a symlink to a victim file.
        let victim = temp.path().join("victim.png");
        write_file_mode(&victim, b"victim untouched", 0o644);
        let link = temp.path().join("link.png");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let err = replace_screenshot_file(b"new", &link, &snapshot).unwrap_err();
        assert_eq!(err.code(), "source_changed");
        assert_eq!(fs::read(&victim).unwrap(), b"victim untouched");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        // A directory at the source path is rejected.
        let dir_path = temp.path().join("dir.png");
        fs::create_dir(&dir_path).unwrap();
        let err = replace_screenshot_file(b"new", &dir_path, &snapshot).unwrap_err();
        assert_eq!(err.code(), "source_changed");
        assert!(dir_path.is_dir());
        assert!(leftover_temps(temp.path()).is_empty());
    }

    #[test]
    fn replace_screenshot_file_invalid_source_paths() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("shot.png");
        write_file_mode(&source, b"original", 0o644);
        let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();

        let err = replace_screenshot_file(b"new", Path::new("/"), &snapshot).unwrap_err();
        assert_eq!(err.code(), "invalid_path");
        let err = replace_screenshot_file(b"new", Path::new(".."), &snapshot).unwrap_err();
        assert_eq!(err.code(), "invalid_path");
    }

    #[test]
    fn replace_screenshot_file_failure_leaves_original_intact() {
        if is_root() {
            return;
        }
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("readonly-dir");
        fs::create_dir(&dir).unwrap();
        let source = dir.join("shot.png");
        write_file_mode(&source, b"original bytes", 0o640);
        let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();

        let guard = PermGuard::chmod(&dir, 0o500);
        let err = replace_screenshot_file(b"edited", &source, &snapshot).unwrap_err();
        assert_eq!(err.code(), "permission", "unexpected error: {err}");
        assert_eq!(fs::read(&source).unwrap(), b"original bytes");
        assert_eq!(
            fs::symlink_metadata(&source).unwrap().mode() & 0o7777,
            0o640
        );
        drop(guard);
        assert!(leftover_temps(&dir).is_empty());
        assert!(fs::read_dir(&dir).unwrap().count() == 1);
    }

    #[test]
    fn replace_screenshot_file_rejects_oversized_source() {
        // Construct a snapshot claiming a huge size; replace must refuse
        // before writing anything.
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("shot.png");
        write_file_mode(&source, b"original", 0o644);
        let (mut snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();
        snapshot.len = (MAX_SOURCE_BYTES as u64) + 1;
        let err = replace_screenshot_file(b"new", &source, &snapshot).unwrap_err();
        assert_eq!(err.code(), "source_changed");
        assert_eq!(fs::read(&source).unwrap(), b"original");
        assert!(leftover_temps(temp.path()).is_empty());
    }

    #[test]
    fn replace_screenshot_file_with_unicode_and_space_file_name() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("截图 结果 (测试).png");
        write_file_mode(&source, b"original", 0o644);
        let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();
        let outcome = replace_screenshot_file(b"edited", &source, &snapshot).unwrap();
        assert!(outcome.replaced);
        assert_eq!(fs::read(&source).unwrap(), b"edited");
        assert!(leftover_temps(temp.path()).is_empty());
    }

    #[test]
    fn replace_screenshot_file_does_not_create_extra_files() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("shot.png");
        write_file_mode(&source, b"original", 0o644);
        let (snapshot, _) = crate::snapshot::capture_file(&source, MAX_SOURCE_BYTES).unwrap();
        let outcome = replace_screenshot_file(b"edited", &source, &snapshot).unwrap();
        assert_eq!(outcome.path, source);
        let names: Vec<String> = fs::read_dir(temp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["shot.png".to_owned()]);
    }

    #[test]
    fn temp_names_are_unique_and_prefixed() {
        let temp = TempDir::new().unwrap();
        let mut names = std::collections::HashSet::new();
        for _ in 0..64 {
            let name = temp_name(temp.path()).unwrap();
            assert!(name.starts_with(TEMP_PREFIX));
            assert!(name.ends_with(".tmp"));
            assert!(names.insert(name));
        }
    }

    #[test]
    fn every_error_has_stable_code() {
        let err = SaveError::Template("x".into());
        assert_eq!(err.code(), "template");
        let err = SaveError::InvalidPath("x".into());
        assert_eq!(err.code(), "invalid_path");
        let err = SaveError::SourceChanged("x".into());
        assert_eq!(err.code(), "source_changed");
        let err = SaveError::Exists(PathBuf::from("/x"));
        assert_eq!(err.code(), "exists");
        let err = SaveError::Permission {
            path: PathBuf::from("/x"),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        assert_eq!(err.code(), "permission");
        let err = SaveError::Io {
            path: PathBuf::from("/x"),
            source: io::Error::other("boom"),
        };
        assert_eq!(err.code(), "io");
    }
}
