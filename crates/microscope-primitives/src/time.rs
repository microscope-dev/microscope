//! Civil calendar conversions and zero-dependency RFC 3339 timestamp parsing.

/// Converts civil date (UTC) to days since 1970-01-01 (Howard Hinnant's algorithm).
#[must_use]
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400).cast_unsigned();
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe.cast_signed() - 719_468
}

/// Converts days since 1970-01-01 back to `(year, month, day)` in UTC.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "calendar month (1..=12) and day (1..=31) fit in u32"
)]
pub const fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch.saturating_add(719_468);
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Parses an RFC 3339 timestamp with optional fractional seconds and timezone
/// suffix (`Z`, `z`, `+HH:MM`, `-HH:MM`, `+HHMM`, `-HHMM`, or bare UTC if
/// `allow_bare_utc` is true) into Unix nanoseconds.
#[must_use]
pub fn parse_rfc3339_ns_opts(
    input: &str,
    allow_bare_utc: bool,
    allow_leap_sec: bool,
) -> Option<i64> {
    let s = input.trim();
    let b = s.as_bytes();
    if b.len() < 19 || (!allow_bare_utc && b.len() < 20) {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if !matches!(b.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    if b.get(13) != Some(&b':') || b.get(16) != Some(&b':') {
        return None;
    }
    let min: u32 = s.get(14..16)?.parse().ok()?;
    let sec: u32 = s.get(17..19)?.parse().ok()?;
    let max_sec = if allow_leap_sec { 60 } else { 59 };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > max_sec
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    let mut nanos: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac = after_dot.get(..digits_len)?;
        let mut mul = 100_000_000_i64;
        for ch in frac.bytes().take(9) {
            nanos += i64::from(ch - b'0') * mul;
            mul /= 10;
        }
        rest = after_dot.get(digits_len..)?;
    }

    let tz_offset_secs: i64 = if rest.is_empty() {
        if allow_bare_utc {
            0
        } else {
            return None;
        }
    } else if rest.eq_ignore_ascii_case("Z") {
        0
    } else if let Some(rb) = rest.as_bytes().first().copied()
        && matches!(rb, b'+' | b'-')
    {
        let th: i64 = rest.get(1..3)?.parse().ok()?;
        let colon_off = usize::from(rest.as_bytes().get(3) == Some(&b':'));
        if rest.len() != 5 + colon_off {
            return None;
        }
        let tm: i64 = rest.get(3 + colon_off..5 + colon_off)?.parse().ok()?;
        if th > 23 || tm > 59 {
            return None;
        }
        let off = th * 3600 + tm * 60;
        if rb == b'+' { off } else { -off }
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec))?
        .checked_sub(tz_offset_secs)?;
    secs.checked_mul(1_000_000_000)?.checked_add(nanos)
}

/// Parses an RFC 3339 timestamp with required timezone suffix (`Z` or `±HH:MM`)
/// into Unix nanoseconds.
#[must_use]
pub fn parse_rfc3339_ns(input: &str) -> Option<i64> {
    parse_rfc3339_ns_opts(input, false, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrip_key_dates() {
        for (days, expected) in [
            (0, (1970, 1, 1)),
            (1, (1970, 1, 2)),
            (-1, (1969, 12, 31)),
            (10_957, (2000, 1, 1)),
            (11_016, (2000, 2, 29)),
            (19_723, (2024, 1, 1)),
            (19_782, (2024, 2, 29)),
        ] {
            assert_eq!(civil_from_days(days), expected);
            assert_eq!(days_from_civil(expected.0, expected.1, expected.2), days);
        }
    }

    #[test]
    fn rfc3339_parsing() {
        assert_eq!(parse_rfc3339_ns("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ns("1970-01-01T00:00:01.25Z"),
            Some(1_250_000_000)
        );
        assert_eq!(parse_rfc3339_ns("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_rfc3339_ns("not-a-date"), None);
        assert_eq!(parse_rfc3339_ns("1970-01-01T00:00:00"), None);
        assert_eq!(
            parse_rfc3339_ns_opts("1970-01-01T00:00:00", true, false),
            Some(0)
        );
    }
}
