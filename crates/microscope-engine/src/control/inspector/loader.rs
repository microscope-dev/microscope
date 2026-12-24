//! Breakpoints in Node's own loader. V8 pauses there after it reports a script that breakpoints may
//! be in and before the script runs, so they are set in time for its first line.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::Controller;
use super::super::cdp::{CdpError, RequestId, Session};
use super::Placement;
use super::arming::{self, Target};
use crate::RuntimeId;
use crate::target::traits::LiveTraceOps;
use microscope_lang_node::inspector_protocol::{self, LOADERS, LoaderFunctions, Loads, Wanted};

#[derive(Debug, Default)]
pub(super) enum Loader {
    /// V8 is asked for Node's functions. A program that waits for the debugger waits for them too.
    Sought {
        asked: BTreeMap<RequestId, Question>,
        found: Vec<Function>,
        holds_release: bool,
    },

    Found {
        functions: Vec<Function>,
        breakpoints: Option<Box<Breakpoints>>,
    },

    /// This Node lacks one of the functions. The sentinel pauses in every script instead.
    #[default]
    Missing,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Question {
    functions: &'static LoaderFunctions,
    step: Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The object that this many properties lead to.
    Object(usize),

    Names,

    /// Where the function returns.
    Returns(Loads),
}

#[derive(Debug)]
pub(super) struct Function {
    place: Place,
    loads: Loads,
}

#[derive(Debug)]
enum Place {
    Call(Arc<str>),
    /// One of V8's break locations.
    Return(Value),
}

#[derive(Debug)]
pub(super) struct Breakpoints {
    wanted: Wanted,

    functions: Vec<(Loads, Placement)>,

    /// Set while V8 compiles a module.
    compiled: Option<Placement>,

    /// V8's own pause, for the scripts it reports only as they start to run. It is slow to set in
    /// each script, so it waits for the first of them.
    instrumentation: Option<Placement>,

    /// Whether V8 reported a script with a source map since it last paused in the loader.
    reported: bool,
}

/// Where the search for the functions ended.
pub(super) struct Settled {
    holds_release: bool,
}

impl Loader {
    pub(super) fn seek(target: &Target<'_>) -> Self {
        let asked = LOADERS
            .iter()
            .map(|functions| {
                let request = target.send(
                    inspector_protocol::EVALUATE,
                    json!({ "expression": functions.from, "silent": true }),
                )?;
                let step = Step::Object(0);
                Ok((request, Question { functions, step }))
            })
            .collect::<std::result::Result<_, Arc<str>>>();
        asked.map_or(Self::Missing, |asked| Self::Sought {
            asked,
            found: Vec::new(),
            holds_release: false,
        })
    }

    pub(super) fn awaits(&self, id: RequestId) -> bool {
        matches!(self, Self::Sought { asked, .. } if asked.contains_key(&id))
    }

    /// Whether the program is to be released only once the functions are found.
    pub(super) const fn holds_release(&mut self) -> bool {
        if let Self::Sought { holds_release, .. } = self {
            *holds_release = true;
            return true;
        }
        false
    }

    fn answer(
        &mut self,
        target: &Target<'_>,
        id: RequestId,
        result: std::result::Result<Value, CdpError>,
    ) -> Option<Settled> {
        let Self::Sought {
            asked,
            found,
            holds_release,
        } = self
        else {
            return None;
        };
        let question = asked.remove(&id)?;
        let settled = Settled {
            holds_release: *holds_release,
        };

        let answer = result
            .ok()
            .and_then(|result| question.answer(target, &result));
        let Some((next, functions)) = answer else {
            record!("this Node has no {question:?}");
            *self = Self::Missing;
            return Some(settled);
        };
        asked.extend(next);
        found.extend(functions);
        if !asked.is_empty() {
            return None;
        }
        *self = Self::Found {
            functions: std::mem::take(found),
            breakpoints: None,
        };
        Some(settled)
    }

    pub(super) fn sync(
        &mut self,
        target: &Target<'_>,
        withdrawn: &mut BTreeSet<RequestId>,
        wanted: Option<Wanted>,
    ) {
        let Self::Found {
            functions,
            breakpoints,
        } = self
        else {
            return;
        };
        if breakpoints.as_ref().map(|set| &set.wanted) == wanted.as_ref() {
            return;
        }
        let mut instrumentation = None;
        if let Some(old) = breakpoints.take() {
            let same = (wanted.as_ref())
                .is_some_and(|wanted| wanted.text.is_some() == old.wanted.text.is_some());
            let functions = old.functions.into_iter().map(|(_, placement)| placement);
            let mut gone = functions.chain(old.compiled).collect::<Vec<_>>();
            if same {
                instrumentation = old.instrumentation;
            } else {
                gone.extend(old.instrumentation);
            }
            for placement in gone {
                target.withdraw(placement, withdrawn);
            }
        }
        *breakpoints = wanted.map(|wanted| {
            let functions = functions.iter().filter_map(|function| {
                let condition = function.loads.condition(&wanted)?;
                Some((function.loads, function.place.set(target, &condition)))
            });
            Box::new(Breakpoints {
                functions: functions.collect(),
                wanted,
                compiled: None,
                instrumentation,
                reported: false,
            })
        });
    }

    pub(super) fn placements(&mut self) -> impl Iterator<Item = &mut Placement> {
        let breakpoints = match self {
            Self::Found { breakpoints, .. } => breakpoints.as_mut(),
            Self::Sought { .. } | Self::Missing => None,
        };
        breakpoints.into_iter().flat_map(|set| {
            let functions = set.functions.iter_mut().map(|(_, placement)| placement);
            (functions.chain(&mut set.compiled)).chain(&mut set.instrumentation)
        })
    }

    /// Notes that V8 reported a script with a source map.
    pub(super) fn script_reported(&mut self, url: &str) {
        if let Self::Found {
            breakpoints: Some(set),
            ..
        } = self
        {
            let left_out = set.wanted.text.is_none()
                && set.wanted.mapped == Some(false)
                && url.contains("/node_modules/");
            set.reported |= url.starts_with("file:") && !left_out;
        }
    }

    /// Takes the loader's breakpoints out of `hits`, and says whether there were any.
    fn paused(
        &mut self,
        target: &Target<'_>,
        withdrawn: &mut BTreeSet<RequestId>,
        hits: &mut Vec<Arc<str>>,
    ) -> bool {
        let Self::Found {
            functions,
            breakpoints: Some(set),
        } = self
        else {
            return false;
        };
        let mut hit = |placement: &Placement| {
            let before = hits.len();
            hits.retain(|hit| placement.id.as_ref() != Some(hit));
            hits.len() < before
        };
        let mut loads = Vec::new();
        if let Some(placement) = set.compiled.take_if(|placement| hit(placement)) {
            target.withdraw(placement, withdrawn);
            loads.push(Loads::Compiled);
        }
        let paused = (set.functions.iter()).filter(|(_, placement)| hit(placement));
        loads.extend(paused.map(|&(what, _)| what));
        if loads.is_empty() {
            return false;
        }

        if loads.contains(&Loads::Module) && set.compiled.is_none() {
            set.compiled = (functions.iter())
                .find(|function| function.loads == Loads::Compiled)
                .map(|function| function.place.set(target, ""));
        }
        let reported = std::mem::take(&mut set.reported);
        let late = |what: &Loads| match what {
            Loads::Script | Loads::Generated => true,
            Loads::Mapped => !reported,
            Loads::Module | Loads::Compiled | Loads::Graph | Loads::Text => false,
        };
        if loads.iter().any(late) {
            set.expect_late_scripts(target);
        }
        true
    }

    /// Has V8 pause in each script from now on, for those that Node's loader does not load.
    pub(super) fn expect_late_scripts(&mut self, target: &Target<'_>) {
        if let Self::Found {
            breakpoints: Some(set),
            ..
        } = self
        {
            set.expect_late_scripts(target);
        }
    }
}

impl Breakpoints {
    fn expect_late_scripts(&mut self, target: &Target<'_>) {
        if self.instrumentation.is_some() {
            return;
        }
        let scripts = match self.wanted.text {
            Some(_) => inspector_protocol::SCRIPT_RUNS,
            None => inspector_protocol::MAPPED_SCRIPT_RUNS,
        };
        self.instrumentation = Some(target.place(
            inspector_protocol::SET_INSTRUMENTATION,
            json!({ "instrumentation": scripts }),
        ));
    }
}

type Answer = (Vec<(RequestId, Question)>, Vec<Function>);

impl Question {
    /// Asks what the answer leads to, and names the functions it has. `None` if it lacks one.
    fn answer(self, target: &Target<'_>, result: &Value) -> Option<Answer> {
        let ask = |method, params, step| {
            let request = target.send(method, params).ok()?;
            Some((request, Self { step, ..self }))
        };
        let (path, names) = (self.functions.path, self.functions.names);
        let object = match self.step {
            Step::Object(0) => result.get("result")?,
            Step::Object(followed) => property(result, path.get(followed.checked_sub(1)?)?)?,
            Step::Names => {
                let mut answer = Answer::default();
                for &(name, loads) in names {
                    let value = property(result, name)?;
                    if let Some(id) = value["objectId"].as_str() {
                        let place = Place::Call(id.into());
                        answer.1.push(Function { place, loads });
                    } else {
                        answer.0.push(ask(
                            inspector_protocol::POSSIBLE_BREAKPOINTS,
                            json!({ "start": value.get("value")?, "restrictToFunction": true }),
                            Step::Returns(loads),
                        )?);
                    }
                }
                return Some(answer);
            }
            Step::Returns(loads) => {
                let returns = result["locations"]
                    .as_array()?
                    .iter()
                    .filter(|location| location["type"] == "return")
                    .map(|location| Function {
                        place: Place::Return(location.clone()),
                        loads,
                    })
                    .collect::<Vec<_>>();
                return (!returns.is_empty()).then_some((Vec::new(), returns));
            }
        };

        let step = match self.step {
            Step::Object(followed) if followed < path.len() => Step::Object(followed + 1),
            _ => Step::Names,
        };
        let question = ask(
            inspector_protocol::GET_PROPERTIES,
            json!({ "objectId": object["objectId"].as_str()?, "ownProperties": true }),
            step,
        )?;
        Some((vec![question], Vec::new()))
    }
}

fn property<'a>(result: &'a Value, name: &str) -> Option<&'a Value> {
    ["result", "internalProperties"]
        .iter()
        .filter_map(|list| result[list].as_array())
        .flatten()
        .find(|property| property["name"] == name)?
        .get("value")
}

impl Place {
    fn set(&self, target: &Target<'_>, condition: &str) -> Placement {
        match self {
            Self::Call(function) => target.place(
                inspector_protocol::SET_BREAKPOINT_ON_CALL,
                json!({ "objectId": **function, "condition": condition }),
            ),
            Self::Return(location) => target.breakpoint_at(location, condition),
        }
    }
}

/// Takes V8's answer about Node's functions. Once all of them are known, sets the breakpoints and
/// lets a program go that waited for them.
pub(super) fn answered<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    id: RequestId,
    result: std::result::Result<Value, CdpError>,
) {
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return;
    };
    let session = inspectors
        .records
        .get(&runtime)
        .and_then(|inspector| {
            let mut isolates = inspector.status.isolates().iter();
            isolates.find(|(_, isolate)| isolate.loader.awaits(id))
        })
        .map(|(session, _)| session.clone());
    let Some(session) = session else { return };
    let Some((target, isolate)) = inspectors.isolate(runtime, &session) else {
        return;
    };
    let Some(settled) = isolate.loader.answer(&target, id, result) else {
        return;
    };

    arming::sync_inspector(ctrl, runtime);
    if settled.holds_release {
        super::release_isolate(ctrl, runtime, &session);
    }
}

/// Whether V8 paused in Node's loader. Its breakpoints are taken out of `hits`.
pub(super) fn paused<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    hits: &mut Vec<Arc<str>>,
) -> bool {
    ctrl.session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.isolate(runtime, session))
        .is_some_and(|(target, isolate)| {
            (isolate.loader).paused(&target, &mut isolate.withdrawn, hits)
        })
}
