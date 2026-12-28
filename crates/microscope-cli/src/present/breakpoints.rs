use std::collections::BTreeSet;

use microscope_engine::{Breakpoint, BreakpointOptions, BreakpointSpec, Condition, LogMessage};

use super::command_specs::{is_javascript, is_python};

/// Inputs shared by CLI and DAP when building [`BreakpointOptions`].
#[derive(Debug, Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag maps 1:1 to a BreakpointOptions / syntax switch"
)]
pub struct BreakpointOptionSpec<'a> {
    pub hit_condition: Option<&'a str>,
    pub condition: Option<&'a str>,
    pub log_message: Option<&'a str>,
    pub enabled: bool,
    pub temporary: bool,
    pub pending: bool,
    pub runtime_syntax: bool,
}

/// Returns whether conditions and log messages for `location` should use
/// runtime expression syntax (e.g., Python) instead of native expression syntax.
#[must_use]
pub fn uses_runtime_syntax(location: &BreakpointSpec, interprets_python: bool) -> bool {
    is_python(location) || (matches!(location, BreakpointSpec::Function(_)) && interprets_python)
}

/// Returns whether CLI breakpoints for `location` default to pending resolution
/// (Python and JavaScript locations resolve lazily as modules load).
#[must_use]
pub fn default_pending(location: &BreakpointSpec) -> bool {
    is_python(location) || is_javascript(location)
}

/// Parses and assembles [`BreakpointOptions`] identically across CLI and DAP.
pub fn build_options(
    spec: BreakpointOptionSpec<'_>,
) -> microscope_engine::Result<BreakpointOptions> {
    let parse_cond = if spec.runtime_syntax {
        Condition::parse_runtime
    } else {
        Condition::parse
    };
    let parse_log = if spec.runtime_syntax {
        LogMessage::parse_runtime
    } else {
        LogMessage::parse
    };
    Ok(BreakpointOptions {
        hit_condition: spec.hit_condition.map(str::parse).transpose()?,
        condition: spec.condition.map(parse_cond).transpose()?,
        log_message: spec.log_message.map(parse_log).transpose()?,
        enabled: spec.enabled,
        temporary: spec.temporary,
        pending: spec.pending,
    })
}

pub fn pending_message(breakpoint: &Breakpoint) -> Option<String> {
    if breakpoint.pending_locations.is_empty() {
        return breakpoint
            .pending_reason
            .as_deref()
            .map(|reason| format!("pending: {reason}"));
    }
    let reasons = breakpoint
        .pending_locations
        .iter()
        .map(|pending| pending.reason.as_ref())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join("; ");
    let what = if breakpoint.ready_locations().next().is_some() {
        "some locations pending confirmation"
    } else {
        "runtime configuration pending confirmation"
    };
    Some(format!("{what}: {reasons}"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use microscope_engine::LineNumber;

    use super::*;

    #[test]
    fn runtime_syntax_and_pending_follow_location_kind() {
        let py_src = BreakpointSpec::Source {
            path: PathBuf::from("app.py"),
            line: LineNumber::new(10).expect("nonzero"),
        };
        let js_src = BreakpointSpec::Source {
            path: PathBuf::from("app.ts"),
            line: LineNumber::new(5).expect("nonzero"),
        };
        let py_fn = BreakpointSpec::Function("py:worker".to_owned());
        let cpp_ns = BreakpointSpec::Function("py::worker".to_owned());
        let bare_fn = BreakpointSpec::Function("worker".to_owned());

        assert!(uses_runtime_syntax(&py_src, false));
        assert!(default_pending(&py_src));
        assert!(!uses_runtime_syntax(&js_src, false));
        assert!(default_pending(&js_src));
        assert!(uses_runtime_syntax(&py_fn, false));
        assert!(default_pending(&py_fn));
        assert!(!uses_runtime_syntax(&cpp_ns, false));
        assert!(!default_pending(&cpp_ns));
        assert!(!uses_runtime_syntax(&bare_fn, false));
        assert!(uses_runtime_syntax(&bare_fn, true));
    }

    #[test]
    fn build_options_preserves_explicit_pending_and_runtime_syntax() {
        let opts = build_options(BreakpointOptionSpec {
            hit_condition: Some("== 3"),
            condition: Some("x == 1 and y == 2"),
            log_message: Some("x={x}"),
            enabled: true,
            temporary: false,
            pending: true,
            runtime_syntax: true,
        })
        .expect("valid runtime syntax options");
        assert!(opts.pending);
        assert!(opts.enabled);
        assert!(!opts.temporary);
        assert!(opts.hit_condition.is_some());
        assert!(opts.condition.is_some());
        assert!(opts.log_message.is_some());
    }
}
