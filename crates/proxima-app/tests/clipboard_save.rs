//! Integration tests for the public save/config/clipboard APIs.
//!
//! Most tests are hermetic (temp dirs and fake clipboard scripts live in the
//! unit tests). The real clipboard roundtrip test is opt-in because it alters
//! the session clipboard and CopyQ history:
//!
//! ```text
//! PROXIMA_REAL_CLIPBOARD=1 cargo test -p proxima-screen-editing \
//!     --test clipboard_save -- --ignored --nocapture
//! ```
//!
//! It backs up a text clipboard, removes only the history rows whose decoded
//! pixels match the test image, restores the backed-up text, and reports the
//! CopyQ item counts before/after.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::time::Duration;

use proxima_core::{decode_png, Limits, RgbaImage};
use proxima_screen_editing::clipboard::{copy_image_png, ClipboardOptions};
use proxima_screen_editing::config::Config;
use proxima_screen_editing::proc::{self, CmdOutput};
use proxima_screen_editing::save::{replace_screenshot_file, save_new_file, SaveOptions};
use proxima_screen_editing::snapshot::capture_file;

fn sample_png() -> (Vec<u8>, RgbaImage) {
    // 3×2 RGBA with distinct colours, spaces/transparency included.
    let pixels: Vec<u8> = vec![
        255, 0, 0, 255, // red
        0, 255, 0, 255, // green
        0, 0, 255, 255, // blue
        255, 255, 0, 255, // yellow
        0, 255, 255, 128, // half-transparent cyan
        255, 0, 255, 255, // magenta
    ];
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, 3, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&pixels).expect("png data");
    }
    let image = RgbaImage::from_rgba(3, 2, pixels).expect("rgba image");
    (out, image)
}

#[test]
fn config_save_pipeline_uses_configured_directory_and_template() {
    let temp = tempfile::tempdir().unwrap();
    let save_dir = temp.path().join("图片 目录").join("Screenshots");
    let config_path = temp.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "save_dir = {:?}\nfilename_template = \"配置 截图 %Y.png\"\nclipboard_backends = [\"wl-copy\", \"copyq\"]\n",
            save_dir.display().to_string()
        ),
    )
    .unwrap();
    let cfg = Config::from_path(Some(&config_path)).expect("config");
    assert_eq!(cfg.save_dir, save_dir);
    assert_eq!(cfg.clipboard_backends, vec!["wl-copy", "copyq"]);
    assert_eq!(cfg.config_path.as_deref(), Some(config_path.as_path()));

    let opts = SaveOptions {
        save_dir: cfg.save_dir.clone(),
        filename_template: cfg.filename_template.clone(),
    };
    let (png, _) = sample_png();
    let first = save_new_file(&png, &opts).expect("first save");
    assert!(!first.replaced);
    assert!(first.path.exists());
    assert_eq!(fs::read(&first.path).unwrap(), png);
    let name = first.path.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("配置 截图 ") && name.ends_with(".png"));

    // Second save in the same moment (or any later one) must not overwrite.
    let second = save_new_file(&png, &opts).expect("second save");
    assert_ne!(second.path, first.path);
    assert_eq!(fs::read(&first.path).unwrap(), png);
    assert_eq!(fs::read(&second.path).unwrap(), png);
}

#[test]
fn replace_pipeline_preserves_mode_and_rejects_external_changes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("Niri 截图.png");
    fs::write(&source, b"niri-original").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    let (snapshot, original) = capture_file(&source, 1024 * 1024).expect("snapshot");
    assert_eq!(original, b"niri-original");

    let (png, _) = sample_png();
    let outcome = replace_screenshot_file(&png, &source, &snapshot).expect("replace");
    assert!(outcome.replaced);
    assert_eq!(outcome.path, source);
    assert_eq!(fs::read(&source).unwrap(), png);
    assert_eq!(
        fs::symlink_metadata(&source).unwrap().mode() & 0o7777,
        0o640
    );

    // A stale snapshot must not overwrite a file edited externally afterwards.
    fs::write(&source, b"edited-elsewhere").unwrap();
    let err = replace_screenshot_file(b"attacker", &source, &snapshot).unwrap_err();
    assert_eq!(err.code(), "source_changed");
    assert_eq!(fs::read(&source).unwrap(), b"edited-elsewhere");
    assert_eq!(
        fs::read_dir(temp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        vec!["Niri 截图.png".to_owned()]
    );
}

// ---------------- opt-in real clipboard roundtrip ----------------

fn run(program: &str, args: &[&str], stdin: Option<&[u8]>) -> CmdOutput {
    proc::run_command(
        program,
        args,
        stdin,
        Duration::from_secs(10),
        128 * 1024 * 1024,
    )
    .unwrap_or_else(|e| panic!("spawn {program}: {e}"))
}

fn clipboard_types() -> Vec<String> {
    let out = run("wl-paste", &["--list-types"], None);
    if !out.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

fn assert_system_clipboard_pixels(expected: &RgbaImage) {
    let types = clipboard_types();
    assert!(
        types.iter().any(|t| t == "image/png"),
        "wl-paste --list-types lacks image/png: {types:?}"
    );
    let bytes = run("wl-paste", &["--type", "image/png"], None);
    assert!(
        bytes.success(),
        "wl-paste --type image/png failed: {}",
        bytes.summary("wl-paste")
    );
    let decoded = decode_png(&bytes.stdout, &Limits::default()).expect("decode wl-paste PNG");
    assert_eq!(decoded.width(), expected.width());
    assert_eq!(decoded.height(), expected.height());
    assert_eq!(decoded.data(), expected.data(), "wl-paste pixels differ");
}

fn copyq_count() -> u32 {
    let out = run("copyq", &["count"], None);
    assert!(out.success(), "copyq count: {}", out.summary("copyq"));
    out.stdout_text().trim().parse().unwrap_or(0)
}

/// Rows whose stored `image/png` has the same decoded pixels as `expected`.
///
/// CopyQ stores exact bytes for items inserted through its scripting API but
/// re-encodes images captured from an external clipboard owner (`wl-copy`), so
/// candidates are selected by a generous size bound and then compared by
/// decoded pixels.
fn matching_image_rows(expected: &RgbaImage, expected_len: usize) -> Vec<u32> {
    let max_candidate_len = expected_len.saturating_mul(4).saturating_add(4096);
    // One CopyQ script lists every row holding image/png together with its
    // byte length, so we only fetch rows small enough to be our test image.
    let list_script = r#"var n = count(); var out = []; for (var i = 0; i < n; ++i) { var d = getItem(i)["image/png"]; if (d !== undefined) out.push(i + ":" + d.length); } out.join(",")"#;
    let list = run("copyq", &["eval", list_script], None);
    assert!(list.success(), "copyq eval list: {}", list.summary("copyq"));
    let mut rows = Vec::new();
    for entry in list.stdout_text().trim().split(',') {
        let Some((row, len)) = entry.split_once(':') else {
            continue;
        };
        let Ok(row) = row.parse::<u32>() else {
            continue;
        };
        let Ok(len) = len.parse::<usize>() else {
            continue;
        };
        if len > max_candidate_len {
            continue;
        }
        let script = format!(r#"getItem({row})["image/png"]"#);
        let data = run("copyq", &["eval", &script], None);
        if !data.success() {
            continue;
        }
        if let Ok(img) = decode_png(&data.stdout, &Limits::default()) {
            if img.width() == expected.width()
                && img.height() == expected.height()
                && img.data() == expected.data()
            {
                rows.push(row);
            }
        }
    }
    rows
}

fn remove_rows(rows: &[u32]) -> usize {
    let mut removed = 0;
    for &row in rows.iter().rev() {
        let row_s = row.to_string();
        let out = run("copyq", &["remove", &row_s], None);
        if out.success() {
            removed += 1;
        } else {
            eprintln!("WARN: copyq remove {row} failed: {}", out.summary("copyq"));
        }
    }
    removed
}

#[test]
#[ignore = "alters the real clipboard and CopyQ history; run with PROXIMA_REAL_CLIPBOARD=1 --ignored"]
fn real_clipboard_roundtrip_copyq_and_wl_copy() {
    if std::env::var("PROXIMA_REAL_CLIPBOARD").as_deref() != Ok("1") {
        eprintln!("skipped: set PROXIMA_REAL_CLIPBOARD=1 to run the real clipboard test");
        return;
    }
    let temp_root = tempfile::tempdir().expect("tempdir");
    let temp_dir: PathBuf = temp_root.path().join("clip-temp");
    fs::create_dir(&temp_dir).unwrap();
    fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let (png, expected) = sample_png();

    // Back up a text clipboard so it can be restored afterwards.
    let before_types = clipboard_types();
    let backup_text: Option<Vec<u8>> = if before_types.iter().any(|t| t == "text/plain") {
        let out = run("wl-paste", &["--type", "text/plain", "--no-newline"], None);
        out.success().then_some(out.stdout)
    } else {
        None
    };
    let count_before = copyq_count();
    eprintln!(
        "before: copyq_count={count_before}, clipboard_types={before_types:?}, text_backup_len={}",
        backup_text.as_ref().map(|t| t.len()).unwrap_or(0)
    );

    // ---- CopyQ backend ----
    let mut opts = ClipboardOptions {
        backends: vec!["copyq".to_owned()],
        quickshell_command: Vec::new(),
        temp_dir: temp_dir.clone(),
        timeout: Duration::from_secs(5),
    };
    let ok = copy_image_png(&png, &opts).expect("real CopyQ backend");
    assert_eq!(ok.backend, "copyq");
    assert_eq!(ok.message, "已复制到剪贴板（CopyQ）");
    // Library already verified system clipboard + CopyQ clipboard + history
    // row 0 after deleting the temp file; independently re-check here.
    assert!(
        fs::read_dir(&temp_dir).unwrap().next().is_none(),
        "temp dir not empty after CopyQ copy"
    );
    assert_system_clipboard_pixels(&expected);
    let served = run("copyq", &["clipboard", "image/png"], None);
    assert!(
        served.success(),
        "copyq clipboard: {}",
        served.summary("copyq")
    );
    assert_eq!(
        decode_png(&served.stdout, &Limits::default())
            .unwrap()
            .data(),
        expected.data(),
        "copyq clipboard pixels differ"
    );
    let row0 = run("copyq", &["eval", r#"getItem(0)["image/png"]"#], None);
    assert!(
        row0.success(),
        "copyq history row 0: {}",
        row0.summary("copyq")
    );
    assert_eq!(
        decode_png(&row0.stdout, &Limits::default()).unwrap().data(),
        expected.data(),
        "copyq history row 0 pixels differ"
    );
    let count_after_copyq = copyq_count();
    eprintln!("after CopyQ roundtrip: copyq_count={count_after_copyq}");
    // The CopyQ backend must have created a history row at row 0 holding the
    // image (row 0 may have moved only if another process copied concurrently).
    assert!(count_after_copyq >= 1);

    // Remove only rows whose pixels match our sample, then restore the
    // clipboard text before touching wl-copy so CopyQ does not evict items at
    // its maxitems limit if the history is not full.
    let rows = matching_image_rows(&expected, png.len());
    eprintln!("CopyQ test rows after CopyQ roundtrip: {rows:?}");
    let removed_copyq = remove_rows(&rows);
    if let Some(backup) = &backup_text {
        let restore = run("copyq", &["copy", "text/plain", "-"], Some(backup));
        assert!(
            restore.success(),
            "restore via copyq: {}",
            restore.summary("copyq")
        );
        // Let CopyQ's clipboard provider settle before another owner takes the
        // selection; otherwise the freshly started provider can briefly
        // re-assert the restored text over the next copy.
        std::thread::sleep(Duration::from_millis(350));
    }

    // ---- wl-copy backend ----
    opts.backends = vec!["wl-copy".to_owned()];
    let ok = copy_image_png(&png, &opts).expect("real wl-copy backend");
    assert_eq!(ok.backend, "wl-copy");
    assert_eq!(ok.message, "已复制到剪贴板（wl-copy）");
    assert!(
        fs::read_dir(&temp_dir).unwrap().next().is_none(),
        "temp dir not empty after wl-copy copy"
    );
    assert_system_clipboard_pixels(&expected);
    let count_after_wl = copyq_count();
    eprintln!("after wl-copy roundtrip: copyq_count={count_after_wl}");

    // CopyQ monitors the clipboard, so the wl-copy roundtrip may also have
    // produced an image history row (expected per the plan). Remove rows that
    // match our sample pixels and report what was removed.
    let rows = matching_image_rows(&expected, png.len());
    eprintln!("CopyQ test rows after wl-copy roundtrip: {rows:?}");
    let removed_wl = remove_rows(&rows);

    // Restore the backed-up text clipboard (via CopyQ so no extra row is
    // created) and verify it byte-for-byte.
    if let Some(backup) = &backup_text {
        let restore = run("copyq", &["copy", "text/plain", "-"], Some(backup));
        assert!(
            restore.success(),
            "restore via copyq: {}",
            restore.summary("copyq")
        );
        let pasted = run("wl-paste", &["--type", "text/plain", "--no-newline"], None);
        assert!(
            pasted.success(),
            "wl-paste text: {}",
            pasted.summary("wl-paste")
        );
        assert_eq!(&pasted.stdout, backup, "restored clipboard text differs");
    } else {
        eprintln!("WARN: clipboard had no text/plain to back up; clipboard left as image");
    }
    let count_after = copyq_count();
    eprintln!(
        "cleanup: removed rows {removed_copyq} (copyq) + {removed_wl} (after wl-copy); copyq_count before={count_before} after={count_after}; clipboard_restored={}",
        backup_text.is_some()
    );
    assert!(fs::read_dir(&temp_dir).unwrap().next().is_none());
    // Sanity: no test rows remain.
    assert!(
        matching_image_rows(&expected, png.len()).is_empty(),
        "matching test image rows remain in CopyQ history"
    );
}
