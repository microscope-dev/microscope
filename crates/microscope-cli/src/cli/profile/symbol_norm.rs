//! Compiler-generated anonymous symbol suffix normalization and safe 1-to-1
//! pairing for `--base` profile diffs.
//!
//! Single-profile aggregation stays exact so distinct anonymous functions
//! (`foo__anon_1`, `foo__anon_2`) never merge within one capture. During
//! `--base` diffing, unmatched `before`-only (`gone`) and `after`-only (`new`)
//! rows are paired 1-to-1 when their normalized names match unambiguously.

use std::borrow::Cow;
use std::collections::BTreeMap;

use microscope_engine::profiler::{DiffCost, Keys, Side};

const MAX_LINE_PROXIMITY: u32 = 50;

const PREFIX_RULES: [(&str, &str); 6] = [
    ("__anon_", "__anon"),
    ("__struct_", "__struct"),
    ("__func_", "__func"),
    (".llvm.", ""),
    (".constprop.", ".constprop"),
    (".isra.", ".isra"),
];

const SUFFIX_MARKERS: [&str; 7] = [
    "__anon_",
    "__struct_",
    "__func_",
    "::h",
    ".llvm.",
    ".constprop.",
    ".isra.",
];

/// Strips or canonicalizes unstable compiler-generated disambiguators:
/// - Zig: `__anon_<digits>` -> `__anon`, `__struct_<digits>` -> `__struct`,
///   `__func_<digits>` -> `__func`
/// - Rust legacy hash suffix: trailing `::h<16 lowercase hex>` removed
/// - LLVM/GCC clone suffixes: `.llvm.<digits>` removed,
///   `.constprop.<digits>` -> `.constprop`, `.isra.<digits>` -> `.isra`
#[must_use]
pub fn normalize_compiler_symbol(name: &str) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut pos = 0usize;
    let mut copied_until = 0usize;

    while let Some(rest) = name.get(pos..) {
        if rest.is_empty() {
            break;
        }
        let matched = PREFIX_RULES.iter().find_map(|&(prefix, replacement)| {
            let after = rest.strip_prefix(prefix)?;
            let digits = count_ascii_digits(after);
            (digits > 0).then_some((replacement, prefix.len() + digits))
        });

        if let Some((replacement, span)) = matched {
            let buf = out.get_or_insert_with(|| String::with_capacity(name.len()));
            if let Some(chunk) = name.get(copied_until..pos) {
                buf.push_str(chunk);
            }
            buf.push_str(replacement);
            pos += span;
            copied_until = pos;
        } else {
            pos += rest.chars().next().map_or(1, char::len_utf8);
        }
    }

    out.map_or_else(
        || {
            strip_rust_legacy_hash(name).map_or(Cow::Borrowed(name), |stripped| {
                Cow::Owned(stripped.to_owned())
            })
        },
        |mut buf| {
            if let Some(tail) = name.get(copied_until..) {
                buf.push_str(tail);
            }
            if let Some(stripped) = strip_rust_legacy_hash(&buf) {
                let new_len = stripped.len();
                buf.truncate(new_len);
            }
            Cow::Owned(buf)
        },
    )
}

fn count_ascii_digits(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

fn strip_rust_legacy_hash(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let split = bytes.len() - 19;
    let suffix = bytes.get(split..)?;
    if !suffix.starts_with(b"::h") {
        return None;
    }
    let hex = suffix.get(3..)?;
    if hex.len() == 16 && hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        text.get(..split)
    } else {
        None
    }
}

/// Formats a display label for a row paired via compiler-suffix normalization,
/// e.g. `radix_sort__anon_166487 (was __anon_165876)`.
#[must_use]
pub fn paired_display_name(after_display: &str, after_name: &str, before_name: &str) -> String {
    let mut prefix = 0usize;
    for (a, b) in after_name.chars().zip(before_name.chars()) {
        if a != b {
            break;
        }
        prefix += a.len_utf8();
    }

    let mut was_start = prefix;
    for marker in SUFFIX_MARKERS {
        if let Some(pos) = before_name
            .get(..prefix)
            .and_then(|head| head.rfind(marker))
        {
            let tail = before_name.get(pos..).unwrap_or_default();
            if tail.starts_with(marker) && prefix <= pos + marker.len() + 20 {
                was_start = pos;
                break;
            }
        }
    }

    let was_tail = before_name.get(was_start..).unwrap_or(before_name);
    let was = if !was_tail.is_empty()
        && SUFFIX_MARKERS
            .iter()
            .any(|marker| was_tail.starts_with(marker))
    {
        was_tail
    } else {
        before_name
    };
    format!("{after_display} (was {was})")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedDiffCost {
    pub cost: DiffCost,
    /// Base key matched via compiler-suffix normalization (always on `Side::Base`).
    pub matched_base_key: Option<u32>,
}

struct Candidate<'a> {
    row_idx: usize,
    changed: bool,
    file: Option<&'a str>,
    line: u32,
    module: Option<&'a str>,
}

fn mark_flag(flags: &mut [bool], idx: usize) {
    if let Some(slot) = flags.get_mut(idx) {
        *slot = true;
    }
}

fn is_flagged(flags: &[bool], idx: usize) -> bool {
    flags.get(idx).copied().unwrap_or(false)
}

fn pair_group(
    afters: &[Candidate<'_>],
    befores: &[Candidate<'_>],
    after_to_before: &mut BTreeMap<usize, usize>,
    consumed_before: &mut [bool],
) {
    if afters.is_empty()
        || befores.is_empty()
        || (!afters.iter().any(|c| c.changed) && !befores.iter().any(|c| c.changed))
    {
        return;
    }

    let mut used_a = vec![false; afters.len()];
    let mut used_b = vec![false; befores.len()];

    // Pass 1: group by exact source file (unique 1-to-1, or mutually closest line proximity).
    let mut by_file: BTreeMap<&str, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for (ai, cand) in afters.iter().enumerate() {
        if let Some(file) = cand.file {
            by_file.entry(file).or_default().0.push(ai);
        }
    }
    for (bi, cand) in befores.iter().enumerate() {
        if let Some(file) = cand.file {
            by_file.entry(file).or_default().1.push(bi);
        }
    }

    for (file_a, file_b) in by_file.into_values() {
        if let (&[ai], &[bi]) = (file_a.as_slice(), file_b.as_slice()) {
            if let (Some(a), Some(b)) = (afters.get(ai), befores.get(bi))
                && (a.changed || b.changed)
            {
                mark_flag(&mut used_a, ai);
                mark_flag(&mut used_b, bi);
                after_to_before.insert(a.row_idx, b.row_idx);
                mark_flag(consumed_before, b.row_idx);
            }
            continue;
        }
        if file_a.is_empty() || file_b.is_empty() {
            continue;
        }

        // Mutual strictly-closest line proximity pairing within the same file.
        let closest_b_for_a: Vec<Option<usize>> = file_a
            .iter()
            .map(|&ai| {
                let a_line = afters.get(ai)?.line;
                if a_line == 0 {
                    return None;
                }
                unique_closest_line(a_line, &file_b, |bi| befores.get(bi).map_or(0, |b| b.line))
            })
            .collect();

        for (&ai, &maybe_bi) in file_a.iter().zip(&closest_b_for_a) {
            let Some(bi) = maybe_bi else {
                continue;
            };
            if is_flagged(&used_a, ai) || is_flagged(&used_b, bi) {
                continue;
            }
            let Some(b) = befores.get(bi) else {
                continue;
            };
            let back =
                unique_closest_line(b.line, &file_a, |idx| afters.get(idx).map_or(0, |a| a.line));
            if back == Some(ai)
                && let Some(a) = afters.get(ai)
                && (a.changed || b.changed)
            {
                mark_flag(&mut used_a, ai);
                mark_flag(&mut used_b, bi);
                after_to_before.insert(a.row_idx, b.row_idx);
                mark_flag(consumed_before, b.row_idx);
            }
        }
    }

    // Pass 2: unique 1-to-1 fallback within the same module when remaining
    // unmatched entries have compatible (same or absent) file metadata.
    let rem_a: Vec<usize> = (0..afters.len())
        .filter(|&i| !is_flagged(&used_a, i))
        .collect();
    let rem_b: Vec<usize> = (0..befores.len())
        .filter(|&i| !is_flagged(&used_b, i))
        .collect();
    if let (&[ai], &[bi]) = (rem_a.as_slice(), rem_b.as_slice())
        && let (Some(a), Some(b)) = (afters.get(ai), befores.get(bi))
        && (a.changed || b.changed)
    {
        let mod_ok = a.module == b.module || a.module.is_none() || b.module.is_none();
        let file_ok = a.file == b.file || a.file.is_none() || b.file.is_none();
        if mod_ok && file_ok {
            after_to_before.insert(a.row_idx, b.row_idx);
            mark_flag(consumed_before, b.row_idx);
        }
    }
}

/// Pairs unmatched `after`-only (`new`) and `before`-only (`gone`) rows from
/// `diff_costs` when they have an unambiguous 1-to-1 match after compiler
/// suffix normalization.
#[must_use]
pub fn pair_normalized_diffs(
    rows: Vec<DiffCost>,
    keys: &Keys<'_>,
    base_keys: &Keys<'_>,
    enabled: bool,
) -> Vec<PairedDiffCost> {
    if !enabled {
        return rows
            .into_iter()
            .map(|cost| PairedDiffCost {
                cost,
                matched_base_key: None,
            })
            .collect();
    }

    let in_own: u64 = rows.iter().fold(0u64, |acc, r| acc.saturating_add(r.own));
    let in_base_own: u64 = rows
        .iter()
        .fold(0u64, |acc, r| acc.saturating_add(r.base_own));

    let mut groups: BTreeMap<String, (Vec<Candidate<'_>>, Vec<Candidate<'_>>)> = BTreeMap::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let is_after_only = row.side == Side::Current && row.base_own == 0 && row.base_total == 0;
        let is_before_only = row.side == Side::Base && row.own == 0 && row.total == 0;
        if !is_after_only && !is_before_only {
            continue;
        }
        let owner = if is_after_only { keys } else { base_keys };
        let raw_name = owner.name(row.key);
        let norm = normalize_compiler_symbol(&raw_name);
        let changed = matches!(norm, Cow::Owned(_));
        let (file, line) = owner
            .location(row.key)
            .map_or((None, 0), |(f, l)| (Some(f), l));
        let module = owner.module(row.key);
        let entry = groups.entry(norm.into_owned()).or_default();
        let candidate = Candidate {
            row_idx,
            changed,
            file,
            line,
            module,
        };
        if is_after_only {
            entry.0.push(candidate);
        } else {
            entry.1.push(candidate);
        }
    }

    let mut after_to_before: BTreeMap<usize, usize> = BTreeMap::new();
    let mut consumed_before = vec![false; rows.len()];
    for (afters, befores) in groups.into_values() {
        pair_group(
            &afters,
            &befores,
            &mut after_to_before,
            &mut consumed_before,
        );
    }

    let mut out = Vec::with_capacity(rows.len().saturating_sub(after_to_before.len()));
    for (idx, row) in rows.iter().enumerate() {
        if is_flagged(&consumed_before, idx) {
            continue;
        }
        if let Some(&before_idx) = after_to_before.get(&idx)
            && let Some(before) = rows.get(before_idx)
        {
            out.push(PairedDiffCost {
                cost: DiffCost {
                    key: row.key,
                    side: Side::Current,
                    own: row.own,
                    total: row.total,
                    base_own: before.base_own,
                    base_total: before.base_total,
                },
                matched_base_key: Some(before.key),
            });
        } else {
            out.push(PairedDiffCost {
                cost: *row,
                matched_base_key: None,
            });
        }
    }

    debug_assert_eq!(
        out.iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.cost.own)),
        in_own,
        "symbol normalization must conserve total after own weight"
    );
    debug_assert_eq!(
        out.iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.cost.base_own)),
        in_base_own,
        "symbol normalization must conserve total before own weight"
    );
    out
}

fn unique_closest_line(
    target_line: u32,
    candidates: &[usize],
    line_of: impl Fn(usize) -> u32,
) -> Option<usize> {
    let mut best: Option<(u32, usize)> = None;
    let mut tied = false;
    for &idx in candidates {
        let line = line_of(idx);
        if line == 0 {
            continue;
        }
        let dist = target_line.abs_diff(line);
        if dist > MAX_LINE_PROXIMITY {
            continue;
        }
        match best {
            None => {
                best = Some((dist, idx));
                tied = false;
            }
            Some((best_dist, _)) if dist < best_dist => {
                best = Some((dist, idx));
                tied = false;
            }
            Some((best_dist, _)) if dist == best_dist => {
                tied = true;
            }
            Some(_) => {}
        }
    }
    (!tied).then(|| best.map(|(_, idx)| idx)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_zig_rust_and_llvm_compiler_suffixes() {
        assert_eq!(
            normalize_compiler_symbol("radix_sort__anon_165876"),
            "radix_sort__anon"
        );
        assert_eq!(
            normalize_compiler_symbol("radix_sort__func_28"),
            "radix_sort__func"
        );
        assert_eq!(
            normalize_compiler_symbol("lsm.Table__struct_42.getOrPutInternal__anon_189494"),
            "lsm.Table__struct.getOrPutInternal__anon"
        );
        assert_eq!(
            normalize_compiler_symbol("crate::foo::h7a3f9c2e1b04d812"),
            "crate::foo"
        );
        assert_eq!(
            normalize_compiler_symbol("crate::foo::h7a3f9c2e1b04d812.llvm.987654321"),
            "crate::foo"
        );
        assert_eq!(normalize_compiler_symbol("foo.llvm.1234567890"), "foo");
        assert_eq!(
            normalize_compiler_symbol("foo.constprop.0"),
            "foo.constprop"
        );
        assert_eq!(normalize_compiler_symbol("foo.isra.12"), "foo.isra");

        // Unchanged symbols borrow without allocation.
        assert!(matches!(
            normalize_compiler_symbol("plain_function"),
            Cow::Borrowed("plain_function")
        ));
        assert!(matches!(
            normalize_compiler_symbol("short::h1234"),
            Cow::Borrowed("short::h1234")
        ));
        assert!(matches!(
            normalize_compiler_symbol("foo__anon_notdigits"),
            Cow::Borrowed("foo__anon_notdigits")
        ));
    }

    #[test]
    fn paired_display_name_highlights_changed_suffix() {
        assert_eq!(
            paired_display_name(
                "radix_sort__anon_166487",
                "radix_sort__anon_166487",
                "radix_sort__anon_165876"
            ),
            "radix_sort__anon_166487 (was __anon_165876)"
        );
        assert_eq!(
            paired_display_name(
                "foo::h91e2a004c7f12345",
                "foo::h91e2a004c7f12345",
                "foo::h7a3f9c2e1b04d812"
            ),
            "foo::h91e2a004c7f12345 (was ::h7a3f9c2e1b04d812)"
        );
        assert_eq!(
            paired_display_name("foo.llvm.222", "foo.llvm.222", "foo.llvm.111"),
            "foo.llvm.222 (was .llvm.111)"
        );
        assert_eq!(
            paired_display_name("foo", "foo", "foo.llvm.111"),
            "foo (was .llvm.111)"
        );
    }
}
