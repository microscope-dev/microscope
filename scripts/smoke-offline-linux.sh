#!/usr/bin/env bash
set -euo pipefail

# Offline Linux smoke test & environment diagnostic for a standalone `microscope` binary.
# Distinguishes:
#   1. Missing dynamic loader / shared library (use static-PIE musl release artifact)
#   2. Unavailable sampling facilities (VM without vPMU / perf_event_open blocked by seccomp)
#   3. Insufficient sampling permissions (perf_event_paranoid / CAP_PERFMON / CAP_BPF)

binary="${1:-./microscope}"

if [[ ! -e "$binary" ]]; then
    echo "FAIL [binary-missing]: $binary does not exist" >&2
    exit 1
fi
if [[ ! -x "$binary" ]]; then
    echo "FAIL [not-executable]: $binary is not executable (run chmod +x $binary)" >&2
    exit 1
fi

echo "==> Checking ELF linkage of $binary"
if command -v readelf >/dev/null 2>&1; then
    if readelf -lW "$binary" 2>/dev/null | grep -q 'INTERP'; then
        interp="$(readelf -lW "$binary" | sed -n 's/.*Requesting program interpreter: \(.*\)\]/\1/p' | head -n 1)"
        if [[ -n "$interp" && ! -e "$interp" ]]; then
            echo "FAIL [missing-loader]: binary requires dynamic loader '$interp' which is absent in this environment." >&2
            echo "REMEDY: deploy the static-PIE x86_64-unknown-linux-musl artifact (no host loader or glibc needed)." >&2
            exit 10
        fi
        echo "WARN [dynamic-binary]: binary uses dynamic loader '$interp'; prefer the static-PIE musl build for isolated VMs." >&2
    else
        echo "OK: static-PIE executable (no dynamic loader or shared library dependencies)"
    fi
fi

echo "==> Checking --version and compact help discovery"
set +e
ver_out="$("$binary" --version 2>&1)"
ver_rc=$?
set -e
if (( ver_rc != 0 )); then
    if printf '%s' "$ver_out" | grep -qiE 'error while loading shared libraries|No such file or directory|cannot open shared object'; then
        echo "FAIL [missing-library-or-loader]: $ver_out" >&2
        echo "REMEDY: use the static-PIE x86_64-unknown-linux-musl build instead of a glibc/Nix-linked binary." >&2
        exit 10
    fi
    echo "FAIL [exec-failed]: $ver_out" >&2
    exit "$ver_rc"
fi
echo "OK: $ver_out"

help_json="$("$binary" help --json --depth 1)"
printf '%s' "$help_json" | grep -q '"schema_version"' || {
    echo "FAIL [help-json]: compact help output missing schema_version" >&2
    exit 1
}
echo "OK: help --json --depth 1 ($(printf '%s' "$help_json" | wc -c) bytes)"

echo "==> Checking kernel sampling permissions"
if [[ -r /proc/sys/kernel/perf_event_paranoid ]]; then
    paranoid="$(cat /proc/sys/kernel/perf_event_paranoid)"
    echo "info: kernel.perf_event_paranoid=$paranoid"
fi

work_dir="$(mktemp -d "${TMPDIR:-/tmp}/microscope-smoke.XXXXXX")"
trap 'rm -rf "$work_dir"' EXIT
profile_out="$work_dir/smoke.usprof"

echo "==> Recording short offline CPU profile"
set +e
rec_err="$("$binary" record --no-config --no-cache --event cpu-clock --no-kernel-stacks --syscalls off -o "$profile_out" -- sh -c 'i=0; while [ $i -lt 50000 ]; do i=$((i+1)); done' 2>&1)"
rec_rc=$?
set -e

if (( rec_rc != 0 )); then
    if printf '%s' "$rec_err" | grep -qiE 'perf_event_paranoid|permission denied|EACCES|EPERM|CAP_PERFMON'; then
        echo "FAIL [insufficient-permissions]: $rec_err" >&2
        echo "REMEDY: grant CAP_PERFMON (and CAP_BPF for kernel stacks) or set sysctl -w kernel.perf_event_paranoid=1." >&2
        exit 12
    fi
    if printf '%s' "$rec_err" | grep -qiE 'ENOSYS|ENODEV|EOPNOTSUPP|not supported|no such device'; then
        echo "FAIL [sampling-unavailable]: $rec_err" >&2
        echo "REMEDY: the kernel or container seccomp policy blocks perf_event_open; allow perf_event_open or run in a VM with perf enabled." >&2
        exit 11
    fi
    echo "FAIL [record-failed]: $rec_err" >&2
    exit "$rec_rc"
fi

echo "==> Reading profile back offline (--json)"
prof_json="$("$binary" profile --no-config --no-cache "$profile_out" --json)"
printf '%s' "$prof_json" | grep -q '"recorder_build_id"' || {
    echo "FAIL [profile-json]: profile JSON missing recorder_build_id" >&2
    exit 1
}
echo "OK: offline record + profile replay succeeded"
