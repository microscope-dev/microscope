# Known limits

## Platforms

- **Linux:** `x86_64` only.
- **macOS:** Apple Silicon (`aarch64-apple-darwin`) on **macOS 26 and 27** (officially supported) and **macOS 15** (best-effort with a startup warning). macOS 14 and earlier are rejected at startup.
- **Fleet agent:** `microscope agent` is Linux-only (depends on eBPF and `/proc`).

## Privileges, containers, and sandboxes

- **Linux eBPF:** Kernel stack sampling (`--kernel-stacks`), kernel syscall tracing (`--syscalls counts|calls|full`), and BPF-assisted unwinding require `CAP_BPF` and `CAP_PERFMON` (or `CAP_SYS_ADMIN`). Without them, `microscope record` falls back to unprivileged userspace sampling (or `--syscalls sampled` via `/proc`) and prints a note when capabilities are missing.
- **Linux `ptrace`:** Attaching to an existing process requires permission under `kernel.yama.ptrace_scope` (typically `0`, or same parent/debugger privileges) and fails if another tracer already holds the process.
- **macOS entitlements and SIP:** Live commands require a binary signed with `com.apple.security.cs.debugger`. Attaching by PID requires `com.apple.security.get-task-allow` on the target or `sudo`, and System Integrity Protection (SIP) blocks attachment to Apple platform binaries. During interactive debugging or syscall tracing (`PT_ATTACHEXC`), an uncatchable `SIGKILL` to Microscope terminates the traced target; CPU profiling without `--syscalls` is `SIGKILL`-safe. See [macOS](/macos).

## Python

- **Supported versions:** CPython **3.12 and later**, plus free-threaded builds from **3.14 (`3.14t`, `3.15t`)**. Python 3.11 and earlier, experimental free-threaded 3.13 (`3.13t`), and PyPy are not supported.
- **`asyncio` tasks:** `tasks` requires Python 3.14 or later.
- **Subinterpreters:** Multiple Python subinterpreters in one process are not supported.
- **PyInstaller bundles:** Single-file binaries that strip standard library modules required by the breakpoint agent cannot set Python breakpoints.
- **Ephemeral generated code:** Code objects executed once and freed before symbolization (such as one-shot `eval`/`exec` blocks) may appear without filenames in profiles.
- **JIT frames:** Experimental CPython JIT, Numba, and oneDNN generated code currently appears as raw addresses when not covered by perf maps.
- **Trace-to-profile correlation:** OpenTelemetry's Python instrumentation does not record OS thread IDs on spans, so `microscope traces TRACE_ID` correlates local CPU samples with spans by time overlap only.

## Profiling and tracing

- **Production preset:** `--preset prod` rejects `--allow-stopping` and caps `--syscalls` at `counts`.
- **Hardware counters on macOS:** Hardware PMU cycle/event sampling (`--event cycles`, `topdown`) is Linux-only; macOS uses CPU-time clock sampling.
- **Function call counting:** `microscope record --function SYMBOL` counts native symbols only; interpreted Python/JS function names are not supported as `--function` targets.
- **Deep recursion:** Interpreted stack walks are capped at 256 frames per sample; truncated stacks are flagged in the profile report.
