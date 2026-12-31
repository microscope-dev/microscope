# Troubleshooting

Use this guide to separate **packaging/linkage issues** from **kernel sampling facility limits** and **permission errors** on Linux without guessing.

## 1. Missing loader or shared library (`ENOENT` / `cannot open shared object`)

**Symptoms:**
- Executing `microscope` prints `No such file or directory` even though the file exists and is `+x` (missing ELF `INTERP` loader, such as `/nix/store/.../ld-linux-x86-64.so.2`).
- Executing `microscope` prints `error while loading shared libraries: libduckdb.so` or `libc.so.6: version GLIBC_... not found`.

**How to verify:**

```sh
readelf -lW ./microscope | grep INTERP
readelf -dW ./microscope | grep NEEDED
```

**Fix:** Do not copy a dynamically linked glibc/Nix dev binary (`target/release/microscope`) into an isolated VM. Use the **static-PIE `x86_64-unknown-linux-musl`** binary from `just build-static release` / `scripts/package-linux.sh`, which has zero `INTERP` and zero `NEEDED` entries. See [Offline Linux installation](/offline-linux).

## 2. Unavailable sampling facilities (`ENOSYS`, `ENODEV`, `EOPNOTSUPP`)

**Symptoms:**
- `microscope --version` works, but `microscope record` fails with `ENOSYS`, `ENODEV`, or `EOPNOTSUPP`.
- Hardware counters (`cycles`, `instructions`) are unavailable in a virtual machine without a vPMU.

**Fix:**
- Inside containers whose seccomp profile blocks `perf_event_open` (`ENOSYS`), allow `perf_event_open` in the container security profile.
- Inside VMs without virtualized hardware PMU counters, record with the software timer instead:

```sh
microscope record --event cpu-clock --no-kernel-stacks -o out.usprof -- ./workload
```

## 3. Insufficient permissions (`EACCES`, `EPERM`)

**Symptoms:**
- `microscope --version` works, `perf_event_open` exists, but recording fails with `EACCES`/`EPERM`, or kernel stacks / eBPF syscall tracing are disabled.

**How to verify:**

```sh
cat /proc/sys/kernel/perf_event_paranoid
grep CapEff /proc/self/status
```

**Fix:**
- For user-space CPU profiling: lower `kernel.perf_event_paranoid` to `1` (or `0`) or grant `CAP_PERFMON`:
  ```sh
  sudo sysctl -w kernel.perf_event_paranoid=1
  ```
- For `--kernel-stacks` and eBPF syscall tracing: grant both `CAP_BPF` and `CAP_PERFMON` (or `CAP_SYS_ADMIN`).
- For user-space profiling without kernel capabilities, pass `--no-kernel-stacks --syscalls off`.

## 4. Automated diagnostic script

Run `scripts/smoke-offline-linux.sh /path/to/microscope` to classify all three failure modes automatically (exit code `10` = missing loader/library, `11` = sampling unavailable, `12` = insufficient permissions).
