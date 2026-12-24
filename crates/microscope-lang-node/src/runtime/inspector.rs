pub use super::exceptions::{filter as exception_filter, pause_state};

pub const RELEASE: &str = "Runtime.runIfWaitingForDebugger";

pub const ENABLE_RUNTIME: &str = "NodeRuntime.enable";

pub const WAITING: &str = "NodeRuntime.waitingForDebugger";

pub const NOTIFY_END: &str = "NodeRuntime.notifyWhenWaitingForDisconnect";

pub const END: &str = "NodeRuntime.waitingForDisconnect";

pub const ENABLE_DEBUGGER: &str = "Debugger.enable";

pub const ENABLE_WORKERS: &str = "NodeWorker.enable";
pub const WORKER_ATTACHED: &str = "NodeWorker.attachedToWorker";
pub const WORKER_DETACHED: &str = "NodeWorker.detachedFromWorker";
pub const SET_BREAKPOINT: &str = "Debugger.setBreakpointByUrl";
pub const REMOVE_BREAKPOINT: &str = "Debugger.removeBreakpoint";

pub const SET_BREAKPOINT_AT: &str = "Debugger.setBreakpoint";

pub const POSSIBLE_BREAKPOINTS: &str = "Debugger.getPossibleBreakpoints";

pub const SCRIPT_SOURCE: &str = "Debugger.getScriptSource";

pub const ENABLE_PROFILER: &str = "Profiler.enable";

pub const COVERAGE: &str = "Profiler.getBestEffortCoverage";

pub const RESOLVED: &str = "Debugger.breakpointResolved";

pub const PAUSED: &str = "Debugger.paused";

pub const BREAK_ON_START: &str = "Break on start";
pub const RESUME: &str = "Debugger.resume";

pub const RESUMED: &str = "Debugger.resumed";

pub const PAUSE: &str = "Debugger.pause";
pub const STEP_INTO: &str = "Debugger.stepInto";
pub const STEP_OVER: &str = "Debugger.stepOver";
pub const STEP_OUT: &str = "Debugger.stepOut";

pub const SCRIPT_PARSED: &str = "Debugger.scriptParsed";

pub const GET_PROPERTIES: &str = "Runtime.getProperties";

pub fn script_path(url: &str) -> std::borrow::Cow<'_, str> {
    super::frames::file_url_path(url)
        .map_or(std::borrow::Cow::Borrowed(url), std::borrow::Cow::Owned)
}

pub const PAUSE_ON_EXCEPTIONS: &str = "Debugger.setPauseOnExceptions";

pub const EVALUATE: &str = "Runtime.evaluate";

pub const SET_BREAKPOINT_ON_CALL: &str = "Debugger.setBreakpointOnFunctionCall";

pub const SET_INSTRUMENTATION: &str = "Debugger.setInstrumentationBreakpoint";

/// V8 pauses before each script with a source map that runs as a whole. That leaves out `CommonJS`
/// modules, which Node compiles as functions.
pub const MAPPED_SCRIPT_RUNS: &str = "beforeScriptWithSourceMapExecution";

/// The reason of the pauses [`SET_INSTRUMENTATION`] asks for.
pub const INSTRUMENTATION: &str = "instrumentation";

/// Functions of Node's that run after V8 compiles a script and before the script runs.
#[derive(Debug)]
pub struct LoaderFunctions {
    /// Evaluates to a public object, from which the functions can be reached.
    pub from: &'static str,

    /// The property to follow from each object to the next.
    pub path: &'static [&'static str],

    /// The last object's properties that are the functions, or the places in them.
    pub names: &'static [&'static str],

    /// Whether a call loads the script or the source text that its first argument names or holds.
    pub loads: Option<Loads>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loads {
    File,
    Text,
}

impl Loads {
    /// Keeps V8 from pausing for the scripts that cannot hold a breakpoint.
    #[must_use]
    pub const fn condition(self, node_modules: bool) -> &'static str {
        match (self, node_modules) {
            // V8 reports an ES module, the third argument, only as Node evaluates it.
            (Self::File, true) => "!arguments[2]?.sourceMapURL",
            (Self::File, false) => {
                "!arguments[2]?.sourceMapURL && !arguments[0].includes('/node_modules/')"
            }
            (Self::Text, _) => "arguments[0].includes('sourceMappingURL=')",
        }
    }
}

/// The names of the variables a function closes over, and of the place it begins, among the
/// properties V8 gives it.
const SCOPES: &str = "[[Scopes]]";
pub const FUNCTION_LOCATION: &str = "[[FunctionLocation]]";

pub const LOADERS: [LoaderFunctions; 4] = [
    // CommonJS: called for each file with a source map.
    LoaderFunctions {
        from: "process.getBuiltinModule('module').findSourceMap",
        path: &[SCOPES, "0"],
        names: &["maybeCacheSourceMap"],
        loads: Some(Loads::File),
    },
    // ES modules: called once for a module and all that it imports.
    LoaderFunctions {
        from: "process.getBuiltinModule('module').register",
        path: &[SCOPES, "0", "ModuleWrap", "prototype"],
        names: &["evaluate", "evaluateSync"],
        loads: None,
    },
    LoaderFunctions {
        from: "process.getBuiltinModule('vm').compileFunction",
        path: &[],
        names: &[FUNCTION_LOCATION],
        loads: Some(Loads::Text),
    },
    LoaderFunctions {
        from: "process.getBuiltinModule('vm').Script",
        path: &[],
        names: &[FUNCTION_LOCATION],
        loads: Some(Loads::Text),
    },
];
