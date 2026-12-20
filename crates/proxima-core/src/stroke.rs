//! Stroke model, color parsing, and validation.

use crate::limits::{HARD_MAX_POINTS_PER_STROKE, HARD_MAX_STROKE_WIDTH};
use crate::{CoreError, Limits};

/// Largest absolute coordinate (in image pixels) accepted for stroke points.
/// Far outside any supported image, but small enough that later floating-point
/// and fixed-point math in the renderer cannot overflow.
pub const MAX_STROKE_COORD: f32 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    /// Parse exactly `#RRGGBB` (case-insensitive).
    pub fn parse_hex(input: &str) -> Result<Self, CoreError> {
        let bytes = input.as_bytes();
        if bytes.len() != 7 || bytes[0] != b'#' {
            return Err(CoreError::InvalidStroke(
                "颜色格式必须是 #RRGGBB".to_owned(),
            ));
        }
        let hex = |c: u8| -> Option<u8> {
            match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            }
        };
        let mut channels = [0u8; 3];
        for (i, channel) in channels.iter_mut().enumerate() {
            let hi = hex(bytes[1 + i * 2]);
            let lo = hex(bytes[2 + i * 2]);
            match (hi, lo) {
                (Some(hi), Some(lo)) => *channel = (hi << 4) | lo,
                _ => {
                    return Err(CoreError::InvalidStroke(
                        "颜色格式必须是 #RRGGBB（十六进制数字）".to_owned(),
                    ))
                }
            }
        }
        Ok(Self {
            r: channels[0],
            g: channels[1],
            b: channels[2],
        })
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StrokePoint {
    pub x: f32,
    pub y: f32,
}

/// A pen stroke. `width` is in image pixels; points are in image pixel
/// coordinates (floats allowed). Coordinates are validated and normalized by
/// the renderer against the crop rectangle.
#[derive(Debug, Clone, PartialEq)]
pub struct Stroke {
    pub color: RgbColor,
    pub width: f32,
    pub points: Vec<StrokePoint>,
}

impl Stroke {
    /// Validate color-independent invariants: finite positive width within
    /// limits, point count within limits, finite coordinates. Returns the total
    /// point count for aggregate limit accounting.
    ///
    /// The hard safety ceilings are enforced in addition to `limits`, so an
    /// unclamped `Limits` value cannot relax them.
    pub fn validate(&self, limits: &Limits) -> Result<usize, CoreError> {
        if !self.width.is_finite() {
            return Err(CoreError::InvalidStroke("笔迹宽度必须是有限数".to_owned()));
        }
        if self.width <= 0.0 {
            return Err(CoreError::InvalidStroke("笔迹宽度必须大于 0".to_owned()));
        }
        // `f32::min` returns the other operand when one side is NaN, so a NaN
        // limit falls back to the hard ceiling rather than disabling the check.
        let max_width = if limits.max_stroke_width.is_finite() && limits.max_stroke_width > 0.0 {
            limits.max_stroke_width.min(HARD_MAX_STROKE_WIDTH)
        } else {
            HARD_MAX_STROKE_WIDTH
        };
        if self.width > max_width {
            return Err(CoreError::LimitsExceeded(format!(
                "笔迹宽度 {} 超过上限 {max_width}",
                self.width
            )));
        }

        let count = self.points.len();
        if count == 0 {
            return Err(CoreError::InvalidStroke("笔迹至少需要一个点".to_owned()));
        }
        let max_points = limits.max_points_per_stroke.min(HARD_MAX_POINTS_PER_STROKE);
        if count > max_points {
            return Err(CoreError::LimitsExceeded(format!(
                "单笔点数 {count} 超过上限 {max_points}"
            )));
        }

        for (index, point) in self.points.iter().enumerate() {
            if !point.x.is_finite() || !point.y.is_finite() {
                return Err(CoreError::InvalidStroke(format!(
                    "第 {} 个笔迹点的坐标不是有限数",
                    index + 1
                )));
            }
            if point.x.abs() > MAX_STROKE_COORD || point.y.abs() > MAX_STROKE_COORD {
                return Err(CoreError::InvalidStroke(format!(
                    "第 {} 个笔迹点的坐标超出允许范围（绝对值不得超过 {MAX_STROKE_COORD}）",
                    index + 1
                )));
            }
        }

        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parse_hex_accepts_exact_rrggbb() {
        assert_eq!(
            RgbColor::parse_hex("#ff8000").unwrap(),
            RgbColor {
                r: 255,
                g: 128,
                b: 0
            }
        );
        assert_eq!(
            RgbColor::parse_hex("#FF8000").unwrap(),
            RgbColor {
                r: 255,
                g: 128,
                b: 0
            }
        );
        assert_eq!(
            RgbColor::parse_hex("#aBcDeF").unwrap(),
            RgbColor {
                r: 0xab,
                g: 0xcd,
                b: 0xef
            }
        );
        assert_eq!(
            RgbColor::parse_hex("#000000").unwrap(),
            RgbColor { r: 0, g: 0, b: 0 }
        );
        assert_eq!(
            RgbColor::parse_hex("#ffffff").unwrap(),
            RgbColor {
                r: 255,
                g: 255,
                b: 255
            }
        );
    }

    #[test]
    fn parse_hex_rejects_anything_else() {
        for bad in [
            "",
            "#",
            "#fff",
            "#ffff",
            "#fffff",
            "#fffffff",
            "ff8000",
            " #ff8000",
            "#ff8000 ",
            "#ff8000\n",
            "#gg0000",
            "#-10000",
            "#0x8000",
            "##ff000",
            "#🎨0000",
        ] {
            let err = RgbColor::parse_hex(bad).unwrap_err();
            assert!(matches!(err, CoreError::InvalidStroke(_)), "{bad:?}");
        }
    }

    #[test]
    fn to_hex_is_lowercase_and_round_trips() {
        let c = RgbColor {
            r: 0x0a,
            g: 0xf0,
            b: 0x5c,
        };
        assert_eq!(c.to_hex(), "#0af05c");
        assert_eq!(RgbColor::parse_hex(&c.to_hex()).unwrap(), c);
    }

    fn stroke(width: f32, points: Vec<StrokePoint>) -> Stroke {
        Stroke {
            color: RgbColor { r: 1, g: 2, b: 3 },
            width,
            points,
        }
    }

    #[test]
    fn validate_accepts_valid_stroke() {
        let s = stroke(
            4.0,
            vec![
                StrokePoint { x: 0.0, y: 0.0 },
                StrokePoint {
                    x: MAX_STROKE_COORD,
                    y: -MAX_STROKE_COORD,
                },
            ],
        );
        assert_eq!(s.validate(&Limits::default()).unwrap(), 2);
    }

    #[test]
    fn validate_rejects_bad_widths() {
        let limits = Limits::default();
        let pts = vec![StrokePoint { x: 1.0, y: 1.0 }];
        for width in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -0.0, -2.0] {
            let err = stroke(width, pts.clone()).validate(&limits).unwrap_err();
            assert!(matches!(err, CoreError::InvalidStroke(_)), "{width:?}");
        }
        let err = stroke(limits.max_stroke_width + 0.001, pts.clone())
            .validate(&limits)
            .unwrap_err();
        assert!(matches!(err, CoreError::LimitsExceeded(_)));

        // A custom limit smaller than default is respected.
        let tight = Limits {
            max_stroke_width: 2.0,
            ..Limits::default()
        };
        assert!(stroke(2.0, pts.clone()).validate(&tight).is_ok());
        assert!(stroke(2.001, pts).validate(&tight).is_err());
    }

    #[test]
    fn validate_enforces_hard_width_even_with_unclamped_limits() {
        let loose = Limits {
            max_stroke_width: f32::MAX,
            ..Limits::default()
        };
        let s = stroke(2000.0, vec![StrokePoint { x: 1.0, y: 1.0 }]);
        assert!(matches!(
            s.validate(&loose),
            Err(CoreError::LimitsExceeded(_))
        ));
    }

    #[test]
    fn validate_rejects_bad_point_counts() {
        let limits = Limits {
            max_points_per_stroke: 3,
            ..Limits::default()
        };
        assert!(matches!(
            stroke(1.0, Vec::new()).validate(&limits),
            Err(CoreError::InvalidStroke(_))
        ));
        let ok = vec![StrokePoint { x: 0.0, y: 0.0 }; 3];
        assert_eq!(stroke(1.0, ok).validate(&limits).unwrap(), 3);
        let too_many = vec![StrokePoint { x: 0.0, y: 0.0 }; 4];
        assert!(matches!(
            stroke(1.0, too_many).validate(&limits),
            Err(CoreError::LimitsExceeded(_))
        ));
    }

    #[test]
    fn validate_rejects_bad_coordinates() {
        let limits = Limits::default();
        for (x, y) in [
            (f32::NAN, 0.0),
            (0.0, f32::NAN),
            (f32::INFINITY, 0.0),
            (0.0, f32::NEG_INFINITY),
            (MAX_STROKE_COORD + 1.0, 0.0),
            (0.0, -(MAX_STROKE_COORD + 1.0)),
            (f32::MAX, 0.0),
        ] {
            let s = stroke(1.0, vec![StrokePoint { x, y }]);
            assert!(
                matches!(s.validate(&limits), Err(CoreError::InvalidStroke(_))),
                "({x}, {y})"
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn hex_round_trips_for_all_rgb(r in any::<u8>(), g in any::<u8>(), b in any::<u8>()) {
            let c = RgbColor { r, g, b };
            let parsed = RgbColor::parse_hex(&c.to_hex()).unwrap();
            prop_assert_eq!(parsed, c);
            prop_assert_eq!(RgbColor::parse_hex(&c.to_hex().to_uppercase()).unwrap(), c);
        }

        #[test]
        fn parse_hex_never_panics_and_matches_shape(input in ".{0,12}") {
            let looks_valid = input.len() == 7
                && input.starts_with('#')
                && input[1..].bytes().all(|b| b.is_ascii_hexdigit());
            prop_assert_eq!(RgbColor::parse_hex(&input).is_ok(), looks_valid);
        }

        #[test]
        fn validate_matches_model(
            width_bits in any::<u32>(),
            xs in prop::collection::vec(any::<f32>(), 0..8),
            ys in prop::collection::vec(any::<f32>(), 0..8),
        ) {
            let width = f32::from_bits(width_bits);
            let n = xs.len().min(ys.len());
            let points: Vec<StrokePoint> = xs.iter().zip(ys.iter()).take(n)
                .map(|(&x, &y)| StrokePoint { x, y }).collect();
            let s = stroke(width, points);
            let limits = Limits::default();
            let expected_ok = width.is_finite()
                && width > 0.0
                && width <= limits.max_stroke_width
                && !s.points.is_empty()
                && s.points.len() <= limits.max_points_per_stroke
                && s.points.iter().all(|p| p.x.is_finite()
                    && p.y.is_finite()
                    && p.x.abs() <= MAX_STROKE_COORD
                    && p.y.abs() <= MAX_STROKE_COORD);
            prop_assert_eq!(s.validate(&limits).is_ok(), expected_ok);
            if expected_ok {
                prop_assert_eq!(s.validate(&limits).unwrap(), s.points.len());
            }
        }
    }
}
