//! Wall-clock time zones and duration formatting.

use crate::text::{num, precise, round};
use crate::value::Value;

/// The page's clock over the input's range. The host works it out, so the guest needs no tzdata.
#[derive(Clone, Debug, Default)]
pub struct Zones<'a>(Vec<(i128, i128, &'a str)>);

impl<'a> Zones<'a> {
    /// Rows of `[from, offset, name]`, in order, all in nanoseconds.
    pub fn read(rows: &[Value<'a>]) -> Self {
        Self(
            rows.iter()
                .filter_map(|row| match row {
                    Value::List(row) => match row.as_slice() {
                        [Value::Int(from), Value::Int(offset), Value::Str(name)] => {
                            Some((*from, *offset, *name))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect(),
        )
    }

    fn at(&self, ns: i128) -> (i128, &'a str) {
        self.0
            .iter()
            .rev()
            .find(|(from, ..)| *from <= ns)
            .or(self.0.first())
            .map_or((0, "UTC"), |&(_, offset, name)| (offset, name))
    }

    /// An instant shifted so that formatting it as UTC reads as the page's clock.
    pub fn wall(&self, ns: i128) -> i128 {
        ns + self.at(ns).0
    }

    pub fn name(&self, ns: i128) -> &'a str {
        self.at(ns).1
    }
}

/// `new Date(ms).toISOString()`.
pub fn iso(ms: i128) -> String {
    let (days, ms) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let z = days + 719_468;
    let (era, day) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let (date, month) = (
        day - (153 * month + 2) / 5 + 1,
        if month < 10 { month + 3 } else { month - 9 },
    );
    let year = year + era * 400 + i128::from(month <= 2);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    format!(
        "{year}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// Epoch digits, exactly.
pub fn digits(text: &str) -> Option<i128> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if (1..=20).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

/// A row's time in nanoseconds, from a unit of `scale` nanoseconds.
pub fn whole_ns(time: &Value<'_>, scale: f64) -> i128 {
    let text = time.text();
    digits(&text).map_or_else(
        || round(text.trim().parse::<f64>().unwrap_or(0.0) * scale) as i128,
        |ns| ns * scale as i128,
    )
}

pub fn nanos(unit: &str) -> bool {
    unit == "ns" || unit == "nanoseconds"
}

/// Scale factor converting a duration unit (`ns`, `us`, `ms`, `s`, and long names) to nanoseconds.
pub fn duration_scale_ns(unit: &str) -> Option<f64> {
    match unit {
        "ns" | "nanoseconds" => Some(1.0),
        "us" | "µs" | "microseconds" => Some(1e3),
        "ms" | "milliseconds" => Some(1e6),
        "s" | "seconds" => Some(1e9),
        _ => None,
    }
}

/// A duration in nanoseconds, to three digits, or minutes and hours once it is long.
pub fn duration(ns: f64) -> String {
    if !ns.is_finite() || ns == 0.0 {
        return "0 ms".to_owned();
    }
    let sign = if ns < 0.0 { "-" } else { "" };
    let abs = ns.abs();
    if abs >= 59.95e9 {
        let total = round(abs / 1e9) as u64;
        let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
        return match (hours, minutes, seconds) {
            (0, m, 0) => format!("{sign}{m}m"),
            (0, m, s) => format!("{sign}{m}m {s}s"),
            (h, 0, _) => format!("{sign}{h}h"),
            (h, m, _) => format!("{sign}{h}h {m}m"),
        };
    }
    let to = |scale: f64, unit: &str| format!("{sign}{} {unit}", num(precise(abs / scale, 3)));
    if abs >= 1e9 {
        to(1e9, "s")
    } else if abs >= 1e6 {
        to(1e6, "ms")
    } else if abs >= 1e3 {
        to(1e3, "µs")
    } else {
        format!("{sign}{} ns", num(round(abs)))
    }
}

/// The instants at a panel's left and right edges.
pub fn edges(first: &Value<'_>, x: f64, extent: f64, unit: &str) -> (i128, i128) {
    let scale = if nanos(unit) { 1.0 } else { 1e6 };
    let from = whole_ns(first, scale) - round(x * scale) as i128;
    (from, from + round(extent * scale) as i128)
}
