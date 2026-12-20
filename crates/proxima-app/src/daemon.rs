//! Long-running watcher + editor daemon.
//!
//! One lightweight process watches the screenshot directory for new PNG files,
//! owns the single active editing session, lazily spawns a warm Quickshell
//! overlay, and serves the JSON-line Unix socket protocol for that UI and the
//! CLI.

use crate::clipboard::{self, ClipboardOptions};
use crate::config::Config;
use crate::ipc::{self, LineRead};
use crate::paths;
use crate::proc::run_command;
use crate::protocol::{
    ApiError, ClientMessage, ClientRole, CloseReason, ExportAck, ServerMessage, StatusInfo,
    PROTOCOL_VERSION,
};
use crate::save::{self, SaveOptions};
use crate::session::{self, Session};
use crate::source::{self, AcquiredSource, SourceOptions, SourceOrigin};
use crate::tray::{self, TrayAction, TrayHandle};
use crate::ui_assets;
use crate::watcher::{self, WatchEvent, WatcherHandle};
use rustix::fs::{Mode, OFlags};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const LOG_MAX_BYTES: u64 = 1024 * 1024;
const LOG_MESSAGE_MAX_BYTES: usize = 4096;
/// Bound the number of accepted connections per event-loop turn so a connect
/// flood cannot starve watcher/UI events or signal handling.
const MAX_ACCEPTS_PER_TICK: usize = 32;
/// Bound queued IPC events handled per turn for the same reason.
const MAX_CONN_EVENTS_PER_TICK: usize = 256;
/// A failed Session delivery to a connected UI is retried a few times before
/// the session is cancelled rather than silently hanging forever.
const MAX_DELIVERY_ATTEMPTS: u32 = 5;
const DELIVERY_RETRY_BASE_MS: u64 = 250;
const REJECT_LOG_INTERVAL: Duration = Duration::from_secs(5);
/// Files written by our own Save action are ignored for this long so the
/// screenshot-directory watcher does not reopen the file we just produced.
const SELF_WRITE_TTL: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("后台已在运行")]
    AlreadyRunning,
    #[error("运行时目录错误：{0}")]
    Runtime(#[from] paths::PathError),
    #[error("配置文件错误：{0}")]
    Config(#[from] crate::config::ConfigError),
    #[error("UI 资源错误：{0}")]
    Ui(#[from] ui_assets::UiAssetError),
    #[error("无法监听 {path}：{source}")]
    Bind {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("系统调用失败：{0}")]
    Io(String),
}

struct SocketGuard {
    path: std::path::PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        // Only unlink our own socket; never follow symlinks or delete a path
        // that was replaced by some other kind of file.
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_socket() && meta.uid() == current_uid() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Open (creating if needed) a private 0600 file without following a symlink.
fn open_private_file(path: &std::path::Path, flags: OFlags) -> std::io::Result<File> {
    let fd = rustix::fs::open(
        path,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )
    .map_err(std::io::Error::from)?;
    rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o600)).map_err(std::io::Error::from)?;
    Ok(File::from(fd))
}

fn acquire_instance_lock(base: &std::path::Path) -> Result<File, DaemonError> {
    let lock_path = paths::lock_path(base);
    let uid = current_uid();
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.uid() != uid {
                return Err(DaemonError::Io(format!(
                    "锁文件不安全：{}",
                    lock_path.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(DaemonError::Io(format!(
                "无法读取锁文件 {}：{e}",
                lock_path.display()
            )))
        }
    }
    let lock = open_private_file(&lock_path, OFlags::RDWR | OFlags::CREATE)
        .map_err(|e| DaemonError::Io(format!("无法打开锁文件 {}：{e}", lock_path.display())))?;
    let meta = lock
        .metadata()
        .map_err(|e| DaemonError::Io(format!("无法检查锁文件 {}：{e}", lock_path.display())))?;
    if !meta.file_type().is_file() || meta.uid() != uid {
        return Err(DaemonError::Io(format!(
            "锁文件不安全：{}",
            lock_path.display()
        )));
    }
    match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(lock),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(DaemonError::AlreadyRunning),
        Err(e) => Err(DaemonError::Io(format!("无法锁定实例：{e}"))),
    }
}

fn remove_stale_socket(socket_path: &std::path::Path) -> Result<(), DaemonError> {
    let uid = current_uid();
    match fs::symlink_metadata(socket_path) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() || !(ft.is_file() || ft.is_socket()) {
                return Err(DaemonError::Io(format!(
                    "socket 路径不是普通文件：{}",
                    socket_path.display()
                )));
            }
            if meta.uid() != uid {
                return Err(DaemonError::Io(format!(
                    "socket 路径不属于当前用户：{}",
                    socket_path.display()
                )));
            }
            match fs::remove_file(socket_path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(DaemonError::Io(format!(
                    "无法删除旧 socket {}：{e}",
                    socket_path.display()
                ))),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(DaemonError::Io(format!(
            "无法检查 socket 路径 {}：{e}",
            socket_path.display()
        ))),
    }
}

struct ClientInfo {
    role: Option<ClientRole>,
    pid: Option<u32>,
}

struct UiConn {
    conn_id: u64,
    writer: Arc<Mutex<UnixStream>>,
    pid: Option<u32>,
}

#[derive(Debug)]
enum ConnEvent {
    Message {
        conn_id: u64,
        writer: Arc<Mutex<UnixStream>>,
        msg: ClientMessage,
    },
    BadMessage {
        writer: Arc<Mutex<UnixStream>>,
        error: ApiError,
    },
    Closed {
        conn_id: u64,
    },
}

struct Daemon {
    base: std::path::PathBuf,
    config: Config,
    ui_dir: std::path::PathBuf,
    ui_token: String,
    ui_child: Option<Child>,
    ui: Option<UiConn>,
    active: Option<Session>,
    session_delivered: bool,
    next_session_id: u64,
    clients: HashMap<u64, ClientInfo>,
    next_conn_id: u64,
    last_show_ms: Option<u64>,
    watcher: Option<WatcherHandle>,
    /// Paths recently written by Save (with timestamps) so watcher events
    /// caused by our own output are ignored.
    recent_self_writes: Vec<(PathBuf, Instant)>,
    tray: Option<TrayHandle>,
    tray_rx: Option<mpsc::Receiver<TrayAction>>,
    shutdown: Arc<AtomicBool>,
    conn_tx: mpsc::SyncSender<ConnEvent>,
    delivery_retry_at: Option<Instant>,
    delivery_attempts: u32,
    last_reject_log: Option<Instant>,
    _lock: File,
}

/// Run the daemon in the foreground. Called by `Proxima-Screen-editing watch`.
pub fn run_daemon(config: Config) -> Result<(), DaemonError> {
    let base = paths::runtime_base()?;
    let lock = acquire_instance_lock(&base)?;

    let socket_path = paths::socket_path(&base);
    remove_stale_socket(&socket_path)?;

    let sessions_root = paths::sessions_root(&base);
    if sessions_root.exists() {
        let _ = fs::remove_dir_all(&sessions_root);
    }
    paths::prepare_private_dir(&sessions_root)?;

    let ui_dir = ui_assets::extract_ui(&base)?;
    let listener = UnixListener::bind(&socket_path).map_err(|source| DaemonError::Bind {
        path: socket_path.clone(),
        source,
    })?;
    let _socket_guard = SocketGuard {
        path: socket_path.clone(),
    };
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| DaemonError::Io(format!("无法设置 socket 权限：{e}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| DaemonError::Io(format!("无法设置非阻塞监听：{e}")))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))
        .map_err(|e| DaemonError::Io(format!("无法注册 SIGTERM：{e}")))?;
    signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))
        .map_err(|e| DaemonError::Io(format!("无法注册 SIGINT：{e}")))?;

    let ui_token = std::env::var("PROXIMA_UI_TOKEN")
        .ok()
        .filter(|t| t.len() >= 16)
        .unwrap_or_else(generate_token);

    let (watch_tx, watch_rx) = mpsc::channel::<WatchEvent>();
    let watcher = if std::env::var("PROXIMA_NO_WATCHER").as_deref() == Ok("1") {
        None
    } else {
        let watch_dir = config.screenshot_dir.clone();
        match watcher::spawn_watcher(watch_tx, watch_dir) {
            Ok(handle) => Some(handle),
            Err(e) => {
                log_line(&base, &format!("启动截图目录监听失败：{e}"));
                None
            }
        }
    };

    let (tray, tray_rx) = if std::env::var("PROXIMA_NO_TRAY").as_deref() == Ok("1") {
        (None, None)
    } else {
        match tray::spawn() {
            Ok((handle, rx)) => {
                log_line(&base, "系统托盘已注册（StatusNotifierItem）");
                (Some(handle), Some(rx))
            }
            Err(e) => {
                log_line(&base, &format!("系统托盘不可用：{e}"));
                (None, None)
            }
        }
    };

    let (conn_tx, conn_rx) = mpsc::sync_channel::<ConnEvent>(512);
    let mut daemon = Daemon {
        base: base.clone(),
        config,
        ui_dir,
        ui_token,
        ui_child: None,
        ui: None,
        active: None,
        session_delivered: false,
        next_session_id: 1,
        clients: HashMap::new(),
        next_conn_id: 1,
        last_show_ms: None,
        watcher,
        recent_self_writes: Vec::new(),
        tray,
        tray_rx,
        shutdown,
        conn_tx,
        delivery_retry_at: None,
        delivery_attempts: 0,
        last_reject_log: None,
        _lock: lock,
    };
    log_line(
        &base,
        &format!(
            "守护进程启动 pid={} socket={}",
            std::process::id(),
            socket_path.display()
        ),
    );
    daemon.event_loop(&listener, watch_rx, conn_rx);
    daemon.finish();
    // Remove the socket while the single-instance lock is still held so a new
    // daemon cannot bind and then lose its socket to this guard's drop.
    drop(_socket_guard);
    drop(daemon);
    Ok(())
}

impl Daemon {
    fn event_loop(
        &mut self,
        listener: &UnixListener,
        watch_rx: mpsc::Receiver<WatchEvent>,
        conn_rx: mpsc::Receiver<ConnEvent>,
    ) {
        loop {
            let mut worked = false;

            let mut tray_actions = Vec::new();
            if let Some(rx) = self.tray_rx.as_ref() {
                while let Ok(action) = rx.try_recv() {
                    tray_actions.push(action);
                }
            }
            for action in tray_actions {
                worked = true;
                self.handle_tray_action(action);
                if self.shutdown.load(Ordering::Relaxed) {
                    return;
                }
            }

            while let Ok(ev) = watch_rx.try_recv() {
                worked = true;
                self.handle_watch_event(ev);
                if self.shutdown.load(Ordering::Relaxed) {
                    return;
                }
            }
            for _ in 0..MAX_CONN_EVENTS_PER_TICK {
                match conn_rx.try_recv() {
                    Ok(ev) => {
                        worked = true;
                        self.handle_conn_event(ev);
                        if self.shutdown.load(Ordering::Relaxed) {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let mut accepted = 0;
            while accepted < MAX_ACCEPTS_PER_TICK && self.accept_one(listener) {
                worked = true;
                accepted += 1;
            }
            self.poll_ui_child();
            self.maybe_retry_delivery();
            if self.shutdown.load(Ordering::Relaxed) {
                return;
            }
            if !worked {
                match conn_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(ev) => {
                        self.handle_conn_event(ev);
                        if self.shutdown.load(Ordering::Relaxed) {
                            return;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
    }

    fn accept_one(&mut self, listener: &UnixListener) -> bool {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if self.clients.len() >= crate::protocol::MAX_CLIENTS {
                    let now = Instant::now();
                    let should_log = self
                        .last_reject_log
                        .map(|t| now.duration_since(t) >= REJECT_LOG_INTERVAL)
                        .unwrap_or(true);
                    if should_log {
                        self.last_reject_log = Some(now);
                        log_line(&self.base, "拒绝连接：客户端数量已达上限");
                    }
                    drop(stream);
                    return true;
                }
                let conn_id = self.next_conn_id;
                self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);
                if let Err(e) = stream.set_nonblocking(false) {
                    log_line(&self.base, &format!("设置阻塞模式失败：{e}"));
                    return true;
                }
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let reader_stream = match stream.try_clone() {
                    Ok(s) => s,
                    Err(e) => {
                        log_line(&self.base, &format!("复制连接失败：{e}"));
                        return true;
                    }
                };
                let writer = Arc::new(Mutex::new(stream));
                let tx = self.conn_tx.clone();
                let w = Arc::clone(&writer);
                let spawned = thread::Builder::new()
                    .name(format!("ipc-{conn_id}"))
                    .spawn(move || connection_reader(conn_id, reader_stream, w, tx));
                match spawned {
                    Ok(_) => {
                        self.clients.insert(
                            conn_id,
                            ClientInfo {
                                role: None,
                                pid: None,
                            },
                        );
                        true
                    }
                    Err(e) => {
                        log_line(&self.base, &format!("启动连接线程失败：{e}"));
                        false
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => true,
            Err(e) => {
                log_line(&self.base, &format!("accept 失败：{e}"));
                false
            }
        }
    }

    fn poll_ui_child(&mut self) {
        let mut exited = false;
        let mut pid = None;
        let mut result: Option<Result<std::process::ExitStatus, std::io::Error>> = None;
        if let Some(child) = self.ui_child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    pid = Some(child.id());
                    result = Some(Ok(status));
                    exited = true;
                }
                Ok(None) => {}
                Err(e) => {
                    pid = Some(child.id());
                    result = Some(Err(e));
                    exited = true;
                }
            }
        }
        if !exited {
            return;
        }
        if let Some(mut child) = self.ui_child.take() {
            // On try_wait error the child was not reaped; kill and wait so it
            // cannot linger as an orphan/zombie.
            if matches!(result, Some(Err(_))) {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        match result {
            Some(Ok(st)) => log_line(
                &self.base,
                &format!("Quickshell UI 退出 pid={pid:?} status={st}"),
            ),
            Some(Err(e)) => log_line(&self.base, &format!("等待 Quickshell UI 失败：{e}")),
            None => {}
        }
        let had_active = self.active.is_some();
        let expected = self.shutdown.load(Ordering::Relaxed);
        if let Some(ui) = self.ui.take() {
            shutdown_stream(&ui.writer);
        }
        self.end_active_session();
        if had_active && !expected {
            notify_user("编辑器窗口异常退出，本次编辑已取消；原截图未被改动");
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::Capture => self.tray_capture(),
            TrayAction::Cancel => self.tray_cancel(),
            TrayAction::Quit => {
                log_line(&self.base, "托盘请求退出");
                self.shutdown.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Tray-triggered capture: grab the focused output directly with grim and
    /// open the editor. This is independent of any screenshot shortcut or
    /// compositor event, so the app works standalone.
    fn tray_capture(&mut self) {
        if self.active.is_some() {
            log_line(&self.base, "托盘截屏：已有编辑会话，忽略");
            notify_user("已有截图正在编辑");
            return;
        }
        let opts = self.source_options();
        match source::acquire_manual_capture(&opts) {
            Ok(acq) => {
                log_line(
                    &self.base,
                    &format!(
                        "托盘截屏 source={} size={}x{}",
                        acq.label,
                        acq.image.width(),
                        acq.image.height()
                    ),
                );
                if let Err(e) = self.open_session(acq) {
                    log_line(
                        &self.base,
                        &format!("托盘截屏：打开会话失败：{}", e.message),
                    );
                    notify_user(&format!("无法打开截图编辑器：{}", e.message));
                }
            }
            Err(e) => {
                log_line(&self.base, &format!("托盘截屏失败：{e}"));
                notify_user(&format!("抓屏失败：{e}"));
            }
        }
    }

    fn tray_cancel(&mut self) {
        if self.active.is_none() {
            return;
        }
        self.end_active_session();
        if let Some(ui) = self.ui.as_ref() {
            let _ = send_to(
                &ui.writer,
                &ServerMessage::Closed {
                    reason: CloseReason::Cancelled,
                    path: None,
                    backend: None,
                    message: Some("已取消，原截图保持不变".to_owned()),
                },
            );
        }
        log_line(&self.base, "托盘取消当前编辑会话");
    }

    fn sync_tray(&self) {
        if let Some(tray) = self.tray.as_ref() {
            tray.set_editing(self.active.is_some());
        }
    }

    fn handle_watch_event(&mut self, ev: WatchEvent) {
        match ev {
            WatchEvent::Screenshot { path } => {
                self.prune_self_writes();
                if let Some(event_path) = path.as_deref() {
                    if self
                        .recent_self_writes
                        .iter()
                        .any(|(written, _)| written == event_path)
                    {
                        log_line(
                            &self.base,
                            &format!("忽略自身保存产生的文件事件：{}", event_path.display()),
                        );
                        return;
                    }
                }
                if self.active.is_some() {
                    log_line(
                        &self.base,
                        "收到新的截图文件，但已有编辑会话，忽略本次自动拉起",
                    );
                    return;
                }
                let opts = self.source_options();
                match source::acquire_event_source(path.as_deref(), &opts) {
                    Ok(acq) => {
                        log_line(
                            &self.base,
                            &format!(
                                "读取截图来源 label={} size={}x{}",
                                acq.label,
                                acq.image.width(),
                                acq.image.height()
                            ),
                        );
                        if let Err(e) = self.open_session(acq) {
                            log_line(&self.base, &format!("打开会话失败：{}", e.message));
                            notify_user(&format!("无法打开截图编辑器：{}", e.message));
                        }
                    }
                    Err(e) => {
                        log_line(&self.base, &format!("获取截图失败：{e}"));
                        notify_user(&format!("无法读取截图：{e}"));
                    }
                }
            }
            WatchEvent::Unavailable { reason } => {
                // Automatic detection is optional: the tray and the `capture`
                // command keep working, so keep the daemon alive.
                log_line(&self.base, &format!("截图目录监听不可用：{reason}"));
                notify_user(&format!(
                    "截图目录自动监听不可用：{reason}；仍可通过托盘或 capture 命令抓屏"
                ));
            }
        }
    }

    fn prune_self_writes(&mut self) {
        let now = Instant::now();
        self.recent_self_writes
            .retain(|(_, at)| now.duration_since(*at) < SELF_WRITE_TTL);
    }

    fn remember_self_write(&mut self, path: &Path) {
        self.prune_self_writes();
        self.recent_self_writes
            .push((path.to_path_buf(), Instant::now()));
    }

    fn source_options(&self) -> SourceOptions {
        SourceOptions {
            limits: self.config.limits,
            file_wait_ms: self.config.file_wait_ms,
            command_timeout: self.config.command_timeout,
            max_paste_bytes: 128 * 1024 * 1024,
        }
    }

    fn open_session(&mut self, acquired: AcquiredSource) -> Result<(), ApiError> {
        if self.active.is_some() {
            return Err(ApiError {
                code: "busy".to_owned(),
                message: "已有截图正在编辑".to_owned(),
            });
        }
        // Reap a dead warm UI before deciding whether a process is already
        // running, so the first session after a crash spawns a fresh one.
        self.poll_ui_child();
        let output_name = source::focused_output_name(self.config.command_timeout);
        let id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let session = Session::create(&self.base, id, acquired, self.config.limits, output_name)
            .map_err(|e| ApiError {
                code: "session_failed".to_owned(),
                message: e.to_string(),
            })?;
        log_line(
            &self.base,
            &format!(
                "创建工作会话 id={} source={:?}",
                session.id,
                session.source_kind()
            ),
        );
        self.active = Some(session);
        self.sync_tray();
        self.session_delivered = false;
        self.delivery_retry_at = None;
        self.delivery_attempts = 0;
        if let Err(e) = self.ensure_ui() {
            self.end_active_session();
            return Err(ApiError {
                code: "ui_spawn_failed".to_owned(),
                message: format!("无法启动编辑器界面：{e}"),
            });
        }
        self.try_deliver_session();
        Ok(())
    }

    fn ensure_ui(&mut self) -> Result<(), DaemonError> {
        if self.ui_child.is_some() {
            return Ok(());
        }
        let log_path = self.base.join("ui.log");
        let log_file =
            open_private_file(&log_path, OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC).ok();
        let mut cmd = Command::new(&self.config.ui_command);
        cmd.arg("-p").arg(&self.ui_dir);
        cmd.env("PROXIMA_UI_SOCKET", paths::socket_path(&self.base));
        cmd.env("PROXIMA_UI_TOKEN", &self.ui_token);
        cmd.stdin(Stdio::null());
        match log_file {
            Some(f) => {
                if let Ok(clone) = f.try_clone() {
                    cmd.stdout(Stdio::from(clone));
                } else {
                    cmd.stdout(Stdio::null());
                }
                cmd.stderr(Stdio::from(f));
            }
            None => {
                cmd.stdout(Stdio::null());
                cmd.stderr(Stdio::null());
            }
        }
        let child = cmd
            .spawn()
            .map_err(|e| DaemonError::Io(format!("启动 {} 失败：{e}", self.config.ui_command)))?;
        log_line(
            &self.base,
            &format!(
                "启动 Quickshell UI pid={} dir={}",
                child.id(),
                self.ui_dir.display()
            ),
        );
        self.ui_child = Some(child);
        Ok(())
    }

    fn try_deliver_session(&mut self) {
        if self.session_delivered {
            return;
        }
        let Some(writer) = self.ui.as_ref().map(|u| Arc::clone(&u.writer)) else {
            return;
        };
        let Some(session) = self.active.as_ref() else {
            return;
        };
        let msg = ServerMessage::Session {
            session: session.view(),
        };
        if send_to(&writer, &msg) {
            self.session_delivered = true;
            self.delivery_retry_at = None;
            self.delivery_attempts = 0;
        } else {
            self.delivery_attempts = self.delivery_attempts.saturating_add(1);
            log_line(
                &self.base,
                &format!("发送会话到 UI 失败（第 {} 次）", self.delivery_attempts),
            );
            if self.delivery_attempts >= MAX_DELIVERY_ATTEMPTS {
                self.end_active_session();
                notify_user("无法将会话发送到编辑器界面，本次编辑已取消；原截图未被改动");
            } else {
                let delay_ms = DELIVERY_RETRY_BASE_MS
                    .saturating_mul(1u64 << (self.delivery_attempts - 1).min(4))
                    .min(4000);
                self.delivery_retry_at = Some(Instant::now() + Duration::from_millis(delay_ms));
            }
        }
    }

    fn maybe_retry_delivery(&mut self) {
        if self.session_delivered || self.active.is_none() || self.ui.is_none() {
            return;
        }
        let due = self
            .delivery_retry_at
            .map(|at| Instant::now() >= at)
            .unwrap_or(true);
        if due {
            self.delivery_retry_at = None;
            self.try_deliver_session();
        }
    }

    /// Clear the active session and all per-session delivery state. `Session`
    /// removal happens through `Drop`, deleting its private directory.
    fn end_active_session(&mut self) {
        self.active = None;
        self.session_delivered = false;
        self.delivery_retry_at = None;
        self.delivery_attempts = 0;
        self.sync_tray();
    }

    fn handle_conn_event(&mut self, ev: ConnEvent) {
        match ev {
            ConnEvent::Message {
                conn_id,
                writer,
                msg,
            } => self.handle_message(conn_id, writer, msg),
            ConnEvent::BadMessage { writer, error, .. } => {
                let _ = send_to(
                    &writer,
                    &ServerMessage::ack_err(0, error.code, error.message),
                );
            }
            ConnEvent::Closed { conn_id } => {
                self.clients.remove(&conn_id);
                if self.ui.as_ref().map(|u| u.conn_id) == Some(conn_id) {
                    log_line(&self.base, "UI 连接断开");
                    let was_active = self.active.is_some();
                    self.ui = None;
                    self.end_active_session();
                    if let Some(mut child) = self.ui_child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    if was_active && !self.shutdown.load(Ordering::Relaxed) {
                        notify_user("编辑器连接断开，本次编辑已取消；原截图未被改动");
                    }
                }
            }
        }
    }

    fn handle_message(&mut self, conn_id: u64, writer: Arc<Mutex<UnixStream>>, msg: ClientMessage) {
        let role = self.clients.get(&conn_id).and_then(|c| c.role);
        if matches!(msg, ClientMessage::Hello { .. }) {
            self.handle_hello(conn_id, &writer, msg);
            return;
        }
        if role.is_none() {
            if let Some(id) = message_id(&msg) {
                let _ = send_to(
                    &writer,
                    &ServerMessage::ack_err(id, "unauthorized", "请先发送 hello 完成握手"),
                );
            }
            return;
        }
        match msg {
            ClientMessage::Hello { .. } => unreachable!(),
            ClientMessage::Status { id } => {
                let st = self.status();
                let value = serde_json::to_value(st).ok();
                let _ = send_to(&writer, &ServerMessage::ack_ok(id, value));
            }
            ClientMessage::Quit { id } => {
                let _ = send_to(&writer, &ServerMessage::ack_ok(id, None));
                log_line(&self.base, "收到退出请求");
                self.shutdown.store(true, Ordering::Relaxed);
            }
            ClientMessage::Capture { id } => {
                if self.active.is_some() {
                    let _ = send_to(
                        &writer,
                        &ServerMessage::ack_err(id, "busy", "已有截图正在编辑，未覆盖当前会话"),
                    );
                    return;
                }
                let opts = self.source_options();
                match source::acquire_manual_capture(&opts) {
                    Ok(acq) => match self.open_session(acq) {
                        Ok(()) => {
                            let _ = send_to(&writer, &ServerMessage::ack_ok(id, None));
                        }
                        Err(e) => {
                            let _ =
                                send_to(&writer, &ServerMessage::ack_err(id, e.code, e.message));
                        }
                    },
                    Err(e) => {
                        let _ = send_to(
                            &writer,
                            &ServerMessage::ack_err(id, e.code(), e.to_string()),
                        );
                    }
                }
            }
            ClientMessage::Shown { .. } => {
                if let Some(sess) = self.active.as_ref() {
                    // Server-side measurement cannot be spoofed by the client.
                    let elapsed_ms =
                        u64::try_from(sess.created_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                    self.last_show_ms = Some(elapsed_ms);
                    log_line(
                        &self.base,
                        &format!("UI 已显示冻结画面，耗时 {elapsed_ms} ms"),
                    );
                }
            }
            ClientMessage::Stroke { id, stroke } => {
                let reply = match self.active.as_mut() {
                    None => ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
                    Some(sess) => match sess.apply_stroke(&stroke) {
                        Ok(()) => ack_action(id, sess),
                        Err(e) => ServerMessage::ack_err(id, e.code(), e.to_string()),
                    },
                };
                let _ = send_to(&writer, &reply);
            }
            ClientMessage::SetCrop { id, rect } => {
                let reply = match self.active.as_mut() {
                    None => ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
                    Some(sess) => match sess.apply_crop(rect) {
                        Ok(()) => ack_action(id, sess),
                        Err(e) => ServerMessage::ack_err(id, e.code(), e.to_string()),
                    },
                };
                let _ = send_to(&writer, &reply);
            }
            ClientMessage::Undo { id } => {
                let reply = match self.active.as_mut() {
                    None => ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
                    Some(sess) => {
                        sess.undo();
                        ack_action(id, sess)
                    }
                };
                let _ = send_to(&writer, &reply);
            }
            ClientMessage::Redo { id } => {
                let reply = match self.active.as_mut() {
                    None => ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
                    Some(sess) => {
                        sess.redo();
                        ack_action(id, sess)
                    }
                };
                let _ = send_to(&writer, &reply);
            }
            ClientMessage::Sync { id } => {
                let reply = match self.active.as_ref() {
                    None => ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
                    Some(sess) => {
                        ServerMessage::ack_ok(id, serde_json::to_value(sess.sync_state()).ok())
                    }
                };
                let _ = send_to(&writer, &reply);
            }
            ClientMessage::Cancel { id } => {
                let had = self.active.is_some();
                self.end_active_session();
                let _ = send_to(&writer, &ServerMessage::ack_ok(id, None));
                if had {
                    log_line(&self.base, "会话已取消");
                    self.send_session_closed(
                        conn_id,
                        &writer,
                        CloseReason::Cancelled,
                        None,
                        None,
                        Some("已取消，原截图保持不变".to_owned()),
                    );
                }
            }
            ClientMessage::Copy { id } => self.handle_copy(conn_id, id, &writer),
            ClientMessage::Save { id } => self.handle_save(conn_id, id, &writer),
        }
    }

    /// Send `Closed` to the requester and, when a different connection owns the
    /// UI, also to the UI so a CLI-initiated export/cancel cannot leave a stale
    /// overlay on screen.
    fn send_session_closed(
        &self,
        requester_conn_id: u64,
        requester_writer: &Arc<Mutex<UnixStream>>,
        reason: CloseReason,
        path: Option<String>,
        backend: Option<String>,
        message: Option<String>,
    ) {
        let msg = ServerMessage::Closed {
            reason,
            path,
            backend,
            message,
        };
        let _ = send_to(requester_writer, &msg);
        if let Some(ui) = self.ui.as_ref() {
            if ui.conn_id != requester_conn_id {
                let _ = send_to(&ui.writer, &msg);
            }
        }
    }

    fn handle_hello(&mut self, conn_id: u64, writer: &Arc<Mutex<UnixStream>>, msg: ClientMessage) {
        let ClientMessage::Hello {
            id,
            role,
            token,
            version,
            pid,
        } = msg
        else {
            return;
        };
        if version != PROTOCOL_VERSION {
            let _ = send_to(
                writer,
                &ServerMessage::ack_err(
                    id,
                    "version_mismatch",
                    format!("协议版本不匹配：需要 {PROTOCOL_VERSION}，收到 {version}"),
                ),
            );
            return;
        }
        match role {
            ClientRole::Cli => {
                if let Some(info) = self.clients.get_mut(&conn_id) {
                    info.role = Some(ClientRole::Cli);
                    info.pid = pid;
                }
                let _ = send_to(
                    writer,
                    &ServerMessage::HelloOk {
                        id,
                        version: PROTOCOL_VERSION,
                        role: ClientRole::Cli,
                    },
                );
            }
            ClientRole::Ui => {
                let token_ok = token
                    .as_deref()
                    .map(|t| constant_time_eq(t, &self.ui_token))
                    .unwrap_or(false);
                if !token_ok {
                    log_line(&self.base, "拒绝 UI 连接：token 不匹配");
                    let _ = send_to(
                        writer,
                        &ServerMessage::ack_err(id, "auth_failed", "界面认证失败"),
                    );
                    return;
                }
                if let Some(old) = self.ui.take() {
                    if old.conn_id != conn_id {
                        let _ = shutdown_stream(&old.writer);
                    }
                }
                if self.active.is_some() && self.session_delivered {
                    // A new UI replaced one that already had edits; its local
                    // mirror is gone, so cancel rather than export silently.
                    self.end_active_session();
                    log_line(
                        &self.base,
                        "新的 UI 连接替换了正在编辑的界面对话，已取消旧会话",
                    );
                } else if self.active.is_some() {
                    // Not delivered yet: the new UI should receive it cleanly.
                    self.delivery_attempts = 0;
                    self.delivery_retry_at = None;
                }
                let ui_pid = pid.or_else(|| self.ui_child.as_ref().map(|c| c.id()));
                self.ui = Some(UiConn {
                    conn_id,
                    writer: Arc::clone(writer),
                    pid: ui_pid,
                });
                if let Some(info) = self.clients.get_mut(&conn_id) {
                    info.role = Some(ClientRole::Ui);
                    info.pid = ui_pid;
                }
                let _ = send_to(
                    writer,
                    &ServerMessage::HelloOk {
                        id,
                        version: PROTOCOL_VERSION,
                        role: ClientRole::Ui,
                    },
                );
                self.try_deliver_session();
            }
        }
    }

    fn handle_copy(&mut self, conn_id: u64, id: u64, writer: &Arc<Mutex<UnixStream>>) {
        let Some(sess) = self.active.as_ref() else {
            let _ = send_to(
                writer,
                &ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
            );
            return;
        };
        let png = match sess.render_png() {
            Ok(p) => p,
            Err(e) => {
                let _ = send_to(writer, &ServerMessage::ack_err(id, e.code(), e.to_string()));
                return;
            }
        };
        let opts = ClipboardOptions {
            backends: self.config.clipboard_backends.clone(),
            quickshell_command: self.config.quickshell_clipboard_command.clone(),
            temp_dir: sess.dir.clone(),
            timeout: self.config.command_timeout,
        };
        match clipboard::copy_image_png(&png, &opts) {
            Ok(success) => {
                let ack = ExportAck {
                    path: None,
                    backend: Some(success.backend.clone()),
                    message: success.message.clone(),
                };
                self.end_active_session();
                let _ = send_to(
                    writer,
                    &ServerMessage::ack_ok(id, serde_json::to_value(ack).ok()),
                );
                self.send_session_closed(
                    conn_id,
                    writer,
                    CloseReason::Copied,
                    None,
                    Some(success.backend),
                    Some(success.message),
                );
                log_line(&self.base, "编辑结果已复制到剪贴板");
            }
            Err(e) => {
                log_line(&self.base, &format!("复制失败：{e}"));
                let _ = send_to(
                    writer,
                    &ServerMessage::ack_err(id, "clipboard_failed", e.to_string()),
                );
            }
        }
    }

    fn handle_save(&mut self, conn_id: u64, id: u64, writer: &Arc<Mutex<UnixStream>>) {
        let Some(sess) = self.active.as_ref() else {
            let _ = send_to(
                writer,
                &ServerMessage::ack_err(id, "no_session", "当前没有可编辑的截图"),
            );
            return;
        };
        let png = match sess.render_png() {
            Ok(p) => p,
            Err(e) => {
                let _ = send_to(writer, &ServerMessage::ack_err(id, e.code(), e.to_string()));
                return;
            }
        };
        let result = match &sess.origin {
            SourceOrigin::ScreenshotFile { path, snapshot } => {
                save::replace_screenshot_file(&png, path, snapshot)
            }
            SourceOrigin::Clipboard | SourceOrigin::Manual => save::save_new_file(
                &png,
                &SaveOptions {
                    save_dir: self.config.save_dir.clone(),
                    filename_template: self.config.filename_template.clone(),
                },
            ),
        };
        match result {
            Ok(outcome) => {
                let path_string = outcome.path.display().to_string();
                let message = if outcome.replaced {
                    format!("已保存并更新原截图：{path_string}")
                } else {
                    format!("已保存：{path_string}")
                };
                // Watcher events are processed after this handler returns, so
                // remembering the output here prevents reopening it.
                self.remember_self_write(&outcome.path);
                self.end_active_session();
                let ack = ExportAck {
                    path: Some(path_string.clone()),
                    backend: None,
                    message: message.clone(),
                };
                let _ = send_to(
                    writer,
                    &ServerMessage::ack_ok(id, serde_json::to_value(ack).ok()),
                );
                self.send_session_closed(
                    conn_id,
                    writer,
                    CloseReason::Saved,
                    Some(path_string.clone()),
                    None,
                    Some(message),
                );
                log_line(
                    &self.base,
                    &format!(
                        "保存成功 replaced={} path={}",
                        outcome.replaced, path_string
                    ),
                );
            }
            Err(e) => {
                log_line(&self.base, &format!("保存失败：{e}"));
                let _ = send_to(writer, &ServerMessage::ack_err(id, e.code(), e.to_string()));
            }
        }
    }

    fn status(&self) -> StatusInfo {
        let active = self.active.as_ref();
        StatusInfo {
            version: PROTOCOL_VERSION,
            daemon_pid: std::process::id(),
            watcher_connected: self
                .watcher
                .as_ref()
                .map(|w| w.connected())
                .unwrap_or(false),
            screenshot_dir: Some(self.config.screenshot_dir.display().to_string()),
            ui_connected: self.ui.is_some(),
            ui_pid: self.ui.as_ref().and_then(|u| u.pid),
            session_active: active.is_some(),
            session_id: active.map(|s| s.id),
            source_kind: active.map(|s| s.source_kind()),
            source_label: active.map(|s| s.label.clone()),
            image_width: active.map(|s| s.document.image().width()),
            image_height: active.map(|s| s.document.image().height()),
            strokes: active.map(|s| s.document.stroke_count()),
            crop: active.map(|s| session::rect_to_spec(s.document.crop())),
            can_undo: active.map(|s| s.document.can_undo()),
            can_redo: active.map(|s| s.document.can_redo()),
            last_show_ms: self.last_show_ms,
        }
    }

    fn finish(&mut self) {
        if self.active.is_some() {
            if let Some(writer) = self.ui.as_ref().map(|u| Arc::clone(&u.writer)) {
                let _ = send_to(
                    &writer,
                    &ServerMessage::Closed {
                        reason: CloseReason::Shutdown,
                        path: None,
                        backend: None,
                        message: Some("后台正在退出，本次编辑已取消；原截图未被改动".to_owned()),
                    },
                );
            }
        }
        self.ui = None;
        self.end_active_session();
        if let Some(mut child) = self.ui_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(tray) = self.tray.take() {
            tray.shutdown();
        }
        if let Some(mut watcher) = self.watcher.take() {
            watcher.stop();
        }
        let _ = fs::remove_dir_all(paths::sessions_root(&self.base));
        ui_assets::cleanup_extracted_ui(&self.base);
        log_line(&self.base, "守护进程已退出");
    }
}

fn ack_action(id: u64, sess: &Session) -> ServerMessage {
    ServerMessage::ack_ok(id, serde_json::to_value(sess.action_ack()).ok())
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

fn connection_reader(
    conn_id: u64,
    stream: UnixStream,
    writer: Arc<Mutex<UnixStream>>,
    tx: mpsc::SyncSender<ConnEvent>,
) {
    let mut reader = BufReader::new(stream);
    loop {
        match ipc::read_line_limited(&mut reader, crate::protocol::MAX_IPC_LINE) {
            LineRead::Line(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                let ev = match ipc::parse_client_line(&line) {
                    Ok(msg) => ConnEvent::Message {
                        conn_id,
                        writer: Arc::clone(&writer),
                        msg,
                    },
                    Err(error) => ConnEvent::BadMessage {
                        writer: Arc::clone(&writer),
                        error,
                    },
                };
                // Blocking send applies backpressure instead of dropping
                // events (notably `Closed`) when the queue is saturated.
                if tx.send(ev).is_err() {
                    return;
                }
            }
            LineRead::Eof => break,
            LineRead::TooLong => {
                let _ = tx.send(ConnEvent::BadMessage {
                    writer: Arc::clone(&writer),
                    error: ApiError {
                        code: "line_too_long".to_owned(),
                        message: "消息超过大小上限".to_owned(),
                    },
                });
                break;
            }
            LineRead::InvalidUtf8 => {
                let _ = tx.send(ConnEvent::BadMessage {
                    writer: Arc::clone(&writer),
                    error: ApiError {
                        code: "bad_request".to_owned(),
                        message: "消息不是合法 UTF-8".to_owned(),
                    },
                });
                break;
            }
            LineRead::Io(_) => break,
        }
    }
    let _ = tx.send(ConnEvent::Closed { conn_id });
}

fn send_to(writer: &Arc<Mutex<UnixStream>>, msg: &ServerMessage) -> bool {
    let mut guard = match writer.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let ok = ipc::encode_server_line(&mut *guard, msg).is_ok();
    if !ok {
        // A failed/partial write leaves the framing unusable; shut the stream
        // down so the reader observes EOF and the connection is cleaned up.
        let _ = guard.shutdown(Shutdown::Both);
    }
    ok
}

fn shutdown_stream(stream: &Arc<Mutex<UnixStream>>) -> bool {
    let guard = match stream.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.shutdown(Shutdown::Both).is_ok()
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::getrandom(&mut bytes).is_err() {
        // Extremely unlikely; still avoid an empty/predictable token.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = format!(
            "{}:{}:{}",
            std::process::id(),
            now,
            std::env::var("HOME").unwrap_or_default()
        );
        let digest = crate::snapshot::sha256_hex(seed.as_bytes());
        return digest[..32].to_owned();
    }
    hex::encode(bytes)
}

fn sanitize_log_message(msg: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for ch in msg.chars() {
        if out.len() >= LOG_MESSAGE_MAX_BYTES {
            out.push_str("...<截断>");
            break;
        }
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push('\t'),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

pub fn log_line(base: &std::path::Path, msg: &str) {
    let stamp = time::OffsetDateTime::now_local()
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc())
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "?".to_owned());
    // Never let untrusted strings (paths, watcher events, command stderr) inject
    // extra log lines or grow the log without bound.
    let line = format!("[{stamp}] {}\n", sanitize_log_message(msg));
    eprintln!("{}", line.trim_end());
    let path = base.join("daemon.log");
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_file() && meta.len() > LOG_MAX_BYTES {
            let _ = fs::rename(&path, base.join("daemon.log.old"));
        }
    }
    if let Ok(mut file) = open_private_file(&path, OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn notify_user(message: &str) {
    if std::env::var_os("PROXIMA_NO_NOTIFY").is_some() {
        return;
    }
    let bin = std::env::var("PROXIMA_NOTIFY_BIN").unwrap_or_else(|_| "notify-send".to_owned());
    let _ = run_command(
        &bin,
        &[
            "-a",
            "Proxima-Screen-editing",
            "-u",
            "normal",
            "Proxima-Screen-editing",
            message,
        ],
        None,
        Duration::from_secs(2),
        4096,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ClientRole, StatusInfo, PROTOCOL_VERSION};
    use crate::source::test_env::{self, write_exe, EnvGuard};
    use proxima_core::{encode_png, Limits, RgbaImage};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::MutexGuard;
    use tempfile::TempDir;

    struct Harness {
        _tmp: TempDir,
        base: PathBuf,
        socket_path: PathBuf,
        token: String,
        shutdown: Arc<AtomicBool>,
        watch_tx: Option<mpsc::Sender<WatchEvent>>,
        join: Option<thread::JoinHandle<Daemon>>,
        ui_pid_file: PathBuf,
        _env: Vec<EnvGuard>,
        _env_lock: MutexGuard<'static, ()>,
    }

    impl Harness {
        fn trigger_screenshot(&self) {
            self.watch_tx
                .as_ref()
                .expect("watch sender")
                .send(WatchEvent::Screenshot { path: None })
                .expect("send screenshot event");
        }

        fn trigger_screenshot_path(&self, path: PathBuf) {
            self.watch_tx
                .as_ref()
                .expect("watch sender")
                .send(WatchEvent::Screenshot { path: Some(path) })
                .expect("send screenshot path event");
        }

        fn trigger_watcher_unavailable(&self, reason: &str) {
            self.watch_tx
                .as_ref()
                .expect("watch sender")
                .send(WatchEvent::Unavailable {
                    reason: reason.to_owned(),
                })
                .expect("send watcher unavailable event");
        }

        fn stop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(join) = self.join.take() {
                if let Ok(mut daemon) = join.join() {
                    daemon.finish();
                }
            }
        }

        fn wait_ui_pid(&self, timeout: Duration) -> Option<u32> {
            let deadline = Instant::now() + timeout;
            loop {
                if let Ok(text) = fs::read_to_string(&self.ui_pid_file) {
                    if let Ok(pid) = text.trim().parse::<u32>() {
                        return Some(pid);
                    }
                }
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct Client {
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl Client {
        fn connect(path: &Path) -> Self {
            let stream = UnixStream::connect(path).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("read timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .expect("write timeout");
            let writer = stream.try_clone().expect("clone client stream");
            Self {
                reader: BufReader::new(stream),
                writer,
            }
        }

        fn send(&mut self, msg: &ClientMessage) {
            let bytes = serde_json::to_vec(msg).expect("serialize client message");
            self.write_raw(&bytes);
        }

        fn write_raw(&mut self, bytes: &[u8]) {
            self.writer.write_all(bytes).expect("write line");
            self.writer.write_all(b"\n").expect("write newline");
            self.writer.flush().expect("flush");
        }

        fn write_bytes(&mut self, bytes: &[u8]) {
            self.writer.write_all(bytes).expect("write bytes");
            self.writer.flush().expect("flush");
        }

        fn read_message(&mut self) -> ServerMessage {
            loop {
                match ipc::read_line_limited(&mut self.reader, crate::protocol::MAX_IPC_LINE) {
                    LineRead::Line(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        return serde_json::from_str::<ServerMessage>(&line)
                            .unwrap_or_else(|e| panic!("bad server line {line:?}: {e}"));
                    }
                    LineRead::Eof => panic!("server closed connection unexpectedly"),
                    LineRead::TooLong => panic!("server line too long"),
                    LineRead::InvalidUtf8 => panic!("server line invalid utf8"),
                    LineRead::Io(e) => panic!("read from server failed: {e}"),
                }
            }
        }

        /// Returns true when the server closed the connection (EOF/reset).
        fn is_closed(&mut self) -> bool {
            match ipc::read_line_limited(&mut self.reader, crate::protocol::MAX_IPC_LINE) {
                LineRead::Eof | LineRead::Io(_) => true,
                LineRead::Line(line) if line.trim().is_empty() => false,
                other => panic!("expected closed connection, got {other:?}"),
            }
        }
    }

    fn hello_cli(client: &mut Client) {
        client.send(&ClientMessage::Hello {
            id: 0,
            role: ClientRole::Cli,
            token: None,
            version: PROTOCOL_VERSION,
            pid: None,
        });
        match client.read_message() {
            ServerMessage::HelloOk {
                role: ClientRole::Cli,
                ..
            } => {}
            other => panic!("expected CLI hello_ok, got {other:?}"),
        }
    }

    fn hello_ui(client: &mut Client, token: &str) {
        client.send(&ClientMessage::Hello {
            id: 0,
            role: ClientRole::Ui,
            token: Some(token.to_owned()),
            version: PROTOCOL_VERSION,
            pid: None,
        });
        match client.read_message() {
            ServerMessage::HelloOk {
                role: ClientRole::Ui,
                ..
            } => {}
            other => panic!("expected UI hello_ok, got {other:?}"),
        }
    }

    fn expect_ack(client: &mut Client, id: u64, ok: bool) -> ServerMessage {
        let msg = client.read_message();
        match &msg {
            ServerMessage::Ack {
                id: got,
                ok: got_ok,
                ..
            } => {
                assert_eq!(*got, id, "ack id mismatch: {msg:?}");
                assert_eq!(*got_ok, ok, "ack ok mismatch: {msg:?}");
            }
            other => panic!("expected ack id={id}, got {other:?}"),
        }
        msg
    }

    fn query_status(cli: &mut Client, id: u64) -> StatusInfo {
        cli.send(&ClientMessage::Status { id });
        match expect_ack(cli, id, true) {
            ServerMessage::Ack {
                result: Some(value),
                ..
            } => serde_json::from_value(value).expect("status shape"),
            other => panic!("status ack missing result: {other:?}"),
        }
    }

    fn wait_until(mut cond: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if cond() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn start_harness() -> Harness {
        let env_lock = test_env::lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().join("run");
        fs::create_dir(&base).expect("create base");
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).expect("chmod base");

        let ui_pid_file = tmp.path().join("ui.pid");
        let ui_script = write_exe(
            tmp.path(),
            "fake-ui",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 5\n",
                ui_pid_file.display()
            ),
        );
        let niri = write_exe(
            tmp.path(),
            "fake-niri",
            "#!/bin/sh\nprintf '%s\\n' '{\"name\":\"eDP-1\"}'\n",
        );
        let png = encode_png(&RgbaImage::new_blank(2, 2).expect("blank image")).expect("encode");
        let clip = tmp.path().join("clip.png");
        fs::write(&clip, &png).expect("write clip png");
        let paste = write_exe(
            tmp.path(),
            "fake-wl-paste",
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"--list-types\" ]; then\n    printf 'image/png\\n'\n    exit 0\n  fi\ndone\ncat '{}'\n",
                clip.display()
            ),
        );
        let fail_marker = tmp.path().join("fail-copy");
        let wl_copy = write_exe(
            tmp.path(),
            "fake-wl-copy",
            &format!(
                "#!/bin/sh\nif [ -f '{}' ]; then\n  echo 'simulated copy failure' >&2\n  exit 7\nfi\ncat >/dev/null\nexit 0\n",
                fail_marker.display()
            ),
        );
        let envs = vec![
            EnvGuard::set("PROXIMA_NIRI_BIN", niri.as_os_str()),
            EnvGuard::set("PROXIMA_WL_PASTE_BIN", paste.as_os_str()),
            EnvGuard::set("PROXIMA_WL_COPY_BIN", wl_copy.as_os_str()),
            EnvGuard::set("PROXIMA_NO_NOTIFY", "1"),
        ];

        let socket_path = paths::socket_path(&base);
        let listener = UnixListener::bind(&socket_path).expect("bind test socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let (watch_tx, watch_rx) = mpsc::channel::<WatchEvent>();
        let (conn_tx, conn_rx) = mpsc::sync_channel::<ConnEvent>(512);
        let shutdown = Arc::new(AtomicBool::new(false));
        let lock_path = paths::lock_path(&base);
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .expect("open test lock");
        let token = "test-token-0123456789abcdef".to_owned();
        let ui_dir = base.join("ui-test");
        let mut daemon = Daemon {
            base: base.clone(),
            config: Config {
                save_dir: tmp.path().join("saves"),
                screenshot_dir: tmp.path().join("saves"),
                filename_template: "Screenshot from %Y-%m-%d %H-%M-%S.png".to_owned(),
                clipboard_backends: vec!["wl-copy".to_owned()],
                quickshell_clipboard_command: Vec::new(),
                command_timeout: Duration::from_millis(500),
                file_wait_ms: 50,
                limits: Limits::default(),
                ui_command: ui_script.display().to_string(),
                config_path: None,
            },
            ui_dir,
            ui_token: token.clone(),
            ui_child: None,
            ui: None,
            active: None,
            session_delivered: false,
            next_session_id: 1,
            clients: HashMap::new(),
            next_conn_id: 1,
            last_show_ms: None,
            watcher: None,
            recent_self_writes: Vec::new(),
            tray: None,
            tray_rx: None,
            shutdown: Arc::clone(&shutdown),
            conn_tx,
            delivery_retry_at: None,
            delivery_attempts: 0,
            last_reject_log: None,
            _lock: lock,
        };
        let join = thread::Builder::new()
            .name("test-daemon".to_owned())
            .spawn(move || {
                daemon.event_loop(&listener, watch_rx, conn_rx);
                daemon
            })
            .expect("spawn test daemon");

        Harness {
            _tmp: tmp,
            base,
            socket_path,
            token,
            shutdown,
            watch_tx: Some(watch_tx),
            join: Some(join),
            ui_pid_file,
            _env: envs,
            _env_lock: env_lock,
        }
    }

    #[test]
    fn ui_auth_session_delivery_cancel_and_shutdown_closed() {
        let mut h = start_harness();
        let mut ui = Client::connect(&h.socket_path);
        ui.send(&ClientMessage::Hello {
            id: 0,
            role: ClientRole::Ui,
            token: Some("wrong-token".to_owned()),
            version: PROTOCOL_VERSION,
            pid: None,
        });
        match expect_ack(&mut ui, 0, false) {
            ServerMessage::Ack {
                error: Some(error), ..
            } => assert_eq!(error.code, "auth_failed"),
            other => panic!("missing auth error: {other:?}"),
        }
        hello_ui(&mut ui, &h.token);

        let mut cli = Client::connect(&h.socket_path);
        hello_cli(&mut cli);
        let st = query_status(&mut cli, 1);
        assert!(st.ui_connected);
        assert!(!st.session_active);
        assert!(st.session_id.is_none());

        h.trigger_screenshot();
        let session_id = match ui.read_message() {
            ServerMessage::Session { session } => {
                assert_eq!(session.session_id, 1);
                assert_eq!(session.image_width, 2);
                assert_eq!(session.image_height, 2);
                assert_eq!(session.source_kind, crate::protocol::SourceKind::Clipboard);
                assert_eq!(session.source_label, crate::source::CLIPBOARD_LABEL);
                assert_eq!(
                    session.crop,
                    crate::protocol::RectSpec {
                        x: 0,
                        y: 0,
                        w: 2,
                        h: 2
                    }
                );
                session.session_id
            }
            other => panic!("expected session, got {other:?}"),
        };
        let session_dir = paths::session_dir(&h.base, session_id);
        assert!(session_dir.join("source.png").is_file());
        assert_eq!(
            fs::metadata(session_dir.join("source.png"))
                .expect("snapshot meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let ui_pid = h.wait_ui_pid(Duration::from_secs(2)).expect("fake UI pid");
        assert!(Path::new(&format!("/proc/{ui_pid}")).exists());

        ui.send(&ClientMessage::Shown {
            elapsed_ms: Some(1),
        });
        let mut show_id = 2u64;
        assert!(
            wait_until(
                || {
                    let st = query_status(&mut cli, show_id);
                    show_id += 1;
                    st.last_show_ms.is_some() && st.session_active
                },
                Duration::from_secs(2)
            ),
            "daemon never recorded Shown latency"
        );

        // CLI cancel must ack the CLI and broadcast Closed to the UI.
        cli.send(&ClientMessage::Cancel { id: 100 });
        expect_ack(&mut cli, 100, true);
        match cli.read_message() {
            ServerMessage::Closed { reason, .. } => {
                assert_eq!(reason, crate::protocol::CloseReason::Cancelled);
            }
            other => panic!("expected Closed for CLI, got {other:?}"),
        }
        match ui.read_message() {
            ServerMessage::Closed {
                reason, message, ..
            } => {
                assert_eq!(reason, crate::protocol::CloseReason::Cancelled);
                assert!(message.is_some());
            }
            other => panic!("UI must receive Closed for CLI cancel, got {other:?}"),
        }
        assert!(
            !session_dir.exists(),
            "cancelled session dir must be removed"
        );
        let st = query_status(&mut cli, 101);
        assert!(!st.session_active);

        // Open another session, then Quit: CLI gets Ack; finish sends
        // Closed(Shutdown) to the connected UI and drops the session.
        h.trigger_screenshot();
        match ui.read_message() {
            ServerMessage::Session { session } => assert_eq!(session.session_id, 2),
            other => panic!("expected second session, got {other:?}"),
        }
        let second_dir = paths::session_dir(&h.base, 2);
        assert!(second_dir.exists());
        cli.send(&ClientMessage::Quit { id: 102 });
        expect_ack(&mut cli, 102, true);
        h.stop();
        match ui.read_message() {
            ServerMessage::Closed { reason, .. } => {
                assert_eq!(reason, crate::protocol::CloseReason::Shutdown);
            }
            other => panic!("UI must receive Closed(Shutdown), got {other:?}"),
        }
        assert!(
            !second_dir.exists(),
            "shutdown must clean up the active session dir"
        );
        assert!(
            wait_until(
                || !Path::new(&format!("/proc/{ui_pid}")).exists(),
                Duration::from_secs(2)
            ),
            "fake Quickshell child {ui_pid} was not reaped"
        );
    }

    #[test]
    fn ui_disconnect_while_active_cancels_reaps_and_next_session_respawns() {
        let h = start_harness();
        let mut ui = Client::connect(&h.socket_path);
        hello_ui(&mut ui, &h.token);
        h.trigger_screenshot();
        match ui.read_message() {
            ServerMessage::Session { .. } => {}
            other => panic!("expected session, got {other:?}"),
        }
        let first_pid = h.wait_ui_pid(Duration::from_secs(2)).expect("first UI pid");
        assert!(Path::new(&format!("/proc/{first_pid}")).exists());

        drop(ui);
        let mut cli = Client::connect(&h.socket_path);
        hello_cli(&mut cli);
        let mut id = 1u64;
        assert!(
            wait_until(
                || {
                    let st = query_status(&mut cli, id);
                    id += 1;
                    !st.session_active && !st.ui_connected && st.ui_pid.is_none()
                },
                Duration::from_secs(3)
            ),
            "daemon did not clean up after UI disconnect"
        );
        assert!(!paths::session_dir(&h.base, 1).exists());
        assert!(
            wait_until(
                || !Path::new(&format!("/proc/{first_pid}")).exists(),
                Duration::from_secs(2)
            ),
            "Quickshell child {first_pid} was not killed/reaped on UI disconnect"
        );

        // A later screenshot must recover by spawning a fresh UI child.
        h.trigger_screenshot();
        assert!(
            wait_until(
                || {
                    let st = query_status(&mut cli, id);
                    id += 1;
                    st.session_active && st.session_id == Some(2)
                },
                Duration::from_secs(3)
            ),
            "second session was not opened after UI disconnect"
        );
        assert!(paths::session_dir(&h.base, 2).join("source.png").is_file());
        assert!(
            wait_until(
                || {
                    fs::read_to_string(&h.ui_pid_file)
                        .ok()
                        .and_then(|t| t.trim().parse::<u32>().ok())
                        .map(|pid| pid != first_pid)
                        .unwrap_or(false)
                },
                Duration::from_secs(2)
            ),
            "fresh UI process was not spawned for the next session"
        );
        cli.send(&ClientMessage::Cancel { id: id + 1 });
        expect_ack(&mut cli, id + 1, true);
        assert!(!paths::session_dir(&h.base, 2).exists());
    }

    #[test]
    fn replacing_ui_connection_cancels_delivered_session() {
        let h = start_harness();
        let mut ui1 = Client::connect(&h.socket_path);
        hello_ui(&mut ui1, &h.token);
        h.trigger_screenshot();
        match ui1.read_message() {
            ServerMessage::Session { .. } => {}
            other => panic!("expected session on UI1, got {other:?}"),
        }
        let old_dir = paths::session_dir(&h.base, 1);
        assert!(old_dir.exists());

        let mut ui2 = Client::connect(&h.socket_path);
        hello_ui(&mut ui2, &h.token);
        assert!(ui1.is_closed(), "old UI connection must be shut down");

        let mut cli = Client::connect(&h.socket_path);
        hello_cli(&mut cli);
        let mut id = 1u64;
        assert!(
            wait_until(
                || {
                    let st = query_status(&mut cli, id);
                    id += 1;
                    !st.session_active && st.ui_connected
                },
                Duration::from_secs(2)
            ),
            "delivered session must be cancelled when UI is replaced"
        );
        assert!(!old_dir.exists());

        h.trigger_screenshot();
        match ui2.read_message() {
            ServerMessage::Session { session } => assert_eq!(session.session_id, 2),
            other => panic!("new UI did not receive session, got {other:?}"),
        }
        ui2.send(&ClientMessage::Cancel { id: 7 });
        expect_ack(&mut ui2, 7, true);
        match ui2.read_message() {
            ServerMessage::Closed { reason, .. } => {
                assert_eq!(reason, crate::protocol::CloseReason::Cancelled);
            }
            other => panic!("expected Closed, got {other:?}"),
        }
        assert!(!paths::session_dir(&h.base, 2).exists());
    }

    #[test]
    fn rejects_malformed_oversized_and_unauthenticated_messages() {
        let h = start_harness();
        let mut client = Client::connect(&h.socket_path);
        client.send(&ClientMessage::Status { id: 5 });
        match expect_ack(&mut client, 5, false) {
            ServerMessage::Ack {
                error: Some(error), ..
            } => assert_eq!(error.code, "unauthorized"),
            other => panic!("missing unauthorized error: {other:?}"),
        }

        // Blank lines are ignored; malformed JSON yields bad_request id 0 and
        // leaves the connection usable.
        client.write_bytes(b"\n   \n{not json}\n");
        match expect_ack(&mut client, 0, false) {
            ServerMessage::Ack {
                error: Some(error), ..
            } => assert_eq!(error.code, "bad_request"),
            other => panic!("missing bad_request error: {other:?}"),
        }
        hello_cli(&mut client);

        // Version mismatch is refused without authenticating the connection.
        let mut bad_version = Client::connect(&h.socket_path);
        bad_version.send(&ClientMessage::Hello {
            id: 0,
            role: ClientRole::Cli,
            token: None,
            version: PROTOCOL_VERSION + 1,
            pid: None,
        });
        match expect_ack(&mut bad_version, 0, false) {
            ServerMessage::Ack {
                error: Some(error), ..
            } => assert_eq!(error.code, "version_mismatch"),
            other => panic!("missing version error: {other:?}"),
        }

        // Invalid UTF-8 closes after reporting bad_request.
        client.write_bytes(&[0xff, 0xfe, b'\n']);
        match expect_ack(&mut client, 0, false) {
            ServerMessage::Ack {
                error: Some(error), ..
            } => assert_eq!(error.code, "bad_request"),
            other => panic!("missing utf8 error: {other:?}"),
        }
        assert!(client.is_closed());

        // Oversized lines close after reporting line_too_long.
        let mut oversized = Client::connect(&h.socket_path);
        let mut bytes = vec![b'x'; crate::protocol::MAX_IPC_LINE + 16];
        bytes.push(b'\n');
        oversized.write_bytes(&bytes);
        match expect_ack(&mut oversized, 0, false) {
            ServerMessage::Ack {
                error: Some(error), ..
            } => assert_eq!(error.code, "line_too_long"),
            other => panic!("missing too_long error: {other:?}"),
        }
        assert!(oversized.is_closed());
    }

    #[test]
    fn connection_reader_delivers_closed_even_when_queue_is_full() {
        let (client, server) = UnixStream::pair().expect("pair");
        let writer = Arc::new(Mutex::new(server.try_clone().expect("clone server")));
        let (tx, rx) = mpsc::sync_channel::<ConnEvent>(1);
        // Fill the bounded queue before the reader reaches EOF.
        tx.send(ConnEvent::Closed { conn_id: 999 })
            .expect("prefill queue");
        let w = Arc::clone(&writer);
        let join = thread::spawn(move || connection_reader(1, server, w, tx));
        drop(client); // EOF; reader blocks trying to enqueue Closed(1)
        thread::sleep(Duration::from_millis(50));
        match rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first event")
        {
            ConnEvent::Closed { conn_id: 999 } => {}
            other => panic!("unexpected first event: {other:?}"),
        }
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ConnEvent::Closed { conn_id: 1 }) => {}
            Ok(other) => panic!("unexpected second event: {other:?}"),
            Err(e) => panic!("Closed event was lost when queue was full: {e:?}"),
        }
        join.join().expect("reader thread");
    }

    #[test]
    fn instance_lock_is_exclusive_private_and_rejects_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let lock = acquire_instance_lock(base).expect("first lock");
        let mode = fs::metadata(paths::lock_path(base))
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        match acquire_instance_lock(base) {
            Err(DaemonError::AlreadyRunning) => {}
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        drop(lock);
        let lock2 = acquire_instance_lock(base).expect("relock after drop");
        // Pre-existing loose permissions are tightened.
        fs::set_permissions(paths::lock_path(base), fs::Permissions::from_mode(0o644))
            .expect("loosen");
        drop(lock2);
        let _lock3 = acquire_instance_lock(base).expect("relock and tighten");
        let mode = fs::metadata(paths::lock_path(base))
            .expect("lock meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let tmp2 = tempfile::tempdir().expect("tempdir2");
        let outside = tmp2.path().join("outside");
        fs::write(&outside, b"keep").expect("outside");
        std::os::unix::fs::symlink(&outside, paths::lock_path(tmp2.path())).expect("symlink lock");
        match acquire_instance_lock(tmp2.path()) {
            Err(DaemonError::Io(_)) => {}
            other => panic!("expected refusal for symlink lock, got {other:?}"),
        }
        assert_eq!(fs::read(&outside).expect("outside intact"), b"keep");
    }

    #[test]
    fn stale_socket_cleanup_removes_owned_file_or_socket_but_refuses_unsafe_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let sock = paths::socket_path(base);
        fs::write(&sock, b"stale").expect("stale file");
        remove_stale_socket(&sock).expect("removes stale regular file");
        assert!(!sock.exists());

        let listener = UnixListener::bind(&sock).expect("bind socket");
        drop(listener); // leaves the socket inode on disk
        assert!(fs::symlink_metadata(&sock)
            .expect("socket meta")
            .file_type()
            .is_socket());
        remove_stale_socket(&sock).expect("removes stale socket");
        assert!(fs::symlink_metadata(&sock).is_err());

        let outside = base.join("outside");
        fs::write(&outside, b"keep").expect("outside");
        std::os::unix::fs::symlink(&outside, &sock).expect("symlink socket path");
        match remove_stale_socket(&sock) {
            Err(DaemonError::Io(message)) => assert!(message.contains("不是普通文件"), "{message}"),
            other => panic!("expected refusal for symlink socket path, got {other:?}"),
        }
        assert!(fs::symlink_metadata(&sock)
            .expect("link meta")
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&outside).expect("outside intact"), b"keep");
        fs::remove_file(&sock).expect("remove link");

        fs::create_dir(&sock).expect("dir at socket path");
        assert!(remove_stale_socket(&sock).is_err());
        assert!(sock.is_dir());
    }

    #[test]
    fn log_line_sanitizes_newlines_controls_and_caps_length() {
        let tmp = tempfile::tempdir().expect("tempdir");
        log_line(tmp.path(), "a\nb\rc\u{1b}[31m fake");
        let path = tmp.path().join("daemon.log");
        let text = fs::read_to_string(&path).expect("log");
        assert_eq!(
            text.lines().count(),
            1,
            "log injection created extra lines: {text:?}"
        );
        assert!(text.contains("a\\nb\\r"), "{text:?}");
        assert!(text.contains("\\u{1b}"), "{text:?}");
        let mode = fs::metadata(&path).expect("log meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let huge = format!("start\n{}", "x".repeat(100_000));
        log_line(tmp.path(), &huge);
        let text = fs::read_to_string(&path).expect("log2");
        assert_eq!(text.lines().count(), 2);
        assert!(
            text.len() < 16_000,
            "log line was not capped: {} bytes",
            text.len()
        );
    }

    #[test]
    fn copy_and_save_send_ack_then_closed_and_clean_session() {
        let h = start_harness();
        let mut ui = Client::connect(&h.socket_path);
        hello_ui(&mut ui, &h.token);
        h.trigger_screenshot();
        match ui.read_message() {
            ServerMessage::Session { session } => assert_eq!(session.session_id, 1),
            other => panic!("expected session, got {other:?}"),
        }
        let ui_pid = h.wait_ui_pid(Duration::from_secs(2)).expect("UI pid");
        let dir1 = paths::session_dir(&h.base, 1);
        let fail_marker = h.base.parent().expect("tmp root").join("fail-copy");

        // A failed copy preserves the active session and its snapshot.
        fs::write(&fail_marker, b"1").expect("arm copy failure");
        ui.send(&ClientMessage::Copy { id: 9 });
        match ui.read_message() {
            ServerMessage::Ack {
                id: 9,
                ok: false,
                error: Some(error),
                ..
            } => assert_eq!(error.code, "clipboard_failed"),
            other => panic!("expected clipboard_failed, got {other:?}"),
        }
        assert!(dir1.exists(), "failed copy must keep the active session");
        ui.send(&ClientMessage::Status { id: 91 });
        match ui.read_message() {
            ServerMessage::Ack {
                id: 91,
                ok: true,
                result: Some(value),
                ..
            } => {
                let st: StatusInfo = serde_json::from_value(value).expect("status");
                assert!(st.session_active);
                assert_eq!(st.session_id, Some(1));
            }
            other => panic!("expected status ack, got {other:?}"),
        }
        fs::remove_file(&fail_marker).expect("disarm copy failure");

        ui.send(&ClientMessage::Copy { id: 10 });
        match ui.read_message() {
            ServerMessage::Ack {
                id: 10,
                ok: true,
                result: Some(value),
                ..
            } => {
                let ack: crate::protocol::ExportAck =
                    serde_json::from_value(value).expect("export ack");
                assert_eq!(ack.backend.as_deref(), Some("wl-copy"));
                assert!(ack.path.is_none());
            }
            other => panic!("expected copy ack, got {other:?}"),
        }
        match ui.read_message() {
            ServerMessage::Closed {
                reason,
                backend,
                path,
                message,
            } => {
                assert_eq!(reason, crate::protocol::CloseReason::Copied);
                assert_eq!(backend.as_deref(), Some("wl-copy"));
                assert!(path.is_none());
                assert!(message.is_some());
            }
            other => panic!("expected Closed after copy ack, got {other:?}"),
        }
        assert!(!dir1.exists(), "session dir must be removed after copy");

        // A duplicate Copy gets no_session and emits no second Closed.
        ui.send(&ClientMessage::Copy { id: 11 });
        match ui.read_message() {
            ServerMessage::Ack {
                id: 11,
                ok: false,
                error: Some(error),
                ..
            } => assert_eq!(error.code, "no_session"),
            other => panic!("expected no_session, got {other:?}"),
        }
        ui.send(&ClientMessage::Status { id: 12 });
        match ui.read_message() {
            ServerMessage::Ack {
                id: 12,
                ok: true,
                result: Some(value),
                ..
            } => {
                let st: StatusInfo = serde_json::from_value(value).expect("status");
                assert!(!st.session_active);
            }
            other => panic!("expected status ack, got {other:?}"),
        }

        // The warm UI stays alive hidden between sessions.
        h.trigger_screenshot();
        match ui.read_message() {
            ServerMessage::Session { session } => assert_eq!(session.session_id, 2),
            other => panic!("expected second session, got {other:?}"),
        }
        let dir2 = paths::session_dir(&h.base, 2);
        ui.send(&ClientMessage::Save { id: 20 });
        let saved_path = match ui.read_message() {
            ServerMessage::Ack {
                id: 20,
                ok: true,
                result: Some(value),
                ..
            } => {
                let ack: crate::protocol::ExportAck =
                    serde_json::from_value(value).expect("save ack");
                let path = ack.path.expect("save path");
                assert!(ack.backend.is_none());
                assert!(path.starts_with(
                    h.base
                        .parent()
                        .expect("tmp root")
                        .join("saves")
                        .to_str()
                        .expect("utf8")
                ));
                path
            }
            other => panic!("expected save ack, got {other:?}"),
        };
        match ui.read_message() {
            ServerMessage::Closed {
                reason,
                path,
                message,
                ..
            } => {
                assert_eq!(reason, crate::protocol::CloseReason::Saved);
                assert_eq!(path.as_deref(), Some(saved_path.as_str()));
                assert!(message.is_some());
            }
            other => panic!("expected Closed after save ack, got {other:?}"),
        }
        assert!(Path::new(&saved_path).is_file(), "saved file missing");
        assert!(!dir2.exists(), "session dir must be removed after save");
        assert!(
            Path::new(&format!("/proc/{ui_pid}")).exists(),
            "warm UI child must stay alive between sessions"
        );
    }

    #[test]
    fn saved_output_file_event_is_ignored_but_foreign_png_opens() {
        let h = start_harness();
        let mut ui = Client::connect(&h.socket_path);
        hello_ui(&mut ui, &h.token);
        let mut cli = Client::connect(&h.socket_path);
        hello_cli(&mut cli);

        h.trigger_screenshot();
        match ui.read_message() {
            ServerMessage::Session { session } => assert_eq!(session.session_id, 1),
            other => panic!("expected first session, got {other:?}"),
        }
        ui.send(&ClientMessage::Save { id: 10 });
        let saved_path = match ui.read_message() {
            ServerMessage::Ack {
                id: 10,
                ok: true,
                result: Some(value),
                ..
            } => {
                let ack: crate::protocol::ExportAck =
                    serde_json::from_value(value).expect("save ack");
                ack.path.expect("save path")
            }
            other => panic!("expected save ack, got {other:?}"),
        };
        match ui.read_message() {
            ServerMessage::Closed {
                reason: crate::protocol::CloseReason::Saved,
                ..
            } => {}
            other => panic!("expected Closed(Saved), got {other:?}"),
        }

        // Prepare another PNG in the watched directory, then deliver the
        // watcher events the daemon would see: first its own save, then the
        // foreign file. The own event must be ignored, so the session opened
        // is session 2 and comes from the foreign file.
        let saved = PathBuf::from(&saved_path);
        let foreign = saved
            .parent()
            .expect("saved parent")
            .join("foreign-shot.png");
        fs::copy(&saved, &foreign).expect("copy foreign png");
        h.trigger_screenshot_path(saved);
        h.trigger_screenshot_path(foreign);

        match ui.read_message() {
            ServerMessage::Session { session } => {
                assert_eq!(session.session_id, 2);
                assert_eq!(
                    session.source_kind,
                    crate::protocol::SourceKind::ScreenshotFile
                );
                assert_eq!(session.source_label, "foreign-shot.png");
                assert_eq!(session.image_width, 2);
                assert_eq!(session.image_height, 2);
            }
            other => panic!("expected session for foreign png, got {other:?}"),
        }
        let st = query_status(&mut cli, 1);
        assert!(st.session_active);
        assert_eq!(st.session_id, Some(2));
        assert_eq!(st.source_label.as_deref(), Some("foreign-shot.png"));
    }

    #[test]
    fn watcher_unavailable_keeps_daemon_and_manual_capture_alive() {
        let h = start_harness();
        let mut ui = Client::connect(&h.socket_path);
        hello_ui(&mut ui, &h.token);
        let mut cli = Client::connect(&h.socket_path);
        hello_cli(&mut cli);

        h.trigger_watcher_unavailable("inotify 初始化失败");
        h.trigger_screenshot();
        match ui.read_message() {
            ServerMessage::Session { session } => assert_eq!(session.session_id, 1),
            other => panic!("expected session despite watcher failure, got {other:?}"),
        }
        let st = query_status(&mut cli, 1);
        assert!(st.session_active);
        assert!(st.screenshot_dir.as_deref().is_some_and(|d| !d.is_empty()));
    }
}
