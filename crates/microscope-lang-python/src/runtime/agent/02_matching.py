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


# Whether the program was given to `python -c`.
_RUNS_STRING = tuple(getattr(sys, 'argv', ()))[:1] == ('-c',)


def _in_library(code):
    filename = code.co_filename
    if filename == '<string>':
        # A method that the library wrote, for a dataclass or a namedtuple.
        return not _RUNS_STRING
    # Another name, such as `<ipython-input-1>`, is the program's.
    return _is_stdlib_file(filename) and (
        filename[:1] != '<' or filename.startswith('<frozen '))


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


def _module_name_for(code):
    filename = code.co_filename
    if not filename or filename.startswith('<'):
        return None
    st = _agent_state
    modules = sys.modules
    if len(modules) != st.mod_cache_len:
        st.mod_cache.clear()
        for mod_name, mod in tuple(modules.items()):
            if type(mod) is _MODULE:
                mod_file = dict.get(mod.__dict__, '__file__')
                if type(mod_file) is str and mod_file:
                    st.mod_cache[mod_file] = mod_name
        st.mod_cache_len = len(modules)
    found = st.mod_cache.get(filename)
    if found is not None:
        return found
    try:
        real = _realpath(filename)
        for mod_file, mod_name in tuple(st.mod_cache.items()):
            if mod_file == real or _realpath(mod_file) == real:
                st.mod_cache[filename] = mod_name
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
    if id(code) in INTERNAL:
        return False
    if type(probe) is _Probe:
        path, qualname = probe.path, probe.qualname
    else:
        path, qualname = probe[3], probe[5]
    return ((not path or same_file(path, code.co_filename))
            and (not qualname or _qualname_matches(qualname, code)))


def _prefer_cwd(path):
    if not path or path[0] == '/':
        return path
    cwd_paths = _agent_state.cwd_paths
    cached = cwd_paths.get(path)
    if cached is not None:
        return cached
    try:
        candidate = _abspath(path)
        chosen = _realpath(candidate) if _isfile(candidate) else path
    except (OSError, ValueError):
        chosen = path
    cwd_paths[path] = chosen
    return chosen


def same_file(path, filename):
    path = _prefer_cwd(path)
    if filename == path:
        return True
    if path[0] != '/':
        return filename.endswith('/' + path)
    if filename.startswith('<') or filename.rpartition('/')[2] != path.rpartition('/')[2]:
        return False
    resolved = _agent_state.resolved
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


def _offset_line(code, offset):
    cid = id(code)
    line_tables = _agent_state.line_tables
    table = line_tables.get(cid)
    if table is None:
        table = tuple((start, end, ln) for start, end, ln in code.co_lines() if ln is not None)
        if len(line_tables) > 2048:
            line_tables.clear()
        line_tables[cid] = table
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
    st = _agent_state
    if filename in st.complete_files or not filename or filename.startswith('<'):
        return
    try:
        if not _isfile(filename):
            return
        with open(filename, 'rb') as f:
            source = f.read()
        compiled = compile(source, filename, 'exec')
    except (OSError, SyntaxError, ValueError, TypeError):
        return
    lines_set = st.file_lines.get(filename)
    if lines_set is None:
        lines_set = set()
        st.file_lines[filename] = lines_set
    _collect_code_lines(compiled, lines_set, [])
    st.complete_files.add(filename)


def _record_binding(number, entry):
    st = _agent_state
    if st.reported_bindings.get(number) != entry:
        st.reported_bindings[number] = entry
        with st.binding_lock:
            st.binding_queue.append([number, entry[0], entry[1], entry[2]])


def _validate_line_probe(probe, filename, lines_set, complete):
    st = _agent_state
    number = probe.number
    req = probe.line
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
    if eff is not None and st.effective_line.get(number) != eff:
        st.effective_line[number] = eff
        snap_changed = True
    _record_binding(number, entry)
    return snap_changed


def _validate_code_bindings(code):
    st = _agent_state
    filename = code.co_filename
    lines_set = st.file_lines.get(filename)
    if lines_set is None:
        lines_set = set()
        st.file_lines[filename] = lines_set
    nested_codes = []
    _collect_code_lines(code, lines_set, nested_codes)
    if code.co_name == '<module>':
        st.complete_files.add(filename)
    snap_changed = False
    for probe in st.probes:
        if not probe.extended:
            continue
        if probe.event == 'LINE' and probe.line > 0 and probe.path and same_file(probe.path, filename):
            if filename not in st.complete_files and probe.line not in lines_set:
                _ensure_complete_file_lines(filename)
            if _validate_line_probe(probe, filename, lines_set, filename in st.complete_files):
                snap_changed = True
        elif probe.event == 'PY_START' and probe.qualname:
            for nc in nested_codes:
                if matches(probe, nc):
                    ln = nc.co_firstlineno if type(nc.co_firstlineno) is int and nc.co_firstlineno > 0 else 0
                    _record_binding(probe.number, (1, ln, None))
                    break
    if snap_changed:
        _refresh_snap()


def _find_matching_file(probe):
    st = _agent_state
    for filename in tuple(st.file_lines):
        if same_file(probe.path, filename):
            return filename
    for mod in tuple(sys.modules.values()):
        if type(mod) is _MODULE:
            mod_file = dict.get(mod.__dict__, '__file__')
            if type(mod_file) is str and mod_file and same_file(probe.path, mod_file):
                return mod_file
    return None


def _find_matching_function_line(probe):
    for mod in tuple(sys.modules.values()):
        if type(mod) is not _MODULE:
            continue
        for val in tuple(mod.__dict__.values()):
            if type(val) is _FUNCTION and matches(probe, val.__code__):
                ln = val.__code__.co_firstlineno
                return ln if type(ln) is int and ln > 0 else 0
            if type(val) is type:
                for attr in tuple(val.__dict__.values()):
                    fn = attr
                    if isinstance(attr, (classmethod, staticmethod)):
                        fn = attr.__func__
                    elif isinstance(attr, property):
                        fn = attr.fget
                    if type(fn) is _FUNCTION and matches(probe, fn.__code__):
                        ln = fn.__code__.co_firstlineno
                        return ln if type(ln) is int and ln > 0 else 0
    return None


def _validate_known_files():
    st = _agent_state
    snap_changed = False
    for probe in st.probes:
        if not probe.extended or probe.number in st.reported_bindings:
            continue
        if probe.event == 'LINE' and probe.line > 0 and probe.path:
            matched_file = _find_matching_file(probe)
            if matched_file is not None:
                lines_set = st.file_lines.get(matched_file)
                if matched_file not in st.complete_files and (lines_set is None or probe.line not in lines_set):
                    _ensure_complete_file_lines(matched_file)
                    lines_set = st.file_lines.get(matched_file)
                if lines_set is not None and _validate_line_probe(
                        probe, matched_file, lines_set, matched_file in st.complete_files):
                    snap_changed = True
        elif probe.event == 'PY_START' and probe.qualname:
            ln = _find_matching_function_line(probe)
            if ln is not None:
                _record_binding(probe.number, (1, ln, None))
    if snap_changed:
        _refresh_snap()


def _flush_bindings():
    st = _agent_state
    # Serialize flush delivery so a racing stop/arm event cannot run ahead of
    # an in-flight `EVT_BINDINGS` report whose batch was already popped.
    with st.binding_flush_lock:
        while True:
            with st.binding_lock:
                if not st.binding_queue:
                    return
                batch = st.binding_queue[:]
                st.binding_queue.clear()
            report_hook = hook
            if report_hook is None or (st.shm_state is not None and st.shm_state[0] == 0xffffffff):
                return
            try:
                data = _json_dumps(batch).encode('utf-8', 'backslashreplace')
                if not data:
                    continue
                buf = (ctypes.c_char * len(data)).from_buffer_copy(data)
                report_hook(EVT_BINDINGS, len(data), ctypes.addressof(buf))
            except (OSError, ValueError, TypeError, ctypes.ArgumentError, MemoryError):
                return
