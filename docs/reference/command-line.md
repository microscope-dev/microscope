# Command line

<!-- Generated from the command line itself. To update it, run
     MICROSCOPE_UPDATE_CLI_REFERENCE=1 cargo test -p microscope-cli reference -->

`microscope`: Debug, profile, and query the telemetry of Linux and macOS programs.

`microscope help COMMAND` prints what this page says about a command, and
`microscope help --json` prints every command and option as JSON.

**Observe & Debug**

- [`run`](#microscope-run): Run a program and capture its logs, metrics, traces, and profile.
- [`record`](#microscope-record): Record where a program spends its time, from outside it.
- [`bench`](#microscope-bench): Compare two or more builds with paired unprofiled timings and optional profile diffs.
- [`debug`](#microscope-debug): Debug a program, a running process, or a core dump.
- [`web`](#microscope-web): Open the web UI for a local run or recorded `.usprof` captures.
- [`dap`](#microscope-dap): Serve the Debug Adapter Protocol to an editor.

**Query**

- [`dashboard`](#microscope-dashboard): Open or list telemetry dashboards from production, local runs, or JSON files.
- [`logs`](#microscope-logs): Query or follow logs and events.
- [`traces`](#microscope-traces): Find slow or failing spans, or show one whole trace.
- [`metrics`](#microscope-metrics): List metric series, or show one metric's values and rates.
- [`profile`](#microscope-profile): Inspect a recorded profile, symbolize one, or query fleet profiles.
- [`sql`](#microscope-sql): Run a Microscope SQL query, or inspect the SQL schema.

**Cloud**

- [`auth`](#microscope-auth): Sign in to a Microscope server, sign out, or show the account.
- [`upload`](#microscope-upload): Upload profiles or debug symbols to a Microscope server.
- [`agent`](#microscope-agent): Run the agent that registers this host with a Microscope server.

**Setup**

- [`visualizer`](#microscope-visualizer): Scaffold, build, and watch WebAssembly visualizers.
- [`config`](#microscope-config): Show, check, and create settings files, and trust projects.
- [`help`](#microscope-help): Show a command's help, or every command and option as JSON.

## Options every command takes

- `--color <WHEN>`: Color the output: auto, always, or never.

## Exit codes

```text
0  success
1  the command failed
2  the command line was wrong
3  a query found nothing, or no agent is running
128+N  the debugged program died from signal N
```

## microscope run

Run a program and capture its logs, metrics, traces, and profile.

```text
microscope run [OPTIONS] [-- <PROGRAM>...]
       microscope run <COMMAND>
```

- [`list`](#microscope-run-list): List local runs stored on this machine.

**Arguments**

- `PROGRAM`: The program to run and its arguments.

**Target**

- `-p`, `--attach <PID|NAME>`: Attach to a running process, by its id or by its name, to profile it and collect telemetry until it exits or Ctrl-C.
- `--cwd <DIR>`: Run the launched program in DIR instead of the current directory.
- `--env <NAME=VALUE>`: Set NAME to VALUE in the launched program's environment. May be repeated.

**Options**

- `--collect <SIGNALS>`: What to collect, separated by commas: logs, metrics, traces, profile, output (the program's stdout and stderr), or all.
- `--scrape <URL>`: Also scrape this Prometheus `/metrics` URL. May be repeated.
- `-o`, `--output <DIR>`: Write the run to DIR instead of `$XDG_STATE_HOME/microscope/runs/ID`.
- `--retain <SIZE>`: Keep at most SIZE of telemetry on disk, deleting the oldest finished runs first. Default: `2GB`.

**Web UI**

- `--dashboard <FILE>`: Open this dashboard JSON (works with `--web`, `--visual`, or companion `microscope dashboard`).
- `--web`: Open the browser UI for this session.
- `--port <PORT>`: Listen on PORT for --web. By default 7341, or any free port when it is taken.
- `--host <ADDRESS>`: Listen on ADDRESS for --web, such as 0.0.0.0 to share with the local network (default: 127.0.0.1).
- `--no-open`: With --web, print the link without opening a browser.

**Visual**

- `--visual <MODE>`: Render a live interactive terminal dashboard (`interactive`) or a compact post-run summary chart (`inline`) in a Kitty-capable terminal.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--stacks <VIEW>`: Stack view for CPU flame graphs: `code` (hide interpreter frames), `tasks`, or `native`. Default: `code`.
  - `code`: Each stack as its code sees it: Python and JavaScript functions without the interpreter's own frames, and each async task's own stack.
  - `tasks`: Each async task's own stack, with the interpreter's frames.
  - `native`: The native frames each thread ran.

**Settings**

- `--config <FILE>`: Read FILE instead of the user's settings file.
- `--no-config`: Read no settings files, neither the user's nor the project's.
- `--set <KEY=VALUE>`: Set a setting for this run, over the settings files, as `--set disassembly.syntax=att`. May be repeated. `microscope config show` lists the settings in effect.

Examples:

```text
microscope run -- ./server --port 8080
microscope run --web -- ./server --port 8080
microscope run --web --host 0.0.0.0 -- node server.mjs
microscope run --attach 1234
microscope run --collect logs,metrics,traces,output -- ./app
microscope run --scrape http://127.0.0.1:9090/metrics --retain 1GB -- ./worker
microscope run list
microscope run
```

The program gets the OTLP and StatsD addresses in its environment, so it reports here with no setup. With no program, collects what this machine sends until Ctrl-C. `microscope logs`, `traces`, `metrics`, `profile`, `sql`, and `microscope web` then read the run, while it runs and after.

### microscope run list

List local runs stored on this machine.

```text
microscope run list [OPTIONS]
```

**Options**

- `--json`: Print the run list as JSON.
- `--limit <N>`: Print at most N runs, newest first. Default: `20`.

## microscope record

Record where a program spends its time, from outside it.

```text
microscope record [OPTIONS] [-- <PROGRAM>...]
```

**Arguments**

- `PROGRAM`: The program to record and its arguments.

**Target**

- `-p`, `--attach <PID|NAME>`: Record a running process, by its id or its name, without stopping it, until it exits or Ctrl-C.
- `--cwd <DIR>`: Run the launched program in DIR instead of the current directory.
- `--env <NAME=VALUE>`: Set NAME to VALUE in the launched program's environment. May be repeated.
- `--cpu <LIST>`: Pin the launched program to these CPUs, such as `2` or `0,2-3`, leaving microscope every core for its own work.
- `--duration <DURATION>`: Stop recording after DURATION, such as 30s or 5m; a started program is then killed.
- `--repeat <N|DURATION>`: Run the launched program N times, or again and again for a DURATION such as 2s, and merge the runs into one profile.

**Output**

- `-o`, `--output <FILE>`: Write the profile to FILE. Default: `microscope.usprof`.
- `--window <DURATION>`: Keep only the last DURATION of the recording, such as 30s. SIGUSR2 saves the window as it is to FILE-1.usprof, FILE-2.usprof, and so on, as the recording goes on; FILE gets the last window.
- `--continuous <DIR>`: Record without end into DIR, as a segment file every [record] segment, each a complete profile of its span, deleting segments older than [record] keep. SIGUSR2 ends a segment early. `microscope profile DIR` reads them as one profile.
- `--symbolize <WHEN>`: When frames get their source lines. Default: `now`.
  - `now`: From the debug information on this host, as the recording ends.
  - `later`: Wherever the profile is opened, from the modules' build ids: this host keeps only build ids and addresses.
- `--report`: Print the summary report to standard output once the recording ends.
- `--visual <MODE>`: Render the recorded profile graphically in a Kitty-capable terminal once the `.usprof` write completes (`inline` or `interactive`).
  - `inline`: Emit a crisp flamegraph inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--self-contained`: Bundle machine code and line annotations for sampled functions inside the `.usprof` file so annotated disassembly works offline after this machine or temporary build disappears. Source file text is omitted unless `--include-source` is also passed.
- `--include-source`: Requires `--self-contained`. Also embed referenced source file text alongside bundled disassembly metadata.

**Sampling**

- `--preset <PRESET>`: How much to record, and what it may cost the program. Default: `dev`.
  - `prod`: 49 samples a second, auto stack copy, off-CPU off, syscall counts, 1% CPU budget: safe in production.
  - `dev`: 999 samples a second with a deep stack copy, off-CPU on, and syscall counts.
  - `max`: 9999 samples a second, off-CPU on, and full syscall capture.
- `--rate <HZ>`: Samples a second of each thread's CPU time, over the preset's.
- `--event <EVENT>`: Sample these events: cpu-clock, cycles, instructions, branch-misses, cache-misses, page-faults, minor-faults, major-faults, topdown (counts top-down L1/L2 pipeline slots on AMD Zen 4/5 and Intel ICL+ alongside the default), or rNNNN, the processor's own number for an event in hexadecimal, as in perf. By default, CPU recordings sample hardware cycles on Intel (using PEBS when available), and cpu-clock on AMD or when hardware counters are unavailable. May be repeated or separated by commas.
- `--function <SYMBOL>`: Count calls of SYMBOL and sample their stacks, instead of CPU time.
- `--period <N>`: Sample every N occurrences of --event, or capture a stack every N calls of --function, still counting every call.
- `--kernel-stacks`: Include kernel CPU time in samples, naming the system call on its calling user stack. On by default on Linux when BPF capabilities are available; pass explicitly to require it, or `--no-kernel-stacks` to sample user space only.
- `--no-kernel-stacks`: Sample user space only, excluding kernel CPU time (the default when BPF capabilities are unavailable).
- `--off-cpu <OFF_CPU>`: Record each interval a thread spends off its CPU, blocked or preempted, over the preset's choice: on except in production. One of `on`, `off`.
- `--hw-counters <HW_COUNTERS>`: Hardware PMU counters to open alongside a recording over the preset's choice: `off` in prod, `basic` (cycles and instructions) in dev, `all` (cycles, instructions, branches, and cache) in max. One of `off`, `basic`, `all`.
- `--snapshots <DURATION>`: Read where the program's tasks wait, such as goroutines and tokio tasks, and where its threads are, Python and JavaScript functions included, every DURATION, such as 100ms. Each snapshot reads the program's memory as it runs, leaving out each task or thread that changes while read, and the report counts those.
- `--allow-stopping`: Let microscope stop the program where that records more: each snapshot stops it to read a complete one, and without the BPF privileges ptrace traces system calls, stopping it at each call. Never in production: --preset prod refuses it.
- `--probes <SITES>`: The instrumentation sites to switch on in a program built with microscope's probes SDK: all, off, or names separated by commas, where a name that ends in `*` is a prefix. Default: `all`.

**System calls**

- `--syscalls <LEVEL>`: How much of each system call to record, over the preset's: off; sampled, zero-privilege periodic sampling of blocking syscalls via /proc without stopping the program; counts, every call counted in the kernel, with the failed and slow ones kept (prod, dev); calls, every call with its arguments and stack; or full, also whole strings and the bytes behind pointers (max). Kernel tracing needs `CAP_BPF` and `CAP_PERFMON`; without them the preset's level records no calls and says why, unless --allow-stopping traces them with ptrace or --syscalls sampled samples them via /proc.
- `--syscall-filter <FILTER>`: Keep only the system calls FILTER selects, expressions separated by spaces: `trace=%net,openat status=failed fd=3 signal=SIGTERM`.
- `--print-syscalls`: Also print each system call to standard error as it returns, in the layout of `profile --syscalls`. Needs --syscalls calls or full.
- `--save-on-slow <DURATION>`: Save the window, or end the segment, when a system call takes at least DURATION, such as 100ms, as SIGUSR2 does.
- `--save-on-errno <ERRNOS>`: Save the window, or end the segment, when a system call fails with one of ERRNOS, such as EIO,ENOSPC, as SIGUSR2 does.

**Web UI**

- `--web`: Open the browser UI for this session.
- `--port <PORT>`: Listen on PORT for --web. By default 7341, or any free port when it is taken.
- `--host <ADDRESS>`: Listen on ADDRESS for --web, such as 0.0.0.0 to share with the local network (default: 127.0.0.1).
- `--no-open`: With --web, print the link without opening a browser.

**Debug information**

- `--debug-dir <DIR>`: Search DIR for the separate debug files of modules stripped of their debug information, before the system's directories. May be repeated.
- `--debuginfod`: Download debug files no directory holds from the debuginfod servers `DEBUGINFOD_URLS` lists, sending them the modules' build ids.
- `--no-cache`: Read debug information afresh, neither reading nor writing the image cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.

**Settings**

- `--config <FILE>`: Read FILE instead of the user's settings file.
- `--no-config`: Read no settings files, neither the user's nor the project's.
- `--set <KEY=VALUE>`: Set a setting for this run, over the settings files, as `--set disassembly.syntax=att`. May be repeated. `microscope config show` lists the settings in effect.

Examples:

```text
microscope record -- ./program arg1
microscope record --web --duration 30s -- ./program
microscope record -o out.usprof --report -- ./program
microscope record --attach 1234 --duration 30s
microscope record --syscalls calls --print-syscalls -- ./program
microscope record --preset prod --continuous profiles/ --attach server
microscope record --set record.stack-bytes=32768 -- ./program
microscope record --symbolize later -o base.usprof -- ./program
```

`microscope profile microscope.usprof` reads what this writes, and `microscope profile --base base.usprof new.usprof` compares two recordings.

The rarer knobs are [record] settings, set in the settings file or as --set record.NAME=VALUE: stack-bytes, budget, syscall-cap, probe-timeout, segment, and keep.

## microscope bench

Compare two or more builds with paired unprofiled timings and optional profile diffs.

```text
microscope bench [OPTIONS] [TARGET]... [-- <ARG>...]
       microscope bench <COMMAND>
```

- [`show`](#microscope-bench-show): Re-render a saved benchmark report or re-evaluate its verdict with a different practical threshold without re-running benchmarks.

**Arguments**

- `TARGET`: Executables (or shell snippets when `--shell` is set) to compare: the first is the baseline, followed by one or more candidates. Executed directly without shell evaluation unless `--shell` is set; pass shared arguments after `--`.
- `ARG`: Shared arguments passed verbatim to every target after `--` (no implicit shell splitting or glob expansion).

**Targets**

- `--base <PROGRAM>`: Explicit baseline executable (optional; defaults to the first positional TARGET). Executed directly without shell evaluation unless `--shell` is set.
- `-n`, `--name <NAME>`: Friendly display name for each target in order (repeatable, e.g. `-n scalar -n avx2`).
- `-S`, `--shell <SHELL>`: Run each target through a shell (`sh -c` when passed without a value, `--shell=none` to disable, or `--shell=bash` / `--shell='bash --norc'`). Disabled by default so executable paths run directly without shell evaluation.

**Sweep**

- `-L`, `--param <NAME=V1,V2,...>`: Parameter sweep `NAME=V1,V2,...` substituted for `{NAME}` across targets, shared arguments, hooks, env values, and `--input` (repeatable for Cartesian product sweeps producing a paired speedup matrix).

**Measurement**

- `-w`, `--warmup <N>`: Warmup executions per build before measured pairs begin (default: 3; configurable via `[bench].warmup`).
- `-r`, `--repeat <N>`: Number of paired executions to measure in balanced AB/BA order (default: 30; configurable via `[bench].repeat`).
- `--cpu <CPUS>`: Pin benchmarked processes to these CPUs (e.g. `2` or `0,2`). Fails before measuring if the requested CPUs are unavailable or rejected by cpuset.
- `--min-duration <DURATION>`: Minimum sample duration per side of a pair (e.g. `100ms`). Calibrates a shared repeat count outside the timed comparison when a single process invocation finishes faster than DURATION.
- `--order <ORDER|FILE>`: Explicit pair order (`AB,BA,...`) or path to a prior `bench --json` file whose recorded pair order should be replayed.
- `--seed <SEED>`: Seed for balanced random AB/BA pair order shuffling.

**Statistics**

- `--threshold <PERCENT>`: Practical equivalence threshold percentage (default: 2.0%; configurable via `[bench].threshold`). A 95% interval entirely below -THRESHOLD is Faster, entirely above +THRESHOLD is Slower, and entirely within [-THRESHOLD, +THRESHOLD] is Practically equivalent.

**Validation**

- `--timeout <DURATION>`: Per-execution timeout (e.g. `30s`). Timed-out executions mark the pair invalid and prevent a speedup verdict.
- `--check-output`: Compare SHA-256 checksums of baseline and candidate stdout in every pair. Mismatches mark the pair invalid and prevent a speedup verdict.
- `--validator <CMD>`: Shell command run after each execution to validate output. Receives `MICROSCOPE_BENCH_OUTPUT_FILE`, `MICROSCOPE_BENCH_ROLE`, `MICROSCOPE_BENCH_INVOCATION`, and `MICROSCOPE_BENCH_EXIT_CODE`. Non-zero exit marks the pair invalid.

**Metadata**

- `--work <N>`: Optional declared work units completed per invocation (marks workload size in metadata and scales profile explanations per unit of work).

**Environment**

- `--cwd <DIR>`: Working directory for all benchmarked targets.
- `--input <FILE>`: File piped to stdin of every benchmarked invocation (re-opened from byte 0 on each run).
- `--env <KEY=VALUE>`: Environment variable `KEY=VALUE` applied to all targets (repeatable).
- `--baseline-env <KEY=VALUE>`: Environment variable `KEY=VALUE` applied only to baseline (repeatable).
- `--candidate-env <KEY=VALUE>`: Environment variable `KEY=VALUE` applied only to candidates (repeatable).

**Lifecycle**

- `-s`, `--setup <CMD>`: Shell command executed once before calibration and warmups begin (outside all timing).
- `-p`, `--prepare <CMD>`: Shell command executed before every invocation of baseline and candidate (outside the wall-clock timer). Receives `MICROSCOPE_BENCH_PHASE` and `MICROSCOPE_BENCH_ROLE`.
- `-c`, `--cleanup <CMD>`: Shell command executed once after all measurements and follow-up profiles complete (runs even when pairs fail).

**Diagnosis**

- `--profile <DIR>`: After timing completes, record separate follow-up CPU profiles of baseline and each candidate to explain where time changed. Optionally pass a directory (`--profile=DIR`) to save `.usprof` files there. Profiled runs never enter the timing samples.
- `--tree`: Include a hierarchical call-tree diff (terminal equivalent of a flamegraph diff) from the follow-up profiles. Implies `--profile`.
- `--disassemble <SYMBOL>`: Include an annotated disassembly diff from the follow-up profiles. Omit `=SYMBOL` to automatically disassemble the top changed function. Implies `--profile`.

**Output**

- `-v`, `--verbose`: Print full calibration breakdown, CI methodology, and environment diagnostics in text output.
- `--json`: Print full machine-readable results (including raw pair observations) as JSON to stdout.
- `-o`, `--output <FILE>`: Write full machine-readable JSON results to FILE while still printing the human-readable report to stdout.
- `--export-markdown <FILE>`: Write a Markdown summary table (suitable for PR descriptions) to FILE.

**Web UI**

- `--web`: Open the browser UI for this session.
- `--port <PORT>`: Listen on PORT for --web. By default 7341, or any free port when it is taken.
- `--host <ADDRESS>`: Listen on ADDRESS for --web, such as 0.0.0.0 to share with the local network (default: 127.0.0.1).
- `--no-open`: With --web, print the link without opening a browser.

**Settings**

- `--config <FILE>`: Read FILE instead of the user's settings file.
- `--no-config`: Read no settings files, neither the user's nor the project's.
- `--set <KEY=VALUE>`: Set a setting for this run, over the settings files, as `--set disassembly.syntax=att`. May be repeated. `microscope config show` lists the settings in effect.

**Debug information**

- `--no-cache`: Read debug information afresh, neither reading nor writing the image cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.

Examples:

```text
microscope bench ./before ./after -- --input fixture.bin
microscope bench './my dir/before' './my dir/after' -- --input 'my fixture.bin'
microscope bench ./before ./after -w 3 -r 30 --cpu 2 -n scalar -n avx2 -- --input fixture.bin
microscope bench --shell './app --mode=old' './app --mode=new' -n old -n new
microscope bench ./before ./after --check-output --profile -o bench.json --export-markdown bench.md -- --input fixture.bin
microscope bench ./before ./after -L size=64,1024,65536 -- --size {size}
microscope bench ./before ./after --profile --web
microscope bench ./before ./after --tree --disassemble
microscope bench show latest --tree --disassemble=hot_loop
microscope bench show bench.json --threshold 5.0
microscope bench ./before ./opt1 ./opt2 --json -- --input fixture.bin
```

Exit codes:

```text
0  completed with Faster or Practically equivalent verdict
1  tool or setup failure (missing executable, unavailable CPU pin)
2  invalid command line
4  invalid measurement (crash, timeout, unexpected exit status, failed output check)
5  inconclusive evidence (interval crosses threshold or too few usable pairs)
6  measured regression (Slower verdict)
```

### microscope bench show

Re-render a saved benchmark report or re-evaluate its verdict with a different practical threshold without re-running benchmarks.

```text
microscope bench show [OPTIONS] [FILE|RUN]
```

**Arguments**

- `FILE|RUN`: Benchmark JSON file, local bench run directory, run ID, or `latest` (default: `latest`). Default: `latest`.

**Options**

- `--threshold <PERCENT>`: Re-evaluate every candidate's verdict against a new practical equivalence threshold percentage without re-running benchmarks.
- `-v`, `--verbose`: Print full calibration breakdown, CI methodology, and environment diagnostics in text output.
- `--tree`: Include a hierarchical call-tree diff from saved follow-up profiles.
- `--disassemble <SYMBOL>`: Include an annotated disassembly diff from saved follow-up profiles. Omit `=SYMBOL` to automatically disassemble the top changed function.
- `--json`: Print the (possibly re-evaluated) report as JSON to stdout.
- `--markdown`: Print a GitHub-flavored Markdown summary table to stdout.
- `-o`, `--output <FILE>`: Write the (possibly re-evaluated) JSON report to FILE.
- `--export-markdown <FILE>`: Write a Markdown summary table to FILE.

**Web UI**

- `--web`: Open the browser UI for this session.
- `--port <PORT>`: Listen on PORT for --web. By default 7341, or any free port when it is taken.
- `--host <ADDRESS>`: Listen on ADDRESS for --web, such as 0.0.0.0 to share with the local network (default: 127.0.0.1).
- `--no-open`: With --web, print the link without opening a browser.

## microscope debug

Debug a program, a running process, or a core dump.

```text
microscope debug [OPTIONS] [PROGRAM] [ARGS]...
       microscope debug <COMMAND>
```

- [`views`](#microscope-debug-views): Check and explain how views present program types.

**Arguments**

- `PROGRAM`: Native program to launch. With --attach or --core, the program is normally discovered but can be supplied when automatic discovery is unavailable.
- `ARGS`: Arguments passed to the launched program. Accepted with or without `--`; pass `--` when a program argument begins with `-` or when overriding a launch configuration's arguments.

**Target**

- `-p`, `--attach <PID|NAME>`: Attach to a running process, by its id or by its name, which must name exactly one process.
- `--core <CORE>`: Inspect a core dump. The program recorded in the dump is used by default.
- `-l`, `--launch <NAME>`: Start the project's launch configuration NAME, from its .microscope/config.toml. A project with one starts it by default.
- `--follow <MODE|PROGRAM>`: Which processes the program starts are debugged too, over [follow]: `auto`, `all`, or `none`, or a program to debug by file name, as `node` or 'py*'. May be repeated.

**Commands**

- `-e`, `--eval <COMMAND>`: Run one debugger command. May be repeated.
- `-s`, `--script <FILE>`: Run the debugger commands in FILE, one per line. May be repeated.
- `--batch`: Run the commands and exit, without a prompt. Stops at the first command that fails.
- `--json`: With --batch, print each command as one line of JSON: its text, whether it worked, and what it printed.

**Settings**

- `--config <FILE>`: Read FILE instead of the user's settings file.
- `--no-config`: Read no settings files, neither the user's nor the project's.
- `--set <KEY=VALUE>`: Set a setting for this run, over the settings files, as `--set disassembly.syntax=att`. May be repeated. `microscope config show` lists the settings in effect.
- `--trust-project`: Use the project's startup commands, aliases, and launch configurations in this session without being asked.

**Core dump files**

- `--sysroot <DIR>`: Look up the core dump's recorded module paths inside DIR, a copy of the files of the machine that wrote it, instead of on this machine.
- `--module-path <DIR>`: Search DIR for core dump modules missing from their recorded paths or not matching the dump, by file name and then by build-id. May be repeated.
- `--allow-module-mismatch`: Use module files that cannot be proven to match the core dump.

**Debug information**

- `--source-map <FROM=TO>`: Read source files recorded under FROM from TO instead, such as for a program built elsewhere. May be repeated; earlier rules are tried first.
- `--debug-dir <DIR>`: Search DIR for the separate debug files of modules stripped of their debug information, before the system's directories. May be repeated.
- `--debuginfod`: Download debug files no directory holds from the debuginfod servers `DEBUGINFOD_URLS` lists, sending them the modules' build ids.
- `--no-cache`: Read debug information afresh, neither reading nor writing the image cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.
- `--views <FILE>`: Present values with the views in FILE, ahead of the project's, the user's, the program's own, and the built-in ones. May be repeated; later files come first.
- `--views-dir <DIR>`: Load views and renderers from DIR instead of .microscope/views.

**Web UI**

- `--stop-at-entry`: With --web, stop at the launched program's first instruction.
- `--web`: Open the browser UI for this session.
- `--port <PORT>`: Listen on PORT for --web. By default 7341, or any free port when it is taken.
- `--host <ADDRESS>`: Listen on ADDRESS for --web, such as 0.0.0.0 to share with the local network (default: 127.0.0.1).
- `--no-open`: With --web, print the link without opening a browser.

**Launch environment**

- `--cwd <DIR>`: Run the launched program in DIR instead of the current directory.
- `--env <NAME=VALUE>`: Set NAME to VALUE in the launched program's environment. May be repeated.

Examples:

```text
microscope debug ./server -- --port 8080
microscope debug --web ./server -- --port 8080
microscope debug --web --attach 1234
microscope debug --attach 1234
microscope debug --core core.1234
microscope debug --batch -e 'break main' -e run -e backtrace ./server
microscope debug --batch --json -e run -e 'print config' ./server
microscope debug views check ./server
```

### microscope debug views

Check and explain how views present program types.

```text
microscope debug views [OPTIONS] <COMMAND>
```

- [`check`](#microscope-debug-views-check): Report which view presents each of the program's types that a view's pattern names, and the loaded views that present no type. Fails when a view file, or a view loaded for the session or carried by the program, cannot be used.
- [`explain`](#microscope-debug-views-explain): Explain which view presents a type of the program, and why each view tried before it did not bind.
- [`replay`](#microscope-debug-views-replay): Replay the kernel runs that the debugger's `views record` wrote, with no program. Fails unless every run does again what it did.

Examples:

```text
microscope debug views check ./server
microscope debug views explain ./server 'std::vector<int>'
microscope debug views replay tree.runs
```

#### microscope debug views check

Report which view presents each of the program's types that a view's pattern names, and the loaded views that present no type. Fails when a view file, or a view loaded for the session or carried by the program, cannot be used.

```text
microscope debug views check [OPTIONS] <PROGRAM>
```

**Arguments**

- `PROGRAM`: The program whose types to check.

**Options**

- `--views <FILE>`: Also present values with the views in FILE. May be repeated.

Example:

```text
microscope debug views check ./server --views team.views
```

#### microscope debug views explain

Explain which view presents a type of the program, and why each view tried before it did not bind.

```text
microscope debug views explain [OPTIONS] <PROGRAM> <TYPE>
```

**Arguments**

- `PROGRAM`: The program that defines the type.
- `TYPE`: The type, as an expression names one: `intvec`, `std::vector<int>`.

**Options**

- `--views <FILE>`: Also present values with the views in FILE. May be repeated.

Example:

```text
microscope debug views explain ./server 'std::vector<int>'
```

#### microscope debug views replay

Replay the kernel runs that the debugger's `views record` wrote, with no program. Fails unless every run does again what it did.

```text
microscope debug views replay [OPTIONS] <RECORDING>
```

**Arguments**

- `RECORDING`: The recorded runs.

**Options**

- `--kernel <FILE>`: Replay with the kernel module in FILE, rather than the built-in kernel each run names.

Example:

```text
microscope debug views replay tree.runs --kernel preorder.wasm
```

## microscope web

Open the web UI for a local run or recorded `.usprof` captures.

```text
microscope web [OPTIONS] [CAPTURE]...
```

**Arguments**

- `CAPTURE`: One or two .usprof captures to explore or compare.

**Options**

- `--base <FILE>`: Compare against this baseline .usprof capture.
- `--run <ID|DIR>`: Explore a local `microscope run`, running or finished (defaults to the latest run when no ID or directory is given).
- `--dashboard <FILE>`: Open this dashboard JSON with a local run.

**Web UI**

- `--port <PORT>`: Listen on PORT. By default 7341, or any free port when it is taken.
- `--host <ADDRESS>`: Listen on ADDRESS, such as 0.0.0.0 to share with the local network. Anyone who can reach it and has a link can use the session. Default: `127.0.0.1`.
- `--no-open`: Print the link without opening a browser.

**Debug information**

- `--no-cache`: Read debug information afresh, neither reading nor writing the image cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.

Examples:

```text
microscope web                           open the latest local run
microscope web --run                     open the latest local run
microscope web --run ID|DIR              open a specific local run
microscope web out.usprof                explore a recorded profile
microscope web before.usprof after.usprof  compare two profiles
microscope web --base before.usprof after.usprof
```

To debug, profile, or observe a program directly in the browser, pass --web:

```text
microscope run --web -- ./server
microscope record --web -- ./program
microscope debug --web -- ./program
```

## microscope dap

Serve the Debug Adapter Protocol to an editor.

```text
microscope dap [OPTIONS]
```

**Options**

- `--listen <ADDRESS>`: Listen on ADDRESS, such as 127.0.0.1:4711, instead of using stdin and stdout. Clients are served one at a time.
- `--log <FILE>`: Append every message to FILE.
- `--connect <SOCKET>`: Relay stdin and stdout to the group socket SOCKET, which a child session's configuration names, for a client that can start a child session only as a program it runs, as nvim-dap does.

**Debug information**

- `--no-cache`: Read debug information afresh, neither reading nor writing the image cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.

Examples:

```text
microscope dap
microscope dap --listen 127.0.0.1:4711 --log dap.log
```

## microscope dashboard

Open or list telemetry dashboards from production, local runs, or JSON files.

```text
microscope dashboard [OPTIONS] [DASHBOARD]
       microscope dashboard <COMMAND>
```

- [`list`](#microscope-dashboard-list): List available built-in, project-local, and remote server dashboards.

**Arguments**

- `DASHBOARD`: Dashboard ID (e.g. `fleet-overview`, `42`), built-in template (`service-health`, `profile-comparison`, `capture`), or path to a `.json` file. Omit to open the default local dashboard.

**Options**

- `--panel <PANEL_ID>`: Render or select one specific panel ID (e.g. `duration`, `spans`, `cost`).
- `-s`, `--service <SERVICE>`: Narrow panel queries to this service name.
- `--refresh <DURATION|off>`: Override auto-refresh interval (e.g. `2s`, `10s`, `off`).
- `--scale <1|2>`: Override terminal backing pixel scale (`1` or `2`).
- `--stacks <VIEW>`: Stack view for profile panels: `code` (hide interpreter frames), `tasks`, or `native`. Default: `code`.
  - `code`: Each stack as its code sees it: Python and JavaScript functions without the interpreter's own frames, and each async task's own stack.
  - `tasks`: Each async task's own stack, with the interpreter's frames.
  - `native`: The native frames each thread ran.

**Source**

- `--run <ID|DIR>`: Read this local run, by its id or its directory, instead of the latest `microscope run`.
- `--remote`: Query the Microscope server you are signed in to, instead of a local run.
- `--project <PROJECT>`: Query this project of the server, by name or numeric id. Implies --remote.
- `--org <ORG>`: Query this organization of the server, by name or numeric id. Implies --remote.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 1d12h. By default all of a local run, and 1h of the server.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.

**Output**

- `--format <FORMAT>`: Output format: `table` on a terminal and `ndjson` in a pipe by default.
  - `table`: Aligned columns (default on a TTY).
  - `ndjson`: Newline-delimited JSON with header line (default when piped).
  - `tsv`: Tab-separated values with column header row.
  - `json`: Single JSON document with `schema_version: 1` and `rows` array.
- `--json`: Print one JSON document, as `--format json`.
- `--fields <COLUMNS>`: More columns to print, separated by commas.
- `--explain`: Print the SQL the command runs and its plan, without running it.
- `--visual <MODE>`: Render the query graphically in a Kitty-capable terminal (`inline` or `interactive`). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active visualization `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific bucket, span, log row, or key for `--selection-json` or initial `--visual` focus.

Examples:

```text
microscope dashboard --visual=interactive
microscope dashboard list --org acme
microscope dashboard fleet-overview --project prod --visual=interactive
microscope dashboard 42 --project prod --since 6h --visual=interactive
microscope dashboard service-health --panel duration --visual=inline
microscope dashboard ./ops/checkout.json --run latest --visual=interactive
```

### microscope dashboard list

List available built-in, project-local, and remote server dashboards.

```text
microscope dashboard list [OPTIONS]
```

**Options**

- `--org <ORG>`: Query dashboards for this organization (id or name) on the server.
- `--remote`: List dashboards from the remote server even without `--org`.
- `--json`: Emit JSON instead of a table.

## microscope logs

Query or follow logs and events.

```text
microscope logs [OPTIONS]
```

**Options**

- `-s`, `--service <SERVICE>`: Keep only this service's logs.
- `--level <LEVEL>`: Keep only logs at LEVEL or above: trace, debug, info, warn, error, or fatal.
- `--grep <WORDS>`: Keep only logs whose body holds these words, whatever their case.
- `--event <KIND>`: Show events instead of log lines: `any`, or one kind, such as `oom_kill`, `crash`, `process_exec`, `container_restart`, or `k8s_event`.
- `-f`, `--follow`: Print logs as they arrive, until Ctrl-C.
- `--limit <N>`: Print at most N rows, unless following. Default: `200`.

**Source**

- `--run <ID|DIR>`: Read this local run, by its id or its directory, instead of the latest `microscope run`.
- `--remote`: Query the Microscope server you are signed in to, instead of a local run.
- `--project <PROJECT>`: Query this project of the server, by name or numeric id. Implies --remote.
- `--org <ORG>`: Query this organization of the server, by name or numeric id. Implies --remote.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 1d12h. By default all of a local run, and 1h of the server.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.

**Output**

- `--format <FORMAT>`: Output format: `table` on a terminal and `ndjson` in a pipe by default.
  - `table`: Aligned columns (default on a TTY).
  - `ndjson`: Newline-delimited JSON with header line (default when piped).
  - `tsv`: Tab-separated values with column header row.
  - `json`: Single JSON document with `schema_version: 1` and `rows` array.
- `--json`: Print one JSON document, as `--format json`.
- `--fields <COLUMNS>`: More columns to print, separated by commas.
- `--explain`: Print the SQL the command runs and its plan, without running it.
- `--visual <MODE>`: Render the query graphically in a Kitty-capable terminal (`inline` or `interactive`). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active visualization `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific bucket, span, log row, or key for `--selection-json` or initial `--visual` focus.

Examples:

```text
microscope logs --level error --since 15m
microscope logs -s checkout --grep 'connection refused'
microscope logs --follow
microscope logs --event oom_kill --json
microscope logs --event any --remote --since 24h
microscope logs --run ./run --fields pod,trace_id
```

Reads the latest local `microscope run` unless --run, --remote, or --project says otherwise. Exits 3 when the query finds nothing.

## microscope traces

Find slow or failing spans, or show one whole trace.

```text
microscope traces [OPTIONS] [TRACE_ID]
```

**Arguments**

- `TRACE_ID`: Show this trace whole: its span tree, its logs, and the profile samples its spans cover. A 32-character hex id.

**Options**

- `-s`, `--service <SERVICE>`: Keep only this service's spans.
- `--slow`: Show the slowest spans first, rather than the latest.
- `--errors`: Keep only spans that failed.
- `--limit <N>`: Print at most N spans. Default: `50`.

**Source**

- `--run <ID|DIR>`: Read this local run, by its id or its directory, instead of the latest `microscope run`.
- `--remote`: Query the Microscope server you are signed in to, instead of a local run.
- `--project <PROJECT>`: Query this project of the server, by name or numeric id. Implies --remote.
- `--org <ORG>`: Query this organization of the server, by name or numeric id. Implies --remote.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 1d12h. By default all of a local run, and 1h of the server.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.

**Output**

- `--format <FORMAT>`: Output format: `table` on a terminal and `ndjson` in a pipe by default.
  - `table`: Aligned columns (default on a TTY).
  - `ndjson`: Newline-delimited JSON with header line (default when piped).
  - `tsv`: Tab-separated values with column header row.
  - `json`: Single JSON document with `schema_version: 1` and `rows` array.
- `--json`: Print one JSON document, as `--format json`.
- `--fields <COLUMNS>`: More columns to print, separated by commas.
- `--explain`: Print the SQL the command runs and its plan, without running it.
- `--visual <MODE>`: Render the query graphically in a Kitty-capable terminal (`inline` or `interactive`). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active visualization `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific bucket, span, log row, or key for `--selection-json` or initial `--visual` focus.

Examples:

```text
microscope traces --errors
microscope traces -s checkout --slow --since 30m
microscope traces 4bf92f3577b34da6a3ce929d0e0e4736
microscope traces 4bf92f3577b34da6a3ce929d0e0e4736 --json
```

Reads the latest local `microscope run` unless --run, --remote, or --project says otherwise. Exits 3 when the query finds nothing.

## microscope metrics

List metric series, or show one metric's values and rates.

```text
microscope metrics [OPTIONS] [NAME]
```

**Arguments**

- `NAME`: The metric to show; every metric series is listed when none is given.

**Options**

- `--service-health`: Inspect panels from the built-in `service-health.json` dashboard (use `--select <PANEL_ID>` with `--visual` or `--selection-json`).
- `-s`, `--service <SERVICE>`: Keep only this service's metrics.
- `--by <LABEL>`: Group values by this label, such as `code`, `method`, or `host`.
- `--bucket <INTERVAL>`: The width of each time bucket of a metric's values. Default: `1 minute`.
- `--limit <N>`: Print at most N rows. Default: `100`.

**Source**

- `--run <ID|DIR>`: Read this local run, by its id or its directory, instead of the latest `microscope run`.
- `--remote`: Query the Microscope server you are signed in to, instead of a local run.
- `--project <PROJECT>`: Query this project of the server, by name or numeric id. Implies --remote.
- `--org <ORG>`: Query this organization of the server, by name or numeric id. Implies --remote.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 1d12h. By default all of a local run, and 1h of the server.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.

**Output**

- `--format <FORMAT>`: Output format: `table` on a terminal and `ndjson` in a pipe by default.
  - `table`: Aligned columns (default on a TTY).
  - `ndjson`: Newline-delimited JSON with header line (default when piped).
  - `tsv`: Tab-separated values with column header row.
  - `json`: Single JSON document with `schema_version: 1` and `rows` array.
- `--json`: Print one JSON document, as `--format json`.
- `--fields <COLUMNS>`: More columns to print, separated by commas.
- `--explain`: Print the SQL the command runs and its plan, without running it.
- `--visual <MODE>`: Render the query graphically in a Kitty-capable terminal (`inline` or `interactive`). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active visualization `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific bucket, span, log row, or key for `--selection-json` or initial `--visual` focus.

Examples:

```text
microscope metrics
microscope metrics http_requests_total --by code
microscope metrics process_cpu_seconds_total --since 15m --json
```

Reads the latest local `microscope run` unless --run, --remote, or --project says otherwise. Exits 3 when the query finds nothing.

## microscope profile

Inspect a recorded profile, symbolize one, or query fleet profiles.

```text
microscope profile [OPTIONS] [FILE]
       microscope profile <COMMAND>
```

- [`symbolize`](#microscope-profile-symbolize): Give a profile recorded with `--symbolize later` its source lines.
- [`flame`](#microscope-profile-flame): Show the functions the fleet spends its CPU time in.
- [`over-time`](#microscope-profile-over-time): Show CPU use over time, a series for each value of a dimension.
- [`by-machine`](#microscope-profile-by-machine): Show each machine's CPU use, the ones furthest from the median first.
- [`breakdown`](#microscope-profile-breakdown): Show total CPU use for each value of a dimension.
- [`dimensions`](#microscope-profile-dimensions): List the projects, machines, and dimensions there are to query.

**Arguments**

- `FILE`: The profile to inspect, or a directory of --continuous segments. Defaults to the latest local `microscope run`'s profile when omitted.

**Target**

- `--run <ID|DIR>`: Summarize the profile of a local `microscope run` (defaults to the latest run when no ID or directory is given).
- `--binary <PATH>`: Relocated executable or directory to match by digest or build ID when disassembling a profile whose recorded binary path is gone (repeatable).

**View**

- `--base <FILE>`: Compare absolute costs against this profile.
- `--work <N>`: Work count completed by this recording (for example items or requests); divides reported costs to compare cost per unit of work.
- `--base-work <N>`: Requires --base. Work count completed by the --base recording for per-unit-of-work comparisons.
- `--tree`: Show the call tree instead of the most expensive functions.
- `--focus <SYMBOL>`: Show this function's callers and callees; --tree shows its subtree. With --syscalls, only the calls whose stack passes through it.
- `--disassemble <SYMBOL>`: Show profile-annotated disassembly for SYMBOL, in the syntax of [disassembly] syntax. Where the processor tags the instructions it samples, they divide SYMBOL's time by how long each stalled (AMD IBS), or with `--event cycles` by how often each was tagged.
- `--base-symbol <SYMBOL>`: Requires --disassemble and --base. Symbol name to disassemble in the --base profile when a function was renamed or changed template/namespace between before and after.
- `--waits`: Show where snapshots found tasks and threads, each weighted by the time it stands for, rather than the CPU samples.
- `--syscalls`: Print the system calls the recording kept, in the order they returned.
- `--syscall-filter <FILTER>`: Print only the system calls FILTER keeps: `trace=openat status=failed`, with expressions separated by spaces. Implies --syscalls.
- `--summary`: Requires --syscalls (or --syscall-filter). Print a table of system calls and their sites instead of the call log.
- `--runs`: List each repetition recorded with `--repeat` (duration, CPU time, samples, coverage, exit status, and counters) plus summary spread.

**Filter**

- `--iteration <N>`: Select 1-indexed repetition N from a `--repeat` recording.
- `--base-iteration <N>`: Select 1-indexed repetition N as the baseline (from `--base`, or from this file when `--base` is omitted and `--iteration` is given).
- `--pid <PID>`: Report only the samples of process PID; repeatable.
- `--tid <TID>`: Report only the samples of thread TID; repeatable.
- `--command <TEXT>`: Report only processes whose command line or recorded comm holds TEXT, in the --base profile too, as `--command type=renderer`.
- `--event <EVENT>`: Select which recorded event to report in a multi-event profile (e.g. `--event branch-misses`).
- `--metric <METRIC>`: Metric unit for function weights and --base diffs (scales sample shares against recorded PMU hardware counters when the recording used cpu-clock). One of `time`, `cycles`, `instructions`.

**Stack shaping**

- `--stacks <STACKS>`: Which frames each stack shows. Default: `code`.
  - `code`: Each stack as its code sees it: Python and JavaScript functions without the interpreter's own frames, and each async task's own stack.
  - `tasks`: Each async task's own stack, with the interpreter's frames.
  - `native`: The native frames each thread ran.
- `--lines`: Tell frames apart by their lines, not only their functions.
- `--fold-inlines`: Count each inlined function as part of the function it was inlined into. On by default for code with line tables only, unless --focus is given.
- `--invert`: Requires --tree. Nest each function's callers under it, out to the outermost frame: with --focus, the callers of that function only.
- `--rewrite-symbol <FROM=TO>`: Rewrite symbol names with FROM=TO regex substitution before aggregating, focusing, disassembling, or diffing (repeatable; escape `=` in FROM as `\=`; `$1`/`${name}` expand captures, `$$` is a literal `$`), e.g. `--rewrite-symbol 'N_AVX2::=N_AVX3_DL::'`.
- `--exact-symbols`: Disable automatic pairing of compiler-generated anonymous symbol suffixes (Zig `__anon_*`/`__struct_*`, Rust `::h*`, LLVM `.llvm.*`) in `--base` diffs.
- `--merge <SYMBOL>`: Remove this function from every stack and add its time to its caller.
- `--drop <SYMBOL>`: Remove every sample whose stack contains this function.
- `--collapse <SYMBOL>`: Merge each run of this function calling itself into its first call.
- `--collapse-recursion`: Cut every cycle out of each stack, direct or through other functions: a function called again cuts the stack back to its first call.

**Output**

- `--limit <N>`: Show this many functions, call sites of system calls, messages, and threads that ran zones. Default: `20`.
- `--min-percent <PERCENT>`: Hide call-tree nodes (or --disassemble blocks) below this percentage of the total (or of the focused/disassembled symbol's total). Pass `0` with `--disassemble` to show every block and disable collapsing cold stretches. Default: `1`.
- `--max-depth <N>`: Requires --tree. Limit call-tree output to at most N levels below each root (`0` shows only roots).
- `--json`: Print the report as JSON.
- `--pprof <FILE>`: Export the profile as a gzipped pprof protobuf (use `-` for stdout).
- `--visual <MODE>`: Render the profile graphically in a Kitty-capable terminal (`inline` scrollback flamegraph or `interactive` viewer). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp flamegraph inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active profile `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific frame key or symbol name for `--selection-json`.

**Settings**

- `--config <FILE>`: Read FILE instead of the user's settings file.
- `--no-config`: Read no settings files, neither the user's nor the project's.
- `--set <KEY=VALUE>`: Set a setting for this run, over the settings files, as `--set disassembly.syntax=att`. May be repeated. `microscope config show` lists the settings in effect.

**Debug information**

- `--no-cache`: Read debug information afresh, neither reading nor writing the image cache in `MICROSCOPE_CACHE_DIR` or `~/.cache/microscope/images`.

Examples:

```text
microscope profile
microscope profile out.usprof
microscope profile out.usprof --tree --focus parse_request
microscope profile out.usprof --json --limit 50
microscope profile --base before.usprof after.usprof
microscope profile out.usprof --syscalls --syscall-filter 'trace=openat status=failed'
microscope profile out.usprof --disassemble hot_loop --set disassembly.syntax=att
microscope profile symbolize out.usprof
microscope profile flame --project checkout --since 15m
microscope profile over-time --by service.version --compare previous-period
```

With no file or subcommand, summarizes the profile of the latest local `microscope run`. `--base` compares functions and hardware counters, and reads profiles recorded with `--symbolize later` too.

### microscope profile symbolize

Give a profile recorded with `--symbolize later` its source lines.

```text
microscope profile symbolize [OPTIONS] <FILE>
```

**Arguments**

- `FILE`: The profile to give source lines.

**Options**

- `-o`, `--output <FILE>`: Write the profile to FILE rather than over the one read.

**Debug information**

- `--debug-dir <DIR>`: Search DIR for the separate debug files of modules stripped of their debug information, before the system's directories. May be repeated.
- `--debuginfod`: Download debug files no directory holds from the debuginfod servers `DEBUGINFOD_URLS` lists, sending them the modules' build ids.

Examples:

```text
microscope profile symbolize out.usprof
microscope profile symbolize out.usprof -o symbolized.usprof --debuginfod
```

### microscope profile flame

Show the functions the fleet spends its CPU time in.

```text
microscope profile flame [OPTIONS]
```

**Source**

- `--project <PROJECT>`: Query this project, by name or numeric id. May be repeated.
- `--org <ORG>`: Query this organization, by name or numeric id.
- `--filter <DIMENSION=VALUE>`: Keep only profiles where DIMENSION is VALUE, as service.name=api. May be repeated.
- `--fresh`: Flush the agents' unsent profiles to the server first.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 7d. 1h by default.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.
- `--compare <MODE>`: Compare with other profiles: previous-period, previous-version, rest-of-group, or shift:DURATION, the same window that much earlier.

**Output**

- `--json`: Print the server's answer as JSON.
- `--visual <MODE>`: Render the fleet profile graphically (`inline` or `interactive`).
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active fleet profile `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` server schemas unchanged).
- `--select <KEY>`: Target a specific frame, series, machine, or dimension row for `--selection-json`.

**Options**

- `--tree`: Print the call tree instead of the most expensive functions.
- `--invert`: Nest each function's callers under it, rather than its callees.
- `--limit <N>`: Print at most N rows. Default: `30`.
- `--min-percent <PERCENT>`: Hide rows below this percentage of the total. Default: `0.5`.

Example:

```text
microscope profile flame --project checkout --since 15m --tree
```

### microscope profile over-time

Show CPU use over time, a series for each value of a dimension.

```text
microscope profile over-time [OPTIONS]
```

**Source**

- `--project <PROJECT>`: Query this project, by name or numeric id. May be repeated.
- `--org <ORG>`: Query this organization, by name or numeric id.
- `--filter <DIMENSION=VALUE>`: Keep only profiles where DIMENSION is VALUE, as service.name=api. May be repeated.
- `--fresh`: Flush the agents' unsent profiles to the server first.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 7d. 1h by default.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.
- `--compare <MODE>`: Compare with other profiles: previous-period, previous-version, rest-of-group, or shift:DURATION, the same window that much earlier.

**Output**

- `--json`: Print the server's answer as JSON.
- `--visual <MODE>`: Render the fleet profile graphically (`inline` or `interactive`).
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active fleet profile `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` server schemas unchanged).
- `--select <KEY>`: Target a specific frame, series, machine, or dimension row for `--selection-json`.

**Options**

- `--by <DIMENSION>`: The dimension to group by, such as process.name. Default: `service.name`.

Example:

```text
microscope profile over-time --by service.version --since 6h
```

### microscope profile by-machine

Show each machine's CPU use, the ones furthest from the median first.

```text
microscope profile by-machine [OPTIONS]
```

**Source**

- `--project <PROJECT>`: Query this project, by name or numeric id. May be repeated.
- `--org <ORG>`: Query this organization, by name or numeric id.
- `--filter <DIMENSION=VALUE>`: Keep only profiles where DIMENSION is VALUE, as service.name=api. May be repeated.
- `--fresh`: Flush the agents' unsent profiles to the server first.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 7d. 1h by default.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.
- `--compare <MODE>`: Compare with other profiles: previous-period, previous-version, rest-of-group, or shift:DURATION, the same window that much earlier.

**Output**

- `--json`: Print the server's answer as JSON.
- `--visual <MODE>`: Render the fleet profile graphically (`inline` or `interactive`).
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active fleet profile `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` server schemas unchanged).
- `--select <KEY>`: Target a specific frame, series, machine, or dimension row for `--selection-json`.

**Options**

- `--limit <N>`: Print at most N machines. Default: `30`.

Example:

```text
microscope profile by-machine --filter service.name=api
```

### microscope profile breakdown

Show total CPU use for each value of a dimension.

```text
microscope profile breakdown [OPTIONS]
```

**Source**

- `--project <PROJECT>`: Query this project, by name or numeric id. May be repeated.
- `--org <ORG>`: Query this organization, by name or numeric id.
- `--filter <DIMENSION=VALUE>`: Keep only profiles where DIMENSION is VALUE, as service.name=api. May be repeated.
- `--fresh`: Flush the agents' unsent profiles to the server first.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 7d. 1h by default.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.
- `--compare <MODE>`: Compare with other profiles: previous-period, previous-version, rest-of-group, or shift:DURATION, the same window that much earlier.

**Output**

- `--json`: Print the server's answer as JSON.
- `--visual <MODE>`: Render the fleet profile graphically (`inline` or `interactive`).
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active fleet profile `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` server schemas unchanged).
- `--select <KEY>`: Target a specific frame, series, machine, or dimension row for `--selection-json`.

**Options**

- `--by <DIMENSION>`: The dimension to break down by, such as service.name or process.name. Default: `service.name`.
- `--limit <N>`: Print at most N rows. Default: `30`.

Example:

```text
microscope profile breakdown --by process.name --json
```

### microscope profile dimensions

List the projects, machines, and dimensions there are to query.

```text
microscope profile dimensions [OPTIONS]
```

**Source**

- `--project <PROJECT>`: Query this project, by name or numeric id. May be repeated.
- `--org <ORG>`: Query this organization, by name or numeric id.
- `--filter <DIMENSION=VALUE>`: Keep only profiles where DIMENSION is VALUE, as service.name=api. May be repeated.
- `--fresh`: Flush the agents' unsent profiles to the server first.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 7d. 1h by default.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.
- `--compare <MODE>`: Compare with other profiles: previous-period, previous-version, rest-of-group, or shift:DURATION, the same window that much earlier.

**Output**

- `--json`: Print the server's answer as JSON.
- `--visual <MODE>`: Render the fleet profile graphically (`inline` or `interactive`).
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active fleet profile `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` server schemas unchanged).
- `--select <KEY>`: Target a specific frame, series, machine, or dimension row for `--selection-json`.

Example:

```text
microscope profile dimensions --project checkout
```

## microscope sql

Run a Microscope SQL query, or inspect the SQL schema.

```text
microscope sql [OPTIONS] [QUERY|-]
       microscope sql <COMMAND>
```

- [`schema`](#microscope-sql-schema): Print the SQL tables, columns, and functions.

**Arguments**

- `QUERY|-`: Microscope SQL query string, or `-` to read from stdin.

**Options**

- `-s`, `--service <SERVICE>`: Keep only this service's rows, before aggregation.
- `--environment <ENVIRONMENT>`: Keep only this environment's rows, before aggregation.

**Source**

- `--run <ID|DIR>`: Read this local run, by its id or its directory, instead of the latest `microscope run`.
- `--remote`: Query the Microscope server you are signed in to, instead of a local run.
- `--project <PROJECT>`: Query this project of the server, by name or numeric id. Implies --remote.
- `--org <ORG>`: Query this organization of the server, by name or numeric id. Implies --remote.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 1d12h. By default all of a local run, and 1h of the server.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.

**Output**

- `--format <FORMAT>`: Output format: `table` on a terminal and `ndjson` in a pipe by default.
  - `table`: Aligned columns (default on a TTY).
  - `ndjson`: Newline-delimited JSON with header line (default when piped).
  - `tsv`: Tab-separated values with column header row.
  - `json`: Single JSON document with `schema_version: 1` and `rows` array.
- `--json`: Print one JSON document, as `--format json`.
- `--fields <COLUMNS>`: More columns to print, separated by commas.
- `--explain`: Print the SQL the command runs and its plan, without running it.
- `--visual <MODE>`: Render the query graphically in a Kitty-capable terminal (`inline` or `interactive`). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active visualization `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific bucket, span, log row, or key for `--selection-json` or initial `--visual` focus.

Examples:

```text
microscope sql "SELECT service, count(*) AS n FROM logs GROUP BY service"
microscope sql --json "SELECT name, quantile(0.99, duration) AS p99 FROM spans GROUP BY name"
microscope sql --remote --project checkout --since 15m "SELECT count(*) FROM spans"
microscope sql - < query.sql
microscope sql --explain "SELECT ts, service, severity, body FROM logs LIMIT 10"
microscope sql schema
microscope sql schema logs
```

`microscope sql schema` lists the tables, columns, and functions. Reads the latest local `microscope run` unless --run, --remote, or --project says otherwise. Exits 3 when the query finds nothing.

### microscope sql schema

Print the SQL tables, columns, and functions.

```text
microscope sql schema [OPTIONS] [TABLE]
```

**Arguments**

- `TABLE`: Optional table name (`logs`, `spans`, `metrics`, `histograms`, `series`, `attributes`).

**Source**

- `--run <ID|DIR>`: Read this local run, by its id or its directory, instead of the latest `microscope run`.
- `--remote`: Query the Microscope server you are signed in to, instead of a local run.
- `--project <PROJECT>`: Query this project of the server, by name or numeric id. Implies --remote.
- `--org <ORG>`: Query this organization of the server, by name or numeric id. Implies --remote.

**Time**

- `--since <DURATION>`: Look back this far, such as 15m, 1h, or 1d12h. By default all of a local run, and 1h of the server.
- `--from <TIME>`: Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
- `--to <TIME>`: End of the window, as RFC 3339 or Unix nanoseconds. Now by default.

**Output**

- `--format <FORMAT>`: Output format: `table` on a terminal and `ndjson` in a pipe by default.
  - `table`: Aligned columns (default on a TTY).
  - `ndjson`: Newline-delimited JSON with header line (default when piped).
  - `tsv`: Tab-separated values with column header row.
  - `json`: Single JSON document with `schema_version: 1` and `rows` array.
- `--json`: Print one JSON document, as `--format json`.
- `--fields <COLUMNS>`: More columns to print, separated by commas.
- `--explain`: Print the SQL the command runs and its plan, without running it.
- `--visual <MODE>`: Render the query graphically in a Kitty-capable terminal (`inline` or `interactive`). Falls back to text on unsupported terminals, pipes, or `TERM=dumb`.
  - `inline`: Emit a crisp visual inline in terminal scrollback and exit.
  - `interactive`: Open an interactive alt-screen terminal viewer.
- `--selection-json`: Emit the active visualization `Selection` as typed JSON to stdout without requiring a TTY (leaves `--json` report schemas unchanged).
- `--select <KEY>`: Target a specific bucket, span, log row, or key for `--selection-json` or initial `--visual` focus.

Examples:

```text
microscope sql schema
microscope sql schema logs
microscope sql schema spans --json
```

## microscope auth

Sign in to a Microscope server, sign out, or show the account.

```text
microscope auth [OPTIONS] <COMMAND>
```

- [`login`](#microscope-auth-login): Sign in to a Microscope server and save the login.
- [`logout`](#microscope-auth-logout): Revoke the login's token and forget it.
- [`status`](#microscope-auth-status): Show the server and account you are signed in to. Makes no network request. Exits 1 when not signed in.

Examples:

```text
microscope auth login
microscope auth login --server https://microscope.example.com --no-browser
microscope auth status --json
microscope auth logout
```

Every command that talks to a server uses this login, or MICROSCOPE_SERVER and MICROSCOPE_TOKEN where they are set. MICROSCOPE_CA_FILE names extra PEM root certificates for the server.

### microscope auth login

Sign in to a Microscope server and save the login.

```text
microscope auth login [OPTIONS]
```

**Options**

- `--server <URL>`: The server to sign in to. `MICROSCOPE_SERVER`, or <https://microscope.dev>, by default.
- `--token <TOKEN>`: Sign in with this personal API token (msu_...) instead of in a browser. `MICROSCOPE_TOKEN` does the same and stays out of the shell's history.
- `--no-browser`: Print the link to approve the login at without opening a browser.

Example:

```text
microscope auth login --server https://microscope.example.com
```

### microscope auth logout

Revoke the login's token and forget it.

```text
microscope auth logout [OPTIONS]
```

Example:

```text
microscope auth logout
```

### microscope auth status

Show the server and account you are signed in to. Makes no network request. Exits 1 when not signed in.

```text
microscope auth status [OPTIONS]
```

**Options**

- `--json`: Print the status as JSON.

Example:

```text
microscope auth status --json
```

## microscope upload

Upload profiles or debug symbols to a Microscope server.

```text
microscope upload [OPTIONS] <PATH>...
```

**Arguments**

- `PATH`: Profiles (.usprof files or segment directories) and ELF files or directories of them.

**Options**

- `--project <PROJECT>`: The project to upload to, by name or numeric id.
- `--org <ORG>`: The project's organization, by name or numeric id, when projects of several organizations share the name.
- `--json`: Print what was uploaded as JSON.

**Profiles**

- `--name <NAME>`: The name a profile is shown under, rather than its file's.

**Debug symbols**

- `--service <SERVICE>`: The service the debug symbols belong to.
- `--git-commit <SHA>`: The commit the debug symbols were built from. The current repository's by default.
- `--no-git-commit`: Send no commit with the debug symbols.
- `--no-strip`: Send whole ELF files, rather than only their debug sections.
- `--force`: Replace debug symbols the server already has.

Examples:

```text
microscope upload out.usprof --project checkout
microscope upload out.usprof --name 'slow checkout' --json
microscope upload target/release/server --project checkout --service api
microscope upload build/ out.usprof --project checkout
```

A .usprof file, or a directory of --continuous segments, is sent as a profile and gets a link to share. An ELF file, or a directory of them, is sent as debug symbols. MICROSCOPE_SYMBOL_TOKEN holds a project upload token (msp_...) for symbols, as a build machine uses, in place of the login.

## microscope agent

Run the agent that registers this host with a Microscope server.

```text
microscope agent [OPTIONS] <COMMAND>
```

- [`run`](#microscope-agent-run): Enroll this host, then refresh until SIGTERM or SIGINT. SIGHUP rereads the config.
- [`status`](#microscope-agent-status): Print the server, agent id, key fingerprint, state, last refresh, and last error, from what the agent last wrote. Makes no network request. Exits 3 when no agent is running.

Examples:

```text
microscope agent run
microscope agent run --config ./agent.toml
microscope agent status --json
```

### microscope agent run

Enroll this host, then refresh until SIGTERM or SIGINT. SIGHUP rereads the config.

```text
microscope agent run [OPTIONS]
```

**Options**

- `--config <FILE>`: Read FILE instead of /etc/microscope/agent.toml. MICROSCOPE_* environment variables override it.
- `--cluster`: Run in cluster-agent mode: enroll with kind="cluster", watch cluster-wide Kubernetes events and nodes, and send /api/agent/v1/goodbye on SIGTERM.

### microscope agent status

Print the server, agent id, key fingerprint, state, last refresh, and last error, from what the agent last wrote. Makes no network request. Exits 3 when no agent is running.

```text
microscope agent status [OPTIONS]
```

**Options**

- `--config <FILE>`: Read FILE instead of /etc/microscope/agent.toml.
- `--json`: Print JSON.

## microscope visualizer

Scaffold, build, and watch WebAssembly visualizers.

```text
microscope visualizer [OPTIONS] <COMMAND>
```

- [`new`](#microscope-visualizer-new): Scaffold a new Rust WebAssembly visualizer.
- [`build`](#microscope-visualizer-build): Compile a visualizer to `.wasm` and verify it has zero imports.
- [`watch`](#microscope-visualizer-watch): Rebuild on save, print a `wasmi` draw summary, and live-reload a browser preview.

### microscope visualizer new

Scaffold a new Rust WebAssembly visualizer.

```text
microscope visualizer new [OPTIONS] <NAME>
```

**Arguments**

- `NAME`: Visualizer name, such as `pool` or `team/routes`.

**Options**

- `--dir <DIR>`: Directory to write the visualizer into (defaults to `.microscope/views`). Default: `.microscope/views`.
- `--sdk <SDK>`: Path to `sdk/rust-visualizer` for offline/in-repo Rust builds.

### microscope visualizer build

Compile a visualizer to `.wasm` and verify it has zero imports.

```text
microscope visualizer build [OPTIONS] [PATH]
```

**Arguments**

- `PATH`: Visualizer crate directory (with `Cargo.toml`) or a Rust source file inside it. Default: `.`.

**Options**

- `-o`, `--out <OUT>`: Destination `.wasm` path (defaults to `<name>.wasm` beside the source).
- `--check`: Rebuild and verify the output matches the existing `.wasm` file byte-for-byte.

### microscope visualizer watch

Rebuild on save, print a `wasmi` draw summary, and live-reload a browser preview.

```text
microscope visualizer watch [OPTIONS] [PATH]
```

**Arguments**

- `PATH`: Visualizer crate directory (with `Cargo.toml`) or a Rust source file inside it. Default: `.`.

**Options**

- `-o`, `--out <OUT>`: Destination `.wasm` path (defaults to `<name>.wasm` beside the source).
- `--name <NAME>`: Exported visualizer name to draw (defaults to the first exported name).
- `--input <INPUT>`: Optional JSON file providing the `input` object for preview draws.
- `--width <WIDTH>`: Preview width in pixels. Default: `640`.
- `--height <HEIGHT>`: Preview height in pixels. Default: `240`.
- `--port <PORT>`: Port for the live-reloading preview server (`0` chooses any open port). Default: `0`.
- `--once`: Build, validate, draw once under `wasmi`, print the summary, and exit.

## microscope config

Show, check, and create settings files, and trust projects.

```text
microscope config [OPTIONS] <COMMAND>
```

- [`path`](#microscope-config-path): Print the project root and the settings and state files a session in this directory reads, and which exist.
- [`show`](#microscope-config-show): Print every setting in effect and where it comes from.
- [`check`](#microscope-config-check): Check every settings file, failing at the first error, as for a project's CI.
- [`init`](#microscope-config-init): Write the user's settings file with every setting at its default, commented out. Refuses to overwrite one.
- [`trust`](#microscope-config-trust): Trust the project's startup commands, aliases, and launch configurations until they change.
- [`untrust`](#microscope-config-untrust): Forget that the project is trusted.
- [`trusted`](#microscope-config-trusted): List the trusted projects.

**Settings**

- `--config <FILE>`: Read FILE instead of the user's settings file.
- `--no-config`: Read no settings files, neither the user's nor the project's.
- `--set <KEY=VALUE>`: Set a setting for this run, over the settings files, as `--set disassembly.syntax=att`. May be repeated. `microscope config show` lists the settings in effect.

Examples:

```text
microscope config show
microscope config show --set disassembly.syntax=att
microscope config init
microscope config trust
```

### microscope config path

Print the project root and the settings and state files a session in this directory reads, and which exist.

```text
microscope config path [OPTIONS]
```

### microscope config show

Print every setting in effect and where it comes from.

```text
microscope config show [OPTIONS]
```

**Options**

- `--json`: Print the settings as JSON, each with its value and origin.

Example:

```text
microscope config show --json
```

### microscope config check

Check every settings file, failing at the first error, as for a project's CI.

```text
microscope config check [OPTIONS]
```

### microscope config init

Write the user's settings file with every setting at its default, commented out. Refuses to overwrite one.

```text
microscope config init [OPTIONS]
```

### microscope config trust

Trust the project's startup commands, aliases, and launch configurations until they change.

```text
microscope config trust [OPTIONS]
```

### microscope config untrust

Forget that the project is trusted.

```text
microscope config untrust [OPTIONS]
```

### microscope config trusted

List the trusted projects.

```text
microscope config trusted [OPTIONS]
```

## microscope help

Show a command's help, or every command and option as JSON.

```text
microscope help [OPTIONS] [COMMAND]...
```

**Arguments**

- `COMMAND`: The command to describe, as `record` or `auth login`; every command when none is given.

**Options**

- `--json`: Print the command, its options, and its subcommands as JSON.
- `--depth <N>`: Limit JSON nesting depth (for example `--depth 1` prints a compact command index without nested option trees). Requires `--json`.

Examples:

```text
microscope help record
microscope help auth login
microscope help --json --depth 1
microscope help --json
microscope help record --json
```
