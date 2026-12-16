use crate::analysis::inspect::{self, InspectedCommand};
use crate::capture::Capture;

use super::protocol::{
    ProfileCommand, ProfileFile, ProfileInspection, ProfileModule, ProfileProcess, ProfileTable,
};

fn into_command(cmd: InspectedCommand) -> ProfileCommand {
    ProfileCommand {
        arguments: cmd.arguments,
        text: cmd.text,
    }
}

pub(super) fn recorded_command(capture: &Capture) -> Option<ProfileCommand> {
    inspect::recorded_command(capture).map(into_command)
}

pub(super) fn inspection(capture: &Capture, file: Option<ProfileFile>) -> ProfileInspection {
    let inspected = inspect::inspect(capture);
    ProfileInspection {
        processes: inspected
            .processes
            .into_iter()
            .map(|p| ProfileProcess {
                pid: p.pid,
                name: p.name,
                command: p.command.map(into_command),
            })
            .collect(),
        modules: inspected
            .modules
            .into_iter()
            .map(|m| ProfileModule {
                path: m.path,
                size: m.size,
                build_id: m.build_id,
                frames: m.frames,
            })
            .collect(),
        depths: inspected.depths,
        over_time: inspected.over_time,
        distinct_stacks: inspected.distinct_stacks,
        frames: inspected.frames,
        frames_with_lines: inspected.frames_with_lines,
        counted: inspected.counted,
        stack_bytes: inspected.stack_bytes,
        shortened: inspected.shortened,
        recorder_setup: inspected.recorder_setup,
        recorder_finishing: inspected.recorder_finishing,
        tables: inspected
            .tables
            .into_iter()
            .map(|(name, bytes)| ProfileTable {
                name: name.to_owned(),
                bytes,
            })
            .collect(),
        file,
    }
}
