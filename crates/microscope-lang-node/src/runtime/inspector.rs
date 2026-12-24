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

pub const SEARCH_SCRIPT: &str = "Debugger.searchInContent";

pub const RESOLVED: &str = "Debugger.breakpointResolved";

pub const PAUSED: &str = "Debugger.paused";

/// The random number that names an isolate, which begins the ids of its call frames.
#[must_use]
pub fn isolate_id(call_frame: &str) -> Option<i64> {
    call_frame.split_once('.')?.0.parse().ok()
}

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

/// V8 pauses before each script that runs as a whole. That leaves out `CommonJS` modules, which
/// Node compiles as functions.
pub const SCRIPT_RUNS: &str = "beforeScriptExecution";

/// The same, for the scripts with source maps only.
pub const MAPPED_SCRIPT_RUNS: &str = "beforeScriptWithSourceMapExecution";

/// The reason of the pauses [`SET_INSTRUMENTATION`] asks for.
pub const INSTRUMENTATION: &str = "instrumentation";

/// The scripts that V8 is to pause for before they run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// Those with source maps, if any, and whether also the ones in `node_modules`.
    pub mapped: Option<bool>,

    /// Those with a text that this regular expression matches.
    pub text: Option<String>,
}

/// Functions of Node's that run as it loads a script and before the script runs.
#[derive(Debug)]
pub struct LoaderFunctions {
    /// Evaluates to a public object, from which the functions can be reached.
    pub from: &'static str,

    /// The property to follow from each object to the next.
    pub path: &'static [&'static str],

    /// The last object's properties that are the functions, or the places in them.
    pub names: &'static [(&'static str, Loads)],
}

/// What a call of a function loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loads {
    /// The text in its first argument, a `CommonJS` module that V8 is about to compile.
    Module,

    /// The module that V8 compiled last.
    Compiled,

    /// The compiled file with the name in its first argument, and a source map.
    Mapped,

    /// ES modules, which are all compiled.
    Graph,

    /// The text in its first argument, now compiled.
    Text,

    /// The text in its first argument, which V8 reports only as it runs.
    Script,

    /// The text in its last argument, likewise.
    Generated,
}

impl Loads {
    /// Keeps V8 from pausing for the scripts that cannot hold a breakpoint. `None` if none can.
    #[must_use]
    pub fn condition(self, wanted: &Wanted) -> Option<String> {
        let text = match self {
            Self::Graph => return Some(String::new()),
            Self::Compiled => return None,
            Self::Mapped => {
                // V8 reports an ES module, the third argument, only as Node evaluates it.
                let mapped = "!arguments[2]?.sourceMapURL";
                return Some(if wanted.mapped? {
                    mapped.into()
                } else {
                    format!("{mapped} && !arguments[0].includes('/node_modules/')")
                });
            }
            Self::Module | Self::Text | Self::Script => "arguments[0]",
            Self::Generated => "String(arguments[arguments.length - 1])",
        };

        // The loader has a breakpoint of its own for modules with source maps.
        let mapped = (wanted.mapped.is_some() && self != Self::Module)
            .then(|| format!("{text}.includes('sourceMappingURL=')"));
        let named = (wanted.text.as_deref()).map(|names| {
            format!(
                "new RegExp({}).test({text})",
                serde_json::Value::from(names)
            )
        });
        match (mapped, named) {
            (Some(mapped), Some(named)) => Some(format!("{mapped} || {named}")),
            (mapped, named) => mapped.or(named),
        }
    }
}

/// The names of the variables a function closes over, and of the place it begins, among the
/// properties V8 gives it.
const SCOPES: &str = "[[Scopes]]";
pub const FUNCTION_LOCATION: &str = "[[FunctionLocation]]";

pub const LOADERS: [LoaderFunctions; 7] = [
    LoaderFunctions {
        from: "process.getBuiltinModule('module').createRequire",
        path: &[SCOPES, "0"],
        names: &[("compileFunctionForCJSLoader", Loads::Module)],
    },
    // What Node calls next with the name of a module that it compiled.
    LoaderFunctions {
        from: "process.getBuiltinModule('path')",
        path: &[],
        names: &[("dirname", Loads::Compiled)],
    },
    LoaderFunctions {
        from: "process.getBuiltinModule('module').findSourceMap",
        path: &[SCOPES, "0"],
        names: &[("maybeCacheSourceMap", Loads::Mapped)],
    },
    // Called once for a module and all that it imports.
    LoaderFunctions {
        from: "process.getBuiltinModule('module').register",
        path: &[SCOPES, "0", "ModuleWrap", "prototype"],
        names: &[("evaluate", Loads::Graph), ("evaluateSync", Loads::Graph)],
    },
    LoaderFunctions {
        from: "process.getBuiltinModule('vm').compileFunction",
        path: &[],
        names: &[(FUNCTION_LOCATION, Loads::Text)],
    },
    // `vm.Script` extends the class that Node also compiles `node -e` with.
    LoaderFunctions {
        from: "Object.getPrototypeOf(process.getBuiltinModule('vm').Script.prototype)",
        path: &[],
        names: &[("constructor", Loads::Script)],
    },
    LoaderFunctions {
        from: "({ Function, AsyncFunction: (async () => {}).constructor })",
        path: &[],
        names: &[
            ("Function", Loads::Generated),
            ("AsyncFunction", Loads::Generated),
        ],
    },
];
