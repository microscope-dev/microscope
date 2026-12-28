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
    abspath as _abspath,
    dirname as _dirname,
    exists as _exists,
    isfile as _isfile,
    join as _join,
    realpath as _realpath,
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
    ready, _, _ = _select(fds, [], [], timeout_ms / 1000.0)
    return ready

monitoring = sys.monitoring
events = monitoring.events
_DISABLE = monitoring.DISABLE
tool = None
generation = -1
_acked_gen = -1
probes = ()
hook = None
_library = None
_owner = None
_configured_in = None
_control = None
_sequence = None
_state = None
_wake_fd = None
_cmd_stop_r = None
_cmd_stop_w = None
_cmd_done = None
_cmd_tid = [0]
_recursion_skips = 0
_compiled = {}
_hit_counts = {}
_probe_keys = {}
_hits_lock = _thread.allocate_lock()
_log_lock = _thread.allocate_lock()
_log_queue = []
_line_tables = {}
_mod_cache = {}
_mod_cache_len = [0]
_effective_line = {}
_file_lines = {}
_complete_files = set()
_reported_bindings = {}
_binding_lock = _thread.allocate_lock()
_binding_queue = []
_LOG_BATCH_LIMIT = 512
_snap = (-1, None, (), False, 0, False, {}, (), (), False, {})
_local = _thread._local()
CONTROL_HEADER = 32
CONTROL_CAPACITY = 65536
CONTROL_MAGIC = b'MICPYC02'
discovered = {}

resolved = {}
_cwd_paths = {}

FREE_THREADED = 't' in sys.abiflags
_objects = gc.get_objects


lock = _bootstrap_lock


LOCAL = ("LINE", "PY_START", "PY_RESUME", "PY_RETURN", "PY_YIELD")
OTHER = ("RAISE", "PY_UNWIND", "PY_THROW")


STEPPING = ("INSTRUCTION", "CALL", "JUMP")

step = None


step_generation = None


stepping = None

stepped = None
INTO, OVER, OUT, BACK, NATIVE_INTO, NATIVE_OVER, NATIVE_OUT = 0, 1, 2, 3, 4, 5, 6
_NATIVE_STEPS = (NATIVE_INTO, NATIVE_OVER, NATIVE_OUT)
_pause_requested = False
FRAME, CALLER, THREAD, DONE = 0, 1, 2, 3


SUSPENDS = 0x80 | 0x100 | 0x200


assignment = None
assigned = 0
eval_req = None
eval_done = 0
_step_return = None
_kept = []

ASSIGNED = ("int", "float", "bool", "str", "none", "object")
_SINGLETONS = (None, True, False)
_MISSING = object()

raising = 0
_exc_filter = None
_exc_filter_names = None
_exc_tables = {}
RAISED, UNCAUGHT, USER_UNCAUGHT = 1, 2, 4

def _build_stdlib_dirs():
    dirs = set()
    os_mod = sys.modules.get('os')
    os_file = dict.get(os_mod.__dict__, '__file__') if type(os_mod) is _MODULE else None
    if type(os_file) is str and os_file:
        d = _dirname(os_file)
        if d:
            dirs.add(d.rstrip('/') + '/')
            try:
                dirs.add(_realpath(d).rstrip('/') + '/')
            except (OSError, ValueError):
                pass
    for prefix in (getattr(sys, 'base_prefix', None), getattr(sys, 'prefix', None)):
        if type(prefix) is str and prefix:
            ver = f'python{sys.version_info[0]}.{sys.version_info[1]}'
            for sub in (f'lib/{ver}', f'lib/{ver}t', 'Lib'):
                cand = _join(prefix, sub)
                if _exists(cand):
                    dirs.add(cand.rstrip('/') + '/')
                    try:
                        dirs.add(_realpath(cand).rstrip('/') + '/')
                    except (OSError, ValueError):
                        pass
    return tuple(dirs)

_STDLIB_DIRS = _build_stdlib_dirs()

_os_errno = OSError.__dict__.get('errno')
_os_strerror = OSError.__dict__.get('strerror')
_os_filename = OSError.__dict__.get('filename')
_os_filename2 = OSError.__dict__.get('filename2')
_eg_cls = getattr(_builtins, 'BaseExceptionGroup', None)
_eg_message = _eg_cls.__dict__.get('message') if _eg_cls is not None else None
_eg_exceptions = _eg_cls.__dict__.get('exceptions') if _eg_cls is not None else None

MAX_TEXT = 1000

_args = BaseException.__dict__['args'].__get__
_traceback = BaseException.__dict__['__traceback__'].__get__
_qualname = type.__dict__['__qualname__'].__get__
_module = type.__dict__['__module__'].__get__
_mro = type.__dict__['__mro__'].__get__
_namespace = type.__dict__['__dict__'].__get__
_BASE_STR = BaseException.__dict__['__str__']
_KEY_STR = KeyError.__dict__['__str__']

_BUILTIN = type(len)
_METHOD = type(list.append)
_bound_to = _BUILTIN.__dict__['__self__'].__get__
_objclass = _METHOD.__dict__['__objclass__'].__get__


_bootstrap = None
_main_ident = getattr(_thread, '_get_main_thread_ident', None)
if _main_ident is None:

    _MAIN = getattr(sys.modules.get('_microscope_bootstrap'), 'main', None)
    if type(_MAIN) is not int:
        raise RuntimeError("microscope's agent needs its launch bootstrap on CPython 3.12")

    def _main_ident():
        return _MAIN


class CommandError(ValueError):
    """A malformed debugger request, distinct from an interrupted decoder."""


def _module_name_for(code):
    filename = code.co_filename
    if not filename or filename.startswith('<'):
        return None
    modules = sys.modules
    if len(modules) != _mod_cache_len[0]:
        _mod_cache.clear()
        for mod_name, mod in tuple(modules.items()):
            if type(mod) is _MODULE:
                mod_file = dict.get(mod.__dict__, '__file__')
                if type(mod_file) is str and mod_file:
                    _mod_cache[mod_file] = mod_name
        _mod_cache_len[0] = len(modules)
    found = _mod_cache.get(filename)
    if found is not None:
        return found
    try:
        real = _realpath(filename)
        for mod_file, mod_name in tuple(_mod_cache.items()):
            if mod_file == real or _realpath(mod_file) == real:
                _mod_cache[filename] = mod_name
                return mod_name
    except (OSError, ValueError):
        pass
    return None


def _qualname_matches(wanted, code):
    qual = code.co_qualname
    if wanted == qual or qual.endswith('.' + wanted):
        return True
    if '.' in wanted:
        mod = _module_name_for(code)
        if mod:
            full = mod + '.' + qual
            if wanted == full or full.endswith('.' + wanted):
                return True
    return False


def matches(probe, code):
    return (id(code) not in INTERNAL
            and (not probe[3] or same_file(probe[3], code.co_filename))
            and (not probe[5] or _qualname_matches(probe[5], code)))


def _prefer_cwd(path):
    if not path or path[0] == '/':
        return path
    cached = _cwd_paths.get(path)
    if cached is not None:
        return cached
    try:
        candidate = _abspath(path)
        chosen = _realpath(candidate) if _isfile(candidate) else path
    except (OSError, ValueError):
        chosen = path
    _cwd_paths[path] = chosen
    return chosen


def same_file(path, filename):
    path = _prefer_cwd(path)
    if filename == path:
        return True
    if path[0] != '/':
        return filename.endswith('/' + path)
    if filename.startswith('<') or filename.rpartition('/')[2] != path.rpartition('/')[2]:
        return False
    key = (path, filename)
    same = resolved.get(key)
    if same is None:
        try:
            target = filename if filename[:1] == '/' else _abspath(filename)
            same = _realpath(target) == _realpath(path)
        except (OSError, ValueError):
            same = False
        resolved[key] = same
    return same


def _find_placeholder_end(text, start):
    i = start + 1
    n = len(text)
    depth = 0
    quote = None
    while i < n:
        ch = text[i]
        if quote is not None:
            if ch == '\\' and i + 1 < n:
                i += 2
                continue
            if ch == quote:
                quote = None
        else:
            if ch in ('"', "'"):
                quote = ch
            elif ch == '{':
                depth += 1
            elif ch == '}':
                if depth == 0:
                    return i
                depth -= 1
        i += 1
    return -1


def _parse_log_template(text):
    segments = []
    literal = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == '{':
            if i + 1 < n and text[i + 1] == '{':
                literal.append('{')
                i += 2
                continue
            end = _find_placeholder_end(text, i)
            if end < 0:
                literal.append(text[i:])
                break
            if literal:
                segments.append(('t', ''.join(literal)))
                literal.clear()
            expr = text[i + 1:end].strip()
            try:
                code = compile(expr, '<logpoint>', 'eval')
                segments.append(('v', expr, code, None))
            except SyntaxError as exc:
                segments.append(('v', expr, None, f'{type(exc).__name__}: {exc}'))
            i = end + 1
        elif ch == '}' and i + 1 < n and text[i + 1] == '}':
            literal.append('}')
            i += 2
        else:
            literal.append(ch)
            i += 1
    if literal:
        segments.append(('t', ''.join(literal)))
    return tuple(segments)


def _offset_line(code, offset):
    cid = id(code)
    table = _line_tables.get(cid)
    if table is None:
        table = tuple((start, end, ln) for start, end, ln in code.co_lines() if ln is not None)
        if len(_line_tables) > 2048:
            _line_tables.clear()
        _line_tables[cid] = table
    for start, end, ln in table:
        if start <= offset < end:
            return ln
    return None


def _collect_code_lines(code, out_lines, out_codes):
    out_codes.append(code)
    for _, _, ln in code.co_lines():
        if ln is not None and ln > 0:
            out_lines.add(ln)
    for const in code.co_consts:
        if type(const) is CODE:
            _collect_code_lines(const, out_lines, out_codes)


def _ensure_complete_file_lines(filename):
    if filename in _complete_files or not filename or filename.startswith('<'):
        return
    try:
        if not _isfile(filename):
            return
        with open(filename, 'rb') as f:
            source = f.read()
        compiled = compile(source, filename, 'exec')
    except Exception:
        return
    lines_set = _file_lines.get(filename)
    if lines_set is None:
        lines_set = set()
        _file_lines[filename] = lines_set
    _collect_code_lines(compiled, lines_set, [])
    _complete_files.add(filename)


def _validate_line_probe(probe, filename, lines_set, complete):
    number = probe[2]
    req = probe[4]
    if req in lines_set:
        eff = req
        entry = (1, req, None)
    elif complete:
        slid = None
        for ln in lines_set:
            if ln > req and (slid is None or ln < slid):
                slid = ln
        if slid is not None:
            eff = slid
            entry = (2, slid, None)
        else:
            eff = None
            entry = (0, 0, f'line {req} has no executable code in {filename}')
    else:
        return False
    snap_changed = False
    if eff is not None and _effective_line.get(number) != eff:
        _effective_line[number] = eff
        snap_changed = True
    if _reported_bindings.get(number) != entry:
        _reported_bindings[number] = entry
        with _binding_lock:
            _binding_queue.append([number, entry[0], entry[1], entry[2]])
    return snap_changed


def _validate_code_bindings(code):
    filename = code.co_filename
    lines_set = _file_lines.get(filename)
    if lines_set is None:
        lines_set = set()
        _file_lines[filename] = lines_set
    nested_codes = []
    _collect_code_lines(code, lines_set, nested_codes)
    if code.co_name == '<module>':
        _complete_files.add(filename)
    snap_changed = False
    for probe in probes:
        if len(probe) != 10:
            continue
        number = probe[2]
        ev = probe[0]
        if ev == 'LINE' and probe[4] > 0 and probe[3] and same_file(probe[3], filename):
            if filename not in _complete_files and probe[4] not in lines_set:
                _ensure_complete_file_lines(filename)
            if _validate_line_probe(probe, filename, lines_set, filename in _complete_files):
                snap_changed = True
        elif ev == 'PY_START' and probe[5]:
            for nc in nested_codes:
                if matches(probe, nc):
                    ln = nc.co_firstlineno if type(nc.co_firstlineno) is int and nc.co_firstlineno > 0 else 0
                    entry = (1, ln, None)
                    if _reported_bindings.get(number) != entry:
                        _reported_bindings[number] = entry
                        with _binding_lock:
                            _binding_queue.append([number, 1, ln, None])
                    break
    if snap_changed:
        _refresh_snap()


def _validate_known_files():
    snap_changed = False
    for probe in probes:
        if len(probe) != 10 or probe[2] in _reported_bindings:
            continue
        ev = probe[0]
        if ev == 'LINE' and probe[4] > 0 and probe[3]:
            matched_file = None
            for filename in tuple(_file_lines):
                if same_file(probe[3], filename):
                    matched_file = filename
                    break
            if matched_file is None:
                for mod in tuple(sys.modules.values()):
                    if type(mod) is _MODULE:
                        mod_file = dict.get(mod.__dict__, '__file__')
                        if type(mod_file) is str and mod_file and same_file(probe[3], mod_file):
                            matched_file = mod_file
                            break
            if matched_file is not None:
                lines_set = _file_lines.get(matched_file)
                if matched_file not in _complete_files and (lines_set is None or probe[4] not in lines_set):
                    _ensure_complete_file_lines(matched_file)
                    lines_set = _file_lines.get(matched_file)
                if lines_set is not None and _validate_line_probe(
                        probe, matched_file, lines_set, matched_file in _complete_files):
                    snap_changed = True
        elif ev == 'PY_START' and probe[5]:
            number = probe[2]
            for mod in tuple(sys.modules.values()):
                if type(mod) is not _MODULE:
                    continue
                found = False
                for val in tuple(mod.__dict__.values()):
                    if type(val) is _FUNCTION and matches(probe, val.__code__):
                        ln = val.__code__.co_firstlineno
                        ln = ln if type(ln) is int and ln > 0 else 0
                        entry = (1, ln, None)
                        _reported_bindings[number] = entry
                        with _binding_lock:
                            _binding_queue.append([number, 1, ln, None])
                        found = True
                        break
                    if type(val) is type:
                        for attr in tuple(val.__dict__.values()):
                            fn = attr
                            if isinstance(attr, (classmethod, staticmethod)):
                                fn = attr.__func__
                            elif isinstance(attr, property):
                                fn = attr.fget
                            if type(fn) is _FUNCTION and matches(probe, fn.__code__):
                                ln = fn.__code__.co_firstlineno
                                ln = ln if type(ln) is int and ln > 0 else 0
                                entry = (1, ln, None)
                                _reported_bindings[number] = entry
                                with _binding_lock:
                                    _binding_queue.append([number, 1, ln, None])
                                found = True
                                break
                        if found:
                            break
                if found:
                    break
    if snap_changed:
        _refresh_snap()


def _flush_bindings():
    with _binding_lock:
        if not _binding_queue:
            return
        batch = _binding_queue[:]
        _binding_queue.clear()
    report_hook = hook
    if report_hook is None or (_state is not None and _state[0] == 0xffffffff):
        return
    try:
        data = json.dumps(batch).encode('utf-8', 'backslashreplace')
        if not data:
            return
        buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
        report_hook(11, len(data), ctypes.addressof(buf))
    except Exception:
        pass


def _flush_logs():
    with _log_lock:
        if not _log_queue:
            return
        batch = _log_queue[:]
        _log_queue.clear()
    report_hook = hook
    if report_hook is None or (_state is not None and _state[0] == 0xffffffff):
        return
    try:
        data = json.dumps(batch).encode('utf-8', 'backslashreplace')
        if not data:
            return
        buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
        report_hook(9, len(data), ctypes.addressof(buf))
    except Exception:
        pass


def _eval_condition(code_obj, cond_err, code, frame):
    if cond_err is not None:
        return True, cond_err
    if code_obj is None:
        return True, None
    was_eval = getattr(_local, 'evaluating', False)
    _local.evaluating = True
    try:
        result = eval(code_obj, frame.f_globals, frame.f_locals)
        return bool(result), None
    except NameError as exc:
        if getattr(exc, 'name', None) in code.co_varnames:
            return False, None
        return True, f'{type(exc).__name__}: {exc}'
    except Exception as exc:
        return True, f'{type(exc).__name__}: {exc}'
    finally:
        _local.evaluating = was_eval


def _format_log_segments(segments, frame):
    parts = []
    was_eval = getattr(_local, 'evaluating', False)
    _local.evaluating = True
    try:
        f_globals = frame.f_globals
        f_locals = frame.f_locals
        for seg in segments:
            if seg[0] == 't':
                parts.append(['t', seg[1]])
            else:
                _, expr_text, compiled, err = seg
                if err is not None:
                    parts.append(['e', expr_text, err])
                    continue
                try:
                    val = eval(compiled, f_globals, f_locals)
                    if type(val) is int and -9223372036854775808 <= val <= 9223372036854775807:
                        parts.append(['i', expr_text, val])
                    else:
                        text = repr(val)
                        if len(text) > 500:
                            text = text[:500] + '…'
                        parts.append(['v', expr_text, type(val).__name__, text])
                except Exception as exc:
                    parts.append(['e', expr_text, f'{type(exc).__name__}: {exc}'])
    finally:
        _local.evaluating = was_eval
    return parts


def _eval_extended_probes(probes_list, code, frame, compiled_map):
    managed_hits = []
    should_flush = False
    for probe in probes_list:
        number = probe[2]
        entry = compiled_map.get(number)
        if entry is None:
            continue
        cond_code, cond_err, hit_cond, log_segments = entry
        passed, err = _eval_condition(cond_code, cond_err, code, frame)
        if not passed:
            continue
        with _hits_lock:
            count = _hit_counts.get(number, 0) + 1
            _hit_counts[number] = count
        if err is not None:
            managed_hits.append([number, count, err])
            continue
        if hit_cond is not None:
            op, target = hit_cond
            if op == '==':
                met = count == target
            elif op == '!=':
                met = count != target
            elif op == '<':
                met = count < target
            elif op == '<=':
                met = count <= target
            elif op == '>':
                met = count > target
            elif op == '>=':
                met = count >= target
            else:
                met = target > 0 and count % target == 0
            if not met:
                continue
        if log_segments is not None:
            formatted = _format_log_segments(log_segments, frame)
            with _log_lock:
                _log_queue.append([number, count, formatted])
                if len(_log_queue) >= _LOG_BATCH_LIMIT:
                    should_flush = True
        else:
            managed_hits.append([number, count, None])
    return managed_hits, should_flush


def _pack_managed_hits(managed_hits):
    data = json.dumps(managed_hits).encode('utf-8', 'backslashreplace')
    buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
    numbers = tuple(hit[0] for hit in managed_hits)
    return (10, len(data), ctypes.addressof(buf), (buf, numbers))


def _refresh_snap():
    global _snap
    line_by_num = {}
    func_probes = []
    other_probes = []
    has_local = False
    for probe in probes:
        ev = probe[0]
        if ev in LOCAL:
            has_local = True
            if ev == 'LINE':
                ln = _effective_line.get(probe[2], probe[4])
                bucket = line_by_num.get(ln)
                line_by_num[ln] = (probe,) if bucket is None else bucket + (probe,)
            elif ev in ('PY_START', 'PY_RESUME'):
                func_probes.append(probe)
        else:
            other_probes.append(probe)
    step_active = (
        _pause_requested
        or (step is not None and (stepping is None or stepping[0] != DONE))
    )
    has_assign = (
        (assignment is not None and assignment[0] > assigned)
        or (eval_req is not None and eval_req[0] > eval_done)
    )
    _snap = (
        generation,
        tool,
        probes,
        step_active,
        raising,
        has_assign,
        line_by_num,
        tuple(func_probes),
        tuple(other_probes),
        has_local,
        dict(_compiled),
    )


def _record_stop_frame(frame):
    st = _state
    if st is None or frame is None:
        return
    line = frame.f_lineno
    st[1] = line if type(line) is int and 0 <= line < 0x100000000 else 0
    cid = id(frame.f_code)
    st[2] = cid & 0xffffffff
    st[3] = (cid >> 32) & 0xffffffff
    depth = 0
    f = frame.f_back
    while f is not None and depth < 4096:
        depth += 1
        f = f.f_back
    st[4] = depth & 0xffffffff
    st[5] = (depth >> 32) & 0xffffffff


def clear():
    global tool, probes, step, stepping, stepped, raising, _pause_requested, _step_return
    global _exc_filter, _exc_filter_names
    if tool is not None:
        if not hasattr(monitoring, 'clear_tool_id'):

            monitoring.set_events(tool, 0)
            for event in LOCAL + OTHER + STEPPING:
                monitoring.register_callback(tool, getattr(events, event), None)
            for reference in tuple(discovered.values()):
                code = reference()
                if code is not None and monitoring.get_local_events(tool, code):
                    monitoring.set_local_events(tool, code, 0)
            if stepped is not None:
                monitoring.set_local_events(tool, stepped[0], 0)
        monitoring.free_tool_id(tool)
        tool = None
    probes = ()
    step = stepping = stepped = None
    raising = 0
    _exc_filter = None
    _exc_filter_names = None
    _pause_requested = False
    _step_return = None
    discovered.clear()
    resolved.clear()
    _cwd_paths.clear()
    _compiled.clear()
    _line_tables.clear()
    _effective_line.clear()
    _reported_bindings.clear()
    with _binding_lock:
        _binding_queue.clear()
    _refresh_snap()
    assert tool is None, f"tool {tool} is still held after clearing"


def dispatch(event, code, location):
    return tuple((probe[1], probe[2], 0) for probe in probes
                 if len(probe) == 6 and probe[0] == event and matches(probe, code)
                 and (not probe[4] or (event == "LINE" and probe[4] == location)))


def _matching_extended(event, code, location):
    target_event = "LINE" if event == "JUMP" else event
    return tuple(probe for probe in probes
                 if len(probe) == 10 and probe[0] == target_event and matches(probe, code)
                 and (not probe[4] or (target_event == "LINE"
                                       and _effective_line.get(probe[2], probe[4]) == location))
                 and (event != "JUMP" or probe[6] is not None))


def together(hits):

    assert all(hit[0] in (1, 2) for hit in hits), f"hit kinds {[hit[0] for hit in hits]}"
    numbers = [number for kind, number, _ in hits if kind == 1]
    others = [hit for hit in hits if hit[0] != 1]
    if len(numbers) < 2:
        return [hit for hit in hits if hit[0] == 1] + others
    array = (ctypes.c_uint64 * len(numbers))(*numbers)
    return [(1, len(numbers), ctypes.addressof(array), array)] + others


def reported(notice):

    assert len(notice) in (3, 4), f"a notice of kind {notice[0]} has {len(notice)} fields"
    if len(notice) == 4:
        if notice[0] == 1:
            return [(1, number) for number in notice[3]]
        if notice[0] == 10:
            return [(1, number) for number in notice[3][1]]
        return []
    if notice[0] in (1, 2):
        return [notice[:2]]
    return []


def local_mask(code):

    assert tool is not None, "local events asked for without a tool"
    mask = 0
    for probe in probes:
        if probe[0] in LOCAL and matches(probe, code):
            mask |= getattr(events, probe[0])
            if probe[0] == "LINE" and len(probe) == 10 and probe[6] is not None:
                mask |= events.JUMP
    if stepped is not None and stepped[0] is code:
        mask |= stepped[1]
    return mask


def global_mask():

    assert stepping is None or step is not None, f"no step is configured, bound in {stepping[0]}"
    mask = events.PY_START | events.PY_RESUME | events.PY_THROW
    for probe in probes:
        if probe[0] in OTHER:
            mask |= getattr(events, probe[0])
    if stepping is not None and stepping[0] != DONE:
        mask |= events.PY_UNWIND
        if step[1] == INTO or stepping[0] == THREAD:
            mask |= events.LINE
    elif step is not None and step[1] == BACK and stepping is None:
        mask |= events.LINE
    elif step is not None and step[1] in _NATIVE_STEPS and stepping is None:
        mask |= events.LINE | events.PY_RETURN | events.PY_YIELD | events.PY_UNWIND
        if step[1] == NATIVE_INTO:
            mask |= events.CALL
    if _pause_requested:
        mask |= events.LINE
    if raising & (RAISED | UNCAUGHT | USER_UNCAUGHT):
        mask |= events.RAISE
    if raising & (UNCAUGHT | USER_UNCAUGHT):
        mask |= events.PY_UNWIND
    return mask


def watch(phase, frame):

    global stepped
    assert (frame is None) == (phase in (THREAD, DONE)), f"phase {phase}, framed {frame is not None}"
    stepping[0], stepping[1] = phase, frame
    previous = stepped
    stepped = None
    if phase == FRAME:
        mask = events.PY_RETURN | events.PY_YIELD
        if step[1] != OUT:
            mask |= events.LINE
        if step[1] == INTO:
            mask |= events.CALL
        stepped = (frame.f_code, mask)
    elif phase == CALLER:
        stepped = (frame.f_code, events.INSTRUCTION)
    if previous is not None and (stepped is None or previous[0] is not stepped[0]):
        monitoring.set_local_events(tool, previous[0], local_mask(previous[0]))
    if stepped is not None:
        monitoring.set_local_events(tool, stepped[0], local_mask(stepped[0]))
    monitoring.set_events(tool, global_mask())
    _refresh_snap()


def bind(frame):

    global stepping
    assert stepping is None, f"binding step {step[0]} while it is bound in phase {stepping[0]}"
    assert step[1] != BACK, f"binding step back {step[0]} to a frame"
    chain = []
    while frame is not None:
        chain.append(frame)
        frame = frame.f_back
    index = len(chain) - 1 - step[3]
    stepping = [DONE, None]
    if not 0 <= index < len(chain) or id(chain[index].f_code) != step[4]:
        _refresh_snap()
        return [(2, step[0], 1)]
    watch(FRAME, chain[index])
    return []


def waiting(frame, started, event=None):

    return assigning(frame) + evaluating_call(frame) + step_waiting(frame, started, event)


def evaluating_call(frame):
    global eval_done
    if (eval_req is None or eval_req[0] <= eval_done
            or eval_req[1] != _thread.get_native_id()):
        return []
    number, _, depth, code_id, expr = eval_req
    eval_done = number
    _refresh_snap()
    chain = []
    cur = frame
    while cur is not None:
        chain.append(cur)
        cur = cur.f_back
    index = len(chain) - 1 - depth
    if not 0 <= index < len(chain) or id(chain[index].f_code) != code_id:
        payload = [number, 0, 0, 'the frame is no longer where microscope found it', 'RuntimeError']
    else:
        target = chain[index]
        was_eval = getattr(_local, 'evaluating', False)
        _local.evaluating = True
        try:
            compiled = compile(expr, '<call>', 'eval')
            val = eval(compiled, target.f_globals, target.f_locals)
            _kept.append(val)
            try:
                text = repr(val)
            except Exception as repr_exc:
                text = f'<repr failed: {type(repr_exc).__name__}: {repr_exc}>'
            if len(text) > 2000:
                text = text[:2000] + '…'
            payload = [number, 1, id(val), text, type(val).__name__]
        except Exception as exc:
            payload = [number, 0, 0, f'{type(exc).__name__}: {exc}', type(exc).__name__]
        finally:
            _local.evaluating = was_eval
    data = json.dumps(payload).encode('utf-8', 'backslashreplace')
    buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
    return [(7, len(data), ctypes.addressof(buf), buf)]


def assigning(frame):

    global assigned
    if (assignment is None or assignment[0] <= assigned
            or assignment[1] != _thread.get_native_id()):
        return []
    number, _, depth, code, name, value = assignment
    assigned = number
    _refresh_snap()
    chain = []
    while frame is not None:
        chain.append(frame)
        frame = frame.f_back
    index = len(chain) - 1 - depth
    if not 0 <= index < len(chain) or id(chain[index].f_code) != code:
        return [(6, number, 1)]
    target = chain[index]
    given = assigned_value(target, value)
    if given is _MISSING:
        return [(6, number, 2)]
    if sys.version_info < (3, 13):
        return [(6, number, 3)]
    try:
        variables = target.f_locals
        old = variables.get(name, _MISSING)
        variables[name] = given
    except Exception:
        return [(6, number, 3)]
    if old is not _MISSING:
        _kept.append(old)
    return [(6, number, 0)]


def assigned_value(frame, value):

    kind = value[0]
    if kind == "int":
        return int(value[1])
    if kind == "float":
        return ctypes.c_double.from_buffer_copy(value[1].to_bytes(8, 'little')).value
    if kind == "bool":
        return value[1] == 1
    if kind == "str":
        return value[1]
    if kind == "none":
        return None
    assert kind == "object", f"assignment value kind {kind}"
    for candidate in _SINGLETONS:
        if id(candidate) == value[1]:
            return candidate
    for names in (frame.f_locals, frame.f_globals, frame.f_builtins):
        for candidate in names.values():
            if id(candidate) == value[1]:
                return candidate
    return _MISSING


def release():

    with lock:
        kept = _kept[:]
        _kept.clear()
    del kept


def step_waiting(frame, started, event):

    global step, stepping
    if (tool is None or step is None or stepping is not None
            or step[2] != _thread.get_native_id()):
        return []
    if step[1] == BACK:
        return returned(frame, event)
    if step[1] in _NATIVE_STEPS:
        return native_step_waiting(frame, event)
    assert step_generation is not None, f"step {step[0]} has no generation"
    if step_generation <= started:
        stepping = [DONE, None]
        _refresh_snap()
        return [(2, step[0], 2)]
    return bind(frame)


def native_step_waiting(frame, event):
    global step, stepping
    kind = step[1]
    regular = kind - 4
    chain = []
    cur = frame
    while cur is not None:
        chain.append(cur)
        cur = cur.f_back
    depth = len(chain) - 1
    target_depth = step[3]
    target_code = step[4]
    if event is None:
        step = (step[0], regular) + step[2:]
        index = len(chain) - 1 - target_depth
        if not 0 <= index < len(chain) or id(chain[index].f_code) != target_code:
            stepping = [DONE, None]
            return finish()
        return bind(frame)
    if depth == target_depth and id(frame.f_code) == target_code:
        if event == 'LINE':
            if kind in (NATIVE_INTO, NATIVE_OVER):
                stepping = [DONE, None]
                return finish()
            step = (step[0], OUT) + step[2:]
            return bind(frame)
        if event in ('PY_RETURN', 'PY_YIELD', 'PY_UNWIND'):
            step = (step[0], regular) + step[2:]
            stepping = [FRAME, frame]
            return leave(frame)
        return []
    if depth > target_depth:
        if kind == NATIVE_INTO and event == 'LINE':
            stepping = [DONE, None]
            return finish()
        step = (step[0], regular) + step[2:]
        return bind(frame)
    if event == 'LINE':
        stepping = [DONE, None]
        return finish()
    return []


def returned(frame, event):

    global stepping
    assert step[1] == BACK, f"step {step[0]} of kind {step[1]} ends as a step back"
    assert stepping is None, f"step back {step[0]} is already bound"
    if event != 'LINE':
        return []
    depth = 0
    caller = frame.f_back
    while caller is not None:
        depth += 1
        caller = caller.f_back
    if depth > step[3] or (depth == step[3] and id(frame.f_code) != step[4]):
        return []
    stepping = [DONE, None]
    return finish()


def native(callable):

    kind = type(callable)
    if kind is _BUILTIN:
        bound = _bound_to(callable)
        if type(bound) is _MODULE:
            return bound is not _builtins
        return not builtin_type(type(bound))
    if kind is _METHOD:
        return not builtin_type(_objclass(callable))
    return False


def builtin_type(cls):
    module = _module(cls)
    return type(module) is str and module == 'builtins'


def finish():

    global _step_return
    number = step[0]
    kind = step[1]
    ret = _step_return
    _step_return = None
    watch(DONE, None)
    if kind == OUT and ret is not None:
        func_name, retval = ret
        data = json.dumps([number, id(retval), func_name]).encode('utf-8', 'backslashreplace')
        buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
        return [(8, len(data), ctypes.addressof(buf), (buf, retval))]
    return [(2, number, 0)]


def leave(frame):

    assert stepping[0] in (FRAME, CALLER), f"step {step[0]} leaves a frame in phase {stepping[0]}"
    caller = frame.f_back
    if caller is None:
        watch(THREAD, None)
    else:
        watch(CALLER, caller)
    return []


def step_event(event, code, frame, arguments):

    global step, _step_return
    phase, target = stepping
    assert phase != DONE, f"step {step[0]} takes an event after it ended"
    kind = step[1]
    if frame is target:
        if phase == FRAME:
            if event == 'CALL':

                if kind == INTO and native(arguments[0]):
                    return [(5, step[0], id(arguments[0]))]
                return []
            if event == 'LINE' and kind != OUT:
                return finish()
            if event == 'PY_YIELD' and code.co_flags & SUSPENDS:
                if kind == INTO:

                    step = (step[0], OVER) + step[2:]
                    watch(FRAME, target)
                return []
            if event == 'PY_RETURN' and arguments:
                _step_return = (code.co_qualname, arguments[0])
                _kept.append(arguments[0])
                return leave(target)
            if event in ('PY_RETURN', 'PY_YIELD', 'PY_UNWIND'):
                return leave(target)
        elif phase == CALLER:

            if event == 'INSTRUCTION' and frame.f_lineno is not None:
                return finish()
            if event == 'PY_UNWIND':
                return leave(target)
        return []
    if (event == 'LINE' and (kind == INTO or phase == THREAD)
            and _thread.get_native_id() == step[2]):
        return finish()
    return []


def discover(code):
    assert tool is not None, "discovering code without a tool"
    identity = id(code)
    previous = discovered.get(identity)
    if previous is not None and previous() is code:
        return
    _validate_code_bindings(code)
    mask = local_mask(code)
    if mask:

        if monitoring.get_local_events(tool, code):
            monitoring.set_local_events(tool, code, 0)
        monitoring.set_local_events(tool, code, mask)

    def expired(reference):
        if _is_finalizing() or not lock.acquire(blocking=False):
            return
        try:
            if discovered.get(identity) is reference:
                discovered.pop(identity, None)
        finally:
            lock.release()
    discovered[identity] = _weakref.ref(code, expired)
    assert discovered[identity]() is code, "discovered code is not the code it names"


def running_code():

    if FREE_THREADED:

        return [code for code in _objects() if type(code) is CODE
                and any(probe[0] in LOCAL and matches(probe, code)
                        for probe in probes)]

    codes = []
    for frame in sys._current_frames().values():
        while frame is not None:
            codes.append(frame.f_code)
            frame = frame.f_back
    return codes


def failed(wanted_generation, reason=2):
    global generation
    generation = wanted_generation
    try:
        clear()
    except Exception:
        return (3, generation, 3)
    return (3, generation, reason)


def interference():
    missed = getattr(_local, 'suppressed', None)
    _local.suppressed = None
    if missed is not None:
        number, report_owner, report_hook = missed
        if number == generation and report_owner == _owner and report_hook is hook:
            return failed(number, 5)

    return None


def integer(text):
    if len(text) > 20:
        raise CommandError('microscope command integer exceeds 64-bit precision')
    return int(text)


def request(payload):
    text = payload.decode('utf-8')

    depth, quoted, escaped = 0, False, False
    for byte in payload:
        if quoted:
            if escaped:
                escaped = False
            elif byte == 92:
                escaped = True
            elif byte == 34:
                quoted = False
        elif byte == 34:
            quoted = True
        elif byte in (91, 123):
            depth += 1
            if depth > 8:
                raise CommandError('microscope command nesting exceeds its limit')
        elif byte in (93, 125):
            depth -= 1
    return json.loads(text, parse_int=integer)


def pending():

    assert _sequence is not None, "a command is read before a transport is loaded"
    wanted_generation = _sequence()
    if wanted_generation <= generation:
        return None
    _local.context = (hook, _owner, wanted_generation)
    try:
        if (bytes(_control[:8]) != CONTROL_MAGIC
                or int.from_bytes(bytes(_control[20:24]), 'little') != CONTROL_CAPACITY
                or bytes(_control[24:32]) != bytes(8)):
            raise CommandError('invalid microscope command header')
        length = int.from_bytes(bytes(_control[16:20]), 'little')
        if not 0 < length <= CONTROL_CAPACITY:
            raise CommandError('invalid microscope command length')
        decoded = request(bytes(_control[CONTROL_HEADER:CONTROL_HEADER + length]))
        if (type(decoded) is not list or len(decoded) not in (2, 3, 4, 5, 6)
                or type(decoded[0]) is not int or decoded[0] != wanted_generation):
            raise CommandError('invalid microscope command generation')
        wanted_step = decoded[2] if len(decoded) >= 3 else None
        wanted_exceptions = decoded[3] if len(decoded) >= 4 else 0
        wanted_assignment = decoded[4] if len(decoded) >= 5 else None
        wanted_eval = decoded[5] if len(decoded) == 6 else None
        return configure(_owner, wanted_generation, decoded[1], wanted_step=wanted_step,
                         wanted_exceptions=wanted_exceptions,
                         wanted_assignment=wanted_assignment,
                         wanted_eval=wanted_eval)
    except (CommandError, json.JSONDecodeError, UnicodeDecodeError):
        return failed(wanted_generation)
    except BaseException:
        interrupted(wanted_generation)
        raise


def emit(report, report_hook, report_owner, report_generation):

    global _acked_gen
    changed = False
    while report is not None:
        assert len(report) in (3, 4), f"a report of kind {report[0]} has {len(report)} fields"
        if report[0] not in (0, 3) and report_generation > _acked_gen:
            ack_tool = tool
            if ack_tool is not None and report_owner == _owner and report_hook is hook:
                report_hook(0, report_generation, ack_tool)
                if report_generation > _acked_gen:
                    _acked_gen = report_generation
        if _binding_queue:
            _flush_bindings()
        if not (report[0] == 0 and report[1] <= _acked_gen
                and report_owner == _owner and report_hook is hook):
            report_hook(report[0], report[1], report[2])
            if report[0] == 0 and report[1] > _acked_gen:
                _acked_gen = report[1]
        with lock:
            if (report_owner != _owner or report_hook is not hook
                    or report_generation != generation):
                return True
            report = pending()
            missed = interference()
            if missed is not None:
                report = missed
            if report is not None:
                report_generation = generation
                changed = True
    if _binding_queue:
        _flush_bindings()
    return changed


def interrupted(wanted_generation):

    if getattr(_local, 'interruption', None) is None:
        notice = failed(wanted_generation, 6)
        _local.interruption = (notice, hook, _owner, wanted_generation)


def emit_interruption():
    with lock:
        captured = getattr(_local, 'interruption', None)
        context = getattr(_local, 'context', None)
        if captured is None and context is not None:
            report_hook, report_owner, number = context
            if (report_hook is hook and report_owner == _owner
                    and number == generation):
                interrupted(number)
                captured = _local.interruption
            else:

                captured = ((3, number, 3), report_hook, report_owner, number)
        _local.interruption = None
    assert captured is None or len(captured) == 4, f"an interruption has {len(captured)} fields"
    if captured is not None and captured[1] is not None:
        emit(*captured)


def would_report(event, code, location):
    if dispatch(event, code, location):
        return True

    return (event in ('PY_START', 'PY_RESUME', 'PY_THROW')
            and any(matches(probe, code) and probe[0] in LOCAL
                    and (not probe[4] or any(line == probe[4]
                                             for _, _, line in code.co_lines()))
                    for probe in probes))


def outermost(frame):

    global _bootstrap
    caller = frame.f_back
    if caller is None and _thread.get_ident() != _main_ident():
        return True
    if main_module(frame, caller):
        return True
    if caller is None:
        return False
    if _bootstrap is None:
        threading = sys.modules.get('threading')
        if type(threading) is not _MODULE:
            return False
        thread = threading.__dict__.get('Thread')
        if type(thread) is not type:
            return False
        inner = _namespace(thread).get('_bootstrap_inner')
        if type(inner) is not _FUNCTION:
            return False
        _bootstrap = inner.__code__
    return caller.f_code is _bootstrap


def main_module(frame, caller):

    if frame.f_code.co_name != '<module>' or _thread.get_ident() != _main_ident():
        return False
    names = frame.f_globals
    name = dict.get(names, '__name__') if isinstance(names, dict) else None
    if type(name) is not str or name != '__main__':
        return False
    runpy = sys.modules.get('runpy')
    runner = runpy.__dict__ if type(runpy) is _MODULE else None
    for _ in range(64):
        if caller is None:
            return True
        if runner is None or caller.f_globals is not runner:
            return False
        caller = caller.f_back
    return False


def _safe_primitive_repr(val):
    t = type(val)
    if t is str:
        r = repr(val)
        return r[:200] + '…' if len(r) > 200 else r
    if t in (int, float, bool, bytes) or val is None:
        r = repr(val)
        return r[:200] + '…' if len(r) > 200 else r
    return f'<{_qualname(t)}>'


def _is_microscope_file(filename):
    if not filename:
        return False
    return '/.microscope-' in filename or filename.startswith('<microscope ')


def _is_stdlib_file(filename):
    if not filename:
        return True
    if _is_microscope_file(filename):
        return True
    if filename.startswith('<frozen '):
        return True
    if filename in ('<string>', '<stdin>'):
        return False
    if filename.startswith('<'):
        return True
    if '/site-packages/' in filename or '/dist-packages/' in filename:
        return False
    for d in _STDLIB_DIRS:
        if filename.startswith(d):
            return True
    return False


def _is_user_file(filename):
    if not filename or _is_microscope_file(filename):
        return False
    if filename in ('<string>', '<stdin>'):
        return True
    if filename.startswith('<'):
        return False
    if '/site-packages/' in filename or '/dist-packages/' in filename:
        return False
    return not _is_stdlib_file(filename)


def _matches_exc_type(exc, names):
    if names is None:
        return True
    for cls in _mro(type(exc)):
        q = _qualname(cls)
        if q in names:
            return True
        m = _module(cls)
        if type(m) is str and (m + '.' + q) in names:
            return True
    return False


def _mark_seen_exc(attr, exc):
    ring = getattr(_local, attr, None)
    if ring is None:
        ring = []
        setattr(_local, attr, ring)
    for prev in ring:
        if prev is exc:
            return True
    ring.append(exc)
    if len(ring) > 16:
        del ring[0]
    return False


def _parse_exc_table(code):
    cid = id(code)
    cached = _exc_tables.get(cid)
    if cached is not None:
        return cached
    table = code.co_exceptiontable
    entries = []
    i = 0
    n = len(table)
    while i < n:
        b = table[i]
        i += 1
        start = b & 0x3f
        while b & 0x40 and i < n:
            b = table[i]
            i += 1
            start = (start << 6) | (b & 0x3f)
        if i >= n:
            break
        b = table[i]
        i += 1
        length = b & 0x3f
        while b & 0x40 and i < n:
            b = table[i]
            i += 1
            length = (length << 6) | (b & 0x3f)
        if i >= n:
            break
        b = table[i]
        i += 1
        target = b & 0x3f
        while b & 0x40 and i < n:
            b = table[i]
            i += 1
            target = (target << 6) | (b & 0x3f)
        if i >= n:
            break
        b = table[i]
        i += 1
        while b & 0x40 and i < n:
            b = table[i]
            i += 1
        entries.append((start * 2, (start + length) * 2, target * 2))
    result = tuple(entries)
    if len(_exc_tables) > 2048:
        _exc_tables.clear()
    _exc_tables[cid] = result
    return result


def _has_handler_at(code, lasti):
    if type(lasti) is not int or lasti < 0:
        return False
    for start, end, _ in _parse_exc_table(code):
        if start <= lasti < end:
            return True
    return False


def _has_handler_to_outermost(frame):
    cur = frame
    for _ in range(4096):
        if cur is None:
            return True
        is_outer = outermost(cur)
        if is_outer and _bootstrap is not None and cur.f_back is not None and cur.f_back.f_code is _bootstrap:
            # Thread.run wraps target() in `try: ... finally: del self._target`
            # which always re-raises; treat it as having no catching handler.
            return False
        if _has_handler_at(cur.f_code, cur.f_lasti):
            return True
        if is_outer:
            return False
        cur = cur.f_back
    return True


def _leaves_user_code(frame):
    cur = frame
    for _ in range(4096):
        if cur is None or not _is_user_file(cur.f_code.co_filename):
            return True
        if _has_handler_at(cur.f_code, cur.f_lasti):
            return False
        cur = cur.f_back
    return False


def described(exc):

    cls = type(exc)
    name = _qualname(cls)
    module = _module(cls)
    if type(module) is str and module not in ('builtins', '__main__'):
        name = module + '.' + name
    text = None
    if issubclass(cls, OSError):
        errno = _os_errno.__get__(exc) if _os_errno is not None else None
        strerror = _os_strerror.__get__(exc) if _os_strerror is not None else None
        filename = _os_filename.__get__(exc) if _os_filename is not None else None
        filename2 = _os_filename2.__get__(exc) if _os_filename2 is not None else None
        if type(errno) is int and type(strerror) is str:
            text = f'[Errno {errno}] {strerror}'
            if filename is not None:
                text += ': ' + _safe_primitive_repr(filename)
                if filename2 is not None:
                    text += ' -> ' + _safe_primitive_repr(filename2)
    elif _eg_cls is not None and issubclass(cls, _eg_cls):
        msg = _eg_message.__get__(exc) if _eg_message is not None else None
        subs = _eg_exceptions.__get__(exc) if _eg_exceptions is not None else None
        if type(msg) is str and type(subs) is tuple:
            sub_word = 'sub-exception' if len(subs) == 1 else 'sub-exceptions'
            text = f'{msg} ({len(subs)} {sub_word})'
    if text is None:
        args = _args(exc)
        if type(args) is tuple and args:
            if issubclass(cls, KeyError) and len(args) == 1:
                text = _safe_primitive_repr(args[0])
            elif len(args) == 1:
                text = args[0] if type(args[0]) is str else _safe_primitive_repr(args[0])
            else:
                text = '(' + ', '.join(_safe_primitive_repr(a) for a in args) + ')'
    if not text:
        return name
    if len(text) > MAX_TEXT:
        text = text[:MAX_TEXT] + '…'
    return name + ': ' + text


def origin(exc):

    entry = _traceback(exc)
    innermost = None
    for _ in range(4096):
        if type(entry) is not _TRACEBACK:
            break
        innermost, entry = entry, entry.tb_next
    if innermost is None:
        return ''
    code = innermost.tb_frame.f_code
    line = innermost.tb_lineno
    place = code.co_filename if type(line) is not int else f'{code.co_filename}:{line}'
    return f', raised in {code.co_qualname} at {place}'


def _pack_exception(bit, message, exc):
    encoded = message.encode('utf-8', 'backslashreplace')
    text = (ctypes.c_char * len(encoded)).from_buffer_copy(encoded)
    record = (ctypes.c_uint64 * 3)(id(exc), ctypes.addressof(text), len(encoded))
    return [(4, bit, ctypes.addressof(record), (record, text, exc))]


_C_CAUGHT_DUNDERS = frozenset((
    '__getitem__', '__getattr__', '__getattribute__', '__get__',
    '__next__', '__anext__', '__iter__', '__aiter__',
    '__contains__', '__len__', '__length_hint__',
    '__index__', '__int__', '__float__', '__bool__', '__hash__',
    '__eq__', '__ne__', '__lt__', '__le__', '__gt__', '__ge__',
    '__copy__', '__deepcopy__', '__reduce__', '__reduce_ex__',
    '__getstate__', '__fspath__', '__buffer__',
    '__subclasscheck__', '__instancecheck__', '__dir__', '__missing__',
))


def _may_be_caught_by_c(frame, exc):
    if issubclass(type(exc), (StopIteration, StopAsyncIteration)):
        return True
    if issubclass(type(exc), AttributeError) and not outermost(frame):
        return True
    if (issubclass(type(exc), (IndexError, KeyError, LookupError))
            and _is_stdlib_file(frame.f_code.co_filename)):
        return True
    cur = frame
    for _ in range(4096):
        if cur is None:
            break
        is_outer = outermost(cur)
        if cur.f_code.co_name in _C_CAUGHT_DUNDERS:
            return True
        if is_outer:
            break
        cur = cur.f_back
    return False


def exception_event(event, frame, exc):

    assert event in ('RAISE', 'PY_UNWIND'), f"exception report at {event}"
    if not issubclass(type(exc), BaseException):
        return []
    if event == 'RAISE':
        if (raising & UNCAUGHT and not issubclass(type(exc), SystemExit)
                and not _may_be_caught_by_c(frame, exc)
                and not _has_handler_to_outermost(frame)
                and not _mark_seen_exc('seen_uncaught', exc)):
            _mark_seen_exc('seen_raised', exc)
            return _pack_exception(UNCAUGHT, described(exc), exc)
        if (raising & USER_UNCAUGHT and not issubclass(type(exc), SystemExit)
                and _is_user_file(frame.f_code.co_filename)
                and not _may_be_caught_by_c(frame, exc)
                and _leaves_user_code(frame)
                and not _mark_seen_exc('seen_user_uncaught', exc)):
            _mark_seen_exc('seen_raised', exc)
            return _pack_exception(USER_UNCAUGHT, described(exc), exc)
        if not (raising & RAISED):
            return []
        if _is_microscope_file(frame.f_code.co_filename):
            return []
        if _exc_filter != '*' and _is_stdlib_file(frame.f_code.co_filename):
            return []
        if not _matches_exc_type(exc, _exc_filter_names):
            return []
        if _mark_seen_exc('seen_raised', exc):
            return []
        return _pack_exception(RAISED, described(exc), exc)
    else:
        if (raising & UNCAUGHT and outermost(frame)
                and not issubclass(type(exc), SystemExit)
                and not _mark_seen_exc('seen_uncaught', exc)):
            return _pack_exception(UNCAUGHT, described(exc) + origin(exc), exc)
        if (raising & USER_UNCAUGHT
                and not issubclass(type(exc), SystemExit)
                and _is_user_file(frame.f_code.co_filename)
                and frame.f_back is not None
                and not _is_user_file(frame.f_back.f_code.co_filename)
                and not _mark_seen_exc('seen_user_uncaught', exc)):
            return _pack_exception(USER_UNCAUGHT, described(exc) + origin(exc), exc)
        return []


def _is_own_error(exc):
    if isinstance(exc, MemoryError):
        return True
    tb = _traceback(exc)
    innermost = None
    while type(tb) is _TRACEBACK:
        innermost, tb = tb, tb.tb_next
    if innermost is None:
        return False
    code = innermost.tb_frame.f_code
    if id(code) in INTERNAL:
        return True
    for fn in (dispatch, discover, monitoring.set_local_events):
        if getattr(fn, '__code__', None) is code:
            return True
    return False


def callback(event):
    assert event in LOCAL + OTHER + STEPPING, f"a callback for {event}"

    def report(code, location, *unused):
        global _recursion_skips
        if id(code) in INTERNAL:
            return None
        if getattr(_local, 'evaluating', False):
            return None
        if getattr(_local, 'busy', False):
            with lock:
                try:
                    if tool is not None and would_report(event, code, location):
                        _local.suppressed = (generation, _owner, hook)
                except Exception:
                    _local.suppressed = (generation, _owner, hook)
            return None
        if _kept:
            release()

        # Lock-free fast path (safe on 3.14t): return DISABLE for code/lines
        # without breakpoints when no step, assignment, or pending command is
        # active, and evaluate extended Python conditions/hit-counts/logpoints
        # directly in-callback without trapping or acquiring `lock`.
        snap = _snap
        seq = _sequence
        if (snap[1] is not None and not snap[3] and not snap[5]
                and (seq is None or seq() <= snap[0])):
            if event == 'JUMP':
                dst_off = unused[0] if unused else -1
                if dst_off > location:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                dst_line = _offset_line(code, dst_off)
                src_line = _offset_line(code, location)
                if dst_line is None or dst_line != src_line:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                bucket = snap[6].get(dst_line)
                matched_ext = []
                if bucket is not None:
                    for probe in bucket:
                        if len(probe) == 10 and probe[6] is not None and matches(probe, code):
                            matched_ext.append(probe)
                if not matched_ext:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                managed_hits, should_flush = _eval_extended_probes(
                    matched_ext, code, _getframe(1), snap[10])
                if not managed_hits:
                    if should_flush:
                        _flush_logs()
                    return None
                _flush_logs()
                _record_stop_frame(_getframe(1))
                notice = _pack_managed_hits(managed_hits)
                emit(notice, hook, _owner, snap[0])
                with lock:
                    notices = waiting(_getframe(1), snap[0], 'LINE')
                    report_hook, report_owner, report_generation = hook, _owner, generation
                while notices:
                    n = notices.pop(0)
                    if n[0] in (1, 2, 4, 10):
                        _flush_logs()
                        _record_stop_frame(_getframe(1))
                    if emit(n, report_hook, report_owner, report_generation):
                        with lock:
                            notices = waiting(_getframe(1), snap[0], 'LINE')
                            report_hook, report_owner, report_generation = hook, _owner, generation
                return None
            if event == 'LINE':
                bucket = snap[6].get(location)
                wildcard = snap[6].get(0)
                if bucket is None and wildcard is None:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                matched_ext = []
                has_legacy = False
                if bucket is not None:
                    for probe in bucket:
                        if matches(probe, code):
                            if len(probe) == 10:
                                matched_ext.append(probe)
                            else:
                                has_legacy = True
                if wildcard is not None:
                    for probe in wildcard:
                        if matches(probe, code):
                            if len(probe) == 10:
                                matched_ext.append(probe)
                            else:
                                has_legacy = True
                if not matched_ext and not has_legacy:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                if not has_legacy:
                    managed_hits, should_flush = _eval_extended_probes(
                        matched_ext, code, _getframe(1), snap[10])
                    if not managed_hits:
                        if should_flush:
                            _flush_logs()
                        return None
                    _flush_logs()
                    _record_stop_frame(_getframe(1))
                    notice = _pack_managed_hits(managed_hits)
                    emit(notice, hook, _owner, snap[0])
                    with lock:
                        notices = waiting(_getframe(1), snap[0], event)
                        report_hook, report_owner, report_generation = hook, _owner, generation
                    while notices:
                        n = notices.pop(0)
                        if n[0] in (1, 2, 4, 10):
                            _flush_logs()
                            _record_stop_frame(_getframe(1))
                        if emit(n, report_hook, report_owner, report_generation):
                            with lock:
                                notices = waiting(_getframe(1), snap[0], event)
                                report_hook, report_owner, report_generation = hook, _owner, generation
                    return None
            elif event in ('PY_START', 'PY_RESUME'):
                if not snap[9] and not snap[7]:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                has_match = False
                for probe in snap[2]:
                    if probe[0] in LOCAL and matches(probe, code):
                        has_match = True
                        break
                if not has_match:
                    if _snap is snap and (seq is None or seq() <= snap[0]):
                        return _DISABLE
                    return None
                prev = discovered.get(id(code))
                if prev is not None and prev() is code:
                    matched_ext = []
                    has_legacy = False
                    for probe in snap[7]:
                        if probe[0] == event and matches(probe, code):
                            if len(probe) == 10:
                                matched_ext.append(probe)
                            else:
                                has_legacy = True
                    if not matched_ext and not has_legacy:
                        if _snap is snap and (seq is None or seq() <= snap[0]):
                            return _DISABLE
                        return None
                    if not has_legacy:
                        managed_hits, should_flush = _eval_extended_probes(
                            matched_ext, code, _getframe(1), snap[10])
                        if not managed_hits:
                            if should_flush:
                                _flush_logs()
                            return None
                        _flush_logs()
                        _record_stop_frame(_getframe(1))
                        notice = _pack_managed_hits(managed_hits)
                        emit(notice, hook, _owner, snap[0])
                        with lock:
                            notices = waiting(_getframe(1), snap[0], event)
                            report_hook, report_owner, report_generation = hook, _owner, generation
                        while notices:
                            n = notices.pop(0)
                            if n[0] in (1, 2, 4, 10):
                                _flush_logs()
                                _record_stop_frame(_getframe(1))
                            if emit(n, report_hook, report_owner, report_generation):
                                with lock:
                                    notices = waiting(_getframe(1), snap[0], event)
                                    report_hook, report_owner, report_generation = (
                                        hook, _owner, generation)
                        return None
            elif event == 'PY_THROW':
                if not snap[8]:
                    if not snap[9]:
                        return None
                    prev = discovered.get(id(code))
                    if prev is not None and prev() is code:
                        return None
                    has_match = False
                    for probe in snap[2]:
                        if probe[0] in LOCAL and matches(probe, code):
                            has_match = True
                            break
                    if not has_match:
                        return None

        _local.busy = True
        _local.suppressed = None
        _local.interruption = None
        _local.context = None
        try:
            ext_to_eval = ()
            compiled_map = None
            eval_location = location
            with lock:
                started = generation
                notices = []
                changed = pending()
                _local.context = None
                if changed is not None:
                    notices.append(changed)
                if tool is not None:
                    try:
                        if event in ('PY_START', 'PY_RESUME', 'PY_THROW'):
                            _local.context = (hook, _owner, generation)
                            discover(code)
                            _local.context = None
                        if event == 'JUMP':
                            dst_off = unused[0] if unused else -1
                            if dst_off <= location:
                                dst_line = _offset_line(code, dst_off)
                                src_line = _offset_line(code, location)
                                if dst_line is not None and dst_line == src_line:
                                    eval_location = dst_line
                                    ext_to_eval = _matching_extended(event, code, dst_line)
                                    compiled_map = dict(_compiled)
                        else:
                            notices.extend(together(dispatch(event, code, location)))
                            ext_to_eval = _matching_extended(event, code, location)
                            if ext_to_eval:
                                compiled_map = dict(_compiled)
                        if stepping is not None and stepping[0] != DONE:
                            notices.extend(step_event(event, code, _getframe(1), unused))
                        if _pause_requested and event == 'LINE' and not _is_helper_thread():
                            _clear_pause_locked()
                            notices.append((12, 0, 0))
                        if raising and event in ('RAISE', 'PY_UNWIND'):
                            notices.extend(exception_event(event, _getframe(1), unused[0]))
                    except RecursionError:
                        _local.context = None
                        _recursion_skips += 1
                        return None
                    except Exception as exc:
                        if _is_own_error(exc):
                            _local.context = None
                            notices = [failed(generation)]
                        else:
                            if _local.context is not None:
                                interrupted(generation)
                            raise
                    except BaseException:
                        if _local.context is not None:
                            interrupted(generation)
                        raise
                missed = interference()
                if missed is not None:
                    notices = [missed]
                    ext_to_eval = ()
                report_hook, report_owner, report_generation = hook, _owner, generation
                snap_after = _snap
            if _binding_queue:
                _flush_bindings()
            if ext_to_eval and compiled_map is not None:
                managed_hits, should_flush = _eval_extended_probes(
                    ext_to_eval, code, _getframe(1), compiled_map)
                if managed_hits:
                    notices.append(_pack_managed_hits(managed_hits))
                elif should_flush:
                    _flush_logs()
            emitted = set()
            while notices:
                notice = notices.pop(0)
                if notice[0] in (1, 2, 4, 8, 10, 12):
                    _flush_logs()
                    _record_stop_frame(_getframe(1))
                superseded = emit(notice, report_hook, report_owner, report_generation)
                emitted.update(reported(notice))
                if superseded:

                    with lock:
                        notices = [] if tool is None else together([
                            hit for hit in dispatch(event, code, location)
                            if hit[:2] not in emitted])
                        report_hook, report_owner, report_generation = (
                            hook, _owner, generation)
                        snap_after = _snap

            with lock:
                notices = waiting(_getframe(1), started, 'LINE' if event == 'JUMP' else event)
                report_hook, report_owner, report_generation = hook, _owner, generation
                snap_after = _snap
            while notices:
                notice = notices.pop(0)
                if notice[0] in (1, 2, 4, 8, 10, 12):
                    _flush_logs()
                    _record_stop_frame(_getframe(1))
                if emit(notice, report_hook, report_owner, report_generation):

                    with lock:
                        notices = waiting(_getframe(1), started, 'LINE' if event == 'JUMP' else event)
                        report_hook, report_owner, report_generation = (
                            hook, _owner, generation)
                        snap_after = _snap
            if (event in ('PY_START', 'PY_RESUME', 'LINE', 'JUMP')
                    and snap_after[1] is not None and not snap_after[3] and not snap_after[5]
                    and not emitted and not ext_to_eval):
                seq = _sequence
                if _snap is snap_after and (seq is None or seq() <= snap_after[0]):
                    return _DISABLE
            return None
        except RecursionError:
            _recursion_skips += 1
            return None
        except BaseException:
            if _local.context is not None or getattr(_local, 'interruption', None) is not None:
                emit_interruption()
            raise
        finally:
            _local.context = None
            _local.busy = False
    return report


def transport(library):
    native = ctypes.PyDLL(library)
    report_hook = native.microscope_python_hook
    report_hook.argtypes = (ctypes.c_uint64, ctypes.c_uint64, ctypes.c_uint64)
    report_hook.restype = None
    control = (ctypes.c_ubyte * (CONTROL_HEADER + CONTROL_CAPACITY)).in_dll(
        native, 'microscope_python_control')
    sequence = native.microscope_python_sequence
    sequence.argtypes = ()
    sequence.restype = ctypes.c_uint64
    state = (ctypes.c_uint32 * 8).in_dll(native, 'microscope_python_state')
    if (bytes(control[:8]) != CONTROL_MAGIC
            or int.from_bytes(bytes(control[20:24]), 'little') != CONTROL_CAPACITY
            or bytes(control[24:32]) != bytes(8) or sequence() != 0):
        raise RuntimeError('incompatible or already-published microscope control library')
    wake_fd = None
    try:
        wake_fd = _os_open(_join(_dirname(library), 'wake'), _O_RDONLY | _O_NONBLOCK | _O_CLOEXEC)
    except OSError:
        wake_fd = None
    return native, report_hook, control, sequence, state, wake_fd


def _close_wake_locked():
    global _wake_fd
    fd = _wake_fd
    _wake_fd = None
    if fd is not None:
        try:
            _os_close(fd)
        except OSError:
            pass


def _on_debugger_gone(owner_lib):
    with lock:
        if _owner != owner_lib:
            return
        if _state is not None:
            _state[0] = 0xffffffff
        try:
            clear()
        except Exception:
            pass
        _close_wake_locked()


def _drain_pending(owner_lib):
    was_busy = getattr(_local, 'busy', False)
    _local.busy = True
    _local.suppressed = None
    _local.interruption = None
    _local.context = None
    try:
        with lock:
            if _owner != owner_lib or _sequence is None:
                return
            report = pending()
            _local.context = None
            report_hook, report_owner, report_generation = hook, _owner, generation
        if _binding_queue:
            _flush_bindings()
        if report is not None:
            emit(report, report_hook, report_owner, report_generation)
    except BaseException:
        if _local.context is not None or getattr(_local, 'interruption', None) is not None:
            emit_interruption()
    finally:
        _local.context = None
        _local.busy = was_busy


def _is_helper_thread():
    tid = _thread.get_native_id()
    if tid == _cmd_tid[0]:
        return True
    boot = sys.modules.get('_microscope_bootstrap')
    helper_tid = getattr(boot, 'helper_tid', None)
    return helper_tid is not None and helper_tid() == tid


def _clear_pause_locked():
    global _pause_requested
    if not _pause_requested:
        return
    _pause_requested = False
    if tool is not None:
        if not probes and step is None and not raising:
            clear()
            return
        monitoring.set_events(tool, global_mask())
    _refresh_snap()


def _request_pause_locked():
    global tool, _pause_requested
    _pause_requested = True
    if tool is None:
        for candidate in (3, 4, 5, 1, 2, 0):
            try:
                monitoring.use_tool_id(candidate, "microscope")
            except ValueError:
                continue
            tool = candidate
            break
        if tool is None:
            _pause_requested = False
            _refresh_snap()
            return
        for event in LOCAL + OTHER + STEPPING:
            monitoring.register_callback(tool, getattr(events, event), callback(event))
    monitoring.set_events(tool, global_mask())
    monitoring.restart_events()
    _refresh_snap()


def _handle_wake_bytes(owner_lib, data=b'\n'):
    want_pause = None
    has_cmd = False
    for byte in data:
        if byte == 112:  # b'p'
            want_pause = True
        elif byte == 99:  # b'c'
            want_pause = False
        else:
            has_cmd = True
    if want_pause is not None:
        with lock:
            if _owner == owner_lib:
                if want_pause:
                    _request_pause_locked()
                else:
                    _clear_pause_locked()
    if has_cmd:
        _drain_pending(owner_lib)


def _command_loop(wake_fd, stop_r, owner_lib, done, started):
    tid = _thread.get_native_id()
    _cmd_tid[0] = tid
    try:
        with open(f'/proc/self/task/{tid}/comm', 'w') as file:
            file.write('microscope')
    except OSError:
        pass
    started.release()
    try:
        while True:
            try:
                ready = _wait_readable([wake_fd, stop_r], 50)
            except InterruptedError:
                continue
            except (OSError, ValueError):
                _on_debugger_gone(owner_lib)
                return
            if not ready:
                if _log_queue:
                    _flush_logs()
                continue
            if stop_r in ready:
                return
            if wake_fd in ready:
                try:
                    data = _os_read(wake_fd, 4096)
                except BlockingIOError:
                    continue
                except InterruptedError:
                    continue
                except OSError:
                    data = b''
                if not data:
                    _on_debugger_gone(owner_lib)
                    return
                _handle_wake_bytes(owner_lib, data)
    finally:
        _cmd_tid[0] = 0
        done.release()


def _start_command_thread():
    global _cmd_stop_r, _cmd_stop_w, _cmd_done
    if _wake_fd is None or _cmd_done is not None:
        return
    boot = sys.modules.get('_microscope_bootstrap')
    watch_agent = getattr(boot, 'watch_agent', None)
    if watch_agent is not None:
        owner_lib = _owner
        watch_agent(
            _wake_fd,
            lambda data=b'\n': _handle_wake_bytes(owner_lib, data),
            lambda: _on_debugger_gone(owner_lib),
            _flush_logs,
        )
        return
    stop_r, stop_w = _os_pipe()
    _os_set_blocking(stop_r, False)
    _os_set_blocking(stop_w, False)
    done = _thread.allocate_lock()
    done.acquire()
    started = _thread.allocate_lock()
    started.acquire()
    _cmd_stop_r = stop_r
    _cmd_stop_w = stop_w
    _cmd_done = done
    _thread.start_new_thread(_command_loop, (_wake_fd, stop_r, _owner, done, started))
    started.acquire()


def _stop_command_thread(detach_bootstrap=False):
    global _cmd_stop_r, _cmd_stop_w, _cmd_done
    if detach_bootstrap:
        boot = sys.modules.get('_microscope_bootstrap')
        watch_agent = getattr(boot, 'watch_agent', None)
        if watch_agent is not None:
            watch_agent(None, None, None)
    done = _cmd_done
    if done is None or _thread.get_native_id() == _cmd_tid[0]:
        return
    tid = _cmd_tid[0]
    stop_w = _cmd_stop_w
    stop_r = _cmd_stop_r
    if stop_w is not None:
        try:
            _os_write(stop_w, b'q')
        except OSError:
            pass
    done.acquire()
    _cmd_done = None
    _cmd_stop_r = None
    _cmd_stop_w = None
    for fd in (stop_r, stop_w):
        if fd is not None:
            try:
                _os_close(fd)
            except OSError:
                pass
    if tid:
        task = f'/proc/self/task/{tid}'
        deadline = _monotonic() + 0.5
        while _exists(task) and _monotonic() < deadline:
            _sleep(0)


def configure(library, wanted_generation, wanted_probes, replacement=None,
              wanted_step=None, wanted_exceptions=0, wanted_assignment=None, wanted_eval=None):
    global _library, hook, generation, _acked_gen, tool, probes, _owner, _control, _sequence, _state, _wake_fd
    global _configured_in, step, stepping, stepped, step_generation, raising, assignment, eval_req
    global _exc_filter, _exc_filter_names, _pause_requested, _step_return
    if type(wanted_generation) is not int or not 0 <= wanted_generation < 2**64:
        raise CommandError("invalid microscope generation")
    if library == _owner and wanted_generation <= generation:
        return None

    if (type(wanted_probes) not in (list, tuple)
            or any(type(probe) not in (list, tuple) for probe in wanted_probes)):
        raise CommandError("invalid microscope monitoring probe collection")
    wanted_probes = tuple(tuple(probe) for probe in wanted_probes)
    for probe in wanted_probes:
        if (len(probe) not in (6, 10) or probe[0] not in LOCAL + OTHER
                or type(probe[1]) is not int or probe[1] not in (1, 2)
                or type(probe[2]) is not int or not 0 < probe[2] < 2**64
                or not isinstance(probe[3], str)
                or type(probe[4]) is not int or not 0 <= probe[4] < 2**32
                or (probe[4] and probe[0] != "LINE")
                or not isinstance(probe[5], str)):
            raise CommandError("invalid microscope monitoring probe")
        if len(probe) == 10:
            cond, hc, log_msg, init_hits = probe[6], probe[7], probe[8], probe[9]
            if (cond is not None and not isinstance(cond, str)):
                raise CommandError("invalid microscope monitoring probe condition")
            if hc is not None:
                if (type(hc) not in (list, tuple) or len(hc) != 2
                        or hc[0] not in ('==', '!=', '<', '<=', '>', '>=', '%')
                        or type(hc[1]) is not int or not 0 <= hc[1] < 2**64):
                    raise CommandError("invalid microscope monitoring probe hit condition")
            if log_msg is not None and not isinstance(log_msg, str):
                raise CommandError("invalid microscope monitoring probe log message")
            if type(init_hits) is not int or not 0 <= init_hits < 2**64:
                raise CommandError("invalid microscope monitoring probe hit count")
    if wanted_step is not None:
        if (type(wanted_step) not in (list, tuple) or len(wanted_step) != 5
                or any(type(field) is not int for field in wanted_step)
                or not 0 < wanted_step[0] < 2**64
                or wanted_step[1] not in (INTO, OVER, OUT, BACK, NATIVE_INTO, NATIVE_OVER, NATIVE_OUT)
                or not 0 < wanted_step[2] < 2**64 or not 0 <= wanted_step[3] < 2**32
                or not 0 < wanted_step[4] < 2**64):
            raise CommandError("invalid microscope step")
        wanted_step = tuple(wanted_step)
    wanted_exc_filter = None
    if type(wanted_exceptions) in (list, tuple) and len(wanted_exceptions) == 2:
        exc_bits, exc_filt = wanted_exceptions
        if (type(exc_bits) is not int
                or not 0 <= exc_bits <= (RAISED | UNCAUGHT | USER_UNCAUGHT)
                or (exc_filt is not None and type(exc_filt) is not str)):
            raise CommandError("invalid microscope exceptions")
        wanted_exceptions = exc_bits
        wanted_exc_filter = exc_filt
    elif (type(wanted_exceptions) is not int
            or not 0 <= wanted_exceptions <= (RAISED | UNCAUGHT | USER_UNCAUGHT)):
        raise CommandError("invalid microscope exceptions")
    if wanted_assignment is not None:
        wanted_assignment = valid_assignment(wanted_assignment)
    if wanted_eval is not None:
        wanted_eval = valid_eval(wanted_eval)

    if library != _owner and replacement is None:
        raise RuntimeError("microscope transport owner changed during preparation")

    kept = (step, stepping, step_generation) if (
        wanted_step is not None and step is not None and step[0] == wanted_step[0]) else None
    if (library == _owner and tool is not None
            and monitoring.get_tool(tool) == "microscope"
            and wanted_probes == probes
            and (wanted_probes or wanted_step is not None or wanted_exceptions)):
        try:
            _configured_in = _getpid()
            generation = wanted_generation
            assignment = wanted_assignment
            eval_req = wanted_eval
            raising = wanted_exceptions
            _exc_filter = wanted_exc_filter
            if wanted_exc_filter and wanted_exc_filter != '*':
                parts = tuple(p.strip() for p in wanted_exc_filter.split(',') if p.strip())
                _exc_filter_names = frozenset(parts) if parts else None
            else:
                _exc_filter_names = None
            _pause_requested = False
            _step_return = None
            if kept is None:
                if stepped is not None:
                    prev_code = stepped[0]
                    stepped = None
                    monitoring.set_local_events(tool, prev_code, local_mask(prev_code))
                step, stepping, step_generation = wanted_step, None, generation
            monitoring.set_events(tool, global_mask())
            monitoring.restart_events()
            _refresh_snap()
        except Exception:
            return failed(generation)
        except BaseException:
            interrupted(generation)
            raise
        return (0, generation, tool)

    clear()
    if library != _owner:
        _close_wake_locked()
        _file_lines.clear()
        _complete_files.clear()
        _library, hook, _control, _sequence, _state, _wake_fd = replacement
        _owner = library
        _acked_gen = -1
        if _state is not None:
            _state[0] = 0 if _wake_fd is None else (_wake_fd + 1)
    _configured_in = _getpid()
    generation = wanted_generation
    assignment = wanted_assignment
    eval_req = wanted_eval
    if not wanted_probes and wanted_step is None and not wanted_exceptions:
        _refresh_snap()
        return (0, generation, 6)

    # Prefer unreserved sys.monitoring IDs (3, 4) so pdb (0), coverage (1),
    # and profilers (2) remain free for the target program.
    for candidate in (3, 4, 5, 1, 2, 0):
        try:
            monitoring.use_tool_id(candidate, "microscope")
        except ValueError:
            continue
        tool = candidate
        break
    if tool is None:
        _refresh_snap()
        return (3, generation, 1)

    try:
        probes = wanted_probes
        raising = wanted_exceptions
        _exc_filter = wanted_exc_filter
        if wanted_exc_filter and wanted_exc_filter != '*':
            parts = tuple(p.strip() for p in wanted_exc_filter.split(',') if p.strip())
            _exc_filter_names = frozenset(parts) if parts else None
        else:
            _exc_filter_names = None
        active_numbers = set()
        for probe in probes:
            if len(probe) == 10:
                number = probe[2]
                active_numbers.add(number)
                cond, hc, log_msg, init_hits = probe[6], probe[7], probe[8], probe[9]
                cond_code = None
                cond_err = None
                if cond is not None:
                    try:
                        cond_code = compile(cond, '<breakpoint condition>', 'eval')
                    except SyntaxError as exc:
                        cond_err = f'{type(exc).__name__}: {exc}'
                hc_norm = (hc[0], hc[1]) if hc is not None else None
                log_segs = _parse_log_template(log_msg) if log_msg is not None else None
                _compiled[number] = (cond_code, cond_err, hc_norm, log_segs)
                pkey = (probe[0], probe[3], probe[4], probe[5], cond, hc_norm, log_msg)
                with _hits_lock:
                    if _probe_keys.get(number) != pkey or init_hits > _hit_counts.get(number, 0):
                        _hit_counts[number] = init_hits
                    _probe_keys[number] = pkey
        with _hits_lock:
            for stale in [n for n in _hit_counts if n not in active_numbers]:
                _hit_counts.pop(stale, None)
                _probe_keys.pop(stale, None)
        for event in LOCAL + OTHER + STEPPING:
            monitoring.register_callback(tool, getattr(events, event), callback(event))
        monitoring.set_events(tool, global_mask())

        if any(probe[0] in LOCAL for probe in probes):
            for code in running_code():
                discover(code)
            _validate_known_files()
        if kept is not None:
            step, stepping, step_generation = kept
            if stepping is not None and stepping[0] != DONE:
                watch(stepping[0], stepping[1])
        else:
            step, step_generation = wanted_step, generation

        monitoring.set_events(tool, global_mask())
        monitoring.restart_events()
        _refresh_snap()
    except Exception:
        return failed(generation)
    except BaseException:
        interrupted(generation)
        raise
    return (0, generation, tool)


def valid_eval(wanted):
    if (type(wanted) not in (list, tuple) or len(wanted) != 5
            or any(type(field) is not int for field in wanted[:4])
            or not 0 < wanted[0] < 2**64 or not 0 < wanted[1] < 2**64
            or not 0 <= wanted[2] < 2**32 or not 0 < wanted[3] < 2**64
            or type(wanted[4]) is not str):
        raise CommandError("invalid microscope eval request")
    return tuple(wanted)


def valid_assignment(wanted):

    if (type(wanted) not in (list, tuple) or len(wanted) != 6
            or any(type(field) is not int for field in wanted[:4])
            or not 0 < wanted[0] < 2**64 or not 0 < wanted[1] < 2**64
            or not 0 <= wanted[2] < 2**32 or not 0 < wanted[3] < 2**64
            or type(wanted[4]) is not str or type(wanted[5]) not in (list, tuple)
            or not wanted[5] or wanted[5][0] not in ASSIGNED):
        raise CommandError("invalid microscope assignment")
    value = tuple(wanted[5])
    kind = value[0]
    valid = (
        (kind == "none" and len(value) == 1)
        or (len(value) == 2 and (
            (kind == "int" and type(value[1]) is str and 0 < len(value[1]) <= 40
             and value[1].removeprefix('-').isdigit() and value[1].isascii())
            or (kind in ("float", "object") and type(value[1]) is int
                and 0 <= value[1] < 2**64)
            or (kind == "bool" and value[1] in (0, 1) and type(value[1]) is int)
            or (kind == "str" and type(value[1]) is str))))
    if not valid:
        raise CommandError("invalid microscope assignment value")
    return tuple(wanted[:5]) + (value,)


def apply(library, wanted_generation, wanted_probes, wanted_step=None, wanted_exceptions=0):
    was_busy = getattr(_local, 'busy', False)
    _local.busy = True
    if not was_busy:
        _local.suppressed = None
        _local.interruption = None
        _local.context = None
    try:
        with lock:
            _local.context = (hook, _owner, generation)
            started = generation
            needs_transport = library != _owner

        if needs_transport:
            _stop_command_thread(detach_bootstrap=True)
        replacement = transport(library) if needs_transport else None
        with lock:
            next_hook = hook if replacement is None else replacement[1]
            _local.context = (next_hook, library, wanted_generation)
            report = configure(library, wanted_generation, wanted_probes, replacement,
                               wanted_step, wanted_exceptions)
            assert _owner == library, "the transport's owner is not the library that configured it"
            missed = interference()
            if missed is not None:
                report = missed
            report_hook, report_owner, report_generation = hook, _owner, generation
            should_start = _wake_fd is not None and _cmd_done is None
        if should_start:
            _start_command_thread()
        if _binding_queue:
            _flush_bindings()
        if report is not None:
            emit(report, report_hook, report_owner, report_generation)
        _local.context = None
        with lock:
            notices = waiting(_getframe(1), started)
            report_hook, report_owner, report_generation = hook, _owner, generation
        for notice in notices:
            if notice[0] in (1, 2, 4):
                _record_stop_frame(_getframe(1))
            emit(notice, report_hook, report_owner, report_generation)
    except BaseException:
        if _local.context is not None or getattr(_local, 'interruption', None) is not None:
            emit_interruption()
        raise
    finally:
        _local.context = None
        _local.busy = was_busy


def forking():

    if getattr(_local, 'forking', False):
        return
    _stop_command_thread()
    lock.acquire()
    _local.forking = True


def forked_parent():
    if getattr(_local, 'forking', False):
        _local.forking = False
        lock.release()
        if _wake_fd is not None and _cmd_done is None:
            _start_command_thread()


def forked():
    global _cmd_stop_r, _cmd_stop_w, _cmd_done, _hits_lock, _log_lock, _binding_lock
    global eval_req, _step_return, _acked_gen
    eval_req = None
    _step_return = None
    _acked_gen = -1
    lock._at_fork_reinit()
    _hits_lock = _thread.allocate_lock()
    _log_lock = _thread.allocate_lock()
    _binding_lock = _thread.allocate_lock()
    _log_queue.clear()
    _binding_queue.clear()
    _hit_counts.clear()
    _probe_keys.clear()
    _file_lines.clear()
    _complete_files.clear()
    _local.forking = _local.busy = _local.evaluating = False
    if _configured_in == _getpid():
        return
    if _state is not None:
        _state[0] = 0xffffffff
    for fd in (_cmd_stop_r, _cmd_stop_w):
        if fd is not None:
            try:
                _os_close(fd)
            except OSError:
                pass
    _cmd_stop_r = _cmd_stop_w = _cmd_done = None
    _cmd_tid[0] = 0
    _close_wake_locked()
    try:
        clear()
    except Exception:
        pass


def _on_exit():
    _flush_logs()
    _stop_command_thread(detach_bootstrap=True)


_register_at_fork(before=forking, after_in_parent=forked_parent, after_in_child=forked)
_atexit.register(_on_exit)


_pending = [value.__code__ for value in tuple(globals().values())
            if type(value) is type(matches) and value.__globals__ is globals()]
_internal = set()
while _pending:
    _code = _pending.pop()
    _internal.add(id(_code))
    _pending.extend(value for value in _code.co_consts if type(value) is type(_code))
INTERNAL = frozenset(_internal)
del _pending, _internal, _code
CODE = type(matches.__code__)
if FREE_THREADED and sys.version_info < (3, 14):
    raise RuntimeError("microscope cannot find running code safely: 3.13's free-threaded "
                       "collector stops listing code once a second thread starts")
if FREE_THREADED and not gc.is_tracked(matches.__code__):
    raise RuntimeError("microscope cannot find running code safely: this "
                       "free-threaded build's collector does not track code")


_microscope_loaded = 2
