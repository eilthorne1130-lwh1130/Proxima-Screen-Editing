//! Configuration loading for Proxima-Screen-editing.
//!
//! Configuration is read from TOML (`$PROXIMA_CONFIG`, else
//! `$XDG_CONFIG_HOME/proxima-screen-editing/config.toml`, else
//! `~/.config/proxima-screen-editing/config.toml`). A missing file yields the
//! built-in defaults. A few environment variables override individual values
//! after the file is parsed. Unknown TOML keys are tolerated so older binaries
//! keep working when the configuration grows new fields.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use proxima_core::Limits;
use serde::Deserialize;

pub const DEFAULT_SAVE_DIR: &str = "~/Pictures/Screenshots";
pub const DEFAULT_FILENAME_TEMPLATE: &str = "Screenshot from %Y-%m-%d %H-%M-%S.png";
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 2_000;
pub const DEFAULT_FILE_WAIT_MS: u64 = 500;
pub const DEFAULT_UI_COMMAND: &str = "qs";
pub const MIN_TIMEOUT_MS: u64 = 100;
pub const MAX_TIMEOUT_MS: u64 = 10_000;
pub const CONFIG_DIR: &str = "proxima-screen-editing";
pub const CONFIG_FILE: &str = "config.toml";

/// Backends understood by [`crate::clipboard`].
const KNOWN_BACKENDS: [&str; 3] = ["copyq", "wl-copy", "quickshell"];

/// Resolved runtime configuration. All paths are expanded and validated.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Directory used when saving screenshots that did not come from a file.
    pub save_dir: PathBuf,
    /// Directory watched for newly saved screenshots. Defaults to `save_dir`.
    pub screenshot_dir: PathBuf,
    /// `strftime`-like template (only `%Y %m %d %H %M %S %%` are supported).
    pub filename_template: String,
    /// Clipboard backends in the order they should be attempted.
    pub clipboard_backends: Vec<String>,
    /// Optional adapter command for the Quickshell clipboard backend.
    pub quickshell_clipboard_command: Vec<String>,
    /// Timeout applied to external clipboard/helper commands.
    pub command_timeout: Duration,
    /// Maximum time to wait for a freshly written screenshot file.
    pub file_wait_ms: u64,
    /// Image/edit resource limits after clamping to the hard safety envelope.
    pub limits: Limits,
    /// Command used to launch Quickshell.
    pub ui_command: String,
    /// Path of the configuration file that was actually loaded, if any.
    pub config_path: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("未设置 HOME 环境变量，无法展开路径中的 ~")]
    MissingHome,
    #[error("无法读取配置文件 {path}：{source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("无法解析配置文件 {path}：{message}")]
    Parse { path: PathBuf, message: String },
    #[error("配置项 {field} 无效：{message}")]
    Invalid {
        field: &'static str,
        message: String,
    },
}

impl ConfigError {
    /// Stable machine-readable error identifier.
    pub fn code(&self) -> &'static str {
        match self {
            ConfigError::MissingHome => "missing_home",
            ConfigError::Read { .. } => "read",
            ConfigError::Parse { .. } => "parse",
            ConfigError::Invalid { .. } => "invalid",
        }
    }
}

fn invalid(field: &'static str, message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        field,
        message: message.into(),
    }
}

/// Raw TOML representation. Every field falls back to its default when absent,
/// and unknown keys are ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfig {
    save_dir: Option<String>,
    screenshot_dir: Option<String>,
    filename_template: Option<String>,
    clipboard_backends: Option<Vec<String>>,
    quickshell_clipboard_command: Option<Vec<String>>,
    command_timeout_ms: Option<i64>,
    file_wait_ms: Option<i64>,
    limits: Limits,
    ui_command: Option<String>,
}

impl Config {
    /// Load configuration using `$PROXIMA_CONFIG` / XDG defaults.
    pub fn load() -> Result<Config, ConfigError> {
        Config::from_path(None)
    }

    /// Load configuration. When `path` is `Some`, that file is used (and
    /// `$PROXIMA_CONFIG` is ignored for locating it); otherwise the path is
    /// resolved from `$PROXIMA_CONFIG`, `$XDG_CONFIG_HOME`, or `$HOME/.config`.
    /// A missing file is not an error and produces the defaults.
    pub fn from_path(path: Option<&Path>) -> Result<Config, ConfigError> {
        let resolved = resolve_config_path(path)?;
        let mut raw = RawConfig::default();
        let mut config_path = None;
        if let Some(candidate) = resolved {
            match fs::read_to_string(&candidate) {
                Ok(text) => {
                    let parsed: RawConfig =
                        toml::from_str(&text).map_err(|e| ConfigError::Parse {
                            path: candidate.clone(),
                            message: e.to_string(),
                        })?;
                    raw = parsed;
                    config_path = Some(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Missing configuration file: built-in defaults apply.
                }
                Err(source) => {
                    return Err(ConfigError::Read {
                        path: candidate,
                        source,
                    });
                }
            }
        }

        // save_dir: file value (or default) may be overridden by env.
        let raw_save_dir: OsString = match std::env::var_os("PROXIMA_SAVE_DIR") {
            Some(value) => value,
            None => OsString::from(raw.save_dir.unwrap_or_else(|| DEFAULT_SAVE_DIR.to_owned())),
        };
        let save_dir = resolve_dir("save_dir", &raw_save_dir)?;

        // screenshot_dir: file value or env override; defaults to save_dir so
        // the default Niri/GNOME screenshot folder works out of the box.
        let raw_screenshot_dir: Option<OsString> = match std::env::var_os("PROXIMA_SCREENSHOT_DIR")
        {
            Some(value) => Some(value),
            None => raw.screenshot_dir.map(OsString::from),
        };
        let screenshot_dir = match raw_screenshot_dir {
            Some(raw) => resolve_dir("screenshot_dir", &raw)?,
            None => save_dir.clone(),
        };

        let filename_template = raw
            .filename_template
            .unwrap_or_else(|| DEFAULT_FILENAME_TEMPLATE.to_owned());
        validate_filename_template(&filename_template)?;

        let raw_backends: Vec<String> = match std::env::var_os("PROXIMA_CLIPBOARD_BACKENDS") {
            Some(value) => {
                let text = value
                    .into_string()
                    .map_err(|_| invalid("clipboard_backends", "环境变量不是有效的 UTF-8"))?;
                text.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            }
            None => raw
                .clipboard_backends
                .unwrap_or_else(|| vec!["copyq".to_owned(), "wl-copy".to_owned()]),
        };
        let clipboard_backends = validate_backends(&raw_backends)?;

        let quickshell_clipboard_command = raw.quickshell_clipboard_command.unwrap_or_default();
        validate_command(
            "quickshell_clipboard_command",
            &quickshell_clipboard_command,
        )?;

        let command_timeout_ms = raw
            .command_timeout_ms
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS as i64);
        let command_timeout_ms = validate_timeout("command_timeout_ms", command_timeout_ms)?;

        let file_wait_ms = raw.file_wait_ms.unwrap_or(DEFAULT_FILE_WAIT_MS as i64);
        let file_wait_ms = validate_timeout("file_wait_ms", file_wait_ms)?;

        let limits = raw.limits.clamped();

        let ui_command = match std::env::var_os("PROXIMA_UI_COMMAND") {
            Some(value) => value
                .into_string()
                .map_err(|_| invalid("ui_command", "环境变量不是有效的 UTF-8"))?,
            None => raw
                .ui_command
                .unwrap_or_else(|| DEFAULT_UI_COMMAND.to_owned()),
        };
        validate_ui_command(&ui_command)?;

        Ok(Config {
            save_dir,
            screenshot_dir,
            filename_template,
            clipboard_backends,
            quickshell_clipboard_command,
            command_timeout: Duration::from_millis(command_timeout_ms),
            file_wait_ms,
            limits,
            ui_command,
            config_path,
        })
    }
}

/// Resolve which configuration file to attempt to read. `Ok(None)` means no
/// location could be determined (only possible when HOME is unset and neither
/// an explicit path, `$PROXIMA_CONFIG`, nor `$XDG_CONFIG_HOME` is available).
fn resolve_config_path(explicit: Option<&Path>) -> Result<Option<PathBuf>, ConfigError> {
    if let Some(path) = explicit {
        return Ok(Some(expand_tilde(path.as_os_str())?));
    }
    if let Some(value) = std::env::var_os("PROXIMA_CONFIG") {
        if !value.is_empty() {
            return Ok(Some(expand_tilde(&value)?));
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            let xdg = PathBuf::from(xdg);
            if xdg.is_absolute() {
                return Ok(Some(xdg.join(CONFIG_DIR).join(CONFIG_FILE)));
            }
        }
    }
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => {
            let home = PathBuf::from(home);
            if !home.is_absolute() {
                return Err(invalid("HOME", "HOME 必须是绝对路径"));
            }
            Ok(Some(
                home.join(".config").join(CONFIG_DIR).join(CONFIG_FILE),
            ))
        }
        _ => Ok(None),
    }
}

/// The HOME directory as an absolute path; errors when unset, empty or
/// relative.
fn home_dir() -> Result<PathBuf, ConfigError> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or(ConfigError::MissingHome)?;
    let path = PathBuf::from(home);
    if !path.is_absolute() {
        return Err(invalid("HOME", "HOME 必须是绝对路径"));
    }
    Ok(path)
}

/// Expand a leading `~` or `~/` using HOME; all other inputs are returned
/// unchanged (relative paths are rejected later where absolute paths are
/// required).
fn expand_tilde(raw: &OsStr) -> Result<PathBuf, ConfigError> {
    let bytes = raw.as_bytes();
    if bytes == b"~" {
        home_dir()
    } else if bytes.starts_with(b"~/") {
        let rest = OsStr::from_bytes(&bytes[2..]);
        Ok(home_dir()?.join(rest))
    } else {
        Ok(PathBuf::from(raw))
    }
}

fn resolve_dir(field: &'static str, raw: &OsStr) -> Result<PathBuf, ConfigError> {
    let expanded = expand_tilde(raw)?;
    if expanded.as_os_str().as_bytes().contains(&0) {
        return Err(invalid(field, "路径不能包含 NUL 字节"));
    }
    if !expanded.is_absolute() {
        return Err(invalid(
            field,
            format!("必须是绝对路径（当前为 {}）", expanded.display()),
        ));
    }
    Ok(expanded)
}

fn validate_filename_template(template: &str) -> Result<(), ConfigError> {
    if template.is_empty() {
        return Err(invalid("filename_template", "不能为空"));
    }
    if template.contains('/') {
        return Err(invalid("filename_template", "不能包含路径分隔符 /"));
    }
    if template.contains('\0') {
        return Err(invalid("filename_template", "不能包含 NUL 字节"));
    }
    if !template.ends_with(".png") {
        return Err(invalid("filename_template", "必须以 .png 结尾"));
    }
    Ok(())
}

fn validate_backends(raw: &[String]) -> Result<Vec<String>, ConfigError> {
    let mut out: Vec<String> = Vec::new();
    for entry in raw {
        let name = entry.trim();
        if !KNOWN_BACKENDS.contains(&name) {
            return Err(invalid(
                "clipboard_backends",
                format!("未知后端 {entry:?}（仅支持 copyq、wl-copy、quickshell）"),
            ));
        }
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    }
    Ok(out)
}

fn validate_command(field: &'static str, command: &[String]) -> Result<(), ConfigError> {
    if let Some(first) = command.first() {
        if first.trim().is_empty() {
            return Err(invalid(field, "命令名不能为空"));
        }
    }
    for arg in command {
        if arg.contains('\0') {
            return Err(invalid(field, "参数不能包含 NUL 字节"));
        }
    }
    Ok(())
}

fn validate_timeout(field: &'static str, value: i64) -> Result<u64, ConfigError> {
    if !(MIN_TIMEOUT_MS as i64..=MAX_TIMEOUT_MS as i64).contains(&value) {
        return Err(invalid(
            field,
            format!("必须在 {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS} 毫秒之间（当前为 {value}）"),
        ));
    }
    Ok(value as u64)
}

fn validate_ui_command(command: &str) -> Result<(), ConfigError> {
    if command.trim().is_empty() {
        return Err(invalid("ui_command", "不能为空"));
    }
    if command.contains('\0') {
        return Err(invalid("ui_command", "不能包含 NUL 字节"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const ENV_VARS: [&str; 7] = [
        "HOME",
        "XDG_CONFIG_HOME",
        "PROXIMA_CONFIG",
        "PROXIMA_SAVE_DIR",
        "PROXIMA_SCREENSHOT_DIR",
        "PROXIMA_CLIPBOARD_BACKENDS",
        "PROXIMA_UI_COMMAND",
    ];

    /// Serializes environment access across the crate's unit tests (shared
    /// with source/watcher tests via `source::test_env`) and restores all
    /// touched variables.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn new() -> Self {
            let lock = crate::source::test_env::lock();
            let saved = ENV_VARS
                .iter()
                .map(|name| (*name, std::env::var_os(name)))
                .collect();
            for name in ENV_VARS {
                std::env::remove_var(name);
            }
            EnvGuard { saved, _lock: lock }
        }

        fn set(&self, name: &str, value: impl AsRef<OsStr>) {
            std::env::set_var(name, value);
        }

        fn unset(&self, name: &str) {
            std::env::remove_var(name);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    fn write_config(dir: &TempDir, contents: &str) -> PathBuf {
        let path = dir.path().join("config.toml");
        fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn defaults_when_no_config_file() {
        let env = EnvGuard::new();
        let home = TempDir::new().unwrap();
        env.set("HOME", home.path());
        let cfg = Config::load().unwrap();
        assert_eq!(cfg.save_dir, home.path().join("Pictures/Screenshots"));
        assert_eq!(cfg.screenshot_dir, home.path().join("Pictures/Screenshots"));
        assert_eq!(cfg.filename_template, DEFAULT_FILENAME_TEMPLATE);
        assert_eq!(cfg.clipboard_backends, vec!["copyq", "wl-copy"]);
        assert!(cfg.quickshell_clipboard_command.is_empty());
        assert_eq!(cfg.command_timeout, Duration::from_millis(2_000));
        assert_eq!(cfg.file_wait_ms, 500);
        assert_eq!(cfg.limits, Limits::default());
        assert_eq!(cfg.ui_command, "qs");
        assert!(cfg.config_path.is_none());
    }

    #[test]
    fn missing_home_is_an_error_for_default_save_dir() {
        let _env = EnvGuard::new();
        let err = Config::load().unwrap_err();
        assert!(matches!(err, ConfigError::MissingHome));
        assert_eq!(err.code(), "missing_home");
        assert!(err.to_string().contains("HOME"));
    }

    #[test]
    fn full_toml_file_is_loaded() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let path = write_config(
            &temp,
            r#"
save_dir = "/tmp/proxima-shots"
screenshot_dir = "/tmp/proxima-watch"
filename_template = "截图 %Y-%m-%d %H.%M.%S.png"
clipboard_backends = ["quickshell", "copyq", "wl-copy", "copyq"]
quickshell_clipboard_command = ["qs", "-p", "/opt/ui", "clip"]
command_timeout_ms = 3500
file_wait_ms = 750
ui_command = "qs-custom"
unknown_key = "ignored"

[limits]
max_image_pixels = 999_999_999_999
max_image_side = 999_999
max_strokes = 12
max_stroke_width = 99_999.0
some_future_key = true
"#,
        );
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.save_dir, PathBuf::from("/tmp/proxima-shots"));
        assert_eq!(cfg.screenshot_dir, PathBuf::from("/tmp/proxima-watch"));
        assert_eq!(cfg.filename_template, "截图 %Y-%m-%d %H.%M.%S.png");
        assert_eq!(
            cfg.clipboard_backends,
            vec!["quickshell", "copyq", "wl-copy"]
        );
        assert_eq!(
            cfg.quickshell_clipboard_command,
            vec!["qs", "-p", "/opt/ui", "clip"]
        );
        assert_eq!(cfg.command_timeout, Duration::from_millis(3_500));
        assert_eq!(cfg.file_wait_ms, 750);
        assert_eq!(cfg.ui_command, "qs-custom");
        assert_eq!(cfg.config_path.as_deref(), Some(path.as_path()));
        // Limits are clamped into the hard safety envelope.
        assert_eq!(cfg.limits.max_image_pixels, 100_000_000);
        assert_eq!(cfg.limits.max_image_side, 32_768);
        assert_eq!(cfg.limits.max_strokes, 12);
        assert_eq!(cfg.limits.max_stroke_width, 1024.0);
        assert_eq!(cfg.limits.max_points_per_stroke, 50_000);
    }

    #[test]
    fn missing_explicit_path_yields_defaults() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let missing = temp.path().join("does-not-exist.toml");
        let cfg = Config::from_path(Some(&missing)).unwrap();
        assert_eq!(cfg.save_dir, temp.path().join("Pictures/Screenshots"));
        assert_eq!(cfg.screenshot_dir, temp.path().join("Pictures/Screenshots"));
        assert!(cfg.config_path.is_none());
    }

    #[test]
    fn tilde_save_dir_expands_using_home() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let path = write_config(&temp, "save_dir = \"~/Shots/编辑 图\"\n");
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.save_dir, temp.path().join("Shots/编辑 图"));

        let path = write_config(&temp, "save_dir = \"~\"\n");
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.save_dir, temp.path());
    }

    #[test]
    fn relative_or_other_user_tilde_save_dir_is_rejected() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        for bad in ["relative/path", "~other/shots", "", "~/../relative"] {
            // "~/../relative" expands to an absolute path (allowed by shape),
            // so only assert rejection for the first three.
            let path = write_config(&temp, &format!("save_dir = {bad:?}\n"));
            let result = Config::from_path(Some(&path));
            if bad == "~/../relative" {
                assert!(result.is_ok());
            } else {
                let err = result.unwrap_err();
                assert!(matches!(
                    err,
                    ConfigError::Invalid {
                        field: "save_dir",
                        ..
                    }
                ));
                assert_eq!(err.code(), "invalid");
            }
        }
    }

    #[test]
    fn tilde_expansion_requires_home() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let path = write_config(&temp, "save_dir = \"~/Shots\"\n");
        env.unset("HOME");
        let err = Config::from_path(Some(&path)).unwrap_err();
        assert!(matches!(err, ConfigError::MissingHome));
    }

    #[test]
    fn invalid_templates_are_rejected() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        // Raw TOML string literals so the NUL case uses a valid `\u0000` escape.
        let cases = [
            ("\"\"", "empty"),
            ("\"no-extension.jpg\"", "wrong extension"),
            ("\"dir/shot.png\"", "separator"),
            ("\"nul\\u0000.png\"", "NUL"),
            ("\"shot.png.bak\"", "suffix after extension"),
        ];
        for (literal, label) in cases {
            let path = write_config(&temp, &format!("filename_template = {literal}\n"));
            let err = Config::from_path(Some(&path)).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Invalid {
                        field: "filename_template",
                        ..
                    }
                ),
                "{label} template should be rejected, got {err:?}"
            );
        }
    }

    #[test]
    fn invalid_backends_are_rejected() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        for bad in ["xclip", "copyq, wl-copy, nope", "CopyQ"] {
            env.set("PROXIMA_CLIPBOARD_BACKENDS", bad);
            let err = Config::load().unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Invalid {
                        field: "clipboard_backends",
                        ..
                    }
                ),
                "backends {bad:?} should be rejected, got {err:?}"
            );
        }
    }

    #[test]
    fn backends_dedupe_preserves_order_and_supports_empty() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        env.set(
            "PROXIMA_CLIPBOARD_BACKENDS",
            " wl-copy, copyq ,wl-copy,,quickshell ",
        );
        let cfg = Config::load().unwrap();
        assert_eq!(
            cfg.clipboard_backends,
            vec!["wl-copy", "copyq", "quickshell"]
        );

        env.set("PROXIMA_CLIPBOARD_BACKENDS", "");
        let cfg = Config::load().unwrap();
        assert!(cfg.clipboard_backends.is_empty());
    }

    #[test]
    fn timeouts_are_bounded() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        for good in [100i64, 10_000] {
            let path = write_config(
                &temp,
                &format!("command_timeout_ms = {good}\nfile_wait_ms = {good}\n"),
            );
            let cfg = Config::from_path(Some(&path)).unwrap();
            assert_eq!(cfg.command_timeout, Duration::from_millis(good as u64));
            assert_eq!(cfg.file_wait_ms, good as u64);
        }
        for bad in [99i64, 10_001, -1] {
            let path = write_config(&temp, &format!("command_timeout_ms = {bad}\n"));
            let err = Config::from_path(Some(&path)).unwrap_err();
            assert!(matches!(
                err,
                ConfigError::Invalid {
                    field: "command_timeout_ms",
                    ..
                }
            ));
            let path = write_config(&temp, &format!("file_wait_ms = {bad}\n"));
            let err = Config::from_path(Some(&path)).unwrap_err();
            assert!(matches!(
                err,
                ConfigError::Invalid {
                    field: "file_wait_ms",
                    ..
                }
            ));
        }
    }

    #[test]
    fn parse_and_read_errors_are_reported() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let path = write_config(&temp, "save_dir = [unterminated\n");
        let err = Config::from_path(Some(&path)).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
        assert_eq!(err.code(), "parse");
        assert!(err.to_string().contains("config.toml"));

        // A directory cannot be read as a TOML file.
        let dir_path = temp.path().join("config-dir");
        fs::create_dir(&dir_path).unwrap();
        let err = Config::from_path(Some(&dir_path)).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }));
        assert_eq!(err.code(), "read");
    }

    #[test]
    fn env_overrides_apply_on_top_of_file() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let path = write_config(
            &temp,
            r#"
save_dir = "/from/file"
screenshot_dir = "/watch/from/file"
filename_template = "file.png"
clipboard_backends = ["quickshell"]
quickshell_clipboard_command = ["qs", "clip"]
ui_command = "qs-file"
"#,
        );
        env.set("PROXIMA_CONFIG", &path);
        env.set("PROXIMA_SAVE_DIR", "~/env-shots");
        env.set("PROXIMA_SCREENSHOT_DIR", "/watch/from/env");
        env.set("PROXIMA_CLIPBOARD_BACKENDS", "copyq,wl-copy");
        env.set("PROXIMA_UI_COMMAND", "qs-env");
        let cfg = Config::load().unwrap();
        assert_eq!(cfg.config_path.as_deref(), Some(path.as_path()));
        assert_eq!(cfg.save_dir, temp.path().join("env-shots"));
        assert_eq!(cfg.screenshot_dir, PathBuf::from("/watch/from/env"));
        assert_eq!(cfg.filename_template, "file.png");
        assert_eq!(cfg.clipboard_backends, vec!["copyq", "wl-copy"]);
        assert_eq!(cfg.quickshell_clipboard_command, vec!["qs", "clip"]);
        assert_eq!(cfg.ui_command, "qs-env");
    }

    #[test]
    fn screenshot_dir_defaults_to_save_dir_and_accepts_tilde_and_overrides() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());

        // save_dir also moves the default watch directory.
        let path = write_config(&temp, "save_dir = \"~/Shots\"\n");
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.save_dir, temp.path().join("Shots"));
        assert_eq!(cfg.screenshot_dir, temp.path().join("Shots"));

        // An explicit screenshot_dir expands ~ and is independent of save_dir.
        let path = write_config(
            &temp,
            "save_dir = \"~/Out\"\nscreenshot_dir = \"~/Pictures/Shots\"\n",
        );
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.save_dir, temp.path().join("Out"));
        assert_eq!(cfg.screenshot_dir, temp.path().join("Pictures/Shots"));

        // PROXIMA_SCREENSHOT_DIR wins over the file.
        env.set("PROXIMA_SCREENSHOT_DIR", "~/EnvWatch");
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.screenshot_dir, temp.path().join("EnvWatch"));
        env.unset("PROXIMA_SCREENSHOT_DIR");
        env.set("PROXIMA_SAVE_DIR", "~/EnvSave");
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert_eq!(cfg.save_dir, temp.path().join("EnvSave"));
        assert_eq!(cfg.screenshot_dir, temp.path().join("Pictures/Shots"));

        // Relative or empty paths are rejected with the right field name.
        for bad in ["relative/watch", "", "~other/watch"] {
            let path = write_config(&temp, &format!("screenshot_dir = {bad:?}\n"));
            let err = Config::from_path(Some(&path)).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Invalid {
                        field: "screenshot_dir",
                        ..
                    }
                ),
                "screenshot_dir {bad:?} should be rejected, got {err:?}"
            );
        }

        // Tilde expansion needs HOME.
        let path = write_config(&temp, "screenshot_dir = \"~/W\"\n");
        env.unset("HOME");
        let err = Config::from_path(Some(&path)).unwrap_err();
        assert!(matches!(err, ConfigError::MissingHome));
    }

    #[test]
    fn config_resolution_prefers_proxima_config_then_xdg_then_home() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let xdg = temp.path().join("xdg");
        fs::create_dir_all(xdg.join(CONFIG_DIR)).unwrap();
        fs::create_dir_all(home.join(".config").join(CONFIG_DIR)).unwrap();
        fs::write(
            xdg.join(CONFIG_DIR).join(CONFIG_FILE),
            "ui_command = \"from-xdg\"\n",
        )
        .unwrap();
        fs::write(
            home.join(".config").join(CONFIG_DIR).join(CONFIG_FILE),
            "ui_command = \"from-home\"\n",
        )
        .unwrap();
        let explicit = temp.path().join("explicit.toml");
        fs::write(&explicit, "ui_command = \"from-proxima-config\"\n").unwrap();
        env.set("HOME", &home);

        // XDG_CONFIG_HOME wins over ~/.config.
        env.set("XDG_CONFIG_HOME", &xdg);
        let cfg = Config::load().unwrap();
        assert_eq!(cfg.ui_command, "from-xdg");
        assert_eq!(
            cfg.config_path.as_deref(),
            Some(xdg.join(CONFIG_DIR).join(CONFIG_FILE).as_path())
        );

        // PROXIMA_CONFIG wins over XDG_CONFIG_HOME.
        env.set("PROXIMA_CONFIG", &explicit);
        let cfg = Config::load().unwrap();
        assert_eq!(cfg.ui_command, "from-proxima-config");

        // Without XDG_CONFIG_HOME, ~/.config is the fallback.
        env.unset("PROXIMA_CONFIG");
        env.unset("XDG_CONFIG_HOME");
        let cfg = Config::load().unwrap();
        assert_eq!(cfg.ui_command, "from-home");
        assert_eq!(
            cfg.config_path.as_deref(),
            Some(
                home.join(".config")
                    .join(CONFIG_DIR)
                    .join(CONFIG_FILE)
                    .as_path()
            )
        );
    }

    #[test]
    fn invalid_commands_are_rejected() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());

        env.set("PROXIMA_UI_COMMAND", "   ");
        let err = Config::load().unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Invalid {
                field: "ui_command",
                ..
            }
        ));

        env.unset("PROXIMA_UI_COMMAND");
        let path = write_config(&temp, "quickshell_clipboard_command = [\"\", \"arg\"]\n");
        let err = Config::from_path(Some(&path)).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Invalid {
                field: "quickshell_clipboard_command",
                ..
            }
        ));

        let path = write_config(
            &temp,
            "quickshell_clipboard_command = [\"qs\", \"a\\u0000b\"]\n",
        );
        let err = Config::from_path(Some(&path)).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Invalid {
                field: "quickshell_clipboard_command",
                ..
            }
        ));
    }

    #[test]
    fn empty_quickshell_command_list_is_allowed() {
        let env = EnvGuard::new();
        let temp = TempDir::new().unwrap();
        env.set("HOME", temp.path());
        let path = write_config(&temp, "quickshell_clipboard_command = []\n");
        let cfg = Config::from_path(Some(&path)).unwrap();
        assert!(cfg.quickshell_clipboard_command.is_empty());
    }
}
