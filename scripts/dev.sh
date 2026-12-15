#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
shell_attr="${MICROSCOPE_SHELL:-default}"

keep=(
    HOME USER LOGNAME TERM COLORTERM NO_COLOR CLICOLOR CLICOLOR_FORCE

    XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS
    CARGO_HOME CARGO_TARGET_DIR RUST_BACKTRACE RUST_LOG

    MICROSCOPE_CACHE_DIR MICROSCOPE_CONFIG MICROSCOPE_FIXTURE_JOBS MICROSCOPE_FLIGHT_RECORDING
    MICROSCOPE_JOBS MICROSCOPE_MEMORY_MAX MICROSCOPE_UPDATE_SYSCALLS
    MICROSCOPE_UPDATE_V8 MICROSCOPE_UPDATE_CLI_REFERENCE
    MICROSCOPE_CA_FILE
    MICROSCOPE_RECORD_PROCESS MICROSCOPE_RECORD_SERVICE MICROSCOPE_RECORD_PROJECT
    MICROSCOPE_SERVICES_BINARY DATABASE_URL
    STORAGE_BUCKET STORAGE_ENDPOINT STORAGE_ACCESS_KEY STORAGE_SECRET_KEY STORAGE_PREFIX

    MICROSCOPE_SWARM_STEPS MICROSCOPE_SWARM_SEED
    MICROSCOPE_RING_LEASE_DIR MICROSCOPE_BPF_FAULTS MICROSCOPE_SHELL
    MICROSCOPE_E2E_SKIP_SERVICES MICROSCOPE_E2E_SOAK PLAYWRIGHT_FIREFOX

    NEXTEST_PROFILE

    CACHIX_AUTH_TOKEN

    PROPTEST_CASES PROPTEST_MAX_SHRINK_ITERS PROPTEST_MAX_SHRINK_TIME
    PROPTEST_RNG_SEED PROPTEST_TIMEOUT PROPTEST_VERBOSE

    MICROSCOPE_HERMETIC
)

# Parse optional `--command ...`; anything else falls back to `nix develop`.
use_cache=1
cmd=()
if (( $# == 0 )); then
    cmd=(bash)
elif [[ "$1" == "--command" ]]; then
    shift
    if (( $# == 0 )); then
        cmd=(bash)
    else
        cmd=("$@")
    fi
else
    use_cache=0
fi

if (( use_cache == 0 )); then
    export MICROSCOPE_HERMETIC=1
    arguments=()
    for name in "${keep[@]}"; do
        arguments+=(--keep "$name")
    done
    exec nix --extra-experimental-features 'nix-command flakes' develop --no-update-lock-file --ignore-env \
        "${arguments[@]}" "$repo#$shell_attr" "$@"
fi

hash_inputs=(
    "$repo/flake.nix"
    "$repo/flake.lock"
)
if [[ "$shell_attr" == "default" || "$shell_attr" == "full" || "$shell_attr" == "profile" ]]; then
    hash_inputs+=(
        "$repo/tests/fixtures/rust/tokio/Cargo.lock"
        "$repo/tests/fixtures/rust/tokio/tokio-1.51/Cargo.lock"
        "$repo/tests/fixtures/rust/tokio/tokio-1.53/Cargo.lock"
        "$repo/bench/corpus/main.cpp"
        "$repo/bench/corpus/main.rs"
        "$repo/bench/corpus/main.go"
        "$repo/bench/corpus/main.zig"
        "$repo/tests/fixtures/odin/values.odin"
        "$repo/tests/fixtures/odin/containers.odin"
        "$repo/tests/fixtures/fortran/values.f90"
        "$repo/tests/fixtures/d/values.d"
        "$repo/tests/fixtures/d/containers.d"
        "$repo/tests/fixtures/nim/values.nim"
        "$repo/tests/fixtures/ada/values.adb"
    )
fi

env_hash="$(
    {
        printf '%s\n' "$shell_attr"
        sha256sum "${hash_inputs[@]}"
    } | sha256sum | cut -d' ' -f1 | cut -c1-16
)"

cache_dir="$repo/target/nix-env"
mkdir -p "$cache_dir"
env_file="$cache_dir/${shell_attr}-${env_hash}.env"
profile="$cache_dir/${shell_attr}-${env_hash}.profile"

if [[ ! -s "$env_file" ]]; then
    (
        flock 9
        if [[ ! -s "$env_file" ]]; then
            tmp="${env_file}.tmp.$$"
            nix --extra-experimental-features 'nix-command flakes' print-dev-env \
                --no-update-lock-file --profile "$profile" "$repo#$shell_attr" > "$tmp"
            mv "$tmp" "$env_file"
            # Prune stale cached envs for this shell attribute.
            for old in "$cache_dir/${shell_attr}-"*.env "$cache_dir/${shell_attr}-"*.profile*; do
                [[ -e "$old" || -L "$old" ]] || continue
                case "$old" in
                    "$env_file"|"$profile"|"$profile"-*) ;;
                    *) rm -f "$old" ;;
                esac
            done
        fi
    ) 9>"$cache_dir/.lock"
fi

# Build a clean hermetic environment containing only the allowlisted variables,
# then source the cached Nix dev-env script and exec the target command.
env_args=(-i "MICROSCOPE_HERMETIC=1")
for name in "${keep[@]}"; do
    if [[ -n "${!name+x}" ]]; then
        env_args+=("$name=${!name}")
    fi
done

exec env "${env_args[@]}" bash --norc -c '
    env_file="$1"
    shift
    # Nix print-dev-env saves/restores vars and runs shellHook with bash defaults.
    set +euo pipefail
    source "$env_file"
    exec "$@"
' _ "$env_file" "${cmd[@]}"
