//! DWARF CFI expression evaluation and register-rule execution for [`super`].

use super::{
    CfaRule, DwarfRegister, Encoding, EvaluationResult, ImageAddress, Location, MemoryReader,
    Reader, RegisterFile, RegisterRule, UnwindExpression, UnwindSection, UnwindTermination, Value,
    VirtualAddress,
};

pub(in crate::debug_info::dwarf) fn cfa_from_rule<'data, S>(
    rule: &CfaRule<usize>,
    registers: &RegisterFile,
    section: &S,
    encoding: Encoding,
    memory: &mut dyn MemoryReader,
) -> std::result::Result<VirtualAddress, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    match rule {
        CfaRule::RegisterAndOffset { register, offset } => {
            let register = DwarfRegister::from(*register);
            let value = registers
                .get(register)
                .ok_or_else(|| register_unavailable(register))?;
            Ok(VirtualAddress::new(
                checked_add(value, *offset).ok_or_else(|| UnwindTermination::InvalidCaller {
                    description: "CFA arithmetic overflow".into(),
                })?,
            ))
        }
        CfaRule::Expression(expression) => {
            match evaluate_unwind_expression(
                expression, section, encoding, registers, memory, None, "CFA",
            )? {
                Evaluated::Address(address) => Ok(VirtualAddress::new(address)),
                Evaluated::Value(_) => Err(UnwindTermination::UnsupportedUnwindInfo {
                    feature: "CFA expression: non-address result".into(),
                }),
            }
        }
    }
}

pub(in crate::debug_info::dwarf) const MAX_UNWIND_EXPRESSION_ITERATIONS: u32 = 10_000;

pub(in crate::debug_info::dwarf) enum Evaluated {
    Address(u64),
    Value(u64),
}

pub(in crate::debug_info::dwarf) fn evaluate_unwind_expression<'data, S>(
    expression: &UnwindExpression<usize>,
    section: &S,
    encoding: Encoding,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
    initial: Option<u64>,
    rule: &str,
) -> std::result::Result<Evaluated, UnwindTermination>
where
    S: UnwindSection<Reader<'data>>,
{
    let unsupported = |feature: &str| UnwindTermination::UnsupportedUnwindInfo {
        feature: format!("{rule} expression: {feature}").into(),
    };

    let corrupt = |error: gimli::Error| UnwindTermination::CorruptUnwindInfo {
        description: format!("{rule} expression: {error}").into(),
    };

    let expression = expression.get(section).map_err(corrupt)?;
    let mut evaluation = expression.evaluation(encoding);
    evaluation.set_max_iterations(MAX_UNWIND_EXPRESSION_ITERATIONS);
    if let Some(initial) = initial {
        evaluation.set_initial_value(initial);
    }

    let mut result = evaluation.evaluate().map_err(corrupt)?;

    loop {
        result = match result {
            EvaluationResult::Complete => break,
            EvaluationResult::RequiresRegister { register, .. } => {
                let register = DwarfRegister::from(register);
                let value = registers
                    .get(register)
                    .ok_or_else(|| register_unavailable(register))?;
                evaluation
                    .resume_with_register(Value::Generic(value))
                    .map_err(corrupt)?
            }
            EvaluationResult::RequiresMemory { space: Some(_), .. } => {
                return Err(unsupported("non-default memory address space"));
            }
            EvaluationResult::RequiresMemory { address, size, .. } => {
                if size == 0 || u32::from(size) > 8 {
                    return Err(unsupported("unsupported memory operand size"));
                }

                let address = VirtualAddress::new(address);
                let word = memory
                    .read_u64(address)
                    .ok_or(UnwindTermination::MemoryReadFailed { address })?;
                let bits = u32::from(size) * 8;
                let value = if bits == 64 {
                    word
                } else {
                    word & ((1 << bits) - 1)
                };

                evaluation
                    .resume_with_memory(Value::Generic(value))
                    .map_err(corrupt)?
            }
            EvaluationResult::RequiresFrameBase => return Err(unsupported("frame base")),
            EvaluationResult::RequiresTls(_) => return Err(unsupported("TLS")),
            EvaluationResult::RequiresCallFrameCfa => {
                return Err(unsupported("recursive CFA"));
            }
            _ => return Err(unsupported("unsupported expression operation")),
        };
    }

    let pieces = evaluation.result();
    let [piece] = pieces.as_slice() else {
        return Err(unsupported("compound location"));
    };

    match piece.location {
        Location::Address { address } => Ok(Evaluated::Address(address)),
        Location::Value {
            value: Value::Generic(value),
        } => Ok(Evaluated::Value(value)),
        _ => Err(unsupported(
            "a result that is neither an address nor a word",
        )),
    }
}

pub(in crate::debug_info::dwarf) struct RuleContext<'a, S> {
    pub(in crate::debug_info::dwarf) current: &'a RegisterFile,
    pub(in crate::debug_info::dwarf) cfa: VirtualAddress,
    pub(in crate::debug_info::dwarf) section: &'a S,
    pub(in crate::debug_info::dwarf) encoding: Encoding,
}

impl<'data, S: UnwindSection<Reader<'data>>> RuleContext<'_, S> {
    pub(in crate::debug_info::dwarf) fn apply(
        &self,
        caller: &mut RegisterFile,
        memory: &mut dyn MemoryReader,
        register: DwarfRegister,
        rule: &RegisterRule<usize>,
    ) -> std::result::Result<(), UnwindTermination> {
        let cfa = self.cfa;
        let value = match rule {
            RegisterRule::Undefined => {
                caller.remove(register);
                return Ok(());
            }
            RegisterRule::SameValue => self
                .current
                .get(register)
                .ok_or_else(|| register_unavailable(register))?,
            RegisterRule::Offset(offset) => {
                let address =
                    VirtualAddress::new(checked_add(cfa.get(), *offset).ok_or_else(|| {
                        UnwindTermination::InvalidCaller {
                            description: "saved-register address overflow".into(),
                        }
                    })?);
                memory
                    .read_u64(address)
                    .ok_or(UnwindTermination::MemoryReadFailed { address })?
            }
            RegisterRule::ValOffset(offset) => {
                checked_add(cfa.get(), *offset).ok_or_else(|| UnwindTermination::InvalidCaller {
                    description: "register value overflow".into(),
                })?
            }
            RegisterRule::Register(source) => self
                .current
                .get(DwarfRegister::from(*source))
                .ok_or_else(|| register_unavailable(DwarfRegister::from(*source)))?,
            RegisterRule::Constant(value) => *value,
            RegisterRule::Expression(expression) => match self.evaluate(expression, memory)? {
                Evaluated::Address(address) => {
                    let address = VirtualAddress::new(address);
                    memory
                        .read_u64(address)
                        .ok_or(UnwindTermination::MemoryReadFailed { address })?
                }
                Evaluated::Value(_) => {
                    return Err(UnwindTermination::CorruptUnwindInfo {
                        description: "register expression: a value where a saved \
                                          register's address belongs"
                            .into(),
                    });
                }
            },
            RegisterRule::ValExpression(expression) => match self.evaluate(expression, memory)? {
                Evaluated::Address(value) | Evaluated::Value(value) => value,
            },
            RegisterRule::Architectural => {
                if register == crate::unwind::aarch64::RA_SIGN_STATE {
                    caller.set(register, 1);
                    return Ok(());
                }
                return Err(UnwindTermination::UnsupportedUnwindInfo {
                    feature: "architectural register rule".into(),
                });
            }
        };

        caller.set(register, value);
        Ok(())
    }

    fn evaluate(
        &self,
        expression: &UnwindExpression<usize>,
        memory: &mut dyn MemoryReader,
    ) -> std::result::Result<Evaluated, UnwindTermination> {
        evaluate_unwind_expression(
            expression,
            self.section,
            self.encoding,
            self.current,
            memory,
            Some(self.cfa.get()),
            "register",
        )
    }
}

pub(in crate::debug_info::dwarf) fn register_unavailable(
    register: DwarfRegister,
) -> UnwindTermination {
    UnwindTermination::RegisterUnavailable {
        register: format!("DWARF register {register}").into(),
    }
}

pub(in crate::debug_info::dwarf) const fn checked_add(value: u64, offset: i64) -> Option<u64> {
    if offset < 0 {
        value.checked_sub(offset.unsigned_abs())
    } else {
        value.checked_add(offset.unsigned_abs())
    }
}

pub(in crate::debug_info::dwarf) fn cfi_error(
    error: gimli::Error,
    address: ImageAddress,
) -> UnwindTermination {
    if error == gimli::Error::NoUnwindInfoForAddress {
        UnwindTermination::NoUnwindInfo {
            address: VirtualAddress::new(address.get()),
        }
    } else {
        UnwindTermination::CorruptUnwindInfo {
            description: error.to_string().into(),
        }
    }
}
