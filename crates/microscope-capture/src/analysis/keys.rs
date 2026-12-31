//! Dense `u32` key table indexing frames, tasks, labels, and syscalls for a `Capture`.
//!
//! Building `Keys` once per `Granularity` lets aggregation, filtering, and
//! timelines operate on compact integer keys and defer string formatting until
//! presentation.

use std::borrow::Cow;

use foldhash::HashMap;

use serde::Deserialize;

use super::{CallTree, Costs, Query, index};
use crate::CodeRole;
use crate::capture::Capture;
use crate::capture::records::{FrameKind, NONE, Truncation, role_of};

/// `Function` expands full inline chains, whereas `PhysicalFunction` keeps only
/// the outermost (non-inlined) frame in `frame_lines`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Granularity {
    #[default]
    Function,

    #[serde(rename = "physical")]
    PhysicalFunction,

    Line,

    Address,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    Function { function: u32 },

    Line { function: u32, file: u32, line: u32 },

    Address { frame: u32 },

    Truncation { reason: u8, module: u32 },

    Task { function: u32, frame: u32 },

    Group { task: u32 },

    Label { label: u32 },

    Syscall { abi: u8, number: u32 },
}

pub type Label<'a> = (&'a str, Option<&'a str>);

/// Byte-slice coordinates `(key_start, key_end, val_start, val_end)` into `Capture::strings`.
/// `val_start == u32::MAX` encodes `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LabelSpan {
    key_start: u32,
    key_end: u32,
    val_start: u32,
    val_end: u32,
}

impl LabelSpan {
    #[inline]
    fn resolve(self, strings: &[u8]) -> Label<'_> {
        let key = std::str::from_utf8(
            strings
                .get(self.key_start as usize..self.key_end as usize)
                .unwrap_or_default(),
        )
        .unwrap_or_default();
        let val = (self.val_start != NONE).then(|| {
            std::str::from_utf8(
                strings
                    .get(self.val_start as usize..self.val_end as usize)
                    .unwrap_or_default(),
            )
            .unwrap_or_default()
        });
        (key, val)
    }
}

/// Owned, `'static` key tables cached on `CaptureView` across RPCs for a given `Granularity`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "compact feature flags avoid scanning all frames during query fast-path dispatch"
)]
pub struct KeysIndex {
    granularity: Granularity,
    canonical: Vec<u32>,
    starts: Vec<u32>,
    flat: Vec<u32>,
    kinds: Vec<KeyKind>,
    roles: Vec<CodeRole>,
    interpreted: Vec<bool>,
    has_dispatch: bool,
    has_wrapper: bool,
    has_interpreter: bool,
    has_interpreted: bool,
    tasks: Vec<u32>,
    groups: Vec<u32>,
    label_spans: Vec<LabelSpan>,
    label_rows: HashMap<(String, Option<String>), u32>,
    label_roots: Vec<u32>,
    syscalls: HashMap<KeyKind, u32>,
    spans: Vec<Vec<(i64, i64, u32)>>,
    task_labels: Vec<Vec<u32>>,
    aliases: Vec<super::SymbolAliasGroup>,
    shared_mask: std::sync::OnceLock<Vec<bool>>,
}

enum KeysBacking<'a> {
    Owned(Box<KeysIndex>),
    Borrowed(&'a KeysIndex),
}

impl KeysBacking<'_> {
    #[inline]
    const fn get(&self) -> &KeysIndex {
        match self {
            Self::Owned(idx) => idx,
            Self::Borrowed(idx) => idx,
        }
    }
}

pub struct Keys<'a> {
    capture: &'a Capture,
    backing: KeysBacking<'a>,
    labels: Vec<Label<'a>>,
}

impl Keys<'_> {
    pub(crate) fn setting(&self, key: &str) -> Option<&str> {
        self.capture.setting(key)
    }
}

/// Strips compiler hot/cold section split suffixes (`.cold`, `.warm`, with an
/// optional `.N` numeric suffix, e.g. `gc_collect_main.warm`, `foo.cold.0`) so
/// split fragments of one native function group and display as a single entry.
fn strip_split_section(mut name: &str) -> &str {
    loop {
        let candidate = name
            .rsplit_once('.')
            .filter(|(_, digits)| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
            .map_or(name, |(base, _)| base);
        let Some((base, suffix)) = candidate.rsplit_once('.') else {
            return name;
        };
        if base.is_empty() || base.ends_with('.') || !matches!(suffix, "cold" | "warm") {
            return name;
        }
        name = base;
    }
}

/// Maps duplicate function records (e.g. from reloaded modules or `.warm`/`.cold`
/// hot/cold splits of the same native function) to a single canonical row.
fn canonical_functions(capture: &Capture) -> Vec<u32> {
    #[derive(Clone, Copy)]
    struct UnsplitEntry {
        canonical: u32,
        file: u32,
        line: u32,
    }

    let mut first: HashMap<(&str, u32, u32, u32, u8), u32> = HashMap::with_capacity_and_hasher(
        capture.functions.len(),
        foldhash::fast::RandomState::default(),
    );
    // Maps `(base_name, module_path, role)` to a unique non-split canonical row
    // (or `None` if multiple distinct declared locations share that name in the
    // same module) so a location-less `.cold`/`.warm` fragment merges cleanly.
    let mut unsplit_by_name: HashMap<(&str, u32, u8), Option<UnsplitEntry>> =
        HashMap::with_capacity_and_hasher(
            capture.functions.len(),
            foldhash::fast::RandomState::default(),
        );

    for (function, record) in (0_u32..).zip(&capture.functions) {
        let raw = capture.string(record.name);
        let base = strip_split_section(raw);
        if base.len() != raw.len() {
            continue;
        }
        let path = match record.module {
            NONE => NONE,
            module => capture.module(module).path,
        };
        let identity = (base, path, record.file, record.line, record.role);
        let canonical = *first.entry(identity).or_insert(function);
        unsplit_by_name
            .entry((base, path, record.role))
            .and_modify(|existing| {
                if let Some(entry) = *existing
                    && (entry.file, entry.line) != (record.file, record.line)
                {
                    *existing = None;
                }
            })
            .or_insert(Some(UnsplitEntry {
                canonical,
                file: record.file,
                line: record.line,
            }));
    }

    (0_u32..)
        .zip(&capture.functions)
        .map(|(function, record)| {
            let raw = capture.string(record.name);
            let base = strip_split_section(raw);
            let path = match record.module {
                NONE => NONE,
                module => capture.module(module).path,
            };
            let identity = (base, path, record.file, record.line, record.role);
            if let Some(&canonical) = first.get(&identity) {
                return canonical;
            }
            if base.len() < raw.len()
                && record.file == NONE
                && record.line == 0
                && let Some(&Some(entry)) = unsplit_by_name.get(&(base, path, record.role))
            {
                return entry.canonical;
            }
            *first.entry(identity).or_insert(function)
        })
        .collect()
}

fn frame_keys(
    capture: &Capture,
    granularity: Granularity,
    canonical: &[u32],
    frame: u32,
    key: &mut impl FnMut(KeyKind) -> u32,
    flat: &mut Vec<u32>,
) {
    let record = capture.frame(frame);
    if record.kind == FrameKind::Truncated as u8 {
        let reason = Truncation::from_number(record.address).map_or(0, |reason| reason as u8);
        flat.push(key(KeyKind::Truncation {
            reason,
            module: record.module,
        }));
        return;
    }

    let lines = capture.frame_lines(frame);
    let named = FrameKind::from_number(record.kind).is_some_and(FrameKind::named);
    let lines = match granularity {
        Granularity::Address if named => lines,
        Granularity::Address => crate::capture::records::LinesView::default(),
        Granularity::PhysicalFunction => {
            if lines.is_empty() {
                lines
            } else {
                lines.slice(lines.len() - 1..lines.len())
            }
        }
        Granularity::Function | Granularity::Line => lines,
    };

    if lines.is_empty() {
        flat.push(key(KeyKind::Address { frame }));
    }

    let by_line =
        granularity == Granularity::Line || (granularity == Granularity::Address && named);
    for line in lines {
        #[expect(
            clippy::indexing_slicing,
            reason = "`canonical` has an entry per function, and `validate` checks a line's"
        )]
        let function = canonical[line.function as usize];
        flat.push(key(if by_line {
            KeyKind::Line {
                function,
                file: line.file,
                line: line.number,
            }
        } else {
            KeyKind::Function { function }
        }));
    }
}

fn short_file(file: &str) -> &str {
    if file.starts_with("node:") {
        return file;
    }

    microscope_primitives::TargetPath::new(file).basename_or_raw()
}

#[expect(
    clippy::indexing_slicing,
    reason = "`Keys::new` gives `starts` an entry per frame and one past, each within \
              `flat`, whose keys are all below `keys`"
)]
fn interpreted(capture: &Capture, starts: &[u32], flat: &[u32], keys: usize) -> Vec<bool> {
    let mut interpreted = vec![false; keys];
    for (frame, record) in capture.frames.iter().enumerate() {
        if record.kind == FrameKind::Interpreted as u8 {
            for &key in &flat[starts[frame] as usize..starts[frame + 1] as usize] {
                interpreted[key as usize] = true;
            }
        }
    }

    interpreted
}

fn code_role(capture: &Capture, kind: KeyKind) -> CodeRole {
    let number = match kind {
        KeyKind::Function { function } | KeyKind::Line { function, .. } => {
            capture.function(function).role
        }
        KeyKind::Address { frame } => capture.frame(frame).role,
        KeyKind::Truncation { .. }
        | KeyKind::Task { .. }
        | KeyKind::Group { .. }
        | KeyKind::Label { .. }
        | KeyKind::Syscall { .. } => 0,
    };

    // A newer version may have more of them.
    role_of(number).unwrap_or_default()
}

impl KeysIndex {
    #[expect(
        clippy::too_many_lines,
        reason = "builds all key tables, role flags, tasks, and label spans in one pass"
    )]
    #[must_use]
    pub fn new(capture: &Capture, granularity: Granularity) -> Self {
        let _span = crate::span!("analysis keys");
        let est_keys = capture.functions.len().max(capture.frames.len() / 2);
        let mut kinds = Vec::with_capacity(est_keys);
        let mut known: HashMap<KeyKind, u32> =
            HashMap::with_capacity_and_hasher(est_keys, foldhash::fast::RandomState::default());
        let mut key = |kind: KeyKind| {
            *known.entry(kind).or_insert_with(|| {
                kinds.push(kind);
                index(kinds.len() - 1)
            })
        };

        let canonical = canonical_functions(capture);
        let mut starts = Vec::with_capacity(capture.frames.len() + 1);
        let mut flat = Vec::with_capacity(capture.frames.len());
        for frame in 0..index(capture.frames.len()) {
            starts.push(index(flat.len()));
            frame_keys(capture, granularity, &canonical, frame, &mut key, &mut flat);
        }

        starts.push(index(flat.len()));

        let base_len = kinds.len();
        let interpreted = interpreted(capture, &starts, &flat, base_len);
        let has_script_frames = interpreted.iter().any(|&v| v);
        let mut has_dispatch = false;
        let mut has_wrapper = false;
        let mut has_vm_role = false;
        let mut roles: Vec<CodeRole> = Vec::with_capacity(base_len);
        for &kind in &kinds {
            let role = code_role(capture, kind);
            match role {
                CodeRole::Dispatch => has_dispatch = true,
                CodeRole::Wrapper => has_wrapper = true,
                CodeRole::Interpreter => has_vm_role = true,
                _ => {}
            }
            roles.push(role);
        }

        let mut tasks = vec![NONE; base_len];
        for i in 0..base_len {
            let kind = kinds[i];
            let task = match kind {
                KeyKind::Function { function } | KeyKind::Line { function, .. } => KeyKind::Task {
                    function,
                    frame: NONE,
                },
                KeyKind::Address { frame } => KeyKind::Task {
                    function: NONE,
                    frame,
                },
                KeyKind::Truncation { .. }
                | KeyKind::Task { .. }
                | KeyKind::Group { .. }
                | KeyKind::Label { .. }
                | KeyKind::Syscall { .. } => {
                    continue;
                }
            };

            tasks[i] = *known.entry(task).or_insert_with(|| {
                kinds.push(task);
                roles.push(CodeRole::Ordinary);
                index(kinds.len() - 1)
            });
        }

        let mut add = |kind: KeyKind| {
            kinds.push(kind);
            roles.push(CodeRole::Ordinary);
            index(kinds.len() - 1)
        };

        let groups = (0..index(capture.tasks.len()))
            .chain([NONE])
            .map(|task| add(KeyKind::Group { task }))
            .collect();

        let found = labels(capture);
        let label_roots = (0..index(found.spans_meta.len()))
            .chain([NONE])
            .map(|label| add(KeyKind::Label { label }))
            .collect();

        let mut syscalls = HashMap::default();
        for call in &capture.syscalls {
            let kind = KeyKind::Syscall {
                abi: call.abi,
                number: call.number,
            };
            syscalls.entry(kind).or_insert_with(|| add(kind));
        }

        tasks.resize(kinds.len(), NONE);
        Self {
            granularity,
            canonical,
            starts,
            flat,
            kinds,
            roles,
            interpreted,
            has_dispatch,
            has_wrapper,
            has_interpreter: has_vm_role,
            has_interpreted: has_script_frames,
            tasks,
            groups,
            label_spans: found.spans_meta,
            label_rows: found.rows,
            label_roots,
            syscalls,
            spans: found.spans,
            task_labels: found.tasks,
            aliases: super::parse_symbol_aliases(capture),
            shared_mask: std::sync::OnceLock::new(),
        }
    }
}

impl<'a> Keys<'a> {
    #[must_use]
    pub fn new(capture: &'a Capture, granularity: Granularity) -> Self {
        let index = KeysIndex::new(capture, granularity);
        let labels = if index.label_spans.is_empty() {
            Vec::new()
        } else {
            index
                .label_spans
                .iter()
                .map(|span| span.resolve(&capture.strings))
                .collect()
        };
        Self {
            capture,
            backing: KeysBacking::Owned(Box::new(index)),
            labels,
        }
    }

    #[must_use]
    pub fn from_index(capture: &'a Capture, index: &'a KeysIndex) -> Self {
        let labels = if index.label_spans.is_empty() {
            Vec::new()
        } else {
            index
                .label_spans
                .iter()
                .map(|span| span.resolve(&capture.strings))
                .collect()
        };
        Self {
            capture,
            backing: KeysBacking::Borrowed(index),
            labels,
        }
    }

    #[inline]
    const fn idx(&self) -> &KeysIndex {
        self.backing.get()
    }

    #[must_use]
    pub fn labels(&self) -> &[Label<'a>] {
        &self.labels
    }

    #[expect(clippy::indexing_slicing, reason = "label rows are rows of `labels`")]
    #[must_use]
    pub fn label_of(&self, label: u32) -> Label<'a> {
        self.labels[label as usize]
    }

    #[must_use]
    pub fn label(&self, key: &str, value: Option<&str>) -> Option<u32> {
        let idx = self.idx();
        if idx.label_rows.is_empty() {
            return None;
        }
        idx.label_rows
            .get(&(key.to_owned(), value.map(str::to_owned)))
            .copied()
    }

    #[must_use]
    pub fn label_key(&self, label: u32) -> u32 {
        let roots = &self.idx().label_roots;
        roots
            .get(label as usize)
            .copied()
            .or_else(|| roots.last().copied())
            .unwrap_or(NONE)
    }

    #[must_use]
    pub fn syscall(&self, abi: u8, number: u32) -> u32 {
        self.idx()
            .syscalls
            .get(&KeyKind::Syscall { abi, number })
            .copied()
            .unwrap_or(NONE)
    }

    pub fn spans(&self, thread: u32) -> &[(i64, i64, u32)] {
        self.idx()
            .spans
            .get(thread as usize)
            .map_or(&[], Vec::as_slice)
    }

    pub fn task_labels(&self, task: u32) -> &[u32] {
        self.idx()
            .task_labels
            .get(task as usize)
            .map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub const fn granularity(&self) -> Granularity {
        self.idx().granularity
    }

    #[must_use]
    pub const fn count(&self) -> usize {
        self.idx().kinds.len()
    }

    #[must_use]
    #[expect(
        clippy::indexing_slicing,
        reason = "`starts` has an entry per frame of the capture and one past, each within `flat`"
    )]
    pub fn frame(&self, frame: u32) -> &[u32] {
        let idx = self.idx();
        let frame = frame as usize;
        &idx.flat[idx.starts[frame] as usize..idx.starts[frame + 1] as usize]
    }

    #[must_use]
    #[expect(clippy::indexing_slicing, reason = "keys are rows of `kinds`")]
    pub fn kind(&self, key: u32) -> KeyKind {
        self.idx().kinds[key as usize]
    }

    #[must_use]
    #[expect(clippy::indexing_slicing, reason = "`roles` has an entry per key")]
    pub fn role(&self, key: u32) -> CodeRole {
        self.idx().roles[key as usize]
    }

    #[must_use]
    pub fn interpreted(&self, key: u32) -> bool {
        self.idx()
            .interpreted
            .get(key as usize)
            .copied()
            .unwrap_or(false)
    }

    #[inline]
    pub(crate) const fn has_dispatch(&self) -> bool {
        self.idx().has_dispatch
    }

    #[inline]
    pub(crate) const fn has_wrapper(&self) -> bool {
        self.idx().has_wrapper
    }

    #[inline]
    pub(crate) const fn has_interpreter(&self) -> bool {
        self.idx().has_interpreter
    }

    #[inline]
    pub(crate) const fn has_interpreted(&self) -> bool {
        self.idx().has_interpreted
    }

    #[must_use]
    #[expect(clippy::indexing_slicing, reason = "`tasks` has an entry per key")]
    pub fn task(&self, key: u32) -> Option<u32> {
        Some(self.idx().tasks[key as usize]).filter(|task| *task != NONE)
    }

    #[must_use]
    pub fn group(&self, task: u32) -> u32 {
        let groups = &self.idx().groups;
        groups
            .get(task as usize)
            .copied()
            .or_else(|| groups.last().copied())
            .unwrap_or(NONE)
    }

    pub fn find(&self, kind: KeyKind) -> Option<u32> {
        self.idx()
            .kinds
            .iter()
            .position(|known| *known == kind)
            .map(index)
    }

    /// Returns the shared-code alias group for `key`, if this function shares
    /// its exact machine-code range with other exported symbols.
    #[must_use]
    pub fn alias_group(&self, key: u32) -> Option<&super::SymbolAliasGroup> {
        let name = match self.kind(key) {
            KeyKind::Function { function } | KeyKind::Line { function, .. } => {
                self.function_name(function)
            }
            _ => return None,
        };
        let module = self.module(key);
        self.idx().aliases.iter().find(|group| {
            group.primary == name.as_ref()
                && (module.is_none()
                    || group.module.is_empty()
                    || module == Some(group.module.as_str())
                    || module == Some(module_basename(&group.module)))
        })
    }

    #[must_use]
    pub fn named(&self, name: &str) -> Vec<u32> {
        let direct = self.named_direct(name);
        if !direct.is_empty() || self.idx().aliases.is_empty() {
            return direct;
        }
        let mut aliased = Vec::new();
        for group in &self.idx().aliases {
            if group.aliases.iter().any(|a| a == name) {
                for key in self.named_direct(&group.primary) {
                    if !aliased.contains(&key) {
                        aliased.push(key);
                    }
                }
            }
        }
        aliased
    }

    fn named_direct(&self, name: &str) -> Vec<u32> {
        // Exact match on formatted key name, excluding line-less `KeyKind::Line`
        // keys so a bare function name doesn't match only the line-less key and
        // hide line-attributed keys of the same function.
        let exact: Vec<u32> = (0..index(self.count()))
            .filter(|&key| {
                !matches!(
                    self.kind(key),
                    KeyKind::Line {
                        file: NONE,
                        line: 0,
                        ..
                    }
                ) && self.name(key) == name
            })
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        if self.granularity() == Granularity::Line {
            let lines: Vec<u32> = (0..index(self.count()))
                .filter(|&key| match self.kind(key) {
                    KeyKind::Line { function, .. } => self.function_name(function) == name,
                    _ => false,
                })
                .collect();
            if !lines.is_empty() {
                return lines;
            }
        }
        let qualified: Vec<u32> = (0..index(self.count()))
            .filter(|&key| self.qualified(key) == name)
            .collect();
        if !qualified.is_empty() || name.is_empty() {
            return qualified;
        }
        // Accept `name@file:line` or bare `file:line` / `basename:line` selectors.
        if let Some(matched) = self.named_by_location(name) {
            return matched;
        }
        let prefixed: Vec<u32> = (0..index(self.count()))
            .filter(|&key| {
                let candidate = match self.kind(key) {
                    KeyKind::Line { function, .. } => self.function_name(function),
                    _ => Cow::Owned(self.name(key)),
                };
                candidate
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('('))
            })
            .collect();
        if !prefixed.is_empty() {
            return prefixed;
        }
        // Accept `::`-suffix matches (e.g. `operator()` -> `alpha_work::operator()`,
        // or `alpha_work::operator()` -> `ns::alpha_work::operator()`).
        (0..index(self.count()))
            .filter(|&key| {
                let candidate = match self.kind(key) {
                    KeyKind::Line { function, .. } | KeyKind::Function { function } => {
                        self.function_name(function)
                    }
                    _ => return false,
                };
                candidate
                    .strip_suffix(name)
                    .is_some_and(|prefix| prefix.ends_with("::"))
                    || microscope_primitives::rust_names::spells(&candidate, name)
            })
            .collect()
    }

    /// Expands canonical keys to every raw `capture.functions` index sharing
    /// their canonical identity (including duplicate rows across reloaded or
    /// multi-process modules).
    #[must_use]
    pub fn functions_of(&self, keys: &[u32]) -> std::collections::BTreeSet<u32> {
        let canonical = &self.idx().canonical;
        let mut wanted = std::collections::BTreeSet::new();
        for &key in keys {
            if let KeyKind::Function { function } | KeyKind::Line { function, .. } = self.kind(key)
            {
                let canon = canonical
                    .get(function as usize)
                    .copied()
                    .unwrap_or(function);
                wanted.insert(canon);
            }
        }
        let mut rows = std::collections::BTreeSet::new();
        if wanted.is_empty() {
            return rows;
        }
        for (raw, &canon) in canonical.iter().enumerate() {
            if wanted.contains(&canon)
                && let Ok(id) = u32::try_from(raw)
            {
                rows.insert(id);
            }
        }
        rows
    }

    /// Resolves `name` against sampled keys (`total > 0` in `costs`) when
    /// multiple distinct functions match, returning either the resolved keys or
    /// a ranked ambiguity error string with copy-pasteable selectors (capped to
    /// at most `limit` shown candidates).
    ///
    /// Returns `Ok(Vec::new())` when nothing in the profile matches `name`, or
    /// when `sampled_only` is true and every matching symbol had 0 samples.
    pub fn resolve_named(
        &self,
        name: &str,
        costs: Option<&Costs>,
        sampled_only: bool,
        limit: usize,
    ) -> Result<Vec<u32>, String> {
        let shown_limit = limit.max(1);
        let named = self.named(name);
        if named.is_empty() {
            return Ok(Vec::new());
        }
        if named.len() == 1 || self.same_function(&named) {
            if sampled_only
                && let Some(costs) = costs
                && !named
                    .iter()
                    .any(|&k| costs.rows.iter().any(|row| row.key == k && row.total > 0))
            {
                return Ok(Vec::new());
            }
            return Ok(named);
        }

        if let Some(costs) = costs {
            let weights: std::collections::BTreeMap<u32, (u64, u64)> = costs
                .rows
                .iter()
                .map(|row| (row.key, (row.total, row.own)))
                .collect();
            let mut sampled: Vec<(u32, u64, u64)> = named
                .iter()
                .filter_map(|&key| {
                    let &(total, own) = weights.get(&key)?;
                    (total > 0).then_some((key, total, own))
                })
                .collect();
            let omitted = named.len().saturating_sub(sampled.len());
            if !sampled.is_empty() {
                let sampled_keys: Vec<u32> = sampled.iter().map(|&(key, ..)| key).collect();
                if sampled_keys.len() == 1 || self.same_function(&sampled_keys) {
                    return Ok(sampled_keys);
                }
                sampled.sort_by(|a, b| (b.1, b.2, a.0).cmp(&(a.1, a.2, b.0)));
                let mut candidates = sampled
                    .iter()
                    .take(shown_limit)
                    .map(|&(key, total, _)| {
                        #[expect(
                            clippy::cast_precision_loss,
                            reason = "percentages need no more precision than f64's"
                        )]
                        let pct = if costs.weight == 0 {
                            0.0
                        } else {
                            total as f64 * 100.0 / costs.weight as f64
                        };
                        format!("  {pct:5.1}%  {}", self.exact_name(key))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let hidden = sampled.len().saturating_sub(shown_limit);
                if hidden > 0 {
                    use std::fmt::Write as _;
                    let _ = write!(
                        candidates,
                        "\n  ... and {hidden} more (pass --limit {} to see all)",
                        sampled.len()
                    );
                }
                if omitted > 0 {
                    use std::fmt::Write as _;
                    let noun = if omitted == 1 { "symbol" } else { "symbols" };
                    let _ = write!(
                        candidates,
                        "\n  ({omitted} other matching {noun} had 0 samples)"
                    );
                }
                return Err(format!(
                    "{} things are named {name}; use a more exact name:\n{candidates}",
                    sampled.len()
                ));
            }
            if sampled_only {
                return Ok(Vec::new());
            }
        }

        let mut candidates = named
            .iter()
            .take(shown_limit)
            .map(|&key| format!("  {}", self.qualified(key)))
            .collect::<Vec<_>>()
            .join("\n");
        let hidden = named.len().saturating_sub(shown_limit);
        if hidden > 0 {
            use std::fmt::Write as _;
            let _ = write!(
                candidates,
                "\n  ... and {hidden} more (pass --limit {} to see all)",
                named.len()
            );
        }
        Err(format!(
            "{} things are named {name}; use a more exact name:\n{candidates}",
            named.len()
        ))
    }

    fn named_by_location(&self, query: &str) -> Option<Vec<u32>> {
        let (wanted_name, loc) = if let Some((n, rest)) = query.rsplit_once('@') {
            (Some(n), rest)
        } else {
            (None, query)
        };
        let (wanted_file, line_str) = loc.rsplit_once(':')?;
        if wanted_file.is_empty() || line_str.is_empty() {
            return None;
        }
        let wanted_line: u32 = line_str.parse().ok()?;
        if wanted_line == 0 {
            return None;
        }
        let slash_suffix = format!("/{wanted_file}");
        let file_matches = |file: &str| file == wanted_file || file.ends_with(&slash_suffix);
        let name_matches = |key: u32| {
            wanted_name.is_none_or(|wanted| {
                let fname = match self.kind(key) {
                    KeyKind::Function { function } | KeyKind::Line { function, .. } => {
                        self.function_name(function)
                    }
                    _ => Cow::Owned(self.name(key)),
                };
                fname.as_ref() == wanted
                    || fname
                        .strip_suffix(wanted)
                        .is_some_and(|prefix| prefix.ends_with("::"))
            })
        };
        let matched: Vec<u32> = (0..index(self.count()))
            .filter(|&key| {
                self.location(key)
                    .is_some_and(|(file, line)| line == wanted_line && file_matches(file))
                    && name_matches(key)
            })
            .collect();
        if !matched.is_empty() {
            return Some(matched);
        }
        // Under Function granularity, also match body lines recorded for a function
        // (e.g. `--focus highway_inflate.cpp:593` where 593 is inside the lambda body).
        let canonical = &self.idx().canonical;
        let mut funcs_at_line = std::collections::BTreeSet::new();
        for row in &self.capture.lines {
            if row.number == wanted_line && row.file != NONE {
                let file = self.capture.string(row.file);
                if file_matches(file) {
                    let raw = row.function;
                    let canon = canonical.get(raw as usize).copied().unwrap_or(raw);
                    funcs_at_line.insert(canon);
                }
            }
        }
        if funcs_at_line.is_empty() {
            return None;
        }
        let body_matched: Vec<u32> = (0..index(self.count()))
            .filter(|&key| {
                let KeyKind::Function { function } = self.kind(key) else {
                    return false;
                };
                funcs_at_line.contains(&function) && name_matches(key)
            })
            .collect();
        (!body_matched.is_empty()).then_some(body_matched)
    }

    #[must_use]
    pub fn same_function(&self, keys: &[u32]) -> bool {
        let mut identity: Option<(&str, u32)> = None;
        let mut declared: Option<(u32, u32)> = None;
        for &key in keys {
            let (KeyKind::Function { function } | KeyKind::Line { function, .. }) = self.kind(key)
            else {
                return false;
            };
            let record = self.capture.function(function);
            let module_path = match record.module {
                NONE => NONE,
                module => self.capture.module(module).path,
            };
            let key_identity = (
                strip_split_section(self.capture.string(record.name)),
                module_path,
            );
            match identity {
                None => identity = Some(key_identity),
                Some(first) if first != key_identity => return false,
                Some(_) => {}
            }
            let decl = (record.file, record.line);
            if decl.0 != NONE {
                match declared {
                    None => declared = Some(decl),
                    Some(first) if first != decl => return false,
                    Some(_) => {}
                }
            }
        }
        identity.is_some()
    }

    #[must_use]
    pub fn similar(&self, name: &str, limit: usize) -> Vec<u32> {
        let wanted = name.to_lowercase();
        if wanted.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<(usize, u32)> = (0..index(self.count()))
            .filter(|&key| {
                matches!(
                    self.kind(key),
                    KeyKind::Function { .. } | KeyKind::Line { .. }
                )
            })
            .filter_map(|key| {
                let name = self.name(key);
                name.to_lowercase()
                    .contains(&wanted)
                    .then_some((name.len(), key))
            })
            .collect();
        found.sort_unstable();
        found.into_iter().take(limit).map(|(_, key)| key).collect()
    }

    #[must_use]
    pub fn qualified(&self, key: u32) -> String {
        let mut parts = Vec::new();
        if let Some(module) = self.module(key) {
            parts.push(module.to_owned());
        }
        if let Some((file, line)) = self.location(key) {
            parts.push(format!("{file}:{line}"));
        }
        format!("{} [{}]", self.name(key), parts.join(", "))
    }

    #[must_use]
    pub fn exact_name(&self, key: u32) -> String {
        let mask = self.idx().shared_mask.get_or_init(|| {
            let n = self.count();
            let mut is_shared = vec![false; n];
            let mut seen: HashMap<Cow<'_, str>, usize> =
                HashMap::with_capacity_and_hasher(n, foldhash::fast::RandomState::default());
            for k in 0..n {
                let name = self.name_cow(index(k));
                if let Some(&first) = seen.get(name.as_ref()) {
                    is_shared[first] = true;
                    is_shared[k] = true;
                } else {
                    seen.insert(name, k);
                }
            }
            is_shared
        });
        let base = if mask.get(key as usize).copied().unwrap_or(false) {
            self.qualified(key)
        } else {
            self.name(key)
        };
        if let Some(group) = self.alias_group(key)
            && !group.aliases.is_empty()
        {
            format!("{base} (= {})", group.aliases.join(", "))
        } else {
            base
        }
    }

    #[must_use]
    pub(crate) fn name_cow(&self, key: u32) -> Cow<'a, str> {
        match self.kind(key) {
            KeyKind::Function { function }
            | KeyKind::Line {
                function,
                file: NONE,
                line: 0,
            } => self.function_name(function),
            KeyKind::Group { task: NONE } => Cow::Borrowed("[no task known]"),
            KeyKind::Label { label: NONE } => Cow::Borrowed("[no such label]"),
            _ => Cow::Owned(self.name(key)),
        }
    }

    #[must_use]
    pub fn aggregate(&self, query: &Query) -> CallTree {
        super::aggregate(self.capture, self, query)
    }

    #[must_use]
    pub fn syscalls(&self, query: &Query) -> Vec<bool> {
        super::syscalls(self.capture, self, query)
    }

    #[must_use]
    pub fn functions(&self, query: &Query) -> Costs {
        super::functions(self.capture, self, query)
    }

    #[must_use]
    pub fn density(
        &self,
        query: &Query,
        buckets: usize,
        lanes: super::Lanes,
    ) -> Vec<(u32, Vec<u64>)> {
        super::density(self.capture, self, query, buckets, lanes)
    }

    pub fn name(&self, key: u32) -> String {
        let capture = self.capture;
        match self.kind(key) {
            KeyKind::Function { function } => self.function_name(function).into_owned(),
            KeyKind::Line {
                function,
                file,
                line,
            } => {
                let name = self.function_name(function);
                match file {
                    NONE if line == 0 => name.into_owned(),
                    NONE => format!("{name}:{line}"),
                    file => {
                        let path = capture.string(file);
                        let file = microscope_primitives::TargetPath::new(path).basename_or_raw();
                        format!("{name} {file}:{line}")
                    }
                }
            }
            KeyKind::Address { frame } => self.address_name(frame),
            KeyKind::Task { function, frame } => {
                let root = match function {
                    NONE => self.address_name(frame),
                    function => self.function_name(function).into_owned(),
                };

                format!("[task] {root}")
            }
            KeyKind::Group { task: NONE } => "[no task known]".to_owned(),
            KeyKind::Group { task } => {
                let task = capture.task(task);
                let name = format!("{} {}", capture.string(task.runtime), task.number);
                match task.labels {
                    NONE => name,
                    labels => {
                        let labels: Vec<&str> = capture.string(labels).lines().collect();
                        format!("{name} {{{}}}", labels.join(", "))
                    }
                }
            }
            KeyKind::Syscall { abi, number } => {
                let call = crate::syscalls::SyscallId {
                    abi: crate::syscalls::Abi::from_index(abi),
                    number,
                };
                format!("[syscall] {}", call.display_name())
            }
            KeyKind::Label { label: NONE } => "[no such label]".to_owned(),
            KeyKind::Label { label } => match self.label_of(label) {
                (key, Some(value)) => format!("{key}={value}"),
                (key, None) => format!("[no {key}]"),
            },
            KeyKind::Truncation { reason, module } => {
                let reason = Truncation::from_number(u64::from(reason))
                    .map_or("unknown", Truncation::describe);
                self.module_name(module).map_or_else(
                    || format!("[{reason}]"),
                    |module| format!("[{reason}: {module}]"),
                )
            }
        }
    }

    fn function_name(&self, function: u32) -> Cow<'a, str> {
        let capture = self.capture;
        let record = capture.function(function);
        let name = capture.string(record.name);
        if !name.is_empty() || record.module != NONE {
            return Cow::Borrowed(strip_split_section(name));
        }

        match (record.file, record.line) {
            (NONE, _) => Cow::Borrowed("<anonymous>"),
            (file, 0) => format!("<anonymous {}>", short_file(capture.string(file))).into(),
            (file, line) => {
                format!("<anonymous {}:{line}>", short_file(capture.string(file))).into()
            }
        }
    }

    #[must_use]
    pub fn location(&self, key: u32) -> Option<(&'a str, u32)> {
        let capture = self.capture;
        let (file, line) = match self.kind(key) {
            KeyKind::Line { file, line, .. } => (file, line),
            KeyKind::Function { function } => {
                let function = capture.function(function);
                (function.file, function.line)
            }
            KeyKind::Task { function, .. } if function != NONE => {
                let function = capture.function(function);
                (function.file, function.line)
            }

            KeyKind::Address { .. }
            | KeyKind::Truncation { .. }
            | KeyKind::Task { .. }
            | KeyKind::Group { .. }
            | KeyKind::Label { .. }
            | KeyKind::Syscall { .. } => {
                return None;
            }
        };

        (file != NONE).then(|| (capture.string(file), line))
    }

    #[must_use]
    pub fn module(&self, key: u32) -> Option<&'a str> {
        let capture = self.capture;
        let module = match self.kind(key) {
            KeyKind::Function { function }
            | KeyKind::Line { function, .. }
            | KeyKind::Task {
                function,
                frame: NONE,
            } => capture.function(function).module,
            KeyKind::Address { frame } | KeyKind::Task { frame, .. } => capture.frame(frame).module,
            KeyKind::Truncation { module, .. } => module,
            KeyKind::Group { .. } | KeyKind::Label { .. } | KeyKind::Syscall { .. } => NONE,
        };

        self.module_name(module)
    }

    fn address_name(&self, frame: u32) -> String {
        address_name(self.capture, frame)
    }

    fn module_name(&self, module: u32) -> Option<&'a str> {
        let capture = self.capture;
        (module != NONE).then(|| module_basename(capture.string(capture.module(module).path)))
    }
}

#[must_use]
pub fn module_basename(path: &str) -> &str {
    microscope_primitives::TargetPath::new(path).basename_or_raw()
}

#[must_use]
pub fn address_name(capture: &Capture, frame: u32) -> String {
    let record = capture.frame(frame);
    let address = record.address;
    let module = record.module;
    if module == NONE {
        return format!("{address:#x}");
    }
    let path = capture.string(capture.module(module).path);
    let name = module_basename(path);
    format!("{name}+{address:#x}")
}

struct Found {
    spans_meta: Vec<LabelSpan>,
    rows: HashMap<(String, Option<String>), u32>,
    spans: Vec<Vec<(i64, i64, u32)>>,
    tasks: Vec<Vec<u32>>,
}

fn row(found: &mut Found, key: &str, key_off: u32, value: &str, val_off: u32) -> u32 {
    let ks = key_off;
    let ke = key_off.saturating_add(index(key.len()));
    let vs = val_off;
    let ve = val_off.saturating_add(index(value.len()));
    let mut intern = |k: &str, v: Option<&str>, span: LabelSpan| {
        let lookup = (k.to_owned(), v.map(str::to_owned));
        *found.rows.entry(lookup).or_insert_with(|| {
            found.spans_meta.push(span);
            index(found.spans_meta.len() - 1)
        })
    };

    intern(
        key,
        None,
        LabelSpan {
            key_start: ks,
            key_end: ke,
            val_start: NONE,
            val_end: 0,
        },
    );
    intern(
        key,
        Some(value),
        LabelSpan {
            key_start: ks,
            key_end: ke,
            val_start: vs,
            val_end: ve,
        },
    )
}

fn labels(capture: &Capture) -> Found {
    let has_label_sites = capture
        .sites
        .iter()
        .any(|s| s.kind == microscope_probes::abi::SITE_LABEL);
    let has_task_labels = capture.tasks.iter().any(|t| t.labels != NONE);
    if !has_label_sites && !has_task_labels {
        return Found {
            spans_meta: Vec::new(),
            rows: HashMap::default(),
            spans: Vec::new(),
            tasks: Vec::new(),
        };
    }

    let mut found = Found {
        spans_meta: Vec::new(),
        rows: HashMap::default(),
        spans: if has_label_sites {
            vec![Vec::new(); capture.threads.len()]
        } else {
            Vec::new()
        },
        tasks: if has_task_labels {
            vec![Vec::new(); capture.tasks.len()]
        } else {
            Vec::new()
        },
    };

    if has_label_sites {
        for range in &capture.zone_ranges {
            for zone in capture.range_zones(range) {
                let site = capture.site(zone.site);
                if site.kind != microscope_probes::abi::SITE_LABEL {
                    continue;
                }

                let key_off = site.name;
                let val_off = zone.value;
                let (key, value) = (capture.string(key_off), capture.string(val_off));
                let label = row(&mut found, key, key_off, value, val_off);

                if let Some(spans) = found.spans.get_mut(range.thread as usize) {
                    spans.push((zone.start, zone.end, label));
                }
            }
        }

        for spans in &mut found.spans {
            // Place outer spans before inner spans at the same start time so `rfind`
            // in `LabelQuery::judge` picks the innermost active label.
            spans.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        }
    }

    if has_task_labels {
        let mut tasks = std::mem::take(&mut found.tasks);
        for (labels, record) in tasks.iter_mut().zip(&capture.tasks) {
            let base_off = record.labels;
            if base_off == NONE {
                continue;
            }

            let raw = capture.string(base_off);
            let mut offset = 0_usize;
            for raw_line in raw.split('\n') {
                let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                if let Some((key, value)) = line.split_once('=') {
                    let key_off = base_off.saturating_add(index(offset));
                    let val_off = key_off.saturating_add(index(key.len() + 1));
                    labels.push(row(&mut found, key, key_off, value, val_off));
                }
                offset += raw_line.len() + 1;
            }
        }
        found.tasks = tasks;
    }

    found
}

#[cfg(test)]
mod split_tests {
    use super::*;

    #[test]
    fn strip_split_section_handles_warm_cold_and_edge_cases() {
        assert_eq!(strip_split_section("gc_collect_main"), "gc_collect_main");
        assert_eq!(
            strip_split_section("gc_collect_main.warm"),
            "gc_collect_main"
        );
        assert_eq!(
            strip_split_section("gc_collect_main.cold"),
            "gc_collect_main"
        );
        assert_eq!(
            strip_split_section("gc_collect_main.cold.0"),
            "gc_collect_main"
        );
        assert_eq!(
            strip_split_section("gc_collect_main.warm.12"),
            "gc_collect_main"
        );
        assert_eq!(
            strip_split_section("gc_collect_main.isra.0.cold"),
            "gc_collect_main.isra.0"
        );
        assert_eq!(
            strip_split_section("gc_collect_main.lto_priv.0"),
            "gc_collect_main.lto_priv.0"
        );
        assert_eq!(strip_split_section(".cold"), ".cold");
        assert_eq!(strip_split_section("foo..cold"), "foo..cold");
        assert_eq!(strip_split_section("foo.cold.x"), "foo.cold.x");
    }

    #[test]
    fn warm_and_cold_splits_merge_into_one_function_row() {
        use crate::capture::fixture::CaptureFixture;

        let mut f = CaptureFixture::empty();
        let module = f.module("/usr/lib/libpython3.14.so", None, [0; 16], 0x1000);
        let thread = f.thread(1, 1, None, 0);

        // Register `.warm` BEFORE the main body and `.cold.0` without file/line
        // to verify order-independence and location-less split merging.
        let f_warm = f.frame_in(module, "gc_collect_main.warm", None, 0, None);
        let f_main = f.frame_in(
            module,
            "gc_collect_main",
            Some("gcmodule.c"),
            1200,
            Some(("gcmodule.c", 1200)),
        );
        let f_cold = f.frame_in(module, "gc_collect_main.cold.0", None, 0, None);

        for (time, frame, weight) in [(1, f_warm, 60), (2, f_main, 100), (3, f_cold, 40)] {
            let stack = f.stack(&[frame]);
            f.sample(thread, time, weight, stack);
        }

        let capture = f.finish();
        let keys = Keys::new(&capture, Granularity::Function);
        let costs = keys.functions(&Query::default());
        let rows: Vec<(String, u64)> = costs
            .rows
            .iter()
            .map(|r| (keys.name(r.key), r.own))
            .collect();
        assert_eq!(rows, vec![("gc_collect_main".to_owned(), 200)]);
    }
}
