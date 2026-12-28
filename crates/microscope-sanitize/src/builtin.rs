//! Built-in secret and PII detectors with fast byte prefilters
//! (`fast_prefilter`, `pool_may_match`) to skip regex evaluation on clean input.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::ops::Range;
use std::str::FromStr;
use std::sync::LazyLock;

use regex::bytes::{Regex, RegexSet};

use super::{Action, FieldClass, Fields, RuleError, span};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Builtin {
    SecretFlags,
    UrlPasswords,
    Tokens,
    Cards,
    Emails,
    IpAddresses,
    HomeDirectories,
    SqlLiterals,
}

impl Builtin {
    pub const ALL: [Self; 8] = [
        Self::SecretFlags,
        Self::UrlPasswords,
        Self::Tokens,
        Self::Cards,
        Self::Emails,
        Self::IpAddresses,
        Self::HomeDirectories,
        Self::SqlLiterals,
    ];

    pub const DEFAULT: [Self; 4] = [
        Self::SecretFlags,
        Self::UrlPasswords,
        Self::Tokens,
        Self::Cards,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SecretFlags => "secrets in arguments",
            Self::UrlPasswords => "passwords in URLs",
            Self::Tokens => "token shapes",
            Self::Cards => "card numbers",
            Self::Emails => "email addresses",
            Self::IpAddresses => "IP addresses",
            Self::HomeDirectories => "home directory names",
            Self::SqlLiterals => "SQL literals",
        }
    }

    #[must_use]
    pub const fn action(self) -> Action {
        match self {
            Self::SecretFlags | Self::UrlPasswords | Self::Tokens | Self::SqlLiterals => {
                Action::Redact
            }
            Self::Cards => Action::Mask,
            Self::Emails | Self::IpAddresses | Self::HomeDirectories => Action::Hash,
        }
    }

    #[must_use]
    pub fn fields(self) -> Fields {
        use FieldClass::{
            LogAttr, LogBody, MarkerText, MetricLabel, ModulePath, ProcessArgs, ProcessExecArgs,
            SourcePath, SpanAttr, SpanName, SyscallPath, SyscallPayload, SyscallString, ZoneText,
        };

        let text = [
            ProcessArgs,
            SyscallPath,
            SyscallString,
            SyscallPayload,
            ZoneText,
            MarkerText,
            LogBody,
            LogAttr,
            SpanAttr,
            SpanName,
            MetricLabel,
            ProcessExecArgs,
        ];
        match self {
            Self::SecretFlags
            | Self::UrlPasswords
            | Self::Tokens
            | Self::Cards
            | Self::Emails
            | Self::IpAddresses => Fields::of(&text),
            Self::HomeDirectories => Fields::of(&[
                ProcessArgs,
                ProcessExecArgs,
                ModulePath,
                SourcePath,
                SyscallPath,
                SyscallString,
                LogBody,
                LogAttr,
                SpanAttr,
            ]),
            Self::SqlLiterals => Fields::of(&[ZoneText, MarkerText]),
        }
    }

    #[inline]
    fn fast_prefilter(self, value: &[u8]) -> bool {
        match self {
            Self::SecretFlags => {
                value.len() >= 8
                    && (memchr::memchr(b'=', value).is_some()
                        || value.iter().any(|&b| b == 0 || b.is_ascii_whitespace()))
                    && secret_keyword_set().is_match(value)
            }
            Self::UrlPasswords => {
                value.len() >= 8
                    && memchr::memchr(b'@', value).is_some()
                    && memchr::memmem::find(value, b"://").is_some()
            }
            Self::Tokens => value.len() >= 14,
            Self::Cards => {
                if value.len() < 13 {
                    return false;
                }
                let mut digits = 0_usize;
                for &b in value {
                    if b.is_ascii_digit() {
                        digits += 1;
                        if digits >= 13 {
                            return true;
                        }
                    }
                }
                false
            }
            Self::Emails => has_email_shape(value),
            Self::IpAddresses => value.len() >= 2 && memchr::memchr2(b'.', b':', value).is_some(),
            Self::HomeDirectories => {
                value.len() >= 7
                    && (memchr::memmem::find(value, b"/home/").is_some()
                        || memchr::memmem::find(value, b"/Users/").is_some())
            }
            Self::SqlLiterals => value.iter().any(|&b| b == b'\'' || b.is_ascii_digit()),
        }
    }

    pub(super) fn pool_may_match(self, pool: &[u8]) -> bool {
        match self {
            Self::SecretFlags => {
                pool.len() >= 8
                    && (memchr::memchr(b'=', pool).is_some()
                        || pool.iter().any(|&b| b.is_ascii_whitespace()))
                    && secret_keyword_set().is_match(pool)
            }
            Self::UrlPasswords => {
                pool.len() >= 8
                    && memchr::memchr(b'@', pool).is_some()
                    && memchr::memmem::find(pool, b"://").is_some()
            }
            Self::Tokens => pool.len() >= 14 && token_set().is_match(pool),
            Self::Cards => {
                let mut run = 0_usize;
                for &b in pool {
                    if b == 0 {
                        run = 0;
                    } else if b.is_ascii_digit() {
                        run += 1;
                        if run >= 13 {
                            return true;
                        }
                    }
                }
                false
            }
            Self::Emails => has_email_shape(pool),
            Self::IpAddresses => {
                pool.len() >= 2
                    && memchr::memchr2(b'.', b':', pool).is_some()
                    && ip_pool_may_match(pool)
            }
            Self::HomeDirectories => {
                pool.len() >= 7
                    && (memchr::memmem::find(pool, b"/home/").is_some()
                        || memchr::memmem::find(pool, b"/Users/").is_some())
            }
            Self::SqlLiterals => pool.iter().any(|&b| b == b'\'' || b.is_ascii_digit()),
        }
    }

    /// Sound (zero false-negative) whole-buffer prefilter for concatenated syscall blobs that
    /// have no NUL separator between adjacent slices.
    pub(super) fn concat_blobs_may_match(self, data: &[u8]) -> bool {
        match self {
            Self::SecretFlags => data.len() >= 8 && secret_keyword_set().is_match(data),
            Self::UrlPasswords => {
                data.len() >= 8
                    && memchr::memchr(b'@', data).is_some()
                    && memchr::memmem::find(data, b"://").is_some()
            }
            Self::Tokens => data.len() >= 14 && token_concat_set().is_match(data),
            Self::Cards => {
                let mut digits = 0_usize;
                for &b in data {
                    if b.is_ascii_digit() {
                        digits += 1;
                        if digits >= 13 {
                            return true;
                        }
                    }
                }
                false
            }
            Self::Emails => has_email_shape(data),
            Self::IpAddresses => {
                data.len() >= 2
                    && memchr::memchr2(b'.', b':', data).is_some()
                    && ip_concat_set().is_match(data)
            }
            Self::HomeDirectories => {
                data.len() >= 7
                    && (memchr::memmem::find(data, b"/home/").is_some()
                        || memchr::memmem::find(data, b"/Users/").is_some())
            }
            Self::SqlLiterals => data.iter().any(|&b| b == b'\'' || b.is_ascii_digit()),
        }
    }

    pub(super) fn found(self, value: &[u8], each: &mut impl FnMut(Range<usize>)) {
        if !self.fast_prefilter(value) {
            return;
        }
        match self {
            Self::Tokens => {
                let set = token_set();
                let matches = set.matches(value);
                if !matches.matched_any() {
                    return;
                }
                let pats = patterns(self);
                for idx in &matches {
                    let Some(pattern) = pats.get(idx) else {
                        continue;
                    };
                    if TOKEN_HAS_VALUE_GROUP[idx] {
                        for captures in pattern.captures_iter(value) {
                            each(span(&captures));
                        }
                    } else {
                        for m in pattern.find_iter(value) {
                            each(m.range());
                        }
                    }
                }
            }
            Self::Cards => {
                for m in patterns(self)[0].find_iter(value) {
                    let found = m.range();
                    if value.get(found.clone()).is_some_and(luhn) {
                        each(found);
                    }
                }
            }
            Self::Emails | Self::SqlLiterals => {
                for pattern in patterns(self) {
                    for m in pattern.find_iter(value) {
                        each(m.range());
                    }
                }
            }
            Self::IpAddresses => {
                let pats = patterns(self);
                if memchr::memchr(b'.', value).is_some() {
                    for m in pats[0].find_iter(value) {
                        let found = m.range();
                        if ipv4_in_context(value, &found) {
                            each(found);
                        }
                    }
                }
                if memchr::memchr(b':', value).is_some() {
                    for m in pats[1].find_iter(value) {
                        let found = m.range();
                        if ipv6_in_context(value, &found) {
                            each(found);
                        }
                    }
                }
            }
            Self::SecretFlags | Self::UrlPasswords | Self::HomeDirectories => {
                for pattern in patterns(self) {
                    for captures in pattern.captures_iter(value) {
                        each(span(&captures));
                    }
                }
            }
        }
    }
}

impl FromStr for Builtin {
    type Err = RuleError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|builtin| builtin.name() == name)
            .ok_or_else(|| RuleError::Builtin(name.to_owned()))
    }
}

const SECRET_WORDS: &str = r"[a-z0-9_.-]*(?:password|passwd|passphrase|token|api[_-]?key|secret|credentials?|private[_-]?key)[a-z0-9_.-]*";

pub enum SecretFlagArg {
    None,
    NextArg,
    Value(Range<usize>),
}

pub fn secret_flag_arg(arg: &str) -> SecretFlagArg {
    static FLAG_ONLY: LazyLock<Regex> =
        LazyLock::new(|| compile_builtin_regex(&format!(r"(?i-u)^--?{SECRET_WORDS}$")));
    static FLAG_VALUE: LazyLock<Regex> = LazyLock::new(|| {
        compile_builtin_regex(&format!(
            r"(?is-u)^(?:--?{SECRET_WORDS}|[A-Z_]*{SECRET_WORDS})=(?<value>.+)$"
        ))
    });
    if !arg.starts_with('-') && memchr::memchr(b'=', arg.as_bytes()).is_none() {
        return SecretFlagArg::None;
    }
    if !secret_keyword_set().is_match(arg.as_bytes()) {
        return SecretFlagArg::None;
    }

    if FLAG_ONLY.is_match(arg.as_bytes()) {
        return SecretFlagArg::NextArg;
    }
    if let Some(captures) = FLAG_VALUE.captures(arg.as_bytes())
        && let Some(value) = captures.name("value")
    {
        return SecretFlagArg::Value(value.range());
    }
    SecretFlagArg::None
}

fn secret_keyword_set() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        compile_builtin_regex(
            r"(?i-u)password|passwd|passphrase|token|api[_-]?key|secret|credential|private[_-]?key",
        )
    });
    &RE
}

const TOKEN_HAS_VALUE_GROUP: [bool; 7] = [false, true, false, false, false, false, true];

fn token_concat_set() -> &'static RegexSet {
    static SET: LazyLock<RegexSet> = LazyLock::new(|| {
        compile_builtin_regex_set(&[
            r"(?-u)(?:AKIA|ASIA)[0-9A-Z]{16}",
            r"(?i-u)aws_secret_access_key[\s\x00]*[=:][\s\x00]*[A-Za-z0-9/+=]{40}",
            r"(?-u)(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{22,255})",
            r"(?-u)xox[abposr]-[A-Za-z0-9-]{10,}",
            r"(?-u)eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            r"(?s-u)-----BEGIN [A-Z ]*PRIVATE KEY-----",
            r"(?i-u)(?:bearer|basic)[\s\x00]+[A-Za-z0-9._~+/=-]{8,}",
        ])
    });
    &SET
}

fn ip_concat_set() -> &'static RegexSet {
    static SET: LazyLock<RegexSet> = LazyLock::new(|| {
        compile_builtin_regex_set(&[
            r"(?-u)\d{1,3}(?:\.\d{1,3}){3}",
            r"(?-u)(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4}",
        ])
    });
    &SET
}

const fn is_email_local(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

const fn is_email_domain_label(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

/// Exact O(n) prefilter matching `[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}`
/// without triggering regex `PikeVM` backtracking on large buffers full of non-email `@` bytes.
fn has_email_shape(data: &[u8]) -> bool {
    if data.len() < 6 {
        return false;
    }
    for at in memchr::memchr_iter(b'@', data) {
        if at == 0 || !is_email_local(data[at - 1]) {
            continue;
        }
        let mut pos = at + 1;
        let Some(&first) = data.get(pos) else {
            continue;
        };
        if !is_email_domain_label(first) {
            continue;
        }
        pos += 1;
        while let Some(&b) = data.get(pos) {
            if is_email_domain_label(b) {
                pos += 1;
            } else if b == b'.' {
                if data
                    .get(pos + 1..pos + 3)
                    .is_some_and(|s| s[0].is_ascii_alphabetic() && s[1].is_ascii_alphabetic())
                {
                    return true;
                }
                if data
                    .get(pos + 1)
                    .is_some_and(|&nb| is_email_domain_label(nb))
                {
                    pos += 2;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
    }
    false
}

fn ip_pool_may_match(pool: &[u8]) -> bool {
    if has_ipv4_shape(pool) {
        let pats = patterns(Builtin::IpAddresses);
        for m in pats[0].find_iter(pool) {
            if ipv4_in_context(pool, &m.range()) {
                return true;
            }
        }
    }
    has_ipv6_in_context(pool)
}

fn has_ipv4_shape(data: &[u8]) -> bool {
    for dot in memchr::memchr_iter(b'.', data) {
        if dot > 0
            && data[dot - 1].is_ascii_digit()
            && data.get(dot + 1).is_some_and(u8::is_ascii_digit)
        {
            return true;
        }
    }
    false
}

fn has_ipv6_in_context(data: &[u8]) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b':';
    let mut skip_until = 0_usize;
    for at in memchr::memchr_iter(b':', data) {
        if at < skip_until {
            continue;
        }
        // Expand left over hex digits and colons.
        let mut start = at;
        while start > 0 {
            let b = data[start - 1];
            if b.is_ascii_hexdigit() || b == b':' {
                start -= 1;
            } else {
                break;
            }
        }
        let mut end = at + 1;
        let mut colons = 1_usize;
        while end < data.len() {
            let b = data[end];
            if b == b':' {
                colons += 1;
                end += 1;
            } else if b.is_ascii_hexdigit() {
                end += 1;
            } else {
                break;
            }
        }
        skip_until = end;
        if colons < 2 {
            continue;
        }
        if start > 0 && is_ident(data[start - 1]) {
            continue;
        }
        if data.get(end).is_some_and(|&b| is_ident(b)) {
            continue;
        }
        let tok = &data[start..end];
        if tok == b"::" {
            if start > 0 && data[start - 1] == b'[' && data.get(end) == Some(&b']') {
                return true;
            }
            continue;
        }
        if let Ok(text) = std::str::from_utf8(tok)
            && text.parse::<Ipv6Addr>().is_ok()
        {
            return true;
        }
    }
    false
}

#[expect(
    clippy::expect_used,
    reason = "built-in secret-redaction regexes are compile-time constants verified by unit tests and must never fail open"
)]
fn compile_builtin_regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("built-in secret-redaction regex must compile")
}

#[expect(
    clippy::expect_used,
    reason = "built-in secret-redaction regex sets are compile-time constants verified by unit tests and must never fail open"
)]
fn compile_builtin_regex_set(patterns: &[&str]) -> RegexSet {
    RegexSet::new(patterns).expect("built-in secret-redaction regex set must compile")
}

fn compile(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .map(|pattern| compile_builtin_regex(pattern))
        .collect()
}

const TOKEN_PATTERNS: [&str; 7] = [
    r"(?-u)\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
    r"(?i-u)aws_secret_access_key[\s\x00]*[=:][\s\x00]*(?<value>[A-Za-z0-9/+=]{40})",
    r"(?-u)\b(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{22,255})\b",
    r"(?-u)\bxox[abposr]-[A-Za-z0-9-]{10,}",
    r"(?-u)\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
    r"(?s-u)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
    r"(?i-u)\b(?:bearer|basic)[\s\x00]+(?<value>[A-Za-z0-9._~+/=-]{8,})",
];

fn token_set() -> &'static RegexSet {
    static SET: LazyLock<RegexSet> = LazyLock::new(|| compile_builtin_regex_set(&TOKEN_PATTERNS));
    &SET
}

fn patterns(builtin: Builtin) -> &'static [Regex] {
    static SECRET_FLAGS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        compile(&[
            &format!(r"(?i-u)(?:^|[\s\x00])--?{SECRET_WORDS}(?:=|[\s\x00]+)(?<value>[^\s\x00]+)"),
            &format!(r"(?i-u)(?:^|[\s\x00,;&?])[A-Z_]*{SECRET_WORDS}=(?<value>[^\s\x00&;,]+)"),
        ])
    });
    static URL_PASSWORDS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        compile(&[r"(?i-u)[a-z][a-z0-9+.-]*://[^/\s\x00:@]*:(?<value>[^/\s\x00@]+)@"])
    });
    static TOKENS: LazyLock<Vec<Regex>> = LazyLock::new(|| compile(&TOKEN_PATTERNS));
    static CARDS: LazyLock<Vec<Regex>> =
        LazyLock::new(|| compile(&[r"(?-u)\b\d(?:[ -]?\d){12,18}\b"]));
    static EMAILS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        compile(&[r"(?-u)[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}"])
    });
    static IP_ADDRESSES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        compile(&[
            r"(?-u)\b\d{1,3}(?:\.\d{1,3}){3}\b",
            r"(?-u)(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4}",
        ])
    });
    static HOME_DIRECTORIES: LazyLock<Vec<Regex>> =
        LazyLock::new(|| compile(&[r"(?-u)/(?:home|Users)/(?<value>[^/\s\x00]+)"]));
    static SQL_LITERALS: LazyLock<Vec<Regex>> =
        LazyLock::new(|| compile(&[r"(?-u)'(?:[^']|'')*'", r"(?-u)\b\d+(?:\.\d+)?\b"]));

    match builtin {
        Builtin::SecretFlags => &SECRET_FLAGS,
        Builtin::UrlPasswords => &URL_PASSWORDS,
        Builtin::Tokens => &TOKENS,
        Builtin::Cards => &CARDS,
        Builtin::Emails => &EMAILS,
        Builtin::IpAddresses => &IP_ADDRESSES,
        Builtin::HomeDirectories => &HOME_DIRECTORIES,
        Builtin::SqlLiterals => &SQL_LITERALS,
    }
}

fn luhn(found: &[u8]) -> bool {
    let mut count = 0_u32;
    let mut sum = 0_u32;
    for &byte in found.iter().rev() {
        if !byte.is_ascii_digit() {
            continue;
        }
        let digit = u32::from(byte - b'0');
        sum += if count.is_multiple_of(2) {
            digit
        } else {
            let doubled = digit * 2;
            if doubled > 9 { doubled - 9 } else { doubled }
        };
        count += 1;
        if count > 19 {
            return false;
        }
    }
    (13..=19).contains(&count) && sum.is_multiple_of(10)
}

fn ipv4_in_context(value: &[u8], range: &Range<usize>) -> bool {
    let Some(found) = value.get(range.clone()) else {
        return false;
    };
    std::str::from_utf8(found).is_ok_and(|text| text.parse::<Ipv4Addr>().is_ok())
}

/// Validates IPv6 regex hits and rejects matches adjacent to identifier or
/// colon characters, requiring brackets around `::` to avoid C++/Rust scope
/// operators.
fn ipv6_in_context(value: &[u8], range: &Range<usize>) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b':';
    if range.start > 0 && value.get(range.start - 1).is_some_and(|&b| is_ident(b)) {
        return false;
    }
    if value.get(range.end).is_some_and(|&b| is_ident(b)) {
        return false;
    }
    let Some(found) = value.get(range.clone()) else {
        return false;
    };
    if found == b"::" {
        return range.start > 0
            && value.get(range.start - 1) == Some(&b'[')
            && value.get(range.end) == Some(&b']');
    }
    std::str::from_utf8(found).is_ok_and(|text| text.parse::<Ipv6Addr>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_secret_redaction_regexes_compile_and_load() {
        assert!(matches!(
            secret_flag_arg("--password"),
            SecretFlagArg::NextArg
        ));
        assert!(matches!(
            secret_flag_arg("--api-key=secret123"),
            SecretFlagArg::Value(_)
        ));
        assert!(secret_keyword_set().is_match(b"password"));
        assert_eq!(token_concat_set().len(), TOKEN_PATTERNS.len());
        assert_eq!(token_set().len(), TOKEN_PATTERNS.len());
        assert_eq!(ip_concat_set().len(), 2);
        for builtin in Builtin::ALL {
            assert!(
                !patterns(builtin).is_empty(),
                "builtin {builtin:?} must have compiled patterns"
            );
        }
        assert_eq!(patterns(Builtin::Tokens).len(), TOKEN_PATTERNS.len());
    }
}
