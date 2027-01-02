# Install & setup

Microscope supports Linux `x86_64` and macOS Apple Silicon (`arm64`).

## Homebrew

Install from the `microscope-dev` tap:

```sh
brew install microscope-dev/tap/microscope
```

Verify the install:

```sh
microscope --version
```

## Build from source

Building from source only requires [Nix](https://nixos.org/):

```sh
git clone https://github.com/microscope-dev/microscope.git
cd microscope

# activates the nix environment
./scripts/dev.sh

just build-release
```

This writes the binary to `./target/release/microscope` (and signs it automatically on macOS).

On Linux `x86_64`, you can also build a static binary using `musl` (note: this can result in a noticably slower experience for certain features):

```sh
just build-static release
```

## Platform permissions

### Linux (`x86_64`)

eBPF profiling and non-stopping syscall tracing require Linux 5.15+ with BTF enabled and `CAP_BPF` + `CAP_PERFMON` (or `root`). Without those capabilities, `microscope record` falls back to `perf_event_open` or `ptrace` for local development. Never use `ptrace` profiling in production.

To attach to non-child processes on systems with Yama enabled (`kernel.yama.ptrace_scope=1`), run with `CAP_SYS_PTRACE` or allow ptrace temporarily:

```sh
sudo sysctl -w kernel.yama.ptrace_scope=0
```

### macOS (`arm64`)

Supports macOS 26 and 27. Debugging and PID attach require Developer Mode:

```sh
sudo DevToolsSecurity -enable
```

The binary must also be signed with the debugger entitlement; both Homebrew and `just build-release` do this automatically. Profiling on macOS is intended for local development, and SIP-protected binaries cannot be attached to.
