//! Authoritative edit state with undo/redo.

use crate::geometry::normalize_crop;
use crate::{CoreError, Limits, RectI, RgbaImage, Stroke};

#[derive(Debug, Clone)]
enum Op {
    AddStroke(Stroke),
    SetCrop { from: RectI, to: RectI },
}

/// Holds the decoded source image, current crop, active strokes and history.
#[derive(Debug, Clone)]
pub struct Document {
    image: RgbaImage,
    crop: RectI,
    limits: Limits,
    active: Vec<Stroke>,
    active_points: usize,
    undo_stack: Vec<Op>,
    redo_stack: Vec<Op>,
}

impl Document {
    /// Create a document for `image`, enforcing `limits` clamped into the hard
    /// safety envelope. The initial crop covers the full image.
    pub fn new(image: RgbaImage, limits: Limits) -> Result<Self, CoreError> {
        let limits = limits.clamped();
        let width = image.width();
        let height = image.height();
        if width == 0 || height == 0 {
            return Err(CoreError::InvalidImage("图像尺寸不能为 0".to_owned()));
        }
        if width > limits.max_image_side || height > limits.max_image_side {
            return Err(CoreError::LimitsExceeded(format!(
                "图像尺寸 {width}×{height} 超过单边上限 {} 像素",
                limits.max_image_side
            )));
        }
        let pixels = u64::from(width) * u64::from(height);
        if pixels > limits.max_image_pixels {
            return Err(CoreError::LimitsExceeded(format!(
                "图像像素数 {pixels} 超过上限 {}",
                limits.max_image_pixels
            )));
        }
        let crop = RectI::full(width, height)
            .ok_or_else(|| CoreError::InvalidImage("图像尺寸不能为 0".to_owned()))?;
        Ok(Self {
            image,
            crop,
            limits,
            active: Vec::new(),
            active_points: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        })
    }

    pub fn image(&self) -> &RgbaImage {
        &self.image
    }

    pub fn crop(&self) -> RectI {
        self.crop
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn add_stroke(&mut self, stroke: Stroke) -> Result<(), CoreError> {
        let points = stroke.validate(&self.limits)?;
        if self.active.len() >= self.limits.max_strokes {
            return Err(CoreError::LimitsExceeded(format!(
                "笔迹数量已达到上限 {}",
                self.limits.max_strokes
            )));
        }
        let total = self
            .active_points
            .checked_add(points)
            .ok_or_else(|| CoreError::LimitsExceeded("笔迹总点数溢出".to_owned()))?;
        if total > self.limits.max_total_points {
            return Err(CoreError::LimitsExceeded(format!(
                "笔迹总点数 {total} 超过上限 {}",
                self.limits.max_total_points
            )));
        }
        self.active.push(stroke.clone());
        self.active_points = total;
        self.undo_stack.push(Op::AddStroke(stroke));
        self.redo_stack.clear();
        Ok(())
    }

    /// Clamp and set the crop rectangle. No-op crops do not add a history entry.
    pub fn set_crop(&mut self, crop: RectI) -> Result<(), CoreError> {
        let normalized = normalize_crop(crop, self.image.width(), self.image.height())?;
        if normalized == self.crop {
            return Ok(());
        }
        let from = self.crop;
        self.crop = normalized;
        self.undo_stack.push(Op::SetCrop {
            from,
            to: normalized,
        });
        self.redo_stack.clear();
        Ok(())
    }

    pub fn undo(&mut self) -> bool {
        let Some(op) = self.undo_stack.pop() else {
            return false;
        };
        match op {
            Op::AddStroke(_) => {
                if let Some(removed) = self.active.pop() {
                    self.active_points = self.active_points.saturating_sub(removed.points.len());
                    self.redo_stack.push(Op::AddStroke(removed));
                }
            }
            Op::SetCrop { from, to } => {
                self.crop = from;
                self.redo_stack.push(Op::SetCrop { from, to });
            }
        }
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(op) = self.redo_stack.pop() else {
            return false;
        };
        match op {
            Op::AddStroke(stroke) => {
                self.active_points = self.active_points.saturating_add(stroke.points.len());
                self.active.push(stroke.clone());
                self.undo_stack.push(Op::AddStroke(stroke));
            }
            Op::SetCrop { from, to } => {
                self.crop = to;
                self.undo_stack.push(Op::SetCrop { from, to });
            }
        }
        true
    }

    pub fn strokes(&self) -> Vec<Stroke> {
        self.active.clone()
    }

    pub fn stroke_count(&self) -> usize {
        self.active.len()
    }

    pub fn total_points(&self) -> usize {
        self.active_points
    }

    pub fn render(&self) -> Result<RgbaImage, CoreError> {
        crate::render_cropped(&self.image, self.crop, &self.active)
    }

    pub fn render_png(&self) -> Result<Vec<u8>, CoreError> {
        let image = self.render()?;
        crate::encode_png(&image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stroke::{RgbColor, StrokePoint};
    use crate::{decode_png, render_cropped};
    use proptest::prelude::*;

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> RgbaImage {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            data.extend_from_slice(&pixel);
        }
        RgbaImage::from_rgba(width, height, data).unwrap()
    }

    fn red() -> RgbColor {
        RgbColor { r: 255, g: 0, b: 0 }
    }

    fn blue() -> RgbColor {
        RgbColor { r: 0, g: 0, b: 255 }
    }

    fn pt(x: f32, y: f32) -> StrokePoint {
        StrokePoint { x, y }
    }

    fn stroke(color: RgbColor, width: f32, points: Vec<StrokePoint>) -> Stroke {
        Stroke {
            color,
            width,
            points,
        }
    }

    fn rect(x: u32, y: u32, w: u32, h: u32) -> RectI {
        RectI { x, y, w, h }
    }

    fn small_limits() -> Limits {
        Limits {
            max_strokes: 2,
            max_points_per_stroke: 3,
            max_total_points: 4,
            max_stroke_width: 16.0,
            ..Limits::default()
        }
    }

    #[test]
    fn new_sets_full_crop_and_clamps_limits() {
        let image = solid(10, 8, [1, 2, 3, 255]);
        let doc = Document::new(image, Limits::default()).unwrap();
        assert_eq!(doc.crop(), rect(0, 0, 10, 8));
        assert_eq!(doc.limits(), Limits::default().clamped());
        assert_eq!(doc.stroke_count(), 0);
        assert_eq!(doc.total_points(), 0);
        assert!(!doc.can_undo());
        assert!(!doc.can_redo());

        // Unclamped configuration is sanitised on construction.
        let doc = Document::new(
            solid(2, 2, [0, 0, 0, 255]),
            Limits {
                max_strokes: 0,
                max_points_per_stroke: 0,
                max_total_points: 0,
                ..Limits::default()
            },
        )
        .unwrap();
        let lim = doc.limits();
        assert_eq!(lim.max_strokes, 1);
        assert_eq!(lim.max_points_per_stroke, 1);
        assert_eq!(lim.max_total_points, 1);
    }

    #[test]
    fn new_enforces_image_limits() {
        let image = solid(8, 8, [0, 0, 0, 255]);
        let too_small_pixels = Limits {
            max_image_pixels: 63,
            ..Limits::default()
        };
        assert!(matches!(
            Document::new(image.clone(), too_small_pixels),
            Err(CoreError::LimitsExceeded(_))
        ));
        let too_small_side = Limits {
            max_image_side: 7,
            ..Limits::default()
        };
        assert!(matches!(
            Document::new(image.clone(), too_small_side),
            Err(CoreError::LimitsExceeded(_))
        ));
        let exact = Limits {
            max_image_pixels: 64,
            max_image_side: 8,
            ..Limits::default()
        };
        assert!(Document::new(image, exact).is_ok());

        // Hard caps cannot be bypassed via configuration.
        let loose = Limits {
            max_image_pixels: u64::MAX,
            max_image_side: u32::MAX,
            ..Limits::default()
        };
        let oversized = solid(32_769, 1, [0, 0, 0, 255]);
        assert!(matches!(
            Document::new(oversized, loose),
            Err(CoreError::LimitsExceeded(_))
        ));
    }

    #[test]
    fn add_stroke_validates_and_tracks_points() {
        let mut doc = Document::new(solid(16, 16, [255, 255, 255, 255]), small_limits()).unwrap();

        let a = stroke(red(), 4.0, vec![pt(1.0, 1.0), pt(2.0, 2.0)]);
        let b = stroke(blue(), 4.0, vec![pt(3.0, 3.0), pt(4.0, 4.0)]);
        doc.add_stroke(a.clone()).unwrap();
        assert_eq!(doc.stroke_count(), 1);
        assert_eq!(doc.total_points(), 2);
        assert!(doc.can_undo());
        assert!(!doc.can_redo());
        doc.add_stroke(b.clone()).unwrap();
        assert_eq!(doc.stroke_count(), 2);
        assert_eq!(doc.total_points(), 4);
        assert_eq!(doc.strokes(), vec![a, b]);

        // Stroke count limit.
        let c = stroke(red(), 4.0, vec![pt(5.0, 5.0)]);
        assert!(matches!(
            doc.add_stroke(c),
            Err(CoreError::LimitsExceeded(_))
        ));
        assert_eq!(doc.stroke_count(), 2);
        assert_eq!(doc.total_points(), 4);

        // Validation errors leave state intact.
        let bad_empty = stroke(red(), 4.0, Vec::new());
        assert!(matches!(
            doc.add_stroke(bad_empty),
            Err(CoreError::InvalidStroke(_))
        ));
        let bad_width = stroke(red(), 0.0, vec![pt(1.0, 1.0)]);
        assert!(matches!(
            doc.add_stroke(bad_width),
            Err(CoreError::InvalidStroke(_))
        ));
        let wide = stroke(red(), 17.0, vec![pt(1.0, 1.0)]);
        assert!(matches!(
            doc.add_stroke(wide),
            Err(CoreError::LimitsExceeded(_))
        ));
        let bad_coord = stroke(red(), 4.0, vec![pt(f32::NAN, 0.0)]);
        assert!(matches!(
            doc.add_stroke(bad_coord),
            Err(CoreError::InvalidStroke(_))
        ));
        let too_many = stroke(
            red(),
            4.0,
            vec![pt(0.0, 0.0), pt(1.0, 1.0), pt(2.0, 2.0), pt(3.0, 3.0)],
        );
        assert!(matches!(
            doc.add_stroke(too_many),
            Err(CoreError::LimitsExceeded(_))
        ));
        assert_eq!(doc.stroke_count(), 2);
        assert_eq!(doc.total_points(), 4);
    }

    #[test]
    fn add_stroke_enforces_total_points_limit() {
        let limits = Limits {
            max_strokes: 10,
            max_points_per_stroke: 3,
            max_total_points: 5,
            ..Limits::default()
        };
        let mut doc = Document::new(solid(8, 8, [0, 0, 0, 255]), limits).unwrap();
        doc.add_stroke(stroke(red(), 2.0, vec![pt(0.0, 0.0); 3]))
            .unwrap();
        let err = doc
            .add_stroke(stroke(red(), 2.0, vec![pt(0.0, 0.0); 3]))
            .unwrap_err();
        assert!(matches!(err, CoreError::LimitsExceeded(_)));
        assert_eq!(doc.stroke_count(), 1);
        assert_eq!(doc.total_points(), 3);
        // Exactly reaching the cap is allowed.
        doc.add_stroke(stroke(red(), 2.0, vec![pt(0.0, 0.0); 2]))
            .unwrap();
        assert_eq!(doc.total_points(), 5);
    }

    #[test]
    fn set_crop_normalizes_and_ignores_noops() {
        let mut doc = Document::new(solid(10, 10, [0, 0, 0, 255]), Limits::default()).unwrap();
        // A crop touching the right/bottom edge.
        doc.set_crop(rect(2, 3, 8, 7)).unwrap();
        assert_eq!(doc.crop(), rect(2, 3, 8, 7));
        assert!(doc.can_undo());

        // Same crop again: no history entry.
        doc.set_crop(rect(2, 3, 8, 7)).unwrap();
        // Overhanging rectangle normalizes to the same crop: also a no-op.
        doc.set_crop(rect(2, 3, 50, 60)).unwrap();
        assert_eq!(doc.crop(), rect(2, 3, 8, 7));

        // A single undo returns all the way to the full image.
        assert!(doc.undo());
        assert_eq!(doc.crop(), rect(0, 0, 10, 10));
        assert!(!doc.undo());

        // Invalid crop: error and unchanged state (including the redo branch).
        let err = doc.set_crop(rect(10, 0, 5, 5)).unwrap_err();
        assert!(matches!(err, CoreError::InvalidCrop(_)));
        assert_eq!(doc.crop(), rect(0, 0, 10, 10));
        assert!(!doc.can_undo());
        assert!(doc.can_redo());
    }

    #[test]
    fn set_crop_records_previous_crop_for_undo_redo() {
        let mut doc = Document::new(solid(100, 80, [0, 0, 0, 255]), Limits::default()).unwrap();
        doc.set_crop(rect(10, 10, 40, 40)).unwrap();
        doc.set_crop(rect(20, 20, 10, 10)).unwrap();
        assert_eq!(doc.crop(), rect(20, 20, 10, 10));

        assert!(doc.undo());
        assert_eq!(doc.crop(), rect(10, 10, 40, 40));
        assert!(doc.undo());
        assert_eq!(doc.crop(), rect(0, 0, 100, 80));
        assert!(!doc.undo());

        assert!(doc.redo());
        assert_eq!(doc.crop(), rect(10, 10, 40, 40));
        assert!(doc.redo());
        assert_eq!(doc.crop(), rect(20, 20, 10, 10));
        assert!(!doc.redo());
    }

    #[test]
    fn new_action_clears_redo_stack() {
        let mut doc = Document::new(solid(20, 20, [0, 0, 0, 255]), Limits::default()).unwrap();
        doc.add_stroke(stroke(red(), 2.0, vec![pt(5.0, 5.0)]))
            .unwrap();
        doc.set_crop(rect(0, 0, 10, 10)).unwrap();
        assert!(doc.undo());
        assert!(doc.can_redo());

        // Adding a stroke after undo discards the redo branch (the crop).
        doc.add_stroke(stroke(blue(), 2.0, vec![pt(6.0, 6.0)]))
            .unwrap();
        assert!(!doc.can_redo());
        assert_eq!(doc.stroke_count(), 2);
        assert_eq!(doc.crop(), rect(0, 0, 20, 20));

        // Redo stack was cleared; undo pops the new stroke, then the first
        // stroke. The earlier crop change had already been undone, so the
        // crop stays full.
        assert!(doc.undo());
        assert_eq!(doc.stroke_count(), 1);
        assert_eq!(doc.strokes()[0].color, red());
        assert_eq!(doc.crop(), rect(0, 0, 20, 20));
        assert!(doc.undo());
        assert_eq!(doc.stroke_count(), 0);
        assert_eq!(doc.crop(), rect(0, 0, 20, 20));
        assert!(!doc.undo());
        assert!(doc.can_redo());
    }

    #[test]
    fn mixed_undo_redo_restores_crop_and_strokes() {
        let mut doc =
            Document::new(solid(50, 50, [255, 255, 255, 255]), Limits::default()).unwrap();
        let a = stroke(red(), 4.0, vec![pt(10.0, 10.0), pt(12.0, 10.0)]);
        let b = stroke(blue(), 6.0, vec![pt(30.0, 30.0)]);
        doc.add_stroke(a.clone()).unwrap();
        doc.set_crop(rect(5, 5, 20, 20)).unwrap();
        doc.add_stroke(b.clone()).unwrap();

        assert_eq!(doc.stroke_count(), 2);
        assert_eq!(doc.crop(), rect(5, 5, 20, 20));

        // Undo AddStroke b -> b removed, crop stays.
        assert!(doc.undo());
        assert_eq!(doc.strokes(), vec![a.clone()]);
        assert_eq!(doc.crop(), rect(5, 5, 20, 20));
        assert_eq!(doc.total_points(), 2);

        // Undo SetCrop -> crop restored, a still active.
        assert!(doc.undo());
        assert_eq!(doc.strokes(), vec![a.clone()]);
        assert_eq!(doc.crop(), rect(0, 0, 50, 50));
        assert_eq!(doc.total_points(), 2);

        // Undo AddStroke a -> empty.
        assert!(doc.undo());
        assert_eq!(doc.strokes(), Vec::new());
        assert_eq!(doc.total_points(), 0);
        assert!(!doc.can_undo());
        assert!(doc.can_redo());

        // Redo everything back.
        assert!(doc.redo());
        assert_eq!(doc.strokes(), vec![a.clone()]);
        assert_eq!(doc.crop(), rect(0, 0, 50, 50));
        assert!(doc.redo());
        assert_eq!(doc.strokes(), vec![a.clone()]);
        assert_eq!(doc.crop(), rect(5, 5, 20, 20));
        assert!(doc.redo());
        assert_eq!(doc.strokes(), vec![a.clone(), b]);
        assert_eq!(doc.crop(), rect(5, 5, 20, 20));
        assert_eq!(doc.total_points(), 3);
        assert!(!doc.can_redo());
    }

    #[test]
    fn undo_redo_with_empty_history_is_false() {
        let mut doc = Document::new(solid(4, 4, [0, 0, 0, 255]), Limits::default()).unwrap();
        assert!(!doc.undo());
        assert!(!doc.redo());
        assert_eq!(doc.crop(), rect(0, 0, 4, 4));
    }

    #[test]
    fn crop_does_not_discard_strokes_and_extension_restores_them() {
        let mut doc =
            Document::new(solid(100, 100, [255, 255, 255, 255]), Limits::default()).unwrap();
        // Dot at (80, 80).
        doc.add_stroke(stroke(red(), 8.0, vec![pt(80.0, 80.0)]))
            .unwrap();
        doc.set_crop(rect(0, 0, 50, 50)).unwrap();
        let cropped = doc.render().unwrap();
        assert_eq!(cropped.width(), 50);
        assert_eq!(cropped.height(), 50);
        assert_eq!(cropped.pixel(80, 80), None);
        assert_eq!(cropped.pixel(25, 25), Some([255, 255, 255, 255]));

        // Extend crop: the stroke is still active and appears again.
        doc.set_crop(rect(0, 0, 100, 100)).unwrap();
        let full = doc.render().unwrap();
        assert_eq!(full.width(), 100);
        assert_eq!(full.pixel(80, 80), Some([255, 0, 0, 255]));

        // Undo the extension -> back to 50x50; stroke still exists.
        assert!(doc.undo());
        assert_eq!(doc.crop(), rect(0, 0, 50, 50));
        assert_eq!(doc.stroke_count(), 1);
    }

    #[test]
    fn render_matches_render_cropped_and_png_roundtrips() {
        let mut doc = Document::new(solid(40, 30, [10, 20, 30, 128]), Limits::default()).unwrap();
        let s1 = stroke(red(), 5.0, vec![pt(5.0, 5.0)]);
        let s2 = stroke(
            blue(),
            3.0,
            vec![pt(10.0, 10.0), pt(30.0, 20.0), pt(35.0, 5.0)],
        );
        doc.add_stroke(s1.clone()).unwrap();
        doc.add_stroke(s2.clone()).unwrap();
        doc.set_crop(rect(2, 3, 25, 20)).unwrap();

        let rendered = doc.render().unwrap();
        let expected = render_cropped(doc.image(), doc.crop(), &[s1, s2]).unwrap();
        assert_eq!(rendered, expected);
        assert_eq!(rendered.width(), 25);
        assert_eq!(rendered.height(), 20);

        let png = doc.render_png().unwrap();
        let decoded = decode_png(&png, &Limits::default()).unwrap();
        assert_eq!(decoded, rendered);
    }

    #[test]
    fn strokes_returns_a_copy() {
        let mut doc = Document::new(solid(10, 10, [0, 0, 0, 255]), Limits::default()).unwrap();
        doc.add_stroke(stroke(red(), 2.0, vec![pt(1.0, 1.0)]))
            .unwrap();
        let mut copy = doc.strokes();
        copy.clear();
        assert_eq!(doc.strokes().len(), 1);
    }

    #[test]
    fn huge_crop_fields_are_clamped() {
        let mut doc = Document::new(solid(10, 10, [0, 0, 0, 255]), Limits::default()).unwrap();
        doc.set_crop(rect(5, 5, u32::MAX, u32::MAX)).unwrap();
        assert_eq!(doc.crop(), rect(5, 5, 5, 5));
    }

    #[derive(Debug, Clone, PartialEq)]
    enum RefOp {
        Add(Stroke),
        Crop { from: RectI, to: RectI },
    }

    struct Model {
        active: Vec<Stroke>,
        undo: Vec<RefOp>,
        redo: Vec<RefOp>,
        crop: RectI,
        limits: Limits,
    }

    impl Model {
        fn new(w: u32, h: u32, limits: Limits) -> Self {
            Self {
                active: Vec::new(),
                undo: Vec::new(),
                redo: Vec::new(),
                crop: rect(0, 0, w, h),
                limits,
            }
        }

        fn total_points(&self) -> usize {
            self.active.iter().map(|s| s.points.len()).sum()
        }

        fn add_stroke(&mut self, stroke: Stroke) -> bool {
            let points = match stroke.validate(&self.limits) {
                Ok(n) => n,
                Err(_) => return false,
            };
            if self.active.len() >= self.limits.max_strokes
                || self.total_points() + points > self.limits.max_total_points
            {
                return false;
            }
            self.active.push(stroke.clone());
            self.undo.push(RefOp::Add(stroke));
            self.redo.clear();
            true
        }

        fn set_crop(&mut self, crop: RectI, iw: u32, ih: u32) -> Result<(), ()> {
            let normalized = normalize_crop(crop, iw, ih).map_err(|_| ())?;
            if normalized == self.crop {
                return Ok(());
            }
            let from = self.crop;
            self.crop = normalized;
            self.undo.push(RefOp::Crop {
                from,
                to: normalized,
            });
            self.redo.clear();
            Ok(())
        }

        fn undo(&mut self) -> bool {
            let Some(op) = self.undo.pop() else {
                return false;
            };
            match op {
                RefOp::Add(stroke) => {
                    self.active.pop();
                    self.redo.push(RefOp::Add(stroke));
                }
                RefOp::Crop { from, to } => {
                    self.crop = from;
                    self.redo.push(RefOp::Crop { from, to });
                }
            }
            true
        }

        fn redo(&mut self) -> bool {
            let Some(op) = self.redo.pop() else {
                return false;
            };
            match op {
                RefOp::Add(stroke) => {
                    self.active.push(stroke.clone());
                    self.undo.push(RefOp::Add(stroke));
                }
                RefOp::Crop { from, to } => {
                    self.crop = to;
                    self.undo.push(RefOp::Crop { from, to });
                }
            }
            true
        }
    }

    #[derive(Debug, Clone)]
    enum Action {
        Add(Stroke),
        Crop(RectI),
        Undo,
        Redo,
    }

    fn action_strategy() -> impl Strategy<Value = Action> {
        let add = (1u8..8, prop::collection::vec((0u8..64, 0u8..64), 1..=6)).prop_map(
            |(width_step, specs)| {
                Action::Add(stroke(
                    red(),
                    1.0 + f32::from(width_step) * 0.5,
                    specs
                        .into_iter()
                        .map(|(x, y)| pt(f32::from(x) * 0.5, f32::from(y) * 0.5))
                        .collect(),
                ))
            },
        );
        let crop = (0u32..40, 0u32..40, 0u32..40, 0u32..40)
            .prop_map(|(x, y, w, h)| Action::Crop(rect(x, y, w, h)));
        prop_oneof![add, crop, Just(Action::Undo), Just(Action::Redo)]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn document_matches_reference_model(
            actions in prop::collection::vec(action_strategy(), 0..=30),
        ) {
            let (iw, ih) = (16u32, 16u32);
            let limits = Limits {
                max_image_pixels: u64::from(iw) * u64::from(ih),
                max_image_side: 16,
                max_strokes: 4,
                max_points_per_stroke: 6,
                max_total_points: 12,
                max_stroke_width: 16.0,
                ..Limits::default()
            }
            .clamped();
            let mut doc = Document::new(solid(iw, ih, [255, 255, 255, 255]), limits).unwrap();
            prop_assert_eq!(doc.limits(), limits);
            let mut model = Model::new(iw, ih, limits);

            for (step, action) in actions.into_iter().enumerate() {
                match action {
                    Action::Add(s) => {
                        let expected_ok = model.add_stroke(s.clone());
                        let actual_ok = doc.add_stroke(s).is_ok();
                        prop_assert_eq!(actual_ok, expected_ok, "step {}", step);
                    }
                    Action::Crop(r) => {
                        let expected = model.set_crop(r, iw, ih).is_ok();
                        let actual = doc.set_crop(r).is_ok();
                        prop_assert_eq!(actual, expected, "step {}", step);
                    }
                    Action::Undo => {
                        prop_assert_eq!(doc.undo(), model.undo(), "step {}", step);
                    }
                    Action::Redo => {
                        prop_assert_eq!(doc.redo(), model.redo(), "step {}", step);
                    }
                }
                prop_assert_eq!(doc.crop(), model.crop, "step {}", step);
                prop_assert_eq!(doc.strokes(), model.active.clone(), "step {}", step);
                prop_assert_eq!(doc.stroke_count(), model.active.len(), "step {}", step);
                prop_assert_eq!(doc.total_points(), model.total_points(), "step {}", step);
                prop_assert_eq!(doc.can_undo(), !model.undo.is_empty(), "step {}", step);
                prop_assert_eq!(doc.can_redo(), !model.redo.is_empty(), "step {}", step);
            }

            let rendered = doc.render().unwrap();
            prop_assert_eq!(rendered.width(), model.crop.w);
            prop_assert_eq!(rendered.height(), model.crop.h);
        }
    }
}
