//! Walks suspended Rust async coroutine chains, splices driven futures and
//! interpreted frames into physical backtraces, and inspects saved coroutine locals.

use std::sync::Arc;

use crate::model::FrameMetadata;
use crate::runtime_model::Driven;
use crate::runtime_model::futures::{self, AsyncFrameKind, ChainEnd};

use crate::{
    Backtrace, CodeInstanceKind, CodeRole, CoroutineInfo, DrivenFrames, Error, FrameKind,
    ImageAddress, LoadedModule, ModuleImage, RecordMemberLayout, Result, StackFrame, StackFrameId,
    StackSegment, TypeReference, Unfollowed, UnwindTermination, VariableKind, VirtualAddress,
};

use crate::inspect::frames::{Expanded, FrameOrigin, FrameSource};

use crate::control::RuntimeModule;
use crate::inspect::interpreted::{Placed, interpreted_frame};

use super::SavedVariable;

pub(super) fn termination(end: ChainEnd) -> UnwindTermination {
    match end {
        ChainEnd::Leaf | ChainEnd::Unresumed | ChainEnd::Finished => UnwindTermination::Complete,
        ChainEnd::NoAwaitee => UnwindTermination::BrokenAwaitChain {
            reason: "the debug information does not say what the innermost async function \
                     awaits"
                .into(),
        },
        ChainEnd::Broken(reason) => UnwindTermination::BrokenAwaitChain { reason },
        ChainEnd::TooDeep => UnwindTermination::DepthLimit,
        ChainEnd::Cycle => UnwindTermination::CycleDetected,
    }
}

pub(super) fn end_reason(end: &ChainEnd) -> Option<Arc<str>> {
    match termination(end.clone()) {
        UnwindTermination::Complete => None,
        incomplete => Some(incomplete.to_string().into()),
    }
}

pub(super) struct Spliced {
    pub(super) frames: Vec<StackFrame>,
    pub(super) origins: Vec<FrameOrigin>,
    pub(super) futures: Vec<futures::AsyncFrame>,
    pub(super) interpreted: Vec<Placed>,
    pub(super) unfollowed: Vec<Unfollowed>,
}

impl Spliced {
    /// Marks ordinary/wrapper frames inside an interpreter's debug agent as
    /// `CodeRole::Interpreter` so agent internals stay hidden behind user frames,
    /// and hides unnamed stripped native frames between the agent and the first
    /// user interpreted frame (such as stripped CPython `sys.monitoring` helpers).
    pub(super) fn hide_inside_agent(&mut self) {
        let Some(agent) = self.frames.iter().position(|frame| {
            matches!(frame.kind, FrameKind::Interpreted { .. })
                && frame.role == CodeRole::Interpreter
        }) else {
            return;
        };

        let native = |role| {
            matches!(
                role,
                CodeRole::Ordinary | CodeRole::Library | CodeRole::Wrapper
            )
        };

        for frame in self.frames.iter_mut().take(agent) {
            if native(frame.role) {
                frame.role = CodeRole::Interpreter;
            }
        }

        if let Some(user_offset) = self.frames.iter().skip(agent).position(|frame| {
            matches!(frame.kind, FrameKind::Interpreted { .. })
                && crate::inspect::frames::has_source(frame.role)
        }) {
            for frame in self.frames.iter_mut().skip(agent).take(user_offset) {
                if !matches!(frame.kind, FrameKind::Interpreted { .. })
                    && frame.function.is_none()
                    && frame.symbol.is_none()
                    && native(frame.role)
                {
                    frame.role = CodeRole::Interpreter;
                }
            }
        }
    }

    pub(super) fn here(&self) -> Result<StackFrameId> {
        frame_u32(self.frames.len()).map(StackFrameId::new)
    }

    pub(super) fn note(&mut self, frames: DrivenFrames, reason: Arc<str>) -> Result<()> {
        let driver = self.here()?;
        self.unfollowed.push(Unfollowed {
            driver,
            driven: frames,
            reason,
        });
        Ok(())
    }

    pub(super) fn push_interpreted(
        &mut self,
        frame: Placed,
        segment: StackSegment,
        activation: usize,
    ) {
        self.frames.push(interpreted_frame(&frame.frame, segment));
        self.origins.push(FrameOrigin {
            activation,
            source: FrameSource::Interpreted(self.interpreted.len()),
        });
        self.interpreted.push(frame);
    }

    pub(super) fn push_awaiting(
        &mut self,
        chains: &[(usize, crate::RuntimeId, crate::runtime_model::Awaiting)],
        index: usize,
        activation: usize,
    ) -> Result<()> {
        for (_, runtime, chain) in chains.iter().filter(|(at, ..)| *at == index) {
            self.push_chain(*runtime, chain, activation)?;
        }
        Ok(())
    }

    fn push_chain(
        &mut self,
        runtime: crate::RuntimeId,
        chain: &crate::runtime_model::Awaiting,
        activation: usize,
    ) -> Result<()> {
        for frame in &chain.frames {
            self.push_interpreted(
                Placed {
                    runtime,
                    frame: frame.clone(),
                },
                StackSegment::Awaiting,
                activation,
            );
            if let Some(recorded) = self
                .frames
                .last_mut()
                .and_then(|built| built.recorded.as_mut())
            {
                recorded.problem.clone_from(&frame.problem);
            }
        }
        if let Some(reason) = &chain.end {
            self.note(DrivenFrames::Awaiting, Arc::clone(reason))?;
        }
        Ok(())
    }

    pub(super) fn expanded(mut self, trace: Backtrace) -> Result<Expanded> {
        self.hide_inside_agent();
        for (level, frame) in self.frames.iter_mut().enumerate() {
            let level = frame_u32(level)?;
            frame.level = level;
            frame.id = StackFrameId::new(level);
        }

        Ok(Expanded {
            trace: Backtrace {
                frames: self.frames.into(),
                unfollowed: self.unfollowed.into(),
                ..trace
            },
            origins: self.origins,
            futures: self.futures,
            interpreted: self.interpreted,
            awaiting: Vec::new(),
        })
    }
}

pub(super) fn polled_by(
    bodies: &[crate::FunctionId],
    chain: &futures::AwaitChain,
    runs: impl Fn(&futures::AsyncFrame, crate::FunctionId) -> bool,
) -> Option<VirtualAddress> {
    let mut coroutines = chain
        .frames
        .iter()
        .rev()
        .filter(|future| matches!(future.kind, AsyncFrameKind::Coroutine { .. }));
    let mut polled = None;
    for function in bodies {
        let future = coroutines.next()?;
        if !runs(future, *function) {
            return None;
        }

        polled = Some(future.object);
    }

    polled
}

pub(super) fn awaiting_at(
    coroutine: &CoroutineInfo,
    line: Option<&crate::SourceLocation>,
) -> futures::StateChoice {
    let Some(line) = line else {
        return futures::StateChoice::Unknown;
    };

    let mut at = coroutine.states.iter().filter(|state| {
        matches!(state.kind, crate::CoroutineStateKind::Suspended { .. })
            && state
                .location
                .as_ref()
                .is_some_and(|location| location.file == line.file && location.line == line.line)
    });
    match (at.next(), at.next()) {
        (Some(state), None) => futures::StateChoice::Chosen(state.value),
        _ => futures::StateChoice::Unknown,
    }
}

pub(super) fn bodies(
    frames: &[StackFrame],
    driver: usize,
    polls: impl Fn(&StackFrame) -> bool,
    runs: impl Fn(&StackFrame) -> Option<(crate::FunctionId, crate::TypeId)>,
) -> Vec<Body> {
    frames
        .get(..driver)
        .unwrap_or_default()
        .iter()
        .rev()
        .take_while(|frame| !polls(frame))
        .enumerate()
        .filter_map(|(outward, frame)| {
            let (function, coroutine) = runs(frame)?;
            Some(Body {
                function,
                coroutine,
                line: frame.source.clone(),
                frame: driver.checked_sub(outward + 1)?,
            })
        })
        .collect()
}

pub(super) fn running_beside(
    module: &RuntimeModule,
    chain: &futures::AwaitChain,
    bodies: &[Body],
) -> Option<Vec<TypeReference>> {
    let coroutines: Vec<_> = chain
        .frames
        .iter()
        .rev()
        .filter(|future| matches!(future.kind, AsyncFrameKind::Coroutine { .. }))
        .collect();
    let agrees = coroutines.iter().zip(bodies).all(|(future, body)| {
        module
            .image
            .coroutine_functions(future.ty.id)
            .iter()
            .any(|candidate| candidate.id() == body.function)
    });

    agrees.then(|| {
        bodies
            .iter()
            .skip(coroutines.len())
            .map(|body| TypeReference {
                image: module.loaded.image,
                id: body.coroutine,
            })
            .collect()
    })
}

pub(super) struct Body {
    function: crate::FunctionId,
    coroutine: crate::TypeId,
    pub(super) line: Option<crate::SourceLocation>,

    pub(super) frame: usize,
}

pub(super) enum Polled {
    At(VirtualAddress),

    Typed(Option<TypeReference>),
}

pub(super) fn awaiting(
    coroutine: &CoroutineInfo,
    polls: impl Fn(&crate::RecordMember) -> bool,
) -> futures::StateChoice {
    let mut at = coroutine.states.iter().filter(|state| {
        matches!(state.kind, crate::CoroutineStateKind::Suspended { .. })
            && state.awaitee().is_some_and(&polls)
    });
    match (at.next(), at.next()) {
        (Some(state), None) => futures::StateChoice::Chosen(state.value),
        _ => futures::StateChoice::Unknown,
    }
}

pub(super) fn drivers<R>(
    frames: &[StackFrame],
    driven: impl Fn(&StackFrame, Option<&StackFrame>) -> Option<(Driven, R)>,
) -> Vec<(usize, Driven, R)> {
    let mut polling = false;
    let mut drivers = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        let inner = index.checked_sub(1).and_then(|inner| frames.get(inner));
        match driven(frame, inner) {
            Some((Driven::Future { .. }, _)) if polling => {}
            Some((driving, by)) => drivers.push((index, driving, by)),
            None => {}
        }

        polling |= frame
            .function
            .as_ref()
            .is_some_and(|function| function.coroutine.is_some());
    }

    drivers
}

pub(super) fn saved<'a>(
    coroutine: &'a CoroutineInfo,
    state: &'a crate::CoroutineState,
    object: VirtualAddress,
    ty: TypeReference,
) -> Vec<SavedVariable<'a>> {
    coroutine
        .variables(state)
        .filter_map(|(member, capture)| {
            let RecordMemberLayout::ByteOffset(offset) = member.layout else {
                return None;
            };

            let address = VirtualAddress::new(object.get().checked_add(offset)?);
            Some(SavedVariable {
                name: member.name.as_ref()?,
                ty: TypeReference {
                    image: ty.image,
                    id: member.type_ref.id,
                },
                address,
                kind: if capture && coroutine.kind == crate::CoroutineKind::AsyncFunction {
                    VariableKind::Parameter
                } else {
                    VariableKind::Local
                },
                member,
            })
        })
        .collect()
}

pub(super) fn frame_u32(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::internal("a stack has more frames than u32 levels"))
}

pub(super) fn async_frame(
    image: &ModuleImage,
    module: &LoadedModule,
    level: u32,
    frame: &futures::AsyncFrame,
) -> StackFrame {
    let mut built = match &frame.kind {
        AsyncFrameKind::Coroutine {
            state, location, ..
        } => {
            let functions = image.coroutine_functions(frame.ty.id);
            let function = functions.first().map(|function| function.info());
            let role = function
                .as_ref()
                .map_or(CodeRole::Ordinary, |function| function.role);
            let resumes = resume_address(image, &functions, *state)
                .map(|address| module.load_bias.wrapping_load(address));
            StackFrame::from_parts(
                level,
                FrameKind::Async {
                    object: frame.object,
                },
                Some(module.id),
                resumes,
                FrameMetadata {
                    code_instance: None,
                    function,
                    source: location.clone(),
                    symbol: None,
                    role,
                },
            )
        }
        AsyncFrameKind::Leaf => StackFrame::from_parts(
            level,
            FrameKind::Awaited {
                object: frame.object,
                ty: frame.ty,
            },
            Some(module.id),
            None,
            FrameMetadata {
                code_instance: None,
                function: None,
                source: None,
                symbol: None,
                role: CodeRole::Ordinary,
            },
        ),
    };

    built.segment = StackSegment::Task;
    built
}

pub fn resume_address(
    image: &ModuleImage,
    functions: &[crate::Function<'_>],
    state: u64,
) -> Option<ImageAddress> {
    let mut instances = functions
        .iter()
        .flat_map(|function| function.instances())
        .filter(|instance| matches!(instance.kind(), CodeInstanceKind::OutOfLine));
    let instance = instances.next()?;
    if instances.next().is_some() {
        return None;
    }

    let points = image.resume_points(instance.id())?.ok()?;
    Some(points.point(state)?.address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(level: u32, role: CodeRole, coroutine: bool) -> StackFrame {
        let mut frame = StackFrame::new(level, FrameKind::Physical, None, VirtualAddress::new(1));
        frame.role = role;
        frame.function = coroutine.then(|| crate::FunctionInfo {
            id: crate::FunctionId::new(level),
            name: "poll".into(),
            linkage_name: None,
            declaration: None,
            language: crate::SourceLanguage::Rust,
            role,
            enclosing: None,
            coroutine: Some(crate::TypeId::new(0)),
            generics: Arc::from([]),
            main_subprogram: false,
        });
        frame
    }

    fn chain(coroutines: &[(u64, u32)], leaf: bool) -> futures::AwaitChain {
        let reference = |id: u32| TypeReference {
            image: crate::ModuleImageId::new(0),
            id: crate::TypeId::new(id),
        };
        let mut frames = coroutines
            .iter()
            .map(|&(object, ty)| futures::AsyncFrame {
                object: VirtualAddress::new(object),
                ty: reference(ty),
                kind: AsyncFrameKind::Coroutine {
                    state: 3,
                    kind: crate::CoroutineStateKind::Suspended { index: 0 },
                    location: None,
                },
            })
            .collect::<Vec<_>>();
        frames.reverse();
        if leaf {
            frames.insert(
                0,
                futures::AsyncFrame {
                    object: VirtualAddress::new(0xdead),
                    ty: reference(99),
                    kind: AsyncFrameKind::Leaf,
                },
            );
        }
        futures::AwaitChain {
            frames,
            end: if leaf {
                ChainEnd::Leaf
            } else {
                ChainEnd::NoAwaitee
            },
        }
    }

    #[test]
    fn a_body_polls_the_future_at_its_place_in_the_driven_chain() {
        let id = crate::FunctionId::new;
        let runs = |future: &futures::AsyncFrame, function: crate::FunctionId| {
            future.ty.id.get() == function.get() + 10
        };
        let awaits = chain(&[(0x100, 11), (0x200, 12), (0x300, 13)], true);

        assert_eq!(
            polled_by(&[id(1), id(2), id(3)], &awaits, runs),
            Some(VirtualAddress::new(0x300))
        );
        assert_eq!(
            polled_by(&[id(1), id(2)], &awaits, runs),
            Some(VirtualAddress::new(0x200))
        );
        assert_eq!(
            polled_by(&[id(1)], &awaits, runs),
            Some(VirtualAddress::new(0x100))
        );

        assert_eq!(polled_by(&[id(1), id(5), id(3)], &awaits, runs), None);
        assert_eq!(polled_by(&[id(2), id(3)], &awaits, runs), None);

        assert_eq!(
            polled_by(&[id(1), id(2), id(3), id(4)], &awaits, runs),
            None
        );

        let recursive = chain(&[(0x100, 11), (0x200, 11)], false);
        assert_eq!(
            polled_by(&[id(1), id(1)], &recursive, runs),
            Some(VirtualAddress::new(0x200))
        );
        assert_eq!(
            polled_by(&[id(1)], &recursive, runs),
            Some(VirtualAddress::new(0x100))
        );

        assert_eq!(polled_by(&[], &awaits, runs), None);
    }

    #[test]
    fn a_running_coroutine_is_in_the_await_at_its_line() {
        let at = |file: u32, line: u64| crate::SourceLocation {
            file: crate::SourceFileId::new(file),
            line: crate::LineNumber::new(line).expect("a line"),
            column: None,
        };
        let state = |value, kind, location: Option<crate::SourceLocation>| crate::CoroutineState {
            value,
            kind,
            location,
            saved: Arc::new([]),
        };
        let suspended = |index| crate::CoroutineStateKind::Suspended { index };
        let coroutine = CoroutineInfo {
            kind: crate::CoroutineKind::AsyncFunction,
            state: crate::StateMember { offset: 0, size: 1 },
            states: Arc::new([
                state(0, crate::CoroutineStateKind::Unresumed, Some(at(0, 10))),
                state(3, suspended(0), Some(at(0, 12))),
                state(4, suspended(1), Some(at(0, 14))),
                state(5, suspended(2), Some(at(0, 14))),
                state(6, suspended(3), Some(at(1, 12))),
            ]),
            captures: Arc::new([]),
        };

        let choice = |line: Option<crate::SourceLocation>| awaiting_at(&coroutine, line.as_ref());
        assert_eq!(choice(Some(at(0, 12))), futures::StateChoice::Chosen(3));
        assert_eq!(choice(Some(at(1, 12))), futures::StateChoice::Chosen(6));
        assert_eq!(choice(Some(at(0, 10))), futures::StateChoice::Unknown);
        assert_eq!(choice(Some(at(0, 14))), futures::StateChoice::Unknown);
        assert_eq!(choice(Some(at(0, 99))), futures::StateChoice::Unknown);
        assert_eq!(choice(None), futures::StateChoice::Unknown);
    }

    #[test]
    fn drivers_are_the_frames_a_model_says_drive_and_no_future_runs_within() {
        let future = Driven::Future { variable: "future" };
        let driven = |frame: &StackFrame, _: Option<&StackFrame>| {
            (frame.role == CodeRole::RuntimeInternal).then_some((future, ()))
        };
        let frames = [
            frame(0, CodeRole::Ordinary, false),
            frame(1, CodeRole::RuntimeInternal, false),
            frame(2, CodeRole::Ordinary, true),
            frame(3, CodeRole::RuntimeInternal, false),
        ];
        assert_eq!(drivers(&frames, driven), [(1, future, ())]);
        assert_eq!(drivers(&frames[3..], driven), [(0, future, ())]);
        assert!(drivers(&frames, |_, _| None::<(Driven, ())>).is_empty());

        let interpreted = |frame: &StackFrame, _: Option<&StackFrame>| {
            (frame.role != CodeRole::Ordinary).then_some((Driven::Interpreted, ()))
        };
        assert_eq!(
            drivers(&frames, interpreted),
            [(1, Driven::Interpreted, ()), (3, Driven::Interpreted, ())]
        );
        let calling = |frame: &StackFrame, inner: Option<&StackFrame>| {
            (frame.role != CodeRole::Ordinary && inner.is_some_and(|inner| inner.level == 2))
                .then_some((Driven::Interpreted, ()))
        };
        assert_eq!(drivers(&frames, calling), [(3, Driven::Interpreted, ())]);
    }

    #[test]
    fn frames_inside_the_agent_are_machinery() {
        let interpreted = |level, role| {
            let mut frame = frame(level, role, false);
            frame.kind = FrameKind::Interpreted {
                frame: VirtualAddress::new(0x1000),
            };
            frame
        };
        let roles = |frames: Vec<StackFrame>| {
            let mut spliced = Spliced {
                frames,
                origins: Vec::new(),
                futures: Vec::new(),
                interpreted: Vec::new(),
                unfollowed: Vec::new(),
            };
            spliced.hide_inside_agent();
            spliced
                .frames
                .iter()
                .map(|frame| frame.role)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            roles(vec![
                frame(0, CodeRole::Ordinary, false),
                frame(1, CodeRole::Wrapper, false),
                frame(2, CodeRole::RuntimeInternal, false),
                interpreted(3, CodeRole::Interpreter),
                frame(4, CodeRole::Interpreter, false),
                interpreted(5, CodeRole::Ordinary),
                interpreted(6, CodeRole::Interpreter),
            ]),
            [
                CodeRole::Interpreter,
                CodeRole::Interpreter,
                CodeRole::RuntimeInternal,
                CodeRole::Interpreter,
                CodeRole::Interpreter,
                CodeRole::Ordinary,
                CodeRole::Interpreter,
            ]
        );

        let unchanged = vec![
            frame(0, CodeRole::Ordinary, false),
            frame(1, CodeRole::Interpreter, false),
            interpreted(2, CodeRole::Ordinary),
        ];
        assert_eq!(
            roles(unchanged),
            [
                CodeRole::Ordinary,
                CodeRole::Interpreter,
                CodeRole::Ordinary
            ]
        );

        // Unnamed stripped native frames between the agent and the first user Python frame
        // are hidden as `CodeRole::Interpreter`, while named native frames are left alone.
        let mut named = frame(5, CodeRole::Ordinary, false);
        named.symbol = Some(crate::SymbolLocation {
            symbol: crate::SymbolId::new(1),
            name: "custom_c_frame".into(),
            kind: crate::SymbolKind::Function,
            offset: 0,
            provenance: crate::SymbolExtentProvenance::Declared,
        });
        assert_eq!(
            roles(vec![
                frame(0, CodeRole::Ordinary, false),
                interpreted(1, CodeRole::Interpreter),
                frame(2, CodeRole::Ordinary, false),
                frame(3, CodeRole::Wrapper, false),
                named,
                interpreted(6, CodeRole::Ordinary),
                frame(7, CodeRole::Ordinary, false),
            ]),
            [
                CodeRole::Interpreter,
                CodeRole::Interpreter,
                CodeRole::Interpreter,
                CodeRole::Interpreter,
                CodeRole::Ordinary,
                CodeRole::Ordinary,
                CodeRole::Ordinary,
            ]
        );
    }
}
