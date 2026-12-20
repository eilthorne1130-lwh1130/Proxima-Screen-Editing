//! Bounded subprocess execution without a shell.
//!
//! All external programs are launched with an explicit argument vector. Stdin,
//! stdout and stderr are pumped on helper threads so a chatty or hanging child
//! can never deadlock the caller, and a timeout always kills the child process
//! group (including descendants it spawned).

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

/// Maximum time to wait for pipe-pump threads after the child exits.
const PUMP_GRACE: Duration = Duration::from_millis(750);
const STDERR_CAP: usize = 64 * 1024;
/// Poll interval while waiting for the pump threads.
const PUMP_POLL: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub struct CmdOutput {
    /// `None` when the child was killed due to timeout.
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl CmdOutput {
    pub fn success(&self) -> bool {
        !self.timed_out
            && !self.stdout_truncated
            && self.status.map(|s| s.success()).unwrap_or(false)
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Short human-readable failure description for logs/errors.
    pub fn summary(&self, program: &str) -> String {
        if self.timed_out {
            format!("{program} 超时")
        } else if self.stdout_truncated {
            format!("{program} 输出超过上限")
        } else {
            let code = self
                .status
                .and_then(|s| s.code())
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_owned());
            let err = self.stderr_text();
            if err.is_empty() {
                format!("{program} 退出码 {code}")
            } else {
                format!("{program} 退出码 {code}：{err}")
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProcError {
    #[error("无法启动 {program}：{source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("等待子进程失败：{0}")]
    Wait(String),
}

/// Run `program` with `args`, optional stdin bytes, timeout and stdout cap.
/// Stderr is capped at 64 KiB. Caller checks [`CmdOutput::success`].
pub fn run_command(
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    max_stdout: usize,
) -> Result<CmdOutput, ProcError> {
    run_command_with(program, args, stdin, timeout, max_stdout, None, &[])
}

/// Like [`run_command`] but allows a working directory and extra environment
/// variables (applied on top of the inherited environment).
pub fn run_command_with(
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    max_stdout: usize,
    cwd: Option<&Path>,
    envs: &[(&str, &str)],
) -> Result<CmdOutput, ProcError> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Own process group so a timeout can reap helpers the child forked (for
    // example `sh -c 'sleep 30 &'`) instead of leaking them and leaving the
    // output pipes open forever. Normal exits are not killed, because some
    // helpers (e.g. wl-copy) intentionally daemonise.
    cmd.process_group(0);

    let mut child = cmd.spawn().map_err(|source| ProcError::Spawn {
        program: program.to_owned(),
        source,
    })?;

    let (tx_in, rx_in) = mpsc::channel::<()>();

    let out_state = match child.stdout.take() {
        Some(pipe) => spawn_pump(pipe, max_stdout),
        None => completed_pump(),
    };
    let err_state = match child.stderr.take() {
        Some(pipe) => spawn_pump(pipe, STDERR_CAP),
        None => completed_pump(),
    };
    if let Some(mut pipe) = child.stdin.take() {
        let data = stdin.unwrap_or_default().to_vec();
        thread::spawn(move || {
            let _ = pipe.write_all(&data);
            let _ = pipe.flush();
            let _ = tx_in.send(());
        });
    } else {
        let _ = tx_in.send(());
    }

    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => Some(status),
        Ok(None) => {
            kill_group_and_child(&mut child);
            None
        }
        Err(e) => {
            kill_group_and_child(&mut child);
            return Err(ProcError::Wait(format!("{program}: {e}")));
        }
    };

    // If a daemonising helper (e.g. wl-copy) leaves a grandchild holding the
    // pipes, do not hang forever on the pump threads. Data already written by
    // the direct child is still collected from the shared pump state.
    let (stdout, stdout_truncated, stderr, stderr_truncated) =
        collect_pumps(&out_state, &err_state, &rx_in);
    drop(rx_in);

    Ok(CmdOutput {
        timed_out: status.is_none(),
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

fn kill_group_and_child(child: &mut Child) {
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        // The child is its own process-group leader (`process_group(0)`), so
        // signalling the group reaches any descendants it forked.
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

struct PumpState {
    data: Vec<u8>,
    truncated: bool,
    done: bool,
    stop: bool,
}

impl PumpState {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            truncated: false,
            done: false,
            stop: false,
        }
    }
}

fn completed_pump() -> Arc<Mutex<PumpState>> {
    let state = PumpState {
        done: true,
        ..PumpState::new()
    };
    Arc::new(Mutex::new(state))
}

fn lock_pump(state: &Arc<Mutex<PumpState>>) -> std::sync::MutexGuard<'_, PumpState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn spawn_pump<R: Read + Send + 'static>(mut reader: R, cap: usize) -> Arc<Mutex<PumpState>> {
    let state = Arc::new(Mutex::new(PumpState::new()));
    let shared = Arc::clone(&state);
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut guard = lock_pump(&shared);
                    if guard.stop {
                        break;
                    }
                    let room = cap.saturating_sub(guard.data.len());
                    if room == 0 {
                        guard.truncated = true;
                    } else if n <= room {
                        guard.data.extend_from_slice(&buf[..n]);
                    } else {
                        guard.data.extend_from_slice(&buf[..room]);
                        guard.truncated = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        lock_pump(&shared).done = true;
    });
    state
}

fn collect_pumps(
    out_state: &Arc<Mutex<PumpState>>,
    err_state: &Arc<Mutex<PumpState>>,
    rx_in: &mpsc::Receiver<()>,
) -> (Vec<u8>, bool, Vec<u8>, bool) {
    let deadline = Instant::now() + PUMP_GRACE;
    let mut stdin_done = false;
    loop {
        if !stdin_done {
            match rx_in.try_recv() {
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => stdin_done = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let out_done = lock_pump(out_state).done;
        let err_done = lock_pump(err_state).done;
        if stdin_done && out_done && err_done {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(PUMP_POLL.min(deadline - now));
    }
    let (stdout, stdout_truncated) = take_pump(out_state);
    let (stderr, stderr_truncated) = take_pump(err_state);
    (stdout, stdout_truncated, stderr, stderr_truncated)
}

fn take_pump(state: &Arc<Mutex<PumpState>>) -> (Vec<u8>, bool) {
    let mut guard = lock_pump(state);
    // Stop accepting more data: if a leaked descendant still holds the pipe,
    // the pump thread will exit on its next wakeup and close the read end.
    guard.stop = true;
    (std::mem::take(&mut guard.data), guard.truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn timeout_kills_child() {
        let out = run_command(
            "sh",
            &["-c", "sleep 5"],
            None,
            Duration::from_millis(100),
            1024,
        )
        .expect("spawn");
        assert!(out.timed_out);
        assert!(!out.success());
    }

    #[test]
    fn timeout_kills_process_group_descendants() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pidfile = tmp.path().join("child.pid");
        let started = Instant::now();
        let out = run_command(
            "sh",
            &[
                "-c",
                "sleep 30 & echo $! > \"$1\"; wait",
                "sh",
                pidfile.to_str().expect("utf8 path"),
            ],
            None,
            Duration::from_millis(150),
            1024,
        )
        .expect("spawn");
        let elapsed = started.elapsed();
        assert!(out.timed_out);
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout took too long: {elapsed:?}"
        );
        let pid: i32 = fs::read_to_string(&pidfile)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        // The descendant must be gone (the process-group kill reaches it).
        let mut alive = true;
        for _ in 0..100 {
            match rustix::process::Pid::from_raw(pid) {
                Some(p) if rustix::process::test_kill_process(p).is_ok() => {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    alive = false;
                    break;
                }
            }
        }
        if alive {
            if let Some(p) = rustix::process::Pid::from_raw(pid) {
                let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
            }
        }
        assert!(!alive, "descendant pid {pid} survived timeout");
    }

    #[test]
    fn keeps_output_when_grandchild_holds_pipe() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pidfile = tmp.path().join("holder.pid");
        let started = Instant::now();
        let out = run_command(
            "sh",
            &[
                "-c",
                "sleep 30 & echo $! > \"$1\"; printf hello; exit 0",
                "sh",
                pidfile.to_str().expect("utf8 path"),
            ],
            None,
            Duration::from_secs(5),
            1024,
        )
        .expect("spawn");
        let elapsed = started.elapsed();
        // Clean up the deliberately lingering pipe holder.
        if let Ok(text) = fs::read_to_string(&pidfile) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                if let Some(p) = rustix::process::Pid::from_raw(pid) {
                    let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
                }
            }
        }
        assert!(!out.timed_out);
        assert!(out.status.map(|s| s.success()).unwrap_or(false));
        assert_eq!(out.stdout, b"hello");
        assert!(
            elapsed < Duration::from_secs(2),
            "grace wait took too long: {elapsed:?}"
        );
    }

    #[test]
    fn captures_stdout_and_stdin() {
        let out =
            run_command("cat", &[], Some(b"hello\n"), Duration::from_secs(2), 1024).expect("spawn");
        assert!(out.success());
        assert_eq!(out.stdout, b"hello\n");
    }

    #[test]
    fn large_stdin_does_not_deadlock() {
        let input = vec![b'x'; 512 * 1024];
        let out = run_command(
            "sh",
            &["-c", "cat >/dev/null; printf ok"],
            Some(&input),
            Duration::from_secs(5),
            1024,
        )
        .expect("spawn");
        assert!(out.success(), "unexpected: {}", out.summary("sh"));
        assert_eq!(out.stdout, b"ok");
    }

    #[test]
    fn truncates_stdout() {
        let out = run_command(
            "sh",
            &["-c", "printf 'abcdef'"],
            None,
            Duration::from_secs(2),
            3,
        )
        .expect("spawn");
        assert!(out.stdout_truncated);
        assert!(!out.success());
        assert_eq!(out.stdout, b"abc");
    }

    #[test]
    fn zero_cap_and_empty_output() {
        let empty =
            run_command("sh", &["-c", "exit 0"], None, Duration::from_secs(2), 0).expect("spawn");
        assert!(empty.success());
        assert!(!empty.stdout_truncated);
        let nonempty =
            run_command("sh", &["-c", "printf x"], None, Duration::from_secs(2), 0).expect("spawn");
        assert!(nonempty.stdout_truncated);
        assert_eq!(nonempty.stdout, b"");
    }

    #[test]
    fn non_utf8_output_is_lossy_not_fatal() {
        let out = run_command(
            "sh",
            &["-c", "printf '\\377ok'"],
            None,
            Duration::from_secs(2),
            1024,
        )
        .expect("spawn");
        assert!(out.status.map(|s| s.success()).unwrap_or(false));
        let text = out.stdout_text();
        assert!(text.contains("ok"));
        assert!(text.contains('\u{fffd}'));
    }

    #[test]
    fn cwd_and_env_are_applied() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = run_command_with(
            "sh",
            &["-c", "printf '%s|%s' \"$PROXIMA_TEST_VAR\" \"$PWD\""],
            None,
            Duration::from_secs(2),
            1024,
            Some(tmp.path()),
            &[("PROXIMA_TEST_VAR", "value")],
        )
        .expect("spawn");
        assert!(out.success());
        let text = out.stdout_text();
        assert!(text.starts_with("value|"), "unexpected: {text}");
        assert!(text.ends_with(&tmp.path().display().to_string()));
    }

    #[test]
    fn missing_program_is_error() {
        let err = run_command(
            "proxima-definitely-missing",
            &[],
            None,
            Duration::from_secs(1),
            10,
        )
        .expect_err("must fail");
        assert!(matches!(err, ProcError::Spawn { .. }));
    }
}
