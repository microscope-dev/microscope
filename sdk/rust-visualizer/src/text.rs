//! Numbers and times as text, the way the built-ins write them.

pub use crate::time::duration;

/// Shortest decimal text for a float, matching ECMAScript `String(v)`.
pub fn num(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if v == 0.0 {
        return "0".to_owned();
    }
    let shortest = format!("{v:e}");
    let (mantissa, exponent) = even_tie(v, &shortest).unwrap_or_else(|| {
        shortest
            .split_once('e')
            .map(|(m, e)| (m.to_owned(), e))
            .unwrap_or_default()
    });
    if !(1e-6..1e21).contains(&v.abs()) {
        return format!(
            "{mantissa}e{}{exponent}",
            if exponent.starts_with('-') { "" } else { "+" }
        );
    }

    let (sign, digits) = (
        if v < 0.0 { "-" } else { "" },
        mantissa.replace(['-', '.'], ""),
    );
    let point = exponent.parse::<i32>().unwrap_or(0) + 1;
    match usize::try_from(point) {
        Ok(0) | Err(_) => format!(
            "{sign}0.{}{digits}",
            "0".repeat(point.unsigned_abs() as usize)
        ),
        Ok(point) if point >= digits.len() => {
            format!("{sign}{digits}{}", "0".repeat(point - digits.len()))
        }
        Ok(point) => format!("{sign}{}.{}", &digits[..point], &digits[point..]),
    }
}

fn even_tie<'t>(v: f64, shortest: &'t str) -> Option<(String, &'t str)> {
    let (mantissa, exponent) = shortest.split_once('e')?;
    let places = mantissa.len() - mantissa.find('.')? - 1;
    let last = mantissa.bytes().last()?;
    if places < 14 || (last - b'0') % 2 == 0 {
        return None;
    }
    let bits = v.to_bits();
    let fraction = 1075 - (bits >> 52 & 0x7ff) as i32 - (bits | 1 << 52).trailing_zeros() as i32;
    if fraction != places as i32 - exponent.parse::<i32>().ok()? + 1 {
        return None;
    }
    let exact = format!("{v:.*e}", places + 40);
    let (down, rest) = (&exact[..mantissa.len()], &exact[mantissa.len()..]);
    let half = rest.starts_with('5') && rest[1..].split_once('e')?.0.bytes().all(|b| b == b'0');
    (half && down != mantissa && format!("{down}e{exponent}").parse() == Ok(v))
        .then(|| (down.to_owned(), exponent))
}

/// `Math.round`: halves go up.
pub fn round(v: f64) -> f64 {
    let low = v.floor();
    if v - low >= 0.5 { low + 1.0 } else { low }
}

fn significant(v: f64, digits: usize) -> (u64, i32) {
    let parse = |text: &str| -> (u128, i32) {
        let (mantissa, exponent) = text.split_once('e').unwrap_or((text, "0"));
        (
            mantissa.replace('.', "").parse().unwrap_or(0),
            exponent.parse().unwrap_or(0),
        )
    };
    let (long, exponent) = parse(&format!("{:.*e}", digits + 15, v.abs()));
    let unit = 10u128.pow(16);
    let rounded = (long + unit / 2) / unit;
    if rounded >= 10u128.pow(digits as u32) {
        ((rounded / 10) as u64, exponent + 1)
    } else {
        (rounded as u64, exponent)
    }
}

/// `Number(v.toPrecision(digits))`.
pub fn precise(v: f64, digits: usize) -> f64 {
    if !v.is_finite() || v == 0.0 {
        return v;
    }
    let (whole, exponent) = significant(v, digits);
    let value: f64 = format!("{whole}e{}", exponent + 1 - digits as i32)
        .parse()
        .unwrap_or(v);
    value.copysign(v)
}

/// `v.toFixed(places)`.
pub fn fixed(v: f64, places: usize) -> String {
    if !v.is_finite() || v.abs() >= 1e21 {
        return num(v);
    }
    let text = format!("{:.*}", places, v.abs());
    let long = format!("{:.*}", places + 25, v.abs());
    let half = long[long.len() - 25..].starts_with('5')
        && long[long.len() - 24..].bytes().all(|b| b == b'0');
    let text = if half {
        let digits = long[..long.len() - 25]
            .replace('.', "")
            .parse::<u128>()
            .unwrap_or(0)
            + 1;
        let digits = format!("{digits:0>width$}", width = places + 1);
        let (whole, part) = digits.split_at(digits.len() - places);
        if places == 0 {
            whole.to_owned()
        } else {
            format!("{whole}.{part}")
        }
    } else {
        text
    };
    if v < 0.0 { format!("-{text}") } else { text }
}

pub fn short(v: f64) -> String {
    num(precise(v, 4))
}

/// Length in UTF-16 units.
pub fn len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// At most the first `n` UTF-16 units, never splitting a character.
pub fn clip(text: &str, n: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.len_utf16();
        if used > n {
            return &text[..at];
        }
    }
    text
}

/// Text cut to `most` UTF-16 units, with an ellipsis if truncated.
pub fn truncate(text: &str, most: usize) -> String {
    if len(text) > most {
        format!("{}…", clip(text, most.saturating_sub(1)))
    } else {
        text.to_owned()
    }
}

pub fn commas(digits: &str) -> String {
    let (sign, digits) = digits
        .strip_prefix('-')
        .map_or(("", digits), |rest| ("-", rest));
    let mut out = sign.to_owned();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A whole number with commas.
pub fn grouped(v: f64) -> String {
    commas(&num(v))
}

/// Compact English number formatting (`1.2K`, `3.4M`, `5.6B`, `7.8T`).
pub fn compact(v: f64) -> String {
    if !v.is_finite() {
        return if v.is_nan() {
            "NaN"
        } else if v > 0.0 {
            "∞"
        } else {
            "-∞"
        }
        .to_owned();
    }
    let text = format!("{:e}", v.abs());
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let digits: Vec<u8> = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let hundredths = |power: i32| {
        let keep = exponent - power + 3;
        let digit = |i: i32| {
            usize::try_from(i)
                .ok()
                .and_then(|i| digits.get(i))
                .copied()
                .unwrap_or(0)
        };
        let mut text: Vec<u8> = std::iter::once(0).chain((0..keep).map(digit)).collect();
        if keep >= 0 && digit(keep) >= 5 {
            let mut at = text.len() - 1;
            while text[at] == 9 {
                text[at] = 0;
                at -= 1;
            }
            text[at] += 1;
        }
        let text: String = text
            .into_iter()
            .skip_while(|d| *d == 0)
            .map(|d| char::from(b'0' + d))
            .collect();
        format!("{text:0>3}")
    };
    let mut power = (exponent.div_euclid(3) * 3).clamp(0, 12);
    let mut value = hundredths(power);
    if value.len() > 5 && power < 12 {
        power += 3;
        value = hundredths(power);
    }
    let (whole, part) = value.split_at(value.len() - 2);
    let whole = if whole.len() > 4 {
        commas(whole)
    } else {
        whole.to_owned()
    };
    let part = if part == "00" {
        String::new()
    } else {
        format!(".{part}").trim_end_matches('0').to_owned()
    };
    format!(
        "{}{whole}{part}{}",
        if v < 0.0 && value != "000" { "-" } else { "" },
        ["", "K", "M", "B", "T"][power as usize / 3]
    )
}

/// How many characters fit in `room` pixels, at `each` pixels a character. At least two.
pub fn fits(room: f64, each: f64) -> usize {
    ((room / each).floor() as usize).max(2)
}

/// Largest first, with NaN last.
pub fn descending(a: f64, b: f64) -> std::cmp::Ordering {
    b.partial_cmp(&a)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}
