import sys

if sys.version_info < (3, 12):
    raise RuntimeError("microscope's monitoring transport requires CPython 3.12 or later")

import atexit as _atexit
import builtins as _builtins
import ctypes
import gc
import json
import select as _select_mod
import time as _time_mod
import _thread
import _weakref
from os import (
    O_CLOEXEC as _O_CLOEXEC,
    O_NONBLOCK as _O_NONBLOCK,
    O_RDONLY as _O_RDONLY,
    close as _os_close,
    getpid as _getpid,
    open as _os_open,
    pipe as _os_pipe,
    read as _os_read,
    register_at_fork as _register_at_fork,
    set_blocking as _os_set_blocking,
    write as _os_write,
)
from os.path import (
    abspath as _os_abspath,
    dirname as _os_dirname,
    exists as _os_exists,
    isfile as _os_isfile,
    join as _os_join,
    realpath as _os_realpath,
)
from types import FunctionType as _FUNCTION, ModuleType as _MODULE
from types import TracebackType as _TRACEBACK

_getframe = sys._getframe
_is_finalizing = sys.is_finalizing
_select = _select_mod.select
_poll = getattr(_select_mod, 'poll', None)
_POLLIN = getattr(_select_mod, 'POLLIN', 1)
_sleep = _time_mod.sleep
_monotonic = _time_mod.monotonic


def _wait_readable(fds, timeout_ms):
    if _poll is not None:
        poller = _poll()
        for fd in fds:
            poller.register(fd, _POLLIN)
        return [fd for fd, _ in poller.poll(timeout_ms)]
    ready, _, _ = _select(fds, [], [], None if timeout_ms is None else timeout_ms / 1000.0)
    return ready


CODE = type(_wait_readable.__code__)

monitoring = sys.monitoring
events = monitoring.events
_DISABLE = monitoring.DISABLE

# Companion-library shared memory ABI (must match Rust `hook_abi.rs` and `agent.rs`).
CONTROL_HEADER = 32
CONTROL_CAPACITY = 65536
CONTROL_MAGIC = b'MICPYC02'
HOOK_SYMBOL = 'microscope_python_hook'
SEQUENCE_SYMBOL = 'microscope_python_sequence'
CONTROL_SYMBOL = 'microscope_python_control'
STATE_SYMBOL = 'microscope_python_state'

# Hook report event opcodes (must match Rust `agent.rs::decode`).
EVT_ARMED = 0
EVT_BREAKPOINT = 1
EVT_STEP = 2
EVT_FAILED = 3
EVT_EXCEPTION = 4
EVT_STEP_CALLS = 5
EVT_ASSIGNED = 6
EVT_EVALUATED = 7
EVT_STEP_RETURNED = 8
EVT_LOG_BATCH = 9
EVT_MANAGED_HITS = 10
EVT_BINDINGS = 11
EVT_PAUSED = 12

# Failure reasons for EVT_FAILED (must match Rust `agent.rs::Failure`).
FAIL_TOOL_EXHAUSTED = 1
FAIL_CONFIGURATION = 2
FAIL_CLEANUP = 3
FAIL_INITIALIZATION = 4
FAIL_REENTRY = 5
FAIL_INTERRUPTED = 6

# Step status codes for EVT_STEP (must match Rust `agent.rs::StepLoss`).
STEP_STATUS_DONE = 0
STEP_LOSS_FRAME = 1
STEP_LOSS_LATE = 2

# Assignment status codes for EVT_ASSIGNED (must match Rust `agent.rs::AssignmentFailure`).
ASSIGN_STATUS_OK = 0
ASSIGN_ERR_FRAME = 1
ASSIGN_ERR_OBJECT = 2
ASSIGN_ERR_REFUSED = 3

LOCAL = ("LINE", "PY_START", "PY_RESUME", "PY_RETURN", "PY_YIELD")
OTHER = ("RAISE", "PY_UNWIND", "PY_THROW")
STEPPING = ("INSTRUCTION", "CALL", "JUMP")

INTO, OVER, OUT, BACK, NATIVE_INTO, NATIVE_OVER, NATIVE_OUT = 0, 1, 2, 3, 4, 5, 6
_NATIVE_STEPS = (NATIVE_INTO, NATIVE_OVER, NATIVE_OUT)
FRAME, CALLER, THREAD, DONE = 0, 1, 2, 3
SUSPENDS = 0x80 | 0x100 | 0x200

ASSIGNED = ("int", "float", "bool", "str", "none", "object")
_SINGLETONS = (None, True, False)
_MISSING = object()

RAISED, UNCAUGHT, USER_UNCAUGHT = 1, 2, 4
MAX_TEXT = 1000
_LOG_BATCH_LIMIT = 512

FREE_THREADED = 't' in sys.abiflags
_objects = gc.get_objects

# Module-level lock and hook remain direct module attributes so tests can
# swap `agent.hook` or wrap `agent.lock` cleanly.
lock = _bootstrap_lock
hook = None


class CommandError(ValueError):
    """A malformed debugger request, distinct from an interrupted decoder."""


class _Probe:
    __slots__ = (
        'event',
        'kind',
        'number',
        'path',
        'line',
        'qualname',
        'condition',
        'hit_condition',
        'log_message',
        'init_hits',
        'extended',
        '_key',
    )

    def __init__(
        self,
        event,
        kind,
        number,
        path,
        line,
        qualname,
        condition=None,
        hit_condition=None,
        log_message=None,
        init_hits=0,
        extended=False,
        key=None,
    ):
        self.event = event
        self.kind = kind
        self.number = number
        self.path = path
        self.line = line
        self.qualname = qualname
        self.condition = condition
        self.hit_condition = hit_condition
        self.log_message = log_message
        self.init_hits = init_hits
        self.extended = extended
        if key is None:
            if extended:
                self._key = (
                    event, kind, number, path, line, qualname,
                    condition, hit_condition, log_message, init_hits,
                )
            else:
                self._key = (event, kind, number, path, line, qualname)
        else:
            self._key = key

    def __eq__(self, other):
        if type(other) is _Probe:
            return self._key == other._key
        if type(other) is tuple:
            return self._key == other
        return NotImplemented

    def __hash__(self):
        return hash(self._key)


class _CompiledProbe:
    __slots__ = ('cond_code', 'cond_err', 'hit_cond', 'log_segments')

    def __init__(self, cond_code, cond_err, hit_cond, log_segments):
        self.cond_code = cond_code
        self.cond_err = cond_err
        self.hit_cond = hit_cond
        self.log_segments = log_segments


class _Snap:
    __slots__ = (
        'generation',
        'tool',
        'probes',
        'step_active',
        'raising',
        'has_assign',
        'line_by_num',
        'func_probes',
        'other_probes',
        'has_local',
        'compiled',
    )

    def __init__(
        self,
        generation,
        tool,
        probes,
        step_active,
        raising,
        has_assign,
        line_by_num,
        func_probes,
        other_probes,
        has_local,
        compiled,
    ):
        self.generation = generation
        self.tool = tool
        self.probes = probes
        self.step_active = step_active
        self.raising = raising
        self.has_assign = has_assign
        self.line_by_num = line_by_num
        self.func_probes = func_probes
        self.other_probes = other_probes
        self.has_local = has_local
        self.compiled = compiled


class _Step(tuple):
    __slots__ = ()

    def __new__(cls, number, kind, thread, depth, code_id, library):
        return tuple.__new__(cls, (number, kind, thread, depth, code_id, library))

    @property
    def number(self):
        return self[0]

    @property
    def kind(self):
        return self[1]

    @property
    def thread(self):
        return self[2]

    @property
    def depth(self):
        return self[3]

    @property
    def code_id(self):
        return self[4]

    @property
    def library(self):
        """Whether the step may stop in the standard library."""
        return self[5]

    def with_kind(self, kind):
        return _Step(self[0], kind, *self[2:])

    def in_library(self):
        return _Step(*self[:5], 1)


class _Stepping:
    __slots__ = ('phase', 'frame')

    def __init__(self, phase, frame=None):
        self.phase = phase
        self.frame = frame

    def __getitem__(self, index):
        return self.phase if index == 0 else self.frame


class _StepWatch:
    __slots__ = ('code', 'mask')

    def __init__(self, code, mask):
        self.code = code
        self.mask = mask


class _Assignment:
    __slots__ = ('number', 'thread', 'depth', 'code_id', 'name', 'value')

    def __init__(self, number, thread, depth, code_id, name, value):
        self.number = number
        self.thread = thread
        self.depth = depth
        self.code_id = code_id
        self.name = name
        self.value = value


class _EvalReq:
    __slots__ = ('number', 'thread', 'depth', 'code_id', 'expr')

    def __init__(self, number, thread, depth, code_id, expr):
        self.number = number
        self.thread = thread
        self.depth = depth
        self.code_id = code_id
        self.expr = expr


class _Transport:
    __slots__ = ('native', 'hook', 'control', 'sequence', 'state', 'wake_fd')

    def __init__(self, native, report_hook, control, sequence, state, wake_fd):
        self.native = native
        self.hook = report_hook
        self.control = control
        self.sequence = sequence
        self.state = state
        self.wake_fd = wake_fd


class _AgentState:
    __slots__ = (
        'tool',
        'generation',
        'acked_gen',
        'probes',
        'library',
        'owner',
        'configured_in',
        'control',
        'sequence',
        'shm_state',
        'wake_fd',
        'cmd_stop_r',
        'cmd_stop_w',
        'cmd_done',
        'cmd_tid',
        'recursion_skips',
        'compiled',
        'hit_counts',
        'probe_keys',
        'hits_lock',
        'log_lock',
        'log_queue',
        'line_tables',
        'mod_cache',
        'mod_cache_len',
        'effective_line',
        'file_lines',
        'complete_files',
        'reported_bindings',
        'binding_lock',
        'binding_flush_lock',
        'binding_queue',
        'snap',
        'local',
        'discovered',
        'resolved',
        'cwd_paths',
        'step',
        'step_generation',
        'stepping',
        'stepped',
        'pause_requested',
        'assignment',
        'assigned',
        'eval_req',
        'eval_done',
        'step_return',
        'kept',
        'raising',
        'exc_filter',
        'exc_filter_names',
        'exc_tables',
        'bootstrap_code',
    )

    def __init__(self):
        self.tool = None
        self.generation = -1
        self.acked_gen = -1
        self.probes = ()
        self.library = None
        self.owner = None
        self.configured_in = None
        self.control = None
        self.sequence = None
        self.shm_state = None
        self.wake_fd = None
        self.cmd_stop_r = None
        self.cmd_stop_w = None
        self.cmd_done = None
        self.cmd_tid = 0
        self.recursion_skips = 0
        self.compiled = {}
        self.hit_counts = {}
        self.probe_keys = {}
        self.hits_lock = _thread.allocate_lock()
        self.log_lock = _thread.allocate_lock()
        self.log_queue = []
        self.line_tables = {}
        self.mod_cache = {}
        self.mod_cache_len = 0
        self.effective_line = {}
        self.file_lines = {}
        self.complete_files = set()
        self.reported_bindings = {}
        self.binding_lock = _thread.allocate_lock()
        self.binding_flush_lock = _thread.allocate_lock()
        self.binding_queue = []
        self.snap = _Snap(-1, None, (), False, 0, False, {}, (), (), False, {})
        self.local = _thread._local()
        self.discovered = {}
        self.resolved = {}
        self.cwd_paths = {}
        self.step = None
        self.step_generation = None
        self.stepping = None
        self.stepped = None
        self.pause_requested = False
        self.assignment = None
        self.assigned = 0
        self.eval_req = None
        self.eval_done = 0
        self.step_return = None
        self.kept = []
        self.raising = 0
        self.exc_filter = None
        self.exc_filter_names = None
        self.exc_tables = {}
        self.bootstrap_code = None


_agent_state = _AgentState()


def _internal_call(fn, *args, **kwargs):
    local = _agent_state.local
    depth = getattr(local, 'internal', 0)
    local.internal = depth + 1
    try:
        return fn(*args, **kwargs)
    finally:
        local.internal = depth


def _abspath(path):
    return _internal_call(_os_abspath, path)


def _dirname(path):
    return _internal_call(_os_dirname, path)


def _exists(path):
    return _internal_call(_os_exists, path)


def _isfile(path):
    return _internal_call(_os_isfile, path)


def _join(path, *paths):
    return _internal_call(_os_join, path, *paths)


def _realpath(path):
    return _internal_call(_os_realpath, path)


def _json_dumps(value):
    return _internal_call(json.dumps, value)


def _json_loads(text, **kwargs):
    return _internal_call(json.loads, text, **kwargs)


def _pydll(path):
    return _internal_call(ctypes.PyDLL, path)

_STATE_ALIASES = {
    'tool': 'tool',
    'generation': 'generation',
    'probes': 'probes',
    '_owner': 'owner',
    '_control': 'control',
    '_sequence': 'sequence',
    '_state': 'shm_state',
    '_wake_fd': 'wake_fd',
    '_snap': 'snap',
    'discovered': 'discovered',
    'step': 'step',
    'stepping': 'stepping',
    'assigned': 'assigned',
    'raising': 'raising',
}


def __getattr__(name):
    attr = _STATE_ALIASES.get(name)
    if attr is not None:
        return getattr(_agent_state, attr)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")


_main_ident = getattr(_thread, '_get_main_thread_ident', None)
if _main_ident is None:
    _MAIN = getattr(sys.modules.get('_microscope_bootstrap'), 'main', None)
    if type(_MAIN) is not int:
        raise RuntimeError("microscope's agent needs its launch bootstrap on CPython 3.12")

    def _main_ident():
        return _MAIN
