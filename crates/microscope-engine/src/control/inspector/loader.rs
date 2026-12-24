//! Breakpoints in Node's own loader. V8 stops there after it reports a script with a source map
//! and before the script runs, so the breakpoints its map places are set in time for its first line.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::Controller;
use super::super::cdp::{CdpError, RequestId, Session};
use super::Placement;
use super::arming::{self, Target};
use crate::RuntimeId;
use crate::target::traits::LiveTraceOps;
use microscope_lang_node::inspector_protocol::{self, LOADERS, LoaderFunctions, Loads};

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
        breakpoints: Option<Breakpoints>,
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

    Returns,
}

#[derive(Debug)]
pub(super) struct Function {
    place: Place,
    loads: Option<Loads>,
}

#[derive(Debug)]
enum Place {
    Call(Arc<str>),
    /// One of V8's break locations.
    Return(Value),
}

#[derive(Debug)]
pub(super) struct Breakpoints {
    node_modules: bool,

    functions: Vec<(Option<Loads>, Placement)>,

    /// V8's own pause, for the scripts it reports only as they start to run. V8 takes over a
    /// millisecond to set it in each script with a source map, so it waits for the first of them.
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

    /// Sets the breakpoints that line breakpoints need. `lines` says whether one of those is in
    /// `node_modules`, and is `None` if there are none.
    pub(super) fn sync(
        &mut self,
        target: &Target<'_>,
        withdrawn: &mut BTreeSet<RequestId>,
        lines: Option<bool>,
    ) {
        let Self::Found {
            functions,
            breakpoints,
        } = self
        else {
            return;
        };
        if breakpoints.as_ref().map(|set| set.node_modules) == lines {
            return;
        }
        let (old, instrumentation) = (breakpoints.take())
            .map(|old| (old.functions, old.instrumentation))
            .unwrap_or_default();
        for (_, placement) in old {
            target.withdraw(placement, withdrawn);
        }
        let Some(node_modules) = lines else {
            if let Some(placement) = instrumentation {
                target.withdraw(placement, withdrawn);
            }
            return;
        };
        *breakpoints = Some(Breakpoints {
            node_modules,
            functions: functions
                .iter()
                .map(|function| (function.loads, function.set(target, node_modules)))
                .collect(),
            instrumentation,
            reported: false,
        });
    }

    pub(super) fn placements(&mut self) -> impl Iterator<Item = &mut Placement> {
        let breakpoints = match self {
            Self::Found { breakpoints, .. } => breakpoints.as_mut(),
            Self::Sought { .. } | Self::Missing => None,
        };
        breakpoints.into_iter().flat_map(|set| {
            let functions = set.functions.iter_mut().map(|(_, placement)| placement);
            functions.chain(&mut set.instrumentation)
        })
    }

    /// Notes that V8 reported a script with a source map.
    pub(super) fn script_reported(&mut self, url: &str) {
        if let Self::Found {
            breakpoints: Some(set),
            ..
        } = self
        {
            set.reported |=
                url.starts_with("file:") && (set.node_modules || !url.contains("/node_modules/"));
        }
    }

    /// Takes the loader's breakpoints out of `hits`, and says whether there were any.
    fn paused(&mut self, target: &Target<'_>, hits: &mut Vec<Arc<str>>) -> bool {
        let Self::Found {
            breakpoints: Some(set),
            ..
        } = self
        else {
            return false;
        };
        let mut paused = false;
        let mut loads = false;
        for (what, placement) in &set.functions {
            let before = hits.len();
            hits.retain(|hit| placement.id.as_ref() != Some(hit));
            if hits.len() < before {
                paused = true;
                loads |= what.is_some();
            }
        }
        if !paused {
            return false;
        }

        let reported = std::mem::take(&mut set.reported);
        if loads && !reported && set.instrumentation.is_none() {
            set.instrumentation = Some(target.place(
                inspector_protocol::SET_INSTRUMENTATION,
                json!({ "instrumentation": inspector_protocol::MAPPED_SCRIPT_RUNS }),
            ));
        }
        true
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
                for name in names {
                    let value = property(result, name)?;
                    if let Some(id) = value["objectId"].as_str() {
                        answer.1.push(self.found(Place::Call(id.into())));
                    } else {
                        answer.0.push(ask(
                            inspector_protocol::POSSIBLE_BREAKPOINTS,
                            json!({ "start": value.get("value")?, "restrictToFunction": true }),
                            Step::Returns,
                        )?);
                    }
                }
                return Some(answer);
            }
            Step::Returns => {
                let returns = result["locations"]
                    .as_array()?
                    .iter()
                    .filter(|location| location["type"] == "return")
                    .map(|location| self.found(Place::Return(location.clone())))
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

    const fn found(&self, place: Place) -> Function {
        Function {
            place,
            loads: self.functions.loads,
        }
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

impl Function {
    fn set(&self, target: &Target<'_>, node_modules: bool) -> Placement {
        let condition = self.loads.map_or("", |loads| loads.condition(node_modules));
        match &self.place {
            Place::Call(function) => target.place(
                inspector_protocol::SET_BREAKPOINT_ON_CALL,
                json!({ "objectId": **function, "condition": condition }),
            ),
            Place::Return(location) => target.breakpoint_at(location, condition),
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
        .is_some_and(|(target, isolate)| isolate.loader.paused(&target, hits))
}
