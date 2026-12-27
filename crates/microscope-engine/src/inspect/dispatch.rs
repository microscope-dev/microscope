//! Exhaustive [`InspectRequest`] dispatcher over [`TargetView`].

use std::sync::Arc;

use crate::Error;
use crate::protocol::InspectRequest;
use crate::target::signals::Signal;
use crate::target::traits::TargetRead;

use super::{
    TargetView, disassembly, evaluation, frames, inspection, interpreted, memory, presentation,
    runtimes, step_targets, visualizers,
};

impl<P: TargetRead> TargetView<'_, P> {
    /// Serves a read-only [`InspectRequest`].
    ///
    /// Returns `Some(request)` when evaluation yielded early due to
    /// [`Error::Interrupted`] so a live controller can re-queue the request
    /// behind the preempting run-control message.
    #[expect(
        clippy::too_many_lines,
        reason = "the exhaustive inspection dispatcher keeps protocol routing in one place"
    )]
    pub fn handle_inspect_request(&self, request: InspectRequest) -> Option<InspectRequest> {
        match request {
            InspectRequest::ReadMemory {
                process_id,
                stop_id,
                address,
                byte_count,
                reply,
            } => {
                let _ = reply.send(memory::read_memory(
                    self, process_id, stop_id, address, byte_count,
                ));
            }

            InspectRequest::Tasks {
                stop_id,
                from,
                limit,
                program_only,
                reply,
            } => {
                let _ = reply.send(runtimes::tasks(self, stop_id, from, limit, program_only));
            }
            InspectRequest::LoadedModule { reply } => {
                let _ = reply.send(self.loaded_module());
            }
            InspectRequest::LoadedModules { reply } => {
                let _ = reply.send(self.loaded_modules());
            }
            InspectRequest::LoadedScripts { reply } => {
                let _ = reply.send(Ok(self.loaded_scripts()));
            }
            InspectRequest::ModuleImage { module, reply } => {
                let _ = reply.send(
                    self.modules
                        .get(&module)
                        .map(|module| Arc::clone(&module.image))
                        .ok_or(Error::ModuleNotLoaded(module)),
                );
            }

            InspectRequest::Disassemble {
                query,
                stop_id,
                context,
                reply,
            } => {
                let _ = reply.send(
                    runtimes::context_thread(self, stop_id, context)
                        .and_then(|pid| disassembly::disassemble(self, stop_id, pid, query)),
                );
            }

            InspectRequest::DescribeAddress {
                stop_id,
                address,
                reply,
            } => {
                let _ = reply.send(self.describe_address(stop_id, address));
            }

            InspectRequest::StoppedLocation {
                stop_id,
                context,
                frame,
                reply,
            } => {
                let _ = reply.send(
                    runtimes::stack_root(self, stop_id, context)
                        .and_then(|root| frames::stopped_location(self, stop_id, &root, frame)),
                );
            }
            InspectRequest::StoppedSelection { reply } => {
                let _ = reply.send(self.stopped_selection().map(|mut selection| {
                    selection.interpreted = interpreted::selects_interpreted(self, &selection);
                    selection
                }));
            }

            InspectRequest::Backtrace {
                stop_id,
                context,
                reply,
            } => {
                let _ = reply.send(
                    runtimes::stack_root(self, stop_id, context)
                        .and_then(|root| frames::backtrace(self, stop_id, &root)),
                );
            }

            InspectRequest::StepTargets {
                stop_id,
                context,
                reply,
            } => {
                let _ = reply.send(
                    runtimes::context_thread(self, stop_id, context)
                        .and_then(|pid| step_targets::step_targets(self, stop_id, pid)),
                );
            }

            InspectRequest::Registers {
                stop_id,
                context,
                frame,
                reply,
            } => {
                let _ = reply.send(
                    runtimes::stack_root(self, stop_id, context)
                        .and_then(|root| inspection::registers(self, stop_id, &root, frame)),
                );
            }

            InspectRequest::Variables {
                query,
                limits,
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = runtimes::stack_root(self, stop_id, context).and_then(|root| {
                    inspection::variables(self, stop_id, &root, frame, &query, limits)
                });
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::Variables {
                        query,
                        limits,
                        stop_id,
                        context,
                        frame,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::Evaluate {
                expression,
                mode,
                limits,
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = runtimes::stack_root(self, stop_id, context).and_then(|root| {
                    evaluation::evaluate(self, stop_id, &root, frame, &expression, mode, limits)
                });
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::Evaluate {
                        expression,
                        mode,
                        limits,
                        stop_id,
                        context,
                        frame,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::ExpressionType {
                expression,
                stop_id,
                context,
                frame,
                reply,
            } => {
                let _ = reply.send(
                    runtimes::stack_root(self, stop_id, context).and_then(|root| {
                        evaluation::expression_type(self, stop_id, &root, frame, &expression)
                    }),
                );
            }

            InspectRequest::Dereference {
                reference,
                limits,
                reply,
            } => {
                let result = inspection::dereference(self, &reference, limits);
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::Dereference {
                        reference,
                        limits,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::ValueChildren {
                reference,
                query,
                limits,
                reply,
            } => {
                let result = inspection::value_children(self, &reference, &query, limits);
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::ValueChildren {
                        reference,
                        query,
                        limits,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::VisualizerInputs {
                reference,
                limits,
                reply,
            } => {
                let result = visualizers::visualizer_inputs(self, &reference, limits);
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::VisualizerInputs {
                        reference,
                        limits,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::Numbers {
                reference,
                start,
                count,
                most_bytes,
                reply,
            } => {
                let _ = reply.send(visualizers::numbers(
                    self, &reference, start, count, most_bytes,
                ));
            }
            InspectRequest::Renderers { reply } => {
                let _ = reply.send(Ok(visualizers::renderers(self)));
            }
            InspectRequest::Globals { query, reply } => {
                let _ = reply.send(inspection::globals(self, &query));
            }
            InspectRequest::ExplainType { name, reply } => {
                let _ = reply.send(Ok(presentation::explain_type(self, &name)));
            }
            InspectRequest::CheckViews { reply } => {
                let _ = reply.send(Ok(presentation::check_views(self)));
            }

            InspectRequest::ExplainView {
                expression,
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = runtimes::stack_root(self, stop_id, context).and_then(|root| {
                    presentation::explain_view(self, stop_id, &root, frame, &expression)
                });
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::ExplainView {
                        expression,
                        stop_id,
                        context,
                        frame,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::RecordKernels {
                expression,
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = runtimes::stack_root(self, stop_id, context).and_then(|root| {
                    presentation::record_kernels(self, stop_id, &root, frame, &expression)
                });
                if matches!(result, Err(Error::Interrupted)) {
                    return Some(InspectRequest::RecordKernels {
                        expression,
                        stop_id,
                        context,
                        frame,
                        reply,
                    });
                }
                let _ = reply.send(result);
            }

            InspectRequest::SignalPolicy { signal, reply } => {
                let _ = reply.send(
                    Signal::from_code_for(self.signals.os(), signal)
                        .map(|signal| self.signals.get(signal))
                        .ok_or(Error::UnknownSignal(signal)),
                );
            }
        }
        None
    }
}
