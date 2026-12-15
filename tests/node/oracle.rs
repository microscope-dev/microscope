use std::collections::BTreeMap;
use std::process::{Command as Process, Stdio};

use microscope::{SourceLanguage, StepKind, VariableKind, VariableState};

use crate::support::{Scenario, ScratchDir, node};

#[derive(Debug, Clone, Copy)]
pub struct Planted<'a> {
    pub line: u64,
    pub condition: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Into,
    Over,
    Out,
}

impl Command {
    const fn method(self) -> &'static str {
        match self {
            Self::Into => "Debugger.stepInto",
            Self::Over => "Debugger.stepOver",
            Self::Out => "Debugger.stepOut",
        }
    }

    pub const fn kind(self) -> StepKind {
        match self {
            Self::Into => StepKind::IntoSource,
            Self::Over => StepKind::OverSource,
            Self::Out => StepKind::Out,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pause {
    pub function: String,
    pub line: u32,
    pub column: u32,

    pub uncaught: Option<bool>,

    pub stack: Vec<Frame>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Frame {
    pub function: String,
    pub line: u32,
    pub column: u32,

    pub own: bool,

    pub locals: BTreeMap<String, Option<String>>,

    #[serde(default)]
    pub missing: BTreeMap<String, String>,
}

const UNINITIALIZED: [&str; 2] = [
    "the variable is not initialized yet",
    "the variable is unbound: not yet assigned, or deleted",
];

const UNKEPT_THIS: &str = "V8 did not keep `this` because the arrow function does not use it";

impl std::fmt::Display for Pause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {}:{}", self.function, self.line, self.column)?;
        match self.uncaught {
            Some(true) => write!(formatter, " uncaught"),
            Some(false) => write!(formatter, " caught"),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Skipping<'a> {
    pub directories: &'a [&'a str],

    pub enter: bool,
}

pub struct BatchCase<'a> {
    pub line: u64,
    pub commands: &'a [Command],
    pub skipping: Skipping<'a>,
}

const BATCH_ORACLE: &str = r"'use strict';
const { spawn } = require('child_process');
const { inspect } = require('util');
const path = require('path');

const [plan, script] = process.argv.slice(2);
const cases = JSON.parse(plan);
const child = spawn(process.execPath, ['--inspect-brk=127.0.0.1:0', script], {
  stdio: ['ignore', 'inherit', 'pipe'],
});

let errors = '';
child.stderr.setEncoding('utf8');
child.stderr.on('data', (chunk) => {
  errors += chunk;
  const found = errors.match(/ws:\/\/\S+/);
  if (found && !socket) connect(found[0]);
});

let socket;
let next = 1;
const answers = new Map();
const scripts = new Map();
const send = (method, params = {}) =>
  new Promise((resolve) => {
    const id = next++;
    answers.set(id, resolve);
    socket.send(JSON.stringify({ id, method, params }));
  });

const pattern = `${path.basename(script).replace(/[.]/g, '\\.')}$`;
let started = false;
let caseIndex = 0;
let currentBpId = null;
let remaining = [];
let skip = [];
let enter = false;

async function armCase() {
  const current = cases[caseIndex];
  const { breakpointId } = await send('Debugger.setBreakpointByUrl', {
    urlRegex: pattern,
    lineNumber: current.line - 1,
    condition: '',
  });
  currentBpId = breakpointId;
  remaining = [...current.commands];
  skip = current.skip;
  enter = current.enter;
}

function connect(url) {
  socket = new WebSocket(url);
  socket.onmessage = ({ data }) => {
    const message = JSON.parse(data);
    if (message.id) {
      answers.get(message.id)?.(message.result ?? message.error);
      answers.delete(message.id);
    } else if (message.method === 'Debugger.scriptParsed') {
      scripts.set(message.params.scriptId, message.params.url);
    } else if (message.method === 'Debugger.paused') {
      paused(message.params);
    } else if (message.method === 'NodeRuntime.waitingForDisconnect') {
      socket.close();
    }
  };
  socket.onopen = async () => {
    await send('NodeRuntime.notifyWhenWaitingForDisconnect', { enabled: true });
    await send('Debugger.enable');
    await send('Debugger.setPauseOnExceptions', { state: 'none' });
    if (cases.length > 0) await armCase();
    await send('Runtime.runIfWaitingForDebugger');
  };
}

function primitive(object) {
  switch (object.type) {
    case 'undefined':
      return 'undefined';
    case 'number':
    case 'bigint':
    case 'symbol':
      return object.description;
    case 'boolean':
    case 'string':
      return inspect(object.value);
    case 'object':
      return object.subtype === 'null' ? 'null' : undefined;
    default:
      return undefined;
  }
}

async function stack(callFrames) {
  const frames = [];
  for (const frame of callFrames) {
    const url = scripts.get(frame.location.scriptId) ?? '';
    const locals = {};
    const own = url !== '' && !url.startsWith('node:');
    if (own) {
      locals.this = primitive(frame.this) ?? null;
      for (const scope of frame.scopeChain) {
        if (scope.type !== 'local' && scope.type !== 'block') continue;
        const { result } = await send('Runtime.getProperties', {
          objectId: scope.object.objectId,
          ownProperties: true,
        });
        for (const { name, value } of result ?? []) {
          if (value && !(name in locals)) locals[name] = primitive(value) ?? null;
        }
      }
    }
    frames.push({
      function: frame.functionName || '-',
      line: frame.location.lineNumber + 1,
      column: frame.location.columnNumber + 1,
      own,
      locals,
    });
  }
  return frames;
}

async function paused({ reason, callFrames }) {
  if (!started) {
    started = true;
    send('Debugger.resume');
    return;
  }
  const [top] = callFrames;
  const url = scripts.get(top.location.scriptId) ?? '';
  const skipped = (url.startsWith('node:') && !enter) || skip.some((part) => url.includes(part));
  if (reason === 'step' && skipped) {
    send('Debugger.stepInto');
    return;
  }
  if (reason === 'other' && skipped) {
    send('Debugger.resume');
    return;
  }
  const { lineNumber, columnNumber } = top.location;
  console.log(`PAUSE ${caseIndex} ${top.functionName || '-'} ${lineNumber + 1} ${columnNumber + 1}`);
  console.log(`STACK ${JSON.stringify(await stack(callFrames))}`);
  if (remaining.length > 0) {
    send(remaining.shift());
  } else {
    if (currentBpId !== null) {
      await send('Debugger.removeBreakpoint', { breakpointId: currentBpId });
      currentBpId = null;
    }
    caseIndex += 1;
    if (caseIndex < cases.length) {
      await armCase();
    }
    send('Debugger.resume');
  }
}
";

pub fn pauses_batched(
    entry: &str,
    script: &std::path::Path,
    cases: &[BatchCase<'_>],
) -> Vec<Vec<Pause>> {
    let scratch = ScratchDir::new("node-batch-oracle");
    let driver = scratch.path().join("batch_oracle.js");
    std::fs::write(&driver, BATCH_ORACLE).expect("write batch oracle");
    let plan: Vec<_> = cases
        .iter()
        .map(|case| {
            serde_json::json!({
                "line": case.line,
                "commands": case.commands.iter().map(|command| command.method()).collect::<Vec<_>>(),
                "skip": case.skipping.directories,
                "enter": case.skipping.enter,
            })
        })
        .collect();
    let output = Process::new(node::node(entry))
        .arg(&driver)
        .arg(serde_json::Value::Array(plan).to_string())
        .arg(script)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .expect("run the batched CDP oracle");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "node {entry} batch_oracle.js {}: {text}",
        script.display()
    );
    let mut grouped = vec![Vec::new(); cases.len()];
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some(line) = line.strip_prefix("PAUSE ") else {
            continue;
        };
        let fields: Vec<_> = line.split(' ').collect();
        let [index, function, line, column] = fields[..] else {
            panic!("a malformed batched pause: {line}");
        };
        let index: usize = index.parse().expect("a case index");
        let stack = lines
            .next()
            .and_then(|line| line.strip_prefix("STACK "))
            .unwrap_or_else(|| panic!("a pause with no stack: {text}"));
        grouped[index].push(Pause {
            function: function.to_owned(),
            line: line.parse().expect("a line"),
            column: column.parse().expect("a column"),
            uncaught: None,
            stack: serde_json::from_str(stack).expect("a stack"),
        });
    }
    for (index, pauses) in grouped.iter().enumerate() {
        assert_eq!(
            pauses.len(),
            cases[index].commands.len() + 1,
            "node {entry}: case {index} pauses: {text}"
        );
    }
    grouped
}

pub fn pauses(
    entry: &str,
    fixture: &str,
    breakpoints: &[Planted<'_>],
    (commands, skipping): (&[Command], Skipping<'_>),
    exceptions: &str,
) -> Vec<Pause> {
    let plan = serde_json::json!({
        "breakpoints": breakpoints
            .iter()
            .map(|planted| serde_json::json!({
                "line": planted.line,
                "condition": planted.condition.unwrap_or_default(),
            }))
            .collect::<Vec<_>>(),
        "commands": commands.iter().map(|command| command.method()).collect::<Vec<_>>(),
        "exceptions": exceptions,
        "skip": skipping.directories,
        "enter": skipping.enter,
    });
    let output = Process::new(node::node(entry))
        .arg(node::fixture("cdp_oracle.js"))
        .arg(plan.to_string())
        .arg(node::fixture(fixture))
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .expect("run the CDP oracle");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "node {entry} cdp_oracle.js {fixture}: {text}"
    );
    let mut lines = text.lines();
    let mut found = Vec::new();
    while let Some(line) = lines.next() {
        let Some(line) = line.strip_prefix("PAUSE ") else {
            continue;
        };
        let fields: Vec<_> = line.split(' ').collect();
        let [_reason, function, line, column, ..] = fields[..] else {
            panic!("a malformed pause: {line}");
        };
        let stack = lines
            .next()
            .and_then(|line| line.strip_prefix("STACK "))
            .unwrap_or_else(|| panic!("a pause with no stack: {text}"));
        found.push(Pause {
            function: function.to_owned(),
            line: line.parse().expect("a line"),
            column: column.parse().expect("a column"),
            uncaught: fields.get(4).map(|caught| *caught == "uncaught"),
            stack: serde_json::from_str(stack).expect("a stack"),
        });
    }
    assert!(!found.is_empty(), "node {entry}: V8 never paused: {text}");
    found
}

pub async fn selected(scenario: &Scenario) -> Pause {
    let snapshot = scenario
        .operation("snapshot", scenario.handle().snapshot())
        .await;
    let selected = snapshot.selected_frame.expect("a selected frame");
    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    let at = trace
        .frames
        .iter()
        .position(|frame| frame.id == selected)
        .expect("the selected frame is in the backtrace");
    let frame = &trace.frames[at];
    let recorded = frame
        .recorded
        .as_ref()
        .filter(|recorded| recorded.language == SourceLanguage::JavaScript)
        .unwrap_or_else(|| panic!("the selected frame is not JavaScript: {frame:?}"));
    let place = recorded
        .place
        .as_ref()
        .unwrap_or_else(|| panic!("the selected frame has no place: {frame:?}"));

    let mut stack = Vec::new();
    for frame in &trace.frames[at..] {
        let Some(recorded) = frame.recorded.as_ref().filter(|recorded| {
            matches!(
                recorded.language,
                SourceLanguage::JavaScript | SourceLanguage::TypeScript
            )
        }) else {
            continue;
        };
        let Some(place) = recorded.generated.as_ref().or(recorded.place.as_ref()) else {
            continue;
        };
        let own = !place.path.starts_with("node:");
        let (locals, missing) = if own {
            locals(scenario, frame.id).await
        } else {
            Default::default()
        };
        stack.push(Frame {
            function: name(&recorded.function),
            line: place.line,
            column: place.column,
            own,
            locals,
            missing,
        });
    }
    scenario
        .operation("select", scenario.handle().select_frame(selected))
        .await;

    Pause {
        function: name(&recorded.function),
        line: place.line,
        column: place.column,
        uncaught: None,
        stack,
    }
}

fn name(function: &str) -> String {
    if function.is_empty() {
        "-".to_owned()
    } else {
        function.to_owned()
    }
}

async fn locals(
    scenario: &Scenario,
    frame: microscope::StackFrameId,
) -> (BTreeMap<String, Option<String>>, BTreeMap<String, String>) {
    scenario
        .operation("select", scenario.handle().select_frame(frame))
        .await;
    let variables = scenario
        .operation("variables", scenario.handle().variables())
        .await;
    let (mut read, mut missing) = (BTreeMap::new(), BTreeMap::new());
    for variable in variables
        .variables
        .iter()
        .filter(|variable| matches!(variable.kind, VariableKind::Parameter | VariableKind::Local))
    {
        let name = variable.name.to_string();
        match &variable.state {
            VariableState::Available { presentation, .. } => {
                let text = presentation
                    .as_ref()
                    .map(|presentation| presentation.summary.to_string());
                read.insert(name, text);
            }
            VariableState::Unavailable(reason) => {
                missing.insert(name, reason.to_string());
            }
            other => {
                missing.insert(name, format!("{other:?}"));
            }
        }
    }
    (read, missing)
}

pub fn differences(seen: &[Pause], expected: &[Pause]) -> Vec<String> {
    let mut found = Vec::new();
    if seen.len() != expected.len() {
        found.push(format!(
            "{} pauses, where V8 made {}",
            seen.len(),
            expected.len()
        ));
    }
    for (index, (seen, expected)) in seen.iter().zip(expected).enumerate() {
        if (&seen.function, seen.line, seen.column, seen.uncaught)
            != (
                &expected.function,
                expected.line,
                expected.column,
                expected.uncaught,
            )
        {
            found.push(format!(
                "pause {index}: at {seen}, where V8 is at {expected}"
            ));
        }
        if seen.stack.len() != expected.stack.len() {
            found.push(format!(
                "pause {index}: {} frames, where V8 has {}",
                seen.stack.len(),
                expected.stack.len()
            ));
        }
        for (level, (mine, theirs)) in seen.stack.iter().zip(&expected.stack).enumerate() {
            let place = |frame: &Frame| {
                if frame.own {
                    format!("{} {}:{}", frame.function, frame.line, frame.column)
                } else {
                    format!("{} in Node", frame.function)
                }
            };
            if place(mine) != place(theirs) {
                found.push(format!(
                    "pause {index} frame {level}: {}, where V8 has {}",
                    place(mine),
                    place(theirs)
                ));
            }
            for problem in local_differences(mine, theirs) {
                found.push(format!(
                    "pause {index} frame {level} {}: {problem}",
                    theirs.function
                ));
            }
        }
    }
    found
}

fn local_differences(mine: &Frame, theirs: &Frame) -> Vec<String> {
    let mut found = Vec::new();
    for (name, value) in &theirs.locals {
        match (mine.locals.get(name), mine.missing.get(name)) {
            (Some(text), _) if value.is_some() && text != value => {
                found.push(format!("{name} = {text:?}, where V8 has {value:?}"));
            }
            (Some(_), _) => {}
            (None, Some(reason)) if name == "this" && reason.ends_with(UNKEPT_THIS) => {}
            (None, Some(reason)) => found.push(format!("{name} is unread: {reason}")),
            (None, None) => found.push(format!(
                "{name}, which V8 lists, is absent from {:?} {:?}",
                mine.locals, mine.missing
            )),
        }
    }
    for name in mine.locals.keys().chain(mine.missing.keys()) {
        let extra = name.starts_with("arguments[")
            || mine
                .missing
                .get(name)
                .is_some_and(|reason| UNINITIALIZED.iter().any(|why| reason.ends_with(why)));
        if !theirs.locals.contains_key(name) && !extra {
            found.push(format!(
                "{name}, which V8 does not list, is shown: {:?} {:?}",
                mine.locals.get(name),
                mine.missing.get(name)
            ));
        }
    }
    found
}
