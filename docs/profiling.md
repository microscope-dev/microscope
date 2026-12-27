# Profiling

`microscope record` samples a program from outside it and writes a `.usprof` capture. `microscope profile` analyzes recordings in the terminal, and `microscope web` opens flame graphs and timelines in the browser.

## Recording

Launch a program or attach to a running process by PID or name:

```sh
microscope record -o out.usprof --report -- ./program arg1
microscope record --attach 1234 --duration 30s
microscope record --repeat 5 -o merged.usprof -- ./benchmark
```

Choose a preset with `--preset`:

| Preset | Rate | Stack copy | Off-CPU | Syscalls | Budget |
| --- | --- | --- | --- | --- | --- |
| `prod` | 49 Hz | auto | off | counts | 1% CPU |
| `dev` (default) | 999 Hz | deep | on | counts | none |
| `max` | 9999 Hz | deep | on | full | none |

Override individual settings with `--rate`, `--off-cpu on|off`, `--kernel-stacks`, `--event`, `--period`, `--snapshots`, `--function`, or `--set record.stack-bytes=32768`.

### Events and kernel stacks

Sample CPU time, hardware PMU events, page faults, or top-down pipeline slots (Linux):

```sh
microscope record --event cpu-clock -- ./program
microscope record --event cycles,instructions,branch-misses -- ./program
microscope record --event page-faults -- ./program
microscope record --kernel-stacks -- ./program
```

`--kernel-stacks` requires `CAP_BPF` and `CAP_PERFMON` (or `CAP_SYS_ADMIN`) on Linux.

### System calls

Control syscall capture with `--syscalls off|sampled|counts|calls|full` and filter with `--syscall-filter`:

```sh
microscope record --syscalls calls --syscall-filter 'trace=%net,openat status=failed' -- ./program
microscope record --syscalls calls --print-syscalls -- ./program
```

On Linux, kernel syscall tracing uses eBPF (`CAP_BPF` + `CAP_PERFMON`); without those capabilities, `--syscalls sampled` samples blocking syscalls via `/proc` without stopping the target, or `--allow-stopping` uses `ptrace` (disallowed under `--preset prod`). On macOS, see [macOS](/macos).

### Flight-recorder windows and continuous segments

Keep a rolling ring window or write time-sliced segments to a directory:

```sh
microscope record --window 30s --save-on-slow 100ms -o slow.usprof -- ./server
microscope record --preset prod --continuous profiles/ --attach server
```

Send `SIGUSR2` to `microscope record` to flush the current window or rotate a segment early.

### Deferred symbolization

When production hosts lack debug info, record build IDs and addresses with `--symbolize later` and symbolize elsewhere:

```sh
microscope record --symbolize later -o raw.usprof -- ./server
microscope profile symbolize raw.usprof -o symbolized.usprof --debug-dir /srv/debug --debuginfod
```

## Analyzing and comparing profiles

Summarize a `.usprof` file, a `--continuous` directory, or the latest `microscope run`:

```sh
microscope profile out.usprof
microscope profile out.usprof --tree --focus parse_request
microscope profile out.usprof --stacks native --lines
microscope profile out.usprof --waits
microscope profile out.usprof --syscalls --summary
microscope profile out.usprof --disassemble hot_loop
```

Stack shaping flags compose in order: `--stacks code|tasks|native`, `--fold-inlines`, `--invert`, `--merge SYMBOL`, `--drop SYMBOL`, `--collapse SYMBOL`, and `--collapse-recursion`.

Compare two recordings with `--base`, or export to `pprof`:

```sh
microscope profile --base before.usprof after.usprof
microscope profile out.usprof --pprof out.pb.gz
microscope web before.usprof after.usprof
```
