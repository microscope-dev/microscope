//! Shared duration and byte-size parsers and human-readable formatters.

use anyhow::{Context as _, Result, bail};

/// Returns the nanosecond multiplier for a duration unit (`ns`, `us`/`µs`, `ms`, `s`, `m`, `h`, `d`, `w`).
#[must_use]
pub const fn duration_unit_ns(unit: &str) -> Option<i64> {
    match unit.as_bytes() {
        b"ns" => Some(1),
        b"us" | b"\xc2\xb5s" => Some(1_000),
        b"ms" => Some(1_000_000),
        b"s" => Some(1_000_000_000),
        b"m" => Some(60 * 1_000_000_000),
        b"h" => Some(3_600 * 1_000_000_000),
        b"d" => Some(86_400 * 1_000_000_000),
        b"w" => Some(7 * 86_400 * 1_000_000_000),
        _ => None,
    }
}

/// Parses compound durations like `15m`, `1h`, `1d12h`, `2w3d4h5m6s`, `500ms`.
pub fn parse_compound_duration_ns(input: &str) -> Result<i64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total_ns: i64 = 0;
    while i < bytes.len() {
        let start_num = i;
        while i < bytes.len() && bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start_num {
            bail!("invalid duration '{input}': expected digits before unit");
        }
        let val: i64 = s
            .get(start_num..i)
            .ok_or_else(|| anyhow::anyhow!("invalid duration '{input}'"))?
            .parse()
            .with_context(|| format!("invalid number in duration '{input}'"))?;
        let start_unit = i;
        while i < bytes.len()
            && bytes
                .get(i)
                .is_some_and(|b| b.is_ascii_alphabetic() || !b.is_ascii())
        {
            i += 1;
        }
        let unit = s
            .get(start_unit..i)
            .ok_or_else(|| anyhow::anyhow!("invalid unit in duration '{input}'"))?;
        if unit.is_empty() {
            bail!("missing unit in duration '{input}' (use s, m, h, d, w)");
        }
        let mult = duration_unit_ns(unit).ok_or_else(|| {
            anyhow::anyhow!("unknown duration unit '{unit}' in '{input}' (use ms, s, m, h, d, w)")
        })?;
        let part = val
            .checked_mul(mult)
            .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))?;
        total_ns = total_ns
            .checked_add(part)
            .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))?;
    }
    if total_ns <= 0 {
        bail!("duration must be positive, got '{input}'");
    }
    Ok(total_ns)
}

/// Parses byte sizes like `2GB`, `512MB`, `100MiB`, `1024`.
pub fn parse_byte_size(input: &str) -> Result<u64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty byte size");
    }
    let idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num_part = s
        .get(..idx)
        .ok_or_else(|| anyhow::anyhow!("invalid byte size '{input}'"))?;
    let unit_part = s.get(idx..).unwrap_or("").trim().to_ascii_uppercase();
    let val: u64 = num_part
        .parse()
        .with_context(|| format!("invalid byte size '{input}'"))?;
    let mult: u64 = match unit_part.as_str() {
        "" | "B" => 1,
        "K" | "KB" => 1_000,
        "KI" | "KIB" => 1_024,
        "M" | "MB" => 1_000_000,
        "MI" | "MIB" => 1_024 * 1_024,
        "G" | "GB" => 1_000_000_000,
        "GI" | "GIB" => 1_024 * 1_024 * 1_024,
        "T" | "TB" => 1_000_000_000_000,
        "TI" | "TIB" => 1_024 * 1_024 * 1_024 * 1_024,
        other => bail!("unknown size unit '{other}' in '{input}'"),
    };
    val.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("byte size overflow in '{input}'"))
}

/// Formats signed nanoseconds with high-resolution human units (`ns`, `.1us`, `.2ms`, `.3s`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable duration formatting accepts f64 precision"
)]
pub fn format_duration_human(ns: i64) -> String {
    let abs = ns.unsigned_abs();
    let sign = if ns < 0 { "-" } else { "" };
    if abs < 1_000 {
        format!("{sign}{abs}ns")
    } else if abs < 1_000_000 {
        format!("{sign}{:.1}us", (abs as f64) / 1_000.0)
    } else if abs < 1_000_000_000 {
        format!("{sign}{:.2}ms", (abs as f64) / 1_000_000.0)
    } else {
        format!("{sign}{:.3}s", (abs as f64) / 1_000_000_000.0)
    }
}

/// Formats floating-point nanoseconds compactly (`ns`, `.1us`, `.1ms`, `.2s`).
#[must_use]
pub fn format_duration_compact_ns(ns: f64) -> String {
    let abs = ns.abs();
    if abs >= 1e9 {
        format!("{:.2}s", ns / 1e9)
    } else if abs >= 1e6 {
        format!("{:.1}ms", ns / 1e6)
    } else if abs >= 1e3 {
        format!("{:.1}us", ns / 1e3)
    } else {
        format!("{ns:.0}ns")
    }
}

/// Formats a byte count using IEC units (`B`, `KiB`, `MiB`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable byte formatting needs only f64 precision"
)]
pub fn format_bytes_iec(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{:.1} MiB", b / (1024.0 * 1024.0))
    }
}
