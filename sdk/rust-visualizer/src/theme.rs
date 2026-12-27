//! Host-provided semantic color palette.

use crate::color::{Color, Mix};
use crate::value::{HostContext, HostTheme};

/// Colors that suit the page, light or dark, and the user's own theme.
#[derive(Clone)]
pub struct Theme {
    pub ink: Color,
    pub ink2: Color,
    pub ink3: Color,
    pub paper: Color,
    pub surface: Color,
    pub line: Color,
    pub accent: Color,
    pub changed: Color,
    pub good: Color,
    pub bad: Color,
    pub dark: bool,
    series: Vec<Color>,
    heat: Vec<Color>,
}

impl Theme {
    pub(crate) fn of(host: &HostContext<'_>) -> Self {
        let HostTheme {
            ink,
            ink2,
            ink3,
            paper,
            surface,
            line,
            accent,
            changed,
            good,
            bad,
            series,
            heat,
        } = host.theme.clone();
        Self {
            ink,
            ink2,
            ink3,
            paper,
            surface,
            line,
            accent,
            changed,
            good,
            bad,
            dark: host.dark,
            series,
            heat,
        }
    }

    /// A color for the nth thing of several. Past the last there is only gray.
    pub fn series(&self, nth: usize) -> Color {
        self.series.get(nth).copied().unwrap_or(self.ink3)
    }

    /// Full series palette slice.
    pub fn series_palette(&self) -> &[Color] {
        &self.series
    }

    /// Full heat palette slice.
    pub fn heat_palette(&self) -> &[Color] {
        &self.heat
    }

    /// From few, at 0, to many, at 1.
    pub fn heat(&self, amount: f64) -> Color {
        let last = self.heat.len().saturating_sub(1);
        let at = if amount.is_finite() {
            amount.clamp(0.0, 1.0)
        } else {
            0.0
        } * last as f64;
        let step = (at as usize).min(last.saturating_sub(1));
        match self.heat.get(step..) {
            Some([a, b, ..]) => Mix::new(*a, *b).at(at - step as f64),
            Some([only]) => *only,
            _ => self.accent,
        }
    }
}
