use std::sync::Arc;

use super::evaluation::{Frame, Place, StopMachine, StopObject};
use super::frames::FrameScope;
use super::runtimes::BoundRuntime;
use crate::InspectionLimits;
use crate::eval::error::ErrorKind;
use crate::eval::number::{Exact, Float, FloatFormat};
use crate::eval::target::{Key, Loaded, LoadedValue, Lookup, Refusal, Rules, Stop};
use crate::inspection::InspectionBudget;
use crate::runtime_model::{
    InterpretedComputed, InterpretedFailure, InterpretedHandle, InterpretedKey, InterpretedKind,
    InterpretedName, InterpretedOperand, InterpretedStep, InterpretedStepOutcome, RuntimeStop,
};
use crate::target::traits::TargetRead;
use crate::{Error, InspectedValue, Presentation, RuntimeId, VariableState, VirtualAddress};

fn stop(failure: InterpretedFailure) -> Stop {
    match failure {
        InterpretedFailure::Refused(kind, message) => {
            Stop::Refused(Refusal::new(kind, message.to_string()))
        }
        InterpretedFailure::Unavailable(reason) => {
            Stop::missing(VariableState::Unavailable(reason))
        }
    }
}

impl<P: TargetRead> Frame<'_, P> {
    pub fn lookup_interpreted(&self, name: &str) -> Result<Option<Lookup<StopObject>>, Refusal> {
        let FrameScope::Interpreted { runtime, frame } = self.resolved().scope else {
            return Ok(None);
        };

        let bound = self
            .bound(runtime)
            .map_err(|error| Refusal::new(ErrorKind::Unsupported, error.to_string()))?;

        let mut budget = InspectionBudget::new(InspectionLimits::default());
        let found = self.with_stop(&bound, |stop| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| {
                    InterpretedFailure::Refused(
                        crate::ExpressionErrorKind::Unsupported,
                        "the runtime interprets no code".into(),
                    )
                })?
                .interpreted_name(stop, frame, name, &mut budget)
        });

        match found {
            Ok(Some(found)) => Ok(Some(Lookup::Dynamic(StopObject::interpreted(
                bound.module.id,
                runtime,
                frame,
                found,
            )))),
            Ok(None) => Ok(None),
            Err(InterpretedFailure::Refused(kind, message)) => {
                Err(Refusal::new(kind, message.to_string()))
            }
            Err(InterpretedFailure::Unavailable(reason)) => Err(Refusal::new(
                ErrorKind::Unsupported,
                format!("the frame's names cannot be read: {reason}"),
            )),
        }
    }

    pub fn interpreter_cast(&self, name: &str) -> Option<RuntimeId> {
        crate::inspect::runtimes::runtimes(&self.view, self.process())
            .into_iter()
            .find(|bound| {
                bound
                    .model
                    .interpreted_runtime()
                    .and_then(crate::runtime_model::InterpretedRuntime::object_types)
                    .is_some_and(|types| types.cast == name)
            })
            .map(|bound| bound.id)
    }

    pub fn bound(&self, runtime: RuntimeId) -> crate::Result<BoundRuntime> {
        crate::inspect::interpreted::bound_runtime(&self.view, self.process(), runtime)
    }

    pub fn with_stop<T>(
        &self,
        runtime: &BoundRuntime,
        read: impl FnOnce(&dyn RuntimeStop) -> T,
    ) -> T {
        crate::inspect::runtimes::with_runtime_stop(
            &self.view,
            self.process(),
            runtime,
            self.root().reader(),
            read,
        )
    }
}

impl<P: TargetRead> StopMachine<'_, '_, P> {
    fn interpreted<T>(
        &mut self,
        runtime: RuntimeId,
        read: impl FnOnce(&BoundRuntime, &dyn RuntimeStop, &mut InspectionBudget) -> T,
    ) -> Result<T, Stop> {
        let bound = self.frame.bound(runtime).map_err(Stop::Failed)?;
        let budget = &mut *self.budget;

        Ok(self
            .frame
            .with_stop(&bound, |stop| read(&bound, stop, budget)))
    }

    pub fn interpreted_name(
        &mut self,
        runtime: RuntimeId,
        frame: crate::runtime_model::InterpretedFrameRef,
        name: InterpretedName,
    ) -> Result<Place, Stop> {
        let object = match name {
            InterpretedName::Object(object) => object,
            InterpretedName::Variable(slot) => self
                .interpreted(runtime, |bound, stop, budget| {
                    bound
                        .model
                        .interpreted_runtime()
                        .ok_or_else(|| {
                            InterpretedFailure::Refused(
                                crate::ExpressionErrorKind::Unsupported,
                                "the runtime interprets no code".into(),
                            )
                        })?
                        .interpreted_variable(stop, frame, slot, budget)
                })?
                .map_err(stop)?,
        };

        Ok(Place::Interpreted { runtime, object })
    }

    pub fn interpreted_step(
        &mut self,
        from: &Place,
        step: InterpretedStep<'_>,
    ) -> Result<Place, Stop> {
        let (runtime, reached) = match from {
            Place::Interpreted { runtime, object } => {
                let runtime = *runtime;
                let object = *object;
                let reached = self
                    .interpreted(runtime, |bound, stop, budget| {
                        bound
                            .model
                            .interpreted_runtime()
                            .ok_or_else(|| {
                                InterpretedFailure::Refused(
                                    crate::ExpressionErrorKind::Unsupported,
                                    "the runtime interprets no code".into(),
                                )
                            })?
                            .interpreted_step_outcome(stop, object, step, budget)
                    })?
                    .map_err(stop)?;
                (runtime, reached)
            }
            Place::Computed { runtime, value } => {
                let runtime = *runtime;
                let reached = self
                    .interpreted(runtime, |bound, stop, budget| {
                        bound
                            .model
                            .interpreted_runtime()
                            .ok_or_else(|| {
                                InterpretedFailure::Refused(
                                    crate::ExpressionErrorKind::Unsupported,
                                    "the runtime interprets no code".into(),
                                )
                            })?
                            .interpreted_computed_step(stop, value, step, budget)
                    })?
                    .map_err(stop)?;
                (runtime, reached)
            }
            Place::Native(_) => {
                return Err(Stop::Failed(Error::internal(
                    "the binder steps through attributes and items of interpreters' objects only",
                )));
            }
        };

        Ok(match reached {
            InterpretedStepOutcome::Object(object) => Place::Interpreted { runtime, object },
            InterpretedStepOutcome::Computed(value) => Place::Computed { runtime, value },
        })
    }

    pub fn interpreted_address(
        &self,
        runtime: RuntimeId,
        object: InterpretedHandle,
    ) -> Result<u64, Stop> {
        let bound = self.frame.bound(runtime).map_err(Stop::Failed)?;
        bound
            .model
            .interpreted_runtime()
            .and_then(|interp| interp.interpreted_address(object))
            .map(VirtualAddress::get)
            .ok_or_else(|| {
                Stop::Refused(Refusal::new(
                    ErrorKind::NotAnLvalue,
                    "the interpreter's value is not in memory, so it has no address",
                ))
            })
    }

    pub fn interpreted_cast(
        &mut self,
        runtime: RuntimeId,
        address: VirtualAddress,
    ) -> Result<Place, Stop> {
        let object = self
            .interpreted(runtime, |bound, stop, budget| {
                bound
                    .model
                    .interpreted_runtime()
                    .ok_or_else(|| {
                        InterpretedFailure::Refused(
                            crate::ExpressionErrorKind::Unsupported,
                            "the runtime interprets no code".into(),
                        )
                    })?
                    .interpreted_handle(stop, address, budget)
            })?
            .map_err(stop)?;
        Ok(Place::Interpreted { runtime, object })
    }

    pub fn interpreted_length(
        &mut self,
        runtime: RuntimeId,
        object: InterpretedHandle,
    ) -> Result<u64, Stop> {
        self.interpreted(runtime, |bound, stop, budget| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| {
                    InterpretedFailure::Refused(
                        crate::ExpressionErrorKind::Unsupported,
                        "the runtime interprets no code".into(),
                    )
                })?
                .interpreted_length(stop, object, budget)
        })?
        .map_err(stop)
    }

    pub fn interpreted_computed_length(
        &mut self,
        runtime: RuntimeId,
        value: &InterpretedComputed,
    ) -> Result<u64, Stop> {
        self.interpreted(runtime, |bound, stop, budget| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| {
                    InterpretedFailure::Refused(
                        crate::ExpressionErrorKind::Unsupported,
                        "the runtime interprets no code".into(),
                    )
                })?
                .interpreted_computed_length(stop, value, budget)
        })?
        .map_err(stop)
    }

    pub fn interpreted_operand(
        &mut self,
        runtime: RuntimeId,
        object: InterpretedHandle,
    ) -> Result<Loaded, Stop> {
        let (operand, language) = self.interpreted(runtime, |bound, stop, budget| {
            let Some(interp) = bound.model.interpreted_runtime() else {
                return (
                    Err(InterpretedFailure::Refused(
                        crate::ExpressionErrorKind::Unsupported,
                        "the runtime interprets no code".into(),
                    )),
                    crate::SourceLanguage::Python,
                );
            };
            (
                interp.interpreted_operand(stop, object, budget),
                interp.interpreted_language(),
            )
        })?;
        operand_to_loaded(&operand.map_err(stop)?, language)
    }

    pub fn interpreted_computed_operand(
        &mut self,
        runtime: RuntimeId,
        value: &InterpretedComputed,
    ) -> Result<Loaded, Stop> {
        let (operand, language) = self.interpreted(runtime, |bound, stop, budget| {
            let Some(interp) = bound.model.interpreted_runtime() else {
                return (
                    Err(InterpretedFailure::Refused(
                        crate::ExpressionErrorKind::Unsupported,
                        "the runtime interprets no code".into(),
                    )),
                    crate::SourceLanguage::Python,
                );
            };
            (
                interp.interpreted_computed_operand(stop, value, budget),
                interp.interpreted_language(),
            )
        })?;
        operand_to_loaded(&operand.map_err(stop)?, language)
    }

    pub fn interpreted_object(
        &mut self,
        names: &[Arc<str>],
        object: VirtualAddress,
    ) -> Result<Option<Arc<Presentation>>, Stop> {
        let frame = self.frame;
        let Some(bound) = crate::inspect::runtimes::runtimes(&frame.view, frame.process())
            .into_iter()
            .find(|bound| {
                bound
                    .model
                    .interpreted_runtime()
                    .and_then(crate::runtime_model::InterpretedRuntime::object_types)
                    .is_some_and(|types| names.iter().any(|name| **name == *types.native))
            })
        else {
            return Ok(None);
        };

        let budget = &mut *self.budget;
        let slot = frame.with_stop(&bound, |stop| {
            let Some(interp) = bound.model.interpreted_runtime() else {
                return Ok(None);
            };
            match interp.interpreted_handle(stop, object, budget) {
                Ok(object) => Ok(Some(interp.interpreted_value(stop, object, budget))),
                Err(InterpretedFailure::Refused(..)) => Ok(None),
                Err(failure) => Err(failure),
            }
        });
        let Some(slot) = slot.map_err(stop)? else {
            return Ok(None);
        };

        Ok(match self.present_interpreted(&bound, slot)? {
            (_, VariableState::Available { presentation, .. }) => presentation,
            _ => None,
        })
    }

    pub fn interpreted_present(
        &mut self,
        runtime: RuntimeId,
        object: InterpretedHandle,
    ) -> Result<InspectedValue, Stop> {
        let bound = self.frame.bound(runtime).map_err(Stop::Failed)?;
        let slot = self.interpreted(runtime, |bound, stop, budget| {
            bound.model.interpreted_runtime().map_or_else(
                || {
                    crate::runtime_model::InterpretedSlot::Unreadable(
                        "the runtime interprets no objects".into(),
                    )
                },
                |interp| interp.interpreted_value(stop, object, budget),
            )
        })?;

        let (type_info, state) = self.present_interpreted(&bound, slot)?;
        Ok(crate::eval::target::Machine::finish(self, type_info, state))
    }

    pub fn interpreted_present_stored(
        &mut self,
        runtime: RuntimeId,
        object: InterpretedHandle,
    ) -> Result<InspectedValue, Stop> {
        let frame = self.frame;
        let (type_info, state) = self.interpreted(runtime, |bound, stop, budget| {
            let slot = bound.model.interpreted_runtime().map_or_else(
                || {
                    crate::runtime_model::InterpretedSlot::Unreadable(
                        "the runtime interprets no objects".into(),
                    )
                },
                |interp| interp.interpreted_value(stop, object, budget),
            );
            super::interpreted::present_slot(
                (frame.stop_id, frame.root().context, frame.resolved().id),
                bound,
                slot,
            )
        })?;
        Ok(crate::eval::target::Machine::finish(self, type_info, state))
    }

    pub fn interpreted_computed_present(
        &mut self,
        runtime: RuntimeId,
        value: &InterpretedComputed,
    ) -> Result<InspectedValue, Stop> {
        let bound = self.frame.bound(runtime).map_err(Stop::Failed)?;
        let slot = self.interpreted(runtime, |bound, stop, budget| {
            bound.model.interpreted_runtime().map_or_else(
                || {
                    crate::runtime_model::InterpretedSlot::Unreadable(
                        "the runtime interprets no computed values".into(),
                    )
                },
                |interp| interp.interpreted_computed_value(stop, value, budget),
            )
        })?;

        let (type_info, state) = self.present_interpreted(&bound, slot)?;
        Ok(crate::eval::target::Machine::finish(self, type_info, state))
    }

    pub fn interpreted_computed_present_stored(
        &mut self,
        runtime: RuntimeId,
        value: &InterpretedComputed,
    ) -> Result<InspectedValue, Stop> {
        let frame = self.frame;
        let (type_info, state) = self.interpreted(runtime, |bound, stop, budget| {
            let slot = bound.model.interpreted_runtime().map_or_else(
                || {
                    crate::runtime_model::InterpretedSlot::Unreadable(
                        "the runtime interprets no computed values".into(),
                    )
                },
                |interp| interp.interpreted_computed_value(stop, value, budget),
            );
            super::interpreted::present_slot(
                (frame.stop_id, frame.root().context, frame.resolved().id),
                bound,
                slot,
            )
        })?;
        Ok(crate::eval::target::Machine::finish(self, type_info, state))
    }
}

fn operand_to_loaded(
    operand: &InterpretedOperand,
    language: crate::SourceLanguage,
) -> Result<Loaded, Stop> {
    let language = match language {
        crate::SourceLanguage::Python => Rules::Python,
        crate::SourceLanguage::JavaScript => Rules::JavaScript,
        other => {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                format!("microscope has no rules for operations on {other:?} values"),
            )));
        }
    };
    let text = || {
        operand
            .text
            .clone()
            .ok_or_else(|| Stop::Failed(Error::internal("the runtime reads text with its operand")))
    };

    let value = match operand.kind {
        InterpretedKind::Nothing => LoadedValue::Nothing,
        InterpretedKind::Undefined => LoadedValue::Undefined,
        InterpretedKind::Bool(value) => LoadedValue::Bool(value),
        InterpretedKind::Int(Some(value)) => LoadedValue::Int(Exact::from(value)),
        InterpretedKind::Int(None) => {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Arithmetic,
                format!(
                    "the `{}` is beyond the 128 bits microscope computes with",
                    operand.type_name
                ),
            )));
        }
        InterpretedKind::Float(value) => LoadedValue::Float(Float::from_f64(value)),
        InterpretedKind::Text => LoadedValue::Text(text()?),
        InterpretedKind::Bytes => LoadedValue::Bytes(text()?),
        InterpretedKind::Sequence { length } | InterpretedKind::Map { length } => {
            LoadedValue::Collection { length }
        }
        InterpretedKind::Instance | InterpretedKind::Other => LoadedValue::Object,
    };

    Ok(Loaded {
        type_name: Arc::clone(&operand.type_name),
        language: Some(language),
        value,
    })
}

pub fn interpreted_key(key: &Key) -> Result<InterpretedKey, Stop> {
    let refused = |message: String| Stop::Refused(Refusal::new(ErrorKind::Type, message));
    Ok(match key {
        Key::Integer(value) => InterpretedKey::Int(value.to_i128().ok_or_else(|| {
            refused(format!(
                "the key {value} is beyond the 128 bits microscope computes with"
            ))
        })?),
        Key::Float(value) => {
            let converted = value
                .convert_exactly(FloatFormat::Binary64)
                .ok_or_else(|| {
                    refused(format!(
                        "the key {value} is no binary64 float, which an interpreter's floats are"
                    ))
                })?;
            let crate::FloatValue::Binary64(bits) = converted.to_value() else {
                return Err(Stop::Failed(Error::internal(
                    "a float converted to binary64 is one",
                )));
            };

            InterpretedKey::Float(f64::from_bits(bits))
        }
        Key::Bool(value) => InterpretedKey::Bool(*value),
        Key::Text(bytes) => InterpretedKey::Text(bytes.clone()),
        Key::Nothing => InterpretedKey::Nothing,
        Key::Tuple(items) => InterpretedKey::Tuple(
            items
                .iter()
                .map(interpreted_key)
                .collect::<Result<_, _>>()?,
        ),
        Key::Object(object) => InterpretedKey::Object(InterpretedHandle::new(*object)),
        Key::Address(_) => {
            return Err(refused(
                "an interpreter's object is indexed by numbers, truth values, text, and the \
                 value for nothing, not by an address"
                    .to_owned(),
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_float_key_is_an_interpreters_float_only_where_it_is_one_exactly() {
        let key = |value: Float| interpreted_key(&Key::Float(value));
        assert!(matches!(
            key(Float::from_f32(1.5)),
            Ok(InterpretedKey::Float(value)) if value.to_bits() == 1.5_f64.to_bits()
        ));

        let wider = Float::from_value(crate::FloatValue::X87Extended {
            significand: 0xc000_0000_0000_0010,
            sign_exponent: 0x3fff,
        });
        assert!(
            matches!(key(wider), Err(Stop::Refused(_))),
            "{:?}",
            key(wider)
        );
    }
}
