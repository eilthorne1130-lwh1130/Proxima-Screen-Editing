//! Acquiring the source image for an editing session.
//!
//! Three origins are supported:
//! * the PNG file detected in the watched screenshot directory (Save replaces
//!   it in place),
//! * the `image/png` currently on the Wayland clipboard (fallback when no
//!   usable file path was reported), and
//! * a manual capture of the focused output via `grim`.
//!
//! Nothing in this module modifies the clipboard or any screenshot file.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use proxima_core::{decode_png, CoreError, Limits, RgbaImage};

use crate::paths;
use crate::proc::run_command;
use crate::snapshot::{capture_file, FileSnapshot, SnapshotError};

/// Maximum bytes accepted from `wl-paste`/`grim` stdout by default.
const DEFAULT_MAX_PASTE_BYTES: usize = 128 * 1024 * 1024;
/// Poll interval while waiting for a screenshot file to finish writing.
const FILE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Upper bound for the optional file wait, to keep absurd options harmless.
const MAX_FILE_WAIT_MS: u64 = 60_000;
/// Cap for the `focused-output` JSON reply.
const FOCUSED_OUTPUT_MAX_BYTES: usize = 256 * 1024;

/// Localised labels used by the daemon/UI for non-file origins.
pub const CLIPBOARD_LABEL: &str = "剪贴板";
pub const MANUAL_LABEL: &str = "手动抓屏";

#[derive(Debug, Clone)]
pub struct SourceOptions {
    pub limits: Limits,
    /// Maximum time to wait for the screenshot file to appear/finish.
    pub file_wait_ms: u64,
    /// Timeout applied to `wl-paste`, optional `niri msg -j focused-output` and `grim`.
    pub command_timeout: Duration,
    /// Maximum stdout bytes accepted from `wl-paste` and `grim`.
    pub max_paste_bytes: usize,
}

impl Default for SourceOptions {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            file_wait_ms: 500,
            command_timeout: Duration::from_secs(2),
            max_paste_bytes: DEFAULT_MAX_PASTE_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceOrigin {
    ScreenshotFile {
        path: PathBuf,
        snapshot: FileSnapshot,
    },
    Clipboard,
    Manual,
}

#[derive(Debug, Clone)]
pub struct AcquiredSource {
    pub png_bytes: Vec<u8>,
    pub image: RgbaImage,
    pub origin: SourceOrigin,
    pub label: String,
}

/// Errors from source acquisition. Messages are user-presentable Chinese;
/// [`SourceError::code`] returns a stable machine-readable identifier.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("无法读取剪贴板图片：{0}")]
    Clipboard(String),
    #[error("手动抓屏失败：{0}")]
    Manual(String),
    #[error("无法获取截图：{file}；剪贴板回退失败：{clipboard}")]
    Unavailable { file: String, clipboard: String },
}

impl SourceError {
    pub fn code(&self) -> &'static str {
        match self {
            SourceError::Clipboard(_) => "clipboard_unavailable",
            SourceError::Manual(_) => "manual_capture_failed",
            SourceError::Unavailable { .. } => "source_unavailable",
        }
    }
}

/// Resolve an executable override from the environment, falling back to
/// `default` when unset, empty or whitespace-only.
fn program_override(var: &str, default: &str) -> String {
    match std::env::var(var) {
        Ok(value) if !value.trim().is_empty() => value,
        _ => default.to_owned(),
    }
}

enum FileAttemptError {
    /// The failure may clear up while the screenshot tool finishes writing; keep polling until
    /// the wait budget expires.
    Retry(String),
    /// Waiting cannot help (symlink, non-regular file, over limit, unreadable).
    Fatal(String),
}

fn describe_snapshot_error(err: &SnapshotError, path: &Path) -> FileAttemptError {
    match err {
        SnapshotError::Symlink(_) => FileAttemptError::Fatal("拒绝读取符号链接".to_owned()),
        SnapshotError::NotRegular(_) => FileAttemptError::Fatal("不是普通文件".to_owned()),
        SnapshotError::TooLarge { limit, .. } => {
            FileAttemptError::Fatal(format!("文件超过大小上限（{limit} 字节）"))
        }
        SnapshotError::Changed(detail) => {
            FileAttemptError::Retry(format!("文件仍在写入（{detail}）"))
        }
        SnapshotError::Io { source, .. } if source.kind() == ErrorKind::NotFound => {
            FileAttemptError::Retry("文件尚未出现".to_owned())
        }
        SnapshotError::Io { source, .. } if source.kind() == ErrorKind::Interrupted => {
            FileAttemptError::Retry("读取被中断".to_owned())
        }
        SnapshotError::Io { source, .. } => {
            FileAttemptError::Fatal(format!("无法读取 {}：{source}", path.display()))
        }
    }
}

/// One attempt at reading, snapshotting and decoding the screenshot file.
fn try_file(
    path: &Path,
    opts: &SourceOptions,
) -> Result<(FileSnapshot, Vec<u8>, RgbaImage), FileAttemptError> {
    let (snapshot, bytes) = match capture_file(path, opts.limits.max_png_bytes) {
        Ok(found) => found,
        Err(err) => return Err(describe_snapshot_error(&err, path)),
    };
    match decode_png(&bytes, &opts.limits) {
        Ok(image) => Ok((snapshot, bytes, image)),
        // Limit violations are definitive: the header already declares an image
        // bigger than we are willing to decode.
        Err(CoreError::LimitsExceeded(message)) => {
            Err(FileAttemptError::Fatal(format!("图片超过上限：{message}")))
        }
        // A truncated PNG while a tool is still writing decodes as invalid; retry.
        Err(err) => Err(FileAttemptError::Retry(format!(
            "PNG 尚未写完或已损坏：{err}"
        ))),
    }
}

/// Wait up to `opts.file_wait_ms` for `path` to become a decodable PNG.
/// Returns the snapshot, raw bytes and decoded image, or a Chinese reason.
fn load_file_with_wait(
    path: &Path,
    opts: &SourceOptions,
) -> Result<(FileSnapshot, Vec<u8>, RgbaImage), String> {
    let wait_ms = opts.file_wait_ms.min(MAX_FILE_WAIT_MS);
    let start = Instant::now();
    let deadline = start + Duration::from_millis(wait_ms);
    loop {
        match try_file(path, opts) {
            Ok(found) => return Ok(found),
            Err(FileAttemptError::Fatal(reason)) => {
                return Err(format!("{}：{reason}", path.display()));
            }
            Err(FileAttemptError::Retry(reason)) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(format!(
                        "{}：{reason}（等待 {wait_ms} ms 后仍不可用）",
                        path.display()
                    ));
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(FILE_POLL_INTERVAL));
            }
        }
    }
}

/// Acquire the source image for a detected screenshot file.
///
/// When `path` is an absolute path to a readable PNG it is snapshotted and
/// decoded (polling up to `opts.file_wait_ms` while the file is still being
/// written). Otherwise the current `image/png` clipboard contents are used;
/// the clipboard is only read, never modified.
pub fn acquire_event_source(
    path: Option<&Path>,
    opts: &SourceOptions,
) -> Result<AcquiredSource, SourceError> {
    let file_reason = match path {
        None => "事件未提供截图文件路径".to_owned(),
        Some(p) if p.as_os_str().is_empty() => "截图路径为空".to_owned(),
        Some(p) if !p.is_absolute() => {
            format!("截图路径不是绝对路径：{}", p.display())
        }
        Some(p) => match load_file_with_wait(p, opts) {
            Ok((snapshot, png_bytes, image)) => {
                let label = paths::display_basename(p);
                return Ok(AcquiredSource {
                    png_bytes,
                    image,
                    origin: SourceOrigin::ScreenshotFile {
                        path: p.to_path_buf(),
                        snapshot,
                    },
                    label,
                });
            }
            Err(reason) => format!("截图文件不可用（{reason}）"),
        },
    };

    match read_clipboard_png(opts) {
        Ok((png_bytes, image)) => Ok(AcquiredSource {
            png_bytes,
            image,
            origin: SourceOrigin::Clipboard,
            label: CLIPBOARD_LABEL.to_owned(),
        }),
        Err(clip_err) => Err(SourceError::Unavailable {
            file: file_reason,
            clipboard: clip_err.to_string(),
        }),
    }
}

/// Read the current `image/png` clipboard contents via `wl-paste` and decode.
pub fn read_clipboard_png(opts: &SourceOptions) -> Result<(Vec<u8>, RgbaImage), SourceError> {
    let program = program_override("PROXIMA_WL_PASTE_BIN", "wl-paste");
    let out = run_command(
        &program,
        &["--no-newline", "--type", "image/png"],
        None,
        opts.command_timeout,
        opts.max_paste_bytes,
    )
    .map_err(|err| SourceError::Clipboard(err.to_string()))?;

    if out.timed_out {
        return Err(SourceError::Clipboard(format!(
            "{program} 超时（{} ms）",
            opts.command_timeout.as_millis()
        )));
    }
    if out.stdout_truncated {
        return Err(SourceError::Clipboard(format!(
            "{program} 输出超过上限（{} 字节）",
            opts.max_paste_bytes
        )));
    }
    if !out.status.map(|s| s.success()).unwrap_or(false) {
        return Err(SourceError::Clipboard(out.summary(&program)));
    }
    if out.stdout.is_empty() {
        return Err(SourceError::Clipboard(format!(
            "{program} 未返回图片数据（剪贴板中没有 image/png）"
        )));
    }
    let image = decode_png(&out.stdout, &opts.limits)
        .map_err(|err| SourceError::Clipboard(format!("剪贴板 PNG 解码失败：{err}")))?;
    Ok((out.stdout, image))
}

/// Query the focused output connector name via `niri msg -j focused-output`.
/// Returns `None` on any error (missing binary, timeout, unexpected JSON).
pub fn focused_output_name(timeout: Duration) -> Option<String> {
    let program = program_override("PROXIMA_NIRI_BIN", "niri");
    let out = run_command(
        &program,
        &["msg", "-j", "focused-output"],
        None,
        timeout,
        FOCUSED_OUTPUT_MAX_BYTES,
    )
    .ok()?;
    if !out.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let name = value.get("name")?.as_str()?.trim();
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    Some(name.to_owned())
}

/// Capture the focused output with `grim` for the manual/diagnostic path.
/// Uses `grim -o <focused output> -t png -` when the output name is known.
pub fn acquire_manual_capture(opts: &SourceOptions) -> Result<AcquiredSource, SourceError> {
    let program = program_override("PROXIMA_GRIM_BIN", "grim");
    let output_name = focused_output_name(opts.command_timeout);
    let mut args: Vec<&str> = Vec::with_capacity(5);
    if let Some(name) = output_name.as_deref() {
        args.push("-o");
        args.push(name);
    }
    args.extend(["-t", "png", "-"]);

    let out = run_command(
        &program,
        &args,
        None,
        opts.command_timeout,
        opts.max_paste_bytes,
    )
    .map_err(|err| SourceError::Manual(err.to_string()))?;

    if out.timed_out {
        return Err(SourceError::Manual(format!(
            "{program} 超时（{} ms）",
            opts.command_timeout.as_millis()
        )));
    }
    if out.stdout_truncated {
        return Err(SourceError::Manual(format!(
            "{program} 输出超过上限（{} 字节）",
            opts.max_paste_bytes
        )));
    }
    if !out.status.map(|s| s.success()).unwrap_or(false) {
        return Err(SourceError::Manual(out.summary(&program)));
    }
    if out.stdout.is_empty() {
        return Err(SourceError::Manual(format!("{program} 未返回图像数据")));
    }
    let image = decode_png(&out.stdout, &opts.limits)
        .map_err(|err| SourceError::Manual(format!("抓屏 PNG 解码失败：{err}")))?;
    Ok(AcquiredSource {
        png_bytes: out.stdout,
        image,
        origin: SourceOrigin::Manual,
        label: MANUAL_LABEL.to_owned(),
    })
}

/// Shared test helpers for the crate's environment-mutating unit tests.
/// `watcher.rs` and `source.rs` tests run in the same binary, so both modules
/// must use this single lock to serialise `PROXIMA_*` environment changes.
#[cfg(test)]
pub(crate) mod test_env {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub fn lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Restores an environment variable to its previous value on drop.
    pub struct EnvGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvGuard {
        pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, value.as_ref());
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// Write an executable shell script inside `dir`.
    pub fn write_exe(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).expect("write fake tool");
        let mut perms = fs::metadata(&path).expect("stat fake tool").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod fake tool");
        path
    }
}

#[cfg(test)]
mod tests {
    use super::test_env::{self, write_exe, EnvGuard};
    use super::*;
    use crate::snapshot::sha256_hex;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// 2x2 RGBA PNG (red, green / blue, translucent white).
    const PNG_2X2: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xb6, 0x0d, 0x24, 0x00, 0x00, 0x00, 0x13, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x0c, 0x81, 0x34, 0x08, 0x34, 0x00, 0x00, 0x49, 0x49, 0x09, 0x78,
        0x28, 0xa0, 0xdb, 0x77, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
        0x82,
    ];

    /// 1x1 RGBA PNG (opaque black), used to distinguish clipboard bytes from
    /// the 2x2 file fixture.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60,
        0x60, 0x60, 0xf8, 0x0f, 0x00, 0x01, 0x04, 0x01, 0x00, 0x5f, 0xe5, 0xc3, 0x4b, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn fast_opts() -> SourceOptions {
        SourceOptions {
            file_wait_ms: 60,
            command_timeout: Duration::from_millis(400),
            ..SourceOptions::default()
        }
    }

    #[test]
    fn default_options_match_the_documented_values() {
        let opts = SourceOptions::default();
        assert_eq!(opts.limits, Limits::default());
        assert_eq!(opts.file_wait_ms, 500);
        assert_eq!(opts.command_timeout, Duration::from_secs(2));
        assert_eq!(opts.max_paste_bytes, 128 * 1024 * 1024);
    }

    fn write_png(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, bytes).expect("write png fixture");
        path
    }

    /// Fake `wl-paste` that validates its arguments and emits `png`.
    fn clipboard_script(dir: &Path, name: &str, png: &Path, log: &Path) -> PathBuf {
        let body = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > '{log}'
if [ "$#" -ne 3 ] || [ "$1" != "--no-newline" ] || [ "$2" != "--type" ] || [ "$3" != "image/png" ]; then
  exit 64
fi
cat '{png}'
"#,
            log = log.display(),
            png = png.display()
        );
        write_exe(dir, name, &body)
    }

    /// Fake that panics if a test accidentally falls back to the real clipboard.
    fn no_clipboard_script(dir: &Path) -> PathBuf {
        write_exe(
            dir,
            "wl-paste-no-fallback",
            "#!/bin/sh\necho 'unexpected clipboard fallback' >&2\nexit 99\n",
        )
    }

    #[test]
    fn valid_file_path_is_snapshotted_and_decoded() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let name = "Screenshot from 2026-12-20 10-00-00.png";
        let png = write_png(dir.path(), name, PNG_2X2);
        let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", no_clipboard_script(dir.path()));
        let acquired = acquire_event_source(Some(&png), &fast_opts()).expect("file source");
        assert_eq!(acquired.png_bytes, PNG_2X2);
        assert_eq!((acquired.image.width(), acquired.image.height()), (2, 2));
        assert_eq!(acquired.label, name);
        match &acquired.origin {
            SourceOrigin::ScreenshotFile { path, snapshot } => {
                assert_eq!(path, &png);
                assert_eq!(snapshot.len, PNG_2X2.len() as u64);
                assert_eq!(snapshot.sha256_hex, sha256_hex(PNG_2X2));
            }
            other => panic!("unexpected origin: {other:?}"),
        }
    }

    #[test]
    fn file_appearing_after_delay_is_acquired() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("delayed.png");
        let tmp = dir.path().join("delayed.png.part");
        fs::write(&tmp, PNG_2X2).expect("write part");
        let writer_target = target.clone();
        let writer_tmp = tmp.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(90));
            fs::rename(&writer_tmp, &writer_target).expect("rename delayed file");
        });
        let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", no_clipboard_script(dir.path()));
        let opts = SourceOptions {
            file_wait_ms: 600,
            ..fast_opts()
        };
        let acquired = acquire_event_source(Some(&target), &opts).expect("delayed file");
        writer.join().expect("writer thread");
        assert!(matches!(
            acquired.origin,
            SourceOrigin::ScreenshotFile { .. }
        ));
        assert_eq!(acquired.png_bytes, PNG_2X2);
        assert_eq!(acquired.label, "delayed.png");
    }

    #[test]
    fn partially_written_file_is_retried_until_decodable() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_png(dir.path(), "partial.png", &PNG_2X2[..20]);
        let writer_path = path.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            fs::write(&writer_path, PNG_2X2).expect("finish writing png");
        });
        let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", no_clipboard_script(dir.path()));
        let opts = SourceOptions {
            file_wait_ms: 600,
            ..fast_opts()
        };
        let acquired = acquire_event_source(Some(&path), &opts).expect("completed file");
        writer.join().expect("writer thread");
        assert!(matches!(
            acquired.origin,
            SourceOrigin::ScreenshotFile { .. }
        ));
        assert_eq!(acquired.png_bytes, PNG_2X2);
        assert_eq!((acquired.image.width(), acquired.image.height()), (2, 2));
    }

    #[test]
    fn missing_path_falls_back_to_clipboard() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = write_png(dir.path(), "clip.png", PNG_1X1);
        let log = dir.path().join("wl-paste.args");
        let paste = clipboard_script(dir.path(), "wl-paste", &clip, &log);
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str());
        let opts = SourceOptions {
            file_wait_ms: 40,
            ..fast_opts()
        };
        let missing = dir.path().join("does-not-exist.png");
        let acquired = acquire_event_source(Some(&missing), &opts).expect("clipboard fallback");
        assert!(matches!(acquired.origin, SourceOrigin::Clipboard));
        assert_eq!(acquired.label, CLIPBOARD_LABEL);
        assert_eq!(acquired.png_bytes, PNG_1X1);
        assert_eq!((acquired.image.width(), acquired.image.height()), (1, 1));
        let logged = fs::read_to_string(&log).expect("args log");
        let args: Vec<&str> = logged.lines().collect();
        assert_eq!(args, ["--no-newline", "--type", "image/png"]);
    }

    #[test]
    fn none_path_uses_clipboard_without_waiting_for_file() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = write_png(dir.path(), "clip.png", PNG_1X1);
        let log = dir.path().join("wl-paste.args");
        let paste = clipboard_script(dir.path(), "wl-paste", &clip, &log);
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str());
        let opts = SourceOptions {
            file_wait_ms: 5000,
            ..fast_opts()
        };
        let start = Instant::now();
        let acquired = acquire_event_source(None, &opts).expect("clipboard source");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "None path must not wait: {:?}",
            start.elapsed()
        );
        assert!(matches!(acquired.origin, SourceOrigin::Clipboard));
        assert_eq!(acquired.label, CLIPBOARD_LABEL);
        assert_eq!(acquired.png_bytes, PNG_1X1);
    }

    #[test]
    fn relative_path_is_rejected_and_falls_back_to_clipboard() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let clip = write_png(dir.path(), "clip.png", PNG_1X1);
        let log = dir.path().join("wl-paste.args");
        let paste = clipboard_script(dir.path(), "wl-paste", &clip, &log);
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str());
        let opts = SourceOptions {
            file_wait_ms: 1000,
            ..fast_opts()
        };
        let start = Instant::now();
        let acquired = acquire_event_source(Some(Path::new("relative-shot.png")), &opts)
            .expect("clipboard fallback");
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "relative path must be rejected immediately: {:?}",
            start.elapsed()
        );
        assert!(matches!(acquired.origin, SourceOrigin::Clipboard));
        assert_eq!(acquired.label, CLIPBOARD_LABEL);
        assert_eq!(acquired.png_bytes, PNG_1X1);
    }

    #[test]
    fn symlink_path_is_refused_and_falls_back_to_clipboard() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let real = write_png(dir.path(), "real.png", PNG_2X2);
        let link = dir.path().join("link.png");
        symlink(&real, &link).expect("create symlink");
        let clip = write_png(dir.path(), "clip.png", PNG_1X1);
        let log = dir.path().join("wl-paste.args");
        let paste = clipboard_script(dir.path(), "wl-paste", &clip, &log);
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str());
        let opts = SourceOptions {
            file_wait_ms: 80,
            ..fast_opts()
        };
        let acquired = acquire_event_source(Some(&link), &opts).expect("clipboard fallback");
        assert!(matches!(acquired.origin, SourceOrigin::Clipboard));
        assert_eq!(acquired.label, CLIPBOARD_LABEL);
        assert_eq!(acquired.png_bytes, PNG_1X1);
        assert_eq!((acquired.image.width(), acquired.image.height()), (1, 1));
    }

    #[test]
    fn corrupt_file_falls_back_to_clipboard() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let corrupt = write_png(dir.path(), "corrupt.png", b"\x89PNG\r\n\x1a\nbroken");
        let clip = write_png(dir.path(), "clip.png", PNG_1X1);
        let log = dir.path().join("wl-paste.args");
        let paste = clipboard_script(dir.path(), "wl-paste", &clip, &log);
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str());
        let opts = SourceOptions {
            file_wait_ms: 60,
            ..fast_opts()
        };
        let acquired = acquire_event_source(Some(&corrupt), &opts).expect("clipboard fallback");
        assert!(matches!(acquired.origin, SourceOrigin::Clipboard));
        assert_eq!(acquired.label, CLIPBOARD_LABEL);
        assert_eq!(acquired.png_bytes, PNG_1X1);
    }

    #[test]
    fn over_limit_file_falls_back_to_clipboard() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let big = write_png(dir.path(), "big.png", PNG_2X2);
        let clip = write_png(dir.path(), "clip.png", PNG_1X1);
        let log = dir.path().join("wl-paste.args");
        let paste = clipboard_script(dir.path(), "wl-paste", &clip, &log);
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str());
        let opts = SourceOptions {
            limits: Limits {
                max_image_side: 1,
                ..Limits::default()
            },
            file_wait_ms: 100,
            ..fast_opts()
        };
        let acquired = acquire_event_source(Some(&big), &opts).expect("clipboard fallback");
        assert!(matches!(acquired.origin, SourceOrigin::Clipboard));
        assert_eq!(acquired.png_bytes, PNG_1X1);
        assert_eq!((acquired.image.width(), acquired.image.height()), (1, 1));
    }

    #[test]
    fn file_and_clipboard_failure_returns_combined_error() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let failing = write_exe(
            dir.path(),
            "wl-paste",
            "#!/bin/sh\necho 'no image selection' >&2\nexit 3\n",
        );
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", failing.as_os_str());
        let opts = SourceOptions {
            file_wait_ms: 30,
            ..fast_opts()
        };
        let missing = dir.path().join("missing.png");
        let err = acquire_event_source(Some(&missing), &opts).expect_err("must fail");
        assert_eq!(err.code(), "source_unavailable");
        let message = err.to_string();
        assert!(message.contains("无法获取截图"), "{message}");
        assert!(message.contains("missing.png"), "{message}");
        assert!(message.contains("剪贴板"), "{message}");
        assert!(message.contains("no image selection"), "{message}");
        match err {
            SourceError::Unavailable { file, clipboard } => {
                assert!(file.contains("文件尚未出现"), "{file}");
                assert!(clipboard.contains("退出码 3"), "{clipboard}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn clipboard_tool_failures_are_reported() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");

        let empty = write_exe(dir.path(), "paste-empty", "#!/bin/sh\nexit 0\n");
        {
            let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", empty.as_os_str());
            let err = read_clipboard_png(&fast_opts()).expect_err("empty clipboard");
            assert!(matches!(err, SourceError::Clipboard(_)), "{err:?}");
            assert!(err.to_string().contains("剪贴板"), "{err}");
            assert_eq!(err.code(), "clipboard_unavailable");
        }

        let corrupt = write_exe(dir.path(), "paste-corrupt", "#!/bin/sh\nprintf 'garbage'\n");
        {
            let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", corrupt.as_os_str());
            let err = read_clipboard_png(&fast_opts()).expect_err("corrupt clipboard");
            assert!(matches!(err, SourceError::Clipboard(_)), "{err:?}");
            assert!(err.to_string().contains("解码"), "{err}");
        }

        let failing = write_exe(
            dir.path(),
            "paste-failing",
            "#!/bin/sh\necho 'wayland unavailable' >&2\nexit 5\n",
        );
        {
            let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", failing.as_os_str());
            let err = read_clipboard_png(&fast_opts()).expect_err("failed clipboard tool");
            assert!(matches!(err, SourceError::Clipboard(_)), "{err:?}");
            let message = err.to_string();
            assert!(message.contains("退出码 5"), "{message}");
            assert!(message.contains("wayland unavailable"), "{message}");
        }

        let clip = write_png(dir.path(), "clip.png", PNG_2X2);
        let too_big_script = clipboard_script(
            dir.path(),
            "paste-too-big",
            &clip,
            &dir.path().join("too-big.args"),
        );
        {
            let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", too_big_script.as_os_str());
            let opts = SourceOptions {
                max_paste_bytes: 32,
                ..fast_opts()
            };
            let err = read_clipboard_png(&opts).expect_err("oversized clipboard output");
            assert!(matches!(err, SourceError::Clipboard(_)), "{err:?}");
            assert!(err.to_string().contains("超过上限"), "{err}");
        }
    }

    #[test]
    fn clipboard_timeout_is_reported() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let slow = write_exe(dir.path(), "paste-slow", "#!/bin/sh\nexec sleep 30\n");
        let _guard = EnvGuard::set("PROXIMA_WL_PASTE_BIN", slow.as_os_str());
        let opts = SourceOptions {
            command_timeout: Duration::from_millis(150),
            ..fast_opts()
        };
        let start = Instant::now();
        let err = read_clipboard_png(&opts).expect_err("timeout");
        let elapsed = start.elapsed();
        assert!(matches!(err, SourceError::Clipboard(_)), "{err:?}");
        assert!(err.to_string().contains("超时"), "{err}");
        assert!(elapsed >= Duration::from_millis(130), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "elapsed {elapsed:?}");
    }

    #[test]
    fn manual_capture_queries_focused_output_and_decodes_grim_output() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let png = write_png(dir.path(), "grim.png", PNG_2X2);
        let args_log = dir.path().join("grim.args");
        let niri = write_exe(
            dir.path(),
            "niri-ok",
            r#"#!/bin/sh
if [ "$#" -eq 3 ] && [ "$1" = "msg" ] && [ "$2" = "-j" ] && [ "$3" = "focused-output" ]; then
  printf '%s\n' '{"name":"DVI-D-1","scale":1.2}'
  exit 0
fi
exit 8
"#,
        );
        let grim = write_exe(
            dir.path(),
            "grim",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
                args_log.display(),
                png.display()
            ),
        );
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", niri.as_os_str());
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", grim.as_os_str());
        let acquired = acquire_manual_capture(&fast_opts()).expect("manual capture");
        assert!(matches!(acquired.origin, SourceOrigin::Manual));
        assert_eq!(acquired.label, MANUAL_LABEL);
        assert_eq!(acquired.png_bytes, PNG_2X2);
        assert_eq!((acquired.image.width(), acquired.image.height()), (2, 2));
        let logged = fs::read_to_string(&args_log).expect("grim args log");
        let args: Vec<&str> = logged.lines().collect();
        assert_eq!(args, ["-o", "DVI-D-1", "-t", "png", "-"]);
    }

    #[test]
    fn manual_capture_without_focused_output_omits_output_argument() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let png = write_png(dir.path(), "grim.png", PNG_2X2);
        let args_log = dir.path().join("grim.args");
        let grim = write_exe(
            dir.path(),
            "grim",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
                args_log.display(),
                png.display()
            ),
        );
        let missing_niri = dir.path().join("no-such-niri");
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", missing_niri.as_os_str());
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", grim.as_os_str());
        let acquired = acquire_manual_capture(&fast_opts()).expect("manual capture");
        assert!(matches!(acquired.origin, SourceOrigin::Manual));
        assert_eq!(acquired.png_bytes, PNG_2X2);
        let logged = fs::read_to_string(&args_log).expect("grim args log");
        let args: Vec<&str> = logged.lines().collect();
        assert_eq!(args, ["-t", "png", "-"]);
    }

    #[test]
    fn manual_capture_failures_are_reported() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_niri = dir.path().join("no-such-niri");
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", missing_niri.as_os_str());

        let failing = write_exe(
            dir.path(),
            "grim-failing",
            "#!/bin/sh\necho 'output not found' >&2\nexit 5\n",
        );
        {
            let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", failing.as_os_str());
            let err = acquire_manual_capture(&fast_opts()).expect_err("grim failed");
            assert!(matches!(err, SourceError::Manual(_)), "{err:?}");
            assert_eq!(err.code(), "manual_capture_failed");
            let message = err.to_string();
            assert!(message.contains("退出码 5"), "{message}");
            assert!(message.contains("output not found"), "{message}");
        }

        let empty = write_exe(dir.path(), "grim-empty", "#!/bin/sh\nexit 0\n");
        {
            let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", empty.as_os_str());
            let err = acquire_manual_capture(&fast_opts()).expect_err("grim empty");
            assert!(matches!(err, SourceError::Manual(_)), "{err:?}");
            assert!(err.to_string().contains("未返回图像数据"), "{err}");
        }

        let corrupt = write_exe(dir.path(), "grim-corrupt", "#!/bin/sh\nprintf 'nope'\n");
        {
            let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", corrupt.as_os_str());
            let err = acquire_manual_capture(&fast_opts()).expect_err("grim corrupt");
            assert!(matches!(err, SourceError::Manual(_)), "{err:?}");
            assert!(err.to_string().contains("解码"), "{err}");
        }
    }

    #[test]
    fn manual_capture_timeout_is_reported() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_niri = dir.path().join("no-such-niri");
        let slow = write_exe(dir.path(), "grim-slow", "#!/bin/sh\nexec sleep 30\n");
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", missing_niri.as_os_str());
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", slow.as_os_str());
        let opts = SourceOptions {
            command_timeout: Duration::from_millis(150),
            ..fast_opts()
        };
        let start = Instant::now();
        let err = acquire_manual_capture(&opts).expect_err("timeout");
        let elapsed = start.elapsed();
        assert!(matches!(err, SourceError::Manual(_)), "{err:?}");
        assert!(err.to_string().contains("超时"), "{err}");
        assert!(elapsed >= Duration::from_millis(130), "elapsed {elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "elapsed {elapsed:?}");
    }

    #[test]
    fn focused_output_name_reads_niri_json() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let ok = write_exe(
            dir.path(),
            "niri-ok",
            r#"#!/bin/sh
if [ "$#" -eq 3 ] && [ "$1" = "msg" ] && [ "$2" = "-j" ] && [ "$3" = "focused-output" ]; then
  printf '%s\n' '{"name":"eDP-1","logical":{"x":0,"y":0,"width":1600,"height":900}}'
  exit 0
fi
exit 9
"#,
        );
        {
            let _guard = EnvGuard::set("PROXIMA_NIRI_BIN", ok.as_os_str());
            assert_eq!(
                focused_output_name(Duration::from_millis(500)),
                Some("eDP-1".to_owned())
            );
        }

        let bad_outputs = [
            "#!/bin/sh\nprintf '%s\\n' '{\"name\":42}'\n",
            "#!/bin/sh\nprintf '%s\\n' '{\"name\":\"\"}'\n",
            "#!/bin/sh\nprintf '%s\\n' '{\"name\":\"   \"}'\n",
            "#!/bin/sh\nprintf '%s\\n' 'not json'\n",
            "#!/bin/sh\nprintf '%s\\n' '[1,2,3]'\n",
            "#!/bin/sh\nexit 2\n",
        ];
        for (index, body) in bad_outputs.iter().enumerate() {
            let script = write_exe(dir.path(), &format!("niri-bad-{index}"), body);
            let _guard = EnvGuard::set("PROXIMA_NIRI_BIN", script.as_os_str());
            assert_eq!(
                focused_output_name(Duration::from_millis(500)),
                None,
                "bad output #{index}"
            );
        }
    }

    #[test]
    fn focused_output_name_handles_timeout_and_missing_binary() {
        let _lock = test_env::lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let slow = write_exe(dir.path(), "niri-slow", "#!/bin/sh\nexec sleep 30\n");
        {
            let _guard = EnvGuard::set("PROXIMA_NIRI_BIN", slow.as_os_str());
            let start = Instant::now();
            assert_eq!(focused_output_name(Duration::from_millis(120)), None);
            let elapsed = start.elapsed();
            assert!(elapsed >= Duration::from_millis(100), "elapsed {elapsed:?}");
            assert!(elapsed < Duration::from_secs(3), "elapsed {elapsed:?}");
        }
        let missing = dir.path().join("no-such-niri-bin");
        {
            let _guard = EnvGuard::set("PROXIMA_NIRI_BIN", missing.as_os_str());
            assert_eq!(focused_output_name(Duration::from_millis(200)), None);
        }
    }
}
