_FAST_FALLTHROUGH = object()
_FAST_NOOP = object()

_STOP_EVENTS = (
    EVT_BREAKPOINT,
    EVT_STEP,
    EVT_EXCEPTION,
    EVT_STEP_RETURNED,
    EVT_MANAGED_HITS,
    EVT_PAUSED,
)


def _can_disable(st, snap, seq):
    return st.snap is snap and (seq is None or seq() <= snap.generation)


def _drain_waiting(frame, started, event):
    st = _agent_state
    with lock:
        notices = waiting(frame, started, event)
        report_hook, report_owner, report_generation = hook, st.owner, st.generation
        snap_after = st.snap
    while notices:
        notice = notices.pop(0)
        if notice[0] in _STOP_EVENTS:
            _flush_logs()
            _record_stop_frame(frame)
        if emit(notice, report_hook, report_owner, report_generation):
            with lock:
                notices = waiting(frame, started, event)
                report_hook, report_owner, report_generation = hook, st.owner, st.generation
                snap_after = st.snap
    return snap_after


def _emit_fast_extended(matched_ext, code, frame, snap, event):
    st = _agent_state
    managed_hits, should_flush = _eval_extended_probes(matched_ext, code, frame, snap.compiled)
    if not managed_hits:
        if should_flush:
            _flush_logs()
        return
    _flush_logs()
    _record_stop_frame(frame)
    notice = _pack_managed_hits(managed_hits)
    emit(notice, hook, st.owner, snap.generation)
    _drain_waiting(frame, snap.generation, event)


def _try_fast_jump(st, code, location, unused, snap, seq):
    dst_off = unused[0] if unused else -1
    if dst_off > location:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    dst_line = _offset_line(code, dst_off)
    src_line = _offset_line(code, location)
    if dst_line is None or dst_line != src_line:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    bucket = snap.line_by_num.get(dst_line)
    matched_ext = []
    if bucket is not None:
        for probe in bucket:
            if probe.extended and probe.condition is not None and matches(probe, code):
                matched_ext.append(probe)
    if not matched_ext:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    return matched_ext


def _try_fast_line(st, event, code, location, snap, seq):
    # `event` and `location` parameter names are inspected by concurrency tests.
    bucket = snap.line_by_num.get(location)
    wildcard = snap.line_by_num.get(0)
    if bucket is None and wildcard is None:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    matched_ext = []
    has_legacy = False
    if bucket is not None:
        for probe in bucket:
            if matches(probe, code):
                if probe.extended:
                    matched_ext.append(probe)
                else:
                    has_legacy = True
    if wildcard is not None:
        for probe in wildcard:
            if matches(probe, code):
                if probe.extended:
                    matched_ext.append(probe)
                else:
                    has_legacy = True
    if not matched_ext and not has_legacy:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    if not has_legacy:
        return matched_ext
    return _FAST_FALLTHROUGH


def _try_fast_func(st, event, code, snap, seq):
    if not snap.has_local and not snap.func_probes:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    has_match = False
    for probe in snap.probes:
        if probe.event in LOCAL and matches(probe, code):
            has_match = True
            break
    if not has_match:
        return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
    prev = st.discovered.get(id(code))
    if prev is not None and prev() is code:
        matched_ext = []
        has_legacy = False
        for probe in snap.func_probes:
            if probe.event == event and matches(probe, code):
                if probe.extended:
                    matched_ext.append(probe)
                else:
                    has_legacy = True
        if not matched_ext and not has_legacy:
            return _DISABLE if _can_disable(st, snap, seq) else _FAST_NOOP
        if not has_legacy:
            return matched_ext
    return _FAST_FALLTHROUGH


def _try_fast_throw(st, code, snap):
    if not snap.other_probes:
        if not snap.has_local:
            return _FAST_NOOP
        prev = st.discovered.get(id(code))
        if prev is not None and prev() is code:
            return _FAST_NOOP
        for probe in snap.probes:
            if probe.event in LOCAL and matches(probe, code):
                return _FAST_FALLTHROUGH
        return _FAST_NOOP
    return _FAST_FALLTHROUGH


def _collect_slow_notices(event, code, location, unused, frame):
    # `event`, `code`, and `location` locals are inspected by concurrency tests.
    st = _agent_state
    local = st.local
    ext_to_eval = ()
    compiled_map = None
    with lock:
        started = st.generation
        notices = []
        changed = pending()
        local.context = None
        if changed is not None:
            notices.append(changed)
        if st.tool is not None:
            try:
                if event in ('PY_START', 'PY_RESUME', 'PY_THROW'):
                    local.context = (hook, st.owner, st.generation)
                    discover(code)
                    local.context = None
                if event == 'JUMP':
                    dst_off = unused[0] if unused else -1
                    if dst_off <= location:
                        dst_line = _offset_line(code, dst_off)
                        src_line = _offset_line(code, location)
                        if dst_line is not None and dst_line == src_line:
                            ext_to_eval = _matching_extended(event, code, dst_line)
                            compiled_map = dict(st.compiled)
                else:
                    notices.extend(together(dispatch(event, code, location)))
                    ext_to_eval = _matching_extended(event, code, location)
                    if ext_to_eval:
                        compiled_map = dict(st.compiled)
                if st.stepping is not None and st.stepping.phase != DONE:
                    notices.extend(step_event(event, code, frame, unused))
                if st.pause_requested and event == 'LINE' and not _is_helper_thread():
                    _clear_pause_locked()
                    notices.append((EVT_PAUSED, 0, 0))
                if st.raising and event in ('RAISE', 'PY_UNWIND'):
                    notices.extend(exception_event(event, frame, unused[0]))
            except RecursionError:
                local.context = None
                st.recursion_skips += 1
                return None
            except Exception as exc:  # fail-safe: own monitoring errors disarm; user/signal errors propagate
                if _is_own_error(exc):
                    local.context = None
                    notices = [failed(st.generation)]
                else:
                    if local.context is not None:
                        interrupted(st.generation)
                    raise
            except BaseException:
                if local.context is not None:
                    interrupted(st.generation)
                raise
        missed = interference()
        if missed is not None:
            notices = [missed]
            ext_to_eval = ()
        report_hook, report_owner, report_generation = hook, st.owner, st.generation
    return started, notices, ext_to_eval, compiled_map, report_hook, report_owner, report_generation


def _drain_slow_notices(notices, report_hook, report_owner, report_generation,
                        event, code, location, frame):
    st = _agent_state
    emitted = set()
    while notices:
        notice = notices.pop(0)
        if notice[0] in _STOP_EVENTS:
            _flush_logs()
            _record_stop_frame(frame)
        superseded = emit(notice, report_hook, report_owner, report_generation)
        emitted.update(reported(notice))
        if superseded:
            with lock:
                notices = [] if st.tool is None else together([
                    hit for hit in dispatch(event, code, location)
                    if hit[:2] not in emitted])
                report_hook, report_owner, report_generation = hook, st.owner, st.generation
    return emitted


def _run_slow_path(event, code, location, unused, frame):
    st = _agent_state
    local = st.local
    local.busy = True
    local.suppressed = None
    local.interruption = None
    local.context = None
    try:
        collected = _collect_slow_notices(event, code, location, unused, frame)
        if collected is None:
            return None
        (started, notices, ext_to_eval, compiled_map,
         report_hook, report_owner, report_generation) = collected
        _flush_bindings()
        if ext_to_eval and compiled_map is not None:
            managed_hits, should_flush = _eval_extended_probes(
                ext_to_eval, code, frame, compiled_map)
            if managed_hits:
                notices.append(_pack_managed_hits(managed_hits))
            elif should_flush:
                _flush_logs()
        emitted = _drain_slow_notices(
            notices, report_hook, report_owner, report_generation,
            event, code, location, frame)
        wait_event = 'LINE' if event == 'JUMP' else event
        snap_after = _drain_waiting(frame, started, wait_event)
        if (event in ('PY_START', 'PY_RESUME', 'LINE', 'JUMP')
                and snap_after.tool is not None and not snap_after.step_active
                and not snap_after.has_assign and not emitted and not ext_to_eval):
            if _can_disable(st, snap_after, st.sequence):
                return _DISABLE
        # A step that passes over the library needs none of its events, and the
        # next command brings them back.
        if (event in ('PY_START', 'PY_RESUME', 'LINE') and st.stepping is not None
                and snap_after.step_active and not st.pause_requested
                and not snap_after.has_assign and not emitted and not ext_to_eval
                and passes_over(code) and _can_disable(st, snap_after, st.sequence)):
            return _DISABLE
        return None
    except RecursionError:
        st.recursion_skips += 1
        return None
    except BaseException:
        if local.context is not None or getattr(local, 'interruption', None) is not None:
            emit_interruption()
        raise
    finally:
        local.context = None
        local.busy = False


def callback(event):
    assert event in LOCAL + OTHER + STEPPING, f"a callback for {event}"
    st = _agent_state
    local = st.local

    def report(code, location, *unused):
        if id(code) in INTERNAL:
            return None
        if getattr(local, 'evaluating', False) or getattr(local, 'internal', 0):
            return None
        if getattr(local, 'busy', False):
            with lock:
                try:
                    if st.tool is not None and would_report(event, code, location):
                        local.suppressed = (st.generation, st.owner, hook)
                except Exception:  # fail-safe: never raise out of monitoring callback on re-entry
                    local.suppressed = (st.generation, st.owner, hook)
            return None
        if st.kept:
            release()

        # Lock-free fast path (safe on 3.14t): return DISABLE for code/lines
        # without breakpoints when no step, assignment, or pending command is
        # active, and evaluate extended probes without acquiring `lock`.
        snap = st.snap
        seq = st.sequence
        if (snap.tool is not None and not snap.step_active and not snap.has_assign
                and (seq is None or seq() <= snap.generation)):
            fast = _FAST_FALLTHROUGH
            if event == 'LINE':
                fast = _try_fast_line(st, event, code, location, snap, seq)
            elif event == 'JUMP':
                fast = _try_fast_jump(st, code, location, unused, snap, seq)
            elif event in ('PY_START', 'PY_RESUME'):
                fast = _try_fast_func(st, event, code, snap, seq)
            elif event == 'PY_THROW':
                fast = _try_fast_throw(st, code, snap)
            if fast is _DISABLE:
                return _DISABLE
            if fast is _FAST_NOOP:
                return None
            if fast is not _FAST_FALLTHROUGH:
                wait_event = 'LINE' if event == 'JUMP' else event
                _emit_fast_extended(fast, code, _getframe(1), snap, wait_event)
                return None

        return _run_slow_path(event, code, location, unused, _getframe(1))
    return report
