//! Sandbox and low-memory extreme tests.
//!
//! * `bwrap` (bubblewrap) tests the daemon on a read-only root, empty
//!   environment, tmpfs `/tmp` and no network namespace.
//! * `prlimit --as` tests the CLI/daemon under 64-128 MiB address-space limits.
//!
//! Both tools are optional: if unavailable or not permitted in this container,
//! the test prints a skip notice instead of failing.

use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wait_timeout::ChildExt;

const BIN: &str = env!("CARGO_BIN_EXE_Proxima-Screen-editing");

struct RunOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run(mut cmd: Command, timeout: Duration) -> RunOutput {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RunOutput {
                code: None,
                stdout: String::new(),
                stderr: format!("spawn failed: {e}"),
            }
        }
    };
    let status = match child.wait_timeout(timeout).unwrap() {
        Some(s) => Some(s),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_end(&mut stdout);
    }
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_end(&mut stderr);
    }
    RunOutput {
        code: status.and_then(|s| s.code()),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

fn no_panic(out: &RunOutput) -> bool {
    !out.stdout.contains("panicked at")
        && !out.stderr.contains("panicked at")
        && !out.stdout.contains("RUST_BACKTRACE")
        && !out.stderr.contains("RUST_BACKTRACE")
}

fn tool_usable(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[test]
fn bwrap_readonly_no_home_no_network_daemon_roundtrip() {
    if !tool_usable("bwrap", &["--version"]) {
        eprintln!("SKIP bwrap: not available");
        return;
    }
    // Probe whether user namespaces are permitted in this environment.
    let mut probe = Command::new("bwrap");
    probe.args([
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--unshare-net",
        "--unshare-pid",
        "--die-with-parent",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--",
        "/bin/echo",
        "BWRAP_PROBE_OK",
    ]);
    let probe = run(probe, Duration::from_secs(10));
    if probe.code != Some(0) || !probe.stdout.contains("BWRAP_PROBE_OK") {
        eprintln!(
            "SKIP bwrap: unusable here: code={:?} err={}",
            probe.code, probe.stderr
        );
        return;
    }

    // status with no HOME, no XDG_RUNTIME_DIR and no network: graceful error.
    let mut status = Command::new("bwrap");
    status.args([
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--unshare-net",
        "--unshare-pid",
        "--die-with-parent",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--",
        BIN,
        "status",
    ]);
    let out = run(status, Duration::from_secs(10));
    assert!(
        no_panic(&out),
        "sandbox status panicked: {} {}",
        out.stdout,
        out.stderr
    );
    assert!(
        matches!(out.code, Some(1) | Some(3)),
        "unexpected sandbox status code={:?} err={}",
        out.code,
        out.stderr
    );
    assert!(
        out.stderr.contains("XDG_RUNTIME_DIR") || out.stderr.contains("未运行"),
        "stderr={}",
        out.stderr
    );

    // Full daemon lifecycle inside the read-only/networkless sandbox. The
    // runtime dir lives on a tmpfs; the root filesystem is read-only.
    let script = r#"
set -e
mkdir -p /tmp/home /tmp/run
chmod 700 /tmp/run
"$0" watch >/tmp/daemon.out 2>&1 &
pid=$!
i=0
while [ ! -S /tmp/run/proxima-screen-editing/daemon.sock ] && [ $i -lt 100 ]; do
  i=$((i+1))
  sleep 0.05
done
"$0" status
rc=$?
"$0" quit
wait $pid
dw=$?
echo DAEMON_WAIT=$dw
cat /tmp/daemon.out
exit $rc
"#;
    let mut daemon = Command::new("bwrap");
    daemon.args([
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--unshare-net",
        "--unshare-pid",
        "--die-with-parent",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp/home",
        "--setenv",
        "XDG_RUNTIME_DIR",
        "/tmp/run",
        "--setenv",
        "XDG_CONFIG_HOME",
        "/tmp/config",
        "--setenv",
        "LC_ALL",
        "C",
        "--setenv",
        "PROXIMA_NO_WATCHER",
        "1",
        "--setenv",
        "PROXIMA_NO_NOTIFY",
        "1",
        "--setenv",
        "PROXIMA_UI_COMMAND",
        "/bin/true",
        "--",
        "/bin/sh",
        "-c",
        script,
        BIN,
    ]);
    let out = run(daemon, Duration::from_secs(20));
    assert!(
        no_panic(&out),
        "sandbox daemon panicked: {} {}",
        out.stdout,
        out.stderr
    );
    assert_eq!(
        out.code,
        Some(0),
        "stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(out.stdout.contains("后台：运行中"), "stdout={}", out.stdout);
    assert!(out.stdout.contains("后台已退出"), "stdout={}", out.stdout);
    assert!(
        out.stdout.contains("DAEMON_WAIT=0"),
        "stdout={}",
        out.stdout
    );
    assert!(out.stdout.contains("守护进程已退出"), "log={}", out.stdout);
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr inside sandbox: {}",
        out.stderr
    );
}

#[test]
fn prlimit_low_address_space_is_graceful() {
    if !tool_usable("prlimit", &["--version"]) {
        eprintln!("SKIP prlimit: not available");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let run_dir = temp.path().join("run");
    let home = temp.path().join("home");
    let cfg = temp.path().join("cfg");
    for d in [&run_dir, &home, &cfg] {
        fs::create_dir_all(d).unwrap();
    }
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let make_cmd = |args: &[&str]| {
        let mut cmd = Command::new("prlimit");
        cmd.arg(format!("--as={}", 64u64 * 1024 * 1024)).arg("--");
        cmd.arg(BIN);
        cmd.args(args);
        cmd.env_clear();
        cmd.env("PATH", "/usr/bin:/bin");
        cmd.env("HOME", &home);
        cmd.env("XDG_RUNTIME_DIR", &run_dir);
        cmd.env("XDG_CONFIG_HOME", &cfg);
        cmd.env("PROXIMA_SAVE_DIR", temp.path().join("saves"));
        cmd.env("PROXIMA_NO_WATCHER", "1");
        cmd.env("PROXIMA_NO_NOTIFY", "1");
        cmd.env("PROXIMA_UI_COMMAND", "/bin/true");
        cmd.env("LC_ALL", "C");
        cmd
    };

    // --help and status under a 64 MiB address-space cap.
    let help = run(make_cmd(&["--help"]), Duration::from_secs(10));
    assert!(no_panic(&help), "help panicked: {}", help.stderr);
    assert_eq!(help.code, Some(0), "help stderr={}", help.stderr);
    assert!(help.stdout.contains("Usage"), "stdout={}", help.stdout);

    let status = run(make_cmd(&["status"]), Duration::from_secs(10));
    assert!(no_panic(&status), "status panicked: {}", status.stderr);
    assert!(
        matches!(status.code, Some(1) | Some(3)),
        "code={:?} stdout={} stderr={}",
        status.code,
        status.stdout,
        status.stderr
    );

    // Daemon start/status/quit under the same 64 MiB cap.
    let log_path = temp.path().join("daemon.log");
    let log = fs::File::create(&log_path).unwrap();
    let log2 = log.try_clone().unwrap();
    let mut cmd = make_cmd(&["watch"]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log2));
    let mut child = cmd.spawn().expect("spawn daemon under prlimit");
    let socket = run_dir.join("proxima-screen-editing").join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(8);
    while UnixStream::connect(&socket).is_err() {
        if let Ok(Some(st)) = child.try_wait() {
            panic!(
                "daemon exited early under 64 MiB cap: {st:?} log={}",
                fs::read_to_string(&log_path).unwrap_or_default()
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "daemon did not start under 64 MiB cap: log={}",
                fs::read_to_string(&log_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    // Status and quit use the same 64 MiB cap.
    let mut status_cmd = Command::new("prlimit");
    status_cmd
        .arg(format!("--as={}", 64u64 * 1024 * 1024))
        .arg("--")
        .arg(BIN)
        .arg("status");
    status_cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &run_dir)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("LC_ALL", "C");
    let st = run(status_cmd, Duration::from_secs(10));
    assert!(no_panic(&st), "daemon status panicked: {}", st.stderr);
    assert_eq!(
        st.code,
        Some(0),
        "status stdout={} stderr={}",
        st.stdout,
        st.stderr
    );
    assert!(st.stdout.contains("运行中"), "stdout={}", st.stdout);

    let mut quit_cmd = Command::new("prlimit");
    quit_cmd
        .arg(format!("--as={}", 64u64 * 1024 * 1024))
        .arg("--")
        .arg(BIN)
        .arg("quit");
    quit_cmd
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &run_dir)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("LC_ALL", "C");
    let q = run(quit_cmd, Duration::from_secs(10));
    assert!(no_panic(&q), "quit panicked: {}", q.stderr);
    assert_eq!(
        q.code,
        Some(0),
        "quit stdout={} stderr={}",
        q.stdout,
        q.stderr
    );

    let exit = child.wait_timeout(Duration::from_secs(8)).unwrap();
    if exit.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let exit = exit.expect("daemon did not exit after quit under low AS");
    assert!(exit.success(), "daemon exit under low AS: {exit:?}");
    assert!(!socket.exists(), "socket left behind under low AS");
    let log_text = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        !log_text.contains("panicked at"),
        "daemon log panicked: {log_text}"
    );
    assert!(log_text.contains("守护进程已退出"), "log={log_text}");
    // No session or UI directories left behind.
    let entries: Vec<String> = fs::read_dir(run_dir.join("proxima-screen-editing"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries
            .iter()
            .all(|n| n == "daemon.log" || n == "daemon.lock"),
        "leftovers: {entries:?}"
    );

    // Sanity: the prlimit cap is actually enforced for a child that allocates
    // too much (if prlimit silently ignored --as, this probe would fail).
    let mut rss_probe = Command::new("prlimit");
    rss_probe
        .arg("--as=16777216")
        .arg("--")
        .arg("/bin/sh")
        .arg("-c")
        .arg("x=$(head -c 67108864 /dev/zero | tr '\\0' a); echo ${#x}");
    let probe = run(rss_probe, Duration::from_secs(10));
    assert_ne!(
        probe.code,
        Some(0),
        "allocating 64 MiB under 16 MiB AS unexpectedly succeeded"
    );
    let _ = PathBuf::new();
}
