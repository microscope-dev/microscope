import os
import sys
import sysconfig
import threading
import time
import types
import _thread


_CO_OPTIMIZED = 0x1


_DEPTH = 6
_ITEMS = 64


_HEAPTYPE = 1 << 9
_IMMUTABLETYPE = 1 << 8

_print_lock = threading.Lock()


def _escape(text):
    return text.replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n")


def report(*fields):

    line = "\t".join(["TRUTH", *(_escape(str(field)) for field in fields)])
    with _print_lock:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()


def _string(text):

    return repr(text)


def canonical(value, _depth=0, _seen=None):

    seen = set() if _seen is None else _seen
    kind = type(value)
    base = _laid_out(kind)
    if value is None:
        return "None"
    if (base.__module__, base.__qualname__) == ("numpy", "ndarray") and _defined_in_c(base):
        return array_text(value)
    if kind.__module__ == "numpy" and kind.__qualname__ in (
        "bool", "bool_", "int8", "int16", "int32", "int64", "intc", "longlong",
        "uint8", "uint16", "uint32", "uint64", "uintc", "ulonglong",
        "float16", "float32", "float64",
    ):
        return _number_text(value)
    if base in (bool, int, float, bytes):
        return base.__repr__(value)
    if base is complex:
        return complex.__repr__(value)
    if base is range:
        return range.__repr__(value)
    if isinstance(value, BaseException):
        parts = [canonical(item, _depth + 1, seen) for item in value.args]
        return "%s(%s)" % (kind.__name__, ", ".join(parts))
    if base is str:
        return _string(str.__str__(value))
    if isinstance(value, type):
        return "<class '%s'>" % _qualified(value)
    if base is types.ModuleType:
        name = object.__getattribute__(value, "__dict__").get("__name__")
        if type(name) is str:
            return "<module %s>" % _string(name)
        return "<module object at %#x>" % id(value)
    if kind is types.FunctionType:
        return "<function %s at %#x>" % (value.__qualname__, id(value))
    if kind in (types.BuiltinFunctionType, types.CodeType):
        return repr(value)
    if base not in (list, tuple, dict, set, frozenset):
        return "<%s object at %#x>" % (_qualified(kind), id(value))
    if _depth >= _DEPTH:
        raise ValueError("a fixture's value nests deeper than canonical() shows")
    if id(value) in seen:
        return {list: "[...]", dict: "{...}"}.get(base, "...")
    seen.add(id(value))
    try:
        inner = lambda item: canonical(item, _depth + 1, seen)  # noqa: E731
        if base is dict:
            items = list(dict.items(value))
        elif base in (list, tuple):
            items = list(base.__getitem__(value, slice(None)))
        else:
            items = list(base.__iter__(value))
        if len(items) > _ITEMS:
            raise ValueError("a fixture's container holds more than canonical() shows")
        if base is list:
            return "[" + ", ".join(map(inner, items)) + "]"
        if base is tuple:
            fields = type.__getattribute__(kind, "__dict__").get("_fields")
            if isinstance(fields, tuple) and len(fields) == len(items) and all(type(f) is str for f in fields):
                return "%s(%s)" % (
                    kind.__name__,
                    ", ".join("%s=%s" % (f, inner(v)) for f, v in zip(fields, items)),
                )
            return "(" + ", ".join(map(inner, items)) + ("," if len(items) == 1 else "") + ")"
        if base is dict:
            return "{" + ", ".join(inner(k) + ": " + inner(v) for k, v in items) + "}"
        shown = ", ".join(map(inner, items))
        if base is set:
            return "{" + shown + "}" if items else "set()"
        return "frozenset({" + shown + "})" if items else "frozenset()"
    finally:
        seen.discard(id(value))


_ARRAY_ELEMENTS = {
    0: "bool", 1: "int8", 2: "uint8", 3: "int16", 4: "uint16", 5: "int32", 6: "uint32",
    7: "int64", 8: "uint64", 9: "int64", 10: "uint64", 11: "float32", 12: "float64",
    14: "complex64", 15: "complex128",
}
_ARRAY_UNREAD = {
    13: "longdouble", 16: "clongdouble", 17: "object",
    18: "bytes", 19: "str", 20: "void", 21: "datetime64", 22: "timedelta64", 23: "float16",
}


_OBJECTS = 512


def array_text(value):

    numpy = sys.modules["numpy"]
    array = numpy.ndarray.view(value, numpy.ndarray)
    number = array.dtype.num
    if number not in _ARRAY_ELEMENTS or array.dtype.byteorder == ">":
        name = _ARRAY_ELEMENTS.get(number) or _ARRAY_UNREAD.get(number, "dtype %d" % number)
        if array.dtype.byteorder == ">":
            name += " (big-endian)"
        return "<numpy.ndarray of shape %r, dtype %s>" % (tuple(array.shape), name)
    if 0 in array.shape:
        return "array([], shape=%r, dtype=%s)" % (tuple(array.shape), _ARRAY_ELEMENTS[number])
    counted = [1]

    def nested(part, depth):
        if part.ndim == 0:
            counted[0] += 1
            return _number_text(part[()])
        if depth >= _DEPTH:
            return "..."
        counted[0] += 1
        texts = []
        for index in range(min(len(part), _ITEMS)):
            if counted[0] >= _OBJECTS:
                texts.append("...")
                return "[" + ", ".join(texts) + "]"
            texts.append(nested(part[index], depth + 1))
        if len(part) > _ITEMS:
            texts.append("...")
        return "[" + ", ".join(texts) + "]"

    return "array(%s, dtype=%s)" % (nested(array, 0), _ARRAY_ELEMENTS[number])


def _number_text(number):

    numpy = sys.modules["numpy"]
    if isinstance(number, numpy.bool_):
        return "True" if number else "False"
    if isinstance(number, numpy.integer):
        return str(int(number))
    if isinstance(number, numpy.float32):
        return _float32_text(number)
    if isinstance(number, (numpy.complex64, numpy.complex128)):
        return repr(complex(number))
    return repr(float(number))


def _float32_text(number):

    numpy = sys.modules["numpy"]
    value = float(number)
    if value != value or value in (float("inf"), float("-inf")) or value == 0:
        return repr(value)
    for precision in range(1, 10):
        written = "%.*e" % (precision - 1, abs(value))
        with numpy.errstate(over="ignore"):
            if numpy.float32(float(written)) == abs(number):
                break
    mantissa, exponent = written.split("e")
    digits = mantissa.replace(".", "").rstrip("0") or "0"
    point = int(exponent) + 1
    sign = "-" if value < 0 else ""
    if point <= -4 or point > 16:
        fraction = "." + digits[1:] if len(digits) > 1 else ""
        return "%s%s%se%s%02d" % (sign, digits[0], fraction, "-" if point - 1 < 0 else "+",
                                  abs(point - 1))
    if point <= 0:
        return "%s0.%s%s" % (sign, "0" * -point, digits)
    if point < len(digits):
        return "%s%s.%s" % (sign, digits[:point], digits[point:])
    return "%s%s%s.0" % (sign, digits, "0" * (point - len(digits)))


def _defined_in_c(kind):

    return not kind.__flags__ & _HEAPTYPE or bool(kind.__flags__ & _IMMUTABLETYPE)


def _laid_out(kind):

    while not _defined_in_c(kind):
        kind = kind.__base__
    return kind


def _qualified(kind):

    if kind.__module__ == "builtins":
        return kind.__qualname__
    return "%s.%s" % (kind.__module__, kind.__qualname__)


def _mangle(klass, name):

    owner = klass.__name__.lstrip("_")
    if name.startswith("__") and not name.endswith("__") and owner:
        return "_%s%s" % (owner, name)
    return name


def _dataclass_fields(kind):

    for klass in kind.__mro__:
        fields = type.__getattribute__(klass, "__dict__").get("__dataclass_fields__")
        if fields is not None:
            return [name for name in fields if type(name) is str] if type(fields) is dict else None
    return None


def attributes(value):
    kind = type(value)
    if isinstance(value, tuple):
        fields = type.__getattribute__(kind, "__dict__").get("_fields")
        if isinstance(fields, tuple) and len(fields) == len(value) and all(type(f) is str for f in fields):
            return list(zip(fields, tuple.__getitem__(value, slice(None))))
    try:
        found = list(object.__getattribute__(value, "__dict__").items())
    except AttributeError:
        found = []
    if isinstance(value, BaseException):
        prefix = [("args", value.args)]
        if isinstance(value, OSError):
            for name in ("errno", "strerror", "filename", "filename2"):
                attr = getattr(value, name, None)
                if attr is not None:
                    prefix.append((name, attr))
        found = prefix + found
        return found
    taken = set()
    for klass in type(value).__mro__:
        if not klass.__flags__ & _HEAPTYPE:
            continue
        slots = klass.__dict__.get("__slots__", ())
        names = (slots,) if isinstance(slots, str) else slots
        for slot in sorted(_mangle(klass, name) for name in names):
            if slot in ("__dict__", "__weakref__") or slot in taken:
                continue
            taken.add(slot)
            descriptor = klass.__dict__.get(slot)
            if type(descriptor) is not types.MemberDescriptorType:
                continue
            try:
                found.append((slot, descriptor.__get__(value, klass)))
            except AttributeError:
                pass
    fields = _dataclass_fields(type(value))
    if fields is not None:
        found.sort(key=lambda item: fields.index(item[0]) if item[0] in fields else len(fields))
    return found


def _codes(code):
    yield code
    for constant in code.co_consts:
        if hasattr(constant, "co_code"):
            yield from _codes(constant)


def code_table():

    for path in (sys.modules["__main__"].__file__, __file__):
        with open(path, encoding="utf-8") as source:
            compiled = compile(source.read(), path, "exec")
        for code in _codes(compiled):
            lines = sorted({line for _, _, line in code.co_lines() if line is not None})
            report("code", code.co_qualname, code.co_filename, code.co_firstlineno,
                   ",".join(map(str, lines)))


def _process():
    version = "%d.%d.%d" % sys.version_info[:3]
    build = "free-threaded" if sysconfig.get_config_var("Py_GIL_DISABLED") else "gil"
    report("process", os.getpid(), version, build)


class Gate:

    def __init__(self, count):
        self._count = count
        self._parked = []
        self._released = False
        self._condition = threading.Condition()

    def arrive(self):
        lock = _thread.allocate_lock()
        lock.acquire()
        with self._condition:
            if self._released:
                return
            self._parked.append((threading.get_ident(), lock))
            self._condition.notify_all()
        _park(lock)

    def wait(self):
        with self._condition:
            while len(self._parked) < self._count:
                self._condition.wait()
            workers = [ident for ident, _ in self._parked]

        deadline = time.monotonic() + 30
        while not all(_parked(frame) for ident, frame in sys._current_frames().items()
                      if ident in workers):
            if time.monotonic() > deadline:
                raise RuntimeError("a gate's worker did not park")
            time.sleep(0.001) # sleep-ok: poll

    def release(self):
        with self._condition:
            self._released = True
            for _, lock in self._parked:
                lock.release()


def _park(lock):
    lock.acquire()


def _parked(frame):
    return (frame.f_code is _park.__code__
            and frame.f_lineno == _park.__code__.co_firstlineno + 1)


def _frames(frame):
    depth = 0
    while frame is not None:
        yield depth, frame
        frame = frame.f_back
        depth += 1


def _print_thread(native_id, name, role, frame):
    report("thread", native_id, name, role)
    for depth, current in _frames(frame):
        code = current.f_code
        line = current.f_lineno
        report("frame", native_id, depth, code.co_qualname, code.co_filename,
               "-" if line is None else line, current.f_lasti)
        if code.co_flags & _CO_OPTIMIZED:
            for local, value in current.f_locals.items():
                report("local", native_id, depth, local, canonical(value))


def evaluated(expressions, frame):

    results = []
    for text in expressions:
        try:
            result = canonical(eval(text, frame.f_globals, frame.f_locals))
        except Exception as error:  # noqa: BLE001
            result = "!" + type(error).__name__
        results.append(("evaluated", text, result))
    return results


def checkpoint(name, gate=None, abort=False, records=()):

    if gate is not None:
        gate.wait()
    printer = threading.current_thread()
    report("checkpoint", name)
    frames = sys._current_frames()

    _print_thread(printer.native_id, printer.name, "printer", sys._getframe(1))
    for thread in sorted(threading.enumerate(), key=lambda thread: thread.native_id or 0):
        if thread is printer or thread.ident not in frames:
            continue
        _print_thread(thread.native_id, thread.name, "parked", frames[thread.ident])
    del frames
    for record in records:
        report(*record)
    if abort:
        with _print_lock:
            sys.stdout.write("READY\n")
            sys.stdout.flush()
        os.abort()
    park(ready=True)


def park(ready=False):
    if ready:
        with _print_lock:
            sys.stdout.write("READY\n")
            sys.stdout.flush()
    if not sys.stdin.readline():
        threading.Event().wait()


_process()
