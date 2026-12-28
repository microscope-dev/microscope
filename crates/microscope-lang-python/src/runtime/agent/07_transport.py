def discover(code):
    st = _agent_state
    assert st.tool is not None, "discovering code without a tool"
    identity = id(code)
    previous = st.discovered.get(identity)
    if previous is not None and previous() is code:
        return
    _validate_code_bindings(code)
    mask = local_mask(code)
    if mask:
        if monitoring.get_local_events(st.tool, code):
            monitoring.set_local_events(st.tool, code, 0)
        monitoring.set_local_events(st.tool, code, mask)

    def expired(reference):
        if _is_finalizing() or not lock.acquire(blocking=False):
            return
        try:
            if st.discovered.get(identity) is reference:
                st.discovered.pop(identity, None)
        finally:
            lock.release()
    st.discovered[identity] = _weakref.ref(code, expired)
    assert st.discovered[identity]() is code, "discovered code is not the code it names"


def running_code():
    st = _agent_state
    if FREE_THREADED:
        return [
            code for code in _objects()
            if type(code) is CODE
            and any(probe.event in LOCAL and matches(probe, code) for probe in st.probes)
        ]
    codes = []
    for frame in sys._current_frames().values():
        while frame is not None:
            codes.append(frame.f_code)
            frame = frame.f_back
    return codes


def failed(wanted_generation, reason=FAIL_CONFIGURATION):
    st = _agent_state
    st.generation = wanted_generation
    try:
        clear()
    except Exception:  # fail-safe: report Cleanup failure if disarming raises
        return (EVT_FAILED, st.generation, FAIL_CLEANUP)
    return (EVT_FAILED, st.generation, reason)


def interference():
    st = _agent_state
    local = st.local
    missed = getattr(local, 'suppressed', None)
    local.suppressed = None
    if missed is not None:
        number, report_owner, report_hook = missed
        if number == st.generation and report_owner == st.owner and report_hook is hook:
            return failed(number, FAIL_REENTRY)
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
    st = _agent_state
    assert st.sequence is not None, "a command is read before a transport is loaded"
    wanted_generation = st.sequence()
    if wanted_generation <= st.generation:
        return None
    st.local.context = (hook, st.owner, wanted_generation)
    try:
        ctrl = st.control
        if (bytes(ctrl[:8]) != CONTROL_MAGIC
                or int.from_bytes(bytes(ctrl[20:24]), 'little') != CONTROL_CAPACITY
                or bytes(ctrl[24:32]) != bytes(8)):
            raise CommandError('invalid microscope command header')
        length = int.from_bytes(bytes(ctrl[16:20]), 'little')
        if not 0 < length <= CONTROL_CAPACITY:
            raise CommandError('invalid microscope command length')
        decoded = request(bytes(ctrl[CONTROL_HEADER:CONTROL_HEADER + length]))
        if (type(decoded) is not list or len(decoded) not in (2, 3, 4, 5, 6)
                or type(decoded[0]) is not int or decoded[0] != wanted_generation):
            raise CommandError('invalid microscope command generation')
        wanted_step = decoded[2] if len(decoded) >= 3 else None
        wanted_exceptions = decoded[3] if len(decoded) >= 4 else 0
        wanted_assignment = decoded[4] if len(decoded) >= 5 else None
        wanted_eval = decoded[5] if len(decoded) == 6 else None
        return configure(
            st.owner, wanted_generation, decoded[1],
            wanted_step=wanted_step,
            wanted_exceptions=wanted_exceptions,
            wanted_assignment=wanted_assignment,
            wanted_eval=wanted_eval,
        )
    except (CommandError, json.JSONDecodeError, UnicodeDecodeError):
        return failed(wanted_generation)
    except BaseException:
        interrupted(wanted_generation)
        raise


def emit(report, report_hook, report_owner, report_generation):
    st = _agent_state
    changed = False
    while report is not None:
        assert len(report) in (3, 4), f"a report of kind {report[0]} has {len(report)} fields"
        _flush_bindings()
        if report[0] not in (EVT_ARMED, EVT_FAILED) and report_generation > st.acked_gen:
            ack_tool = st.tool
            if ack_tool is not None and report_owner == st.owner and report_hook is hook:
                report_hook(EVT_ARMED, report_generation, ack_tool)
                if report_generation > st.acked_gen:
                    st.acked_gen = report_generation
        if not (report[0] == EVT_ARMED and report[1] <= st.acked_gen
                and report_owner == st.owner and report_hook is hook):
            report_hook(report[0], report[1], report[2])
            if report[0] == EVT_ARMED and report[1] > st.acked_gen:
                st.acked_gen = report[1]
        with lock:
            if (report_owner != st.owner or report_hook is not hook
                    or report_generation != st.generation):
                return True
            report = pending()
            missed = interference()
            if missed is not None:
                report = missed
            if report is not None:
                report_generation = st.generation
                changed = True
    _flush_bindings()
    return changed


def interrupted(wanted_generation):
    st = _agent_state
    local = st.local
    if getattr(local, 'interruption', None) is None:
        notice = failed(wanted_generation, FAIL_INTERRUPTED)
        local.interruption = (notice, hook, st.owner, wanted_generation)


def emit_interruption():
    st = _agent_state
    local = st.local
    with lock:
        captured = getattr(local, 'interruption', None)
        context = getattr(local, 'context', None)
        if captured is None and context is not None:
            report_hook, report_owner, number = context
            if (report_hook is hook and report_owner == st.owner
                    and number == st.generation):
                interrupted(number)
                captured = local.interruption
            else:
                captured = ((EVT_FAILED, number, FAIL_CLEANUP), report_hook, report_owner, number)
        local.interruption = None
    assert captured is None or len(captured) == 4, f"an interruption has {len(captured)} fields"
    if captured is not None and captured[1] is not None:
        emit(*captured)


def transport(library):
    native_lib = ctypes.PyDLL(library)
    report_hook = getattr(native_lib, HOOK_SYMBOL)
    report_hook.argtypes = (ctypes.c_uint64, ctypes.c_uint64, ctypes.c_uint64)
    report_hook.restype = None
    control = (ctypes.c_ubyte * (CONTROL_HEADER + CONTROL_CAPACITY)).in_dll(
        native_lib, CONTROL_SYMBOL)
    sequence = getattr(native_lib, SEQUENCE_SYMBOL)
    sequence.argtypes = ()
    sequence.restype = ctypes.c_uint64
    shm_state = (ctypes.c_uint32 * 8).in_dll(native_lib, STATE_SYMBOL)
    if (bytes(control[:8]) != CONTROL_MAGIC
            or int.from_bytes(bytes(control[20:24]), 'little') != CONTROL_CAPACITY
            or bytes(control[24:32]) != bytes(8) or sequence() != 0):
        raise RuntimeError('incompatible or already-published microscope control library')
    wake_fd = None
    try:
        wake_fd = _os_open(_join(_dirname(library), 'wake'), _O_RDONLY | _O_NONBLOCK | _O_CLOEXEC)
    except OSError:
        wake_fd = None
    return _Transport(native_lib, report_hook, control, sequence, shm_state, wake_fd)


def _close_wake_locked():
    st = _agent_state
    fd = st.wake_fd
    st.wake_fd = None
    if fd is not None:
        try:
            _os_close(fd)
        except OSError:
            pass


def _on_debugger_gone(owner_lib):
    st = _agent_state
    with lock:
        if st.owner != owner_lib:
            return
        if st.shm_state is not None:
            st.shm_state[0] = 0xffffffff
        try:
            clear()
        except Exception:  # fail-safe: best-effort disarm when debugger disconnects
            pass
        _close_wake_locked()


def _drain_pending(owner_lib):
    st = _agent_state
    local = st.local
    was_busy = getattr(local, 'busy', False)
    local.busy = True
    local.suppressed = None
    local.interruption = None
    local.context = None
    try:
        with lock:
            if st.owner != owner_lib or st.sequence is None:
                return
            report = pending()
            local.context = None
            report_hook, report_owner, report_generation = hook, st.owner, st.generation
        _flush_bindings()
        if report is not None:
            emit(report, report_hook, report_owner, report_generation)
    except BaseException:  # fail-safe: helper thread must not die with unhandled error
        if local.context is not None or getattr(local, 'interruption', None) is not None:
            emit_interruption()
    finally:
        local.context = None
        local.busy = was_busy


def _is_helper_thread():
    tid = _thread.get_native_id()
    if tid == _agent_state.cmd_tid:
        return True
    boot = sys.modules.get('_microscope_bootstrap')
    helper_tid = getattr(boot, 'helper_tid', None)
    return helper_tid is not None and helper_tid() == tid


def _clear_pause_locked():
    st = _agent_state
    if not st.pause_requested:
        return
    st.pause_requested = False
    if st.tool is not None:
        if not st.probes and st.step is None and not st.raising:
            clear()
            return
        monitoring.set_events(st.tool, global_mask())
    _refresh_snap()


def _request_pause_locked():
    st = _agent_state
    st.pause_requested = True
    if st.tool is None:
        st.tool = _acquire_tool_id()
        if st.tool is None:
            st.pause_requested = False
            _refresh_snap()
            return
        for event in LOCAL + OTHER + STEPPING:
            monitoring.register_callback(st.tool, getattr(events, event), callback(event))
    monitoring.set_events(st.tool, global_mask())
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
            if _agent_state.owner == owner_lib:
                if want_pause:
                    _request_pause_locked()
                else:
                    _clear_pause_locked()
    if has_cmd:
        _drain_pending(owner_lib)


def _command_loop(wake_fd, stop_r, owner_lib, done, started):
    st = _agent_state
    tid = _thread.get_native_id()
    st.cmd_tid = tid
    try:
        with open(f'/proc/self/task/{tid}/comm', 'w') as file:
            file.write('microscope')
    except OSError:
        pass
    started.release()
    try:
        while True:
            try:
                timeout_ms = (
                    50 if (st.log_queue or any(p.log_message is not None for p in st.probes))
                    else None
                )
                ready = _wait_readable([wake_fd, stop_r], timeout_ms)
            except InterruptedError:
                continue
            except (OSError, ValueError):
                _on_debugger_gone(owner_lib)
                return
            if not ready:
                if st.log_queue:
                    _flush_logs()
                continue
            if stop_r in ready:
                return
            if wake_fd in ready:
                try:
                    data = _os_read(wake_fd, 4096)
                except (BlockingIOError, InterruptedError):
                    continue
                except OSError:
                    data = b''
                if not data:
                    _on_debugger_gone(owner_lib)
                    return
                _handle_wake_bytes(owner_lib, data)
    finally:
        st.cmd_tid = 0
        done.release()


def _start_command_thread():
    st = _agent_state
    if st.wake_fd is None or st.cmd_done is not None:
        return
    boot = sys.modules.get('_microscope_bootstrap')
    watch_agent = getattr(boot, 'watch_agent', None)
    if watch_agent is not None:
        owner_lib = st.owner
        watch_agent(
            st.wake_fd,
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
    st.cmd_stop_r = stop_r
    st.cmd_stop_w = stop_w
    st.cmd_done = done
    _thread.start_new_thread(_command_loop, (st.wake_fd, stop_r, st.owner, done, started))
    started.acquire()


def _stop_command_thread(detach_bootstrap=False):
    st = _agent_state
    if detach_bootstrap:
        boot = sys.modules.get('_microscope_bootstrap')
        watch_agent = getattr(boot, 'watch_agent', None)
        if watch_agent is not None:
            watch_agent(None, None, None)
    done = st.cmd_done
    if done is None or _thread.get_native_id() == st.cmd_tid:
        return
    tid = st.cmd_tid
    stop_w = st.cmd_stop_w
    stop_r = st.cmd_stop_r
    if stop_w is not None:
        try:
            _os_write(stop_w, b'q')
        except OSError:
            pass
    done.acquire()
    st.cmd_done = None
    st.cmd_stop_r = None
    st.cmd_stop_w = None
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
