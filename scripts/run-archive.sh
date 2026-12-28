#!/usr/bin/env bash
set -euo pipefail

# Runs the full microscope test suite (and BPF tests when the launcher is
# present or --require-bpf is passed) from a prebuilt cargo-nextest archive,
# allowing CI to compile once and fan out across a multi-kernel microVM matrix.

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

require_bpf=0
bpf_launcher="/run/wrappers/bin/microscope-bpf"
archive=""
extra_args=()

while (( $# > 0 )); do
    case "$1" in
        --require-bpf)
            require_bpf=1
            shift
            ;;
        --bpf-launcher)
            shift
            bpf_launcher="$1"
            shift
            ;;
        --)
            shift
            extra_args+=("$@")
            break
            ;;
        *)
            if [[ -z "$archive" ]]; then
                archive="$1"
            else
                extra_args+=("$1")
            fi
            shift
            ;;
    esac
done

if [[ -z "$archive" || ! -f "$archive" ]]; then
    echo "usage: scripts/run-archive.sh [--require-bpf] <nextest-archive.tar.zst> [-- nextest args...]" >&2
    exit 2
fi

if [[ -z "${MICROSCOPE_HERMETIC:-}" ]]; then
    args=("$archive")
    (( require_bpf )) && args=(--require-bpf "${args[@]}")
    args=(--bpf-launcher "$bpf_launcher" "${args[@]}")
    if (( ${#extra_args[@]} > 0 )); then
        args+=(-- "${extra_args[@]}")
    fi
    exec ./scripts/hermetic.sh bash --norc -euo pipefail "$0" "${args[@]}"
fi

ulimit -c 0
test_threads="$(nproc)"
if (( test_threads > 32 )); then test_threads=32; fi

profile_args=()
if [[ -n "${NEXTEST_PROFILE:-}" ]]; then
    profile_args=(--profile "$NEXTEST_PROFILE")
fi

export MIMALLOC_ALLOW_THP=0
export MICROSCOPE_CACHE_DIR="$repo/target/image-cache"
export MICROSCOPE_RING_LEASE_DIR="$repo/target/ring-lease"
export XDG_CONFIG_HOME="$repo/target/test-config"

# Extract outside /tmp: Debian node namespace tests mount a fresh tmpfs over /tmp,
# which hides any archive unpacked under $TMPDIR.
mkdir -p "$repo/target"
extract_dir="$(mktemp -d "$repo/target/nextest-archive.XXXXXX")"
trap 'rm -rf "$extract_dir"' EXIT

status=0

./scripts/nextest.sh \
    "${profile_args[@]}" \
    --archive-file "$archive" \
    --extract-to "$extract_dir" \
    --extract-overwrite \
    --workspace-remap "$repo" \
    --test-threads "$test_threads" \
    --status-level fail \
    --final-status-level slow \
    --failure-output immediate \
    "${extra_args[@]}" || status=$?

if (( ${#extra_args[@]} == 0 )); then
    CARGO_TARGET_DIR="$repo/target/sdk-probes" \
        cargo test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c || status=$?

    if [[ -x "$bpf_launcher" ]]; then
        MICROSCOPE_BPF_LAUNCHER="$bpf_launcher" \
            ./scripts/nextest.sh \
            "${profile_args[@]}" \
            --archive-file "$archive" \
            --extract-to "$extract_dir" \
            --extract-overwrite \
            --workspace-remap "$repo" \
            --run-ignored only \
            --status-level fail \
            --final-status-level slow \
            --failure-output immediate \
            -E '((binary(profiler) | binary(python) | binary(node)) & test(/(^|::)bpf::/)) | (binary(profiler) & test(/^profiler_kernel::/))' || status=$?
        "$bpf_launcher" \
            ./scripts/nextest.sh \
            "${profile_args[@]}" \
            --archive-file "$archive" \
            --extract-to "$extract_dir" \
            --extract-overwrite \
            --workspace-remap "$repo" \
            --run-ignored only \
            --status-level fail \
            --final-status-level slow \
            --failure-output immediate \
            -E 'package(microscope-agent) & test(=recorder::telemetry::lifecycle_bpf_tests::live_lifecycle_records_child_exec_and_exit_status)' || status=$?
    elif (( require_bpf )); then
        echo "error: BPF launcher $bpf_launcher is missing (required by --require-bpf)" >&2
        exit 1
    fi

    if [[ -S /run/systemd/journal/socket ]] && find /var/log/journal /run/log/journal -maxdepth 3 -name '*.journal' -readable -print -quit 2>/dev/null | grep -q .; then
        ./scripts/nextest.sh \
            "${profile_args[@]}" \
            --archive-file "$archive" \
            --extract-to "$extract_dir" \
            --extract-overwrite \
            --workspace-remap "$repo" \
            --run-ignored only \
            --status-level fail \
            --final-status-level slow \
            --failure-output immediate \
            -E 'package(microscope-telemetry) & test(=journald::tests::live_journal_marker_is_read_once_across_cursor_reload)' || status=$?
    fi
fi

exit "$status"
