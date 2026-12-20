//! Copy an image to the Wayland clipboard as standard `image/png`.
//!
//! Backends are attempted in the configured order:
//!
//! * `copyq` — uses the running CopyQ server. The PNG is piped to
//!   `copyq eval` on stdin; a fixed CopyQ script inserts it as a new history
//!   item at row 0 (`{"image/png": data}`) and selects that row as the
//!   clipboard. This is needed because `copyq copy MIME -` only sets the
//!   clipboard without recording a history entry, while `copyq add` only
//!   accepts text. Verification checks that the system clipboard exposes
//!   `image/png` with matching pixels (via `wl-paste`), that CopyQ's clipboard
//!   serves matching pixels and advertises `image/png`, and that history row 0
//!   still holds the image.
//! * `quickshell` — adapter point for the Quickshell clipboard backend. If
//!   [`ClipboardOptions::quickshell_command`] is empty the backend is skipped.
//!   Otherwise the command runs with its configured arguments followed by the
//!   temporary PNG path, and with `PROXIMA_CLIPBOARD_PNG` (same path) and
//!   `PROXIMA_CLIPBOARD_MIME=image/png` in the environment. The system
//!   clipboard is then verified via `wl-paste`.
//! * `wl-copy` — runs `wl-copy --type image/png` with the PNG bytes on stdin
//!   and verifies the system clipboard via `wl-paste`.
//!
//! The PNG is first validated with [`proxima_core::decode_png`] (default
//! limits) and written to a unique `O_EXCL` 0600 temp file inside the caller's
//! existing private (0700-style, owned by us, non-symlink) temp directory. The
//! temp file is deleted after the backend has taken the data and before
//! verification, so a successful result proves the clipboard survives its
//! removal. Temp files are removed on every return path.
//!
//! Environment overrides for tests: `PROXIMA_COPYQ_BIN`,
//! `PROXIMA_WL_COPY_BIN`, `PROXIMA_WL_PASTE_BIN`.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use proxima_core::{decode_png, Limits, RgbaImage};

use crate::proc::{self, ProcError};

const DEFAULT_COPYQ_BIN: &str = "copyq";
const DEFAULT_WL_COPY_BIN: &str = "wl-copy";
const DEFAULT_WL_PASTE_BIN: &str = "wl-paste";
const MIME_PNG: &str = "image/png";
const SMALL_OUTPUT_CAP: usize = 64 * 1024;
const TEMP_PREFIX: &str = ".proxima-clip-";
const TEMP_SUFFIX: &str = ".png";

/// CopyQ script: read the PNG from stdin, insert it as history row 0, select
/// row 0 (making CopyQ serve it on the clipboard), and print its length.
const COPYQ_INSERT_SCRIPT: &str =
    r#"var d = input(); insert(0, {"image/png": d}); select(0); d.length"#;
/// CopyQ script: emit the raw `image/png` bytes stored in history row 0.
const COPYQ_READ_ROW0_SCRIPT: &str = r#"getItem(0)["image/png"]"#;

#[derive(Debug, Clone)]
pub struct ClipboardOptions {
    /// Backends to try, in order (`copyq`, `quickshell`, `wl-copy`).
    pub backends: Vec<String>,
    /// Quickshell adapter command; empty means the backend is skipped.
    pub quickshell_command: Vec<String>,
    /// Existing private directory for the temporary PNG (mode must have no
    /// group/other permission bits, be a real directory owned by us).
    pub temp_dir: PathBuf,
    /// Timeout for each external clipboard command.
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardSuccess {
    /// Name of the backend that succeeded (`copyq`, `quickshell`, `wl-copy`).
    pub backend: String,
    /// User-presentable Chinese success message.
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("图像数据无效：{0}")]
    InvalidPng(String),
    #[error("剪贴板临时目录不可用：{path}：{reason}")]
    TempDir { path: PathBuf, reason: String },
    #[error("无法写入剪贴板临时文件：{path}：{source}")]
    TempFile {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("未配置任何剪贴板后端")]
    NoBackends,
    #[error("复制到剪贴板失败：{0}")]
    AllFailed(String),
}

impl ClipboardError {
    /// Stable machine-readable error identifier.
    pub fn code(&self) -> &'static str {
        match self {
            ClipboardError::InvalidPng(_) => "invalid_png",
            ClipboardError::TempDir { .. } => "temp_dir",
            ClipboardError::TempFile { .. } => "temp_file",
            ClipboardError::NoBackends => "no_backends",
            ClipboardError::AllFailed(_) => "clipboard_failed",
        }
    }
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("temp guard is armed")
    }

    /// Delete the temp file now. On failure the guard stays armed so Drop
    /// retries once the caller has unwound.
    fn remove_now(&mut self) -> io::Result<()> {
        let Some(path) = self.path.take() else {
            return Ok(());
        };
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => {
                self.path = Some(path);
                Err(e)
            }
        }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn env_bin(var: &str, default: &str) -> String {
    match std::env::var_os(var) {
        Some(value) if !value.is_empty() => {
            value.into_string().unwrap_or_else(|_| default.to_owned())
        }
        _ => default.to_owned(),
    }
}

fn copyq_bin() -> String {
    env_bin("PROXIMA_COPYQ_BIN", DEFAULT_COPYQ_BIN)
}

fn wl_copy_bin() -> String {
    env_bin("PROXIMA_WL_COPY_BIN", DEFAULT_WL_COPY_BIN)
}

fn wl_paste_bin() -> String {
    env_bin("PROXIMA_WL_PASTE_BIN", DEFAULT_WL_PASTE_BIN)
}

fn success_message(backend: &str) -> String {
    match backend {
        "copyq" => "已复制到剪贴板（CopyQ）".to_owned(),
        "quickshell" => "已复制到剪贴板（Quickshell）".to_owned(),
        "wl-copy" => "已复制到剪贴板（wl-copy）".to_owned(),
        other => format!("已复制到剪贴板（{other}）"),
    }
}

/// Copy `png` to the Wayland clipboard using the configured backends.
pub fn copy_image_png(
    png: &[u8],
    opts: &ClipboardOptions,
) -> Result<ClipboardSuccess, ClipboardError> {
    let limits = Limits::default();
    let expected = decode_png(png, &limits)
        .map_err(|e| ClipboardError::InvalidPng(format!("{}（{}）", e, e.code())))?;

    if opts.backends.is_empty() {
        return Err(ClipboardError::NoBackends);
    }
    // Strip trailing slashes so the final component itself (not a symlink
    // bypassed by a trailing slash) is checked.
    let temp_dir = strip_trailing_slashes(&opts.temp_dir);
    validate_temp_dir(&temp_dir)?;

    // Temp file is created lazily for Quickshell, but we always create it up
    // front so a broken temp directory is reported before touching backends.
    let mut temp: Option<TempFileGuard> = Some(write_temp_png(&temp_dir, png)?);

    let mut failures: Vec<String> = Vec::new();
    for raw in &opts.backends {
        let backend = raw.trim();
        match backend {
            "copyq" => {
                if let Err(reason) = run_copyq(png, opts) {
                    failures.push(format!("copyq：{reason}"));
                    continue;
                }
                if let Err(reason) = remove_temp(&mut temp) {
                    failures.push(format!("copyq：无法删除临时文件：{reason}"));
                    continue;
                }
                match verify_copyq(&expected, &limits, opts) {
                    Ok(()) => {
                        return Ok(ClipboardSuccess {
                            backend: "copyq".to_owned(),
                            message: success_message("copyq"),
                        });
                    }
                    Err(reason) => failures.push(format!("copyq：{reason}")),
                }
            }
            "wl-copy" => {
                if let Err(reason) = run_wl_copy(png, opts) {
                    failures.push(format!("wl-copy：{reason}"));
                    continue;
                }
                if let Err(reason) = remove_temp(&mut temp) {
                    failures.push(format!("wl-copy：无法删除临时文件：{reason}"));
                    continue;
                }
                match verify_system_clipboard(&expected, &limits, opts) {
                    Ok(()) => {
                        return Ok(ClipboardSuccess {
                            backend: "wl-copy".to_owned(),
                            message: success_message("wl-copy"),
                        });
                    }
                    Err(reason) => failures.push(format!("wl-copy：{reason}")),
                }
            }
            "quickshell" => {
                if opts.quickshell_command.is_empty() {
                    failures.push(
                        "quickshell：未配置 Quickshell 剪贴板命令（quickshell_clipboard_command 为空，已跳过）"
                            .to_owned(),
                    );
                    continue;
                }
                // A previous backend may have been verified after deleting the
                // temp file; recreate it when Quickshell needs the path.
                if temp.is_none() {
                    match write_temp_png(&temp_dir, png) {
                        Ok(guard) => temp = Some(guard),
                        Err(e) => {
                            failures.push(format!("quickshell：无法重建临时文件：{e}"));
                            continue;
                        }
                    }
                }
                let temp_path = temp.as_ref().map(|g| g.path().to_path_buf());
                let Some(temp_path) = temp_path else {
                    failures.push("quickshell：临时文件不可用".to_owned());
                    continue;
                };
                if let Err(reason) = run_quickshell(&temp_path, opts) {
                    failures.push(format!("quickshell：{reason}"));
                    continue;
                }
                if let Err(reason) = remove_temp(&mut temp) {
                    failures.push(format!("quickshell：无法删除临时文件：{reason}"));
                    continue;
                }
                match verify_system_clipboard(&expected, &limits, opts) {
                    Ok(()) => {
                        return Ok(ClipboardSuccess {
                            backend: "quickshell".to_owned(),
                            message: success_message("quickshell"),
                        });
                    }
                    Err(reason) => failures.push(format!("quickshell：{reason}")),
                }
            }
            other => {
                failures.push(format!("{other}：未知的剪贴板后端"));
            }
        }
    }

    Err(ClipboardError::AllFailed(failures.join("；")))
}

fn remove_temp(temp: &mut Option<TempFileGuard>) -> io::Result<()> {
    if let Some(guard) = temp.as_mut() {
        guard.remove_now()?;
        *temp = None;
    }
    Ok(())
}

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    PathBuf::from(OsStr::from_bytes(&bytes[..end]))
}

fn validate_temp_dir(dir: &Path) -> Result<(), ClipboardError> {
    let bad = |reason: String| ClipboardError::TempDir {
        path: dir.to_path_buf(),
        reason,
    };
    let meta = fs::symlink_metadata(dir).map_err(|e| bad(format!("无法访问：{e}")))?;
    if meta.file_type().is_symlink() {
        return Err(bad("不能是符号链接".to_owned()));
    }
    if !meta.is_dir() {
        return Err(bad("不是目录".to_owned()));
    }
    let euid = rustix::process::geteuid().as_raw();
    if meta.uid() != euid {
        return Err(bad("目录不属于当前用户".to_owned()));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(bad(format!(
            "权限过宽（当前 {:04o}，应仅当前用户可访问，例如 0700）",
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}

fn write_temp_png(temp_dir: &Path, png: &[u8]) -> Result<TempFileGuard, ClipboardError> {
    for _ in 0..16 {
        let mut buf = [0u8; 8];
        getrandom::getrandom(&mut buf).map_err(|e| ClipboardError::TempFile {
            path: temp_dir.to_path_buf(),
            source: io::Error::other(format!("无法生成临时文件名随机数：{e}")),
        })?;
        let name = format!(
            "{TEMP_PREFIX}{}-{}{TEMP_SUFFIX}",
            std::process::id(),
            hex::encode(buf)
        );
        let path = temp_dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                let guard = TempFileGuard::new(path.clone());
                // Exact 0600 even if the process umask removed bits.
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|source| ClipboardError::TempFile {
                        path: path.clone(),
                        source,
                    })?;
                file.write_all(png)
                    .map_err(|source| ClipboardError::TempFile {
                        path: path.clone(),
                        source,
                    })?;
                file.flush().map_err(|source| ClipboardError::TempFile {
                    path: path.clone(),
                    source,
                })?;
                drop(file);
                return Ok(guard);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(ClipboardError::TempFile { path, source }),
        }
    }
    Err(ClipboardError::TempFile {
        path: temp_dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "无法创建唯一的剪贴板临时文件（随机名连续冲突）",
        ),
    })
}

fn spawn_reason(err: ProcError) -> String {
    err.to_string()
}

fn run_copyq(png: &[u8], opts: &ClipboardOptions) -> Result<(), String> {
    let bin = copyq_bin();
    let out = proc::run_command(
        &bin,
        &["eval", COPYQ_INSERT_SCRIPT],
        Some(png),
        opts.timeout,
        SMALL_OUTPUT_CAP,
    )
    .map_err(spawn_reason)?;
    if out.success() {
        Ok(())
    } else {
        Err(out.summary(&bin))
    }
}

fn run_wl_copy(png: &[u8], opts: &ClipboardOptions) -> Result<(), String> {
    let bin = wl_copy_bin();
    let out = proc::run_command(
        &bin,
        &["--type", MIME_PNG],
        Some(png),
        opts.timeout,
        SMALL_OUTPUT_CAP,
    )
    .map_err(spawn_reason)?;
    if out.success() {
        Ok(())
    } else {
        Err(out.summary(&bin))
    }
}

fn run_quickshell(temp_path: &Path, opts: &ClipboardOptions) -> Result<(), String> {
    let Some(program) = opts.quickshell_command.first() else {
        return Err("未配置 Quickshell 剪贴板命令".to_owned());
    };
    let Some(path_str) = temp_path.to_str() else {
        return Err("临时文件路径不是有效的 UTF-8，无法传给 Quickshell 命令".to_owned());
    };
    let mut args: Vec<&str> = opts.quickshell_command[1..]
        .iter()
        .map(String::as_str)
        .collect();
    args.push(path_str);
    let envs = [
        ("PROXIMA_CLIPBOARD_PNG", path_str),
        ("PROXIMA_CLIPBOARD_MIME", MIME_PNG),
    ];
    let out = proc::run_command_with(
        program,
        &args,
        None,
        opts.timeout,
        SMALL_OUTPUT_CAP,
        None,
        &envs,
    )
    .map_err(spawn_reason)?;
    if out.success() {
        Ok(())
    } else {
        Err(out.summary(program))
    }
}

fn decode_clipboard_png(bytes: &[u8], what: &str, limits: &Limits) -> Result<RgbaImage, String> {
    decode_png(bytes, limits).map_err(|e| format!("{what}中的 image/png 无法解码：{e}"))
}

fn compare_pixels(expected: &RgbaImage, actual: &RgbaImage, what: &str) -> Result<(), String> {
    if actual.width() != expected.width()
        || actual.height() != expected.height()
        || actual.data() != expected.data()
    {
        return Err(format!(
            "{what}的图像像素不一致（期望 {}×{}，实际 {}×{}）",
            expected.width(),
            expected.height(),
            actual.width(),
            actual.height()
        ));
    }
    Ok(())
}

fn verify_system_clipboard_once(
    expected: &RgbaImage,
    limits: &Limits,
    opts: &ClipboardOptions,
) -> Result<(), String> {
    let bin = wl_paste_bin();
    let types = proc::run_command(
        &bin,
        &["--list-types"],
        None,
        opts.timeout,
        SMALL_OUTPUT_CAP,
    )
    .map_err(spawn_reason)?;
    if !types.success() {
        return Err(format!("无法查询系统剪贴板类型：{}", types.summary(&bin)));
    }
    let types_text = String::from_utf8_lossy(&types.stdout);
    if !types_text.lines().any(|line| line.trim() == MIME_PNG) {
        let listed: Vec<&str> = types_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        return Err(format!(
            "系统剪贴板缺少 image/png 类型（当前：{}）",
            if listed.is_empty() {
                "无".to_owned()
            } else {
                listed.join(", ")
            }
        ));
    }
    let data = proc::run_command(
        &bin,
        &["--type", MIME_PNG],
        None,
        opts.timeout,
        limits.max_png_bytes,
    )
    .map_err(spawn_reason)?;
    if !data.success() {
        return Err(format!(
            "读取系统剪贴板 image/png 失败：{}",
            data.summary(&bin)
        ));
    }
    let actual = decode_clipboard_png(&data.stdout, "系统剪贴板", limits)?;
    compare_pixels(expected, &actual, "系统剪贴板")
}

/// Verify the system clipboard after a backend that may update it
/// asynchronously:
///
/// * `wl-copy` forks; its parent can exit a few milliseconds before the child
///   owns and serves the selection, so an immediate `wl-paste` may still see
///   the previous clipboard.
/// * Quickshell adapter commands may hand off to a running process.
///
/// Poll until the clipboard contains the expected image, then wait a short
/// settle period and require it to still match. This catches both the initial
/// fork race and a clipboard manager (e.g. CopyQ's monitor/provider) briefly
/// re-taking the selection with stale content afterwards. The whole settle
/// phase is bounded by `min(opts.timeout, 300ms)`.
fn verify_system_clipboard(
    expected: &RgbaImage,
    limits: &Limits,
    opts: &ClipboardOptions,
) -> Result<(), String> {
    const SETTLE_BUDGET: Duration = Duration::from_millis(300);
    const SETTLE_STEP: Duration = Duration::from_millis(20);
    const STABLE_DELAY: Duration = Duration::from_millis(50);

    let budget = opts.timeout.min(SETTLE_BUDGET);
    let deadline = std::time::Instant::now() + budget;
    loop {
        let err = match verify_system_clipboard_once(expected, limits, opts) {
            Ok(()) => {
                std::thread::sleep(STABLE_DELAY);
                match verify_system_clipboard_once(expected, limits, opts) {
                    Ok(()) => return Ok(()),
                    Err(e) => e,
                }
            }
            Err(e) => e,
        };
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(err);
        }
        std::thread::sleep(SETTLE_STEP.min(deadline - now));
    }
}

fn verify_copyq(
    expected: &RgbaImage,
    limits: &Limits,
    opts: &ClipboardOptions,
) -> Result<(), String> {
    verify_system_clipboard_once(expected, limits, opts)?;

    let bin = copyq_bin();
    let types = proc::run_command(
        &bin,
        &["clipboard", "?"],
        None,
        opts.timeout,
        SMALL_OUTPUT_CAP,
    )
    .map_err(spawn_reason)?;
    if !types.success() {
        return Err(format!("CopyQ 剪贴板格式查询失败：{}", types.summary(&bin)));
    }
    let types_text = String::from_utf8_lossy(&types.stdout);
    if !types_text.lines().any(|line| line.trim() == MIME_PNG) {
        return Err("CopyQ 剪贴板未提供 image/png 类型".to_owned());
    }
    let served = proc::run_command(
        &bin,
        &["clipboard", MIME_PNG],
        None,
        opts.timeout,
        limits.max_png_bytes,
    )
    .map_err(spawn_reason)?;
    if !served.success() {
        return Err(format!(
            "读取 CopyQ 剪贴板 image/png 失败：{}",
            served.summary(&bin)
        ));
    }
    let served_img = decode_clipboard_png(&served.stdout, "CopyQ 剪贴板", limits)?;
    compare_pixels(expected, &served_img, "CopyQ 剪贴板")?;

    let row = proc::run_command(
        &bin,
        &["eval", COPYQ_READ_ROW0_SCRIPT],
        None,
        opts.timeout,
        limits.max_png_bytes,
    )
    .map_err(spawn_reason)?;
    if !row.success() {
        return Err(format!(
            "读取 CopyQ 历史第 0 行 image/png 失败：{}",
            row.summary(&bin)
        ));
    }
    let row_img = decode_clipboard_png(&row.stdout, "CopyQ 历史第 0 行", limits)?;
    compare_pixels(expected, &row_img, "CopyQ 历史第 0 行")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    const ENV_VARS: [&str; 3] = [
        "PROXIMA_COPYQ_BIN",
        "PROXIMA_WL_COPY_BIN",
        "PROXIMA_WL_PASTE_BIN",
    ];

    struct EnvLock {
        saved: Vec<(&'static str, Option<OsString>)>,
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvLock {
        fn new() -> Self {
            // Shared crate-wide lock so env-mutating tests in source/watcher
            // (which also override PROXIMA_WL_PASTE_BIN) never overlap.
            let guard = crate::source::test_env::lock();
            let saved = ENV_VARS
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect();
            for name in ENV_VARS {
                std::env::remove_var(name);
            }
            EnvLock {
                saved,
                _guard: guard,
            }
        }

        fn set(&self, name: &str, value: impl AsRef<std::ffi::OsStr>) {
            std::env::set_var(name, value);
        }
    }

    impl Drop for EnvLock {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// 2×2 RGBA PNG with distinct pixels, including a semi-transparent one.
    fn sample_png() -> Vec<u8> {
        make_png(
            2,
            2,
            &[
                255, 0, 0, 255, // red
                0, 255, 0, 255, // green
                0, 0, 255, 128, // half-transparent blue
                255, 255, 255, 255, // white
            ],
        )
    }

    fn make_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(rgba).expect("png data");
        }
        out
    }

    struct Fixture {
        _env: EnvLock,
        root: TempDir,
        state: PathBuf,
        bin: PathBuf,
        temp_dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let env = EnvLock::new();
            let root = TempDir::new().unwrap();
            let state = root.path().join("state");
            let bin = root.path().join("bin");
            let temp_dir = root.path().join("tmp");
            fs::create_dir(&state).unwrap();
            fs::create_dir(&bin).unwrap();
            fs::create_dir(&temp_dir).unwrap();
            fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700)).unwrap();
            Fixture {
                _env: env,
                root,
                state,
                bin,
                temp_dir,
            }
        }

        fn script(&self, name: &str, body: &str) -> PathBuf {
            let path = self.bin.join(name);
            let text = format!(
                "#!/bin/sh\n{}\n",
                body.replace("@STATE@", &self.shell_state())
            );
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn shell_state(&self) -> String {
            let s = self.state.display().to_string();
            assert!(!s.contains('\''), "temp path must not contain quotes");
            s
        }

        fn install_wl_paste(&self) -> PathBuf {
            let path = self.script(
                "fake-wl-paste",
                r#"
state='@STATE@'
if [ "$1" = "--list-types" ]; then
  if [ -f "$state/wl-types.txt" ]; then cat "$state/wl-types.txt"; exit 0; fi
  echo "no selection" >&2; exit 1
elif [ "$1" = "--type" ] && [ "$2" = "image/png" ]; then
  if [ -f "$state/qs-path.txt" ]; then
    p=$(cat "$state/qs-path.txt")
    if [ -e "$p" ]; then echo "temp file still exists: $p" >&2; exit 9; fi
  fi
  if [ -f "$state/wl-clip.bin" ]; then cat "$state/wl-clip.bin"; exit 0; fi
  echo "no image data" >&2; exit 1
else
  echo "fake wl-paste: bad args: $*" >&2; exit 2
fi
"#,
            );
            self._env.set("PROXIMA_WL_PASTE_BIN", &path);
            path
        }

        fn install_wl_copy_ok(&self) -> PathBuf {
            let path = self.script(
                "fake-wl-copy",
                r#"
state='@STATE@'
printf '%s\n' "$@" > "$state/wl-copy-args.txt"
if [ "$1" != "--type" ] || [ "$2" != "image/png" ]; then
  echo "fake wl-copy: bad args: $*" >&2; exit 2
fi
cat > "$state/wl-clip.bin"
printf 'image/png\ntext/plain\n' > "$state/wl-types.txt"
exit 0
"#,
            );
            self._env.set("PROXIMA_WL_COPY_BIN", &path);
            path
        }

        fn install_wl_copy_fail(&self, message: &str) -> PathBuf {
            let path = self.script(
                "fake-wl-copy-fail",
                &format!("echo '{message}' >&2\nexit 1"),
            );
            self._env.set("PROXIMA_WL_COPY_BIN", &path);
            path
        }

        fn install_wl_copy_wrong(&self) -> PathBuf {
            let path = self.script(
                "fake-wl-copy-wrong",
                r#"
state='@STATE@'
cat > /dev/null
printf 'not a png at all' > "$state/wl-clip.bin"
printf 'image/png\n' > "$state/wl-types.txt"
"#,
            );
            self._env.set("PROXIMA_WL_COPY_BIN", &path);
            path
        }

        fn install_copyq_ok(&self) -> PathBuf {
            let path = self.script(
                "fake-copyq",
                r#"
state='@STATE@'
touch "$state/copyq-called"
printf '%s\n' "$@" > "$state/copyq-args.txt"
if [ "$1" = "eval" ]; then
  case "$2" in
    *"insert(0"*)
      cat > "$state/copyq-row0.bin"
      cp "$state/copyq-row0.bin" "$state/copyq-serve.bin"
      cp "$state/copyq-row0.bin" "$state/wl-clip.bin"
      printf 'image/png\ntext/plain\n' > "$state/wl-types.txt"
      wc -c < "$state/copyq-row0.bin" | tr -d ' '
      ;;
    *"getItem(0)"*)
      [ -f "$state/copyq-row0.bin" ] || { echo "no row 0" >&2; exit 1; }
      cat "$state/copyq-row0.bin"
      ;;
    *) echo "fake copyq: unexpected eval script" >&2; exit 2 ;;
  esac
elif [ "$1" = "clipboard" ]; then
  if [ "$2" = "?" ]; then
    [ -f "$state/copyq-serve.bin" ] || { echo "no clipboard" >&2; exit 1; }
    printf 'image/png\napplication/x-copyq-owner\n'
  else
    [ -f "$state/copyq-serve.bin" ] || { echo "no clipboard image" >&2; exit 1; }
    cat "$state/copyq-serve.bin"
  fi
else
  echo "fake copyq: unexpected args: $*" >&2; exit 2
fi
"#,
            );
            self._env.set("PROXIMA_COPYQ_BIN", &path);
            path
        }

        fn install_copyq_fail(&self) -> PathBuf {
            let path = self.script("fake-copyq-fail", "echo 'copyq boom' >&2\nexit 1");
            self._env.set("PROXIMA_COPYQ_BIN", &path);
            path
        }

        fn install_copyq_hang(&self) -> PathBuf {
            let path = self.script("fake-copyq-hang", "exec sleep 30");
            self._env.set("PROXIMA_COPYQ_BIN", &path);
            path
        }

        fn install_copyq_wrong_system(&self) -> PathBuf {
            let path = self.script(
                "fake-copyq-wrong-system",
                r#"
state='@STATE@'
if [ "$1" = "eval" ]; then
  case "$2" in
    *"insert(0"*)
      cat > "$state/copyq-row0.bin"
      cp "$state/copyq-row0.bin" "$state/copyq-serve.bin"
      printf 'not a png' > "$state/wl-clip.bin"
      printf 'image/png\n' > "$state/wl-types.txt"
      ;;
    *"getItem(0)"*)
      cat "$state/copyq-row0.bin"
      ;;
    *) echo "fake copyq: unexpected eval" >&2; exit 2 ;;
  esac
elif [ "$1" = "clipboard" ]; then
  if [ "$2" = "?" ]; then printf 'image/png\n'; else cat "$state/copyq-serve.bin"; fi
else
  echo "fake copyq: unexpected args: $*" >&2; exit 2
fi
"#,
            );
            self._env.set("PROXIMA_COPYQ_BIN", &path);
            path
        }

        fn install_copyq_wrong_history(&self) -> PathBuf {
            let path = self.script(
                "fake-copyq-wrong-history",
                r#"
state='@STATE@'
if [ "$1" = "eval" ]; then
  case "$2" in
    *"insert(0"*)
      cat > "$state/wl-clip.bin"
      cp "$state/wl-clip.bin" "$state/copyq-serve.bin"
      printf 'image/png\n' > "$state/wl-types.txt"
      printf 'history garbage not a png' > "$state/copyq-row0.bin"
      ;;
    *"getItem(0)"*)
      cat "$state/copyq-row0.bin"
      ;;
    *) echo "fake copyq: unexpected eval" >&2; exit 2 ;;
  esac
elif [ "$1" = "clipboard" ]; then
  if [ "$2" = "?" ]; then printf 'image/png\n'; else cat "$state/copyq-serve.bin"; fi
else
  echo "fake copyq: unexpected args: $*" >&2; exit 2
fi
"#,
            );
            self._env.set("PROXIMA_COPYQ_BIN", &path);
            path
        }

        fn install_quickshell_ok(&self) -> PathBuf {
            self.script(
                "fake-quickshell",
                r#"
state='@STATE@'
printf '%s\n' "$@" > "$state/qs-args.txt"
last=''
for a in "$@"; do last="$a"; done
printf '%s\n' "$last" > "$state/qs-path.txt"
printf '%s\n' "${PROXIMA_CLIPBOARD_PNG-}" > "$state/qs-env-png.txt"
printf '%s\n' "${PROXIMA_CLIPBOARD_MIME-}" > "$state/qs-env-mime.txt"
stat -c '%a' "$last" > "$state/qs-mode.txt"
cp "$last" "$state/wl-clip.bin"
printf 'image/png\n' > "$state/wl-types.txt"
"#,
            )
        }

        fn install_quickshell_fail(&self) -> PathBuf {
            self.script("fake-quickshell-fail", "echo 'qs clip boom' >&2\nexit 1")
        }

        fn opts(
            &self,
            backends: &[&str],
            quickshell_command: Vec<String>,
            timeout: Duration,
        ) -> ClipboardOptions {
            ClipboardOptions {
                backends: backends.iter().map(|s| (*s).to_owned()).collect(),
                quickshell_command,
                temp_dir: self.temp_dir.clone(),
                timeout,
            }
        }

        fn state_file(&self, name: &str) -> PathBuf {
            self.state.join(name)
        }

        fn read_state(&self, name: &str) -> Vec<u8> {
            fs::read(self.state_file(name)).unwrap_or_default()
        }

        fn assert_temp_empty(&self) {
            let entries: Vec<String> = fs::read_dir(&self.temp_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(entries.is_empty(), "temp files left behind: {entries:?}");
        }
    }

    fn qs_cmd(path: &Path, extra: &[&str]) -> Vec<String> {
        let mut out = vec![path.to_string_lossy().into_owned()];
        out.extend(extra.iter().map(|s| (*s).to_owned()));
        out
    }

    #[test]
    fn copyq_backend_success_verifies_history_and_system_clipboard() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_ok();
        let png = sample_png();
        let opts = fx.opts(&["copyq"], vec![], Duration::from_secs(2));
        let ok = copy_image_png(&png, &opts).expect("copyq backend should succeed");
        assert_eq!(ok.backend, "copyq");
        assert_eq!(ok.message, "已复制到剪贴板（CopyQ）");
        // CopyQ received the raw PNG on stdin and stored it as row 0.
        assert_eq!(fx.read_state("copyq-row0.bin"), png);
        // The insert script (and only that branch) wrote row 0.
        assert!(fx.state_file("copyq-called").exists());
        fx.assert_temp_empty();
    }

    #[test]
    fn copyq_accepts_reencoded_clipboard_png_with_same_pixels() {
        // Simulate CopyQ/Qt re-encoding the served image differently from the
        // original compressed bytes but with identical pixels.
        let fx = Fixture::new();
        fx.install_wl_paste();
        let png = sample_png();
        let reencoded = {
            // A different valid PNG encoding of the same pixels (different
            // zlib settings/compression) can be built by re-encoding.
            let rgba = [
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 128, 255, 255, 255, 255,
            ];
            let mut out = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut out, 2, 2);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().unwrap();
                // A harmless ancillary chunk yields different compressed bytes
                // for identical pixels, as a clipboard manager's re-encode may.
                writer
                    .write_chunk(png::chunk::ChunkType(*b"tEXt"), b"Software\0proxima-test")
                    .unwrap();
                writer.write_image_data(&rgba).unwrap();
            }
            out
        };
        // Sanity: different compressed bytes for the same pixels.
        assert_ne!(png, reencoded);
        let reencoded_for_script = fx.state.join("reencoded.png");
        fs::write(&reencoded_for_script, &reencoded).unwrap();
        let script = fx.script(
            "fake-copyq-reencoded",
            &format!(
                r#"
state='@STATE@'
if [ "$1" = "eval" ]; then
  case "$2" in
    *"insert(0"*)
      cat > "$state/copyq-row0.bin"
      cp "$state/copyq-row0.bin" "$state/wl-clip.bin"
      cp "{}" "$state/copyq-serve.bin"
      printf 'image/png\n' > "$state/wl-types.txt"
      ;;
    *"getItem(0)"*)
      cat "$state/copyq-row0.bin"
      ;;
  esac
elif [ "$1" = "clipboard" ]; then
  if [ "$2" = "?" ]; then printf 'image/png\n'; else cat "$state/copyq-serve.bin"; fi
fi
"#,
                reencoded_for_script.display()
            ),
        );
        fx._env.set("PROXIMA_COPYQ_BIN", &script);
        let opts = fx.opts(&["copyq"], vec![], Duration::from_secs(2));
        let ok =
            copy_image_png(&png, &opts).expect("re-encoded copyq clipboard must pass pixel check");
        assert_eq!(ok.backend, "copyq");
        fx.assert_temp_empty();
    }

    #[test]
    fn wl_copy_backend_success_and_persistence_after_temp_deletion() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_wl_copy_ok();
        let png = sample_png();
        let opts = fx.opts(&["wl-copy"], vec![], Duration::from_secs(2));
        let ok = copy_image_png(&png, &opts).expect("wl-copy backend should succeed");
        assert_eq!(ok.backend, "wl-copy");
        assert_eq!(ok.message, "已复制到剪贴板（wl-copy）");
        assert_eq!(fx.read_state("wl-clip.bin"), png);
        let args = String::from_utf8(fx.read_state("wl-copy-args.txt")).unwrap();
        assert_eq!(args, "--type\nimage/png\n");
        fx.assert_temp_empty();
    }

    #[test]
    fn falls_back_to_wl_copy_when_copyq_fails() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_fail();
        fx.install_wl_copy_ok();
        let png = sample_png();
        let opts = fx.opts(&["copyq", "wl-copy"], vec![], Duration::from_secs(2));
        let ok = copy_image_png(&png, &opts).expect("wl-copy fallback should succeed");
        assert_eq!(ok.backend, "wl-copy");
        assert_eq!(ok.message, "已复制到剪贴板（wl-copy）");
        assert_eq!(fx.read_state("wl-clip.bin"), png);
        fx.assert_temp_empty();
    }

    #[test]
    fn falls_back_to_wl_copy_when_copyq_verification_fails() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_wrong_system();
        fx.install_wl_copy_ok();
        let png = sample_png();
        let opts = fx.opts(&["copyq", "wl-copy"], vec![], Duration::from_secs(2));
        let ok = copy_image_png(&png, &opts).expect("wl-copy fallback should succeed");
        assert_eq!(ok.backend, "wl-copy");
        fx.assert_temp_empty();
    }

    #[test]
    fn copyq_history_mismatch_is_detected() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_wrong_history();
        let png = sample_png();
        let opts = fx.opts(&["copyq"], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "clipboard_failed");
        let msg = err.to_string();
        assert!(msg.contains("copyq"), "message: {msg}");
        assert!(
            msg.contains("历史第 0 行") || msg.contains("无法解码"),
            "message: {msg}"
        );
        fx.assert_temp_empty();
    }

    #[test]
    fn all_backends_failing_reports_combined_chinese_error() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_fail();
        fx.install_wl_copy_fail("wlcopy boom");
        let png = sample_png();
        let opts = fx.opts(&["copyq", "wl-copy"], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "clipboard_failed");
        let msg = err.to_string();
        assert!(msg.contains("复制到剪贴板失败"), "{msg}");
        assert!(msg.contains("copyq") && msg.contains("copyq boom"), "{msg}");
        assert!(
            msg.contains("wl-copy") && msg.contains("wlcopy boom"),
            "{msg}"
        );
        fx.assert_temp_empty();
    }

    #[test]
    fn invalid_png_is_rejected_before_touching_backends() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_ok();
        fx.install_wl_copy_ok();
        let opts = fx.opts(&["copyq", "wl-copy"], vec![], Duration::from_secs(2));
        let err = copy_image_png(b"definitely not a png", &opts).unwrap_err();
        assert_eq!(err.code(), "invalid_png");
        assert!(!fx.state_file("copyq-called").exists());
        assert!(!fx.state_file("wl-copy-args.txt").exists());
        fx.assert_temp_empty();
    }

    #[test]
    fn temp_directory_must_be_existing_private_real_directory() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_ok();
        let png = sample_png();

        let mut opts = fx.opts(&["copyq"], vec![], Duration::from_secs(2));

        opts.temp_dir = fx.root.path().join("missing");
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "temp_dir");

        opts.temp_dir = fx.state.clone();
        fs::set_permissions(&fx.state, fs::Permissions::from_mode(0o755)).unwrap();
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "temp_dir");
        fs::set_permissions(&fx.state, fs::Permissions::from_mode(0o700)).unwrap();

        opts.temp_dir = fx.state.join("file");
        fs::write(&opts.temp_dir, b"x").unwrap();
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "temp_dir");

        let link_target = fx.root.path().join("real-tmp");
        fs::create_dir(&link_target).unwrap();
        fs::set_permissions(&link_target, fs::Permissions::from_mode(0o700)).unwrap();
        let link = fx.root.path().join("tmp-link");
        std::os::unix::fs::symlink(&link_target, &link).unwrap();
        for candidate in [link.clone(), PathBuf::from(format!("{}/", link.display()))] {
            opts.temp_dir = candidate;
            let err = copy_image_png(&png, &opts).unwrap_err();
            assert_eq!(err.code(), "temp_dir");
        }

        assert!(!fx.state_file("copyq-called").exists());
    }

    #[test]
    fn quickshell_non_utf8_temp_path_is_reported_and_cleaned() {
        use std::os::unix::ffi::OsStringExt;

        let fx = Fixture::new();
        let qs = fx.install_quickshell_ok();
        let weird = fx
            .root
            .path()
            .join(std::ffi::OsString::from_vec(b"tmp-\xff-nonutf8".to_vec()));
        fs::create_dir(&weird).unwrap();
        fs::set_permissions(&weird, fs::Permissions::from_mode(0o700)).unwrap();
        let png = sample_png();
        let mut opts = fx.opts(&["quickshell"], qs_cmd(&qs, &[]), Duration::from_secs(2));
        opts.temp_dir = weird.clone();
        let err = copy_image_png(&png, &opts).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("UTF-8"), "message: {msg}");
        assert!(fs::read_dir(&weird).unwrap().next().is_none());
    }

    #[test]
    fn empty_backends_is_no_backends_error() {
        let fx = Fixture::new();
        let png = sample_png();
        let opts = fx.opts(&[], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "no_backends");
    }

    #[test]
    fn unknown_backend_is_reported_in_combined_error() {
        let fx = Fixture::new();
        let png = sample_png();
        let opts = fx.opts(&["xclip"], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "clipboard_failed");
        assert!(err.to_string().contains("xclip"));
        fx.assert_temp_empty();
    }

    #[test]
    fn missing_binary_is_reported_and_temp_cleaned() {
        let fx = Fixture::new();
        fx._env
            .set("PROXIMA_WL_COPY_BIN", "/nonexistent/proxima-wl-copy");
        let png = sample_png();
        let opts = fx.opts(&["wl-copy"], vec![], Duration::from_secs(1));
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "clipboard_failed");
        let msg = err.to_string();
        assert!(msg.contains("无法启动"), "message: {msg}");
        fx.assert_temp_empty();
    }

    #[test]
    fn wl_copy_verification_wrong_pixels_fails() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_wl_copy_wrong();
        let png = sample_png();
        let opts = fx.opts(&["wl-copy"], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert_eq!(err.code(), "clipboard_failed");
        let msg = err.to_string();
        assert!(msg.contains("系统剪贴板"), "message: {msg}");
        assert!(
            msg.contains("无法解码") || msg.contains("不一致"),
            "message: {msg}"
        );
        fx.assert_temp_empty();
    }

    #[test]
    fn system_clipboard_without_png_type_fails_verification() {
        let fx = Fixture::new();
        // wl-paste always reports only text/plain.
        let paste = fx.script(
            "fake-wl-paste-text-only",
            r#"
if [ "$1" = "--list-types" ]; then printf 'text/plain\n'; exit 0; fi
exit 1
"#,
        );
        fx._env.set("PROXIMA_WL_PASTE_BIN", &paste);
        fx.install_wl_copy_ok();
        let png = sample_png();
        let opts = fx.opts(&["wl-copy"], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("缺少 image/png 类型"), "message: {msg}");
        fx.assert_temp_empty();
    }

    #[test]
    fn timeout_kills_hanging_backend_and_falls_back() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_hang();
        fx.install_wl_copy_ok();
        let png = sample_png();
        let started = std::time::Instant::now();
        let opts = fx.opts(&["copyq", "wl-copy"], vec![], Duration::from_millis(150));
        let ok = copy_image_png(&png, &opts).expect("fallback after timeout");
        let elapsed = started.elapsed();
        assert_eq!(ok.backend, "wl-copy");
        assert!(elapsed < Duration::from_secs(2), "elapsed: {elapsed:?}");
        fx.assert_temp_empty();
    }

    #[test]
    fn hanging_only_backend_times_out_with_error() {
        let fx = Fixture::new();
        fx.install_copyq_hang();
        let png = sample_png();
        let opts = fx.opts(&["copyq"], vec![], Duration::from_millis(150));
        let err = copy_image_png(&png, &opts).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("超时"), "message: {msg}");
        fx.assert_temp_empty();
    }

    #[test]
    fn quickshell_backend_passes_path_args_env_and_verifies_after_deletion() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        let qs = fx.install_quickshell_ok();
        let png = sample_png();
        let opts = fx.opts(
            &["quickshell"],
            qs_cmd(&qs, &["--mode", "image"]),
            Duration::from_secs(2),
        );
        let ok = copy_image_png(&png, &opts).expect("quickshell backend should succeed");
        assert_eq!(ok.backend, "quickshell");
        assert_eq!(ok.message, "已复制到剪贴板（Quickshell）");

        let args: Vec<String> = String::from_utf8(fx.read_state("qs-args.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(args.len(), 3, "args: {args:?}");
        assert_eq!(args[0], "--mode");
        assert_eq!(args[1], "image");
        let passed_path = &args[2];
        assert!(passed_path.contains(".proxima-clip-"), "{passed_path}");
        assert!(passed_path.ends_with(".png"), "{passed_path}");

        // Env mirrors the argument. Trailing newline from printf.
        let env_png = String::from_utf8(fx.read_state("qs-env-png.txt")).unwrap();
        assert_eq!(env_png.trim_end_matches('\n'), passed_path);
        let env_mime = String::from_utf8(fx.read_state("qs-env-mime.txt")).unwrap();
        assert_eq!(env_mime.trim_end_matches('\n'), "image/png");
        // Temp file had exact 0600 permissions when the command ran.
        assert_eq!(
            String::from_utf8(fx.read_state("qs-mode.txt"))
                .unwrap()
                .trim(),
            "600"
        );
        // wl-paste fake failed if the temp file still existed during verify.
        assert_eq!(fx.read_state("wl-clip.bin"), png);
        assert!(!Path::new(passed_path).exists());
        fx.assert_temp_empty();
    }

    #[test]
    fn quickshell_empty_command_is_skipped() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_wl_copy_ok();
        let png = sample_png();

        // Skip quickshell, succeed with wl-copy.
        let opts = fx.opts(&["quickshell", "wl-copy"], vec![], Duration::from_secs(2));
        let ok = copy_image_png(&png, &opts).expect("wl-copy after skipped quickshell");
        assert_eq!(ok.backend, "wl-copy");

        // Only quickshell configured: all skipped -> detailed error.
        let opts = fx.opts(&["quickshell"], vec![], Duration::from_secs(2));
        let err = copy_image_png(&png, &opts).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("quickshell"), "{msg}");
        assert!(msg.contains("未配置") && msg.contains("跳过"), "{msg}");
        fx.assert_temp_empty();
    }

    #[test]
    fn quickshell_failure_falls_back_to_wl_copy() {
        let fx = Fixture::new();
        fx.install_wl_paste();
        let qs = fx.install_quickshell_fail();
        fx.install_wl_copy_ok();
        let png = sample_png();
        let opts = fx.opts(
            &["quickshell", "wl-copy"],
            qs_cmd(&qs, &[]),
            Duration::from_secs(2),
        );
        let ok = copy_image_png(&png, &opts).expect("wl-copy fallback");
        assert_eq!(ok.backend, "wl-copy");
        fx.assert_temp_empty();
    }

    #[test]
    fn quickshell_recreates_temp_file_after_earlier_verification_failure() {
        // CopyQ writes a corrupt system clipboard (verification fails after its
        // temp file is deleted); Quickshell must still receive a valid temp
        // file and then verify successfully.
        let fx = Fixture::new();
        fx.install_wl_paste();
        fx.install_copyq_wrong_system();
        let qs = fx.install_quickshell_ok();
        let png = sample_png();
        let opts = fx.opts(
            &["copyq", "quickshell"],
            qs_cmd(&qs, &["--flag"]),
            Duration::from_secs(2),
        );
        let ok = copy_image_png(&png, &opts).expect("quickshell fallback after copyq verify fail");
        assert_eq!(ok.backend, "quickshell");
        assert_eq!(fx.read_state("wl-clip.bin"), png);
        fx.assert_temp_empty();
    }

    #[test]
    fn wl_copy_hang_times_out_and_cleans_temp() {
        let fx = Fixture::new();
        let hang = fx.script("fake-wl-copy-hang", "exec sleep 30");
        fx._env.set("PROXIMA_WL_COPY_BIN", &hang);
        let png = sample_png();
        let opts = fx.opts(&["wl-copy"], vec![], Duration::from_millis(150));
        let started = std::time::Instant::now();
        let err = copy_image_png(&png, &opts).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout was not enforced"
        );
        assert_eq!(err.code(), "clipboard_failed");
        assert!(err.to_string().contains("超时"), "error: {err}");
        fx.assert_temp_empty();
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(ClipboardError::InvalidPng("x".into()).code(), "invalid_png");
        assert_eq!(
            ClipboardError::TempDir {
                path: PathBuf::from("/x"),
                reason: "r".into()
            }
            .code(),
            "temp_dir"
        );
        assert_eq!(
            ClipboardError::TempFile {
                path: PathBuf::from("/x"),
                source: io::Error::other("x")
            }
            .code(),
            "temp_file"
        );
        assert_eq!(ClipboardError::NoBackends.code(), "no_backends");
        assert_eq!(
            ClipboardError::AllFailed("x".into()).code(),
            "clipboard_failed"
        );
    }
}
