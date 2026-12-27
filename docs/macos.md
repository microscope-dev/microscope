# macOS (Apple Silicon)

Microscope supports Apple Silicon (`aarch64-apple-darwin`) on **macOS 26 and 27** (officially supported) and **macOS 15** (best-effort with a startup warning). macOS 14 and earlier are rejected at startup.

## Building and signing locally

Inside the repository's pinned Nix shell (`just dev`), build a stripped, ad-hoc signed release binary with static DuckDB and Apple-system-only dylib linkage:

```sh
just build-release-macos
```

`just build-release-macos` runs four steps:
1. Builds and embeds the web UI (`build/web`) and `libmicroscope_preload.dylib`.
2. Links DuckDB statically (`DUCKDB_STATIC=1`) so the binary has no `/nix/store`, `/opt/homebrew`, or `/usr/local` dynamic dependencies.
3. Strips the binary (`llvm-strip -x`) and signs it with `com.apple.security.cs.debugger`, `com.apple.security.cs.allow-dyld-environment-variables`, and hardened runtime (`./scripts/sign.sh --debugger --hardened`).
4. Audits `llvm-objdump --macho --dylibs-used` to guarantee only `/usr/lib/*` and `/System/Library/Frameworks/*` are linked.

To build a release tarball and `.pkg` installer:

```sh
./scripts/package-macos.sh --unsigned   # local dry-run without Apple Developer credentials
```

For official Developer ID signing and notarization, set `APPLE_DEVELOPER_ID_APP`, `APPLE_DEVELOPER_ID_INSTALLER`, and `APPLE_NOTARY_PROFILE` (a keychain profile stored via `/usr/bin/xcrun notarytool store-credentials`), then run `just build-release-macos && ./scripts/package-macos.sh`.

## Entitlements and process access

Microscope checks its own `com.apple.security.cs.debugger` entitlement at startup via `csops(CS_OPS_ENTITLEMENTS_BLOB)` on live commands (`debug`, `record`, `dap`, `web`, `run`). If you run an unsigned binary (such as a raw `cargo run` build), Microscope prints the exact `./scripts/sign.sh --debugger` / `/usr/bin/codesign` remediation command.

- **Launching a target (`microscope debug ./app`, `microscope record -- ./app`):** Microscope stages its embedded `libmicroscope_preload.dylib` via `DYLD_INSERT_LIBRARIES` so plain, non-hardened binaries hand off their Mach task port directly with zero prompts and without `sudo`. Pass `--no-preload` to opt out.
- **Attaching by PID (`microscope debug -p <PID>`):** Uses `task_for_pid`. Works without prompts for targets signed with `com.apple.security.get-task-allow` (for example, local debug builds signed with `./scripts/sign.sh --get-task-allow`), or with `sudo` / desktop authorization. System Integrity Protection (SIP) refuses attachment to Apple platform binaries and hardened binaries without `get-task-allow`.

## Debugging, profiling, and syscall tracing

| Feature | macOS arm64 behavior |
| --- | --- |
| Interactive debugging (`debug`, `dap`, `web`) | 4-byte `brk #0` traps, hardware single-step (`MDSCR_EL1.SS`) with `ldxr`/`stxr` atomic step-over, 6 hardware breakpoints & 4 watchpoints per thread, signals via `PT_ATTACHEXC` + `PT_THUPDATE`, multi-process `posix_spawn`/`fork`/`exec` following. |
| Language runtimes | C, C++, Rust (panics + Tokio async tasks), Zig, Go (goroutines + panics + `.gopclntab`), Python 3.12–3.15 including free-threaded 3.14t/3.15t (live breakpoints + userspace profiler stack walks), and Node.js 24 / V8 (live CDP breakpoints, locals, mixed stacks, async timer handles, and userspace V8 profiler walks). |
| Sampling profiler (`record`) | 100% `ptrace`-free `task_suspend2`/`task_resume2` suspend-and-copy clock sampler (default `--syscalls off`). Safe under `--preset prod` (99 Hz) and `SIGKILL`-safe for the target. |
| Syscall tracing (`record --syscalls calls\|full`) | Opt-in Mach `brk #0` stub tracing across `libsystem_kernel.dylib` (`@bsd`, 452 BSD syscalls; `@mach`, 64 Mach traps) and `/usr/lib/dyld`. Supports `--syscall-filter @bsd`, `--syscall-filter @mach`, and concurrent CPU sampling. Rejected under `--preset prod`. |
| Core dumps (`debug --core`) | Reads Mach-O `MH_CORE` (`LC_SEGMENT_64` + `LC_THREAD`) and ELF core dumps cross-platform. |
| Debug symbols (`upload`) | Discovers `.dSYM` bundles and embedded Mach-O DWARF; prompts for `split-debuginfo = "packed"` or `dsymutil` on unpacked `N_OSO` debug maps. |
| Fleet agent (`microscope agent`) | Linux-only (requires eBPF and `/proc`). |

## Clean detach vs. `SIGKILL`

- During CPU profiling (`microscope record` without `--syscalls`), Microscope uses only `task_suspend2` / `task_resume2` without `PT_ATTACHEXC`—even an uncatchable `SIGKILL` leaves the target running.
- During interactive debugging (`debug`, `dap`, `web`) and syscall tracing (`record --syscalls`), XNU attaches via `PT_ATTACHEXC`. Clean detach (`quit`, `SIGINT`, `SIGTERM`, `SIGHUP`, or panic recovery) restores all original instructions and exception ports and leaves the target alive. Per XNU kernel semantics, sending an uncatchable `SIGKILL` (`kill -9`) to Microscope while `PT_ATTACHEXC` is active terminates the traced target.
