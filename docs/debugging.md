# Debugging

`microscope debug` debugs native executables (C, C++, Rust, Go, Zig) and interpreted runtimes (Python 3.12+, Node.js) from an interactive prompt, a browser UI, or a batch script.

## Starting a session

```sh
microscope debug ./server -- --port 8080
microscope debug --attach 1234
microscope debug --core core.1234
microscope debug --web ./server -- --port 8080
```

To debug a Python or Node.js script, launch the interpreter or attach to a running process:

```sh
microscope debug python3 -- app.py
microscope debug --attach 1234
```

You can also define named `[[launch]]` configurations in `.microscope/config.toml` and trust the project once with `microscope config trust`:

```sh
microscope debug --launch server
```

## Breakpoints, watchpoints, and stepping

At the prompt, type `help` or `help COMMAND` for full syntax. The most common commands:

- `break main`, `break app.py:42`, `tbreak file.c:18` — set a breakpoint (or one-shot breakpoint).
- `break app.py:42 if total > 100` — stop only when the condition is true.
- `break app.py:42 log "total={total}"` — log without stopping.
- `rbreak ^parse_` — set breakpoints on every function matching a regex.
- `watch expr` — break when a memory location is written.
- `run`, `continue`, `next`, `step`, `finish` — start, resume, and step execution.
- `breakpoints`, `delete 1` — list or remove breakpoints.

For Python programs, conditions are evaluated with Python's own rules inside the stopped frame, and breakpoints have near-zero overhead on lines that do not match.

## Inspecting state

- `backtrace` (`bt`) and `frame N` — inspect the call stack and switch frames.
- `locals` and `print expr` — inspect local variables and evaluate expressions (see [Expressions](/expressions) and [Views](/views)).
- `tasks` — list goroutines, Tokio tasks, or Python `asyncio` tasks (Python 3.14+).
- `catch` and `handle` — stop on language exceptions/panics or configure per-signal stop/pass behavior. Signals the target ignores (such as `SIGPIPE`) are passed through without stopping unless overridden with `handle`.

## Multi-process debugging

Use `--follow` to control which child processes started by the target are debugged alongside it:

```sh
microscope debug --follow all ./supervisor
microscope debug --follow 'py*' ./runner
```

Valid modes are `auto`, `all`, `none`, or a filename glob pattern.

## Batch mode and exit codes

Pass `--batch` with `-e` / `--eval` or `-s` / `--script` (or commands on stdin) to run non-interactively:

```sh
microscope debug --batch -e 'break main' -e run -e backtrace ./server
microscope debug --batch --json -e run -e 'print config' ./server
```

In `--batch` mode, Microscope stops at the first failing command. If the debugged program runs to exit, `microscope debug --batch` propagates its exit code, or returns `128 + N` when terminated by signal `N`.

## Core dumps

Open ELF or Mach-O (`MH_CORE`) core dumps with `--core`. When inspecting a dump taken on another machine, pass `--sysroot`, `--module-path`, `--debug-dir`, or `--source-map` so Microscope can resolve modules and source files:

```sh
microscope debug --core core.1234 --sysroot /srv/rootfs --debug-dir /srv/debug
```
