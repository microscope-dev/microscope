//! Capture inspection summary: commands, processes, modules, stack depths,
//! sample density over time, accounting counters, and table sizes.

use crate::capture::Capture;
use crate::capture::records::{AccountKind, CaptureTable, FrameKind};

pub const TIME_BINS: usize = 60;
pub const ARGUMENTS: &str = "arguments";

#[must_use]
pub fn arguments_setting(process: u32) -> String {
    format!("arguments {process}")
}

#[must_use]
pub fn command_setting(process: u32) -> String {
    format!("command {process}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspection {
    pub command: Option<InspectedCommand>,
    pub processes: Vec<InspectedProcess>,
    pub modules: Vec<InspectedModule>,
    pub depths: Vec<u64>,
    pub over_time: Vec<u64>,
    pub distinct_stacks: u64,
    pub frames: u64,
    pub frames_with_lines: u64,
    pub counted: u64,
    pub stack_bytes: u64,
    pub shortened: u64,
    pub recorder_setup: u64,
    pub recorder_finishing: u64,
    pub tables: Vec<(&'static str, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedCommand {
    pub arguments: Option<Vec<String>>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedProcess {
    pub pid: u32,
    pub name: String,
    pub command: Option<InspectedCommand>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedModule {
    pub path: String,
    pub size: u64,
    pub build_id: Option<String>,
    pub frames: u64,
}

fn process_command(capture: &Capture, process: u32) -> Option<&str> {
    capture
        .setting(&command_setting(process))
        .filter(|command| !command.is_empty())
}

fn command_of(capture: &Capture, key: &str, text: Option<String>) -> Option<InspectedCommand> {
    let arguments = capture
        .setting(key)
        .and_then(|value| serde_json::from_str::<Vec<String>>(value).ok())
        .filter(|arguments| !arguments.is_empty());
    let text = match &arguments {
        Some(arguments) => arguments.join(" "),
        None => text.filter(|text| !text.is_empty())?,
    };
    Some(InspectedCommand { arguments, text })
}

#[must_use]
pub fn recorded_command(capture: &Capture) -> Option<InspectedCommand> {
    let first = (!capture.processes.is_empty())
        .then(|| {
            command_of(
                capture,
                &arguments_setting(0),
                process_command(capture, 0).map(str::to_owned),
            )
        })
        .flatten();

    first.or_else(|| {
        command_of(
            capture,
            ARGUMENTS,
            capture.setting("program").map(str::to_owned),
        )
    })
}

#[must_use]
pub fn inspect(capture: &Capture) -> Inspection {
    let processes: Vec<_> = capture
        .processes
        .iter()
        .enumerate()
        .map(|(row, process)| {
            let row = u32::try_from(row).unwrap_or(u32::MAX);
            InspectedProcess {
                pid: process.pid.get(),
                name: capture.string(process.name.get()).to_owned(),
                command: command_of(
                    capture,
                    &arguments_setting(row),
                    process_command(capture, row).map(str::to_owned),
                ),
            }
        })
        .collect();
    let command = recorded_command(capture);

    let mut module_frames = vec![0_u64; capture.modules.len()];
    for frame in &capture.frames {
        if let Some(count) = module_frames.get_mut(frame.module.get() as usize) {
            *count += 1;
        }
    }
    let modules = capture
        .modules
        .iter()
        .zip(module_frames)
        .map(|(module, frames)| InspectedModule {
            path: capture.string(module.path.get()).to_owned(),
            size: module.size.get(),
            build_id: Some(capture.string(module.build_id.get()).to_owned())
                .filter(|id| !id.is_empty()),
            frames,
        })
        .collect();

    let mut stacks: Vec<u32> = capture
        .samples
        .iter()
        .map(|sample| sample.stack.get())
        .collect();
    stacks.sort_unstable();
    stacks.dedup();

    Inspection {
        command,
        processes,
        modules,
        depths: depths(capture),
        over_time: over_time(capture),
        distinct_stacks: stacks.len() as u64,
        frames: capture.frames.len() as u64,
        frames_with_lines: capture
            .frame_symbols
            .iter()
            .filter(|range| range.count.get() > 0)
            .count() as u64,
        counted: capture.account(AccountKind::Counted as u32),
        stack_bytes: capture.account(AccountKind::StackBytes as u32),
        shortened: capture.account(AccountKind::ShortenedStacks as u32),
        recorder_setup: capture.account(AccountKind::RecorderSetup as u32),
        recorder_finishing: capture
            .setting("final debug enrichment cpu ns")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        tables: capture
            .table_sizes()
            .filter(|(_, bytes)| *bytes > 0)
            .map(|(kind, bytes)| (table_name(kind), bytes))
            .collect(),
    }
}

#[must_use]
pub fn depths(capture: &Capture) -> Vec<u64> {
    let mut depth = Vec::with_capacity(capture.stacks.len());
    for (index, node) in capture.stacks.iter().enumerate() {
        debug_assert_eq!(depth.len(), index, "depths of stack nodes before {index}");
        let above = depth.get(node.parent.get() as usize).copied().unwrap_or(0);
        let marker = capture
            .frames
            .get(node.frame.get() as usize)
            .is_some_and(|frame| frame.kind == FrameKind::Truncated as u8);
        depth.push(above + usize::from(!marker));
    }

    let mut counts = Vec::new();
    for sample in &capture.samples {
        let frames = depth.get(sample.stack.get() as usize).copied().unwrap_or(0);
        if counts.len() <= frames {
            counts.resize(frames + 1, 0);
        }
        if let Some(count) = counts.get_mut(frames) {
            *count += 1;
        }
    }
    counts
}

#[must_use]
pub fn over_time(capture: &Capture) -> Vec<u64> {
    let samples = &capture.samples;
    if samples.is_empty() {
        return Vec::new();
    }

    let (start, end) = capture.span();
    let last = samples
        .iter()
        .map(|sample| sample.time.get())
        .max()
        .unwrap_or(end);
    let first = samples
        .iter()
        .map(|sample| sample.time.get())
        .min()
        .unwrap_or(start);
    let start = if start == 0 { first } else { start.min(first) };
    let width = i128::from(end.max(last)) - i128::from(start) + 1;

    let mut bins = vec![0; TIME_BINS];
    for sample in samples {
        let offset = i128::from(sample.time.get()) - i128::from(start);
        let bin = usize::try_from(offset * TIME_BINS as i128 / width).unwrap_or(0);
        if let Some(count) = bins.get_mut(bin.min(TIME_BINS - 1)) {
            *count += 1;
        }
    }
    bins
}

#[must_use]
pub const fn table_name(kind: CaptureTable) -> &'static str {
    match kind {
        CaptureTable::Strings => "strings",
        CaptureTable::Settings => "settings",
        CaptureTable::Modules => "modules",
        CaptureTable::Processes => "processes",
        CaptureTable::Threads => "threads",
        CaptureTable::Mappings => "mappings",
        CaptureTable::Frames => "frames",
        CaptureTable::Stacks => "stacks",
        CaptureTable::Samples => "samples",
        CaptureTable::SampleRanges => "sample ranges",
        CaptureTable::FrameSymbols => "frame lines",
        CaptureTable::Lines => "source lines",
        CaptureTable::Functions => "functions",
        CaptureTable::Accounting => "accounting",
        CaptureTable::OffCpu => "off-CPU spans",
        CaptureTable::OffCpuRanges => "off-CPU ranges",
        CaptureTable::Sites => "probe sites",
        CaptureTable::Zones => "zones",
        CaptureTable::ZoneRanges => "zone ranges",
        CaptureTable::Plots => "plots",
        CaptureTable::Markers => "markers",
        CaptureTable::Tasks => "tasks",
        CaptureTable::TaskWaits => "task waits",
        CaptureTable::Gaps => "gaps",
        CaptureTable::Syscalls => "system calls",
        CaptureTable::SyscallBlobs => "call arguments",
        CaptureTable::SyscallNotes => "call notes",
        CaptureTable::SyscallStats => "call counts",
        CaptureTable::SyscallErrnos => "call errors",
    }
}
