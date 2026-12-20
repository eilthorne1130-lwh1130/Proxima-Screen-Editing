//! Extreme-environment integration tests for the daemon and CLI binary.
//!
//! Everything runs in temporary directories with an explicitly cleared
//! environment, a fake UI command and fake niri/grim scripts. No real desktop,
//! Wayland session, clipboard or user service is touched.

use std::env;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use proxima_core::{encode_png, RgbaImage};
use proxima_screen_editing::ipc::{read_line_limited, LineRead};
use proxima_screen_editing::protocol::{
    ClientMessage, ClientRole, ServerMessage, SourceKind, StatusInfo, MAX_CLIENTS, MAX_IPC_LINE,
    PROTOCOL_VERSION,
};
use rustix::process::{kill_process, Pid, Signal};
use wait_timeout::ChildExt;

const BIN: &str = env!("CARGO_BIN_EXE_Proxima-Screen-editing");

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn sh_quote(path: &Path) -> String {
    let s = path.to_string_lossy();
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn sample_png(w: u32, h: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..(w * h) {
        data.extend_from_slice(&[(i * 11) as u8, (i * 29) as u8, (i * 53) as u8, 0xff]);
    }
    let image = RgbaImage::from_rgba(w, h, data).unwrap();
    encode_png(&image).unwrap()
}

struct Harness {
    temp: tempfile::TempDir,
    run: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    saves: PathBuf,
    bin_dir: PathBuf,
    ui_pid_file: PathBuf,
    base: PathBuf,
    socket: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let run = temp.path().join("run");
        let home = temp.path().join("home");
        let config_home = temp.path().join("config");
        let saves = temp.path().join("saves");
        let bin_dir = temp.path().join("bin");
        for dir in [&run, &home, &config_home, &saves, &bin_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
        let ui_pid_file = temp.path().join("ui.pid");
        let ui = bin_dir.join("fake-ui");
        write_script(
            &ui,
            &format!(
                "#!/bin/sh\necho $$ > {}\nexec /bin/sleep 60\n",
                sh_quote(&ui_pid_file)
            ),
        );
        let base = run.join("proxima-screen-editing");
        let socket = base.join("daemon.sock");
        Self {
            temp,
            run,
            home,
            config_home,
            saves,
            bin_dir,
            ui_pid_file,
            base,
            socket,
        }
    }

    fn ui_script(&self) -> PathBuf {
        self.bin_dir.join("fake-ui")
    }

    /// Base command with an explicitly minimal environment; never inherits
    /// the real user's HOME/WAYLAND_DISPLAY/XDG_RUNTIME_DIR/etc.
    fn cmd(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin");
        cmd.env("HOME", &self.home);
        cmd.env("XDG_RUNTIME_DIR", &self.run);
        cmd.env("XDG_CONFIG_HOME", &self.config_home);
        cmd.env("PROXIMA_SAVE_DIR", &self.saves);
        cmd.env("PROXIMA_NO_WATCHER", "1");
        cmd.env("PROXIMA_NO_NOTIFY", "1");
        cmd.env("PROXIMA_UI_COMMAND", self.ui_script());
        cmd.env("LC_ALL", "C");
        cmd
    }

    fn bin_cmd(&self, args: &[&str]) -> Command {
        let mut cmd = self.cmd(BIN);
        cmd.args(args);
        cmd
    }

    fn run_cli(&self, args: &[&str], extra: &[(&str, &str)]) -> CliOutput {
        let mut cmd = self.bin_cmd(args);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        run_command(cmd, Duration::from_secs(10))
    }

    fn spawn_daemon(&self, extra: &[(&str, &str)]) -> Daemon {
        let log_path = self.temp.path().join(format!(
            "daemon-log-{}.txt",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let log = fs::File::create(&log_path).unwrap();
        let log2 = log.try_clone().unwrap();
        let mut cmd = self.bin_cmd(&["watch"]);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log2));
        let child = cmd.spawn().expect("spawn daemon");
        Daemon {
            child: Some(child),
            log_path,
            socket: self.socket.clone(),
        }
    }

    fn wait_socket(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if UnixStream::connect(&self.socket).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn status(&self) -> io::Result<StatusInfo> {
        let mut client = Client::connect(&self.socket)?;
        client.request_status()
    }
}

struct Daemon {
    child: Option<Child>,
    log_path: PathBuf,
    socket: PathBuf,
}

impl Daemon {
    fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let child = self.child.as_mut()?;
        match child.wait_timeout(timeout).unwrap() {
            Some(status) => {
                self.child = None;
                Some(status)
            }
            None => None,
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn signal(&self, sig: Signal) {
        let pid = Pid::from_raw(self.pid() as i32).unwrap();
        kill_process(pid, sig).expect("send signal");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Make sure the socket path is not left behind by a killed test child.
        let _ = fs::remove_file(&self.socket);
    }
}

struct CliOutput {
    status: Option<ExitStatus>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

impl CliOutput {
    fn code(&self) -> Option<i32> {
        self.status.and_then(|s| s.code())
    }
    fn success(&self) -> bool {
        !self.timed_out && self.status.map(|s| s.success()).unwrap_or(false)
    }
}

fn run_command(mut cmd: Command, timeout: Duration) -> CliOutput {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn command");
    let status = match child.wait_timeout(timeout).unwrap() {
        Some(status) => Some(status),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr);
    }
    CliOutput {
        timed_out: status.is_none(),
        status,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
}

impl Client {
    fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let writer = stream.try_clone()?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
            next: 1,
        };
        let hello = ClientMessage::Hello {
            id: 0,
            role: ClientRole::Cli,
            token: None,
            version: PROTOCOL_VERSION,
            pid: Some(std::process::id()),
        };
        match client.send_raw(&hello)? {
            ServerMessage::HelloOk { .. } => Ok(client),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected hello reply: {other:?}"),
            )),
        }
    }

    fn send_raw(&mut self, msg: &ClientMessage) -> io::Result<ServerMessage> {
        let line = proxima_screen_editing::protocol::encode_line(msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.writer.write_all(&line)?;
        self.writer.flush()?;
        self.read_message()
    }

    fn read_message(&mut self) -> io::Result<ServerMessage> {
        loop {
            match read_line_limited(&mut self.reader, MAX_IPC_LINE) {
                LineRead::Line(line) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    return serde_json::from_str::<ServerMessage>(&line)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
                }
                LineRead::Eof => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "server closed",
                    ))
                }
                LineRead::TooLong => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"))
                }
                LineRead::InvalidUtf8 => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid utf8"))
                }
                LineRead::Io(e) => return Err(e),
            }
        }
    }

    fn request(&mut self, make: impl FnOnce(u64) -> ClientMessage) -> io::Result<ServerMessage> {
        let id = self.next;
        self.next += 1;
        self.send_raw(&make(id))
    }

    fn request_status(&mut self) -> io::Result<StatusInfo> {
        match self.request(|id| ClientMessage::Status { id })? {
            ServerMessage::Ack {
                ok: true,
                result: Some(value),
                ..
            } => serde_json::from_value::<StatusInfo>(value)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("status failed: {other:?}"),
            )),
        }
    }
}

fn wait_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !Path::new(&format!("/proc/{pid}")).exists()
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn assert_no_panic(output: &CliOutput, what: &str) {
    assert!(!output.timed_out, "{what} timed out");
    for text in [&output.stdout, &output.stderr] {
        assert!(
            !text.contains("panicked at") && !text.contains("RUST_BACKTRACE"),
            "{what} panicked: {text}"
        );
    }
}

#[test]
fn hostile_environment_and_invalid_runtime_dirs_are_graceful() {
    let h = Harness::new();

    // --help under empty PATH, LC_ALL=C, hostile TZ and invalid WAYLAND_DISPLAY.
    for tz in [
        "Pacific/Kiritimati",
        ":/etc/localtime",
        "Invalid/Zone",
        "UTC0",
        &"A".repeat(2000),
    ] {
        let mut cmd = Command::new(BIN);
        cmd.env_clear();
        cmd.env("HOME", &h.home);
        cmd.env("PATH", "");
        cmd.env("LC_ALL", "C");
        cmd.env("TZ", tz);
        cmd.env("WAYLAND_DISPLAY", "/nonexistent/wayland-999");
        cmd.env("DISPLAY", ":99999");
        cmd.arg("--help");
        let out = run_command(cmd, Duration::from_secs(5));
        assert_no_panic(&out, "--help");
        assert!(
            out.success(),
            "--help failed: code={:?} err={}",
            out.code(),
            out.stderr
        );
        assert!(out.stdout.contains("Usage") || out.stdout.contains("Proxima"));
    }

    // status without a daemon and without/with broken runtime dirs.
    let mut cmd = h.bin_cmd(&["status"]);
    cmd.env_remove("XDG_RUNTIME_DIR");
    let out = run_command(cmd, Duration::from_secs(5));
    assert_no_panic(&out, "status without XDG_RUNTIME_DIR");
    assert!(
        matches!(out.code(), Some(1) | Some(3)),
        "stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(
        out.stderr.contains("未运行") || out.stderr.contains("XDG_RUNTIME_DIR"),
        "stderr={}",
        out.stderr
    );

    for bad in ["relative/run", "/nonexistent/definitely/missing"] {
        let out = h.run_cli(&["status"], &[("XDG_RUNTIME_DIR", bad)]);
        assert_no_panic(&out, "status bad runtime");
        assert!(
            matches!(out.code(), Some(1) | Some(3)),
            "bad={bad} stdout={} stderr={}",
            out.stdout,
            out.stderr
        );
        assert!(
            out.stderr.contains("无法连接") || out.stderr.contains("未运行"),
            "bad={bad} stderr={}",
            out.stderr
        );
    }

    // quit with no daemon is a friendly no-op.
    let out = h.run_cli(&["quit"], &[]);
    assert_no_panic(&out, "quit no daemon");
    assert!(out.success());
    assert!(out.stdout.contains("未运行"), "stdout={}", out.stdout);

    // watch with relative / nonexistent / symlink / read-only runtime dir.
    for bad in ["relative/run", "/nonexistent/definitely/missing"] {
        let out = h.run_cli(&["watch"], &[("XDG_RUNTIME_DIR", bad)]);
        assert_no_panic(&out, "watch bad runtime");
        assert_eq!(
            out.code(),
            Some(1),
            "bad={bad} out={:?}",
            (out.stdout, out.stderr)
        );
        assert!(out.stderr.contains("无法启动后台"), "stderr={}", out.stderr);
    }

    let link_target = h.temp.path().join("real-run");
    fs::create_dir(&link_target).unwrap();
    let link = h.temp.path().join("run-link");
    std::os::unix::fs::symlink(&link_target, &link).unwrap();
    let out = h.run_cli(&["watch"], &[("XDG_RUNTIME_DIR", link.to_str().unwrap())]);
    assert_no_panic(&out, "watch symlink runtime");
    assert_eq!(out.code(), Some(1));
    assert!(!link_target.join("proxima-screen-editing").exists());

    // Symlink at the application runtime base itself.
    let xdg3 = h.temp.path().join("run3");
    fs::create_dir(&xdg3).unwrap();
    fs::set_permissions(&xdg3, fs::Permissions::from_mode(0o700)).unwrap();
    let real_base = h.temp.path().join("real-base");
    fs::create_dir(&real_base).unwrap();
    std::os::unix::fs::symlink(&real_base, xdg3.join("proxima-screen-editing")).unwrap();
    let out = h.run_cli(&["watch"], &[("XDG_RUNTIME_DIR", xdg3.to_str().unwrap())]);
    assert_no_panic(&out, "watch symlink base");
    assert_eq!(out.code(), Some(1), "stderr={}", out.stderr);
    assert!(!real_base.join("daemon.sock").exists());

    // Read-only runtime dir (only meaningful for a non-root user).
    if rustix::process::geteuid().as_raw() != 0 {
        let xdg_ro = h.temp.path().join("run-ro");
        fs::create_dir(&xdg_ro).unwrap();
        fs::set_permissions(&xdg_ro, fs::Permissions::from_mode(0o500)).unwrap();
        let out = h.run_cli(&["watch"], &[("XDG_RUNTIME_DIR", xdg_ro.to_str().unwrap())]);
        fs::set_permissions(&xdg_ro, fs::Permissions::from_mode(0o700)).unwrap();
        assert_no_panic(&out, "watch read-only runtime");
        assert_eq!(out.code(), Some(1), "stderr={}", out.stderr);
        assert!(out.stderr.contains("无法启动后台"), "stderr={}", out.stderr);
    }

    // doctor without HOME: config load must report a friendly error, not panic.
    let mut cmd = Command::new(BIN);
    cmd.env_clear();
    cmd.env("PATH", "");
    cmd.env("XDG_RUNTIME_DIR", &h.run);
    cmd.arg("doctor");
    let out = run_command(cmd, Duration::from_secs(8));
    assert_no_panic(&out, "doctor no HOME/empty PATH");
    assert!(
        out.stdout.contains("诊断") && (out.stdout.contains("配置") || out.stdout.contains("错误")),
        "doctor output: {}",
        out.stdout
    );
    // Missing required tools in an empty PATH are reported, not crashed on.
    assert!(
        out.stdout.contains("缺少") || out.stdout.contains("未找到"),
        "{}",
        out.stdout
    );
}

#[test]
fn daemon_single_instance_stale_socket_and_quit_cleanup() {
    let h = Harness::new();
    // Stale regular file where the socket will be bound.
    fs::create_dir_all(&h.base).unwrap();
    fs::set_permissions(&h.base, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&h.socket, b"stale junk").unwrap();

    let mut daemon = h.spawn_daemon(&[]);
    assert!(
        h.wait_socket(Duration::from_secs(5)),
        "daemon did not start: {}",
        daemon.log()
    );
    let st = h.status().expect("status");
    assert_eq!(st.daemon_pid, daemon.pid());
    assert_eq!(st.version, PROTOCOL_VERSION);

    // Second instance must detect the lock, print AlreadyRunning and exit 0.
    let start = Instant::now();
    let second = h.run_cli(&["watch"], &[]);
    assert_no_panic(&second, "second daemon");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "second instance hung"
    );
    assert!(
        second.success(),
        "second code={:?} err={}",
        second.code(),
        second.stderr
    );
    assert!(
        second.stdout.contains("已在运行"),
        "second stdout={:?} stderr={:?}",
        second.stdout,
        second.stderr
    );
    assert_eq!(daemon.pid(), st.daemon_pid, "original daemon replaced");

    // Normal CLI quit: daemon exits 0, socket/sessions/UI dirs cleaned.
    let quit = h.run_cli(&["quit"], &[]);
    assert_no_panic(&quit, "quit");
    assert!(
        quit.success(),
        "quit code={:?} err={}",
        quit.code(),
        quit.stderr
    );
    let status = daemon.wait_exit(Duration::from_secs(5));
    assert!(
        status.map(|s| s.success()).unwrap_or(false),
        "daemon exit={status:?} log={}",
        daemon.log()
    );
    assert!(!h.socket.exists(), "socket left behind after quit");
    assert!(!h.base.join("sessions").exists(), "sessions left behind");
    let entries: Vec<String> = fs::read_dir(&h.base)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    for name in &entries {
        assert!(
            name == "daemon.log" || name == "daemon.lock" || name == "daemon.log.old",
            "unexpected leftover in runtime dir: {entries:?}"
        );
        assert!(!name.starts_with("ui-"), "UI asset dir leaked: {entries:?}");
    }

    // Stale socket inode left by a crashed daemon is removed and rebound.
    let listener = UnixListener::bind(&h.socket).unwrap();
    drop(listener); // closes fd, leaves socket pathname on Linux
    assert!(fs::symlink_metadata(&h.socket)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false));
    let mut daemon = h.spawn_daemon(&[]);
    assert!(
        h.wait_socket(Duration::from_secs(5)),
        "daemon did not replace stale socket: {}",
        daemon.log()
    );
    let quit = h.run_cli(&["quit"], &[]);
    assert!(quit.success());
    assert!(daemon
        .wait_exit(Duration::from_secs(5))
        .map(|s| s.success())
        .unwrap_or(false));
    assert!(!h.socket.exists());

    // A symlink at the socket path must be refused, not followed.
    let victim = h.temp.path().join("victim.txt");
    fs::write(&victim, b"unchanged").unwrap();
    std::os::unix::fs::symlink(&victim, &h.socket).unwrap();
    let mut daemon = h.spawn_daemon(&[]);
    let status = daemon.wait_exit(Duration::from_secs(5));
    assert!(
        status.map(|s| !s.success()).unwrap_or(false),
        "daemon followed socket symlink"
    );
    assert_eq!(fs::read(&victim).unwrap(), b"unchanged");
    assert!(!daemon.log().contains("panicked at"), "{}", daemon.log());
    fs::remove_file(&h.socket).unwrap();
    drop(daemon);

    // After removing the symlink the same runtime dir works again.
    let mut daemon = h.spawn_daemon(&[]);
    assert!(
        h.wait_socket(Duration::from_secs(5)),
        "log={}",
        daemon.log()
    );
    let quit = h.run_cli(&["quit"], &[]);
    assert!(quit.success());
    assert!(daemon
        .wait_exit(Duration::from_secs(5))
        .map(|s| s.success())
        .unwrap_or(false));
}

fn setup_capture_scripts(h: &Harness) -> (PathBuf, PathBuf, PathBuf) {
    let png_path = h.temp.path().join("grab.png");
    fs::write(&png_path, sample_png(4, 4)).unwrap();
    let niri = h.bin_dir.join("fake-niri");
    write_script(
        &niri,
        "#!/bin/sh\nif [ \"$1\" = msg ] && [ \"$2\" = -j ] && [ \"$3\" = focused-output ]; then\n  echo '{\"name\":\"DP-9\"}'\n  exit 0\nfi\nexit 1\n",
    );
    let grim = h.bin_dir.join("fake-grim");
    write_script(
        &grim,
        &format!("#!/bin/sh\n/bin/cat {}\n", sh_quote(&png_path)),
    );
    (png_path, niri, grim)
}

#[test]
fn signals_cleanup_socket_sessions_and_ui_child() {
    let h = Harness::new();
    let (_, niri, grim) = setup_capture_scripts(&h);
    let niri_s = niri.to_str().unwrap().to_owned();
    let grim_s = grim.to_str().unwrap().to_owned();
    let extra = [
        ("PROXIMA_NIRI_BIN", niri_s.as_str()),
        ("PROXIMA_GRIM_BIN", grim_s.as_str()),
    ];

    let mut daemon = h.spawn_daemon(&extra);
    assert!(h.wait_socket(Duration::from_secs(5)), "{}", daemon.log());

    // Capture spawns the fake UI child and opens a session.
    let cap = h.run_cli(&["capture"], &extra);
    assert_no_panic(&cap, "capture");
    assert!(
        cap.success(),
        "capture code={:?} out={:?} err={:?}",
        cap.code(),
        cap.stdout,
        cap.stderr
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        let st = h.status().expect("status after capture");
        if st.session_active && read_pid(&h.ui_pid_file).is_some() {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "session/UI never started: {st:?} log={}",
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.image_width, Some(4));
    assert_eq!(status.image_height, Some(4));
    assert_eq!(status.source_kind, Some(SourceKind::Manual));
    assert_eq!(status.source_label.as_deref(), Some("手动抓屏"));
    let session_png = h.base.join("sessions").join("1").join("source.png");
    assert!(session_png.exists(), "session snapshot missing");
    let ui_pid = read_pid(&h.ui_pid_file).expect("UI pid file");
    assert!(
        Path::new(&format!("/proc/{ui_pid}")).exists(),
        "fake UI child not running"
    );

    // SIGTERM must clean up socket, sessions, and the UI child.
    daemon.signal(Signal::TERM);
    let exit = daemon.wait_exit(Duration::from_secs(5));
    assert!(
        exit.map(|s| s.success()).unwrap_or(false),
        "SIGTERM exit={exit:?} log={}",
        daemon.log()
    );
    assert!(!h.socket.exists(), "socket survived SIGTERM");
    assert!(
        !h.base.join("sessions").exists(),
        "sessions survived SIGTERM"
    );
    assert!(
        wait_pid_gone(ui_pid, Duration::from_secs(2)),
        "UI child {ui_pid} survived SIGTERM"
    );
    let leftovers: Vec<String> = fs::read_dir(&h.base)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !leftovers.iter().any(|n| n.starts_with("ui-")),
        "UI assets survived: {leftovers:?}"
    );

    // SIGINT on a fresh daemon cleans up too.
    let mut daemon = h.spawn_daemon(&extra);
    assert!(h.wait_socket(Duration::from_secs(5)), "{}", daemon.log());
    daemon.signal(Signal::INT);
    let exit = daemon.wait_exit(Duration::from_secs(5));
    assert!(
        exit.map(|s| s.success()).unwrap_or(false),
        "SIGINT exit={exit:?} log={}",
        daemon.log()
    );
    assert!(!h.socket.exists(), "socket survived SIGINT");
    assert!(!h.base.join("sessions").exists());

    // A missing UI command must fail gracefully, leave no session behind, and
    // keep the daemon healthy.
    let bad_ui = h.temp.path().join("no-such-ui");
    let mut extra_bad = extra.to_vec();
    let bad_ui_s = bad_ui.to_str().unwrap().to_owned();
    extra_bad.push(("PROXIMA_UI_COMMAND", bad_ui_s.as_str()));
    let mut daemon = h.spawn_daemon(&extra_bad);
    assert!(h.wait_socket(Duration::from_secs(5)), "{}", daemon.log());
    let cap = h.run_cli(&["capture"], &extra_bad);
    assert_no_panic(&cap, "capture bad UI");
    assert_eq!(
        cap.code(),
        Some(1),
        "out={:?} err={:?}",
        cap.stdout,
        cap.stderr
    );
    assert!(
        cap.stderr.contains("无法启动编辑器界面"),
        "stderr={}",
        cap.stderr
    );
    std::thread::sleep(Duration::from_millis(150));
    let st = h.status().expect("status after bad UI");
    assert!(!st.session_active, "failed UI left a session active");
    let session_leftovers: Vec<_> = fs::read_dir(h.base.join("sessions"))
        .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(
        session_leftovers.is_empty(),
        "session dirs leaked: {session_leftovers:?}"
    );
    let quit = h.run_cli(&["quit"], &extra_bad);
    assert!(quit.success());
    assert!(daemon
        .wait_exit(Duration::from_secs(5))
        .map(|s| s.success())
        .unwrap_or(false));
}

#[test]
fn client_flood_oversized_partial_lines_are_bounded() {
    let h = Harness::new();
    let mut daemon = h.spawn_daemon(&[]);
    assert!(h.wait_socket(Duration::from_secs(5)), "{}", daemon.log());

    // Fill every client slot with fully handshaked (but otherwise silent)
    // clients so the count is deterministic rather than racing accept().
    let mut idle: Vec<Client> = Vec::new();
    for i in 0..MAX_CLIENTS {
        idle.push(Client::connect(&h.socket).unwrap_or_else(|e| panic!("flood client {i}: {e}")));
    }

    // Extra connections are accepted then immediately dropped.
    let extra = UnixStream::connect(&h.socket).expect("connect extra");
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    extra
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut extra = extra;
    let mut byte = [0u8; 1];
    match extra.read(&mut byte) {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("extra client was not dropped cleanly: {other:?}"),
    }

    // While flooded, a CLI status request must fail quickly (not hang).
    let start = Instant::now();
    let status_while_full = h.run_cli(&["status"], &[]);
    assert!(!status_while_full.timed_out, "status hung while flooded");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(
        !status_while_full.success(),
        "status unexpectedly succeeded while full"
    );

    // Once the flood disconnects, slots must be reclaimed.
    drop(extra);
    drop(idle);
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let out = h.run_cli(&["status"], &[]);
        if out.success() {
            assert_no_panic(&out, "status after flood");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not reclaim slots: code={:?} err={} log={}",
            out.code(),
            out.stderr,
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // Oversized line (> MAX_IPC_LINE) is rejected and does not grow memory.
    {
        let mut stream = UnixStream::connect(&h.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut payload = vec![b'x'; MAX_IPC_LINE + 1024];
        payload.push(b'\n');
        // Write in chunks; the daemon drains the oversized line.
        for chunk in payload.chunks(64 * 1024) {
            stream.write_all(chunk).expect("write oversized line");
        }
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        match read_line_limited(&mut reader, MAX_IPC_LINE) {
            LineRead::Line(line) => {
                let msg: ServerMessage = serde_json::from_str(&line).expect("oversized reply json");
                match msg {
                    ServerMessage::Ack {
                        ok: false,
                        error: Some(err),
                        ..
                    } => {
                        assert_eq!(err.code, "line_too_long");
                    }
                    other => panic!("unexpected oversized reply: {other:?}"),
                }
            }
            other => panic!("unexpected oversized read result: {other:?}"),
        }
    }

    // Invalid UTF-8 and malformed JSON lines return bad_request.
    for (bytes, expects) in [
        (&b"\xff\xfe\xfd\n"[..], "UTF-8"),
        (&b"not-json\n"[..], "解析"),
    ] {
        let mut stream = UnixStream::connect(&h.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(bytes).unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        match read_line_limited(&mut reader, MAX_IPC_LINE) {
            LineRead::Line(line) => {
                let msg: ServerMessage = serde_json::from_str(&line).expect("error reply json");
                match msg {
                    ServerMessage::Ack {
                        ok: false,
                        error: Some(err),
                        ..
                    } => {
                        assert_eq!(err.code, "bad_request");
                        assert!(err.message.contains(expects), "message={}", err.message);
                    }
                    other => panic!("unexpected error reply: {other:?}"),
                }
            }
            other => panic!("unexpected read result: {other:?}"),
        }
    }

    // Partial line (no newline) followed by disconnect is ignored cleanly.
    {
        let mut stream = UnixStream::connect(&h.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        stream
            .write_all(b"{\"type\":\"hello\",\"id\":1,\"role\":\"cli\",\"version\":1")
            .unwrap();
        stream.flush().unwrap();
        let mut buf = [0u8; 64];
        assert!(
            matches!(stream.read(&mut buf), Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) || e.kind() == io::ErrorKind::ConnectionReset)
        );
        drop(stream);
    }

    // Request before hello is rejected with unauthorized.
    {
        let mut stream = UnixStream::connect(&h.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let line = proxima_screen_editing::protocol::encode_line(&ClientMessage::Status { id: 7 })
            .unwrap();
        stream.write_all(&line).unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream);
        match read_line_limited(&mut reader, MAX_IPC_LINE) {
            LineRead::Line(line) => {
                let msg: ServerMessage = serde_json::from_str(&line).unwrap();
                match msg {
                    ServerMessage::Ack {
                        id: 7,
                        ok: false,
                        error: Some(err),
                        ..
                    } => {
                        assert_eq!(err.code, "unauthorized");
                    }
                    other => panic!("unexpected unauthorized reply: {other:?}"),
                }
            }
            other => panic!("unexpected read: {other:?}"),
        }
    }

    // Daemon is still healthy after all the abuse.
    let out = h.run_cli(&["status"], &[]);
    assert!(
        out.success(),
        "daemon unhealthy after abuse: {:?} log={}",
        (out.stdout, out.stderr),
        daemon.log()
    );
    let quit = h.run_cli(&["quit"], &[]);
    assert!(quit.success());
    assert!(daemon
        .wait_exit(Duration::from_secs(5))
        .map(|s| s.success())
        .unwrap_or(false));
}

#[test]
fn screenshot_directory_storm_and_watcher_cleanup() {
    let h = Harness::new();
    let png_bytes = sample_png(4, 4);
    // A pre-existing PNG must not trigger the editor after the watcher arms.
    let old = h.saves.join("old-shot.png");
    fs::write(&old, &png_bytes).unwrap();

    let mut cmd = h.bin_cmd(&["watch"]);
    cmd.env_remove("PROXIMA_NO_WATCHER"); // watcher must run
    let log_path = h.temp.path().join("storm-daemon.log");
    let log = fs::File::create(&log_path).unwrap();
    let log2 = log.try_clone().unwrap();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    let child = cmd.spawn().unwrap();
    let mut daemon = Daemon {
        child: Some(child),
        log_path: log_path.clone(),
        socket: h.socket.clone(),
    };
    assert!(
        h.wait_socket(Duration::from_secs(5)),
        "storm daemon didn't start: {}",
        daemon.log()
    );

    let connect_deadline = Instant::now() + Duration::from_secs(5);
    let start = Instant::now();
    loop {
        let st = h.status().expect("status while waiting for watcher");
        if st.watcher_connected {
            break;
        }
        assert!(
            Instant::now() < connect_deadline,
            "watcher did not connect: {st:?} log={}",
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    std::thread::sleep(Duration::from_millis(250));
    let st = h.status().expect("status before storm");
    assert!(!st.session_active, "pre-existing file opened a session");

    // Direct-write storm: lots of noise files (including hidden PNGs and
    // nested PNGs) followed by a valid screenshot. All are written directly
    // into the watched directory with no compositor event involved.
    for index in 0..120 {
        fs::write(h.saves.join(format!("noise-{index:03}.txt")), b"noise").unwrap();
    }
    for index in 0..30 {
        fs::write(h.saves.join(format!(".hidden-{index:02}.png")), &png_bytes).unwrap();
    }
    let nested = h.saves.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("inner.png"), &png_bytes).unwrap();
    let shot = h.saves.join("storm-shot.png");
    fs::write(&shot, &png_bytes).unwrap();

    // Wait until the watcher has consumed the storm and opened the session.
    let deadline = start + Duration::from_secs(10);
    let status = loop {
        let st = h.status().expect("status during storm");
        if st.session_active {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "file storm not processed: {st:?} log={}",
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(status.source_kind, Some(SourceKind::ScreenshotFile));
    assert_eq!(status.image_width, Some(4));
    assert_eq!(status.image_height, Some(4));
    assert_eq!(status.source_label.as_deref(), Some("storm-shot.png"));

    let pid_deadline = Instant::now() + Duration::from_secs(3);
    let ui_pid_val = loop {
        if let Some(u) = read_pid(&h.ui_pid_file) {
            break u;
        }
        assert!(
            Instant::now() < pid_deadline,
            "pid file missing: ui={:?} log={}",
            h.ui_pid_file,
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(Path::new(&format!("/proc/{ui_pid_val}")).exists());

    // SIGTERM must terminate the session, UI child and watcher cleanly.
    daemon.signal(Signal::TERM);
    let exit = daemon.wait_exit(Duration::from_secs(6));
    assert!(
        exit.map(|s| s.success()).unwrap_or(false),
        "exit={exit:?} log={}",
        daemon.log()
    );
    assert!(!h.socket.exists());
    assert!(!h.base.join("sessions").exists());
    assert!(
        wait_pid_gone(ui_pid_val, Duration::from_secs(2)),
        "UI child survived"
    );
}
