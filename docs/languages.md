# Languages

Microscope combines native DWARF/ELF/Mach-O inspection with runtime-aware unwinding, variable decoding, and async task views across compiled and interpreted languages.

| Language | Debugging | Profiling | Async / runtime views |
| --- | --- | --- | --- |
| C / C++ | Breakpoints, watchpoints, locals, expressions, core dumps | Native stacks, inlines, disassembly | Built-in STL views, custom `.views` |
| Rust | Breakpoints, locals, enums/slices/strings, panic stops | Native stacks, inlines, demangling | Tokio tasks (`tasks`, `--snapshots`) |
| Go | Breakpoints, locals, interfaces/slices/maps, panic stops | Native + `.gopclntab` stacks | Goroutines (`tasks`, `--snapshots`) |
| Zig | Breakpoints, locals, slices/optionals/tagged unions | Native stacks, inlines | Built-in Zig views |
| Python 3.12+ | `sys.monitoring` breakpoints, Python conditions, locals, exceptions | Mixed C + Python stacks, GIL state | `asyncio` tasks (Python 3.14+) |
| Node.js / V8 | CDP breakpoints, JS/TS source maps, locals | Mixed native + V8 JS stacks | Async timer/resource handles |

## C, C++, and Zig

Compile with debug information (`-g`) for source-level breakpoints, variable inspection, and inlined-frame profiling. Stripped binaries work when separate debug files are supplied with `--debug-dir` or `--debuginfod`, and profiling still symbolizes exported symbols and `.eh_frame`/frame-pointer stacks.

Write `.views` files to format project-specific data structures; see [Views](/views).

## Rust

Microscope demangles Rust v0 and legacy symbols, decodes standard library containers (`Vec`, `String`, `Option`, `Result`, maps, smart pointers), and catches panics. For Tokio programs, `tasks` in the debugger and `microscope record --snapshots 100ms` followed by `microscope profile --waits` show where async tasks are parked.

## Go

Microscope reads both DWARF and `.gopclntab` tables so Go stack traces symbolize even in stripped binaries. `tasks` lists live goroutines and their stacks; `record --snapshots` captures goroutine wait states over time.

## Python

Microscope supports **CPython 3.12 and later**, including **free-threaded builds from Python 3.14 (`3.14t`, `3.15t`)**, on both Linux `x86_64` and macOS `arm64`.

- **Discovery and stripped builds:** On Python 3.13+, Microscope reads CPython's published `_Py_DebugOffsets` table directly from the binary, so distro, Docker, `uv`, conda, Homebrew, and python.org builds work without debug symbols for `libpython`.
- **Debugging:** Breakpoints use `sys.monitoring` with per-code disabling so unaffected Python functions run at native speed. Conditions evaluate with Python semantics in the stopped frame. Inspect Python locals, globals, NumPy arrays, and tracebacks, or attach to running Python processes.
- **Profiling:** `microscope record` walks both C extension frames and Python interpreter frames, splicing them into one call stack (`--stacks code` hides interpreter internals; `--stacks native` shows C frames). Reports distinguish GIL-held CPU time (`gil=held`) and follow forked workers (`gunicorn`, `multiprocessing`).
- **Async tasks:** `tasks` lists live `asyncio` tasks on **Python 3.14 and later**.
- **Local runs:** `microscope run` sets `PYTHONUNBUFFERED=1` by default (unless already set), parses Python `logging` / JSON / loguru severity levels, and joins multi-line tracebacks into single log records.

Python 3.11 and earlier, experimental free-threaded 3.13 (`3.13t`), PyPy, and subinterpreters are not supported; `microscope record` prints a clear diagnostic line when it encounters an unsupported Python build.

## Node.js / V8

Microscope debugs Node.js programs via V8's inspector/CDP channel with TypeScript/JavaScript source map support and mixed native/JS backtraces, and profiles V8 frames from outside the process without perturbing the event loop. Under `microscope run`, Microscope reads the nearest `package.json` `name` as the default `OTEL_SERVICE_NAME` when not set by the user.
