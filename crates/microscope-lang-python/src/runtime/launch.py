import os as _os
import sys as _sys


if _os.environ.get('MICROSCOPE_PYTHON_FOLLOW') == '1':
    _microscope_wake = _os.environ.get('MICROSCOPE_PYTHON_WAKE')
else:
    _microscope_wake = _os.environ.pop('MICROSCOPE_PYTHON_WAKE', None)

    _microscope_path = _os.environ.pop('MICROSCOPE_PYTHON_PATH', None)
    if _microscope_path == '0':
        _os.environ.pop('PYTHONPATH', None)
    elif _microscope_path is not None and _microscope_path.startswith('1'):
        _os.environ['PYTHONPATH'] = _microscope_path[1:]
_microscope_here = _os.path.dirname(_os.path.abspath(__file__))
_sys.path[:] = [_entry for _entry in _sys.path
                if _os.path.abspath(_entry or _os.curdir) != _microscope_here]


def _microscope_bootstrap(wake, here):
    import os
    import select
    import sys
    import time
    import _thread

    if wake is None or os.path.dirname(wake) != here or sys.version_info[:2] not in (
            (3, 12), (3, 13)):
        return

    def own_channel():

        try:
            with open(os.path.join(here, 'pid'), 'rb') as file:
                launched = int(file.read(32))
        except (OSError, ValueError):
            launched = None
        path = wake if launched == os.getpid() else os.path.join(here, f'wake-{os.getpid()}')
        try:
            return os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
        except OSError:
            return None

    module = type(sys)('_microscope_bootstrap')
    sys.modules['_microscope_bootstrap'] = module

    state = {
        'channel': None,
        'pending': b'',
        'stop_r': None,
        'stop_w': None,
        'done': None,
        'tid': 0,
        'agent_fd': None,
        'agent_on_wake': None,
        'agent_on_eof': None,
        'agent_on_tick': None,
    }

    def run(path):

        try:
            with open(path, 'rb') as file:
                source = file.read()
            exec(compile(source, path, 'exec'), {'__name__': '__microscope__'})
        except BaseException:
            pass

    def take(data):
        state['pending'] += data
        *lines, state['pending'] = state['pending'].split(b'\n')
        for line in lines:
            if line:
                run(os.fsdecode(line))

    def start_waiter():
        channel = state['channel']
        if (channel is None and state['agent_fd'] is None) or state['done'] is not None:
            return
        stop_r, stop_w = os.pipe()
        os.set_blocking(stop_r, False)
        os.set_blocking(stop_w, False)
        done = _thread.allocate_lock()
        done.acquire()
        started = _thread.allocate_lock()
        started.acquire()
        state['stop_r'] = stop_r
        state['stop_w'] = stop_w
        state['done'] = done
        _thread.start_new_thread(waiting, (channel, stop_r, done, started))
        started.acquire()

    def watch_agent(wake_fd, on_wake, on_eof, on_tick=None):
        state['agent_fd'] = wake_fd
        state['agent_on_wake'] = on_wake
        state['agent_on_eof'] = on_eof
        state['agent_on_tick'] = on_tick
        stop_w = state['stop_w']
        if stop_w is not None:
            try:
                os.write(stop_w, b'r')
            except OSError:
                pass
        elif wake_fd is not None:
            start_waiter()

    module.watch_agent = watch_agent
    module.helper_tid = lambda: state['tid']

    def serve(channel):

        module.main = _thread.get_ident()
        state['channel'], state['pending'] = channel, b''
        try:
            while data := os.read(channel, 4096):
                take(data)
            return
        except BlockingIOError:
            pass
        start_waiter()

    poll_ctor = getattr(select, 'poll', None)
    pollin = getattr(select, 'POLLIN', 1)

    def wait_readable(fds, timeout_ms):
        if poll_ctor is not None:
            poller = poll_ctor()
            for fd in fds:
                poller.register(fd, pollin)
            return [fd for fd, _ in poller.poll(timeout_ms)]
        ready, _, _ = select.select(fds, [], [], timeout_ms / 1000.0)
        return ready

    def waiting(channel, stop_r, done, started):
        tid = _thread.get_native_id()
        state['tid'] = tid
        try:
            with open(f'/proc/self/task/{tid}/comm', 'w') as file:
                file.write('microscope')
        except OSError:
            pass
        started.release()
        try:
            while True:
                fds = [stop_r]
                if channel is not None:
                    fds.append(channel)
                afd = state['agent_fd']
                if afd is not None:
                    fds.append(afd)
                try:
                    ready = wait_readable(fds, 50)
                except InterruptedError:
                    continue
                except (OSError, ValueError):
                    on_eof = state['agent_on_eof']
                    state['agent_fd'] = None
                    state['agent_on_wake'] = None
                    state['agent_on_eof'] = None
                    state['agent_on_tick'] = None
                    if on_eof is not None:
                        on_eof()
                    return
                if not ready:
                    on_tick = state['agent_on_tick']
                    if on_tick is not None:
                        on_tick()
                    continue
                if stop_r in ready:
                    try:
                        sig = os.read(stop_r, 64)
                    except BlockingIOError:
                        continue
                    except OSError:
                        return
                    if not sig or b'q' in sig:
                        return
                    continue
                if channel is not None and channel in ready:
                    try:
                        data = os.read(channel, 4096)
                    except BlockingIOError:
                        continue
                    except InterruptedError:
                        continue
                    except OSError:
                        channel = None
                        continue
                    if not data:
                        channel = None
                        if state['agent_fd'] is None:
                            return
                        continue
                    take(data)
                if afd is not None and afd in ready:
                    try:
                        data = os.read(afd, 4096)
                    except BlockingIOError:
                        continue
                    except InterruptedError:
                        continue
                    except OSError:
                        data = b''
                    if not data:
                        on_eof = state['agent_on_eof']
                        state['agent_fd'] = None
                        state['agent_on_wake'] = None
                        state['agent_on_eof'] = None
                        state['agent_on_tick'] = None
                        if on_eof is not None:
                            on_eof()
                        if channel is None:
                            return
                    else:
                        on_wake = state['agent_on_wake']
                        if on_wake is not None:
                            on_wake(data)
        finally:
            done.release()

    def before_fork():
        done = state['done']
        if done is None:
            return
        tid = state['tid']
        stop_w = state['stop_w']
        stop_r = state['stop_r']
        if stop_w is not None:
            try:
                os.write(stop_w, b'q')
            except OSError:
                pass
        done.acquire()
        state['done'] = None
        state['tid'] = 0
        state['stop_r'] = None
        state['stop_w'] = None
        for fd in (stop_r, stop_w):
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
        if tid:
            task = f'/proc/self/task/{tid}'
            deadline = time.monotonic() + 0.5
            while os.path.exists(task) and time.monotonic() < deadline:
                time.sleep(0)

    def after_parent():
        if (state['channel'] is not None or state['agent_fd'] is not None) and state['done'] is None:
            start_waiter()

    def forked():

        for key in ('channel', 'stop_r', 'stop_w'):
            fd = state[key]
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
                state[key] = None
        state['done'] = None
        state['tid'] = 0
        state['agent_fd'] = None
        state['agent_on_wake'] = None
        state['agent_on_eof'] = None
        state['agent_on_tick'] = None
        channel = own_channel()
        if channel is not None:
            serve(channel)

    os.register_at_fork(before=before_fork, after_in_parent=after_parent, after_in_child=forked)
    channel = own_channel()
    if channel is not None:
        serve(channel)


try:
    _microscope_bootstrap(_microscope_wake, _microscope_here)
except Exception:
    pass


_microscope_self = _sys.modules.pop('sitecustomize', None)
try:
    _microscope_has_sitecustomize = any(
        getattr(_finder, 'find_spec', None) is not None
        and _finder.find_spec('sitecustomize', None) is not None
        for _finder in _sys.meta_path
    )
    if _microscope_has_sitecustomize:
        import sitecustomize  # noqa: E402, F401
    elif _microscope_self is not None:
        _sys.modules.setdefault('sitecustomize', _microscope_self)
except ImportError as _error:
    if _microscope_self is not None:
        _sys.modules.setdefault('sitecustomize', _microscope_self)
    if _error.name != 'sitecustomize':
        raise
finally:
    globals().pop('_microscope_has_sitecustomize', None)
