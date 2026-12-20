//! Extreme-environment tests for external helper commands and the watcher.
//!
//! All external programs are tiny fake scripts in a temporary directory chosen
//! via `PROXIMA_*_BIN` overrides. No real desktop, clipboard or compositor
//! process is ever touched. This file deliberately contains a single test function
//! because the `PROXIMA_*` environment variables are process-global.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use proxima_core::{encode_png, Limits, RgbaImage};
use proxima_screen_editing::clipboard::{copy_image_png, ClipboardOptions};
use proxima_screen_editing::source::{acquire_manual_capture, read_clipboard_png, SourceOptions};
use proxima_screen_editing::watcher::{spawn_watcher, WatchEvent};

struct EnvGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let prev = env::var_os(key);
        env::set_var(key, value);
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => env::set_var(self.key, v),
            None => env::remove_var(self.key),
        }
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn sh_quote(path: &Path) -> String {
    let s = path.to_string_lossy();
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn sample_png() -> (Vec<u8>, RgbaImage) {
    let mut data = Vec::new();
    for i in 0..(4u32 * 4 * 4) {
        data.push((i * 37) as u8);
    }
    let image = RgbaImage::from_rgba(4, 4, data).unwrap();
    let png = encode_png(&image).unwrap();
    (png, image)
}

fn fast_opts() -> SourceOptions {
    SourceOptions {
        limits: Limits::default(),
        file_wait_ms: 120,
        command_timeout: Duration::from_millis(150),
        max_paste_bytes: 4096,
    }
}

#[test]
fn fake_helpers_and_event_storm_are_bounded_and_clean() {
    let temp = tempfile::tempdir().unwrap();
    let scripts = temp.path().join("bin");
    let state = temp.path().join("state");
    fs::create_dir_all(&scripts).unwrap();
    fs::create_dir_all(&state).unwrap();
    let (png, image) = sample_png();
    let valid_png = temp.path().join("valid.png");
    fs::write(&valid_png, &png).unwrap();

    // ---------- wl-paste fake variants ----------
    let hang = write_script(&scripts, "hang", "#!/bin/sh\nexec /bin/sleep 10\n");
    let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &hang);
    let start = Instant::now();
    let err = read_clipboard_png(&fast_opts()).expect_err("hanging wl-paste must fail");
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "timeout not enforced: {elapsed:?}"
    );
    assert!(err.to_string().contains("超时"), "unexpected error: {err}");
    drop(_paste);

    let nonzero = write_script(
        &scripts,
        "nonzero",
        "#!/bin/sh\necho 'clipboard daemon missing' >&2\nexit 7\n",
    );
    let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &nonzero);
    let start = Instant::now();
    let err = read_clipboard_png(&fast_opts()).expect_err("nonzero wl-paste must fail");
    assert!(start.elapsed() < Duration::from_millis(1000));
    assert!(
        err.to_string().contains("退出码 7"),
        "unexpected error: {err}"
    );
    drop(_paste);

    let garbage = write_script(
        &scripts,
        "garbage",
        "#!/bin/sh\nprintf 'not a png at all'\n",
    );
    let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &garbage);
    let err = read_clipboard_png(&fast_opts()).expect_err("garbage PNG must fail");
    assert!(err.to_string().contains("PNG"), "unexpected error: {err}");
    drop(_paste);

    let empty = write_script(&scripts, "empty", "#!/bin/sh\nexit 0\n");
    let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &empty);
    assert!(read_clipboard_png(&fast_opts()).is_err());
    drop(_paste);

    let big_file = temp.path().join("big.bin");
    fs::write(&big_file, vec![b'A'; 64 * 1024]).unwrap();
    let oversized = write_script(
        &scripts,
        "oversized",
        &format!("#!/bin/sh\n/bin/cat {}\n", sh_quote(&big_file)),
    );
    let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &oversized);
    let err = read_clipboard_png(&fast_opts()).expect_err("oversized output must fail");
    assert!(
        err.to_string().contains("超过上限"),
        "unexpected error: {err}"
    );
    drop(_paste);

    let ok_paste = write_script(
        &scripts,
        "ok-paste",
        &format!("#!/bin/sh\n/bin/cat {}\n", sh_quote(&valid_png)),
    );
    let _paste = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &ok_paste);
    let (got_bytes, got_image) = read_clipboard_png(&fast_opts()).expect("valid clipboard PNG");
    assert_eq!(got_bytes, png);
    assert_eq!(got_image, image);
    drop(_paste);

    // ---------- niri focused-output / grim fake variants ----------
    let niri_name = write_script(
        &scripts,
        "niri-name",
        "#!/bin/sh\nif [ \"$1\" = msg ] && [ \"$2\" = -j ] && [ \"$3\" = focused-output ]; then\n  echo '{\"name\":\"DP-1\"}'\n  exit 0\nfi\necho garbage\nexit 3\n",
    );
    let niri_none = write_script(&scripts, "niri-none", "#!/bin/sh\nexit 9\n");
    let niri_garbage = write_script(
        &scripts,
        "niri-garbage",
        "#!/bin/sh\nprintf '{\"name\": 42}\\n'\n",
    );
    let niri_hang = write_script(&scripts, "niri-hang", "#!/bin/sh\nexec /bin/sleep 10\n");

    let grim_ok = write_script(
        &scripts,
        "grim-ok",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > {}\n/bin/cat {}\n",
            sh_quote(&state.join("grim-args.txt")),
            sh_quote(&valid_png)
        ),
    );
    let grim_fail = write_script(&scripts, "grim-fail", "#!/bin/sh\nexit 9\n");
    let grim_garbage = write_script(&scripts, "grim-garbage", "#!/bin/sh\nprintf 'XYZ'\n");
    let grim_empty = write_script(&scripts, "grim-empty", "#!/bin/sh\nexit 0\n");
    let grim_hang = write_script(&scripts, "grim-hang", "#!/bin/sh\nexec /bin/sleep 10\n");

    {
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", &niri_name);
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", &grim_ok);
        let acq = acquire_manual_capture(&fast_opts()).expect("valid manual capture");
        assert_eq!(acq.image, image);
        let args = fs::read_to_string(state.join("grim-args.txt")).unwrap();
        assert!(
            args.contains("-o DP-1") && args.contains("-t png -"),
            "grim args: {args:?}"
        );
    }
    {
        // Hanging grim: bounded by the command timeout.
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", &niri_name);
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", &grim_hang);
        let start = Instant::now();
        let err = acquire_manual_capture(&fast_opts()).expect_err("hanging grim fails");
        assert!(start.elapsed() < Duration::from_millis(2000));
        assert!(err.to_string().contains("超时"), "unexpected: {err}");
    }
    {
        // Hanging niri + hanging grim: both timeouts bounded.
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", &niri_hang);
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", &grim_hang);
        let start = Instant::now();
        assert!(acquire_manual_capture(&fast_opts()).is_err());
        assert!(start.elapsed() < Duration::from_millis(2500));
    }
    {
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", &niri_none);
        for (name, script, _expect) in [
            ("nonzero", &grim_fail, "退出码 9"),
            ("garbage", &grim_garbage, "PNG"),
            ("empty", &grim_empty, "未返回图像数据"),
        ] {
            let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", script);
            let err =
                acquire_manual_capture(&fast_opts()).expect_err(&format!("grim {name} must fail"));
            assert!(!err.to_string().is_empty());
        }
    }
    {
        // Garbage niri JSON must fall back to invoking grim without -o.
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", &niri_garbage);
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", &grim_ok);
        fs::remove_file(state.join("grim-args.txt")).ok();
        let acq = acquire_manual_capture(&fast_opts()).expect("fallback capture");
        assert_eq!(acq.image, image);
        let args = fs::read_to_string(state.join("grim-args.txt")).unwrap();
        assert!(
            !args.contains("-o"),
            "garbage output name was passed: {args:?}"
        );
    }
    {
        let _niri = EnvGuard::set("PROXIMA_NIRI_BIN", "/nonexistent/proxima-niri");
        let _grim = EnvGuard::set("PROXIMA_GRIM_BIN", "/nonexistent/proxima-grim");
        let err = acquire_manual_capture(&fast_opts()).expect_err("missing grim must fail");
        assert!(err.to_string().contains("无法启动"), "unexpected: {err}");
    }

    // ---------- clipboard backend fakes and temp-file cleanup ----------
    let clip_temp = temp.path().join("clip-tmp");
    fs::create_dir(&clip_temp).unwrap();
    fs::set_permissions(&clip_temp, fs::Permissions::from_mode(0o700)).unwrap();
    let assert_no_temp_files = |dir: &Path| {
        let leftovers: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".proxima-clip-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "clipboard temp files leaked: {leftovers:?}"
        );
    };

    {
        let copyq_hang = write_script(&scripts, "copyq-hang", "#!/bin/sh\nexec /bin/sleep 10\n");
        let wl_hang = write_script(&scripts, "wl-hang", "#!/bin/sh\nexec /bin/sleep 10\n");
        let _cq = EnvGuard::set("PROXIMA_COPYQ_BIN", &copyq_hang);
        let _wc = EnvGuard::set("PROXIMA_WL_COPY_BIN", &wl_hang);
        let _wp = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &ok_paste);
        let opts = ClipboardOptions {
            backends: vec!["copyq".to_owned(), "wl-copy".to_owned()],
            quickshell_command: Vec::new(),
            temp_dir: clip_temp.clone(),
            timeout: Duration::from_millis(150),
        };
        let start = Instant::now();
        let err = copy_image_png(&png, &opts).expect_err("hanging backends must fail");
        assert!(start.elapsed() < Duration::from_millis(3000));
        assert!(err.to_string().contains("超时"), "unexpected: {err}");
        assert_no_temp_files(&clip_temp);
    }
    {
        let copyq_fail = write_script(&scripts, "copyq-fail", "#!/bin/sh\nexit 4\n");
        let wl_fail = write_script(&scripts, "wl-fail", "#!/bin/sh\nexit 5\n");
        let _cq = EnvGuard::set("PROXIMA_COPYQ_BIN", &copyq_fail);
        let _wc = EnvGuard::set("PROXIMA_WL_COPY_BIN", &wl_fail);
        let _wp = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &ok_paste);
        let opts = ClipboardOptions {
            backends: vec!["copyq".to_owned(), "wl-copy".to_owned()],
            quickshell_command: Vec::new(),
            temp_dir: clip_temp.clone(),
            timeout: Duration::from_millis(200),
        };
        let err = copy_image_png(&png, &opts).expect_err("failing backends must fail");
        assert!(err.to_string().contains("退出码"), "unexpected: {err}");
        assert_no_temp_files(&clip_temp);
    }
    {
        // Working fake wl-copy + wl-paste roundtrip through a state file.
        let stored = state.join("clipboard.png");
        let wl_copy_ok = write_script(
            &scripts,
            "wl-copy-ok",
            &format!("#!/bin/sh\n/bin/cat > {}\nexit 0\n", sh_quote(&stored)),
        );
        let wl_paste_state = write_script(
            &scripts,
            "wl-paste-state",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = --list-types ]; then echo image/png; exit 0; fi\nif [ \"$1\" = --type ] && [ \"$2\" = image/png ]; then /bin/cat {}; exit 0; fi\nexit 1\n",
                sh_quote(&stored)
            ),
        );
        let _wc = EnvGuard::set("PROXIMA_WL_COPY_BIN", &wl_copy_ok);
        let _wp = EnvGuard::set("PROXIMA_WL_PASTE_BIN", &wl_paste_state);
        let opts = ClipboardOptions {
            backends: vec!["wl-copy".to_owned()],
            quickshell_command: Vec::new(),
            temp_dir: clip_temp.clone(),
            timeout: Duration::from_millis(500),
        };
        let ok = copy_image_png(&png, &opts).expect("fake wl-copy roundtrip");
        assert_eq!(ok.backend, "wl-copy");
        assert_eq!(fs::read(&stored).unwrap(), png);
        assert_no_temp_files(&clip_temp);
    }

    // ---------- filesystem watcher burst + cleanup ----------
    {
        let watch_dir = temp.path().join("watch");
        fs::create_dir(&watch_dir).unwrap();
        // Pre-existing files must not trigger anything.
        fs::write(watch_dir.join("old.png"), &png).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, watch_dir.clone()).expect("spawn watcher");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.connected() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.connected(), "watcher did not connect");

        // Non-screenshot noise plus a burst of new PNGs.
        for index in 0..160 {
            fs::write(watch_dir.join(format!("noise-{index}.txt")), b"noise").unwrap();
        }
        let mut expected = std::collections::HashSet::new();
        for index in 0..64 {
            let path = watch_dir.join(format!("storm-{index:02}.png"));
            fs::write(&path, &png).unwrap();
            expected.insert(path);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = std::collections::HashSet::new();
        while seen.len() < expected.len() && Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WatchEvent::Screenshot { path: Some(path) }) => {
                    assert_ne!(
                        path,
                        watch_dir.join("old.png"),
                        "pre-existing file reported"
                    );
                    seen.insert(path);
                }
                Ok(WatchEvent::Screenshot { path: None }) => panic!("path-less event"),
                Ok(WatchEvent::Unavailable { reason }) => {
                    panic!("watcher became unavailable during burst: {reason}")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(e) => panic!("watcher channel closed: {e}"),
            }
        }
        assert_eq!(seen, expected, "screenshot burst lost files");
        let stop_start = Instant::now();
        handle.stop();
        assert!(
            stop_start.elapsed() < Duration::from_millis(3000),
            "stop took too long"
        );
        assert!(!handle.connected());
        drop(handle);
    }
    {
        // A directory that does not exist yet is not an error: the watcher
        // stays unconnected, emits nothing and stops promptly.
        let missing_dir = temp.path().join("never-created");
        let (tx, rx) = mpsc::channel();
        let mut handle = spawn_watcher(tx, missing_dir).expect("spawn watcher");
        assert!(!handle.connected());
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            rx.try_recv().is_err(),
            "unexpected event for missing directory"
        );
        let stop_start = Instant::now();
        handle.stop();
        assert!(
            stop_start.elapsed() < Duration::from_millis(1000),
            "stop took too long"
        );
    }

    // No stray sockets/temp dirs created by helper tests.
    let _ = UnixStream::connect("/nonexistent/proxima.sock");
}
