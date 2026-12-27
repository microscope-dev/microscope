//! Color types and OKLab interpolation.

use crate::text::round;

/// A color by construction: it cannot hold a `url(...)` or anything else the host must refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color(pub(crate) u32);

impl Color {
    pub const NONE: Self = Self(1 << 24);
    pub const TRANSPARENT: Self = Self(2 << 24);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self((r as u32) << 16 | (g as u32) << 8 | b as u32)
    }

    pub const fn hex(rgb: u32) -> Self {
        Self(rgb & 0xff_ffff)
    }

    pub const fn channels(self) -> [u8; 3] {
        [(self.0 >> 16) as u8, (self.0 >> 8) as u8, self.0 as u8]
    }

    pub fn parse(text: &str) -> Option<Self> {
        text.strip_prefix('#')
            .filter(|hex| hex.len() == 6)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(Self)
    }
}

fn oklab(color: Color) -> [f64; 3] {
    let [r, g, b] = color.channels().map(|c| {
        let v = f64::from(c) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    [
        0.210_454_255_3 * l + 0.793_617_785 * m - 0.004_072_046_8 * s,
        1.977_998_495_1 * l - 2.428_592_205 * m + 0.450_593_709_9 * s,
        0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766 * s,
    ]
}

/// A color between two others, mixed in OKLab so the steps look even.
pub fn scale(t: f64, from: Color, to: Color) -> Color {
    Mix::new(from, to).at(t)
}

/// `scale` for many steps between the same two colors.
#[derive(Clone, Copy)]
pub struct Mix {
    start: [f64; 3],
    end: [f64; 3],
}

impl Mix {
    pub fn new(from: Color, to: Color) -> Self {
        Self {
            start: oklab(from),
            end: oklab(to),
        }
    }

    pub fn at(&self, t: f64) -> Color {
        let t = if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.0
        };
        encode(std::array::from_fn(|i| {
            self.start[i] + (self.end[i] - self.start[i]) * t
        }))
    }
}

fn encode([lightness, a, b]: [f64; 3]) -> Color {
    let cube = |v: f64| v * v * v;
    let l = cube(lightness + 0.396_337_777_4 * a + 0.215_803_757_3 * b);
    let m = cube(lightness - 0.105_561_345_8 * a - 0.063_854_172_8 * b);
    let s = cube(lightness - 0.089_484_177_5 * a - 1.291_485_548 * b);
    let [r, g, b] = [
        4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s,
        -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s,
        -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701 * s,
    ]
    .map(|v| {
        let v = v.clamp(0.0, 1.0);
        let encoded = if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        round(encoded * 255.0) as u8
    });
    Color::rgb(r, g, b)
}
