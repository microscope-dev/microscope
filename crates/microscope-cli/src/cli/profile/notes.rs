use microscope_engine::profiler::Profile;

fn clean_unwalked_reason(why: &str) -> &str {
    let trimmed = why.trim_end_matches('.');
    for suffix in [
        " or record with --snapshots 10ms to read them as the program runs",
        ", or record with --snapshots 10ms",
        "; record with --snapshots 10ms",
        ", or pass --snapshots 10ms to read frames without privilege",
    ] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            return stripped;
        }
    }
    trimmed
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "percentage display needs no more precision than rounded f64"
)]
fn unnamed_python_suffix(profile: &Profile, include_symbols: bool) -> String {
    use microscope_data::capture::records::{AccountKind, Truncation};

    let total = u64::try_from(profile.samples()).unwrap_or(u64::MAX);
    if total == 0 {
        return String::new();
    }
    let unknown = profile
        .capture()
        .account(AccountKind::Truncated as u32 + Truncation::InterpretedUnknown as u32);
    let unmapped = profile
        .capture()
        .account(AccountKind::Truncated as u32 + Truncation::UnmappedAddress as u32);
    let missing = if unknown > 0 {
        unknown
    } else if include_symbols && unmapped > 0 {
        unmapped
    } else {
        total
    };
    let pct = (missing.min(total) as f64 * 100.0 / total as f64).round() as u64;
    if include_symbols {
        format!(": {pct}% of samples have no Python or symbol names")
    } else {
        format!(": {pct}% of samples have no Python names")
    }
}

fn format_python_reason(reason: &str) -> String {
    let trimmed = reason.trim().trim_end_matches('.');
    if let Some((head, detail)) = trimmed.split_once(": ") {
        format!("{head} ({detail})")
    } else {
        trimmed.to_owned()
    }
}

fn format_python_thread_problem(problem: &str) -> String {
    if problem.contains("multiple Python thread states") {
        "Python subinterpreters are not supported (multiple Python thread states on one thread)"
            .to_owned()
    } else if problem.contains("no proven matching debugger thread") {
        "Python's thread IDs are out of date (for example after uWSGI --master fork)".to_owned()
    } else {
        format!("Python threads could not be mapped ({problem})")
    }
}

pub(super) fn recording_notes(profile: &Profile) -> Vec<String> {
    let settings = profile.settings();
    let unwalked = profile
        .setting("interpreted frames")
        .and_then(|value| value.strip_prefix("not walked: "))
        .map(clean_unwalked_reason)
        .map(|why| format!("Python and JavaScript functions are unnamed: {why}."));
    let mut notes = unwalked.into_iter().collect::<Vec<_>>();
    notes.extend(settings.iter().filter_map(|(key, value)| {
        let module = key.strip_prefix("debug information ")?;
        let reason = value.strip_prefix("incomplete: ")?;
        Some(format!(
            "{module}'s debug information is incomplete: {reason}."
        ))
    }));

    let v8_entries: Vec<(&str, &str)> = settings
        .iter()
        .filter_map(|(key, value)| {
            let module = key.strip_prefix("v8 runtime ")?;
            let reason = value.strip_prefix("unsupported: ")?;
            Some((module, reason))
        })
        .collect();
    let mut seen_v8 = std::collections::BTreeSet::new();
    for &(module, reason) in v8_entries
        .iter()
        .filter(|(module, _)| !module.starts_with("pid "))
        .chain(
            v8_entries
                .iter()
                .filter(|(module, _)| module.starts_with("pid ")),
        )
    {
        if seen_v8.insert(reason) {
            notes.push(format!(
                "{module}: JavaScript frames cannot be read: {reason}."
            ));
        }
    }

    let python_suffix = unnamed_python_suffix(profile, false);
    let mut seen_python = std::collections::BTreeSet::new();
    let python_runtime_reasons = settings.iter().filter_map(|(key, value)| {
        key.strip_prefix("python runtime ")?;
        value.strip_prefix("unsupported: ")
    });
    let python_pid_reasons = settings.iter().filter_map(|(key, value)| {
        let rest = key.strip_prefix("python ")?;
        rest.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then_some(())?;
        value.strip_prefix("not read: ")
    });
    let mut has_python_runtime_note = false;
    for reason in python_runtime_reasons {
        let formatted = format_python_reason(reason);
        if seen_python.insert(formatted.clone()) {
            has_python_runtime_note = true;
            notes.push(format!("{formatted}{python_suffix}."));
        }
    }
    for reason in python_pid_reasons {
        let formatted = format_python_reason(reason);
        if has_python_runtime_note && reason.contains("its version is unknown") {
            continue;
        }
        if seen_python.insert(formatted.clone()) {
            notes.push(format!("{formatted}{python_suffix}."));
        }
    }
    for (key, value) in &settings {
        if key.starts_with("python ") && key.ends_with(" threads") {
            let formatted = format_python_thread_problem(value);
            if seen_python.insert(formatted.clone()) {
                notes.push(format!("{formatted}{python_suffix}."));
            }
        }
    }

    let permission_denied = settings.iter().any(|(key, value)| {
        (key.starts_with("process ") && key.ends_with(" mappings") || key.starts_with("image "))
            && value.starts_with("not read: permission denied")
    });
    if permission_denied {
        let suffix = unnamed_python_suffix(profile, true);
        notes.push(format!(
            "Permission denied reading target binaries or /proc mappings (container or \
             user/group isolation){suffix}."
        ));
    }

    let unkept = settings.iter().filter_map(|(key, value)| {
        let module = key.strip_prefix("image cache ")?;
        let (location, error) = value.split_once(": ").unwrap_or((value, "unknown"));
        Some((module, location, error))
    });
    notes.extend(
        crate::present::debug_information::unkept_notes(unkept, "recording")
            .into_iter()
            .map(|note| format!("{note}.")),
    );

    notes
}

#[cfg(test)]
mod tests {
    use microscope_engine::profiler::Profile;

    #[test]
    fn recording_notes_surfaces_and_deduplicates_unsupported_v8_layout_warnings() {
        let reason =
            "V8 11.3 has no layout in this build of microscope (supported: Node 22, 24, 26)";
        let profile = Profile::of_stacks("nanoseconds", &[]).with_settings(&[
            ("v8 runtime pid 4242", &format!("unsupported: {reason}")),
            (
                "v8 runtime /usr/bin/node",
                &format!("unsupported: {reason}"),
            ),
        ]);
        let notes = super::recording_notes(&profile);
        assert_eq!(
            notes,
            vec![format!(
                "/usr/bin/node: JavaScript frames cannot be read: {reason}."
            )]
        );
    }

    #[test]
    fn recording_notes_surfaces_python_unreadable_reasons_with_unnamed_percentages() {
        use microscope_data::capture::CaptureBuilder;
        use microscope_data::capture::records::{AccountKind, NONE, Truncation};
        use microscope_data::model::{Pid, Tid};

        let make = |settings: &[(&str, &str)], truncated: Option<(Truncation, u64)>| -> Profile {
            let mut builder = CaptureBuilder::new();
            let pid = Pid::new(100);
            builder.process(pid, 0);
            let thread = builder.thread(pid, Tid::new(100), 0);
            for i in 0..100_i64 {
                builder.sample(thread, i * 1_000_000, 1_000_000, NONE, NONE);
            }
            for &(key, value) in settings {
                builder.setting(key, value);
            }
            if let Some((kind, count)) = truncated {
                builder.count(AccountKind::Truncated as u32 + kind as u32, count);
            }
            let mut bytes = Vec::new();
            microscope_data::capture::file::write(&builder.finish(), &mut bytes).expect("write");
            Profile::from_bytes(&bytes).expect("read").profile
        };

        // 1. CPython 3.11 deduplicated across `python runtime <path>` and `python <pid>`.
        let reason = "CPython 3.11.17 is not supported: microscope reads 3.12 through 3.15";
        let profile = make(
            &[
                (
                    "python runtime /usr/bin/python3.11",
                    &format!("unsupported: {reason}"),
                ),
                ("python 1234", &format!("not read: {reason}")),
            ],
            Some((Truncation::InterpretedUnknown, 98)),
        );
        assert_eq!(
            super::recording_notes(&profile),
            vec![
                "CPython 3.11.17 is not supported (microscope reads 3.12 through 3.15): 98% of samples have no Python names."
            ]
        );

        // 2. PyPy (0 InterpretedUnknown -> 100% of samples have no Python names).
        let pypy = make(
            &[(
                "python runtime /usr/bin/libpypy3.10-c.so",
                "unsupported: PyPy is not supported: microscope reads CPython 3.12 through 3.15",
            )],
            None,
        );
        assert_eq!(
            super::recording_notes(&pypy),
            vec![
                "PyPy is not supported (microscope reads CPython 3.12 through 3.15): 100% of samples have no Python names."
            ]
        );

        // 3. Subinterpreters & uWSGI stale TIDs.
        let sub = make(
            &[(
                "python 5555 threads",
                "debugger thread 5555 has multiple Python thread states; the BPF engine cannot select one",
            )],
            Some((Truncation::InterpretedUnknown, 75)),
        );
        assert_eq!(
            super::recording_notes(&sub),
            vec![
                "Python subinterpreters are not supported (multiple Python thread states on one thread): 75% of samples have no Python names."
            ]
        );

        let uwsgi = make(
            &[(
                "python 6666 threads",
                "target native thread 6660 has no proven matching debugger thread in its namespace",
            )],
            Some((Truncation::InterpretedUnknown, 99)),
        );
        assert_eq!(
            super::recording_notes(&uwsgi),
            vec![
                "Python's thread IDs are out of date (for example after uWSGI --master fork): 99% of samples have no Python names."
            ]
        );

        // 4. Permission denied container mappings / images.
        let denied = make(
            &[(
                "process 7777 mappings",
                "not read: permission denied reading /proc/7777/maps (container or user/group isolation)",
            )],
            Some((Truncation::UnmappedAddress, 100)),
        );
        assert_eq!(
            super::recording_notes(&denied),
            vec![
                "Permission denied reading target binaries or /proc mappings (container or user/group isolation): 100% of samples have no Python or symbol names."
            ]
        );
    }
}
