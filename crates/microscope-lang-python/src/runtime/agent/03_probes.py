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


def _flush_logs():
    st = _agent_state
    with st.log_lock:
        if not st.log_queue:
            return
        batch = st.log_queue[:]
        st.log_queue.clear()
    report_hook = hook
    if report_hook is None or (st.shm_state is not None and st.shm_state[0] == 0xffffffff):
        return
    try:
        data = _json_dumps(batch).encode('utf-8', 'backslashreplace')
        if not data:
            return
        buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
        report_hook(EVT_LOG_BATCH, len(data), ctypes.addressof(buf))
    except (OSError, ValueError, TypeError, ctypes.ArgumentError, MemoryError):
        pass


def _eval_condition(code_obj, cond_err, code, frame):
    if cond_err is not None:
        return True, cond_err
    if code_obj is None:
        return True, None
    local = _agent_state.local
    was_eval = getattr(local, 'evaluating', False)
    local.evaluating = True
    try:
        result = eval(code_obj, frame.f_globals, frame.f_locals)
        return bool(result), None
    except NameError as exc:
        if getattr(exc, 'name', None) in code.co_varnames:
            return False, None
        return True, f'{type(exc).__name__}: {exc}'
    except Exception as exc:  # user-eval: report arbitrary condition error as hit detail
        return True, f'{type(exc).__name__}: {exc}'
    finally:
        local.evaluating = was_eval


def _format_log_segments(segments, frame):
    parts = []
    local = _agent_state.local
    was_eval = getattr(local, 'evaluating', False)
    local.evaluating = True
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
                except Exception as exc:  # user-eval: format arbitrary logpoint expr error
                    parts.append(['e', expr_text, f'{type(exc).__name__}: {exc}'])
    finally:
        local.evaluating = was_eval
    return parts


def _hit_condition_met(hit_cond, count):
    op, target = hit_cond
    if op == '==':
        return count == target
    if op == '!=':
        return count != target
    if op == '<':
        return count < target
    if op == '<=':
        return count <= target
    if op == '>':
        return count > target
    if op == '>=':
        return count >= target
    return target > 0 and count % target == 0


def _eval_extended_probes(probes_list, code, frame, compiled_map):
    st = _agent_state
    managed_hits = []
    should_flush = False
    for probe in probes_list:
        number = probe.number
        entry = compiled_map.get(number)
        if entry is None:
            continue
        passed, err = _eval_condition(entry.cond_code, entry.cond_err, code, frame)
        if not passed:
            continue
        with st.hits_lock:
            count = st.hit_counts.get(number, 0) + 1
            st.hit_counts[number] = count
        if err is not None:
            managed_hits.append([number, count, err])
            continue
        if entry.hit_cond is not None and not _hit_condition_met(entry.hit_cond, count):
            continue
        if entry.log_segments is not None:
            formatted = _format_log_segments(entry.log_segments, frame)
            with st.log_lock:
                st.log_queue.append([number, count, formatted])
                if len(st.log_queue) >= _LOG_BATCH_LIMIT:
                    should_flush = True
        else:
            managed_hits.append([number, count, None])
    return managed_hits, should_flush


def _pack_managed_hits(managed_hits):
    data = _json_dumps(managed_hits).encode('utf-8', 'backslashreplace')
    buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
    numbers = tuple(hit[0] for hit in managed_hits)
    return (EVT_MANAGED_HITS, len(data), ctypes.addressof(buf), (buf, numbers))


def _refresh_snap():
    st = _agent_state
    line_by_num = {}
    func_probes = []
    other_probes = []
    has_local = False
    for probe in st.probes:
        ev = probe.event
        if ev in LOCAL:
            has_local = True
            if ev == 'LINE':
                ln = st.effective_line.get(probe.number, probe.line)
                bucket = line_by_num.get(ln)
                line_by_num[ln] = (probe,) if bucket is None else bucket + (probe,)
            elif ev in ('PY_START', 'PY_RESUME'):
                func_probes.append(probe)
        else:
            other_probes.append(probe)
    step_active = (
        st.pause_requested
        or (st.step is not None and (st.stepping is None or st.stepping.phase != DONE))
    )
    has_assign = (
        (st.assignment is not None and st.assignment.number > st.assigned)
        or (st.eval_req is not None and st.eval_req.number > st.eval_done)
    )
    st.snap = _Snap(
        st.generation,
        st.tool,
        st.probes,
        step_active,
        st.raising,
        has_assign,
        line_by_num,
        tuple(func_probes),
        tuple(other_probes),
        has_local,
        dict(st.compiled),
    )


def _record_stop_frame(frame):
    shm = _agent_state.shm_state
    if shm is None or frame is None:
        return
    line = frame.f_lineno
    shm[1] = line if type(line) is int and 0 <= line < 0x100000000 else 0
    cid = id(frame.f_code)
    shm[2] = cid & 0xffffffff
    shm[3] = (cid >> 32) & 0xffffffff
    depth = 0
    f = frame.f_back
    while f is not None and depth < 4096:
        depth += 1
        f = f.f_back
    shm[4] = depth & 0xffffffff
    shm[5] = (depth >> 32) & 0xffffffff


def clear():
    st = _agent_state
    if st.tool is not None:
        if not hasattr(monitoring, 'clear_tool_id'):
            monitoring.set_events(st.tool, 0)
            for event in LOCAL + OTHER + STEPPING:
                monitoring.register_callback(st.tool, getattr(events, event), None)
            for reference in tuple(st.discovered.values()):
                code = reference()
                if code is not None and monitoring.get_local_events(st.tool, code):
                    monitoring.set_local_events(st.tool, code, 0)
            if st.stepped is not None:
                monitoring.set_local_events(st.tool, st.stepped.code, 0)
        monitoring.free_tool_id(st.tool)
        st.tool = None
    st.probes = ()
    st.step = None
    st.stepping = None
    st.stepped = None
    st.raising = 0
    st.exc_filter = None
    st.exc_filter_names = None
    st.pause_requested = False
    st.step_return = None
    st.discovered.clear()
    st.resolved.clear()
    st.cwd_paths.clear()
    st.compiled.clear()
    st.line_tables.clear()
    st.effective_line.clear()
    st.reported_bindings.clear()
    with st.binding_lock:
        st.binding_queue.clear()
    _refresh_snap()
    assert st.tool is None, f"tool {st.tool} is still held after clearing"


def dispatch(event, code, location):
    return tuple(
        (probe.kind, probe.number, 0)
        for probe in _agent_state.probes
        if not probe.extended and probe.event == event and matches(probe, code)
        and (not probe.line or (event == "LINE" and probe.line == location))
    )


def _matching_extended(event, code, location):
    st = _agent_state
    target_event = "LINE" if event == "JUMP" else event
    return tuple(
        probe for probe in st.probes
        if probe.extended and probe.event == target_event and matches(probe, code)
        and (not probe.line or (target_event == "LINE"
                                and st.effective_line.get(probe.number, probe.line) == location))
        and (event != "JUMP" or probe.condition is not None)
    )


def together(hits):
    assert all(hit[0] in (EVT_BREAKPOINT, EVT_STEP) for hit in hits), (
        f"hit kinds {[hit[0] for hit in hits]}"
    )
    numbers = [number for kind, number, _ in hits if kind == EVT_BREAKPOINT]
    others = [hit for hit in hits if hit[0] != EVT_BREAKPOINT]
    if len(numbers) < 2:
        return [hit for hit in hits if hit[0] == EVT_BREAKPOINT] + others
    array = (ctypes.c_uint64 * len(numbers))(*numbers)
    return [(EVT_BREAKPOINT, len(numbers), ctypes.addressof(array), array)] + others


def reported(notice):
    assert len(notice) in (3, 4), f"a notice of kind {notice[0]} has {len(notice)} fields"
    if len(notice) == 4:
        if notice[0] == EVT_BREAKPOINT:
            return [(EVT_BREAKPOINT, number) for number in notice[3]]
        if notice[0] == EVT_MANAGED_HITS:
            return [(EVT_BREAKPOINT, number) for number in notice[3][1]]
        return []
    if notice[0] in (EVT_BREAKPOINT, EVT_STEP):
        return [notice[:2]]
    return []


def local_mask(code):
    st = _agent_state
    assert st.tool is not None, "local events asked for without a tool"
    mask = 0
    for probe in st.probes:
        if probe.event in LOCAL and matches(probe, code):
            mask |= getattr(events, probe.event)
            if probe.event == "LINE" and probe.extended and probe.condition is not None:
                mask |= events.JUMP
    if st.stepped is not None and st.stepped.code is code:
        mask |= st.stepped.mask
    return mask


def global_mask():
    st = _agent_state
    assert st.stepping is None or st.step is not None, (
        f"no step is configured, bound in {st.stepping.phase}"
    )
    mask = events.PY_START | events.PY_RESUME | events.PY_THROW
    for probe in st.probes:
        if probe.event in OTHER:
            mask |= getattr(events, probe.event)
    if st.stepping is not None and st.stepping.phase != DONE:
        mask |= events.PY_UNWIND
        if st.step.kind == INTO or st.stepping.phase == THREAD:
            mask |= events.LINE
    elif st.step is not None and st.step.kind == BACK and st.stepping is None:
        mask |= events.LINE
    elif st.step is not None and st.step.kind in _NATIVE_STEPS and st.stepping is None:
        mask |= events.LINE | events.PY_RETURN | events.PY_YIELD | events.PY_UNWIND
        if st.step.kind == NATIVE_INTO:
            mask |= events.CALL
    if st.pause_requested:
        mask |= events.LINE
    if st.raising & (RAISED | UNCAUGHT | USER_UNCAUGHT):
        mask |= events.RAISE
    if st.raising & (UNCAUGHT | USER_UNCAUGHT):
        mask |= events.PY_UNWIND
    return mask


def would_report(event, code, location):
    if dispatch(event, code, location):
        return True
    return (event in ('PY_START', 'PY_RESUME', 'PY_THROW')
            and any(matches(probe, code) and probe.event in LOCAL
                    and (not probe.line or any(line == probe.line
                                               for _, _, line in code.co_lines()))
                    for probe in _agent_state.probes))
