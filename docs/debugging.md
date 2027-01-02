# Debugging

`microscope debug` debugs a launched program, a running process, or a core dump from an interactive REPL, a script, or the browser UI.

## Starting a session

Launch a program with arguments:

```sh
microscope debug ./target/debug/my-app -- --port 8080
```

Attach to a running process by PID or name, or open a core dump:

```sh
microscope debug --attach 12345
microscope debug --core core.12345 ./target/debug/my-app
```

Follow child processes (forks/execs) or open the web debugger:

```sh
microscope debug --follow ./my-launcher
microscope debug --web ./target/debug/my-app
```

Stop immediately at the program entry point before `main` when launching with `--web`:

```sh
microscope debug --web --stop-at-entry ./target/debug/my-app
```

## Common REPL commands

```text
(microscope) break main.rs:141          # set a breakpoint by file:line or symbol
(microscope) break search if count > 10 # conditional breakpoint
(microscope) watch counter              # hardware watchpoint on a variable
(microscope) run                        # start or restart the program
(microscope) continue                   # resume execution
(microscope) next                       # step over one source line
(microscope) step                       # step into a call
(microscope) finish                     # run until the current function returns
(microscope) backtrace                  # print the call stack
(microscope) frame 2                    # select stack frame 2
(microscope) locals                     # print local variables in the current frame
(microscope) print search_result        # evaluate an expression
(microscope) print/x flags              # format an integer in hexadecimal
(microscope) threads                    # list threads
(microscope) catch rust-panic on        # stop on language exceptions or panics
(microscope) quit                       # exit the debugger
```

When attaching to a running process, language exception and panic stops start off by default so that killing the debugger never leaves traps behind in the target. Use `catch` to opt in after attaching.

## Batch and scripted debugging

Run commands non-interactively with `--eval` (`-e`), `--script` (`-s`), `--batch`, and `--json`:

```sh
microscope debug --batch -e "break main" -e "run" -e "backtrace" ./my-app
microscope debug --batch --json -s inspect.dbg --core core.12345 ./my-app
```

## Symbols and source paths

When debugging stripped binaries or builds from another machine, pass extra symbol paths or rewrite source paths:

```sh
microscope debug --debug-dir /srv/symbols --source-map /build/src=/home/me/src ./my-app
microscope debug --sysroot /mnt/rootfs --core core.12345 ./my-app
```
