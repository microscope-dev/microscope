//! Nice axis tick computation.

use crate::text::{compact, precise, short};

pub struct Axis {
    pub lo: f64,
    pub hi: f64,
    pub ticks: Vec<f64>,
}

/// Ten to a whole power, exactly. `powf` is one bit off for some powers in wasm.
pub fn ten(power: f64) -> f64 {
    format!("1e{power}").parse().unwrap_or(f64::NAN)
}

/// About five round ticks that cover the range.
pub fn nice(lo: f64, hi: f64) -> Axis {
    let raw = (hi - lo) / 5.0;
    let magnitude = ten(raw.log10().floor());
    let r = raw / magnitude;
    let step = if r >= 7.5 {
        10.0
    } else if r >= 3.5 {
        5.0
    } else if r >= 1.5 {
        2.0
    } else {
        1.0
    } * magnitude;
    let (mut start, mut end) = ((lo / step).floor() * step, (hi / step).ceil() * step);
    if end <= start {
        (start, end) = (lo, hi);
    }
    if !end.is_finite() {
        return Axis {
            lo: start,
            hi: end,
            ticks: Vec::new(),
        };
    }
    let ticks = (0..)
        .map(|k| start + f64::from(k) * step)
        .take_while(|&at| at <= end + step / 2.0)
        .map(|at| {
            let round = precise(at, 12);
            if (round - at).abs() > step / 100.0 {
                at
            } else {
                round
            }
        })
        .collect();
    Axis {
        lo: start,
        hi: end,
        ticks,
    }
}

impl Axis {
    /// `nice`, with room around a range that is one value.
    pub fn around(lo: f64, hi: f64) -> Self {
        if lo != hi {
            return nice(lo, hi);
        }
        let pad = if lo == 0.0 { 1.0 } else { lo.abs() / 10.0 };
        nice(lo - pad, hi + pad)
    }

    pub fn place(&self, v: f64) -> f64 {
        (v - self.lo) / (self.hi - self.lo)
    }
}

pub fn label(v: f64) -> String {
    if v.abs() >= 1e4 { compact(v) } else { short(v) }
}
