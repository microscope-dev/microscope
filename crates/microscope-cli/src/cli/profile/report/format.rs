//! Numeric, unit, percentage, and comparison-table formatting for profile reports.

use std::io::Write;

use anyhow::Result;
use microscope_engine::profiler::Side;

use super::super::diagnostics::NormalizationBasis;

pub(super) const COMPARISON: [&str; 4] = ["before", "after", "change", ""];

/// Formats a non-negative integer with ASCII thousands separators (e.g. `155,440,051`).
#[must_use]
pub fn grouped(value: u128) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub(super) fn weight(value: i128, unit: &str, signed: bool) -> String {
    let sign = if value < 0 {
        "-"
    } else if signed && value > 0 {
        "+"
    } else {
        ""
    };
    let abs = value.unsigned_abs();
    if unit == "nanoseconds" {
        if abs == 0 {
            return "0.000 s".to_owned();
        }
        if abs >= 1_000_000 {
            let millis = (abs + 500_000) / 1_000_000;
            format!("{sign}{}.{:03} s", millis / 1000, millis % 1000)
        } else if abs >= 1_000 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "sub-millisecond microsecond display"
            )]
            let us = abs as f64 / 1e3;
            format!("{sign}{us:.1} us")
        } else {
            format!("{sign}{abs} ns")
        }
    } else {
        format!("{sign}{} {unit}", grouped(abs))
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "values are checked against positive bounds before integer rounding"
)]
pub(super) fn weight_f64(value: f64, unit: &str, signed: bool) -> String {
    if !value.is_finite() || value == 0.0 {
        return if unit == "nanoseconds" {
            "0.000 s".to_owned()
        } else {
            format!("0 {unit}")
        };
    }
    let sign = if value.is_sign_negative() {
        "-"
    } else if signed {
        "+"
    } else {
        ""
    };
    let abs = value.abs();
    if unit == "nanoseconds" {
        if abs >= 1_000_000.0 {
            let millis = (abs / 1_000_000.0).round() as u128;
            format!("{sign}{}.{:03} s", millis / 1000, millis % 1000)
        } else if abs >= 1_000.0 {
            format!("{sign}{:.1} us", abs / 1e3)
        } else if abs >= 10.0 {
            if (abs - abs.round()).abs() < 1e-6 {
                format!("{sign}{abs:.0} ns")
            } else {
                format!("{sign}{abs:.2} ns")
            }
        } else if abs >= 1e-4 {
            format!("{sign}{abs:.5} ns")
        } else {
            format!("{sign}{abs:.3e} ns")
        }
    } else if abs >= 1_000.0 || (abs - abs.round()).abs() < 1e-6 {
        format!("{sign}{} {unit}", grouped(abs.round() as u128))
    } else if abs >= 10.0 {
        format!("{sign}{abs:.2} {unit}")
    } else if abs >= 1e-4 {
        format!("{sign}{abs:.5} {unit}")
    } else {
        format!("{sign}{abs:.3e} {unit}")
    }
}

pub(super) fn own_comparison_with_basis(
    row: &microscope_data::analysis::DiffCost,
    unit: &str,
    basis: NormalizationBasis,
) -> [String; 4] {
    let before = NormalizationBasis::divide_f64(row.base_own, basis.base_divisor);
    let after = NormalizationBasis::divide_f64(row.own, basis.current_divisor);
    let label = match (row.base_own, row.own) {
        (0, 0) => "=".to_owned(),
        (0, _) if row.base_total == 0 => "new".to_owned(),
        (0, _) => "changed".to_owned(),
        (_, 0) if row.side == Side::Base || row.total == 0 => "gone".to_owned(),
        (_, 0) => "-100.0%".to_owned(),
        _ => relative_f64(before, after),
    };
    [
        weight_f64(before, unit, false),
        weight_f64(after, unit, false),
        weight_f64(after - before, unit, true),
        label,
    ]
}

pub(super) fn comparison_with_basis(
    before_raw: u64,
    after_raw: u64,
    unit: &str,
    basis: NormalizationBasis,
) -> [String; 4] {
    let before = NormalizationBasis::divide_f64(before_raw, basis.base_divisor);
    let after = NormalizationBasis::divide_f64(after_raw, basis.current_divisor);
    let label = match (before_raw, after_raw) {
        (0, 0) => "=".to_owned(),
        (0, _) => "new".to_owned(),
        (_, 0) => "gone".to_owned(),
        _ => relative_f64(before, after),
    };
    [
        weight_f64(before, unit, false),
        weight_f64(after, unit, false),
        weight_f64(after - before, unit, true),
        label,
    ]
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages need no more precision than f64's"
)]
pub(in super::super) fn relative(before: u64, after: u64) -> String {
    match (before, after) {
        (0, 0) => "=".to_owned(),
        (0, _) => "new".to_owned(),
        (_, 0) => "gone".to_owned(),
        _ => format!(
            "{:+.1}%",
            (after as f64 - before as f64) * 100.0 / before as f64
        ),
    }
}

pub(in super::super) fn relative_f64(before: f64, after: f64) -> String {
    if before == 0.0 && after == 0.0 {
        "=".to_owned()
    } else if before == 0.0 {
        "new".to_owned()
    } else if after == 0.0 {
        "gone".to_owned()
    } else {
        format!("{:+.1}%", (after - before) * 100.0 / before)
    }
}

pub(super) fn table(
    headings: &[&str],
    name: &str,
    rows: impl IntoIterator<Item = (Vec<String>, String)>,
    out: &mut impl Write,
) -> Result<()> {
    let mut columns: Vec<_> = headings
        .iter()
        .map(|&h| crate::present::table::Column::right(h))
        .collect();
    columns.push(crate::present::table::Column::left(name));
    let mut rendered = crate::present::table::Table::new(columns);
    for (mut cells, label) in rows {
        cells.push(label);
        rendered.row(cells);
    }
    writeln!(out, "{}", rendered.render())?;
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages are display thresholds"
)]
pub(super) fn percent(value: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        value as f64 * 100.0 / total as f64
    }
}
