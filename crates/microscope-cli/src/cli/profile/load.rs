//! Unified profile loading, symbolization, rewriting, filtering, event and
//! metric resolution, and query/transform preparation for `microscope profile`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use microscope_engine::profiler::{
    Granularity, Keys, Look, Profile, Query, RunRecord, SamplingPrecision, Source, StackView,
    SymbolRewrite,
};

use super::args::ReportArgs;
use super::report;

/// Note recorded while reading, symbolizing, or pairing profiles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadNote {
    Truncated { base: bool },
    SymbolizeFailed { module: String, reason: String },
    RecorderMismatch,
}

impl LoadNote {
    pub fn text_line(&self) -> String {
        match self {
            Self::Truncated { base: false } => {
                "The file was cut short; this is the part that was complete.".to_owned()
            }
            Self::Truncated { base: true } => {
                "The base file was cut short; this is the part that was complete.".to_owned()
            }
            Self::SymbolizeFailed { module, reason } => {
                format!("note: {module} could not be symbolized, so its addresses stay: {reason}")
            }
            Self::RecorderMismatch => {
                "The two profiles were not recorded by the same build of microscope, which may name some functions differently. Such a function shows as new in one profile and gone in the other.".to_owned()
            }
        }
    }

    pub fn json_message(&self) -> String {
        match self {
            Self::Truncated { base: false } => {
                "The file was cut short; this is the part that was complete.".to_owned()
            }
            Self::Truncated { base: true } => {
                "The base file was cut short; this is the part that was complete.".to_owned()
            }
            Self::SymbolizeFailed { module, reason } => {
                format!("{module} could not be symbolized, so its addresses stay: {reason}")
            }
            Self::RecorderMismatch => {
                "The two profiles were not recorded by the same build of microscope.".to_owned()
            }
        }
    }
}

/// Selects which preparation stages [`PreparedProfile`] executes for a report mode.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent optional stages of profile preparation"
)]
#[derive(Debug, Clone, Copy)]
pub struct LoadOptions {
    pub load_base: bool,
    pub resolve_threads: bool,
    pub resolve_event: bool,
    pub resolve_metric: bool,
    pub resolve_transforms: bool,
}

impl LoadOptions {
    /// Full preparation for single-profile or comparison outputs (JSON, visualizers).
    pub const fn full() -> Self {
        Self {
            load_base: true,
            resolve_threads: true,
            resolve_event: true,
            resolve_metric: true,
            resolve_transforms: true,
        }
    }

    /// Standard single-profile flat or call-tree report.
    pub const fn ordinary() -> Self {
        Self {
            load_base: false,
            resolve_threads: true,
            resolve_event: true,
            resolve_metric: true,
            resolve_transforms: true,
        }
    }

    /// Comparison or `--focus` report (transforms are resolved by `report::write`).
    pub const fn selected() -> Self {
        Self {
            load_base: true,
            resolve_threads: true,
            resolve_event: true,
            resolve_metric: true,
            resolve_transforms: false,
        }
    }

    /// Disassembly report with optional `--base` diff.
    pub const fn disassemble() -> Self {
        Self {
            load_base: true,
            resolve_threads: true,
            resolve_event: true,
            resolve_metric: true,
            resolve_transforms: false,
        }
    }

    /// Gzipped pprof export.
    pub const fn pprof() -> Self {
        Self {
            load_base: false,
            resolve_threads: true,
            resolve_event: true,
            resolve_metric: false,
            resolve_transforms: false,
        }
    }

    /// Syscall log or summary report.
    pub const fn calls() -> Self {
        Self {
            load_base: false,
            resolve_threads: true,
            resolve_event: false,
            resolve_metric: false,
            resolve_transforms: false,
        }
    }

    /// Repetition list (`--runs`).
    pub const fn runs() -> Self {
        Self {
            load_base: false,
            resolve_threads: false,
            resolve_event: false,
            resolve_metric: false,
            resolve_transforms: false,
        }
    }
}

/// Subset of profile threads matched by `--pid`, `--tid`, `--command`, or `--iteration`.
#[derive(Debug, Clone)]
pub struct ThreadSelection {
    pub(super) rows: Vec<u32>,
    pids: Option<Vec<u32>>,
    tids: Vec<u32>,
    matched_pids: Vec<u32>,
}

impl ThreadSelection {
    pub(super) fn matches_pid_tid(&self, pid: u32, tid: u32) -> bool {
        let pid_ok = self.pids.as_ref().is_none_or(|pids| pids.contains(&pid));
        let tid_ok = self.tids.is_empty() || self.tids.contains(&tid);
        pid_ok && tid_ok
    }

    pub(super) fn matches_process(&self, pid: u32) -> bool {
        self.tids.is_empty() && self.pids.as_ref().is_none_or(|pids| pids.contains(&pid))
    }

    pub(super) const fn has_tid_filter(&self) -> bool {
        !self.tids.is_empty()
    }

    pub(super) fn matches_selected_pid(&self, pid: u32) -> bool {
        self.matched_pids.contains(&pid)
    }
}

/// One loaded and resolved profile side (current/head or `--base`).
pub struct PreparedSide {
    pub profile: Profile,
    pub truncated: bool,
    pub symbolized: bool,
    pub notes: Vec<LoadNote>,
    pub event: Option<u32>,
    pub run: Option<RunRecord>,
    pub threads: Option<ThreadSelection>,
    pub scale: Option<report::MetricScale<'static>>,
    pub query: Query,
}

impl PreparedSide {
    pub const fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn keys(&self, granularity: Granularity) -> Keys<'_> {
        self.profile.keys(granularity)
    }

    pub const fn query(&self) -> &Query {
        &self.query
    }

    pub const fn scale(&self) -> Option<&report::MetricScale<'static>> {
        self.scale.as_ref()
    }

    pub const fn event(&self) -> Option<u32> {
        self.event
    }

    pub const fn run(&self) -> Option<&RunRecord> {
        self.run.as_ref()
    }

    pub const fn threads(&self) -> Option<&ThreadSelection> {
        self.threads.as_ref()
    }

    pub fn thread_rows(&self) -> Option<&[u32]> {
        self.threads.as_ref().map(|sel| sel.rows.as_slice())
    }
}

/// Fully prepared head (and optional `--base`) profile state shared across all
/// `microscope profile` output formats.
pub struct PreparedProfile {
    pub head: PreparedSide,
    pub base: Option<PreparedSide>,
    pub recorder_mismatch: bool,
    pub source: Source,
    pub look: Look,
    pub granularity: Granularity,
    pub normalize_symbols: bool,
}

struct LoadedRaw {
    profile: Profile,
    truncated: bool,
    symbolized: bool,
    notes: Vec<LoadNote>,
}

impl PreparedProfile {
    /// Reads head (and optional `--base`) `.usprof` files or `--continuous`
    /// directories, symbolizes them, applies `--rewrite-symbol`, and resolves
    /// thread/iteration/event/metric/query state according to `options`.
    pub fn load(file: &Path, args: &ReportArgs, options: LoadOptions) -> Result<Self> {
        let rewrites = parse_symbol_rewrites(&args.rewrite_symbol)?;
        let head_raw = read_and_symbolize(file, false, &rewrites)?;

        let (base_raw, recorder_mismatch) = if options.load_base {
            if let Some(base_file) = &args.base {
                let base_raw = read_and_symbolize(base_file, true, &rewrites)?;
                let mismatch =
                    base_raw.profile.setting("recorder") != head_raw.profile.setting("recorder");
                (Some(base_raw), mismatch)
            } else if args.base_iteration.is_some() {
                (
                    Some(LoadedRaw {
                        profile: head_raw.profile.clone(),
                        truncated: false,
                        symbolized: true,
                        notes: Vec::new(),
                    }),
                    false,
                )
            } else {
                (None, false)
            }
        } else {
            (None, false)
        };

        Self::prepare(head_raw, base_raw, recorder_mismatch, args, options)
    }

    /// Prepares an already-loaded in-memory [`Profile`] (such as `record --report`
    /// or unit tests), applying any `--rewrite-symbol` rules and resolving the
    /// requested filters, event, metric scale, and query transforms.
    pub fn from_loaded(
        mut profile: Profile,
        mut base: Option<Profile>,
        args: &ReportArgs,
        options: LoadOptions,
    ) -> Result<Self> {
        let rewrites = parse_symbol_rewrites(&args.rewrite_symbol)?;
        if !rewrites.is_empty() {
            profile = profile.with_rewritten_symbols(&rewrites);
            if let Some(b) = base.take() {
                base = Some(b.with_rewritten_symbols(&rewrites));
            }
        }
        let head_raw = LoadedRaw {
            profile,
            truncated: false,
            symbolized: true,
            notes: Vec::new(),
        };
        let (base_raw, recorder_mismatch) = if options.load_base {
            match base {
                Some(base_profile) => {
                    let mismatch =
                        base_profile.setting("recorder") != head_raw.profile.setting("recorder");
                    (
                        Some(LoadedRaw {
                            profile: base_profile,
                            truncated: false,
                            symbolized: true,
                            notes: Vec::new(),
                        }),
                        mismatch,
                    )
                }
                None if args.base_iteration.is_some() => (
                    Some(LoadedRaw {
                        profile: head_raw.profile.clone(),
                        truncated: false,
                        symbolized: true,
                        notes: Vec::new(),
                    }),
                    false,
                ),
                None => (None, false),
            }
        } else {
            (None, false)
        };

        Self::prepare(head_raw, base_raw, recorder_mismatch, args, options)
    }

    fn prepare(
        head_raw: LoadedRaw,
        base_raw: Option<LoadedRaw>,
        recorder_mismatch: bool,
        args: &ReportArgs,
        options: LoadOptions,
    ) -> Result<Self> {
        let source = if args.waits {
            Source::Waits
        } else {
            Source::Samples
        };
        let view_look = look(args.look.view());
        let granularity = args.granularity(&head_raw.profile);
        let normalize_symbols = !args.exact_symbols;

        let head = prepare_side(
            head_raw,
            false,
            source,
            view_look,
            granularity,
            args,
            options,
        )?;
        let base = base_raw
            .map(|raw| prepare_side(raw, true, source, view_look, granularity, args, options))
            .transpose()?;

        if let (Some(base_side), Some(head_scale)) = (&base, head.scale())
            && let Some(base_scale) = base_side.scale()
        {
            report::ensure_same_unit(
                (head.profile(), head_scale),
                (base_side.profile(), base_scale),
            )?;
        }

        Ok(Self {
            head,
            base,
            recorder_mismatch,
            source,
            look: view_look,
            granularity,
            normalize_symbols,
        })
    }

    pub const fn head(&self) -> &PreparedSide {
        &self.head
    }

    pub const fn base(&self) -> Option<&PreparedSide> {
        self.base.as_ref()
    }

    pub const fn head_profile(&self) -> &Profile {
        self.head.profile()
    }

    pub fn base_profile(&self) -> Option<&Profile> {
        self.base.as_ref().map(PreparedSide::profile)
    }

    pub const fn head_query(&self) -> &Query {
        self.head.query()
    }

    pub fn base_query(&self) -> Option<&Query> {
        self.base.as_ref().map(PreparedSide::query)
    }

    pub const fn head_scale(&self) -> Option<&report::MetricScale<'static>> {
        self.head.scale()
    }

    pub fn base_scale(&self) -> Option<&report::MetricScale<'static>> {
        self.base.as_ref().and_then(PreparedSide::scale)
    }

    pub const fn source(&self) -> Source {
        self.source
    }

    pub const fn look(&self) -> Look {
        self.look
    }

    pub const fn granularity(&self) -> Granularity {
        self.granularity
    }

    pub const fn normalize_symbols(&self) -> bool {
        self.normalize_symbols
    }

    pub const fn event(&self) -> Option<u32> {
        self.head.event()
    }

    pub fn base_event(&self) -> Option<u32> {
        self.base.as_ref().and_then(PreparedSide::event)
    }

    pub const fn threads(&self) -> Option<&ThreadSelection> {
        self.head.threads()
    }

    pub fn base_threads(&self) -> Option<&ThreadSelection> {
        self.base.as_ref().and_then(PreparedSide::threads)
    }

    pub fn head_json_notes(&self) -> Vec<String> {
        let mut out: Vec<String> = self.head.notes.iter().map(LoadNote::json_message).collect();
        if self.recorder_mismatch {
            out.push(LoadNote::RecorderMismatch.json_message());
        }
        out
    }

    pub fn base_json_notes(&self) -> Vec<String> {
        self.base.as_ref().map_or_else(Vec::new, |side| {
            side.notes.iter().map(LoadNote::json_message).collect()
        })
    }

    /// Writes truncation, symbolization, and recorder-mismatch notes in text
    /// report order.
    pub fn write_text_notes(&self, out: &mut impl std::io::Write) -> Result<()> {
        for note in &self.head.notes {
            writeln!(out, "{}", note.text_line())?;
        }
        if let Some(base) = &self.base {
            for note in &base.notes {
                writeln!(out, "{}", note.text_line())?;
            }
        }
        if self.recorder_mismatch {
            writeln!(out, "{}", LoadNote::RecorderMismatch.text_line())?;
        }
        Ok(())
    }
}

fn prepare_side(
    raw: LoadedRaw,
    is_base: bool,
    source: Source,
    view_look: Look,
    granularity: Granularity,
    args: &ReportArgs,
    options: LoadOptions,
) -> Result<PreparedSide> {
    let event = if options.resolve_event {
        resolve_report_event(&raw.profile, args.event.as_deref(), is_base)?
    } else {
        None
    };

    let iteration = if is_base {
        args.base_iteration
    } else {
        args.iteration
    };
    let run = if options.resolve_threads || options.resolve_metric {
        selected_run_record(&raw.profile, iteration)?
    } else {
        None
    };

    let threads = if options.resolve_threads {
        select_threads_with_run(&raw.profile, args, is_base, run.as_ref())?
    } else {
        None
    };

    let scale = if options.resolve_metric {
        let resolved = report::MetricScale::resolve_for_event_with_run(
            &raw.profile,
            source,
            args.metric.map(Into::into),
            event,
            run.as_ref(),
        );
        let resolved = if is_base {
            resolved.context("resolving --metric for --base profile")?
        } else {
            resolved?
        };
        Some(resolved.into_owned())
    } else {
        None
    };

    let mut query = Query {
        source,
        look: view_look,
        threads: threads.as_ref().map(|sel| sel.rows.clone()),
        event,
        ..Query::default()
    };

    if options.resolve_transforms && !args.reshapes.0.is_empty() {
        let keys = raw.profile.keys(granularity);
        let costs_cell = std::cell::OnceCell::new();
        let transforms = report::transforms(
            &keys,
            Some(&costs_cell),
            || keys.functions(&query),
            &args.reshapes.0,
            is_base,
            args.limit,
        );
        query.transforms = if is_base {
            transforms.context("resolving --base profile")?
        } else {
            transforms?
        };
    }

    Ok(PreparedSide {
        profile: raw.profile,
        truncated: raw.truncated,
        symbolized: raw.symbolized,
        notes: raw.notes,
        event,
        run,
        threads,
        scale,
        query,
    })
}

fn parse_symbol_rewrites(specs: &[String]) -> Result<Vec<SymbolRewrite>> {
    specs
        .iter()
        .map(|spec| SymbolRewrite::parse(spec))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

fn read_and_symbolize(file: &Path, is_base: bool, rewrites: &[SymbolRewrite]) -> Result<LoadedRaw> {
    let read = {
        let _span = if is_base {
            microscope_engine::span!("report read base")
        } else {
            microscope_engine::span!("report read")
        };
        Profile::read(file).with_context(|| format!("reading {}", file.display()))?
    };
    let mut notes = Vec::new();
    if read.truncated {
        notes.push(LoadNote::Truncated { base: is_base });
    }
    let mut profile = read.profile;
    let symbolized = symbolize_with_options(
        &mut profile,
        &microscope_engine::DebugFileOptions::default(),
        &mut notes,
    );
    if !rewrites.is_empty() {
        profile = profile.with_rewritten_symbols(rewrites);
    }
    Ok(LoadedRaw {
        profile,
        truncated: read.truncated,
        symbolized,
        notes,
    })
}

pub(super) fn symbolize_with_options(
    profile: &mut Profile,
    debug_files: &microscope_engine::DebugFileOptions,
    notes: &mut Vec<LoadNote>,
) -> bool {
    let _span = microscope_engine::span!("report symbolize");
    let mut all_ok = true;
    for module in profile.symbolize(debug_files) {
        if let Err(why) = &module.source {
            all_ok = false;
            notes.push(LoadNote::SymbolizeFailed {
                module: module.module.clone(),
                reason: why.clone(),
            });
        }
    }
    all_ok
}

pub(super) fn symbolize_here_with(
    profile: &mut Profile,
    debug_files: &microscope_engine::DebugFileOptions,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut notes = Vec::new();
    symbolize_with_options(profile, debug_files, &mut notes);
    for note in &notes {
        writeln!(out, "{}", note.text_line())?;
    }
    Ok(())
}

/// Validates cross-flag constraints and config overrides before reading profile files.
pub fn validate_report_args(args: &ReportArgs) -> Result<()> {
    anyhow::ensure!(
        !args.summary || args.syscall_log().is_some(),
        "--summary is a table of system calls: give --syscalls"
    );
    if args.base.is_some() || args.base_iteration.is_some() {
        anyhow::ensure!(
            args.work.is_some() == args.base_work.is_some(),
            "when comparing with --base or --base-iteration, pass both --work and --base-work to normalize per unit of work"
        );
    }
    if args.base.is_none() && args.base_iteration.is_some() {
        anyhow::ensure!(
            args.iteration.is_some(),
            "--base-iteration without --base compares two repetitions in the same file: also pass --iteration N"
        );
    }

    // A mistyped --set or --config fails here, whatever the report reads.
    if !args.settings.set.is_empty() || args.settings.config.is_some() {
        configured_syntax(args)?;
    }

    Ok(())
}

pub fn resolve_profile_file(args: &ReportArgs, run: Option<&str>) -> Result<PathBuf> {
    if let Some(file) = &args.file {
        return Ok(file.clone());
    }
    let requested = run.filter(|s| !s.is_empty());
    let run_dir = crate::telemetry_cli::local_run_dir(requested)?;
    let profile = run_dir.join("profile.usprof");
    anyhow::ensure!(
        profile.is_file(),
        "local run {} has no profile.usprof (was it recorded with --collect excluding profile?)",
        run_dir.display()
    );
    Ok(profile)
}

/// The syntax `[disassembly] syntax` names, over the settings files a session here reads.
pub fn configured_syntax(args: &ReportArgs) -> Result<microscope_engine::AssemblySyntax> {
    let start = std::env::current_dir().context("cannot read the working directory")?;
    let settings = super::super::config::Files::read(&start, &args.settings.user_file())
        .and_then(|files| files.with_overrides(&args.settings.set).settings(false))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(settings.config.disassembly.syntax.into())
}

pub(super) const fn look(view: StackView) -> Look {
    match view {
        StackView::Tasks => Look::Tasks,
        StackView::Native => Look::Native,
        StackView::Code => Look::Code,
    }
}

pub(super) fn precision_for_event(
    profile: &Profile,
    source: Source,
    event: Option<u32>,
) -> Option<SamplingPrecision> {
    if source == Source::Waits {
        return Some(SamplingPrecision::Exact);
    }
    let key = match event {
        Some(index) if index > 0 => format!("precision {index}"),
        _ => "precision".to_owned(),
    };
    profile
        .setting(&key)
        .and_then(SamplingPrecision::parse_setting)
}

pub(super) fn resolve_report_event(
    profile: &Profile,
    requested: Option<&str>,
    base: bool,
) -> Result<Option<u32>> {
    let recorded = profile.recorded_events();
    let side = if base { " in the --base profile" } else { "" };
    if let Some(name) = requested {
        if !recorded.is_empty() {
            if let Some(found) = recorded.iter().find(|ev| ev.name == name) {
                return Ok(Some(found.index));
            }
            let available: Vec<&str> = recorded.iter().map(|ev| ev.name.as_str()).collect();
            anyhow::bail!(
                "no recorded event named {name:?}{side}; available events: {}",
                available.join(", ")
            );
        }
        let native = profile.setting("weight").unwrap_or("nanoseconds");
        let matches_single = microscope_engine::profiler::ProfileEvent::from_name(name)
            .is_some_and(|ev| ev.unit() == native)
            || name == native;
        anyhow::ensure!(
            matches_single,
            "no recorded event named {name:?}{side} (this single-event profile was recorded in {native})"
        );
        return Ok(None);
    }
    Ok((recorded.len() > 1).then_some(0))
}

fn selected_run_record(profile: &Profile, iteration: Option<u32>) -> Result<Option<RunRecord>> {
    let Some(index) = iteration else {
        return Ok(None);
    };
    let records = profile.run_records().ok_or_else(|| {
        anyhow::anyhow!(
            "individual repetitions cannot be recovered from this older or single-run recording; \
             re-record with --repeat N using a current build of microscope"
        )
    })?;
    let record = records
        .into_iter()
        .find(|r| r.index == index)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "repetition {index} does not exist (recording has {} repetitions)",
                profile.run_records().map_or(0, |r| r.len())
            )
        })?;
    Ok(Some(record))
}

fn select_threads_with_run(
    profile: &Profile,
    args: &ReportArgs,
    base: bool,
    selected_run: Option<&RunRecord>,
) -> Result<Option<ThreadSelection>> {
    let iteration_threads = selected_run.map(|record| record.thread_rows.as_slice());

    let by_id = !base && (!args.pid.is_empty() || !args.tid.is_empty());
    if !by_id && args.command.is_none() && iteration_threads.is_none() {
        return Ok(None);
    }

    let capture = profile.capture();
    let command_pids = if let Some(text) = &args.command {
        let matched: Vec<u32> = (0..capture.processes.len())
            .filter_map(|idx| {
                let row = u32::try_from(idx).ok()?;
                profile
                    .command_identity(row)
                    .is_some_and(|command| command.text().contains(text))
                    .then(|| capture.process(row).pid)
            })
            .collect();
        if matched.is_empty() {
            anyhow::bail!(
                "no process's command line or recorded name contains {text:?}{}",
                if base { " in the --base profile" } else { "" }
            );
        }
        Some(matched)
    } else {
        None
    };

    let pids = match (command_pids, !base && !args.pid.is_empty()) {
        (Some(cmd), true) => Some(cmd.into_iter().filter(|p| args.pid.contains(p)).collect()),
        (Some(cmd), false) => Some(cmd),
        (None, true) => Some(args.pid.clone()),
        (None, false) => None,
    };
    let tids = if base { Vec::new() } else { args.tid.clone() };

    let mut rows = Vec::new();
    let mut matched_pids = Vec::new();
    for (idx, thread) in capture.threads.iter().enumerate() {
        let Ok(row) = u32::try_from(idx) else {
            continue;
        };
        let pid = capture.process(thread.process).pid;
        if pids.as_ref().is_none_or(|allowed| allowed.contains(&pid))
            && (tids.is_empty() || tids.contains(&thread.tid))
            && iteration_threads.is_none_or(|allowed| allowed.contains(&row))
        {
            rows.push(row);
            if !matched_pids.contains(&pid) {
                matched_pids.push(pid);
            }
        }
    }

    anyhow::ensure!(
        !rows.is_empty(),
        "no thread of the profile is of the processes and threads selected"
    );

    Ok(Some(ThreadSelection {
        rows,
        pids,
        tids,
        matched_pids,
    }))
}
