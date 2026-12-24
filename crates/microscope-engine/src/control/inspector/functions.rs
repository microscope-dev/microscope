//! Breakpoints in JavaScript functions by name. A script's text tells where a function of that name
//! may begin, and V8 tells whether one does.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::Controller;
use super::super::cdp::{CdpError, RequestId, Session};
use super::arming::{self, Target};
use super::protocol::{location, position};
use crate::debug_info::js_source_map::{Column, Line, Position};
use crate::runtime_model::ManagedArm;
use crate::target::traits::LiveTraceOps;
use crate::{ManagedPlace, Result, RuntimeId};
use microscope_lang_node::{functions, inspector_protocol};

#[derive(Debug, Default)]
pub(super) struct Search {
    /// Scripts that V8 reported since the last search.
    unread: BTreeSet<Arc<str>>,

    asked: BTreeMap<RequestId, Question>,

    /// Whether a script that has one of the names may hand it to `eval`, as webpack's do.
    evals: bool,

    /// How the program is to go on once the breakpoints are set.
    resume: Option<&'static str>,
}

#[derive(Debug)]
enum Question {
    /// Does a name occur in the script?
    Names(Arc<str>),

    Text(Arc<str>),

    /// Where can V8 pause in the function?
    Inside(Function),

    /// Can it also pause at this first place in the code around the function? Then the two are the
    /// same code, and the name is only in a comment or a string.
    Around(Function, Position),
}

#[derive(Debug)]
struct Function {
    name: Arc<str>,
    script: Arc<str>,
    inside: Position,
    before: Option<Position>,
    end: Option<Position>,
}

fn names<'a>(desired: impl Iterator<Item = &'a ManagedArm>) -> BTreeSet<&'a Arc<str>> {
    desired
        .filter_map(|arm| match &arm.place {
            ManagedPlace::Function { name } => Some(name),
            ManagedPlace::Line { .. } => None,
        })
        .collect()
}

/// A regular expression for the scripts that may hold a function breakpoint. `None` if there are
/// no such breakpoints.
pub(super) fn pattern<'a>(desired: impl Iterator<Item = &'a ManagedArm>) -> Option<String> {
    let names = names(desired);
    (!names.is_empty()).then(|| functions::pattern(names.into_iter().map(|name| &**name)))
}

/// Looks for the functions in the scripts that no search has read.
pub(super) fn search<'a>(
    target: &Target<'_>,
    search: &mut Search,
    desired: impl Iterator<Item = &'a ManagedArm>,
) {
    if search.unread.is_empty() || search.is_under_way() {
        return;
    }
    let unread = std::mem::take(&mut search.unread);
    let Some(pattern) = pattern(desired) else {
        return;
    };
    for script in unread {
        let params = json!({
            "scriptId": &*script,
            "query": &pattern,
            "caseSensitive": true,
            "isRegex": true,
        });
        let question = Question::Names(script);
        search.ask(target, inspector_protocol::SEARCH_SCRIPT, params, question);
    }
}

impl Search {
    pub(super) fn is_under_way(&self) -> bool {
        !self.asked.is_empty()
    }

    pub(super) fn awaits(&self, id: RequestId) -> bool {
        self.asked.contains_key(&id)
    }

    pub(super) fn script_reported(&mut self, id: &str, url: &str) {
        if !url.starts_with("node:") {
            self.unread.insert(id.into());
        }
    }

    /// Reads every script again, for the sake of a new breakpoint.
    pub(super) fn begin_again(&mut self, scripts: &BTreeMap<Arc<str>, Arc<str>>) {
        for (id, url) in scripts {
            self.script_reported(id, url);
        }
    }

    /// Lets the program go on, though not before the breakpoints are set.
    pub(super) fn resume(&mut self, target: &Target<'_>, command: &'static str) -> bool {
        if self.is_under_way() {
            self.resume = Some(command);
            return true;
        }
        target.send(command, json!({})).is_ok()
    }

    fn ask(&mut self, target: &Target<'_>, method: &str, params: Value, question: Question) {
        if let Ok(request) = target.send(method, params) {
            self.asked.insert(request, question);
        }
    }

    /// Asks for the places in a function where V8 can pause.
    fn ask_places(
        &mut self,
        target: &Target<'_>,
        script: &str,
        (start, end): (Position, Option<Position>),
        question: Question,
    ) {
        let mut params = json!({ "start": location(script, start), "restrictToFunction": true });
        if let (Some(end), Some(params)) = (end, params.as_object_mut()) {
            params.insert("end".to_owned(), location(script, end));
        }
        self.ask(
            target,
            inspector_protocol::POSSIBLE_BREAKPOINTS,
            params,
            question,
        );
    }

    /// Takes an answer of V8's. Returns a function once it is known, and its first place.
    fn answer(
        &mut self,
        target: &Target<'_>,
        names: &BTreeSet<&Arc<str>>,
        (question, answer): (Question, &Value),
    ) -> Option<(Function, Position)> {
        let mut places = (answer["locations"].as_array().into_iter().flatten()).map(position);
        match question {
            Question::Names(script) => {
                if answer["result"].as_array().is_some_and(|it| !it.is_empty()) {
                    let params = json!({ "scriptId": &*script });
                    let question = Question::Text(script);
                    self.ask(target, inspector_protocol::SCRIPT_SOURCE, params, question);
                }
                None
            }
            Question::Text(script) => {
                let source = answer["scriptSource"].as_str()?;
                self.evals |= source.contains("eval(");
                let text = Text::new(source);
                for function in text.functions(&script, names) {
                    let range = (function.inside, function.end);
                    self.ask_places(target, &script, range, Question::Inside(function));
                }
                None
            }
            Question::Inside(function) => {
                let first = places.next()??;
                let Some(before) = function.before else {
                    return Some((function, first));
                };
                let next = Column::from_zero_based(first.column.zero_based() + 1);
                let range = (before, Some(Position::new(first.line, next)));
                let script = Arc::clone(&function.script);
                self.ask_places(target, &script, range, Question::Around(function, first));
                None
            }
            Question::Around(function, first) => {
                (!places.any(|place| place == Some(first))).then_some((function, first))
            }
        }
    }
}

/// Looks for functions in the scripts V8 reported since it last paused. Returns whether it is yet
/// to answer.
pub(super) fn search_scripts<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
) -> bool {
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return false;
    };
    let Some(inspector) = inspectors.records.get_mut(&runtime) else {
        return false;
    };
    let Some((link, isolate)) = inspector.status.connected_isolate(session) else {
        return false;
    };
    let target = Target {
        connection: &link.connection,
        session,
        maps: &inspectors.maps,
    };
    search(&target, &mut isolate.search, inspector.desired.iter());
    isolate.search.is_under_way()
}

/// Takes V8's answer to a search. Once the last breakpoint is set, the program goes on.
pub(super) fn answered<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    id: RequestId,
    result: std::result::Result<Value, CdpError>,
) -> Result<()> {
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return Ok(());
    };
    let Some(inspector) = inspectors.records.get_mut(&runtime) else {
        return Ok(());
    };
    let Some((link, isolates)) = inspector.status.connected_mut() else {
        return Ok(());
    };
    let asked = isolates.iter_mut().find_map(|(session, isolate)| {
        let question = isolate.search.asked.remove(&id)?;
        Some((session, isolate, question))
    });
    let Some((session, isolate, question)) = asked else {
        return Ok(());
    };
    let target = Target {
        connection: &link.connection,
        session,
        maps: &inspectors.maps,
    };

    let desired = &inspector.desired;
    let function = match result {
        Ok(answer) => (isolate.search).answer(&target, &names(desired.iter()), (question, &answer)),
        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        Err(error) => {
            record!("the search has no answer to {question:?}: {error}");
            None
        }
    };
    if std::mem::take(&mut isolate.search.evals) {
        isolate.loader.expect_late_scripts(&target);
    }
    let placed = function.is_some();
    if let Some((function, first)) = function {
        for arm in desired {
            if matches!(&arm.place, ManagedPlace::Function { name } if *name == function.name)
                && let Some(site) = isolate.sites.get_mut(&arm.number)
            {
                arming::place_at(&target, site, &function.script, first);
            }
        }
    }

    search(&target, &mut isolate.search, desired.iter());
    if !isolate.search.is_under_way()
        && let Some(command) = isolate.search.resume.take()
    {
        let _ = target.send(command, json!({}));
    }
    let deferred = isolate.ready_deferred();
    let session = session.clone();
    if placed {
        super::super::breakpoints::publish_breakpoints_changed(ctrl);
    }
    deferred.map_or(Ok(()), |pause| {
        super::pauses::inspector_paused(ctrl, runtime, &session, &pause)
    })
}

struct Text {
    units: Vec<u16>,

    /// Where each line starts.
    lines: Vec<u32>,
}

impl Text {
    fn new(source: &str) -> Self {
        let units = source.encode_utf16().collect::<Vec<_>>();
        let mut lines = vec![0];
        for (index, &unit) in units.iter().enumerate() {
            let ends = match unit {
                0x0A | 0x2028 | 0x2029 => true,
                0x0D => units.get(index + 1) != Some(&0x0A),
                _ => false,
            };
            if ends && let Ok(next) = u32::try_from(index + 1) {
                lines.push(next);
            }
        }
        Self { units, lines }
    }

    fn position(&self, offset: usize) -> Option<Position> {
        if offset > self.units.len() {
            return None;
        }
        let offset = u32::try_from(offset).ok()?;
        let line = self.lines.partition_point(|&start| start <= offset) - 1;
        let start = *self.lines.get(line)?;
        Some(Position::new(
            Line::from_zero_based(u32::try_from(line).ok()?),
            Column::from_zero_based(offset - start),
        ))
    }

    /// The functions that may have these names.
    fn functions(&self, script: &Arc<str>, names: &BTreeSet<&Arc<str>>) -> Vec<Function> {
        let mut found = Vec::new();
        for name in names {
            for candidate in functions::candidates(&self.units, name) {
                let Some(inside) = self.position(candidate.inside) else {
                    continue;
                };
                found.push(Function {
                    name: Arc::clone(name),
                    script: Arc::clone(script),
                    inside,
                    before: candidate.before.and_then(|before| self.position(before)),
                    end: self.position(candidate.end + 1),
                });
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_end_where_v8_ends_them_and_columns_count_utf16() {
        let text = Text::new("a\r\nb\rc\u{2028}d\u{1F600}e");
        let at = |offset| {
            let position = text.position(offset).expect("a position");
            (position.line.zero_based(), position.column.zero_based())
        };
        assert_eq!(at(0), (0, 0));
        assert_eq!(at(2), (0, 2), "the LF of a CRLF is on its line");
        assert_eq!(at(3), (1, 0));
        assert_eq!(at(5), (2, 0), "a lone CR ends a line");
        assert_eq!(at(7), (3, 0), "so does U+2028");
        assert_eq!(at(10), (3, 3), "the astral character is two units");
        assert!(text.position(12).is_none());
    }
}
