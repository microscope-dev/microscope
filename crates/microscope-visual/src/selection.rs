//! Serializable selection model shared across terminal, web, and JSON outputs.

use serde::{Deserialize, Serialize};

/// A single measured value attached to a [`Selection`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SelectionValue {
    pub label: String,
    pub value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// A cross-view drill-down action offered from a [`Selection`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrillDownAction {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_view: Option<String>,
}

/// Half-open nanosecond time interval `[from_ns, to_ns)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeIntervalNs {
    pub from_ns: i128,
    pub to_ns: i128,
}

impl TimeIntervalNs {
    /// Creates a validated half-open interval `[from_ns, to_ns)` when `from_ns < to_ns`.
    #[must_use]
    pub const fn new(from_ns: i128, to_ns: i128) -> Option<Self> {
        if from_ns < to_ns {
            Some(Self { from_ns, to_ns })
        } else {
            None
        }
    }

    /// Returns `true` iff `ts_ns` falls in the half-open interval `[from_ns, to_ns)`.
    #[must_use]
    pub const fn contains(self, ts_ns: i128) -> bool {
        ts_ns >= self.from_ns && ts_ns < self.to_ns
    }

    /// Returns `true` iff `[from_ns, to_ns)` overlaps `[other.from_ns, other.to_ns)`.
    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        self.from_ns < other.to_ns && other.from_ns < self.to_ns
    }
}

/// Canonical selection payload resolved from a visualization hit or keyboard focus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub dataset_revision: u64,
    pub view_id: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caller_chain: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<SelectionValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_ns: Option<TimeIntervalNs>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<DrillDownAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<(u32, u32)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_index: Option<usize>,
}

/// Parses a `rows[N]` select path into row index `N`.
#[must_use]
pub fn parse_row_index(select: &str) -> Option<usize> {
    let rest = select.strip_prefix("rows[")?.strip_suffix(']')?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<usize>().ok()
}

/// Adjusts the first `[index]` step of a select path by subtracting `path_offset`
/// (matching host-side indexing of sliced `DrawInput` buffers).
///
/// Returns `None` if the first index is smaller than `path_offset` or overflows.
#[must_use]
pub fn strip_path_offset(select: &str, path_offset: usize) -> Option<String> {
    if path_offset == 0 {
        return Some(select.to_owned());
    }
    let open = select.find('[')?;
    let close_rel = select[open + 1..].find(']')?;
    let close = open + 1 + close_rel;
    let idx: usize = select[open + 1..close].parse().ok()?;
    let adjusted = idx.checked_sub(path_offset)?;
    let mut out = String::with_capacity(select.len());
    out.push_str(&select[..=open]);
    out.push_str(&adjusted.to_string());
    out.push_str(&select[close..]);
    Some(out)
}

/// Adds `path_offset` to the first `[index]` step of a select path so a sliced
/// input displays its original target expression index.
#[must_use]
pub fn apply_path_offset(select: &str, path_offset: usize) -> Option<String> {
    if path_offset == 0 {
        return Some(select.to_owned());
    }
    let open = select.find('[')?;
    let close_rel = select[open + 1..].find(']')?;
    let close = open + 1 + close_rel;
    let idx: usize = select[open + 1..close].parse().ok()?;
    let adjusted = idx.checked_add(path_offset)?;
    let mut out = String::with_capacity(select.len());
    out.push_str(&select[..=open]);
    out.push_str(&adjusted.to_string());
    out.push_str(&select[close..]);
    Some(out)
}

/// Returns `true` iff `s` is a valid non-zero 32-character ASCII hex `OTel` trace ID.
#[must_use]
pub fn is_valid_trace_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) && !s.bytes().all(|b| b == b'0')
}

/// Neutralizes ANSI/CSI/OSC/APC/DCS escape sequences and C0/C1/multiline
/// control characters so untrusted log bodies and span labels render safely
/// on a single line without terminal escape injection.
#[must_use]
pub fn sanitize_display_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final byte 0x40..=0x7E
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC / APC / DCS / PM / SOS: terminated by BEL or ST (ESC \)
                Some(']' | '_' | 'P' | '^' | 'X') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                // 2-byte ESC sequence
                Some(_) => {
                    let _ = chars.next();
                }
                None => {}
            }
            continue;
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        let code = ch as u32;
        if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Joins a root debugger expression `root` (e.g. `"life"`) with a visualizer
/// select path `select` (e.g. `"cells[1311]"` or `"[3]"`) into `"life.cells[1311]"`
/// or `"life[3]"`.
#[must_use]
pub fn join_expression_path(root: &str, select: &str) -> String {
    if root.is_empty() {
        return select.to_owned();
    }
    if select.is_empty() {
        return root.to_owned();
    }
    if select.starts_with('[') {
        format!("{root}{select}")
    } else {
        format!("{root}.{select}")
    }
}
