//! V8 symbol role classification for `ModuleImage` augmentation.

use microscope_core::CodeRole;
use microscope_core::demangle::split_from;

const V8_INTERPRETER: [&str; 2] = [
    "Builtins_InterpreterEntryTrampoline",
    "Builtins_InterpreterEntryTrampolineForProfiling",
];

#[must_use]
pub fn v8_role(name: &str) -> Option<CodeRole> {
    V8_INTERPRETER
        .contains(&split_from(name))
        .then_some(CodeRole::Interpreter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v8s_interpreter_entry_is_the_interpreters() {
        assert_eq!(
            v8_role("Builtins_InterpreterEntryTrampoline"),
            Some(CodeRole::Interpreter)
        );
        assert_eq!(
            v8_role("Builtins_InterpreterEntryTrampolineForProfiling"),
            Some(CodeRole::Interpreter)
        );
        for name in ["Builtins_JSEntry", "Builtins_InterpreterPushArgsThenCall"] {
            assert_eq!(v8_role(name), None, "{name}");
        }
    }
}
