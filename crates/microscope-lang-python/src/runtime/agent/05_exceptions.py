_os_errno = OSError.__dict__.get('errno')
_os_strerror = OSError.__dict__.get('strerror')
_os_filename = OSError.__dict__.get('filename')
_os_filename2 = OSError.__dict__.get('filename2')
_eg_cls = getattr(_builtins, 'BaseExceptionGroup', None)
_eg_message = _eg_cls.__dict__.get('message') if _eg_cls is not None else None
_eg_exceptions = _eg_cls.__dict__.get('exceptions') if _eg_cls is not None else None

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


def outermost(frame):
    st = _agent_state
    caller = frame.f_back
    if caller is None and _thread.get_ident() != _main_ident():
        return True
    if main_module(frame, caller):
        return True
    if caller is None:
        return False
    if st.bootstrap_code is None:
        threading = sys.modules.get('threading')
        if type(threading) is not _MODULE:
            return False
        thread = threading.__dict__.get('Thread')
        if type(thread) is not type:
            return False
        inner = _namespace(thread).get('_bootstrap_inner')
        if type(inner) is not _FUNCTION:
            return False
        st.bootstrap_code = inner.__code__
    return caller.f_code is st.bootstrap_code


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
    if t in (str, int, float, bool, bytes) or val is None:
        r = repr(val)
        return r[:200] + '…' if len(r) > 200 else r
    return f'<{_qualname(t)}>'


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
    local = _agent_state.local
    ring = getattr(local, attr, None)
    if ring is None:
        ring = []
        setattr(local, attr, ring)
    for prev in ring:
        if prev is exc:
            return True
    ring.append(exc)
    if len(ring) > 16:
        del ring[0]
    return False


def _read_varint(table, i, n):
    b = table[i]
    i += 1
    val = b & 0x3f
    while b & 0x40 and i < n:
        b = table[i]
        i += 1
        val = (val << 6) | (b & 0x3f)
    return val, i


def _parse_exc_table(code):
    cid = id(code)
    exc_tables = _agent_state.exc_tables
    cached = exc_tables.get(cid)
    if cached is not None:
        return cached
    table = code.co_exceptiontable
    entries = []
    i = 0
    n = len(table)
    while i < n:
        start, i = _read_varint(table, i, n)
        if i >= n:
            break
        length, i = _read_varint(table, i, n)
        if i >= n:
            break
        target, i = _read_varint(table, i, n)
        if i >= n:
            break
        _, i = _read_varint(table, i, n)
        entries.append((start * 2, (start + length) * 2, target * 2))
    result = tuple(entries)
    if len(exc_tables) > 2048:
        exc_tables.clear()
    exc_tables[cid] = result
    return result


def _has_handler_at(code, lasti):
    if type(lasti) is not int or lasti < 0:
        return False
    for start, end, _ in _parse_exc_table(code):
        if start <= lasti < end:
            return True
    return False


def _has_handler_to_outermost(frame):
    bootstrap_code = _agent_state.bootstrap_code
    cur = frame
    for _ in range(4096):
        if cur is None:
            return True
        is_outer = outermost(cur)
        if bootstrap_code is None:
            bootstrap_code = _agent_state.bootstrap_code
        if (is_outer and bootstrap_code is not None
                and cur.f_back is not None and cur.f_back.f_code is bootstrap_code):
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
    return [(EVT_EXCEPTION, bit, ctypes.addressof(record), (record, text, exc))]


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
    st = _agent_state
    assert event in ('RAISE', 'PY_UNWIND'), f"exception report at {event}"
    if not issubclass(type(exc), BaseException):
        return []
    raising = st.raising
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
        if st.exc_filter != '*' and _is_stdlib_file(frame.f_code.co_filename):
            return []
        if not _matches_exc_type(exc, st.exc_filter_names):
            return []
        if _mark_seen_exc('seen_raised', exc):
            return []
        return _pack_exception(RAISED, described(exc), exc)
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
