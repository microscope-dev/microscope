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
_sys.path[:] = [
    _entry for _entry in _sys.path
    if _os.path.abspath(_entry or _os.curdir) != _microscope_here
]


def _microscope_open_channel(wake, here):
    try:
        with open(_os.path.join(here, 'pid'), 'rb') as file:
            launched = int(file.read(32))
    except (OSError, ValueError):
        launched = None
    path = wake if launched == _os.getpid() else _os.path.join(here, f'wake-{_os.getpid()}')
    try:
        return _os.open(path, _os.O_RDONLY | _os.O_NONBLOCK | _os.O_CLOEXEC)
    except OSError:
        return None


def _microscope_run_script(path):
    try:
        with open(path, 'rb') as file:
            source = file.read()
        exec(compile(source, path, 'exec'), {'__name__': '__microscope__'})
    except BaseException:  # fail-safe: injected script error must not kill launch waiter
        pass


def _microscope_close_fd(fd):
    if fd is not None:
        try:
            _os.close(fd)
        except OSError:
            pass


class _MicroscopeWaiter:
    __slots__ = (
        'wake',
        'here',
        'module',
        'select_mod',
        'poll_ctor',
        'pollin',
        'time_mod',
        'thread_mod',
        'channel',
        'pending',
        'stop_r',
        'stop_w',
        'done',
        'tid',
        'agent_fd',
        'agent_on_wake',
        'agent_on_eof',
        'agent_on_tick',
    )

    def __init__(self, wake, here, module, select_mod, time_mod, thread_mod):
        self.wake = wake
        self.here = here
        self.module = module
        self.select_mod = select_mod
        self.poll_ctor = getattr(select_mod, 'poll', None)
        self.pollin = getattr(select_mod, 'POLLIN', 1)
        self.time_mod = time_mod
        self.thread_mod = thread_mod
        self.channel = None
        self.pending = b''
        self.stop_r = None
        self.stop_w = None
        self.done = None
        self.tid = 0
        self.agent_fd = None
        self.agent_on_wake = None
        self.agent_on_eof = None
        self.agent_on_tick = None

    def _wait_readable(self, fds, timeout_ms):
        if self.poll_ctor is not None:
            poller = self.poll_ctor()
            for fd in fds:
                poller.register(fd, self.pollin)
            return [fd for fd, _ in poller.poll(timeout_ms)]
        ready, _, _ = self.select_mod.select(fds, [], [], timeout_ms / 1000.0)
        return ready

    def _clear_agent_watch(self):
        on_eof = self.agent_on_eof
        self.agent_fd = None
        self.agent_on_wake = None
        self.agent_on_eof = None
        self.agent_on_tick = None
        return on_eof

    def take(self, data):
        self.pending += data
        *lines, self.pending = self.pending.split(b'\n')
        for line in lines:
            if line:
                _microscope_run_script(_os.fsdecode(line))

    def start_waiter(self):
        channel = self.channel
        if (channel is None and self.agent_fd is None) or self.done is not None:
            return
        stop_r, stop_w = _os.pipe()
        _os.set_blocking(stop_r, False)
        _os.set_blocking(stop_w, False)
        done = self.thread_mod.allocate_lock()
        done.acquire()
        started = self.thread_mod.allocate_lock()
        started.acquire()
        self.stop_r = stop_r
        self.stop_w = stop_w
        self.done = done
        self.thread_mod.start_new_thread(self._waiting_loop, (channel, stop_r, done, started))
        started.acquire()

    def watch_agent(self, wake_fd, on_wake, on_eof, on_tick=None):
        self.agent_fd = wake_fd
        self.agent_on_wake = on_wake
        self.agent_on_eof = on_eof
        self.agent_on_tick = on_tick
        stop_w = self.stop_w
        if stop_w is not None:
            try:
                _os.write(stop_w, b'r')
            except OSError:
                pass
        elif wake_fd is not None:
            self.start_waiter()

    def serve(self, channel):
        self.module.main = self.thread_mod.get_ident()
        self.channel = channel
        self.pending = b''
        try:
            while data := _os.read(channel, 4096):
                self.take(data)
            return
        except BlockingIOError:
            pass
        self.start_waiter()

    def _handle_stop_fd(self, stop_r):
        try:
            sig = _os.read(stop_r, 64)
        except BlockingIOError:
            return False
        except OSError:
            return True
        return not sig or b'q' in sig

    def _handle_channel_fd(self, channel):
        try:
            data = _os.read(channel, 4096)
        except (BlockingIOError, InterruptedError):
            return channel, False
        except OSError:
            return None, False
        if not data:
            return None, self.agent_fd is None
        self.take(data)
        return channel, False

    def _handle_agent_fd(self, afd, channel):
        try:
            data = _os.read(afd, 4096)
        except (BlockingIOError, InterruptedError):
            return False
        except OSError:
            data = b''
        if not data:
            on_eof = self._clear_agent_watch()
            if on_eof is not None:
                on_eof()
            return channel is None
        on_wake = self.agent_on_wake
        if on_wake is not None:
            on_wake(data)
        return False

    def _waiting_loop(self, channel, stop_r, done, started):
        tid = self.thread_mod.get_native_id()
        self.tid = tid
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
                afd = self.agent_fd
                if afd is not None:
                    fds.append(afd)
                try:
                    ready = self._wait_readable(fds, 50)
                except InterruptedError:
                    continue
                except (OSError, ValueError):
                    on_eof = self._clear_agent_watch()
                    if on_eof is not None:
                        on_eof()
                    return
                if not ready:
                    on_tick = self.agent_on_tick
                    if on_tick is not None:
                        on_tick()
                    continue
                if stop_r in ready:
                    if self._handle_stop_fd(stop_r):
                        return
                    continue
                if channel is not None and channel in ready:
                    channel, should_exit = self._handle_channel_fd(channel)
                    if should_exit:
                        return
                if afd is not None and afd in ready:
                    if self._handle_agent_fd(afd, channel):
                        return
        finally:
            done.release()

    def before_fork(self):
        done = self.done
        if done is None:
            return
        tid = self.tid
        stop_w = self.stop_w
        stop_r = self.stop_r
        if stop_w is not None:
            try:
                _os.write(stop_w, b'q')
            except OSError:
                pass
        done.acquire()
        self.done = None
        self.tid = 0
        self.stop_r = None
        self.stop_w = None
        _microscope_close_fd(stop_r)
        _microscope_close_fd(stop_w)
        if tid:
            task = f'/proc/self/task/{tid}'
            deadline = self.time_mod.monotonic() + 0.5
            while _os.path.exists(task) and self.time_mod.monotonic() < deadline:
                self.time_mod.sleep(0)

    def after_parent(self):
        if (self.channel is not None or self.agent_fd is not None) and self.done is None:
            self.start_waiter()

    def forked(self):
        _microscope_close_fd(self.channel)
        _microscope_close_fd(self.stop_r)
        _microscope_close_fd(self.stop_w)
        self.channel = None
        self.stop_r = None
        self.stop_w = None
        self.done = None
        self.tid = 0
        self._clear_agent_watch()
        channel = _microscope_open_channel(self.wake, self.here)
        if channel is not None:
            self.serve(channel)


def _microscope_bootstrap(wake, here):
    if wake is None or _os.path.dirname(wake) != here or _sys.version_info[:2] not in (
            (3, 12), (3, 13)):
        return

    import select
    import time
    import _thread

    module = type(_sys)('_microscope_bootstrap')
    _sys.modules['_microscope_bootstrap'] = module
    waiter = _MicroscopeWaiter(wake, here, module, select, time, _thread)
    module.watch_agent = waiter.watch_agent
    module.helper_tid = lambda: waiter.tid

    _os.register_at_fork(
        before=waiter.before_fork,
        after_in_parent=waiter.after_parent,
        after_in_child=waiter.forked,
    )
    channel = _microscope_open_channel(wake, here)
    if channel is not None:
        waiter.serve(channel)


try:
    _microscope_bootstrap(_microscope_wake, _microscope_here)
except Exception:  # fail-safe: bootstrap failure must never break customer startup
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
