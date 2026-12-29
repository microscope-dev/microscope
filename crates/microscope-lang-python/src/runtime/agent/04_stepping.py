def _frame_chain(frame):
    chain = []
    cur = frame
    while cur is not None:
        chain.append(cur)
        cur = cur.f_back
    return chain


def _target_frame_at(frame, depth, code_id):
    chain = _frame_chain(frame)
    index = len(chain) - 1 - depth
    if not 0 <= index < len(chain) or id(chain[index].f_code) != code_id:
        return None
    return chain[index]


def watch(phase, frame):
    st = _agent_state
    assert (frame is None) == (phase in (THREAD, DONE)), f"phase {phase}, framed {frame is not None}"
    st.stepping.phase = phase
    st.stepping.frame = frame
    previous = st.stepped
    st.stepped = None
    if phase == FRAME:
        mask = events.PY_RETURN | events.PY_YIELD
        if st.step.kind != OUT:
            mask |= events.LINE
        if st.step.kind == INTO:
            mask |= events.CALL
        st.stepped = _StepWatch(frame.f_code, mask)
    elif phase == CALLER:
        st.stepped = _StepWatch(frame.f_code, events.INSTRUCTION)
    if previous is not None and (st.stepped is None or previous.code is not st.stepped.code):
        monitoring.set_local_events(st.tool, previous.code, local_mask(previous.code))
    if st.stepped is not None:
        monitoring.set_local_events(st.tool, st.stepped.code, local_mask(st.stepped.code))
    monitoring.set_events(st.tool, global_mask())
    _refresh_snap()


def bind(frame):
    st = _agent_state
    assert st.stepping is None, f"binding step {st.step.number} while it is bound in phase {st.stepping.phase}"
    assert st.step.kind != BACK, f"binding step back {st.step.number} to a frame"
    target = _target_frame_at(frame, st.step.depth, st.step.code_id)
    st.stepping = _Stepping(DONE, None)
    if target is None:
        _refresh_snap()
        return [(EVT_STEP, st.step.number, STEP_LOSS_FRAME)]
    if _in_library(target.f_code):
        st.step = st.step.in_library()
    watch(FRAME, target)
    return []


def passes_over(code):
    step = _agent_state.step
    return step is not None and not step.library and _in_library(code)


def waiting(frame, started, event=None):
    return assigning(frame) + evaluating_call(frame) + step_waiting(frame, started, event)


def evaluating_call(frame):
    st = _agent_state
    req = st.eval_req
    if (req is None or req.number <= st.eval_done
            or req.thread != _thread.get_native_id()):
        return []
    st.eval_done = req.number
    _refresh_snap()
    target = _target_frame_at(frame, req.depth, req.code_id)
    if target is None:
        payload = [req.number, 0, 0, 'the frame is no longer where microscope found it', 'RuntimeError']
    else:
        local = st.local
        was_eval = getattr(local, 'evaluating', False)
        local.evaluating = True
        try:
            compiled = compile(req.expr, '<call>', 'eval')
            val = eval(compiled, target.f_globals, target.f_locals)
            st.kept.append(val)
            try:
                text = repr(val)
            except Exception as repr_exc:  # user-eval: arbitrary __repr__ failure
                text = f'<repr failed: {type(repr_exc).__name__}: {repr_exc}>'
            if len(text) > 2000:
                text = text[:2000] + '…'
            payload = [req.number, 1, id(val), text, type(val).__name__]
        except Exception as exc:  # user-eval: report arbitrary eval error to debugger
            payload = [req.number, 0, 0, f'{type(exc).__name__}: {exc}', type(exc).__name__]
        finally:
            local.evaluating = was_eval
    data = _json_dumps(payload).encode('utf-8', 'backslashreplace')
    buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
    return [(EVT_EVALUATED, len(data), ctypes.addressof(buf), buf)]


def assigning(frame):
    st = _agent_state
    req = st.assignment
    if (req is None or req.number <= st.assigned
            or req.thread != _thread.get_native_id()):
        return []
    st.assigned = req.number
    _refresh_snap()
    target = _target_frame_at(frame, req.depth, req.code_id)
    if target is None:
        return [(EVT_ASSIGNED, req.number, ASSIGN_ERR_FRAME)]
    given = assigned_value(target, req.value)
    if given is _MISSING:
        return [(EVT_ASSIGNED, req.number, ASSIGN_ERR_OBJECT)]
    if sys.version_info < (3, 13):
        return [(EVT_ASSIGNED, req.number, ASSIGN_ERR_REFUSED)]
    try:
        variables = target.f_locals
        old = variables.get(req.name, _MISSING)
        variables[req.name] = given
    except Exception:  # fail-safe: custom f_locals mapping may refuse store
        return [(EVT_ASSIGNED, req.number, ASSIGN_ERR_REFUSED)]
    if old is not _MISSING:
        st.kept.append(old)
    return [(EVT_ASSIGNED, req.number, ASSIGN_STATUS_OK)]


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
    st = _agent_state
    with lock:
        kept = st.kept[:]
        st.kept.clear()
    del kept


def step_waiting(frame, started, event):
    st = _agent_state
    if (st.tool is None or st.step is None or st.stepping is not None
            or st.step.thread != _thread.get_native_id()):
        return []
    if st.step.kind == BACK:
        return returned(frame, event)
    if st.step.kind in _NATIVE_STEPS:
        return native_step_waiting(frame, event)
    assert st.step_generation is not None, f"step {st.step.number} has no generation"
    if st.step_generation <= started:
        st.stepping = _Stepping(DONE, None)
        _refresh_snap()
        return [(EVT_STEP, st.step.number, STEP_LOSS_LATE)]
    return bind(frame)


def native_step_waiting(frame, event):
    st = _agent_state
    kind = st.step.kind
    regular = kind - 4
    chain = _frame_chain(frame)
    depth = len(chain) - 1
    target_depth = st.step.depth
    target_code = st.step.code_id
    origin = _target_frame_at(frame, target_depth, target_code)
    if origin is not None and _in_library(origin.f_code):
        st.step = st.step.in_library()
    if event == 'LINE' and passes_over(frame.f_code):
        return []
    if event is None:
        st.step = st.step.with_kind(regular)
        index = len(chain) - 1 - target_depth
        if not 0 <= index < len(chain) or id(chain[index].f_code) != target_code:
            st.stepping = _Stepping(DONE, None)
            return finish()
        return bind(frame)
    if depth == target_depth and id(frame.f_code) == target_code:
        if event == 'LINE':
            if kind in (NATIVE_INTO, NATIVE_OVER):
                st.stepping = _Stepping(DONE, None)
                return finish()
            st.step = st.step.with_kind(OUT)
            return bind(frame)
        if event in ('PY_RETURN', 'PY_YIELD', 'PY_UNWIND'):
            st.step = st.step.with_kind(regular)
            st.stepping = _Stepping(FRAME, frame)
            return leave(frame)
        return []
    if depth > target_depth:
        if kind == NATIVE_INTO and event == 'LINE':
            st.stepping = _Stepping(DONE, None)
            return finish()
        st.step = st.step.with_kind(regular)
        return bind(frame)
    if event == 'LINE':
        st.stepping = _Stepping(DONE, None)
        return finish()
    return []


def returned(frame, event):
    st = _agent_state
    assert st.step.kind == BACK, f"step {st.step.number} of kind {st.step.kind} ends as a step back"
    assert st.stepping is None, f"step back {st.step.number} is already bound"
    if event != 'LINE' or passes_over(frame.f_code):
        return []
    depth = 0
    caller = frame.f_back
    while caller is not None:
        depth += 1
        caller = caller.f_back
    if depth > st.step.depth or (depth == st.step.depth and id(frame.f_code) != st.step.code_id):
        return []
    st.stepping = _Stepping(DONE, None)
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


def native_library(callable):
    """Whether a native function is of the standard library, such as `math.sqrt`."""
    owner = _objclass(callable) if type(callable) is _METHOD else _bound_to(callable)
    if type(owner) is not _MODULE:
        name = _module(owner if type(callable) is _METHOD else type(owner))
        owner = sys.modules.get(name) if type(name) is str else None
    file = dict.get(owner.__dict__, '__file__') if type(owner) is _MODULE else None
    return type(file) is str and _is_stdlib_file(file)


def builtin_type(cls):
    module = _module(cls)
    return type(module) is str and module == 'builtins'


def finish():
    st = _agent_state
    number = st.step.number
    kind = st.step.kind
    ret = st.step_return
    st.step_return = None
    watch(DONE, None)
    if kind == OUT and ret is not None:
        func_name, retval = ret
        data = _json_dumps([number, id(retval), func_name]).encode('utf-8', 'backslashreplace')
        buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
        return [(EVT_STEP_RETURNED, len(data), ctypes.addressof(buf), (buf, retval))]
    return [(EVT_STEP, number, STEP_STATUS_DONE)]


def leave(frame):
    st = _agent_state
    assert st.stepping.phase in (FRAME, CALLER), (
        f"step {st.step.number} leaves a frame in phase {st.stepping.phase}"
    )
    caller = frame.f_back
    while caller is not None and passes_over(caller.f_code):
        if frame.f_code.co_flags & SUSPENDS and not caller.f_code.co_flags & SUSPENDS:
            # Its event loop. What awaits the coroutine is not among the callers.
            caller = None
        else:
            frame, caller = caller, caller.f_back
    if caller is None:
        watch(THREAD, None)
    else:
        watch(CALLER, caller)
    return []


def step_event(event, code, frame, arguments):
    st = _agent_state
    phase = st.stepping.phase
    target = st.stepping.frame
    assert phase != DONE, f"step {st.step.number} takes an event after it ended"
    kind = st.step.kind
    if frame is target:
        if phase == FRAME:
            if event == 'CALL':
                if (kind == INTO and native(arguments[0])
                        and (st.step.library or not native_library(arguments[0]))):
                    return [(EVT_STEP_CALLS, st.step.number, id(arguments[0]))]
                return []
            if event == 'LINE' and kind != OUT:
                return finish()
            if event == 'PY_YIELD' and code.co_flags & SUSPENDS:
                if kind == INTO:
                    st.step = st.step.with_kind(OVER)
                    watch(FRAME, target)
                return []
            if event == 'PY_RETURN' and arguments:
                st.step_return = (code.co_qualname, arguments[0])
                st.kept.append(arguments[0])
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
            and _thread.get_native_id() == st.step.thread and not passes_over(code)):
        return finish()
    return []
