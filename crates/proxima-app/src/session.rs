//! One active editing session: private snapshot, authoritative document state
//! and protocol conversions.

use crate::paths;
use crate::protocol::{
    ActionAck, LimitsView, PointSpec, RectSpec, SessionView, SourceKind, StrokeSpec, SyncState,
};
use crate::source::{AcquiredSource, SourceOrigin};
use proxima_core::{
    extract_theme_default, CoreError, Document, Limits, RectI, RgbColor, Stroke, StrokePoint,
    ThemePalette,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug)]
pub struct Session {
    pub id: u64,
    pub dir: PathBuf,
    pub snapshot_path: PathBuf,
    pub image_url: String,
    pub document: Document,
    pub origin: SourceOrigin,
    pub label: String,
    pub limits: Limits,
    pub output_name: Option<String>,
    /// Native Monet palette derived once from the source screenshot. `None`
    /// only when the image has no sufficiently opaque pixels.
    pub theme: Option<ThemePalette>,
    pub created_at: Instant,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("无法创建会话目录 {path}：{source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("图像状态初始化失败：{0}")]
    Core(#[from] CoreError),
}

impl Session {
    pub fn create(
        base: &Path,
        id: u64,
        acquired: AcquiredSource,
        limits: Limits,
        output_name: Option<String>,
    ) -> Result<Self, SessionError> {
        let dir = paths::session_dir(base, id);
        paths::prepare_private_dir(&paths::sessions_root(base)).map_err(|e| SessionError::Io {
            path: paths::sessions_root(base),
            source: std::io::Error::other(e.to_string()),
        })?;
        paths::prepare_private_dir(&dir).map_err(|e| SessionError::Io {
            path: dir.clone(),
            source: std::io::Error::other(e.to_string()),
        })?;
        let created = Self::create_in_dir(dir.clone(), id, acquired, limits, output_name);
        if created.is_err() {
            // Do not leave a private snapshot directory behind when the
            // document could not be initialised (e.g. limits exceeded).
            let _ = fs::remove_dir_all(&dir);
        }
        created
    }

    fn create_in_dir(
        dir: PathBuf,
        id: u64,
        acquired: AcquiredSource,
        limits: Limits,
        output_name: Option<String>,
    ) -> Result<Self, SessionError> {
        let snapshot_path = dir.join("source.png");
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        let mut file = opts
            .open(&snapshot_path)
            .map_err(|source| SessionError::Io {
                path: snapshot_path.clone(),
                source,
            })?;
        file.write_all(&acquired.png_bytes)
            .and_then(|_| file.flush())
            .map_err(|source| SessionError::Io {
                path: snapshot_path.clone(),
                source,
            })?;
        drop(file);

        let AcquiredSource {
            png_bytes: _,
            image,
            origin,
            label,
        } = acquired;
        let theme = extract_theme_default(&image);
        let document = Document::new(image, limits)?;
        // `Document::new` clamps limits; report the authoritative values so the
        // UI never sees a wider envelope than the backend enforces.
        let limits = document.limits();
        let image_url = paths::file_url(&snapshot_path);
        Ok(Self {
            id,
            dir,
            snapshot_path,
            image_url,
            document,
            origin,
            label,
            limits,
            output_name,
            theme,
            created_at: Instant::now(),
        })
    }

    pub fn source_kind(&self) -> SourceKind {
        match self.origin {
            SourceOrigin::ScreenshotFile { .. } => SourceKind::ScreenshotFile,
            SourceOrigin::Clipboard => SourceKind::Clipboard,
            SourceOrigin::Manual => SourceKind::Manual,
        }
    }

    pub fn view(&self) -> SessionView {
        let img = self.document.image();
        let limits = self.document.limits();
        SessionView {
            session_id: self.id,
            image_url: self.image_url.clone(),
            image_width: img.width(),
            image_height: img.height(),
            output_name: self.output_name.clone(),
            source_kind: self.source_kind(),
            source_label: self.label.clone(),
            crop: rect_to_spec(self.document.crop()),
            limits: LimitsView {
                max_strokes: limits.max_strokes,
                max_points_per_stroke: limits.max_points_per_stroke,
                max_total_points: limits.max_total_points,
                max_stroke_width: limits.max_stroke_width,
            },
            theme: self.theme.clone(),
        }
    }

    pub fn action_ack(&self) -> ActionAck {
        ActionAck {
            can_undo: self.document.can_undo(),
            can_redo: self.document.can_redo(),
            strokes: self.document.stroke_count(),
            crop: rect_to_spec(self.document.crop()),
        }
    }

    pub fn sync_state(&self) -> SyncState {
        let strokes = self
            .document
            .strokes()
            .into_iter()
            .map(|s| StrokeSpec {
                color: s.color.to_hex(),
                width: s.width,
                points: s
                    .points
                    .into_iter()
                    .map(|p| PointSpec { x: p.x, y: p.y })
                    .collect(),
            })
            .collect();
        SyncState {
            crop: rect_to_spec(self.document.crop()),
            strokes,
            can_undo: self.document.can_undo(),
            can_redo: self.document.can_redo(),
        }
    }

    pub fn apply_stroke(&mut self, spec: &StrokeSpec) -> Result<(), CoreError> {
        let color = RgbColor::parse_hex(&spec.color)?;
        if spec.points.is_empty() {
            return Err(CoreError::InvalidStroke("笔迹没有点".to_owned()));
        }
        let points: Vec<StrokePoint> = spec
            .points
            .iter()
            .map(|p| StrokePoint { x: p.x, y: p.y })
            .collect();
        self.document.add_stroke(Stroke {
            color,
            width: spec.width,
            points,
        })
    }

    pub fn apply_crop(&mut self, rect: RectSpec) -> Result<(), CoreError> {
        self.document.set_crop(spec_to_rect(rect))
    }

    pub fn undo(&mut self) -> bool {
        self.document.undo()
    }

    pub fn redo(&mut self) -> bool {
        self.document.redo()
    }

    pub fn render_png(&self) -> Result<Vec<u8>, CoreError> {
        self.document.render_png()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Best effort: private temporary snapshot must not outlive the session.
        if let Err(e) = fs::remove_dir_all(&self.dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "[Proxima-Screen-editing] 清理会话目录失败 {}: {e}",
                    self.dir.display()
                );
            }
        }
    }
}

pub fn rect_to_spec(r: RectI) -> RectSpec {
    RectSpec {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
    }
}

pub fn spec_to_rect(r: RectSpec) -> RectI {
    RectI {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxima_core::{RgbaImage, HARD_MAX_POINTS_PER_STROKE, HARD_MAX_TOTAL_POINTS};
    use std::os::unix::fs::PermissionsExt;

    fn acquired(width: u32, height: u32) -> AcquiredSource {
        AcquiredSource {
            png_bytes: vec![0x89, b'P', b'N', b'G'],
            image: RgbaImage::new_blank(width, height).expect("blank image"),
            origin: SourceOrigin::Manual,
            label: "手动抓屏".to_owned(),
        }
    }

    #[test]
    fn create_persists_private_snapshot_and_view_reports_clamped_limits() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let raw_limits = Limits {
            max_image_pixels: u64::MAX,
            max_image_side: u32::MAX,
            max_png_bytes: usize::MAX,
            max_strokes: 0,
            max_points_per_stroke: usize::MAX,
            max_total_points: 1,
            max_stroke_width: 0.0,
        };
        let session = Session::create(base, 7, acquired(2, 2), raw_limits, None).expect("session");
        let dir = session.dir.clone();
        let snapshot = session.snapshot_path.clone();
        assert_eq!(snapshot, dir.join("source.png"));
        let dir_mode = fs::metadata(&dir).expect("dir meta").permissions().mode() & 0o777;
        let file_mode = fs::metadata(&snapshot)
            .expect("file meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
        assert_eq!(
            fs::read(&snapshot).expect("read snapshot"),
            vec![0x89, b'P', b'N', b'G']
        );
        assert!(session.image_url.starts_with("file://"));

        let view = session.view();
        let doc_limits = session.document.limits();
        assert_eq!(view.limits.max_strokes, doc_limits.max_strokes);
        assert_eq!(view.limits.max_strokes, 1);
        assert_eq!(
            view.limits.max_points_per_stroke,
            HARD_MAX_POINTS_PER_STROKE
        );
        assert_eq!(
            view.limits.max_points_per_stroke,
            doc_limits.max_points_per_stroke
        );
        assert_eq!(view.limits.max_total_points, HARD_MAX_POINTS_PER_STROKE);
        assert_eq!(view.limits.max_total_points, doc_limits.max_total_points);
        assert!(view.limits.max_total_points <= HARD_MAX_TOTAL_POINTS);
        assert_eq!(view.limits.max_stroke_width, doc_limits.max_stroke_width);
        assert_eq!(
            view.limits.max_stroke_width,
            Limits::default().max_stroke_width
        );
        assert_eq!(session.limits, doc_limits);
        assert_eq!(view.image_width, 2);
        assert_eq!(view.image_height, 2);
        assert_eq!(
            view.crop,
            RectSpec {
                x: 0,
                y: 0,
                w: 2,
                h: 2
            }
        );

        drop(session);
        assert!(!dir.exists(), "session directory must be removed on drop");
    }

    #[test]
    fn create_removes_session_directory_when_document_init_fails() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let limits = Limits {
            max_image_side: 1,
            ..Limits::default()
        };
        let err = Session::create(base, 3, acquired(2, 2), limits, None).expect_err("limits");
        assert!(matches!(err, SessionError::Core(_)), "{err:?}");
        assert!(
            !paths::session_dir(base, 3).exists(),
            "failed session must not leave its private directory behind"
        );
        assert!(paths::sessions_root(base).is_dir());
    }

    #[test]
    fn stroke_and_crop_validation_rejects_bad_input_without_mutating_state() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut session = Session::create(tmp.path(), 1, acquired(4, 4), Limits::default(), None)
            .expect("session");
        let bad = StrokeSpec {
            color: "#ff0000".to_owned(),
            width: f32::NAN,
            points: vec![PointSpec { x: 1.0, y: 1.0 }],
        };
        assert!(session.apply_stroke(&bad).is_err());
        assert_eq!(session.document.stroke_count(), 0);
        assert!(!session.document.can_undo());
        let bad_crop = RectSpec {
            x: 10,
            y: 10,
            w: 2,
            h: 2,
        };
        assert!(session.apply_crop(bad_crop).is_err());
        assert_eq!(
            session.document.crop(),
            RectI {
                x: 0,
                y: 0,
                w: 4,
                h: 4
            }
        );
        let good = StrokeSpec {
            color: "#ff0000".to_owned(),
            width: 2.0,
            points: vec![PointSpec { x: 1.0, y: 1.0 }, PointSpec { x: 2.0, y: 2.0 }],
        };
        session.apply_stroke(&good).expect("valid stroke");
        assert_eq!(session.document.stroke_count(), 1);
        assert!(session.sync_state().strokes[0].color == "#ff0000");
    }
}
