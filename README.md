# microscope

Microscope is an all-in-one observability tool for Linux `x86-64` and macOS Apple Silicon (`arm64`).

It combines interactive debugging, core-dump analysis, sampling profiling, syscall tracing, and logs/traces/metrics telemetry with SQL querying and custom WebAssembly visualizers in a single binary. You can use it from the terminal, the built-in web UI (`microscope web`), as a fleet agent (`microscope agent`), or from your editor over DAP (`microscope dap`).

## Goals

- A single tool to handle all your observability needs, from day-to-day metrics/logs/traces/profiles, to advanced performance analysis, to step debugging, and more.
- Safe and suitable for all systems from local dev all the way through to production
- First-class support for a variety of programming languages and runtimes
- O11y is inherently a problem of data visualization, so microscope provides easy-to-use data visualizations for common patterns, and it's easy to write custom visualizers for your own data types.

## Support

- **Platforms:**
  - **Linux `x86-64`:** Kernel 5.15+ with BTF is required for eBPF profiling and non-stopping syscall tracing; `ptrace` is available as an unprivileged fallback on local dev machines only (`ptrace` is not safe in production).
  - **macOS Apple Silicon (`arm64`):** macOS 26 and 27 (officially supported) and macOS 15 (best-effort). Uses native Mach debugging, Mach-O / `.dSYM` / `dyld_shared_cache` debug info, suspend-and-copy profiling, and stub-breakpoint syscall tracing (local development; see [docs/macos.md](docs/macos.md) for signing and entitlement details).
- **Interfaces:** CLI REPL, built-in web UI (`microscope web`), and Debug Adapter Protocol (`microscope dap`) for VS Code and Neovim.
- **Languages and runtimes:** C, C++, Rust (with Tokio), Go, Zig (0.17), Python (CPython), and JavaScript/TypeScript (Node.js/V8), plus DWARF support for Odin, Fortran, D, Nim, and Ada.

## Commands

- **Observe & debug:** `microscope run` (capture logs, metrics, traces, and profiles together), `microscope record` (CPU/off-CPU profiling and syscalls), `microscope debug` (interactive REPL, attach, core dumps), `microscope web` (local web UI), `microscope dap` (editor Debug Adapter Protocol server).
- **Query:** `microscope logs`, `microscope traces`, `microscope metrics`, `microscope profile`, and `microscope sql` (SQL queries over captured telemetry).
- **Visualizers & fleet:** `microscope visualizer` (scaffold, build, and watch custom Wasm visualizers), `microscope agent` (fleet telemetry and profiling agent), `microscope auth`, `microscope upload`, and `microscope config`.

## License

Licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

## Security

Please see [SECURITY.md](SECURITY.md)

## Getting Started

### Build from source

Development uses a pinned Nix shell (`./scripts/dev.sh`) and [`just`](https://github.com/casey/just). For instance:

```sh
./scripts/dev.sh
cargo build --release --bin microscope
```

This builds `./target/release/microscope`. On macOS, sign a plain `cargo build` binary with `./scripts/sign.sh --debugger ./target/release/microscope` for PID attach and Mach debugging, or build a standalone signed release binary (static DuckDB, embedded web UI, Apple system dylibs only):

```sh
just build-release-macos
```

On Linux, to build a static `musl` binary instead:

```sh
just build-static release
```

### Examples

#### Step debugging (ripgrep)

Build [ripgrep](https://github.com/BurntSushi/ripgrep) in debug mode (`cargo build`), then launch it under microscope:

```sh
microscope debug ./target/debug/rg -- -j1 "fn search" crates/core/main.rs
```

Set a breakpoint, run to it, inspect values, and step over lines:

```text
(microscope) break main.rs:141
breakpoint 1 set at search at crates/core/main.rs:141
(microscope) run
113:fn search(args: &HiArgs, mode: SearchMode) -> anyhow::Result<bool> {
166:fn search_parallel(args: &HiArgs, mode: SearchMode) -> anyhow::Result<bool> {
stopped at breakpoint 1 (hit 1) in search at crates/core/main.rs:141
    138 |                 continue;
    139 |             }
    140 |         };
●=> 141 |         matched = matched || search_result.has_match();
    142 |         if let Some(ref mut stats) = stats {
    143 |             *stats += search_result.stats().unwrap();
(microscope) print search_result
(SearchResult) search_result = {has_match = true, stats = None}
(microscope) print matched
(bool) matched = false
(microscope) next
stopped after source next in search at crates/core/main.rs:142
    139 |             }
    140 |         };
●   141 |         matched = matched || search_result.has_match();
 => 142 |         if let Some(ref mut stats) = stats {
    143 |             *stats += search_result.stats().unwrap();
    144 |         }
    145 |         if matched && args.quit_after_match() {
(microscope) print matched
(bool) matched = true
(microscope) continue
inferior exited with status 0
```

Step into calls and inspect the call stack:

```text
(microscope) break main.rs:132
breakpoint 1 set at search at crates/core/main.rs:132
(microscope) run
stopped at breakpoint 1 (hit 1) in search at crates/core/main.rs:132
    129 |     )?;
    130 |     for haystack in haystacks {
    131 |         searched = true;
●=> 132 |         let search_result = match searcher.search(&haystack) {
    133 |             Ok(search_result) => search_result,
(microscope) step
stopped after source step in search<grep_cli::wtr::StandardStream> at crates/core/search.rs:249
   246 |         &mut self,
   247 |         haystack: &crate::haystack::Haystack,
   248 |     ) -> io::Result<SearchResult> {
=> 249 |         let bin = if haystack.is_explicit() {
   250 |             self.config.binary_explicit.clone()
(microscope) bt
#0  0x0000555555667f53 in search<…> at crates/core/search.rs:249
#1  0x00005555556ed896 in search at crates/core/main.rs:132
#2  0x00005555556eb97b in run at crates/core/main.rs:89
#3  0x00005555556ebda1 in main at crates/core/main.rs:45
```

Run commands non-interactively with `--batch`:

```sh
microscope debug --batch -e 'break main.rs:141' -e run -e 'print search_result' -e continue \
    ./target/debug/rg -- -j1 "fn search" crates/core/main.rs
```

Attach to a running process or inspect a core dump:

```sh
microscope debug -p 1234           # attach by PID or process name
microscope debug --core core.1234 ./target/debug/rg
```

#### Profiling and syscalls

Record a CPU/off-CPU profile and inspect the call tree:

```sh
microscope record -o rg.usprof -- ./target/debug/rg "fn search" crates/
microscope profile rg.usprof --tree
```

Record syscalls:

```sh
microscope record --syscalls calls -o rg-syscalls.usprof -- ./target/debug/rg "fn search" crates/
```
