//! Adversarial save/snapshot tests: symlink swaps, read-only directories,
//! collision handling, hostile filename templates and temp-file cleanup.
//!
//! All work happens in temporary directories; no clipboard or desktop service
//! is used.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use proxima_screen_editing::save::{
    format_filename, replace_screenshot_file, save_new_file, SaveOptions, MAX_COLLISION_SUFFIX,
};
use proxima_screen_editing::snapshot::{capture_file, verify_file, SnapshotError};

fn sample_png(tag: u8) -> Vec<u8> {
    // Not necessarily a decodable PNG for save tests; save treats bytes opaquely.
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    v.extend_from_slice(&[tag; 32]);
    v
}

fn save_temp_leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".proxima-save-"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn hostile_filename_templates_are_rejected_without_touching_disk() {
    let temp = tempfile::tempdir().unwrap();
    let save_dir = temp.path().join("saves");
    fs::create_dir(&save_dir).unwrap();
    let now = time::OffsetDateTime::from_unix_timestamp(0).unwrap();

    let bad_templates = [
        "",
        "a/b.png",
        "../escape.png",
        "/tmp/abs.png",
        "trailing/",
        "no-extension",
        "x.png/extra",
        "x\0y.png",
        "plain.txt",
        "shot.png %Q",
        "shot.png %",
        "%Y-%m-%d %H:%M:%S",
        "%",
        "dir/../shot.png",
        "shot.png\n",
        "shot.png %Y%%%",
        "shot.png %y",
        "shot.png %c",
    ];
    for tpl in bad_templates {
        let err = format_filename(tpl, now).expect_err(&format!("accepted template {tpl:?}"));
        assert_eq!(err.code(), "template", "template {tpl:?} gave {err:?}");
    }

    // Valid edge templates format deterministically.
    assert_eq!(format_filename(".png", now).unwrap(), ".png");
    assert_eq!(format_filename("..png", now).unwrap(), "..png");
    assert_eq!(format_filename("100%%.png", now).unwrap(), "100%.png");
    assert_eq!(format_filename("%Y%%%m.png", now).unwrap(), "1970%01.png");

    // A template with embedded path separators must not create anything, even
    // via save_new_file.
    let opts = SaveOptions {
        save_dir: save_dir.clone(),
        filename_template: "../escaped.png".to_owned(),
    };
    let err = save_new_file(&sample_png(1), &opts).expect_err("traversal template saved");
    assert_eq!(err.code(), "template");
    assert!(!temp.path().join("escaped.png").exists());
    assert!(fs::read_dir(&save_dir).unwrap().next().is_none());

    // Absurdly long template: must fail or succeed without panicking, and must
    // never leave temp files behind.
    let long_tpl = format!("{}.png", "a".repeat(4096));
    let opts = SaveOptions {
        save_dir: save_dir.clone(),
        filename_template: long_tpl,
    };
    match save_new_file(&sample_png(2), &opts) {
        Ok(out) => {
            assert!(out.path.exists());
            fs::remove_file(&out.path).unwrap();
        }
        Err(e) => {
            assert!(
                matches!(e.code(), "io" | "permission" | "invalid_path" | "template"),
                "unexpected error {e:?}"
            );
        }
    }
    assert!(save_temp_leftovers(&save_dir).is_empty());

    // Invalid save dirs: empty, NUL byte, file, symlink.
    let empty = SaveOptions {
        save_dir: PathBuf::new(),
        filename_template: "shot-%Y.png".to_owned(),
    };
    assert_eq!(
        save_new_file(b"x", &empty).unwrap_err().code(),
        "invalid_path"
    );
    let nul = SaveOptions {
        save_dir: PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/a\0b")),
        filename_template: "shot-%Y.png".to_owned(),
    };
    assert_eq!(
        save_new_file(b"x", &nul).unwrap_err().code(),
        "invalid_path"
    );

    let file = temp.path().join("not-a-dir");
    fs::write(&file, b"x").unwrap();
    let opts = SaveOptions {
        save_dir: file.clone(),
        filename_template: "shot-%Y.png".to_owned(),
    };
    assert!(save_new_file(b"x", &opts).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"x");

    let real_dir = temp.path().join("real-save-dir");
    fs::create_dir(&real_dir).unwrap();
    let link_dir = temp.path().join("link-save-dir");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    let opts = SaveOptions {
        save_dir: link_dir.clone(),
        filename_template: "shot-%Y.png".to_owned(),
    };
    let err = save_new_file(b"x", &opts).expect_err("symlink save dir accepted");
    assert_eq!(err.code(), "invalid_path", "{err:?}");
    assert!(fs::read_dir(&real_dir).unwrap().next().is_none());
}

#[test]
fn save_new_file_collisions_symlinks_and_directories_are_not_overwritten() {
    let temp = tempfile::tempdir().unwrap();
    let save_dir = temp.path().join("saves");
    let opts = SaveOptions {
        save_dir: save_dir.clone(),
        filename_template: "shot-%Y.png".to_owned(),
    };

    let first = save_new_file(&sample_png(1), &opts).expect("first save");
    assert!(!first.replaced);
    assert_eq!(first.path.parent().unwrap(), save_dir.as_path());
    assert_eq!(fs::read(&first.path).unwrap(), sample_png(1));
    let stem = first
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .strip_suffix(".png")
        .unwrap()
        .to_owned();

    let second = save_new_file(&sample_png(2), &opts).expect("second save");
    assert_ne!(second.path, first.path);
    assert_eq!(
        second.path.file_name().unwrap().to_string_lossy(),
        format!("{stem} (2).png")
    );
    assert_eq!(fs::read(&second.path).unwrap(), sample_png(2));
    assert_eq!(fs::read(&first.path).unwrap(), sample_png(1));

    // A symlink occupying the next candidate must not be followed/overwritten.
    let victim = temp.path().join("victim.bin");
    fs::write(&victim, b"do-not-touch").unwrap();
    let occupied = save_dir.join(format!("{stem} (3).png"));
    std::os::unix::fs::symlink(&victim, &occupied).unwrap();
    let third = save_new_file(&sample_png(3), &opts).expect("third save");
    assert_eq!(
        third.path.file_name().unwrap().to_string_lossy(),
        format!("{stem} (4).png")
    );
    assert_eq!(fs::read(&victim).unwrap(), b"do-not-touch");
    assert!(fs::symlink_metadata(&occupied)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&third.path).unwrap(), sample_png(3));

    // A directory occupying the next candidate is also skipped.
    let dir_occupied = save_dir.join(format!("{stem} (5).png"));
    fs::create_dir(&dir_occupied).unwrap();
    let fourth = save_new_file(&sample_png(4), &opts).expect("fourth save");
    assert_eq!(
        fourth.path.file_name().unwrap().to_string_lossy(),
        format!("{stem} (6).png")
    );
    assert!(dir_occupied.is_dir());
    assert_eq!(fs::read(&fourth.path).unwrap(), sample_png(4));

    // Existing files were all preserved with their original contents.
    assert_eq!(fs::read(&first.path).unwrap(), sample_png(1));
    assert_eq!(fs::read(&second.path).unwrap(), sample_png(2));
    assert!(save_temp_leftovers(&save_dir).is_empty());
    // The collision suffix constant still reflects the documented ceiling.
    assert_eq!(MAX_COLLISION_SUFFIX, 9_999);
}

#[test]
fn replace_screenshot_file_rejects_symlink_swap_and_external_changes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.png");
    fs::write(&source, b"original-bytes").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();

    // A symlink source is refused at snapshot time.
    let victim = temp.path().join("victim.png");
    fs::write(&victim, b"victim-bytes").unwrap();
    let link_path = temp.path().join("link.png");
    std::os::unix::fs::symlink(&victim, &link_path).unwrap();
    let err = capture_file(&link_path, 1024).expect_err("symlink snapshot accepted");
    assert!(matches!(err, SnapshotError::Symlink(_)), "{err:?}");

    // External modification invalidates the snapshot.
    let (snapshot, original) = capture_file(&source, 1024).expect("snapshot");
    assert_eq!(original, b"original-bytes");
    fs::write(&source, b"changed-elsewhere").unwrap();
    let err = replace_screenshot_file(b"new-bytes", &source, &snapshot)
        .expect_err("changed source replaced");
    assert_eq!(err.code(), "source_changed");
    assert_eq!(fs::read(&source).unwrap(), b"changed-elsewhere");
    assert!(save_temp_leftovers(temp.path()).is_empty());

    // Restore and snapshot again, then swap the path for a symlink to victim.
    fs::write(&source, b"original-bytes").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    let (snapshot, _) = capture_file(&source, 1024).expect("snapshot 2");
    fs::remove_file(&source).unwrap();
    std::os::unix::fs::symlink(&victim, &source).unwrap();
    let err = replace_screenshot_file(b"attacker", &source, &snapshot)
        .expect_err("symlink swap replaced");
    assert_eq!(err.code(), "source_changed");
    assert_eq!(fs::read(&victim).unwrap(), b"victim-bytes");
    assert!(fs::symlink_metadata(&source)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(save_temp_leftovers(temp.path()).is_empty());

    // Replace the path with a different inode that has identical content.
    fs::remove_file(&source).unwrap();
    fs::write(&source, b"original-bytes").unwrap();
    let err =
        replace_screenshot_file(b"attacker", &source, &snapshot).expect_err("new inode replaced");
    assert_eq!(err.code(), "source_changed");
    assert_eq!(fs::read(&source).unwrap(), b"original-bytes");
    assert!(verify_file(&source, &snapshot, 1024).is_err());

    // A fresh snapshot whose path is replaced by a directory is refused.
    let (snapshot, _) = capture_file(&source, 1024).expect("snapshot 3");
    fs::remove_file(&source).unwrap();
    fs::create_dir(&source).unwrap();
    let err =
        replace_screenshot_file(b"attacker", &source, &snapshot).expect_err("directory replaced");
    assert_eq!(err.code(), "source_changed");
    assert!(source.is_dir());
    fs::remove_dir(&source).unwrap();

    // Oversized source snapshots are rejected with TooLarge.
    fs::write(&source, vec![0u8; 2048]).unwrap();
    let err = capture_file(&source, 1024).expect_err("oversized snapshot accepted");
    assert!(matches!(err, SnapshotError::TooLarge { .. }), "{err:?}");
    // Directories are not regular files.
    let dir = temp.path().join("dir.png");
    fs::create_dir(&dir).unwrap();
    let err = capture_file(&dir, 1024).expect_err("directory snapshot accepted");
    assert!(matches!(err, SnapshotError::NotRegular(_)), "{err:?}");

    // Deleting the source after snapshot is reported as changed.
    fs::write(&source, b"to-delete").unwrap();
    let (snapshot, _) = capture_file(&source, 1024).unwrap();
    fs::remove_file(&source).unwrap();
    let err =
        replace_screenshot_file(b"x", &source, &snapshot).expect_err("deleted source replaced");
    assert_eq!(err.code(), "source_changed");
    assert!(!source.exists());
    assert!(save_temp_leftovers(temp.path()).is_empty());
}

#[test]
fn read_only_directories_fail_gracefully_without_leftovers() {
    if rustix::process::geteuid().as_raw() == 0 {
        eprintln!("skipping read-only directory assertions while running as root");
        return;
    }
    let temp = tempfile::tempdir().unwrap();

    // save_new_file into a read-only directory.
    let ro_save = temp.path().join("ro-save");
    fs::create_dir(&ro_save).unwrap();
    fs::set_permissions(&ro_save, fs::Permissions::from_mode(0o555)).unwrap();
    let opts = SaveOptions {
        save_dir: ro_save.clone(),
        filename_template: "shot-%Y.png".to_owned(),
    };
    let err = save_new_file(&sample_png(9), &opts).expect_err("saved into read-only dir");
    assert!(
        matches!(err.code(), "permission" | "io"),
        "unexpected error: {err:?}"
    );
    let entries: Vec<_> = fs::read_dir(&ro_save)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    fs::set_permissions(&ro_save, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        entries.is_empty(),
        "read-only save dir gained entries: {entries:?}"
    );

    // replace_screenshot_file in a read-only directory keeps the original intact.
    let ro_src_dir = temp.path().join("ro-src");
    fs::create_dir(&ro_src_dir).unwrap();
    let source = ro_src_dir.join("Niri 截图.png");
    fs::write(&source, b"original").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();
    let (snapshot, _) = capture_file(&source, 1024).unwrap();
    fs::set_permissions(&ro_src_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let res = replace_screenshot_file(b"replacement", &source, &snapshot);
    fs::set_permissions(&ro_src_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let err = res.expect_err("replaced inside read-only directory");
    assert!(
        matches!(err.code(), "permission" | "io"),
        "unexpected error: {err:?}"
    );
    assert_eq!(fs::read(&source).unwrap(), b"original");
    let entries: Vec<_> = fs::read_dir(&ro_src_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["Niri 截图.png".to_owned()],
        "leftovers: {entries:?}"
    );
    assert!(save_temp_leftovers(&ro_src_dir).is_empty());

    // Read-only SOURCE FILE in a writable directory: rename works because the
    // directory is writable, and mode is preserved; this documents behaviour.
    let ro_file = temp.path().join("readonly-source.png");
    fs::write(&ro_file, b"original").unwrap();
    fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
    let (snapshot, _) = capture_file(&ro_file, 1024).unwrap();
    let outcome =
        replace_screenshot_file(b"updated", &ro_file, &snapshot).expect("replace read-only file");
    assert!(outcome.replaced);
    assert_eq!(fs::read(&ro_file).unwrap(), b"updated");
    let mode = fs::metadata(&ro_file).unwrap().mode() & 0o7777;
    assert_eq!(mode, 0o444, "mode not preserved");
    assert!(save_temp_leftovers(temp.path()).is_empty());
}
