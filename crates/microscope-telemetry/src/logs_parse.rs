//! Plain-text and JSON log level extraction plus Python traceback boundary detection.

use serde_json::Value;

/// Strictly maps a log level word to `(otel_severity_number, canonical_text)`.
#[must_use]
pub fn try_parse_level_str(lvl: &str) -> Option<(u8, &'static str)> {
    match lvl.trim().to_ascii_lowercase().as_str() {
        "trace" | "trc" => Some((1, "TRACE")),
        "debug" | "dbg" => Some((5, "DEBUG")),
        "info" | "inf" => Some((9, "INFO")),
        "warn" | "warning" | "wrn" => Some((13, "WARN")),
        "error" | "err" => Some((17, "ERROR")),
        "fatal" | "crit" | "critical" | "panic" | "dpanic" => Some((21, "FATAL")),
        _ => None,
    }
}

/// Parses a JSON level value (string name or Pino-style numeric level 10..=60+).
#[must_use]
pub fn parse_level_value(val: &Value) -> Option<(u8, &'static str)> {
    if let Some(s) = val.as_str() {
        return try_parse_level_str(s);
    }
    val.as_i64().and_then(parse_pino_level)
}

const fn parse_pino_level(level: i64) -> Option<(u8, &'static str)> {
    match level {
        10..=19 => Some((1, "TRACE")),
        20..=29 => Some((5, "DEBUG")),
        30..=39 => Some((9, "INFO")),
        40..=49 => Some((13, "WARN")),
        50..=59 => Some((17, "ERROR")),
        60.. => Some((21, "FATAL")),
        _ => None,
    }
}

/// Strips ANSI CSI escape sequences (`ESC [ ... <final>`) from the leading
/// portion of a text, returning at most `max_chars` visible characters.
pub fn strip_ansi_prefix(line: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(line.len().min(max_chars));
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for seq_ch in chars.by_ref() {
                if ('@'..='~').contains(&seq_ch) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
        if out.len() >= max_chars {
            break;
        }
    }
    out
}

fn looks_like_timestamp_token(tok: &str) -> bool {
    let clean = tok.trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | ','));
    if clean.is_empty() {
        return false;
    }
    if matches!(clean, "UTC" | "GMT" | "Z") {
        return true;
    }
    let bytes = clean.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_digit) {
        return clean.contains(':') || clean.contains('-') || clean.contains('/');
    }
    // Timezone offset like +0000 or -05:00
    if matches!(bytes.first(), Some(b'+' | b'-'))
        && bytes.get(1).is_some_and(u8::is_ascii_digit)
        && clean.len() <= 6
    {
        return true;
    }
    false
}

/// Extracts a log level from near the start of a plain-text log line.
///
/// Recognizes common formats across Python (`DEBUG:shop:msg`, `INFO:     ...`,
/// `[2026-...] [1234] [INFO] ...`, `2026-... - shop - WARNING - ...`,
/// `2026-... | INFO | ...`), Rust tracing, Go slog/logfmt (`level=warn`),
/// and bracketed `[ERROR]` prefixes without falsely matching words in prose.
#[must_use]
pub fn parse_text_level(text: &str) -> Option<(u8, &'static str)> {
    let first = text.lines().next()?.trim_start();
    if first.is_empty() {
        return None;
    }
    if is_rust_panic_header(first) || is_go_panic(text) {
        return try_parse_level_str("ERROR");
    }
    if is_go_crash_header(first) {
        return try_parse_level_str("FATAL");
    }

    let prefix = strip_ansi_prefix(first, 96);
    let prefix = prefix.trim_start();

    // 1. Leading `LEVEL:` (e.g. Python stdlib `INFO:shop:msg`, uvicorn `INFO:     ...`).
    if let Some((head, _)) = prefix.split_once(':')
        && !head.contains(char::is_whitespace)
        && let Some(lvl) = try_parse_level_str(head)
    {
        return Some(lvl);
    }

    // 2. Bracketed `[LEVEL]` or `(LEVEL)` near the start (e.g. `[INFO] msg`,
    //    gunicorn `[2026-... +0000] [1234] [INFO] Starting`).
    for (open, close) in [('[', ']'), ('(', ')')] {
        let mut rest = prefix;
        while let Some(start) = rest.find(open) {
            let after_open = &rest[start + 1..];
            let Some(end) = after_open.find(close) else {
                break;
            };
            let inside = &after_open[..end];
            if let Some(lvl) = try_parse_level_str(inside) {
                return Some(lvl);
            }
            rest = &after_open[end + 1..];
        }
    }

    // 3. Dash-delimited ` - LEVEL - ` (Python `%(asctime)s - %(name)s - %(levelname)s - ...`).
    for seg in prefix.split(" - ").skip(1).take(2) {
        let candidate = seg.split(':').next().unwrap_or(seg).trim();
        if !candidate.contains(char::is_whitespace)
            && let Some(lvl) = try_parse_level_str(candidate)
        {
            return Some(lvl);
        }
    }

    // 4. Pipe-delimited `| LEVEL |` (loguru `2026-... | INFO     | ...`).
    if prefix.contains('|') {
        for seg in prefix.split('|').take(3) {
            let candidate = seg.trim();
            if !candidate.contains(char::is_whitespace)
                && let Some(lvl) = try_parse_level_str(candidate)
            {
                return Some(lvl);
            }
        }
    }

    // 5. Key-value `level=INFO` / `lvl=warn` / `severity=error` near start (logfmt / slog).
    for tok in prefix.split_whitespace().take(4) {
        if let Some((k, v)) = tok.split_once('=')
            && matches!(
                k.to_ascii_lowercase().as_str(),
                "level" | "lvl" | "severity"
            )
            && let Some(lvl) = try_parse_level_str(v.trim_matches(|c| matches!(c, '"' | '\'')))
        {
            return Some(lvl);
        }
    }

    // 6. Optional timestamp tokens followed by an uppercase level token
    //    (e.g. `2026-12-27T10:00:00Z  INFO target: started`).
    let mut saw_ts = false;
    for tok in prefix.split_whitespace().take(6) {
        if looks_like_timestamp_token(tok) {
            saw_ts = true;
            continue;
        }
        let clean = tok.trim_end_matches([':', ',']);
        if saw_ts
            && clean.bytes().all(|b| b.is_ascii_uppercase())
            && let Some(lvl) = try_parse_level_str(clean)
        {
            return Some(lvl);
        }
        break;
    }

    None
}

/// Checks whether a line looks like a continuation of a Java, Python, Go, or Rust stack trace.
#[must_use]
pub fn is_stack_continuation(line: &str) -> bool {
    // Java: "\tat ...", "Caused by: ...", "    ... 12 more"
    if line.starts_with("\tat ")
        || line.starts_with("    at ")
        || line.starts_with("Caused by:")
        || (line.trim_start().starts_with("... ") && line.trim_end().ends_with(" more"))
    {
        return true;
    }
    // Python: "  File \"...", "    <code line>" inside traceback
    if line.starts_with("  File \"") {
        return true;
    }
    // Go: "\t/path/file.go:123", "goroutine N [...]"
    if line.starts_with('\t') && line.contains(".go:") {
        return true;
    }
    // Rust: "stack backtrace:", "   0: 0x...", "  10: 0x...", "             at /..."
    if line.starts_with("stack backtrace:")
        || (line.starts_with("note: ") && line.contains("`RUST_BACKTRACE="))
        || line.starts_with("             at ")
        || (line.starts_with(' ')
            && line
                .trim_start()
                .split_once(": ")
                .is_some_and(|(num, _)| !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())))
    {
        return true;
    }
    false
}

/// Returns true for `thread 'main' panicked at src/main.rs:3:5:`. Its message is on the next line.
#[must_use]
pub fn is_rust_panic_header(line: &str) -> bool {
    line.starts_with("thread '") && line.contains(" panicked at ")
}

/// `goroutine 7 [chan receive, 2 minutes]:`, and `[running] {job: resize}:` with
/// labels since Go 1.27.
fn is_go_stack_header(line: &str) -> bool {
    line == "runtime stack:"
        || (line.starts_with("goroutine ") && (line.ends_with("]:") || line.ends_with("}:")))
}

/// What Go prints before the stacks when it ends a program, besides `panic: `.
fn is_go_crash_header(line: &str) -> bool {
    line.starts_with("fatal error: ") || line == "SIGQUIT: quit"
}

/// Returns true for a panic that the program or `net/http` caught and logged.
fn is_go_panic(text: &str) -> bool {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    first.contains("http: panic serving ")
        || (first.contains("panic") && lines.next().is_some_and(is_go_stack_header))
}

/// Returns true if `line` goes on the stacks, or what is before them, that Go
/// prints for a panic. `pending` has the lines so far.
#[must_use]
pub fn continues_go_panic(pending: &str, line: &str) -> bool {
    let first = pending.lines().next().unwrap_or_default();
    let in_stack = is_go_stack_header(first)
        || pending.contains("\ngoroutine ")
        || pending.contains("\nruntime stack:");
    if in_stack {
        // `main.(*Store).Save(0x1, {0x2, 0x3})`
        let call = line.ends_with(')')
            && line.split_once('(').is_some_and(|(name, _)| {
                name == "panic" || (name.contains('.') && !name.contains(' '))
            });
        // `rip    0x40d96e`
        let mut words = line.split_whitespace();
        let register = words.next().is_some_and(|name| name.len() <= 6)
            && words.next().is_some_and(|value| value.starts_with("0x"))
            && words.next().is_none();
        return call
            || register
            || line.is_empty()
            || is_go_stack_header(line)
            || line.starts_with("created by ")
            || (line.starts_with("...") && line.ends_with(" elided..."));
    }

    if first.starts_with("panic: ") || is_go_crash_header(first) {
        return line.is_empty()
            || is_go_stack_header(line)
            || ["\t", "[signal ", "PC=0x"]
                .iter()
                .any(|start| line.starts_with(start));
    }

    first.contains("panic") && is_go_stack_header(line)
}

/// Returns true for lines that begin or chain a Python traceback.
#[must_use]
pub fn is_python_traceback_header(line: &str) -> bool {
    let trimmed = line.trim_start();
    line.starts_with("Traceback (most recent call last):")
        || line.starts_with("During handling of the above exception, another exception occurred:")
        || line.starts_with("The above exception was the direct cause of the following exception:")
        || trimmed.starts_with("+ Exception Group Traceback (most recent call last):")
}

/// Returns true for chained Python traceback transition lines that always attach
/// to the preceding exception block.
#[must_use]
pub fn is_python_traceback_chain(line: &str) -> bool {
    line.starts_with("During handling of the above exception, another exception occurred:")
        || line.starts_with("The above exception was the direct cause of the following exception:")
}

/// Returns true for the final exception summary line of a Python traceback,
/// such as `KeyError: 'missing'` or `urllib.error.HTTPError: 500`.
#[must_use]
pub fn is_python_exception_line(line: &str) -> bool {
    if line.is_empty()
        || line.starts_with(|c: char| c.is_ascii_whitespace() || matches!(c, '{' | '[' | '('))
    {
        return false;
    }
    if parse_text_level(line).is_some() {
        return false;
    }
    let class_name = line
        .split_once(':')
        .map_or_else(|| line.trim_end(), |(lhs, _)| lhs);
    if class_name.is_empty() {
        return false;
    }
    let mut last_seg = "";
    for seg in class_name.split('.') {
        let mut chars = seg.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        last_seg = seg;
    }
    last_seg
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
        && last_seg.chars().any(|c| c.is_ascii_lowercase())
}
