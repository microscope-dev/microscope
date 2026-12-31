use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

use super::DisassemblySyntax;
use super::terminal::{ColorChoice, PathStyle, ThemeName, ThemeOverrides};
use microscope_engine::suggest;

pub const DEFAULTS: &str = include_str!("../default-config.toml");

const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    pub ui: Ui,
    pub theme: ThemeOverrides,
    pub source: Source,
    pub stop: Stop,
    pub print: Print,
    pub disassembly: Disassembly,
    pub step: Stepping,
    pub backtrace: Backtraces,
    pub breakpoints: Breakpoints,
    pub debug_info: DebugInfo,
    pub history: History,
    pub follow: Follow,
    pub record: RecordConfig,
    pub bench: BenchConfig,

    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub signals: BTreeMap<String, SignalActions>,

    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub source_map: Vec<SourceMapRule>,

    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, String>,
    pub startup: Startup,
    pub projects: Projects,

    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub launch: Vec<Launch>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Toggle {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Ui {
    pub color: ColorChoice,
    pub theme: ThemeName,
    pub unicode: Toggle,
    pub hyperlinks: Toggle,
    pub paths: PathStyle,

    pub pager: String,
    pub editor: String,
    pub prompt: String,
    pub confirm_quit: bool,
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            color: ColorChoice::Auto,
            theme: ThemeName::Default,
            unicode: Toggle::Auto,
            hyperlinks: Toggle::Auto,
            paths: PathStyle::Relative,
            pager: "auto".to_owned(),
            editor: String::new(),
            prompt: "(microscope) ".to_owned(),
            confirm_quit: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Source {
    #[serde(deserialize_with = "context")]
    pub context: [u32; 2],
    pub highlight: bool,

    #[serde(deserialize_with = "bounded::<_, u8, 1, 16>")]
    pub tab_width: u8,
}

impl Default for Source {
    fn default() -> Self {
        Self {
            context: [3, 3],
            highlight: true,
            tab_width: 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Section {
    Source,
    Locals,
    Displays,
    Registers,
    Disassembly,
    Backtrace,
    Threads,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Stop {
    #[serde(deserialize_with = "sections")]
    pub show: Vec<Section>,

    #[serde(deserialize_with = "bounded::<_, u32, 1, 1000>")]
    pub backtrace_frames: u32,

    #[serde(deserialize_with = "bounded::<_, u32, 1, 64>")]
    pub disassembly_instructions: u32,
    pub highlight_changes: bool,
    pub elapsed: bool,
}

impl Default for Stop {
    fn default() -> Self {
        Self {
            show: vec![Section::Source],
            backtrace_frames: 5,
            disassembly_instructions: 6,
            highlight_changes: true,
            elapsed: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrintStyle {
    #[default]
    Compact,
    Pretty,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Radix {
    #[default]
    Decimal,
    Hexadecimal,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Width {
    #[default]
    Terminal,
    Columns(u16),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Print {
    pub style: PrintStyle,
    pub radix: Radix,
    pub width: Width,

    #[serde(deserialize_with = "bounded::<_, u8, 0, 16>")]
    pub indent: u8,

    #[serde(deserialize_with = "bounded::<_, u64, 1, 64>")]
    pub max_depth: u64,

    #[serde(deserialize_with = "bounded::<_, u64, 1, 512>")]
    pub max_elements: u64,
}

impl Default for Print {
    fn default() -> Self {
        Self {
            style: PrintStyle::Compact,
            radix: Radix::Decimal,
            width: Width::Terminal,
            indent: 2,
            max_depth: 64,
            max_elements: 256,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Disassembly {
    pub syntax: DisassemblySyntax,
    pub show_bytes: bool,
}

impl Default for Disassembly {
    fn default() -> Self {
        Self {
            syntax: DisassemblySyntax::Intel,
            show_bytes: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Stepping {
    pub runtime: StepRuntime,

    pub skip: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepRuntime {
    #[default]
    Skip,
    Library,
    Enter,
}

impl From<StepRuntime> for microscope_engine::StepRuntime {
    fn from(setting: StepRuntime) -> Self {
        match setting {
            StepRuntime::Skip => Self::Skip,
            StepRuntime::Library => Self::Library,
            StepRuntime::Enter => Self::Enter,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Backtraces {
    pub runtime: RuntimeFrames,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeFrames {
    #[default]
    Fold,
    Show,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Breakpoints {
    pub save: bool,
}

impl Default for Breakpoints {
    fn default() -> Self {
        Self { save: true }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct DebugInfo {
    pub directories: Vec<PathBuf>,

    pub debuginfod: bool,

    pub jobs: Option<std::num::NonZeroUsize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct History {
    #[serde(deserialize_with = "bounded::<_, u32, 0, 1_000_000>")]
    pub size: u32,
}

impl Default for History {
    fn default() -> Self {
        Self { size: 10_000 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Follow {
    pub mode: FollowMode,

    pub programs: Vec<String>,

    pub stop: FollowStop,
}

impl Follow {
    pub fn policy(&self, programs: &[String]) -> microscope_engine::FollowPolicy {
        microscope_engine::FollowPolicy {
            mode: match self.mode {
                FollowMode::Auto => microscope_engine::FollowMode::Auto,
                FollowMode::All => microscope_engine::FollowMode::All,
                FollowMode::None => microscope_engine::FollowMode::None,
            },
            programs: self.programs.iter().chain(programs).cloned().collect(),
            stop: match self.stop {
                FollowStop::Group => microscope_engine::StopScope::Group,
                FollowStop::Process => microscope_engine::StopScope::Process,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FollowMode {
    #[default]
    Auto,

    All,

    None,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FollowStop {
    #[default]
    Group,

    Process,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct RecordConfig {
    pub syscalls: RecordSyscalls,

    /// Bytes of stack each sample copies, over the preset's.
    pub stack_bytes: Option<StackBytes>,

    /// The share of one CPU sampling may use, over the preset's. 0 lifts it.
    pub budget: Option<Percent>,

    /// The most system calls kept a second from each process.
    pub syscall_cap: Option<std::num::NonZeroU32>,

    /// How long a program writes its probes once nothing reads them.
    pub probe_timeout: Span,

    /// How long each `--continuous` segment lasts, and how long one is kept.
    pub segment: Span,
    pub keep: Span,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            syscalls: RecordSyscalls::default(),
            stack_bytes: None,
            budget: None,
            syscall_cap: None,
            probe_timeout: Span(Duration::from_secs(10)),
            segment: Span(Duration::from_secs(60)),
            keep: Span(Duration::from_hours(24)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BenchConfig {
    /// Warmup executions per build before measured pairs begin.
    pub warmup: u32,
    /// Number of paired executions to measure.
    pub repeat: std::num::NonZeroU32,
    /// Practical equivalence threshold percentage.
    pub threshold: Percent,
    /// Default CPU affinity list (e.g. `"2"` or `"0,2"`).
    pub cpu: Option<String>,
    /// Minimum sample duration per side of a pair (e.g. `"100ms"`).
    pub min_duration: Option<Span>,
    /// Per-execution timeout (e.g. `"30s"`).
    pub timeout: Option<Span>,
    /// Optional shell wrapper (e.g. `"sh"` or `"bash --norc"`).
    pub shell: Option<String>,
    /// Compare SHA-256 checksums of stdout in every pair.
    pub check_output: bool,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self {
            warmup: 3,
            repeat: std::num::NonZeroU32::MIN.saturating_add(29),
            threshold: Percent(2.0),
            cpu: None,
            min_duration: None,
            timeout: None,
            shell: None,
            check_output: false,
        }
    }
}

/// Bytes of stack a sample copies: no more than perf copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct StackBytes(u32);

impl StackBytes {
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl<'de> Deserialize<'de> for StackBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let most = microscope_engine::profiler::MOST_STACK_COPY;
        let bytes = u32::deserialize(deserializer)?;
        if bytes <= most {
            Ok(Self(bytes))
        } else {
            Err(de::Error::custom(format!(
                "stack-bytes is at most {most}, the most stack perf copies per sample"
            )))
        }
    }
}

/// A length of time, written as `250ms`, `30s`, `5m`, or `24h`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span(pub Duration);

impl fmt::Display for Span {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (seconds, nanos) = (self.0.as_secs(), self.0.subsec_nanos());
        match (seconds, nanos) {
            (_, nanos) if nanos % 1_000_000 != 0 => write!(formatter, "{}ns", self.0.as_nanos()),
            (_, nanos) if nanos != 0 => write!(formatter, "{}ms", self.0.as_millis()),
            (seconds, _) if seconds != 0 && seconds % 3600 == 0 => {
                write!(formatter, "{}h", seconds / 3600)
            }
            (seconds, _) if seconds != 0 && seconds % 60 == 0 => {
                write!(formatter, "{}m", seconds / 60)
            }
            (seconds, _) => write!(formatter, "{seconds}s"),
        }
    }
}

impl Serialize for Span {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Span {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        super::profile::duration(&text)
            .map(Self)
            .map_err(de::Error::custom)
    }
}

/// A percentage that is a number and not negative.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Percent(f64);

impl Eq for Percent {}

impl Percent {
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let percent = f64::deserialize(deserializer)?;
        if percent.is_finite() && percent >= 0.0 {
            Ok(Self(percent))
        } else {
            Err(de::Error::custom(format!(
                "{percent} is not a percentage of one CPU"
            )))
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordSyscalls {
    #[default]
    Auto,
    Off,
    Sampled,
    Counts,
    Calls,
    Full,
}

impl RecordSyscalls {
    pub const fn level(self) -> Option<microscope_engine::profiler::SyscallLevel> {
        use microscope_engine::profiler::SyscallLevel;
        match self {
            Self::Auto => None,
            Self::Off => Some(SyscallLevel::Off),
            Self::Sampled => Some(SyscallLevel::Sampled),
            Self::Counts => Some(SyscallLevel::Counts),
            Self::Calls => Some(SyscallLevel::Calls),
            Self::Full => Some(SyscallLevel::Full),
        }
    }
}

/// Checks whether `name` is a known signal on the host OS (or any supported OS when `any_os` is set).
#[must_use]
pub fn is_valid_signal_name(name: &str, any_os: bool) -> bool {
    if any_os {
        [
            microscope_engine::TargetOs::Linux,
            microscope_engine::TargetOs::Macos,
        ]
        .into_iter()
        .any(|os| microscope_engine::signal_named_for(os, name).is_some())
    } else {
        microscope_engine::signal_named(name).is_some()
    }
}

/// Validates a sequence of signal action words (e.g. `stop`, `nostop`, `print`, `pass`).
pub fn validate_signal_actions<'a>(
    actions: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    let mut policy = microscope_engine::SignalPolicy {
        stop: true,
        print: true,
        pass: true,
    };
    for action in actions {
        crate::present::command_specs::apply_signal_action(&mut policy, action)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Builds a [`microscope_engine::SourcePathMap`] from `(from, to)` prefix rules.
pub fn build_source_path_map(
    rules: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<str>)>,
) -> Result<microscope_engine::SourcePathMap, String> {
    let mut map = microscope_engine::SourcePathMap::new();
    for (from, to) in rules {
        map.push(from.as_ref(), to.as_ref())
            .map_err(|error| error.to_string())?;
    }
    Ok(map)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalActions(String);

impl SignalActions {
    pub fn actions(&self) -> impl Iterator<Item = &str> {
        self.0.split_whitespace()
    }
}

impl<'de> Deserialize<'de> for SignalActions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        validate_signal_actions(text.split_whitespace()).map_err(de::Error::custom)?;
        if text.split_whitespace().next().is_none() {
            return Err(de::Error::custom(
                "expected actions such as \"nostop noprint pass\"",
            ));
        }
        Ok(Self(text))
    }
}

impl Serialize for SignalActions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct SourceMapRule {
    pub from: PathBuf,
    pub to: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Startup {
    pub commands: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trust {
    #[default]
    Ask,
    Always,
    Never,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Projects {
    pub trust: Trust,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachTarget {
    Pid(u64),
    Name(String),
}

impl<'de> Deserialize<'de> for AttachTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = AttachTarget;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a process id or a process name")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<AttachTarget, E> {
                u64::try_from(value)
                    .ok()
                    .filter(|pid| *pid > 0)
                    .map(AttachTarget::Pid)
                    .ok_or_else(|| E::custom(format!("{value} is not a process id")))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<AttachTarget, E> {
                self.visit_i64(i64::try_from(value).unwrap_or(-1))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<AttachTarget, E> {
                if value.is_empty() {
                    return Err(E::custom("a process name cannot be empty"));
                }

                Ok(value
                    .parse()
                    .map_or_else(|_| AttachTarget::Name(value.to_owned()), AttachTarget::Pid))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl Serialize for AttachTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Pid(pid) => serializer.serialize_u64(*pid),
            Self::Name(name) => serializer.serialize_str(name),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Launch {
    pub name: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup: Vec<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach: Option<AttachTarget>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sysroot: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub module_path: Vec<PathBuf>,

    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_module_mismatch: bool,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchTarget {
    Program(PathBuf),
    Attach(AttachTarget, Option<PathBuf>),
    Core(PathBuf, Option<PathBuf>),
}

impl Launch {
    fn check(&self) -> Result<(), String> {
        let name = &self.name;
        match (&self.program, &self.attach, &self.core) {
            (_, Some(_), Some(_)) => {
                return Err(format!(
                    "launch configuration '{name}' sets both attach and core; choose one"
                ));
            }
            (None, None, None) => {
                return Err(format!(
                    "launch configuration '{name}' sets none of program, attach, and core"
                ));
            }
            _ => {}
        }

        let launches = self.attach.is_none() && self.core.is_none();
        if !launches
            && let Some(key) = [
                (!self.args.is_empty(), "args"),
                (!self.env.is_empty(), "env"),
                (self.cwd.is_some(), "cwd"),
            ]
            .into_iter()
            .find_map(|(set, key)| set.then_some(key))
        {
            return Err(format!(
                "launch configuration '{name}' sets {key}, which only a launched program takes"
            ));
        }

        if self.core.is_none()
            && let Some(key) = [
                (self.sysroot.is_some(), "sysroot"),
                (!self.module_path.is_empty(), "module-path"),
                (self.allow_module_mismatch, "allow-module-mismatch"),
            ]
            .into_iter()
            .find_map(|(set, key)| set.then_some(key))
        {
            return Err(format!(
                "launch configuration '{name}' sets {key}, which only a core dump takes"
            ));
        }

        if let Some(variable) = self
            .env
            .keys()
            .find(|name| name.is_empty() || name.contains('='))
        {
            return Err(format!(
                "launch configuration '{name}' sets the environment variable '{variable}', which is not a valid variable name"
            ));
        }

        Ok(())
    }

    pub fn target(&self, root: &Path) -> Result<LaunchTarget, ConfigError> {
        let program = self.program.as_ref().map(|path| root.join(path));
        Ok(match (&self.attach, &self.core) {
            (Some(attach), _) => LaunchTarget::Attach(attach.clone(), program),
            (None, Some(core)) => LaunchTarget::Core(root.join(core), program),
            (None, None) => LaunchTarget::Program(program.ok_or_else(|| {
                ConfigError::new(
                    None,
                    format!(
                        "launch configuration '{}' has no program, process, or core",
                        self.name
                    ),
                )
            })?),
        })
    }
}

fn bounded<'de, D, T, const MIN: u64, const MAX: u64>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Copy + Into<u64>,
{
    let value = T::deserialize(deserializer)?;
    let number: u64 = value.into();
    if (MIN..=MAX).contains(&number) {
        Ok(value)
    } else {
        Err(de::Error::custom(format!(
            "{number} is out of range; expected {MIN} to {MAX}"
        )))
    }
}

fn context<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u32; 2], D::Error> {
    const MAX: u32 = 100;
    let lines = <[u32; 2]>::deserialize(deserializer)?;
    if lines.iter().any(|count| *count > MAX) {
        return Err(de::Error::custom(format!(
            "context lines are out of range; expected 0 to {MAX} before and after"
        )));
    }

    Ok(lines)
}

fn sections<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Section>, D::Error> {
    let sections = Vec::<Section>::deserialize(deserializer)?;
    for (index, section) in sections.iter().enumerate() {
        if sections
            .iter()
            .take(index)
            .any(|earlier| earlier == section)
        {
            return Err(de::Error::custom(format!(
                "{} is listed twice",
                serde_name(section)
            )));
        }
    }

    Ok(sections)
}

fn serde_name(value: &impl Serialize) -> String {
    toml::Value::try_from(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

impl<'de> Deserialize<'de> for Width {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = Width;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("\"terminal\" or a column count")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Width, E> {
                u16::try_from(value)
                    .ok()
                    .filter(|columns| (20..=1000).contains(columns))
                    .map(Width::Columns)
                    .ok_or_else(|| {
                        E::custom(format!(
                            "{value} is out of range; expected 20 to 1000 columns"
                        ))
                    })
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Width, E> {
                self.visit_i64(i64::try_from(value).unwrap_or(i64::MAX))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Width, E> {
                if value == "terminal" {
                    Ok(Width::Terminal)
                } else {
                    Err(E::custom(format!(
                        "unknown value '{value}'; expected \"terminal\" or a column count"
                    )))
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl Serialize for Width {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Terminal => serializer.serialize_str("terminal"),
            Self::Columns(columns) => serializer.serialize_u16(*columns),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileKind {
    User,
    Project,
    Local,
}

impl FileKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Default,
    File(FileKind, PathBuf),
    Flag(&'static str),
    Environment(&'static str),
}

impl fmt::Display for Origin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => formatter.write_str("default"),
            Self::File(kind, path) => write!(formatter, "{} {}", kind.name(), path.display()),
            Self::Flag(flag) => write!(formatter, "flag {flag}"),
            Self::Environment(variable) => write!(formatter, "environment {variable}"),
        }
    }
}

#[derive(Debug)]
pub struct ConfigError {
    pub file: Option<PathBuf>,

    pub position: Option<(usize, usize)>,
    pub message: String,
}

impl ConfigError {
    fn new(file: Option<&Path>, message: impl Into<String>) -> Self {
        Self {
            file: file.map(Path::to_path_buf),
            position: None,
            message: message.into(),
        }
    }

    fn at(file: &Path, text: &str, span: Option<Range<usize>>, message: impl Into<String>) -> Self {
        Self {
            file: Some(file.to_path_buf()),
            position: span.map(|span| position(text, span.start)),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.file, self.position) {
            (Some(file), Some((line, column))) => {
                write!(formatter, "{}:{line}:{column}: ", file.display())?;
            }
            (Some(file), None) => write!(formatter, "{}: ", file.display())?,
            _ => {}
        }

        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

fn position(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text[..text.floor_char_boundary(offset)];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit_once('\n')
        .map_or(before, |(_, line)| line)
        .chars()
        .count()
        + 1;
    (line, column)
}

fn explain(message: &str, path: &str) -> String {
    let quoted = |text: &str| {
        text.split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    if let Some(rest) = message.strip_prefix("unknown field ") {
        let names = quoted(rest);
        let Some((key, expected)) = names.split_first() else {
            return message.to_owned();
        };

        let table = if path == key {
            ""
        } else {
            path.strip_suffix(&format!(".{key}")).unwrap_or(path)
        };

        let place = if table.is_empty() {
            format!("unknown table or key '{key}'")
        } else {
            format!("unknown key '{key}' in [{table}]")
        };

        return match suggest::did_you_mean(key, expected.iter().map(String::as_str)) {
            Some(suggestion) => format!("{place}; {suggestion}"),
            None if expected.is_empty() => format!("{place}; it takes no keys"),
            None => format!("{place}; expected one of {}", expected.join(", ")),
        };
    }

    if let Some(rest) = message.strip_prefix("unknown variant ") {
        let names = quoted(rest);
        if let Some((value, expected)) = names.split_first() {
            let suggestion = suggest::did_you_mean(value, expected.iter().map(String::as_str))
                .map(|suggestion| format!("; {suggestion}"))
                .unwrap_or_default();
            return format!(
                "unknown value '{value}' for {path}{suggestion} (expected {})",
                expected.join(", ")
            );
        }
    }

    if message.starts_with("missing field ") {
        let names = quoted(message);
        if let Some(key) = names.first() {
            let table = if path.is_empty() { "the file" } else { path };
            return format!("{table} needs the key '{key}'");
        }
    }

    if path.is_empty() {
        message.to_owned()
    } else {
        format!("{path}: {message}")
    }
}

#[derive(Clone, Copy)]
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

fn locate(text: &str, path: &[Step<'_>]) -> Option<Range<usize>> {
    let document = toml::de::DeTable::parse(text).ok()?;
    let mut table = document.get_ref();
    let mut value: Option<&toml::Spanned<toml::de::DeValue<'_>>> = None;
    let mut span = None;

    for step in path {
        if let Some(found) = value {
            if let toml::de::DeValue::Table(inner) = found.get_ref() {
                table = inner;
            } else if let (toml::de::DeValue::Array(array), Step::Index(index)) =
                (found.get_ref(), step)
            {
                let element = array.get(*index)?;
                span = Some(element.span());
                value = Some(element);
                continue;
            } else {
                return span;
            }
        }

        let Step::Key(name) = step else {
            return span;
        };

        let (key, found) = table.iter().find(|(key, _)| key.get_ref() == name)?;
        span = Some(key.span());
        value = Some(found);
    }

    span
}

mod files;
pub use files::*;

#[cfg(test)]
mod tests;
