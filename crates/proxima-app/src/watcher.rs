//! Generic screenshot-directory watcher.
//!
//! Uses Linux inotify to watch the configured screenshot directory and emits
//! [`WatchEvent::Screenshot`] whenever a new PNG file appears there — whether
//! it was written in place (open + write + close) or atomically moved into
//! place by a screenshot tool. This detects screenshots from any capture tool
//! (no compositor event stream and no keyboard shortcut hook is involved).
//!
//! The directory does not have to exist when the daemon starts: the watcher
//! keeps retrying and starts reporting as soon as it appears, and it re-arms
//! itself if the directory is removed and recreated.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

/// How often the non-blocking inotify fd is polled when no events are queued.
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How often a missing/unavailable screenshot directory is retried.
const REARM_INTERVAL: Duration = Duration::from_millis(200);
/// Buffer for one batch of inotify events.
const READ_BUFFER_BYTES: usize = 4096;
/// How long `stop()` waits for the watcher thread to notice the stop flag.
const STOP_GRACE: Duration = Duration::from_millis(1500);

const WATCH_MASK: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::CLOSE_WRITE)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::DELETE)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::ONLYDIR);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// A new screenshot file appeared. The file watcher always reports a path;
    /// the `Option` keeps the daemon protocol tolerant of path-less events.
    Screenshot { path: Option<PathBuf> },
    /// The watcher cannot function at all (for example inotify unavailable).
    Unavailable { reason: String },
}

#[derive(Debug, thiserror::Error)]
pub enum WatcherError {
    #[error("无法启动截图目录监听线程：{0}")]
    Thread(String),
}

/// Owns the background watcher thread. Dropping the handle stops it.
pub struct WatcherHandle {
    stop: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    dir: PathBuf,
    thread: Option<JoinHandle<()>>,
    done_rx: Option<mpsc::Receiver<()>>,
}

impl WatcherHandle {
    /// True while the inotify watch is armed on the screenshot directory.
    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// The directory this handle watches.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Ask the watcher to stop and wait briefly for its thread to finish.
    /// Safe to call multiple times; never panics.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let timed_out = matches!(
                self.done_rx.as_ref().map(|rx| rx.recv_timeout(STOP_GRACE)),
                Some(Err(RecvTimeoutError::Timeout))
            );
            if timed_out {
                // The loop only performs non-blocking operations and short
                // sleeps, so this should not happen; detach rather than hang.
                drop(handle);
            } else {
                let _ = handle.join();
            }
        }
        self.done_rx = None;
        self.connected.store(false, Ordering::SeqCst);
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop();
        }
    }
}

/// True for visible PNG file names (`name.png`, `name.PNG`, …). Hidden files
/// (`.name.png`), temporary files with other extensions and directories are
/// not screenshots.
fn is_screenshot_file_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 4
        && !bytes.starts_with(b".")
        && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".png")
}

/// Spawn the watcher thread for `dir`. The caller owns `tx`; events are sent
/// from the background thread until the handle is stopped or the receiver is
/// dropped.
pub fn spawn_watcher(tx: Sender<WatchEvent>, dir: PathBuf) -> Result<WatcherHandle, WatcherError> {
    // Files written after this instant are considered new even if they appear
    // before the inotify watch is armed.
    let started_at = SystemTime::now();
    let existed_at_start = dir.is_dir();
    let stop = Arc::new(AtomicBool::new(false));
    let connected = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let thread_stop = Arc::clone(&stop);
    let thread_connected = Arc::clone(&connected);
    let thread_dir = dir.clone();
    let handle = thread::Builder::new()
        .name("screenshot-watcher".to_owned())
        .spawn(move || {
            watcher_loop(
                tx,
                thread_stop,
                thread_connected,
                thread_dir,
                started_at,
                existed_at_start,
            );
            let _ = done_tx.send(());
        })
        .map_err(|err| WatcherError::Thread(err.to_string()))?;

    Ok(WatcherHandle {
        stop,
        connected,
        dir,
        thread: Some(handle),
        done_rx: Some(done_rx),
    })
}

fn watcher_loop(
    tx: Sender<WatchEvent>,
    stop: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    dir: PathBuf,
    started_at: SystemTime,
    existed_at_start: bool,
) {
    let fd = match inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC) {
        Ok(fd) => fd,
        Err(err) => {
            connected.store(false, Ordering::SeqCst);
            let _ = tx.send(WatchEvent::Unavailable {
                reason: format!("无法初始化 inotify：{}", std::io::Error::from(err)),
            });
            return;
        }
    };

    let mut first_arm = true;
    let mut armed = false;
    let mut wd: i32 = -1;
    let mut fresh: HashSet<OsString> = HashSet::new();
    let mut known: HashSet<PathBuf> = HashSet::new();

    while !stop.load(Ordering::SeqCst) {
        if !armed {
            connected.store(false, Ordering::SeqCst);
            fresh.clear();
            if dir.is_dir() {
                match inotify::add_watch(&fd, &dir, WATCH_MASK) {
                    Ok(new_wd) => {
                        wd = new_wd;
                        armed = true;
                        connected.store(true, Ordering::SeqCst);
                        // Files already present when the daemon started are
                        // old; anything written after start (including a
                        // screenshot saved right before the watch was armed)
                        // is reported.
                        let emit_older = if first_arm { !existed_at_start } else { true };
                        first_arm = false;
                        if !scan_existing(&dir, &mut known, emit_older, started_at, &tx) {
                            break;
                        }
                    }
                    Err(_) => {
                        // Missing/not-yet-created directory or a transient
                        // error: keep waiting without spinning.
                        if sleep_interruptible(&stop, REARM_INTERVAL) {
                            break;
                        }
                        continue;
                    }
                }
            } else if sleep_interruptible(&stop, REARM_INTERVAL) {
                break;
            }
        }
        if !armed {
            continue;
        }

        match read_events(&fd, wd, &dir, &stop, &mut fresh, &mut known, &tx) {
            ReadOutcome::ReceiverGone => break,
            ReadOutcome::LostWatch => {
                connected.store(false, Ordering::SeqCst);
                armed = false;
                fresh.clear();
                known.clear();
                let _ = inotify::remove_watch(&fd, wd);
                if sleep_interruptible(&stop, EVENT_POLL_INTERVAL) {
                    break;
                }
            }
            ReadOutcome::Idle => {
                if sleep_interruptible(&stop, EVENT_POLL_INTERVAL) {
                    break;
                }
            }
            ReadOutcome::Events => {}
        }
    }
    connected.store(false, Ordering::SeqCst);
}

enum ReadOutcome {
    Events,
    Idle,
    LostWatch,
    ReceiverGone,
}

#[allow(clippy::too_many_arguments)]
fn read_events(
    fd: &OwnedFd,
    wd: i32,
    dir: &Path,
    stop: &AtomicBool,
    fresh: &mut HashSet<OsString>,
    known: &mut HashSet<PathBuf>,
    tx: &Sender<WatchEvent>,
) -> ReadOutcome {
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); READ_BUFFER_BYTES];
    let mut reader = inotify::Reader::new(fd, &mut buf);
    let mut saw_event = false;

    loop {
        if stop.load(Ordering::SeqCst) {
            return if saw_event {
                ReadOutcome::Events
            } else {
                ReadOutcome::Idle
            };
        }
        match reader.next() {
            Ok(ev) => {
                saw_event = true;
                let flags = ev.events();
                if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                    // Events were dropped by the kernel; resynchronise by
                    // scanning the directory for files we have not seen yet.
                    if !scan_existing(dir, known, true, SystemTime::now(), tx) {
                        return ReadOutcome::ReceiverGone;
                    }
                    continue;
                }
                if flags.intersects(
                    ReadFlags::IGNORED
                        | ReadFlags::DELETE_SELF
                        | ReadFlags::MOVE_SELF
                        | ReadFlags::UNMOUNT,
                ) {
                    return ReadOutcome::LostWatch;
                }
                if ev.wd() != wd {
                    continue;
                }
                let Some(name_c) = ev.file_name() else {
                    continue;
                };
                let name = OsStr::from_bytes(name_c.to_bytes()).to_os_string();
                if !is_screenshot_file_name(&name) || flags.contains(ReadFlags::ISDIR) {
                    continue;
                }
                if flags.contains(ReadFlags::CREATE) {
                    // Remember freshly created names so that writing to an
                    // existing screenshot does not re-trigger the editor.
                    fresh.insert(name);
                } else if flags.contains(ReadFlags::CLOSE_WRITE) {
                    if fresh.remove(&name) {
                        let path = dir.join(&name);
                        known.insert(path.clone());
                        if tx
                            .send(WatchEvent::Screenshot { path: Some(path) })
                            .is_err()
                        {
                            return ReadOutcome::ReceiverGone;
                        }
                    }
                } else if flags.contains(ReadFlags::MOVED_TO) {
                    // Atomic save (write temp file, rename into place).
                    let path = dir.join(&name);
                    known.insert(path.clone());
                    if tx
                        .send(WatchEvent::Screenshot { path: Some(path) })
                        .is_err()
                    {
                        return ReadOutcome::ReceiverGone;
                    }
                } else if flags.contains(ReadFlags::DELETE) || flags.contains(ReadFlags::MOVED_FROM)
                {
                    fresh.remove(&name);
                    known.remove(&dir.join(&name));
                }
            }
            Err(err) if err == Errno::WOULDBLOCK || err == Errno::AGAIN => {
                return if saw_event {
                    ReadOutcome::Events
                } else {
                    ReadOutcome::Idle
                };
            }
            Err(Errno::INTR) => continue,
            Err(_) => return ReadOutcome::LostWatch,
        }
    }
}

/// Report PNG files that appeared while no watch was armed (initial arm after
/// the directory was created late, watch loss/recreation, or queue overflow).
/// Returns false when the receiver is gone.
fn scan_existing(
    dir: &Path,
    known: &mut HashSet<PathBuf>,
    emit_older: bool,
    started_at: SystemTime,
    tx: &Sender<WatchEvent>,
) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_screenshot_file_name(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if !known.insert(path.clone()) {
            continue;
        }
        let is_new = emit_older
            || entry
                .metadata()
                .ok()
                .and_then(|meta| meta.modified().ok())
                .map(|modified| modified >= started_at)
                .unwrap_or(false);
        if is_new
            && tx
                .send(WatchEvent::Screenshot { path: Some(path) })
                .is_err()
        {
            return false;
        }
    }
    true
}

/// Sleep up to `duration`, waking early if `stop` is set. Returns true when
/// the stop flag was observed.
fn sleep_interruptible(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(EVENT_POLL_INTERVAL));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    fn wait_connected(handle: &WatcherHandle, want: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if handle.connected() == want {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        handle.connected() == want
    }

    fn recv_screenshot(
        rx: &mpsc::Receiver<WatchEvent>,
        timeout: Duration,
    ) -> Option<Option<PathBuf>> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            match rx.recv_timeout((deadline - now).min(Duration::from_millis(50))) {
                Ok(WatchEvent::Screenshot { path }) => return Some(path),
                Ok(WatchEvent::Unavailable { reason }) => {
                    panic!("watcher unexpectedly unavailable: {reason}")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    fn expect_no_event(rx: &mpsc::Receiver<WatchEvent>, wait: Duration) {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            let now = Instant::now();
            match rx.recv_timeout((deadline - now).min(Duration::from_millis(25))) {
                Ok(WatchEvent::Screenshot { path }) => {
                    panic!("unexpected screenshot event: {path:?}")
                }
                Ok(WatchEvent::Unavailable { reason }) => {
                    panic!("unexpected unavailable event: {reason}")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    #[test]
    fn screenshot_file_name_filter_accepts_only_visible_png_files() {
        assert!(is_screenshot_file_name(OsStr::new("a.png")));
        assert!(is_screenshot_file_name(OsStr::new(
            "Screenshot from 2026-12-20.png"
        )));
        assert!(is_screenshot_file_name(OsStr::new("UPPER.PNG")));
        assert!(is_screenshot_file_name(OsStr::new("混合.Png")));
        assert!(!is_screenshot_file_name(OsStr::new(".hidden.png")));
        assert!(!is_screenshot_file_name(OsStr::new(".proxima-save-1.tmp")));
        assert!(!is_screenshot_file_name(OsStr::new("a.png.tmp")));
        assert!(!is_screenshot_file_name(OsStr::new("a.jpg")));
        assert!(!is_screenshot_file_name(OsStr::new("png")));
        assert!(!is_screenshot_file_name(OsStr::new(".png")));
        assert!(!is_screenshot_file_name(OsStr::new("")));
    }

    #[test]
    fn watcher_reports_new_pngs_and_ignores_existing_or_irrelevant_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.png");
        fs::write(&old, b"old").unwrap();
        thread::sleep(Duration::from_millis(30));

        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, dir.path().to_path_buf()).unwrap();
        assert!(wait_connected(&handle, true, Duration::from_secs(3)));

        // Pre-existing screenshots must not trigger the editor.
        expect_no_event(&rx, Duration::from_millis(200));

        // Non-PNG, hidden PNG, nested PNG and overwriting an existing PNG are
        // all ignored.
        fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        fs::write(dir.path().join(".hidden.png"), b"x").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub").join("nested.png"), b"x").unwrap();
        {
            let mut f = fs::OpenOptions::new().append(true).open(&old).unwrap();
            f.write_all(b"more").unwrap();
            f.sync_all().unwrap();
        }
        expect_no_event(&rx, Duration::from_millis(300));

        // A new PNG written in place is reported exactly once.
        let shot = dir.path().join("shot.png");
        fs::write(&shot, b"png bytes").unwrap();
        let got = recv_screenshot(&rx, Duration::from_secs(3)).expect("new png event");
        assert_eq!(got, Some(shot.clone()));
        expect_no_event(&rx, Duration::from_millis(200));

        handle.stop();
        assert!(!handle.connected());
    }

    #[test]
    fn watcher_handles_partial_write_and_atomic_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, dir.path().to_path_buf()).unwrap();
        assert!(wait_connected(&handle, true, Duration::from_secs(3)));

        // Keep the file open: no event until the writer closes it.
        let partial = dir.path().join("partial.png");
        let mut f = fs::File::create(&partial).unwrap();
        f.write_all(b"half").unwrap();
        f.flush().unwrap();
        expect_no_event(&rx, Duration::from_millis(250));
        f.write_all(b" rest").unwrap();
        drop(f);
        let got = recv_screenshot(&rx, Duration::from_secs(3)).expect("closed png event");
        assert_eq!(got, Some(partial));

        // Write to a non-PNG temp file then rename it into place.
        let tmp = dir.path().join("upload.part");
        fs::write(&tmp, b"png").unwrap();
        expect_no_event(&rx, Duration::from_millis(200));
        let final_path = dir.path().join("atomic.png");
        fs::rename(&tmp, &final_path).unwrap();
        let got = recv_screenshot(&rx, Duration::from_secs(3)).expect("renamed png event");
        assert_eq!(got, Some(final_path));

        // Renaming a directory whose name ends in .png is not a screenshot.
        let staging = dir.path().join("staging");
        fs::create_dir(&staging).unwrap();
        fs::rename(&staging, dir.path().join("folder.png")).unwrap();
        expect_no_event(&rx, Duration::from_millis(250));

        handle.stop();
    }

    #[test]
    fn watcher_waits_for_missing_directory_and_rearms_after_recreation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("created-later");
        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, dir.clone()).unwrap();
        assert!(
            !handle.connected(),
            "missing directory must not be connected"
        );
        expect_no_event(&rx, Duration::from_millis(150));

        fs::create_dir(&dir).unwrap();
        assert!(
            wait_connected(&handle, true, Duration::from_secs(3)),
            "watcher did not arm after directory creation"
        );
        let shot = dir.join("late.png");
        fs::write(&shot, b"x").unwrap();
        let got = recv_screenshot(&rx, Duration::from_secs(3)).expect("late directory event");
        assert_eq!(got, Some(shot));

        // Remove the whole directory; the watch is lost and re-armed when a
        // fresh directory appears at the same path.
        fs::remove_file(dir.join("late.png")).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert!(
            wait_connected(&handle, false, Duration::from_secs(3)),
            "watcher did not notice directory removal"
        );
        expect_no_event(&rx, Duration::from_millis(100));
        fs::create_dir(&dir).unwrap();
        assert!(
            wait_connected(&handle, true, Duration::from_secs(3)),
            "watcher did not re-arm on recreated directory"
        );
        let shot2 = dir.join("again.png");
        fs::write(&shot2, b"x").unwrap();
        let got = recv_screenshot(&rx, Duration::from_secs(3)).expect("recreated directory event");
        assert_eq!(got, Some(shot2));
        handle.stop();
    }

    #[test]
    fn watcher_reports_a_burst_without_dropping_files() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, dir.path().to_path_buf()).unwrap();
        assert!(wait_connected(&handle, true, Duration::from_secs(3)));

        let mut expected: HashSet<PathBuf> = HashSet::new();
        for index in 0..64 {
            let path = dir.path().join(format!("burst-{index:02}.png"));
            fs::write(&path, b"png").unwrap();
            expected.insert(path);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen: HashSet<PathBuf> = HashSet::new();
        while seen.len() < expected.len() && Instant::now() < deadline {
            if let Some(Some(path)) = recv_screenshot(&rx, Duration::from_millis(500)) {
                seen.insert(path);
            }
        }
        assert_eq!(seen, expected, "burst events lost");
        handle.stop();
    }

    #[test]
    fn watcher_stop_is_prompt_and_drop_also_stops() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, dir.path().to_path_buf()).unwrap();
        assert!(wait_connected(&handle, true, Duration::from_secs(3)));
        let start = Instant::now();
        handle.stop();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "stop took {:?}",
            start.elapsed()
        );
        assert!(!handle.connected());
        fs::write(dir.path().join("after-stop.png"), b"x").unwrap();
        expect_no_event(&rx, Duration::from_millis(150));

        let (tx2, _rx2) = mpsc::channel();
        let handle2 = spawn_watcher(tx2, dir.path().to_path_buf()).unwrap();
        assert!(wait_connected(&handle2, true, Duration::from_secs(3)));
        drop(handle2); // Drop must stop and join the thread.
    }
}
