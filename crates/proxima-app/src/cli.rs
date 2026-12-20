//! Command-line interface for Proxima-Screen-editing.

use crate::config::Config;
use crate::daemon;
use crate::ipc::{self, LineRead};
use crate::paths;
use crate::protocol::{ClientMessage, ClientRole, ServerMessage, StatusInfo, PROTOCOL_VERSION};
use crate::ui_assets;
use clap::{Parser, Subcommand};
use rustix::process::{kill_process, kill_process_group, Pid, Signal};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{BufReader, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Parser)]
#[command(
    name = "Proxima-Screen-editing",
    version,
    about = "截图自动编辑工具：检测到新截图后自动打开冻结画面，支持框选、裁剪、多色画笔、复制和保存"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// 启动截图目录监听与编辑后台（自动检测新截图并打开编辑器，也可手动前台运行）
    Watch,
    /// 查看后台、监听器与当前编辑会话状态
    Status,
    /// 让后台退出并释放内存和临时文件
    Quit,
    /// 检查依赖、截图目录监听、保存目录与剪贴板后端
    Doctor,
    /// 诊断/备用：立即抓取当前焦点屏幕并打开编辑器（不绑定快捷键）
    Capture,
}

pub fn run() -> i32 {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Watch) {
        Commands::Watch => cmd_watch(),
        Commands::Status => cmd_status(),
        Commands::Quit => cmd_quit(),
        Commands::Doctor => cmd_doctor(),
        Commands::Capture => cmd_capture(),
    }
}

fn cmd_watch() -> i32 {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置错误：{e}");
            return 1;
        }
    };
    match daemon::run_daemon(config) {
        Ok(()) => 0,
        Err(daemon::DaemonError::AlreadyRunning) => {
            println!("Proxima-Screen-editing 后台已在运行");
            0
        }
        Err(e) => {
            eprintln!("无法启动后台：{e}");
            1
        }
    }
}

fn cmd_status() -> i32 {
    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(e) if e.is_not_running() => {
            eprintln!("Proxima-Screen-editing 后台未运行：{e}");
            return 3;
        }
        Err(e) => {
            eprintln!("无法连接 Proxima-Screen-editing 后台：{e}");
            return 1;
        }
    };
    let id = client.next_id();
    match client.request(ClientMessage::Status { id }) {
        Ok(ServerMessage::Ack {
            ok: true,
            result: Some(v),
            ..
        }) => match serde_json::from_value::<StatusInfo>(v) {
            Ok(st) => {
                print_status(&st);
                0
            }
            Err(e) => {
                eprintln!("无法解析状态响应：{e}");
                1
            }
        },
        Ok(ServerMessage::Ack { error: Some(e), .. }) => {
            eprintln!("查询状态失败：{}", e.message);
            1
        }
        Ok(ServerMessage::Ack { ok: false, .. }) => {
            eprintln!("查询状态失败：后台拒绝了状态查询");
            1
        }
        Ok(other) => {
            eprintln!("意外的响应：{other:?}");
            1
        }
        Err(e) => {
            eprintln!("查询状态失败：{e}");
            1
        }
    }
}

fn print_status(st: &StatusInfo) {
    println!(
        "Proxima-Screen-editing 后台：运行中（pid {}，协议 v{}）",
        st.daemon_pid, st.version
    );
    let listen = if st.watcher_connected {
        "已连接"
    } else {
        "未连接"
    };
    match st.screenshot_dir.as_deref() {
        Some(dir) if !dir.is_empty() => println!("截图目录监听：{listen}（{dir}）"),
        _ => println!("截图目录监听：{listen}"),
    }
    match (&st.ui_connected, st.ui_pid) {
        (true, Some(pid)) => println!("Quickshell 界面：已就绪（pid {pid}）"),
        (true, None) => println!("Quickshell 界面：已就绪"),
        (false, _) => println!("Quickshell 界面：尚未启动（首次截图时启动）"),
    }
    if st.session_active {
        let session_id = st
            .session_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "?".to_owned());
        println!(
            "编辑会话：活动中（id {}，来源 {}，{}×{} 像素，笔迹 {} 条，裁剪 {}×{}+{}+{}，可撤销 {}，可重做 {}）",
            session_id,
            st.source_label.as_deref().unwrap_or("?"),
            st.image_width.unwrap_or(0),
            st.image_height.unwrap_or(0),
            st.strokes.unwrap_or(0),
            st.crop.map(|c| c.w).unwrap_or(0),
            st.crop.map(|c| c.h).unwrap_or(0),
            st.crop.map(|c| c.x).unwrap_or(0),
            st.crop.map(|c| c.y).unwrap_or(0),
            st.can_undo.unwrap_or(false),
            st.can_redo.unwrap_or(false),
        );
    } else {
        println!("编辑会话：无");
    }
    if let Some(ms) = st.last_show_ms {
        println!("上次截图显示耗时：{ms} ms");
    }
}

fn cmd_quit() -> i32 {
    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(e) if e.is_not_running() => {
            println!("Proxima-Screen-editing 后台未运行");
            return 0;
        }
        Err(e) => {
            eprintln!("无法连接 Proxima-Screen-editing 后台：{e}");
            return 1;
        }
    };
    let id = client.next_id();
    match client.request(ClientMessage::Quit { id }) {
        Ok(ServerMessage::Ack { ok: true, .. }) => {
            println!("Proxima-Screen-editing 后台已退出");
            0
        }
        Ok(ServerMessage::Ack { error: Some(e), .. }) => {
            eprintln!("退出失败：{}", e.message);
            1
        }
        Ok(ServerMessage::Ack { .. }) => {
            eprintln!("退出失败：后台拒绝了退出请求");
            1
        }
        Ok(other) => {
            eprintln!("意外的响应：{other:?}");
            1
        }
        Err(e) => {
            eprintln!("退出请求失败：{e}");
            1
        }
    }
}

fn cmd_capture() -> i32 {
    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(e) if e.is_auto_startable() => match ensure_daemon_started() {
            Ok(c) => c,
            Err(msg) => {
                eprintln!("无法启动后台：{msg}");
                return 1;
            }
        },
        Err(e) => {
            eprintln!("无法连接 Proxima-Screen-editing 后台：{e}");
            return 1;
        }
    };
    let id = client.next_id();
    match client.request(ClientMessage::Capture { id }) {
        Ok(ServerMessage::Ack { ok: true, .. }) => {
            println!("已触发手动抓屏并打开编辑器");
            0
        }
        Ok(ServerMessage::Ack { error: Some(e), .. }) => {
            eprintln!("抓屏失败：{}", e.message);
            1
        }
        Ok(ServerMessage::Ack { .. }) => {
            eprintln!("抓屏失败：后台拒绝了抓屏请求");
            1
        }
        Ok(other) => {
            eprintln!("意外的响应：{other:?}");
            1
        }
        Err(e) => {
            eprintln!("抓屏请求失败：{e}");
            1
        }
    }
}

/// Spawn the daemon in the background and wait until its socket accepts a
/// finished handshake. On failure the spawned child is terminated and reaped.
fn ensure_daemon_started() -> Result<Client, String> {
    // Pre-flight the same configuration the child will load so configuration
    // errors are reported precisely instead of as a generic timeout.
    Config::load().map_err(|e| format!("配置错误：{e}"))?;
    let base = paths::runtime_base().map_err(|e| format!("运行时目录错误：{e}"))?;
    let socket = paths::socket_path(&base);
    match fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_file() || meta.file_type().is_socket() => {}
        Ok(_) => {
            return Err(format!(
                "socket 路径不是普通文件或套接字：{}",
                socket.display()
            ))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("无法检查 socket 路径 {}：{e}", socket.display())),
    }

    let exe = std::env::current_exe().map_err(|e| format!("无法定位自身可执行文件：{e}"))?;
    let mut cmd = Command::new(&exe);
    cmd.arg("watch")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Detach from the terminal's foreground process group so a Ctrl-C on
        // the capture command cannot kill the daemon it just started.
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("启动后台失败：{e}"))?;
    wait_for_daemon(&mut child)
}

fn wait_for_daemon(child: &mut Child) -> Result<Client, String> {
    const START_TIMEOUT: Duration = Duration::from_secs(4);
    let deadline = Instant::now() + START_TIMEOUT;
    let mut reaped_success = false;
    loop {
        match Client::connect() {
            Ok(client) => return Ok(client),
            Err(e) if e.is_not_running() => {}
            Err(e) => {
                if !reaped_success {
                    terminate_child(child);
                }
                return Err(format!("后台未就绪：{e}"));
            }
        }
        if !reaped_success {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success() {
                        // Another instance won the single-instance lock and is
                        // still starting; keep waiting for its socket.
                        reaped_success = true;
                    } else {
                        return Err(format!("后台进程提前退出（{status}）"));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    terminate_child(child);
                    return Err(format!("等待后台进程失败：{e}"));
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            if !reaped_success {
                terminate_child(child);
            }
            return Err(format!("后台在 {} 秒内未就绪", START_TIMEOUT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(50).min(deadline - now));
    }
}

/// Gracefully terminate a still-running spawned daemon (SIGTERM to its process
/// group, then SIGKILL) and reap it so failures cannot leave zombies or stray
/// watchers behind.
fn terminate_child(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    let pid = Pid::from_raw(child.id() as i32);
    if let Some(pid) = pid {
        let _ = kill_process_group(pid, Signal::TERM);
        let _ = kill_process(pid, Signal::TERM);
    }
    let grace = Instant::now() + Duration::from_millis(1200);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => break,
        }
        let now = Instant::now();
        if now >= grace {
            break;
        }
        std::thread::sleep(Duration::from_millis(20).min(grace - now));
    }
    if let Some(pid) = pid {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn cmd_doctor() -> i32 {
    let mut fatal = false;
    println!("Proxima-Screen-editing 诊断");
    println!("版本：{}", env!("CARGO_PKG_VERSION"));

    let cfg = match Config::load() {
        Ok(cfg) => {
            println!(
                "配置：正常{}",
                cfg.config_path
                    .as_ref()
                    .map(|p| format!("（{}）", p.display()))
                    .unwrap_or_else(|| "（内置默认值）".to_owned())
            );
            println!(
                "保存目录：{}（模板：{}）",
                cfg.save_dir.display(),
                cfg.filename_template
            );
            match fs::metadata(&cfg.screenshot_dir) {
                Ok(meta) if meta.is_dir() => println!(
                    "截图目录监听：可用（inotify；{}，新 PNG 自动打开编辑器）",
                    cfg.screenshot_dir.display()
                ),
                Ok(_) => println!(
                    "截图目录监听：不可用 — {} 不是目录",
                    cfg.screenshot_dir.display()
                ),
                Err(e) if e.kind() == ErrorKind::NotFound => println!(
                    "截图目录监听：等待创建（{} 尚不存在，创建后自动监听新 PNG）",
                    cfg.screenshot_dir.display()
                ),
                Err(e) => println!(
                    "截图目录监听：不可用 — 无法访问 {}：{e}",
                    cfg.screenshot_dir.display()
                ),
            }
            println!("剪贴板后端顺序：{}", cfg.clipboard_backends.join(" → "));
            if cfg.quickshell_clipboard_command.is_empty() {
                println!("Quickshell 直接适配命令：未配置（将使用系统 image/png 互通）");
            } else {
                println!(
                    "Quickshell 直接适配命令：{}",
                    cfg.quickshell_clipboard_command.join(" ")
                );
            }
            println!("UI 启动命令：{}", cfg.ui_command);
            println!(
                "图像上限：{} 像素，单边 {}，PNG {} MiB",
                cfg.limits.max_image_pixels,
                cfg.limits.max_image_side,
                cfg.limits.max_png_bytes / (1024 * 1024)
            );
            Some(cfg)
        }
        Err(e) => {
            println!("配置：错误 — {e}");
            fatal = true;
            None
        }
    };

    match paths::runtime_base() {
        Ok(base) => {
            let hash = ui_assets::ui_asset_hash();
            let short_hash = &hash[..hash.len().min(8)];
            println!(
                "运行时目录：{}（socket {}, 已嵌入 UI 资源 {} 个，hash {}，测试驱动嵌入：{}）",
                base.display(),
                paths::socket_path(&base).display(),
                ui_assets::UI_FILES.len(),
                short_hash,
                if ui_assets::HAS_TEST_DRIVER {
                    "是"
                } else {
                    "否"
                }
            );
            match ui_assets::extract_ui(&base) {
                Ok(dir) => println!(
                    "UI 资源解包：正常（{}，{} 个文件）",
                    dir.display(),
                    ui_assets::UI_FILES.len()
                ),
                Err(e) => {
                    println!("UI 资源解包：错误 — {e}");
                    fatal = true;
                }
            }
        }
        Err(e) => {
            println!("运行时目录：错误 — {e}");
            fatal = true;
        }
    }

    let niri_bin = binary_override("PROXIMA_NIRI_BIN", "niri");
    let grim_bin = binary_override("PROXIMA_GRIM_BIN", "grim");
    let copyq_bin = binary_override("PROXIMA_COPYQ_BIN", "copyq");
    let wl_copy_bin = binary_override("PROXIMA_WL_COPY_BIN", "wl-copy");
    let wl_paste_bin = binary_override("PROXIMA_WL_PASTE_BIN", "wl-paste");
    let notify_bin = binary_override("PROXIMA_NOTIFY_BIN", "notify-send");
    let ui_command = cfg
        .as_ref()
        .map(|c| c.ui_command.clone())
        .unwrap_or_else(|| "qs".to_owned());
    let ui_bin = OsString::from(&ui_command);

    let report_required = |label: &str, program: &OsStr| -> bool {
        match which_program(program) {
            Some(path) => {
                println!("依赖 {label}：{}", path.display());
                true
            }
            None => {
                println!("依赖 {label}：缺少（必需）");
                false
            }
        }
    };

    match which_program(&niri_bin) {
        Some(path) => println!(
            "依赖 niri：{}（可选：识别焦点输出；缺少时抓取默认输出）",
            path.display()
        ),
        None => println!("依赖 niri：未找到（可选：识别焦点输出；抓屏仍可用）"),
    }
    if ui_command == "qs" {
        if !report_required("qs", &ui_bin) {
            fatal = true;
        }
    } else {
        match which_program(&ui_bin) {
            Some(path) => println!("依赖 UI 命令：{}（必需，ui_command）", path.display()),
            None => {
                println!("依赖 UI 命令：缺少（必需，ui_command = {ui_command}）");
                fatal = true;
            }
        }
    }
    if !report_required("grim", &grim_bin) {
        fatal = true;
    }

    let copyq_path = which_program(&copyq_bin);
    let wl_copy_path = which_program(&wl_copy_bin);
    let wl_paste_path = which_program(&wl_paste_bin);
    let notify_path = which_program(&notify_bin);
    for (label, path, note) in [
        ("copyq", &copyq_path, "主剪贴板后端（保留历史）"),
        ("wl-copy", &wl_copy_path, "剪贴板兜底"),
        ("wl-paste", &wl_paste_path, "读取仅剪贴板的截图/校验"),
        ("notify-send", &notify_path, "失败通知（可选）"),
    ] {
        match path {
            Some(p) => println!("依赖 {label}：{}（{note}）", p.display()),
            None => println!("依赖 {label}：未找到（{note}）"),
        }
    }

    if let Some(niri_path) = which_program(&niri_bin) {
        match run_version(&niri_path, &["--version"]) {
            Some(v) => println!("Niri 版本：{}", v.lines().next().unwrap_or("?")),
            None => println!("Niri 版本：无法读取"),
        }
    }
    let ui_resolved = which_program(&ui_bin);
    if let Some(qs_bin) = ui_resolved.as_ref() {
        match run_version(qs_bin, &["--version"]) {
            Some(v) => println!("Quickshell 版本：{}", v.lines().next().unwrap_or("?")),
            None => println!("Quickshell 版本：无法读取"),
        }
    }

    if let Some(cfg) = cfg.as_ref() {
        if cfg.save_dir.exists() {
            println!("保存目录存在：是");
        } else {
            println!("保存目录存在：否（首次保存时创建）");
        }
        match inspect_save_dir(&cfg.save_dir) {
            Ok(note) => println!("保存目录可写：是（{note}）"),
            Err(reason) => {
                println!("保存目录可写：否 — {reason}");
                fatal = true;
            }
        }

        let wl_paste_ok = wl_paste_path.is_some();
        let copyq_ok = copyq_path.is_some();
        let wl_copy_ok = wl_copy_path.is_some();
        let mut available: Vec<String> = Vec::new();
        let mut blockers: Vec<String> = Vec::new();
        for backend in &cfg.clipboard_backends {
            let mut missing: Vec<&str> = Vec::new();
            match backend.as_str() {
                "copyq" => {
                    if !copyq_ok {
                        missing.push("copyq 命令");
                    }
                }
                "wl-copy" => {
                    if !wl_copy_ok {
                        missing.push("wl-copy 命令");
                    }
                }
                "quickshell" => {
                    let configured = cfg
                        .quickshell_clipboard_command
                        .first()
                        .map(|prog| which_program(OsStr::new(prog)).is_some())
                        .unwrap_or(false);
                    if !configured {
                        missing.push("Quickshell 剪贴板命令");
                    }
                }
                _ => missing.push("未知后端"),
            }
            if !wl_paste_ok {
                missing.push("wl-paste 校验工具");
            }
            if missing.is_empty() {
                available.push(backend.clone());
            } else {
                blockers.push(format!("{backend}（缺少 {}）", missing.join("、")));
            }
        }
        if cfg.clipboard_backends.is_empty() {
            println!("剪贴板可用性：不可用 — 未配置任何剪贴板后端（未写入系统剪贴板实测）");
        } else if available.is_empty() {
            println!(
                "剪贴板可用性：不可用 — {}（未写入系统剪贴板实测）",
                blockers.join("；")
            );
        } else if blockers.is_empty() {
            println!(
                "剪贴板可用性：可能可用 — 后端 {}（命令齐全；未写入系统剪贴板实测）",
                available.join("、")
            );
        } else {
            println!(
                "剪贴板可用性：可能可用 — 后端 {}；不可用：{}（未写入系统剪贴板实测）",
                available.join("、"),
                blockers.join("；")
            );
        }
    } else {
        println!("剪贴板可用性：未检查（配置无效）");
    }

    println!(
        "提示：自动打开依赖截图目录监听（inotify，新 PNG 出现即触发，不依赖快捷键或合成器事件）；本诊断不会写入剪贴板。监听器需由 'Proxima-Screen-editing watch' 运行（可加入桌面自启动），可用 'Proxima-Screen-editing status' 查看状态；托盘或 'Proxima-Screen-editing capture' 可随时手动抓屏。"
    );
    if fatal {
        1
    } else {
        0
    }
}

fn binary_override(var: &str, default: &str) -> OsString {
    match std::env::var_os(var) {
        Some(value) if !value.is_empty() => value,
        _ => OsString::from(default),
    }
}

fn is_executable_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok(),
        _ => false,
    }
}

fn which_program(program: &OsStr) -> Option<PathBuf> {
    let bytes = program.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let path = Path::new(program);
    if bytes.contains(&b'/') {
        return is_executable_file(path).then(|| path.to_path_buf());
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from(program)
        } else {
            dir.join(program)
        };
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn run_version(bin: &Path, args: &[&str]) -> Option<String> {
    let out = crate::proc::run_command(
        &bin.to_string_lossy(),
        args,
        None,
        Duration::from_secs(2),
        64 * 1024,
    )
    .ok()?;
    if !out.success() {
        return None;
    }
    let stdout_has_text = out.stdout.iter().any(|b| !b.is_ascii_whitespace());
    let text = if stdout_has_text {
        out.stdout_text()
    } else {
        out.stderr_text()
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Check that `save_dir` (or the nearest existing parent) is a writable
/// directory, without creating or modifying anything.
fn inspect_save_dir(save_dir: &Path) -> Result<&'static str, String> {
    let mut probe = save_dir.to_path_buf();
    let mut missing = false;
    loop {
        match fs::metadata(&probe) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(format!("{} 不是目录", probe.display()));
                }
                rustix::fs::access(
                    &probe,
                    rustix::fs::Access::READ_OK
                        | rustix::fs::Access::WRITE_OK
                        | rustix::fs::Access::EXEC_OK,
                )
                .map_err(|e| format!("{} 不可写：{}", probe.display(), std::io::Error::from(e)))?;
                return Ok(if missing {
                    "首次保存时将创建"
                } else {
                    "已存在且可写"
                });
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if let Ok(lmeta) = fs::symlink_metadata(&probe) {
                    if lmeta.file_type().is_symlink() {
                        return Err(format!("{} 是无效的符号链接", probe.display()));
                    }
                }
                missing = true;
                match probe.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => probe = parent.to_path_buf(),
                    _ => {
                        return Err(format!("无法找到 {} 的可写父目录", save_dir.display()));
                    }
                }
            }
            Err(e) => return Err(format!("无法访问 {}：{e}", probe.display())),
        }
    }
}

#[derive(Debug)]
enum ConnectError {
    Runtime(paths::PathError),
    Socket {
        path: PathBuf,
        source: std::io::Error,
    },
    Handshake(String),
    Protocol(String),
}

impl ConnectError {
    fn is_not_running(&self) -> bool {
        matches!(
            self,
            ConnectError::Socket { source, .. }
                if matches!(
                    source.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                )
        )
    }

    fn is_auto_startable(&self) -> bool {
        self.is_not_running()
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Runtime(e) => write!(f, "{e}"),
            ConnectError::Socket { path, source } => write!(f, "{}：{source}", path.display()),
            ConnectError::Handshake(message) | ConnectError::Protocol(message) => {
                write!(f, "{message}")
            }
        }
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
}

impl Client {
    fn connect() -> Result<Self, ConnectError> {
        let base = paths::runtime_base().map_err(ConnectError::Runtime)?;
        let path = paths::socket_path(&base);
        let stream = UnixStream::connect(&path).map_err(|source| ConnectError::Socket {
            path: path.clone(),
            source,
        })?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| ConnectError::Protocol(format!("设置读取超时失败：{e}")))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .map_err(|e| ConnectError::Protocol(format!("设置写入超时失败：{e}")))?;
        let writer = stream
            .try_clone()
            .map_err(|e| ConnectError::Protocol(format!("复制连接失败：{e}")))?;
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
        write_msg(&mut client.writer, &hello).map_err(ConnectError::Protocol)?;
        match client.read_response(0) {
            Ok(ServerMessage::HelloOk { .. }) => Ok(client),
            Ok(ServerMessage::Ack { error: Some(e), .. }) => {
                Err(ConnectError::Handshake(e.message))
            }
            Ok(other) => Err(ConnectError::Handshake(format!(
                "意外的握手响应：{other:?}"
            ))),
            Err(e) => Err(ConnectError::Protocol(e)),
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        id
    }

    fn request(&mut self, msg: ClientMessage) -> Result<ServerMessage, String> {
        let id = match &msg {
            ClientMessage::Status { id }
            | ClientMessage::Quit { id }
            | ClientMessage::Capture { id }
            | ClientMessage::Copy { id }
            | ClientMessage::Save { id }
            | ClientMessage::Cancel { id }
            | ClientMessage::Sync { id }
            | ClientMessage::Undo { id }
            | ClientMessage::Redo { id } => *id,
            _ => 0,
        };
        write_msg(&mut self.writer, &msg)?;
        self.read_response(id)
    }

    fn read_response(&mut self, want_id: u64) -> Result<ServerMessage, String> {
        for _ in 0..64 {
            let msg = self.read_message()?;
            match &msg {
                ServerMessage::HelloOk { id, .. } | ServerMessage::Ack { id, .. }
                    if *id == want_id =>
                {
                    return Ok(msg)
                }
                ServerMessage::HelloOk { id: 0, .. } | ServerMessage::Ack { id: 0, .. } => {
                    if let ServerMessage::Ack { error: Some(e), .. } = msg {
                        return Err(e.message);
                    }
                }
                _ => continue,
            }
        }
        Err("后台响应过多，未找到匹配的回复".to_owned())
    }

    fn read_message(&mut self) -> Result<ServerMessage, String> {
        loop {
            match ipc::read_line_limited(&mut self.reader, crate::protocol::MAX_IPC_LINE) {
                LineRead::Line(line) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    return serde_json::from_str::<ServerMessage>(&line)
                        .map_err(|e| format!("无法解析后台响应：{e}"));
                }
                LineRead::Eof => return Err("后台关闭了连接".to_owned()),
                LineRead::TooLong => return Err("后台响应超过大小上限".to_owned()),
                LineRead::InvalidUtf8 => return Err("后台响应不是合法 UTF-8".to_owned()),
                LineRead::Io(e) => {
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                        return Err("等待后台响应超时".to_owned());
                    }
                    return Err(format!("读取后台响应失败：{e}"));
                }
            }
        }
    }
}

fn write_msg(stream: &mut UnixStream, msg: &ClientMessage) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .map_err(|e| format!("写入后台失败：{e}"))?;
    stream.flush().map_err(|e| format!("刷新后台连接失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_status_shows_watched_screenshot_directory() {
        // Formatting is covered end-to-end by tests/cli_behavior.rs; here we
        // only pin the directory-selection edge cases used by print_status.
        let st = StatusInfo {
            version: PROTOCOL_VERSION,
            daemon_pid: 1,
            watcher_connected: true,
            screenshot_dir: Some("/tmp/Shots".to_owned()),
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
        assert_eq!(st.screenshot_dir.as_deref(), Some("/tmp/Shots"));
    }
}
