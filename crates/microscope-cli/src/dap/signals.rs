//! Maps DAP `setExceptionBreakpoints` filters to signal policies, language exceptions,
//! and syscall catchpoints.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use microscope_engine::ExceptionStops;
use serde_json::{Value, json};

use super::protocol::SetExceptionBreakpointsArguments;

struct Filter {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    default: bool,

    signals: Option<&'static [&'static str]>,
}

const FILTERS: [Filter; 4] = [
    Filter {
        id: "fatal",
        label: "Fatal signals",
        description: "Stop on SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT, SIGSYS, and SIGTRAP, \
                      except those a language runtime handles itself, such as faults it turns \
                      into exceptions",
        default: true,
        signals: Some(&[
            "SIGSEGV", "SIGBUS", "SIGILL", "SIGFPE", "SIGABRT", "SIGSYS", "SIGTRAP",
        ]),
    },
    Filter {
        id: "interrupt",
        label: "Interrupt (SIGINT)",
        description: "Stop on SIGINT without delivering it",
        default: true,
        signals: Some(&["SIGINT"]),
    },
    Filter {
        id: "routine",
        label: "Routine signals",
        description: "Stop on signals programs use for routine work: SIGALRM, SIGURG, SIGCHLD, \
                      SIGWINCH, SIGPROF, SIGVTALRM, SIGIO, and SIGPWR",
        default: false,
        signals: Some(&[
            "SIGALRM",
            "SIGURG",
            "SIGCHLD",
            "SIGWINCH",
            "SIGPROF",
            "SIGVTALRM",
            "SIGIO",
            "SIGPWR",
        ]),
    },
    Filter {
        id: "other",
        label: "Other signals",
        description: "Stop on every other signal, such as SIGUSR1, SIGTERM, SIGPIPE, and \
                      real-time signals",
        default: true,
        signals: None,
    },
];

pub fn filters() -> Value {
    let signals = FILTERS.iter().map(|filter| {
        json!({
            "filter": filter.id,
            "label": filter.label,
            "description": filter.description,
            "default": filter.default,
            "supportsCondition": true,
            "conditionDescription": "Comma-separated signals to stop on instead, such as SIGUSR1,SIGUSR2",
        })
    });
    let exceptions = ExceptionStops::filters().iter().map(|filter| {
        if filter.id == "python-raised" {
            json!({
                "filter": filter.id,
                "label": filter.label,
                "description": filter.description,
                "default": filter.default,
                "supportsCondition": true,
                "conditionDescription": "Comma-separated exception types (e.g. ValueError,KeyError) or '*' for stdlib too",
            })
        } else {
            json!({
                "filter": filter.id,
                "label": filter.label,
                "description": filter.description,
                "default": filter.default,
            })
        }
    });
    let syscalls = json!({
        "filter": SYSCALLS,
        "label": "System calls",
        "description": "Stop as system calls begin and return. While this is on, every call \
                        the program makes stops its thread briefly.",
        "default": false,
        "supportsCondition": true,
        "conditionDescription": "Comma-separated calls to stop at, such as openat,connect; every call when empty",
    });
    signals.chain(exceptions).chain([syscalls]).collect()
}

const SYSCALLS: &str = "syscalls";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    enabled: BTreeMap<&'static str, Option<Vec<String>>>,

    /// What the client asked for. Until it does, the program keeps the stops
    /// it was launched or attached with.
    exceptions: Option<ExceptionStops>,

    syscalls: Option<Arc<[microscope_engine::syscalls::SyscallId]>>,
}

impl Default for Selection {
    fn default() -> Self {
        let enabled = FILTERS
            .iter()
            .filter(|filter| filter.default)
            .map(|filter| (filter.id, None))
            .collect();
        Self {
            enabled,
            exceptions: None,
            syscalls: None,
        }
    }
}

fn syscall_list(text: &str) -> Result<Arc<[microscope_engine::syscalls::SyscallId]>, String> {
    let mut calls = Vec::new();

    for name in text
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let named: Vec<_> = microscope_engine::syscalls::Abi::ALL
            .into_iter()
            .filter_map(|abi| microscope_engine::syscalls::SyscallId::named(abi, name))
            .collect();
        if named.is_empty() {
            return Err(format!("unknown system call '{name}'"));
        }

        calls.extend(named);
    }

    Ok(calls.into())
}

impl Selection {
    #[cfg(test)]
    pub fn stops(&self, code: u64) -> bool {
        self.stops_for(microscope_engine::backend::HOST_OS, code)
    }

    pub fn stops_for(&self, os: microscope_engine::TargetOs, code: u64) -> bool {
        self.stopping_for(os).contains(&code)
    }

    pub fn exceptions(&self) -> Option<ExceptionStops> {
        self.exceptions.clone()
    }

    pub const fn syscalls(&self) -> Option<&Arc<[microscope_engine::syscalls::SyscallId]>> {
        self.syscalls.as_ref()
    }

    #[cfg(test)]
    pub fn parse(arguments: &SetExceptionBreakpointsArguments) -> (Self, Vec<Value>) {
        Self::parse_for(None, arguments)
    }

    pub fn parse_for(
        target_os: Option<microscope_engine::TargetOs>,
        arguments: &SetExceptionBreakpointsArguments,
    ) -> (Self, Vec<Value>) {
        let mut enabled = BTreeMap::new();
        let mut exceptions = ExceptionStops::NONE;
        let mut syscalls = None;
        let mut breakpoints = Vec::new();
        let options = arguments.filter_options.iter().flatten().map(|option| {
            (
                option.filter_id.as_str(),
                option
                    .condition
                    .as_deref()
                    .filter(|text| !text.trim().is_empty()),
            )
        });

        for (id, condition) in arguments
            .filters
            .iter()
            .map(|id| (id.as_str(), None))
            .chain(options)
        {
            if id == SYSCALLS {
                match syscall_list(condition.unwrap_or_default()) {
                    Ok(calls) => {
                        syscalls = Some(calls);
                        breakpoints.push(json!({"verified": true}));
                    }
                    Err(message) => breakpoints.push(unverified(&message)),
                }

                continue;
            }

            if let Some(chosen) = exceptions.clone().with(id, true) {
                if let Some(cond) = condition {
                    if id == "python-raised" {
                        exceptions = chosen.with_raised_filter(Some(Arc::from(cond)));
                        breakpoints.push(json!({"verified": true}));
                        continue;
                    }
                    breakpoints.push(unverified(&format!(
                        "exception filter '{id}' takes no condition"
                    )));
                    continue;
                }

                exceptions = chosen;
                breakpoints.push(json!({"verified": true}));
                continue;
            }

            let Some(filter) = FILTERS.iter().find(|filter| filter.id == id) else {
                breakpoints.push(unverified(&format!("unknown exception filter '{id}'")));
                continue;
            };

            let signals = match condition.map(|c| signal_list(target_os, c)).transpose() {
                Ok(signals) => signals,
                Err(message) => {
                    breakpoints.push(unverified(&message));
                    continue;
                }
            };

            enabled.insert(filter.id, signals);
            breakpoints.push(json!({"verified": true}));
        }

        (
            Self {
                enabled,
                exceptions: Some(exceptions),
                syscalls,
            },
            breakpoints,
        )
    }

    fn stopping_for(&self, os: microscope_engine::TargetOs) -> BTreeSet<u64> {
        let grouped = FILTERS
            .iter()
            .filter_map(|filter| filter.signals)
            .flatten()
            .filter_map(|name| microscope_engine::signal_named_for(os, name))
            .collect::<BTreeSet<_>>();
        let mut stopping = BTreeSet::new();

        for filter in &FILTERS {
            match self.enabled.get(filter.id) {
                None => {}
                Some(Some(listed)) => {
                    stopping.extend(
                        listed
                            .iter()
                            .filter_map(|name| microscope_engine::signal_named_for(os, name)),
                    );
                }
                Some(None) => match filter.signals {
                    Some(names) => {
                        stopping.extend(
                            names
                                .iter()
                                .filter_map(|name| microscope_engine::signal_named_for(os, name)),
                        );
                    }
                    None => stopping.extend(
                        microscope_engine::signal_codes_for(os)
                            .filter(|code| !grouped.contains(code)),
                    ),
                },
            }
        }

        stopping
    }
}

fn unverified(message: &str) -> Value {
    json!({"verified": false, "message": message, "reason": "failed"})
}

fn is_known_signal(target_os: Option<microscope_engine::TargetOs>, name: &str) -> bool {
    target_os.map_or_else(
        || {
            [
                microscope_engine::TargetOs::Linux,
                microscope_engine::TargetOs::Macos,
            ]
            .into_iter()
            .any(|os| microscope_engine::signal_named_for(os, name).is_some())
        },
        |os| microscope_engine::signal_named_for(os, name).is_some(),
    )
}

fn signal_list(
    target_os: Option<microscope_engine::TargetOs>,
    text: &str,
) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for name in text
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if !is_known_signal(target_os, name) {
            return Err(format!("unknown signal '{name}'"));
        }
        out.push(name.to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dap::protocol::ExceptionFilterOptions;

    fn code(name: &str) -> u64 {
        microscope_engine::signal_named(name).expect("known signal")
    }

    #[test]
    fn default_filters_stop_exactly_where_the_default_policy_does() {
        let selection = Selection::default();
        for name in [
            "SIGSEGV", "SIGABRT", "SIGINT", "SIGUSR1", "SIGTERM", "SIGPIPE",
        ] {
            assert!(selection.stops(code(name)), "{name}");
        }
        #[cfg(target_os = "linux")]
        assert!(selection.stops(code("SIG34")), "SIG34");

        for name in ["SIGALRM", "SIGURG", "SIGCHLD", "SIGWINCH", "SIGPROF"] {
            assert!(!selection.stops(code(name)), "{name}");
        }
        #[cfg(target_os = "linux")]
        assert!(!selection.stops(code("SIGPWR")), "SIGPWR");

        let advertised = filters();
        let defaults = advertised
            .as_array()
            .expect("filters")
            .iter()
            .filter(|filter| filter["default"] == json!(true))
            .map(|filter| filter["filter"].as_str().expect("id").to_owned())
            .collect::<Vec<_>>();
        let (parsed, _) = Selection::parse(&SetExceptionBreakpointsArguments {
            filters: defaults,
            filter_options: None,
        });
        let asked = Selection {
            exceptions: Some(ExceptionStops::default()),
            ..selection
        };
        assert_eq!(parsed, asked);
    }

    #[test]
    fn conditions_replace_a_filters_signals_and_bad_entries_are_unverified() {
        let (selection, breakpoints) = Selection::parse(&SetExceptionBreakpointsArguments {
            filters: vec!["fatal".to_owned(), "bogus".to_owned()],
            filter_options: Some(vec![
                ExceptionFilterOptions {
                    filter_id: "other".to_owned(),
                    condition: Some(" SIGUSR1, usr2 ".to_owned()),
                },
                ExceptionFilterOptions {
                    filter_id: "routine".to_owned(),
                    condition: Some("SIGNOPE".to_owned()),
                },
            ]),
        });
        assert!(selection.stops(code("SIGSEGV")));
        assert_eq!(selection.exceptions(), Some(ExceptionStops::NONE));
        assert!(selection.stops(code("SIGUSR1")) && selection.stops(code("SIGUSR2")));
        assert!(!selection.stops(code("SIGTERM")) && !selection.stops(code("SIGINT")));
        assert!(!selection.stops(code("SIGALRM")));
        assert_eq!(
            breakpoints,
            [
                json!({"verified": true}),
                unverified("unknown exception filter 'bogus'"),
                json!({"verified": true}),
                unverified("unknown signal 'SIGNOPE'"),
            ]
        );
    }

    #[test]
    fn stops_for_resolves_cross_os_signal_numbers_for_core_dumps() {
        use microscope_engine::TargetOs;

        let selection = Selection::default();
        // SIGBUS is 7 on Linux, 10 on macOS; SIGURG (routine, non-stopping) is 23 on Linux, 16 on macOS.
        assert!(selection.stops_for(TargetOs::Linux, 7));
        assert!(!selection.stops_for(TargetOs::Linux, 23));
        assert!(selection.stops_for(TargetOs::Linux, 34));

        assert!(selection.stops_for(TargetOs::Macos, 10));
        assert!(!selection.stops_for(TargetOs::Macos, 16));
        assert!(!selection.stops_for(TargetOs::Macos, 34));
    }
}
