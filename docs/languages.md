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
| Bun (1.4+) | Native C/C++/Zig frames only (no JS breakpoints) | Mixed native + JSC JS/TS stacks, inlines, `--compile`, AOT | — |

## C, C++, and Zig

Compile with debug information (`-g`) for source-level breakpoints, variable inspection, and inlined-frame profiling. Stripped binaries work when separate debug files are supplied with `--debug-dir` or `--debuginfod`, and profiling still symbolizes exported symbols and `.eh_frame`/frame-pointer stacks.

Write `.views` files to format project-specific data structures; see [Views](/views).

## Rust

Microscope demangles Rust v0 and legacy symbols, decodes standard library containers (`Vec`, `String`, `Option`, `Result`, maps, smart pointers), and catches panics. For Tokio programs, `tasks` in the debugger and `microscope record --snapshots 100ms` followed by `microscope profile --waits` show where async tasks are parked.

Microscope supports **Rust 1.85 and later**, with **Tokio 1.38 and later**. Programs built with Rust 1.75 to 1.84 usually work too, but `tasks` finds no tasks in them, and we do not test them.

## Go

Microscope supports **Go 1.26 and later**, the versions that the Go project supports. We also test the release candidate of the next one.

To debug a program, build it without optimizations. A plain `go build` optimizes, and then many variables have no place where a debugger could read them.

```sh
go build -gcflags='all=-N -l' -o server .
microscope debug ./server
```

`go run` and `go test` leave out the debug information, so build a test first, too. Start it in the folder of its package, as `go test` does.

```sh
cd store
go test -c -gcflags='all=-N -l' -o store.test
microscope debug -- ./store.test -test.run TestSave
```

To profile a program, use the one you ship. Go's own table of functions gives names and lines, so `-ldflags='-s -w'` and `-trimpath` are fine.

- **Values:** An interface shows what it holds, such as the message of an `error`. Conditions can say `err != nil` or `err == io.EOF`. You write what is in the current package without its name, as in Go.
- **Steps:** `step` passes over the standard library and stops in your functions that it calls. [`[step] runtime`](/reference/configuration) changes that.
- **Goroutines:** `tasks` lists them with their stacks, and `record --snapshots` captures what they wait for over time.
- **Panics:** An uncaught panic stops on your line. Under `microscope run`, a panic and its stacks are one log record, also one that `net/http` caught.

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

## Bun

Microscope profiles **Bun 1.4 and later** on Linux `x86_64` and macOS `arm64`, reading JavaScriptCore frames, TypeScript/JSX source maps, LLInt interpreter frames, and DFG/FTL inlined callees directly from process memory without debug symbols on the Bun binary.

- **Launched and attached profiling:** Works for plain `bun`, renamed `bun build --compile` executables (including `--bytecode`), worker threads, and `bun compile` AOT executables (pass `--aot-symbols` for AOT JS function names and lines).
- **Exact innermost frames when attaching:** When launching Bun, Microscope sets `BUN_JSC_alwaysGeneratePCToCodeOriginMap=1` automatically. When attaching to an already-running Bun process (`microscope record -p <pid>`), start Bun with `BUN_JSC_alwaysGeneratePCToCodeOriginMap=1` if you want exact line numbers and inlined callees on innermost optimized frames.
- **Native Bun frames:** Official Bun binaries are stripped. To symbolize native Bun/JSC C++ and Zig frames, download the matching `-profile.zip` archive from the Bun release and pass `--debug-dir <dir>` or upload `bun-profile` with `microscope upload`.
- **macOS:** Launching official signed Bun under `microscope record -- bun ...` works directly. Attaching (`-p`) to official signed Bun is blocked by macOS hardened runtime without `get-task-allow`; launch Bun under Microscope or re-sign a copy with `com.apple.security.get-task-allow`.
- **Debugging:** JavaScript breakpoints, stepping, locals, and JS expressions are not supported in Bun programs; native breakpoints and backtraces remain available.
