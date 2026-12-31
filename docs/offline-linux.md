# Offline & isolated Linux installation

Microscope ships a **static-PIE `x86_64-unknown-linux-musl`** binary with zero host libc, dynamic loader, or shared library dependencies. Use this artifact when deploying into minimal containers, air-gapped hosts, or disposable Linux VMs (including NixOS guests).

## Building or obtaining the relocatable archive

Build and verify the static-PIE binary and relocatable archive from the Nix dev shell:

```sh
just build-static release
./scripts/package-linux.sh
```

This produces three files under `dist/`:

- `microscope-<version>-x86_64-unknown-linux-musl.tar.gz` — contains `microscope`, `MANIFEST.json`, `SHA256SUMS`, and `smoke-offline-linux.sh`
- `microscope-<version>-x86_64-unknown-linux-musl.tar.gz.sha256` — archive SHA-256 checksum
- `microscope-<version>-x86_64-unknown-linux-musl.manifest.json` — supported architecture, version, build ID, checksum, and runtime requirements

Verify the archive before extracting on an offline machine:

```sh
sha256sum -c microscope-0.1.0-x86_64-unknown-linux-musl.tar.gz.sha256
tar -xzf microscope-0.1.0-x86_64-unknown-linux-musl.tar.gz
cd microscope-0.1.0-x86_64-unknown-linux-musl
sha256sum -c SHA256SUMS
```

## Runtime requirements: local profiling vs. remote telemetry

| Capability | Shared libraries / loader | Kernel / OS requirements | Network / TLS |
| --- | --- | --- | --- |
| **Local profiling & debugging** (`record`, `profile`, `bench`, `debug`, `help`) | None (static-PIE musl) | Linux `x86_64` with `perf_event_open`; `kernel.perf_event_paranoid <= 1` or `CAP_PERFMON`; optional `CAP_BPF` + `CAP_PERFMON` for `--kernel-stacks` and eBPF syscalls | None (works 100% offline with `--no-config --no-cache`) |
| **Remote telemetry & cloud** (`upload`, `auth`, `agent`) | None (static-PIE musl with bundled Rust TLS) | Standard Linux user-space sockets | Outbound HTTPS + system CA bundle (or `SSL_CERT_FILE`) |

## Offline smoke test

Run the bundled smoke test inside a fresh VM to verify linkage, CLI discovery, recording, and offline replay:

```sh
./smoke-offline-linux.sh ./microscope
```

Or run the checks directly:

```sh
microscope --version
microscope help --json --depth 1
microscope record --no-config --no-cache --event cpu-clock --no-kernel-stacks --syscalls off -o smoke.usprof -- ./workload
microscope profile --no-config --no-cache smoke.usprof --json
```

See [Troubleshooting](/reference/troubleshooting) to distinguish missing loaders/libraries from unavailable sampling facilities or insufficient permissions.
