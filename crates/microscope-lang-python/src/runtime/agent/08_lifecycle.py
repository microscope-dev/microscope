def _acquire_tool_id():
    # Prefer unreserved sys.monitoring IDs (3, 4) so pdb (0), coverage (1),
    # and profilers (2) remain free for the target program.
    for candidate in (3, 4, 5, 1, 2, 0):
        try:
            monitoring.use_tool_id(candidate, "microscope")
        except ValueError:
            continue
        return candidate
    return None


def _parse_exc_filter_names(exc_filter):
    if exc_filter and exc_filter != '*':
        parts = tuple(p.strip() for p in exc_filter.split(',') if p.strip())
        return frozenset(parts) if parts else None
    return None


def _validate_probe(raw):
    if type(raw) not in (list, tuple):
        raise CommandError("invalid microscope monitoring probe collection")
    probe = tuple(raw)
    if (len(probe) not in (6, 10) or probe[0] not in LOCAL + OTHER
            or type(probe[1]) is not int or probe[1] not in (1, 2)
            or type(probe[2]) is not int or not 0 < probe[2] < 2**64
            or not isinstance(probe[3], str)
            or type(probe[4]) is not int or not 0 <= probe[4] < 2**32
            or (probe[4] and probe[0] != "LINE")
            or not isinstance(probe[5], str)):
        raise CommandError("invalid microscope monitoring probe")
    if len(probe) == 6:
        return _Probe(probe[0], probe[1], probe[2], probe[3], probe[4], probe[5], key=probe)
    cond, hc, log_msg, init_hits = probe[6], probe[7], probe[8], probe[9]
    if cond is not None and not isinstance(cond, str):
        raise CommandError("invalid microscope monitoring probe condition")
    hc_norm = None
    if hc is not None:
        if (type(hc) not in (list, tuple) or len(hc) != 2
                or hc[0] not in ('==', '!=', '<', '<=', '>', '>=', '%')
                or type(hc[1]) is not int or not 0 <= hc[1] < 2**64):
            raise CommandError("invalid microscope monitoring probe hit condition")
        hc_norm = (hc[0], hc[1])
    if log_msg is not None and not isinstance(log_msg, str):
        raise CommandError("invalid microscope monitoring probe log message")
    if type(init_hits) is not int or not 0 <= init_hits < 2**64:
        raise CommandError("invalid microscope monitoring probe hit count")
    key = (probe[0], probe[1], probe[2], probe[3], probe[4], probe[5],
           cond, hc_norm, log_msg, init_hits)
    return _Probe(
        probe[0], probe[1], probe[2], probe[3], probe[4], probe[5],
        condition=cond, hit_condition=hc_norm, log_message=log_msg,
        init_hits=init_hits, extended=True, key=key,
    )


def _validate_probes(wanted_probes):
    if type(wanted_probes) not in (list, tuple):
        raise CommandError("invalid microscope monitoring probe collection")
    return tuple(_validate_probe(raw) for raw in wanted_probes)


def _validate_step(wanted_step):
    if wanted_step is None:
        return None
    if (type(wanted_step) not in (list, tuple) or len(wanted_step) != 6
            or any(type(field) is not int for field in wanted_step)
            or not 0 < wanted_step[0] < 2**64
            or wanted_step[1] not in (INTO, OVER, OUT, BACK, NATIVE_INTO, NATIVE_OVER, NATIVE_OUT)
            or not 0 < wanted_step[2] < 2**64 or not 0 <= wanted_step[3] < 2**32
            or not 0 < wanted_step[4] < 2**64 or wanted_step[5] not in (0, 1)):
        raise CommandError("invalid microscope step")
    return _Step(*wanted_step)


def _validate_exceptions(wanted_exceptions):
    if type(wanted_exceptions) in (list, tuple) and len(wanted_exceptions) == 2:
        exc_bits, exc_filt = wanted_exceptions
        if (type(exc_bits) is not int
                or not 0 <= exc_bits <= (RAISED | UNCAUGHT | USER_UNCAUGHT)
                or (exc_filt is not None and type(exc_filt) is not str)):
            raise CommandError("invalid microscope exceptions")
        return exc_bits, exc_filt
    if (type(wanted_exceptions) is not int
            or not 0 <= wanted_exceptions <= (RAISED | UNCAUGHT | USER_UNCAUGHT)):
        raise CommandError("invalid microscope exceptions")
    return wanted_exceptions, None


def valid_eval(wanted):
    if (type(wanted) not in (list, tuple) or len(wanted) != 5
            or any(type(field) is not int for field in wanted[:4])
            or not 0 < wanted[0] < 2**64 or not 0 < wanted[1] < 2**64
            or not 0 <= wanted[2] < 2**32 or not 0 < wanted[3] < 2**64
            or type(wanted[4]) is not str):
        raise CommandError("invalid microscope eval request")
    return _EvalReq(wanted[0], wanted[1], wanted[2], wanted[3], wanted[4])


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
    return _Assignment(wanted[0], wanted[1], wanted[2], wanted[3], wanted[4], value)


def _reconfigure_in_place(wanted_generation, wanted_step, wanted_exceptions,
                          wanted_exc_filter, wanted_assignment, wanted_eval, kept):
    st = _agent_state
    try:
        st.configured_in = _getpid()
        st.generation = wanted_generation
        st.assignment = wanted_assignment
        st.eval_req = wanted_eval
        st.raising = wanted_exceptions
        st.exc_filter = wanted_exc_filter
        st.exc_filter_names = _parse_exc_filter_names(wanted_exc_filter)
        st.pause_requested = False
        st.step_return = None
        if kept is None:
            if st.stepped is not None:
                prev_code = st.stepped.code
                st.stepped = None
                monitoring.set_local_events(st.tool, prev_code, local_mask(prev_code))
            st.step = wanted_step
            st.stepping = None
            st.step_generation = st.generation
        monitoring.set_events(st.tool, global_mask())
        monitoring.restart_events()
        _refresh_snap()
    except Exception:  # fail-safe: report Configuration failure instead of crashing target
        return failed(st.generation)
    except BaseException:
        interrupted(st.generation)
        raise
    return (EVT_ARMED, st.generation, st.tool)


def _compile_extended_probes(probes):
    st = _agent_state
    active_numbers = set()
    for probe in probes:
        if not probe.extended:
            continue
        number = probe.number
        active_numbers.add(number)
        cond_code = None
        cond_err = None
        if probe.condition is not None:
            try:
                cond_code = compile(probe.condition, '<breakpoint condition>', 'eval')
            except SyntaxError as exc:
                cond_err = f'{type(exc).__name__}: {exc}'
        log_segs = _parse_log_template(probe.log_message) if probe.log_message is not None else None
        st.compiled[number] = _CompiledProbe(cond_code, cond_err, probe.hit_condition, log_segs)
        pkey = (
            probe.event, probe.path, probe.line, probe.qualname,
            probe.condition, probe.hit_condition, probe.log_message,
        )
        with st.hits_lock:
            if st.probe_keys.get(number) != pkey or probe.init_hits > st.hit_counts.get(number, 0):
                st.hit_counts[number] = probe.init_hits
            st.probe_keys[number] = pkey
    with st.hits_lock:
        for stale in [n for n in st.hit_counts if n not in active_numbers]:
            st.hit_counts.pop(stale, None)
            st.probe_keys.pop(stale, None)


def _install_transport_locked(library, replacement):
    global hook
    st = _agent_state
    _close_wake_locked()
    st.file_lines.clear()
    st.complete_files.clear()
    st.library = replacement.native
    hook = replacement.hook
    st.control = replacement.control
    st.sequence = replacement.sequence
    st.shm_state = replacement.state
    st.wake_fd = replacement.wake_fd
    st.owner = library
    st.acked_gen = -1
    if st.shm_state is not None:
        st.shm_state[0] = 0 if st.wake_fd is None else (st.wake_fd + 1)


def configure(library, wanted_generation, wanted_probes, replacement=None,
              wanted_step=None, wanted_exceptions=0, wanted_assignment=None, wanted_eval=None):
    st = _agent_state
    if type(wanted_generation) is not int or not 0 <= wanted_generation < 2**64:
        raise CommandError("invalid microscope generation")
    if library == st.owner and wanted_generation <= st.generation:
        return None

    wanted_probes = _validate_probes(wanted_probes)
    wanted_step = _validate_step(wanted_step)
    wanted_exceptions, wanted_exc_filter = _validate_exceptions(wanted_exceptions)
    if wanted_assignment is not None:
        wanted_assignment = valid_assignment(wanted_assignment)
    if wanted_eval is not None:
        wanted_eval = valid_eval(wanted_eval)
    if library != st.owner and replacement is None:
        raise RuntimeError("microscope transport owner changed during preparation")

    kept = (st.step, st.stepping, st.step_generation) if (
        wanted_step is not None and st.step is not None and st.step.number == wanted_step.number
    ) else None
    if (library == st.owner and st.tool is not None
            and monitoring.get_tool(st.tool) == "microscope"
            and wanted_probes == st.probes
            and (wanted_probes or wanted_step is not None or wanted_exceptions)):
        return _reconfigure_in_place(
            wanted_generation, wanted_step, wanted_exceptions,
            wanted_exc_filter, wanted_assignment, wanted_eval, kept,
        )

    clear()
    if library != st.owner:
        _install_transport_locked(library, replacement)
    st.configured_in = _getpid()
    st.generation = wanted_generation
    st.assignment = wanted_assignment
    st.eval_req = wanted_eval
    if not wanted_probes and wanted_step is None and not wanted_exceptions:
        _refresh_snap()
        return (EVT_ARMED, st.generation, 6)

    st.tool = _acquire_tool_id()
    if st.tool is None:
        _refresh_snap()
        return (EVT_FAILED, st.generation, FAIL_TOOL_EXHAUSTED)

    try:
        st.probes = wanted_probes
        st.raising = wanted_exceptions
        st.exc_filter = wanted_exc_filter
        st.exc_filter_names = _parse_exc_filter_names(wanted_exc_filter)
        _compile_extended_probes(st.probes)
        for event in LOCAL + OTHER + STEPPING:
            monitoring.register_callback(st.tool, getattr(events, event), callback(event))
        monitoring.set_events(st.tool, global_mask())

        if any(probe.event in LOCAL for probe in st.probes):
            for code in running_code():
                discover(code)
            _validate_known_files()
        if kept is not None:
            st.step, st.stepping, st.step_generation = kept
            if st.stepping is not None and st.stepping.phase != DONE:
                watch(st.stepping.phase, st.stepping.frame)
        else:
            st.step = wanted_step
            st.step_generation = st.generation

        monitoring.set_events(st.tool, global_mask())
        monitoring.restart_events()
        _refresh_snap()
    except Exception:  # fail-safe: report Configuration failure instead of crashing target
        return failed(st.generation)
    except BaseException:
        interrupted(st.generation)
        raise
    return (EVT_ARMED, st.generation, st.tool)


def apply(library, wanted_generation, wanted_probes, wanted_step=None, wanted_exceptions=0):
    st = _agent_state
    local = st.local
    was_busy = getattr(local, 'busy', False)
    local.busy = True
    if not was_busy:
        local.suppressed = None
        local.interruption = None
        local.context = None
    try:
        with lock:
            local.context = (hook, st.owner, st.generation)
            started = st.generation
            needs_transport = library != st.owner

        if needs_transport:
            _stop_command_thread(detach_bootstrap=True)
        replacement = transport(library) if needs_transport else None
        with lock:
            next_hook = hook if replacement is None else replacement.hook
            local.context = (next_hook, library, wanted_generation)
            report = configure(
                library, wanted_generation, wanted_probes, replacement,
                wanted_step, wanted_exceptions,
            )
            assert st.owner == library, "the transport's owner is not the library that configured it"
            missed = interference()
            if missed is not None:
                report = missed
            report_hook, report_owner, report_generation = hook, st.owner, st.generation
            should_start = st.wake_fd is not None and st.cmd_done is None
        if should_start:
            _start_command_thread()
        _flush_bindings()
        if report is not None:
            emit(report, report_hook, report_owner, report_generation)
        local.context = None
        with lock:
            notices = waiting(_getframe(1), started)
            report_hook, report_owner, report_generation = hook, st.owner, st.generation
        for notice in notices:
            if notice[0] in (EVT_BREAKPOINT, EVT_STEP, EVT_EXCEPTION):
                _record_stop_frame(_getframe(1))
            emit(notice, report_hook, report_owner, report_generation)
    except BaseException:
        if local.context is not None or getattr(local, 'interruption', None) is not None:
            emit_interruption()
        raise
    finally:
        local.context = None
        local.busy = was_busy


def forking():
    local = _agent_state.local
    if getattr(local, 'forking', False):
        return
    _stop_command_thread()
    lock.acquire()
    local.forking = True


def forked_parent():
    st = _agent_state
    local = st.local
    if getattr(local, 'forking', False):
        local.forking = False
        lock.release()
        if st.wake_fd is not None and st.cmd_done is None:
            _start_command_thread()


def forked():
    st = _agent_state
    local = st.local
    st.eval_req = None
    st.step_return = None
    st.acked_gen = -1
    lock._at_fork_reinit()
    st.hits_lock = _thread.allocate_lock()
    st.log_lock = _thread.allocate_lock()
    st.binding_lock = _thread.allocate_lock()
    st.binding_flush_lock = _thread.allocate_lock()
    st.log_queue.clear()
    st.binding_queue.clear()
    st.hit_counts.clear()
    st.probe_keys.clear()
    st.file_lines.clear()
    st.complete_files.clear()
    local.forking = local.busy = local.evaluating = False
    local.internal = 0
    if st.configured_in == _getpid():
        return
    if st.shm_state is not None:
        st.shm_state[0] = 0xffffffff
    for fd in (st.cmd_stop_r, st.cmd_stop_w):
        if fd is not None:
            try:
                _os_close(fd)
            except OSError:
                pass
    st.cmd_stop_r = None
    st.cmd_stop_w = None
    st.cmd_done = None
    st.cmd_tid = 0
    _close_wake_locked()
    try:
        clear()
    except Exception:  # fail-safe: post-fork child cleanup must never fail fork
        pass


def _on_exit():
    _flush_logs()
    _stop_command_thread(detach_bootstrap=True)


_register_at_fork(before=forking, after_in_parent=forked_parent, after_in_child=forked)
_atexit.register(_on_exit)


def _collect_internal_codes(ns):
    pending_codes = []
    fn_type = type(matches)
    for value in tuple(ns.values()):
        if type(value) is fn_type and value.__globals__ is ns:
            pending_codes.append(value.__code__)
        elif isinstance(value, type):
            for attr in tuple(value.__dict__.values()):
                fn = attr
                if isinstance(attr, (classmethod, staticmethod)):
                    fn = attr.__func__
                elif isinstance(attr, property):
                    fn = attr.fget
                if type(fn) is fn_type and fn.__globals__ is ns:
                    pending_codes.append(fn.__code__)
    seen = set()
    while pending_codes:
        code = pending_codes.pop()
        seen.add(id(code))
        pending_codes.extend(v for v in code.co_consts if type(v) is CODE)
    return frozenset(seen)


INTERNAL = _collect_internal_codes(globals())
if FREE_THREADED and sys.version_info < (3, 14):
    raise RuntimeError("microscope cannot find running code safely: 3.13's free-threaded "
                       "collector stops listing code once a second thread starts")
if FREE_THREADED and not gc.is_tracked(matches.__code__):
    raise RuntimeError("microscope cannot find running code safely: this "
                       "free-threaded build's collector does not track code")


_microscope_loaded = 2
