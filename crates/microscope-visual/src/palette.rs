//! Canonical light and dark visual palettes shared by CLI, SVG preview, and
//! terminal rasterizers.

use serde::{Deserialize, Serialize};

use crate::{Color, HostValue};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Light,
    Dark,
}

impl ThemeMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Palette {
    pub ink: String,
    pub ink2: String,
    pub ink3: String,
    pub paper: String,
    pub surface: String,
    pub line: String,
    pub accent: String,
    pub changed: String,
    pub good: String,
    pub bad: String,
    pub series: Vec<String>,
    pub heat: Vec<String>,
}

impl Palette {
    /// Canonical light theme palette matching `web/src/styles/themes.css` (`microscope`).
    #[must_use]
    pub fn light() -> Self {
        Self {
            ink: "#25251c".to_owned(),
            ink2: "#525144".to_owned(),
            ink3: "#6b695c".to_owned(),
            paper: "#f5efe1".to_owned(),
            surface: "#fdf9ec".to_owned(),
            line: "#ddd6c5".to_owned(),
            accent: "#17589c".to_owned(),
            changed: "#7a5200".to_owned(),
            good: "#17589c".to_owned(),
            bad: "#b3152b".to_owned(),
            series: vec![
                "#17589c".to_owned(),
                "#c75b12".to_owned(),
                "#1f7a4d".to_owned(),
                "#a07000".to_owned(),
                "#8a3b96".to_owned(),
                "#0e7c86".to_owned(),
                "#7a8210".to_owned(),
                "#5746b3".to_owned(),
            ],
            heat: vec![
                "#f0e0c8".to_owned(),
                "#e4bd95".to_owned(),
                "#d5936a".to_owned(),
                "#bf6643".to_owned(),
                "#9b3823".to_owned(),
                "#6d2013".to_owned(),
                "#3d120b".to_owned(),
            ],
        }
    }

    /// Canonical dark theme palette matching `web/src/styles/themes.css` (`microscope`).
    #[must_use]
    pub fn dark() -> Self {
        Self {
            ink: "#f5efe1".to_owned(),
            ink2: "#d6d1c4".to_owned(),
            ink3: "#c5c0b4".to_owned(),
            paper: "#14140f".to_owned(),
            surface: "#1f1e18".to_owned(),
            line: "#302f29".to_owned(),
            accent: "#7db6f5".to_owned(),
            changed: "#ecc266".to_owned(),
            good: "#7db6f5".to_owned(),
            bad: "#ff9a9e".to_owned(),
            series: vec![
                "#7db6f5".to_owned(),
                "#ff9965".to_owned(),
                "#29ac68".to_owned(),
                "#f7b83d".to_owned(),
                "#c978ce".to_owned(),
                "#00ccd6".to_owned(),
                "#d1d351".to_owned(),
                "#847ce3".to_owned(),
            ],
            heat: vec![
                "#3a2a20".to_owned(),
                "#6b3725".to_owned(),
                "#a04d30".to_owned(),
                "#cf7046".to_owned(),
                "#e99b6a".to_owned(),
                "#f5c898".to_owned(),
                "#fff0d6".to_owned(),
            ],
        }
    }

    #[must_use]
    pub fn for_theme(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self::light(),
            ThemeMode::Dark => Self::dark(),
        }
    }

    #[must_use]
    pub fn ink_color(&self) -> Color {
        parse_hex_rgb(&self.ink).unwrap_or(Color::Rgb(0x25, 0x25, 0x1c))
    }

    #[must_use]
    pub fn surface_color(&self) -> Color {
        parse_hex_rgb(&self.surface).unwrap_or(Color::Rgb(0x1f, 0x1e, 0x18))
    }

    #[must_use]
    pub fn to_host_value(&self) -> HostValue {
        let str_list =
            |items: &[String]| HostValue::List(items.iter().cloned().map(HostValue::Str).collect());
        HostValue::Record(vec![
            ("ink".to_owned(), HostValue::Str(self.ink.clone())),
            ("ink2".to_owned(), HostValue::Str(self.ink2.clone())),
            ("ink3".to_owned(), HostValue::Str(self.ink3.clone())),
            ("paper".to_owned(), HostValue::Str(self.paper.clone())),
            ("surface".to_owned(), HostValue::Str(self.surface.clone())),
            ("line".to_owned(), HostValue::Str(self.line.clone())),
            ("accent".to_owned(), HostValue::Str(self.accent.clone())),
            ("changed".to_owned(), HostValue::Str(self.changed.clone())),
            ("good".to_owned(), HostValue::Str(self.good.clone())),
            ("bad".to_owned(), HostValue::Str(self.bad.clone())),
            ("series".to_owned(), str_list(&self.series)),
            ("heat".to_owned(), str_list(&self.heat)),
        ])
    }
}

/// Parses a `#rrggbb` hex string into [`Color::Rgb`].
#[must_use]
pub fn parse_hex_rgb(hex: &str) -> Option<Color> {
    let raw = hex.strip_prefix('#')?;
    if raw.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(raw.get(0..2)?, 16).ok()?;
    let g = u8::from_str_radix(raw.get(2..4)?, 16).ok()?;
    let b = u8::from_str_radix(raw.get(4..6)?, 16).ok()?;
    Some(Color::Rgb(r, g, b))
}
