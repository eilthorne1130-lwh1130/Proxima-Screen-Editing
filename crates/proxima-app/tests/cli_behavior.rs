//! Hermetic CLI behaviour tests.
//!
//! Every test runs the built binary with a private temporary
//! `XDG_RUNTIME_DIR`, `HOME`, `XDG_CONFIG_HOME`, save directory and a `PATH`
//! containing only fake scripts inside the temp tree. No test touches the real
//! runtime directory, the real Niri/Quickshell instances, the live clipboard,
//! or the user's configuration.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use proxima_screen_editing::protocol::{
    encode_line, ClientMessage, RectSpec, ServerMessage, SourceKind, StatusInfo, PROTOCOL_VERSION,
};
use rustix::process::{kill_process_group, Pid, Signal};
use tempfile::TempDir;
use wait_timeout::ChildExt;

const BIN: &str = env!("CARGO_BIN_EXE_Proxima-Screen-editing");

struct Sandbox {
    tmp: TempDir,
    runtime: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    bin_dir: PathBuf,
    save_dir: PathBuf,
    log_file: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        let runtime = root.join("runtime");
        let home = root.join("home");
        let config_home = root.join("config");
        let bin_dir = root.join("bin");
        let save_dir = root.join("save");
        let logs = root.join("logs");
        for dir in [&runtime, &home, &config_home, &bin_dir, &logs] {
            fs::create_dir_all(dir).expect("create sandbox dir");
        }
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).expect("chmod runtime");
        let log_file = logs.join("events.log");
        fs::write(&log_file, b"").expect("init fake log");
        Self {
            tmp,
            runtime,
            home,
            config_home,
            bin_dir,
            save_dir,
            log_file,
        }
    }

    fn root(&self) -> &Path {
        self.tmp.path()
    }

    fn base(&self) -> PathBuf {
        self.runtime.join("proxima-screen-editing")
    }

    fn socket(&self) -> PathBuf {
        self.base().join("daemon.sock")
    }

    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .env("PATH", &self.bin_dir)
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("PROXIMA_SAVE_DIR", &self.save_dir)
            .env("PROXIMA_NO_NOTIFY", "1")
            .env("FAKE_LOG", &self.log_file);
        cmd
    }

    fn cmd(&self, args: &[&str]) -> Command {
        self.command(Path::new(BIN), args)
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Output {
        run_cmd(self.cmd(args), timeout)
    }

    fn write_exe(&self, path: &Path, body: &str) -> PathBuf {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("script parent");
        }
        fs::write(path, body).expect("write script");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path.to_path_buf()
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        self.write_exe(&self.bin_dir.join(name), body)
    }

    fn fake_log(&self) -> String {
        fs::read_to_string(&self.log_file).unwrap_or_default()
    }
}

trait IntoCommand {
    fn into_command(self) -> Command;
}

impl IntoCommand for Command {
    fn into_command(self) -> Command {
        self
    }
}

impl IntoCommand for &mut Command {
    fn into_command(self) -> Command {
        std::mem::replace(self, Command::new(""))
    }
}

fn try_run_cmd(cmd: impl IntoCommand, timeout: Duration) -> Result<Output, String> {
    let mut cmd = cmd.into_command();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let stdout_pipe = child.stdout.take().expect("stdout pipe");
    let stderr_pipe = child.stderr.take().expect("stderr pipe");
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stdout_pipe;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stderr_pipe;
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("command timed out after {timeout:?}"));
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("wait failed: {e}"));
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn run_cmd(cmd: impl IntoCommand, timeout: Duration) -> Output {
    try_run_cmd(cmd, timeout).unwrap_or_else(|e| panic!("{e}"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_contains(haystack: &str, needle: &str) {
    assert!(
        haystack.contains(needle),
        "expected substring {needle:?} in:\n{haystack}"
    );
}

fn assert_not_contains(haystack: &str, needle: &str) {
    assert!(
        !haystack.contains(needle),
        "unexpected substring {needle:?} in:\n{haystack}"
    );
}

fn describe(out: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        text(&out.stdout),
        text(&out.stderr)
    )
}

fn message_id(msg: &ClientMessage) -> Option<u64> {
    match msg {
        ClientMessage::Hello { id, .. }
        | ClientMessage::Status { id }
        | ClientMessage::Quit { id }
        | ClientMessage::Capture { id }
        | ClientMessage::Stroke { id, .. }
        | ClientMessage::SetCrop { id, .. }
        | ClientMessage::Undo { id }
        | ClientMessage::Redo { id }
        | ClientMessage::Copy { id }
        | ClientMessage::Save { id }
        | ClientMessage::Cancel { id }
        | ClientMessage::Sync { id } => Some(*id),
        ClientMessage::Shown { .. } => None,
    }
}

fn ensure_private_dir(path: &Path) {
    fs::create_dir_all(path).expect("create dir");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("chmod dir");
}

/// Minimal one-connection fake daemon: answers the CLI hello, then dispatches
/// each request to `reply` until the client closes the connection.
fn spawn_fake_daemon(
    sandbox: &Sandbox,
    reply: impl Fn(&ClientMessage) -> Option<ServerMessage> + Send + 'static,
) -> thread::JoinHandle<Vec<ClientMessage>> {
    let socket = sandbox.socket();
    if let Some(parent) = socket.parent() {
        ensure_private_dir(parent);
    }
    let listener = UnixListener::bind(&socket).expect("bind fake socket");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    thread::spawn(move || {
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            if Instant::now() >= deadline {
                return seen;
            }
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return seen,
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let reader_stream = stream.try_clone().expect("clone fake stream");
        let mut reader = BufReader::new(reader_stream);
        let mut writer = stream;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<ClientMessage>(trimmed) else {
                break;
            };
            seen.push(msg.clone());
            let response = match &msg {
                ClientMessage::Hello {
                    id, role, version, ..
                } => {
                    if *version != PROTOCOL_VERSION {
                        Some(ServerMessage::ack_err(
                            *id,
                            "version_mismatch",
                            "协议版本不匹配",
                        ))
                    } else {
                        Some(ServerMessage::HelloOk {
                            id: *id,
                            version: PROTOCOL_VERSION,
                            role: *role,
                        })
                    }
                }
                other => reply(other),
            };
            if let Some(resp) = response {
                let bytes = encode_line(&resp).expect("encode reply");
                if writer
                    .write_all(&bytes)
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        }
        seen
    })
}

fn pid_alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            if let Some(idx) = stat.rfind(')') {
                let state = stat[idx + 1..].trim_start();
                if state.starts_with('Z') {
                    return false;
                }
            }
            true
        }
        Err(_) => false,
    }
}

fn wait_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn parse_daemon_pid(status_stdout: &str) -> Option<u32> {
    let marker = "后台：运行中（pid ";
    let start = status_stdout.find(marker)? + marker.len();
    let digits: String = status_stdout[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn parse_daemon_pid_from_log(sandbox: &Sandbox) -> Option<u32> {
    let log = fs::read_to_string(sandbox.base().join("daemon.log")).ok()?;
    let marker = "守护进程启动 pid=";
    let start = log.rfind(marker)? + marker.len();
    let digits: String = log[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Best-effort cleanup for tests that auto-start a real daemon binary.
struct DaemonGuard<'a> {
    sandbox: &'a Sandbox,
    pid: Option<u32>,
}

impl Drop for DaemonGuard<'_> {
    fn drop(&mut self) {
        let _ = try_run_cmd(self.sandbox.cmd(&["quit"]), Duration::from_secs(3));
        let pid = self.pid.or_else(|| parse_daemon_pid_from_log(self.sandbox));
        if let Some(pid) = pid {
            if !wait_pid_gone(pid, Duration::from_millis(1500)) {
                if let Some(p) = Pid::from_raw(pid as i32) {
                    let _ = kill_process_group(p, Signal::KILL);
                }
                let _ = wait_pid_gone(pid, Duration::from_millis(500));
            }
        }
    }
}

fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, 2, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer
            .write_image_data(&[200u8; 2 * 2 * 4])
            .expect("png data");
    }
    out
}

const NIRI_DOCTOR_SCRIPT: &str = "#!/bin/sh\n\
printf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_LOG\"\n\
if [ \"$1\" = \"--version\" ]; then\n\
  printf '%s\\n' \"${FAKE_NIRI_VERSION:-niri 26.04 fake}\"\n\
  exit \"${FAKE_NIRI_EXIT:-0}\"\n\
fi\n\
exit 1\n";

const QS_DOCTOR_SCRIPT: &str = "#!/bin/sh\n\
printf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_LOG\"\n\
if [ \"$1\" = \"--version\" ]; then\n\
  printf '%s\\n' \"Quickshell 0.2.0 (fake)\"\n\
  exit 0\n\
fi\n\
exit 1\n";

const UNUSED_DOCTOR_SCRIPT: &str = "#!/bin/sh\n\
printf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_LOG\"\n\
exit 1\n";

fn install_doctor_fakes(sb: &Sandbox) {
    sb.write_script("niri", NIRI_DOCTOR_SCRIPT);
    sb.write_script("qs", QS_DOCTOR_SCRIPT);
    sb.write_script("grim", UNUSED_DOCTOR_SCRIPT);
    sb.write_script("copyq", UNUSED_DOCTOR_SCRIPT);
    sb.write_script("wl-copy", UNUSED_DOCTOR_SCRIPT);
    sb.write_script("wl-paste", UNUSED_DOCTOR_SCRIPT);
    sb.write_script("notify-send", UNUSED_DOCTOR_SCRIPT);
}

#[test]
fn help_and_version_are_exact_and_chinese() {
    let sb = Sandbox::new();
    let out = sb.run(&["--version"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        text(&out.stdout).trim(),
        format!("Proxima-Screen-editing {}", env!("CARGO_PKG_VERSION"))
    );

    let out = sb.run(&["--help"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let help = text(&out.stdout);
    for needle in [
        "截图自动编辑工具",
        "watch",
        "status",
        "quit",
        "doctor",
        "capture",
        "启动截图目录监听",
        "查看后台",
        "释放内存和临时文件",
        "检查依赖",
        "不绑定快捷键",
    ] {
        assert_contains(&help, needle);
    }

    let out = sb.run(&["watch", "--help"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "启动截图目录监听");

    let out = sb.run(&["capture", "--help"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "不绑定快捷键");

    let out = sb.run(&["definitely-not-a-subcommand"], Duration::from_secs(5));
    assert!(!out.status.success(), "{}", describe(&out));
}

#[test]
fn commands_report_missing_runtime_dir_without_autostart() {
    let sb = Sandbox::new();

    let out = run_cmd(
        sb.cmd(&["watch"])
            .env_remove("XDG_RUNTIME_DIR")
            .env("PROXIMA_NO_WATCHER", "1"),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "无法启动后台");
    assert_contains(&err, "XDG_RUNTIME_DIR");

    // No subcommand defaults to `watch`.
    let out = run_cmd(
        sb.cmd(&[]).env_remove("XDG_RUNTIME_DIR"),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "无法启动后台");
    assert_contains(&err, "XDG_RUNTIME_DIR");

    let out = run_cmd(
        sb.cmd(&["status"]).env_remove("XDG_RUNTIME_DIR"),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "XDG_RUNTIME_DIR");
    assert_contains(&text(&out.stderr), "无法连接");

    let out = run_cmd(
        sb.cmd(&["quit"]).env_remove("XDG_RUNTIME_DIR"),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "XDG_RUNTIME_DIR");

    let started = Instant::now();
    let out = run_cmd(
        sb.cmd(&["capture"]).env_remove("XDG_RUNTIME_DIR"),
        Duration::from_secs(5),
    );
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "XDG_RUNTIME_DIR");
    assert_not_contains(&err, "4 秒内未就绪");
    assert!(
        elapsed < Duration::from_secs(2),
        "capture waited {elapsed:?}"
    );
    assert!(!sb.socket().exists());

    let out = run_cmd(
        sb.cmd(&["doctor"]).env_remove("XDG_RUNTIME_DIR"),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(
        &text(&out.stdout),
        "运行时目录：错误 — 未设置 XDG_RUNTIME_DIR",
    );
}

#[test]
fn watch_rejects_invalid_runtime_dir_variants() {
    let sb = Sandbox::new();

    let out = run_cmd(
        sb.cmd(&["watch"])
            .env("XDG_RUNTIME_DIR", "relative/runtime"),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "XDG_RUNTIME_DIR");
    assert_contains(&err, "不是绝对路径");

    let file = sb.root().join("not-a-dir");
    fs::write(&file, b"x").unwrap();
    let out = run_cmd(
        sb.cmd(&["watch"]).env("XDG_RUNTIME_DIR", &file),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "不是普通目录");

    let target = sb.root().join("symlink-target");
    ensure_private_dir(&target);
    let link = sb.root().join("symlink-runtime");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let out = run_cmd(
        sb.cmd(&["watch"]).env("XDG_RUNTIME_DIR", &link),
        Duration::from_secs(5),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "不是普通目录");
    assert!(!target.join("proxima-screen-editing").exists());

    if rustix::process::geteuid().as_raw() != 0 {
        let unwritable = sb.root().join("unwritable-runtime");
        fs::create_dir(&unwritable).unwrap();
        fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o500)).unwrap();
        let out = run_cmd(
            sb.cmd(&["watch"]).env("XDG_RUNTIME_DIR", &unwritable),
            Duration::from_secs(5),
        );
        let _ = fs::set_permissions(&unwritable, fs::Permissions::from_mode(0o700));
        assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
        let err = text(&out.stderr);
        assert_contains(&err, "无法准备运行时目录");
        assert!(!unwritable.join("proxima-screen-editing").exists());
    }
}

#[test]
fn doctor_with_fake_tools_reports_ready_without_side_effects() {
    let sb = Sandbox::new();
    install_doctor_fakes(&sb);

    let out = run_cmd(
        sb.cmd(&["doctor"])
            .env("FAKE_NIRI_VERSION", "niri 26.04 (fake commit)"),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert!(out.stderr.is_empty(), "{}", describe(&out));
    let stdout = text(&out.stdout);

    assert_contains(&stdout, "配置：正常（内置默认值）");
    assert_contains(&stdout, &format!("保存目录：{}", sb.save_dir.display()));
    assert_contains(&stdout, "保存目录存在：否（首次保存时创建）");
    assert_contains(&stdout, "保存目录可写：是（首次保存时将创建）");
    assert_contains(&stdout, "截图目录监听：等待创建");
    assert_contains(&stdout, &format!("{} 尚不存在", sb.save_dir.display()));
    assert_contains(&stdout, "inotify");
    assert_contains(&stdout, &format!("运行时目录：{}", sb.base().display()));
    assert_contains(&stdout, "已嵌入 UI 资源");
    assert_contains(&stdout, "UI 资源解包：正常");
    for bin in [
        "niri",
        "qs",
        "grim",
        "copyq",
        "wl-copy",
        "wl-paste",
        "notify-send",
    ] {
        assert_contains(
            &stdout,
            &format!("依赖 {bin}：{}", sb.bin_dir.join(bin).display()),
        );
    }
    assert_contains(&stdout, "Niri 版本：niri 26.04 (fake commit)");
    assert_not_contains(&stdout, "ScreenshotCaptured");
    assert_contains(&stdout, "Quickshell 版本：Quickshell 0.2.0 (fake)");
    assert_contains(&stdout, "剪贴板可用性：可能可用 — 后端 copyq、wl-copy");
    assert_contains(&stdout, "未写入系统剪贴板实测");
    assert_contains(&stdout, "Proxima-Screen-editing watch");

    // Doctor must not create the save directory or touch files there.
    assert!(!sb.save_dir.exists(), "doctor created the save directory");

    // But runtime UI extraction is genuinely verified.
    let mut found_ui = false;
    for entry in fs::read_dir(sb.base()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("ui-") {
            assert!(entry.file_type().unwrap().is_dir());
            assert!(entry.path().join("shell.qml").is_file());
            found_ui = true;
        }
    }
    assert!(found_ui, "doctor did not extract UI assets");

    // Doctor may run `niri --version` and `qs --version`, but must never invoke
    // clipboard tools or grim (which would risk side effects).
    let log = sb.fake_log();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines,
        vec!["niri --version", "qs --version"],
        "unexpected tool invocations:\n{log}"
    );
}

#[test]
fn doctor_reports_config_path_custom_ui_and_env_overrides() {
    let sb = Sandbox::new();
    let tools = sb.root().join("tools");

    let niri = sb.write_exe(&tools.join("niri"), NIRI_DOCTOR_SCRIPT);
    let grim = sb.write_exe(&tools.join("grim"), UNUSED_DOCTOR_SCRIPT);
    let copyq = sb.write_exe(&tools.join("copyq"), UNUSED_DOCTOR_SCRIPT);
    let wl_paste = sb.write_exe(&tools.join("wl-paste"), UNUSED_DOCTOR_SCRIPT);
    let custom_ui = sb.write_exe(
        &tools.join("custom-ui"),
        "#!/bin/sh\n\
printf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_LOG\"\n\
if [ \"$1\" = \"--version\" ]; then\n\
  printf '%s\\n' 'Quickshell custom 1.2'\n\
  exit 0\n\
fi\n\
exit 0\n",
    );

    let cfg_save = sb.root().join("cfg save");
    let config_dir = sb.config_home.join("proxima-screen-editing");
    fs::create_dir_all(&config_dir).unwrap();
    let config_path = config_dir.join("config.toml");
    fs::write(
        &config_path,
        format!(
            "save_dir = {:?}\nui_command = {:?}\nclipboard_backends = [\"copyq\"]\n",
            cfg_save.display().to_string(),
            custom_ui.display().to_string()
        ),
    )
    .unwrap();

    let out = run_cmd(
        sb.cmd(&["doctor"])
            .env_remove("PROXIMA_SAVE_DIR")
            .env("PROXIMA_NIRI_BIN", &niri)
            .env("PROXIMA_GRIM_BIN", &grim)
            .env("PROXIMA_COPYQ_BIN", &copyq)
            .env("PROXIMA_WL_PASTE_BIN", &wl_paste)
            .env("FAKE_NIRI_VERSION", "niri 26.04 (custom)"),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "配置：正常（");
    assert_contains(&stdout, &config_path.display().to_string());
    assert_contains(&stdout, &format!("保存目录：{}", cfg_save.display()));
    assert_contains(&stdout, "保存目录可写：是（首次保存时将创建）");
    assert_contains(&stdout, "截图目录监听：等待创建");
    assert_contains(&stdout, &format!("{} 尚不存在", cfg_save.display()));
    assert_contains(&stdout, &format!("依赖 niri：{}", niri.display()));
    assert_contains(
        &stdout,
        &format!("依赖 UI 命令：{}（必需，ui_command）", custom_ui.display()),
    );
    assert_not_contains(&stdout, "依赖 qs：");
    assert_contains(&stdout, &format!("依赖 grim：{}", grim.display()));
    assert_contains(&stdout, &format!("依赖 copyq：{}", copyq.display()));
    assert_contains(&stdout, &format!("依赖 wl-paste：{}", wl_paste.display()));
    assert_contains(&stdout, "依赖 wl-copy：未找到");
    assert_contains(
        &stdout,
        "剪贴板可用性：可能可用 — 后端 copyq（命令齐全；未写入系统剪贴板实测）",
    );
    assert_contains(&stdout, "Niri 版本：niri 26.04 (custom)");
    assert_contains(&stdout, "Quickshell 版本：Quickshell custom 1.2");
    assert!(!cfg_save.exists(), "doctor created configured save dir");

    let log = sb.fake_log();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines,
        vec!["niri --version", "custom-ui --version"],
        "unexpected tool invocations:\n{log}"
    );
}

#[test]
fn doctor_reports_missing_required_tools_and_optional_niri() {
    let sb = Sandbox::new();
    sb.write_script("niri", NIRI_DOCTOR_SCRIPT);

    let out = run_cmd(
        sb.cmd(&["doctor"])
            .env("FAKE_NIRI_VERSION", "niri 25.11 (old)\nbuild info"),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = text(&out.stdout);

    assert_contains(
        &stdout,
        &format!("依赖 niri：{}", sb.bin_dir.join("niri").display()),
    );
    assert_contains(&stdout, "依赖 qs：缺少（必需）");
    assert_contains(&stdout, "依赖 grim：缺少（必需）");
    assert_contains(&stdout, "依赖 copyq：未找到");
    assert_contains(&stdout, "依赖 wl-copy：未找到");
    assert_contains(&stdout, "依赖 wl-paste：未找到");
    assert_contains(&stdout, "依赖 notify-send：未找到");
    assert_contains(&stdout, "Niri 版本：niri 25.11 (old)");
    assert_not_contains(&stdout, "ScreenshotCaptured");
    assert_contains(&stdout, "剪贴板可用性：不可用");
    assert_contains(&stdout, "保存目录可写：是");

    // With the remaining required tools present the doctor succeeds; old niri
    // versions are fine because detection no longer depends on niri events.
    sb.write_script("qs", QS_DOCTOR_SCRIPT);
    sb.write_script("grim", UNUSED_DOCTOR_SCRIPT);
    let out = run_cmd(
        sb.cmd(&["doctor"])
            .env("FAKE_NIRI_VERSION", "niri 25.11 (old)"),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "Niri 版本：niri 25.11 (old)");
    assert_contains(&stdout, "截图目录监听：");
    assert_not_contains(&stdout, "ScreenshotCaptured");

    // A niri binary that prints a version but exits non-zero is not trusted.
    let out = run_cmd(
        sb.cmd(&["doctor"])
            .env("FAKE_NIRI_VERSION", "niri 26.04")
            .env("FAKE_NIRI_EXIT", "3"),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "Niri 版本：无法读取");
    assert_not_contains(&stdout, "ScreenshotCaptured");

    // niri is optional: without it, manual capture and directory watching
    // still work, so the doctor stays green.
    let missing_niri = sb.root().join("no-such-niri");
    let out = run_cmd(
        sb.cmd(&["doctor"]).env("PROXIMA_NIRI_BIN", &missing_niri),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "依赖 niri：未找到（可选");
    assert_not_contains(&stdout, "Niri 版本：");
    assert_contains(&stdout, "截图目录监听：");
}

#[test]
fn doctor_checks_save_dir_writability_without_creating_files() {
    let sb = Sandbox::new();
    install_doctor_fakes(&sb);

    if rustix::process::geteuid().as_raw() != 0 {
        let ro = sb.root().join("readonly-parent");
        fs::create_dir(&ro).unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o500)).unwrap();
        let wanted = ro.join("nested-save");
        let out = run_cmd(
            sb.cmd(&["doctor"]).env("PROXIMA_SAVE_DIR", &wanted),
            Duration::from_secs(10),
        );
        let _ = fs::set_permissions(&ro, fs::Permissions::from_mode(0o700));
        assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
        let stdout = text(&out.stdout);
        assert_contains(&stdout, "保存目录存在：否");
        assert_contains(&stdout, "保存目录可写：否");
        assert!(
            !wanted.exists(),
            "doctor created a directory under a read-only parent"
        );
        assert_eq!(fs::read_dir(&ro).unwrap().count(), 0);
    }

    let blocker = sb.root().join("blocker-file");
    fs::write(&blocker, b"keep me").unwrap();
    let out = run_cmd(
        sb.cmd(&["doctor"]).env("PROXIMA_SAVE_DIR", &blocker),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "保存目录存在：是");
    assert_contains(&stdout, "保存目录可写：否");
    assert_contains(&stdout, "不是目录");
    assert_eq!(fs::read(&blocker).unwrap(), b"keep me");

    let nested = blocker.join("sub");
    let out = run_cmd(
        sb.cmd(&["doctor"]).env("PROXIMA_SAVE_DIR", &nested),
        Duration::from_secs(10),
    );
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "保存目录可写：否");
    assert!(!nested.exists());
}

#[test]
fn status_prints_fake_daemon_status_and_enforces_session_id() {
    let sb = Sandbox::new();
    let status = StatusInfo {
        version: PROTOCOL_VERSION,
        daemon_pid: 4242,
        watcher_connected: true,
        screenshot_dir: Some("/tmp/proxima-shots".to_owned()),
        ui_connected: true,
        ui_pid: Some(9001),
        session_active: true,
        session_id: Some(7),
        source_kind: Some(SourceKind::ScreenshotFile),
        source_label: Some("截图 1.png".to_owned()),
        image_width: Some(800),
        image_height: Some(600),
        strokes: Some(3),
        crop: Some(RectSpec {
            x: 10,
            y: 20,
            w: 700,
            h: 500,
        }),
        can_undo: Some(true),
        can_redo: Some(false),
        last_show_ms: Some(123),
    };
    let reply_status = status.clone();
    let handle = spawn_fake_daemon(&sb, move |msg| match msg {
        ClientMessage::Status { id } => Some(ServerMessage::ack_ok(
            *id,
            Some(serde_json::to_value(&reply_status).unwrap()),
        )),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });

    let out = sb.run(&["status"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(
        &stdout,
        "Proxima-Screen-editing 后台：运行中（pid 4242，协议 v1）",
    );
    assert_contains(&stdout, "截图目录监听：已连接（/tmp/proxima-shots）");
    assert_contains(&stdout, "Quickshell 界面：已就绪（pid 9001）");
    assert_contains(
        &stdout,
        "编辑会话：活动中（id 7，来源 截图 1.png，800×600 像素，笔迹 3 条，裁剪 700×500+10+20，可撤销 true，可重做 false）",
    );
    assert_not_contains(&stdout, "Some(");
    assert_contains(&stdout, "上次截图显示耗时：123 ms");

    let seen = handle.join().expect("fake server join");
    assert!(matches!(
        seen.first(),
        Some(ClientMessage::Hello {
            role: proxima_screen_editing::protocol::ClientRole::Cli,
            version,
            ..
        }) if *version == PROTOCOL_VERSION
    ));
    assert!(matches!(seen.get(1), Some(ClientMessage::Status { id: 1 })));
}

#[test]
fn status_inactive_and_error_responses_have_accurate_output() {
    let sb = Sandbox::new();
    let status = StatusInfo {
        version: PROTOCOL_VERSION,
        daemon_pid: 55,
        watcher_connected: false,
        screenshot_dir: None,
        ui_connected: false,
        ui_pid: None,
        session_active: false,
        session_id: None,
        source_kind: None,
        source_label: None,
        image_width: None,
        image_height: None,
        strokes: None,
        crop: None,
        can_undo: None,
        can_redo: None,
        last_show_ms: None,
    };
    let handle = spawn_fake_daemon(&sb, move |msg| match msg {
        ClientMessage::Status { id } => Some(ServerMessage::ack_ok(
            *id,
            Some(serde_json::to_value(&status).unwrap()),
        )),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb.run(&["status"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let stdout = text(&out.stdout);
    assert_contains(&stdout, "截图目录监听：未连接");
    assert_contains(&stdout, "Quickshell 界面：尚未启动（首次截图时启动）");
    assert_contains(&stdout, "编辑会话：无");
    assert_not_contains(&stdout, "上次截图显示耗时");
    let _ = handle.join();

    let sb_err = Sandbox::new();
    let handle = spawn_fake_daemon(&sb_err, |msg| match msg {
        ClientMessage::Status { id } => Some(ServerMessage::ack_err(*id, "busy", "状态暂时不可用")),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb_err.run(&["status"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "查询状态失败：状态暂时不可用");
    assert!(out.stdout.is_empty());
    let _ = handle.join();
}

#[test]
fn quit_handles_success_rejection_and_not_running() {
    let sb = Sandbox::new();
    let handle = spawn_fake_daemon(&sb, |msg| match msg {
        ClientMessage::Quit { id } => Some(ServerMessage::ack_ok(*id, None)),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb.run(&["quit"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "Proxima-Screen-editing 后台已退出");
    let seen = handle.join().expect("join");
    assert!(matches!(seen.get(1), Some(ClientMessage::Quit { id: 1 })));

    let sb_reject = Sandbox::new();
    let handle = spawn_fake_daemon(&sb_reject, |msg| match msg {
        ClientMessage::Quit { id } => Some(ServerMessage::ack_err(*id, "refused", "拒绝退出")),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb_reject.run(&["quit"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "退出失败：拒绝退出");
    assert!(out.stdout.is_empty());
    let _ = handle.join();

    // No daemon and a stale socket path both mean "not running" (exit 0).
    let sb_none = Sandbox::new();
    let out = sb_none.run(&["quit"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "Proxima-Screen-editing 后台未运行");

    ensure_private_dir(&sb_none.base());
    let listener = UnixListener::bind(sb_none.socket()).unwrap();
    drop(listener);
    assert!(fs::symlink_metadata(sb_none.socket())
        .unwrap()
        .file_type()
        .is_socket());

    let out = sb_none.run(&["status"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(3), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "Proxima-Screen-editing 后台未运行");
    let out = sb_none.run(&["quit"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "Proxima-Screen-editing 后台未运行");

    // Status with no socket at all also exits 3.
    let sb_absent = Sandbox::new();
    let out = sb_absent.run(&["status"], Duration::from_secs(5));
    assert_eq!(out.status.code(), Some(3), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "Proxima-Screen-editing 后台未运行");
}

#[test]
fn capture_against_fake_daemon_handles_ack_and_errors() {
    let sb = Sandbox::new();
    let handle = spawn_fake_daemon(&sb, |msg| match msg {
        ClientMessage::Capture { id } => Some(ServerMessage::ack_ok(*id, None)),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb.run(&["capture"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "已触发手动抓屏并打开编辑器");
    let seen = handle.join().expect("join");
    assert!(matches!(
        seen.get(1),
        Some(ClientMessage::Capture { id: 1 })
    ));

    let sb_err = Sandbox::new();
    let handle = spawn_fake_daemon(&sb_err, |msg| match msg {
        ClientMessage::Capture { id } => Some(ServerMessage::ack_err(
            *id,
            "manual_capture_failed",
            "手动抓屏失败：没有可用输出",
        )),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb_err.run(&["capture"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "抓屏失败：手动抓屏失败：没有可用输出");
    assert!(out.stdout.is_empty());
    let _ = handle.join();

    let sb_reject = Sandbox::new();
    let handle = spawn_fake_daemon(&sb_reject, |msg| match msg {
        ClientMessage::Capture { id } => Some(ServerMessage::Ack {
            id: *id,
            ok: false,
            result: None,
            error: None,
        }),
        other => message_id(other).map(|id| ServerMessage::ack_err(id, "unexpected", "unexpected")),
    });
    let out = sb_reject.run(&["capture"], Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "抓屏失败：后台拒绝了抓屏请求");
    let _ = handle.join();
}

#[test]
fn capture_preflight_errors_are_fast_and_do_not_spawn_daemon() {
    let sb = Sandbox::new();

    let bad_config = sb.root().join("bad.toml");
    fs::write(&bad_config, "save_dir = [not valid toml\n").unwrap();
    let started = Instant::now();
    let out = run_cmd(
        sb.cmd(&["capture"]).env("PROXIMA_CONFIG", &bad_config),
        Duration::from_secs(5),
    );
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "无法启动后台：配置错误：");
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    assert!(!sb.socket().exists());
    assert!(!sb.base().join("daemon.lock").exists());

    ensure_private_dir(&sb.base());
    fs::create_dir(sb.socket()).unwrap();
    let started = Instant::now();
    let out = sb.run(&["capture"], Duration::from_secs(5));
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "socket 路径不是普通文件或套接字");
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    assert!(!sb.base().join("daemon.lock").exists());
    assert!(sb.socket().is_dir());
}

#[test]
fn capture_autostart_failure_detects_early_exit_and_reaps_child() {
    let sb = Sandbox::new();
    ensure_private_dir(&sb.base());
    // Force UI extraction to fail after the child has already acquired the
    // single-instance lock: a regular file occupies the ui-<hash8> path.
    let hash = proxima_screen_editing::ui_assets::ui_asset_hash();
    let ui_path = sb.base().join(format!("ui-{}", &hash[..8]));
    fs::write(&ui_path, b"not a directory").unwrap();

    let started = Instant::now();
    let out = sb.run(&["capture"], Duration::from_secs(8));
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let err = text(&out.stderr);
    assert_contains(&err, "无法启动后台：后台进程提前退出");
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    assert!(!sb.socket().exists());
    assert_eq!(fs::read(&ui_path).unwrap(), b"not a directory");

    // The child opened the lock before failing; once it is reaped the lock
    // must be free again (no lingering daemon or zombie holding it).
    let lock_path = sb.base().join("daemon.lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("lock file created by child");
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("lock must be free after failed auto-start child exited");
}

#[test]
fn capture_autostarts_daemon_with_fakes_then_status_quit_and_cleanup() {
    let sb = Sandbox::new();

    // Fake niri/grim for the manual capture path; both are invoked by the
    // daemon through PATH inside the sandbox.
    sb.write_script(
        "niri",
        "#!/bin/sh\n\
printf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_LOG\"\n\
if [ \"$1\" = \"msg\" ]; then\n\
  printf '%s\\n' '{\"name\":\"HEADLESS-1\"}'\n\
  exit 0\n\
fi\n\
if [ \"$1\" = \"--version\" ]; then\n\
  printf '%s\\n' 'niri 26.04 fake'\n\
  exit 0\n\
fi\n\
exit 1\n",
    );
    let png_path = sb.root().join("tiny.png");
    fs::write(&png_path, tiny_png()).unwrap();
    sb.write_script(
        "grim",
        "#!/bin/sh\n\
printf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$FAKE_LOG\"\n\
exec /bin/cat \"$FAKE_PNG\"\n",
    );
    // Fake UI that never opens a window; it stays alive until the daemon quits
    // and reaps it, which keeps the editing session active for status checks.
    let fake_ui = sb.write_exe(
        &sb.root().join("fake-ui"),
        "#!/bin/sh\n\
printf 'fake-ui %s\\n' \"$*\" >> \"$FAKE_LOG\"\n\
exec /bin/sleep 30\n",
    );

    // Pre-create a stale socket to prove capture autostarts after ECONNREFUSED.
    ensure_private_dir(&sb.base());
    let stale = UnixListener::bind(sb.socket()).unwrap();
    drop(stale);
    assert!(fs::symlink_metadata(sb.socket())
        .unwrap()
        .file_type()
        .is_socket());

    let mut guard = DaemonGuard {
        sandbox: &sb,
        pid: None,
    };
    let configure = |cmd: &mut Command| {
        cmd.env("PROXIMA_NO_WATCHER", "1")
            .env("PROXIMA_NO_NOTIFY", "1")
            .env("PROXIMA_UI_COMMAND", &fake_ui)
            .env("FAKE_PNG", &png_path);
    };

    let mut capture = sb.cmd(&["capture"]);
    configure(&mut capture);
    let started = Instant::now();
    let out = run_cmd(capture, Duration::from_secs(10));
    let elapsed = started.elapsed();
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "已触发手动抓屏并打开编辑器");
    assert!(
        elapsed < Duration::from_secs(8),
        "auto-start took too long: {elapsed:?}"
    );
    // Stale socket was replaced by the real daemon's socket.
    assert!(sb.socket().exists());

    let mut status_cmd = sb.cmd(&["status"]);
    configure(&mut status_cmd);
    let out = run_cmd(status_cmd, Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let status_stdout = text(&out.stdout);
    assert_contains(&status_stdout, "Proxima-Screen-editing 后台：运行中");
    assert_contains(&status_stdout, "截图目录监听：未连接");
    assert_contains(&status_stdout, "编辑会话：活动中（id 1");
    assert_contains(&status_stdout, "来源 手动抓屏");
    guard.pid = parse_daemon_pid(&status_stdout);
    assert!(
        guard.pid.is_some(),
        "status output lacked daemon pid:\n{status_stdout}"
    );

    // A second `watch` must detect the live daemon and exit 0 with the
    // AlreadyRunning message instead of starting a duplicate.
    let mut second_watch = sb.cmd(&["watch"]);
    configure(&mut second_watch);
    let out = run_cmd(second_watch, Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "Proxima-Screen-editing 后台已在运行");

    // A second capture while a session is active must report the daemon error.
    let mut busy_capture = sb.cmd(&["capture"]);
    configure(&mut busy_capture);
    let out = run_cmd(busy_capture, Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert_contains(&text(&out.stderr), "抓屏失败：已有截图正在编辑");
    assert!(out.stdout.is_empty());

    let log = sb.fake_log();
    assert_contains(&log, "fake-ui -p ");
    assert_contains(&log, "grim -o HEADLESS-1 -t png -");
    assert_contains(&log, "niri msg -j focused-output");

    let pid = guard.pid.expect("daemon pid");
    let mut quit = sb.cmd(&["quit"]);
    configure(&mut quit);
    let out = run_cmd(quit, Duration::from_secs(8));
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_contains(&text(&out.stdout), "Proxima-Screen-editing 后台已退出");

    // Daemon must clean its socket, session dir and extracted UI, then exit.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let socket_gone = !sb.socket().exists();
        let sessions_gone = !sb.base().join("sessions").exists();
        let ui_gone = fs::read_dir(sb.base())
            .map(|entries| {
                entries
                    .flatten()
                    .all(|entry| !entry.file_name().to_string_lossy().starts_with("ui-"))
            })
            .unwrap_or(true);
        let pid_gone = !pid_alive(pid);
        if socket_gone && sessions_gone && ui_gone && pid_gone {
            break;
        }
        if Instant::now() >= deadline {
            let entries: Vec<String> = fs::read_dir(sb.base())
                .map(|it| {
                    it.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            panic!(
                "daemon cleanup incomplete: socket_gone={socket_gone} sessions_gone={sessions_gone} ui_gone={ui_gone} pid_gone={pid_gone} base_entries={entries:?}"
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    guard.pid = None;
}
