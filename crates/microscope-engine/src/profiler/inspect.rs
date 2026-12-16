use super::Profile;
pub use crate::analysis::inspect::{
    InspectedCommand, InspectedModule, InspectedProcess, Inspection, TIME_BINS,
};

impl Profile {
    #[must_use]
    pub fn inspect(&self) -> Inspection {
        crate::analysis::inspect::inspect(&self.capture)
    }

    #[must_use]
    pub fn recorded_command(&self) -> Option<InspectedCommand> {
        crate::analysis::inspect::recorded_command(&self.capture)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::inspect::{ARGUMENTS, arguments_setting};
    use crate::capture::builder::CaptureBuilder;
    use crate::capture::records::{FrameKind, NONE, Truncation};
    use crate::model::{Pid, Tid};
    use crate::profiler::{command_setting, encode_cmdline};

    #[test]
    fn arguments_keep_their_boundaries() {
        let cases: [(&[u8], &str); 5] = [
            (b"", "[]"),
            (b"\0\0", "[]"),
            (b"rg\0-e\0a b\0", r#"["rg","-e","a b"]"#),
            (b"cmd\0\0last\0\0\0", r#"["cmd","","last"]"#),
            (b"no-terminator", r#"["no-terminator"]"#),
        ];
        for (cmdline, expected) in cases {
            assert_eq!(encode_cmdline(cmdline), expected, "{cmdline:?}");
        }
    }

    #[test]
    fn command_prefers_arguments_and_falls_back_to_text() {
        let mut builder = CaptureBuilder::new();
        builder.process(Pid::new(1), 0);
        builder.process(Pid::new(2), 0);
        builder.setting(&command_setting(0), "rg -e a b");
        builder.setting(&arguments_setting(0), &encode_cmdline(b"rg\0-e\0a b\0"));
        builder.setting(&command_setting(1), "old style");
        builder.setting(&arguments_setting(1), "not json");
        let inspection = Profile::from_capture(builder.finish()).inspect();

        let first = InspectedCommand {
            arguments: Some(vec!["rg".into(), "-e".into(), "a b".into()]),
            text: "rg -e a b".into(),
        };
        assert_eq!(inspection.command, Some(first.clone()));
        assert_eq!(inspection.processes[0].command, Some(first));
        assert_eq!(
            inspection.processes[1].command,
            Some(InspectedCommand {
                arguments: None,
                text: "old style".into()
            })
        );
    }

    #[test]
    fn a_trace_without_processes_uses_the_program_it_ran() {
        let mut builder = CaptureBuilder::new();
        builder.setting(ARGUMENTS, r#"["/bin/true","x y"]"#);
        let inspection = Profile::from_capture(builder.finish()).inspect();

        assert_eq!(
            inspection.command,
            Some(InspectedCommand {
                arguments: Some(vec!["/bin/true".into(), "x y".into()]),
                text: "/bin/true x y".into(),
            })
        );
    }

    #[test]
    fn depths_count_frames_but_not_truncation_markers() {
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        let module = builder.module("/bin/app", Some("abcd"), [1; 16], 4096);
        let other = builder.module("/lib/other.so", None, [2; 16], 10);
        let a = builder.frame(FrameKind::Native, module, 0x10, 0);
        let b = builder.frame(FrameKind::Native, module, 0x20, 0);
        let c = builder.frame(FrameKind::Native, other, 0x30, 0);
        let cut = builder.truncation(Truncation::StackCopyExhausted, module);

        let deep = builder.stack(&[c, b, a]);
        let shallow = builder.stack(&[a]);
        let cut_short = builder.stack(&[cut, b, a]);
        for (time, stack) in [
            (0, deep),
            (1, deep),
            (2, shallow),
            (3, cut_short),
            (4, NONE),
        ] {
            builder.sample(thread, time, 1, stack, NONE);
        }
        let inspection = Profile::from_capture(builder.finish()).inspect();

        assert_eq!(inspection.depths, vec![1, 1, 1, 2]);
        assert_eq!(inspection.distinct_stacks, 4);
        assert_eq!(inspection.frames, 4);

        let modules: Vec<_> = inspection
            .modules
            .iter()
            .map(|module| {
                (
                    module.path.as_str(),
                    module.build_id.as_deref(),
                    module.size,
                    module.frames,
                )
            })
            .collect();
        assert_eq!(
            modules,
            vec![
                ("/bin/app", Some("abcd"), 4096, 3),
                ("/lib/other.so", None, 10, 1)
            ]
        );
    }

    #[test]
    fn samples_fall_in_equal_slices_of_the_span() {
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);

        builder.setting("start", "1000");
        builder.setting("end", "1599");
        for time in [1000, 1009, 1010, 1300, 1589, 1590, 1599] {
            builder.sample(thread, time, 1, NONE, NONE);
        }
        let inspection = Profile::from_capture(builder.finish()).inspect();

        let mut expected = vec![0; TIME_BINS];
        expected[0] = 2;
        expected[1] = 1;
        expected[30] = 1;
        expected[58] = 1;
        expected[59] = 2;
        assert_eq!(inspection.over_time, expected);
        assert_eq!(inspection.depths, vec![7]);
    }

    #[test]
    fn empty_profiles_have_no_time_slices() {
        let empty = Profile::from_capture(CaptureBuilder::new().finish()).inspect();
        assert!(empty.over_time.is_empty());
        assert!(empty.depths.is_empty());
        assert_eq!(empty.command, None);
    }
}
