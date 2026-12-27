//! Classifies CPython interpreter and `asyncio` machinery functions into
//! [`CodeRole::Interpreter`].

use crate::layout::{EVALUATION_LOOP, TAIL_CALL_PREFIX};
use microscope_core::CodeRole;
use microscope_core::demangle::split_from;

const CPYTHON_MACHINERY: [&str; 87] = [
    EVALUATION_LOOP,
    "_PyEval_EvalFrame",
    "_PyEval_Vector",
    "PyEval_EvalCode",
    "PyEval_EvalCodeEx",
    "_PyEval_EvalFrameDefault_impl",
    "_PyFunction_Vectorcall",
    "_PyObject_VectorcallTstate",
    "PyObject_Vectorcall",
    "PyObject_VectorcallDict",
    "_PyObject_VectorcallDictTstate",
    "_PyObject_FastCallDictTstate",
    "PyObject_VectorcallMethod",
    "_PyObject_Call",
    "PyObject_Call",
    "_PyObject_Call_Prepend",
    "_PyObject_MakeTpCall",
    "_PyVectorcall_Call",
    "PyVectorcall_Call",
    "PyObject_CallOneArg",
    "PyObject_CallNoArgs",
    "_PyObject_CallNoArgs",
    "PyObject_CallObject",
    "PyObject_CallFunctionObjArgs",
    "PyObject_CallMethodObjArgs",
    "object_vacall",
    "method_vectorcall",
    "method_vectorcall_FASTCALL",
    "method_vectorcall_FASTCALL_KEYWORDS",
    "method_vectorcall_FASTCALL_KEYWORDS_METHOD",
    "method_vectorcall_NOARGS",
    "method_vectorcall_O",
    "method_vectorcall_VARARGS",
    "method_vectorcall_VARARGS_KEYWORDS",
    "cfunction_call",
    "cfunction_vectorcall_FASTCALL",
    "cfunction_vectorcall_FASTCALL_KEYWORDS",
    "cfunction_vectorcall_FASTCALL_KEYWORDS_METHOD",
    "cfunction_vectorcall_NOARGS",
    "cfunction_vectorcall_O",
    "slot_tp_call",
    "vectorcall_method",
    "vectorcall_unbound",
    "call_unbound",
    "call_unbound_noarg",
    "PyIter_Send",
    "PyGen_am_send",
    "gen_send",
    "gen_send_ex",
    "gen_send_ex2",
    "gen_iternext",
    "context_run",
    "thread_run",
    "pythread_wrapper",
    "Py_BytesMain",
    "Py_RunMain",
    "pymain_main",
    "pymain_run_python",
    "pymain_run_file",
    "pymain_run_file_obj",
    "pymain_run_module",
    "pymain_run_command",
    "_PyRun_SimpleFileObject",
    "_PyRun_AnyFileObject",
    "PyRun_AnyFileExFlags",
    "PyRun_SimpleFileExFlags",
    "pyrun_file",
    "run_mod",
    "run_eval_code_obj",
    "PyRun_StringFlags",
    "call_one_instrument",
    "call_instrumentation_vector",
    "call_instrumentation_vector_protected",
    "_Py_call_instrumentation",
    "_Py_call_instrumentation_arg",
    "_Py_call_instrumentation_2args",
    "_Py_call_instrumentation_jump",
    "_Py_call_instrumentation_exc2",
    "_Py_call_instrumentation_line",
    "_Py_call_instrumentation_instruction",
    "do_monitor_exc",
    "monitor_raise",
    "monitor_reraise",
    "monitor_unwind",
    "monitor_handled",
    "monitor_throw",
    "_PyEval_MonitorRaise",
];

#[must_use]
pub fn cpython_role(name: &str) -> Option<CodeRole> {
    let name = split_from(name);
    (CPYTHON_MACHINERY.contains(&name) || name.starts_with(TAIL_CALL_PREFIX))
        .then_some(CodeRole::Interpreter)
}

const ASYNCIO_MACHINERY: [&str; 6] = [
    "task_step",
    "task_step_impl",
    "task_step_handle_result_impl",
    "task_wakeup",
    "task_wakeup_lock_held",
    "TaskStepMethWrapper_call",
];

#[must_use]
pub fn asyncio_role(name: &str) -> Option<CodeRole> {
    ASYNCIO_MACHINERY
        .contains(&split_from(name))
        .then_some(CodeRole::Interpreter)
}

#[cfg(test)]
mod tests {
    use super::{asyncio_role, cpython_role};
    use microscope_core::CodeRole;

    #[test]
    fn cpythons_evaluation_machinery_is_the_interpreters() {
        for name in [
            "_PyEval_EvalFrameDefault",
            "_PyEval_EvalFrameDefault.cold",
            "PyObject_Vectorcall",
            "cfunction_vectorcall_O",
            "method_vectorcall",
            "thread_run",
            "Py_RunMain",
            "_TAIL_CALL_CALL",
            "_TAIL_CALL_CALL_BUILTIN_FAST.warm",
            "PyGen_am_send.lto_priv.0",
            "call_one_instrument.llvm.4202081695392425352",
            "_Py_call_instrumentation_line.llvm.99",
        ] {
            assert_eq!(cpython_role(name), Some(CodeRole::Interpreter), "{name}");
        }

        for name in [
            "time_sleep",
            "pysleep",
            "builtin_exec",
            "main",
            "_PyEval_Vector2",
        ] {
            assert_eq!(cpython_role(name), None, "{name}");
        }
    }

    #[test]
    fn asyncios_task_stepping_is_the_interpreters() {
        for name in [
            "task_step",
            "task_step_impl.isra.0",
            "TaskStepMethWrapper_call",
        ] {
            assert_eq!(asyncio_role(name), Some(CodeRole::Interpreter), "{name}");
        }

        for name in ["future_set_result", "_asyncio_Future_result", "task_step_x"] {
            assert_eq!(asyncio_role(name), None, "{name}");
        }
    }
}
