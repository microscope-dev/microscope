# Profiling

Use `microscope record` to capture a `.usprof` profile from outside a program, and `microscope profile` to inspect or diff it.

## Recording

Profile a command from start to finish and print a summary when it exits:

```sh
microscope record --report -o app.usprof -- ./my-app --work 1000
```

Attach to a running process for 30 seconds without stopping it:

```sh
microscope record --attach 12345 --duration 30s -o prod.usprof
```

Pin the program to specific CPUs, repeat short commands, or record hardware counters:

```sh
microscope record --cpu 2 --repeat 5s -o cpu.usprof -- ./short-job
microscope record --event cycles,cache-misses,branch-misses -o hw.usprof -- ./my-app
```

Capture off-CPU wait time (`on`/`off`) or system calls (`sampled`, `counts`, `calls`, `full`) alongside CPU samples:

```sh
microscope record --off-cpu on -o waits.usprof -- ./my-server
microscope record --syscalls calls --syscall-filter read,write,futex -o sys.usprof -- ./my-server
```

For long-running services, keep a rolling ring window or continuous segments:

```sh
microscope record --attach my-server --window 60s -o latest.usprof
microscope record --attach my-server --continuous ./profiles
```

When recording on a host without debug info, defer symbolization and symbolize later on a machine that has the binaries:

```sh
microscope record --symbolize later -o raw.usprof -- ./my-app
microscope profile symbolize raw.usprof -o symbolized.usprof
```

## Inspecting profiles

Print top functions, a hierarchical call tree, or focus on one symbol:

```sh
microscope profile app.usprof
microscope profile app.usprof --tree --min-percent 1 --max-depth 6
microscope profile app.usprof --focus parse_request --tree
```

Show off-CPU waits or syscalls recorded in the file:

```sh
microscope profile waits.usprof --waits
microscope profile sys.usprof --syscalls
```

Disassemble a hot function with sample counts per instruction:

```sh
microscope profile app.usprof --disassemble hot_loop
```

## Comparing two profiles

Pass `--base` to see where time increased or decreased between two recordings:

```sh
microscope profile after.usprof --base before.usprof
microscope profile after.usprof --base before.usprof --tree
microscope profile after.usprof --base before.usprof --disassemble hot_loop
```

## Exporting and viewing

Export to gzipped `pprof` protobuf, emit JSON, or open the web UI:

```sh
microscope profile app.usprof --pprof app.pb.gz
microscope profile app.usprof --json
microscope web app.usprof
```

You can also open a profile directly in a Kitty-capable terminal with `--visual inline` or `--visual interactive` (see [Web UI & terminal visuals](/ui)).
