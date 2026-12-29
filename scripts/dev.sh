#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
shell_attr="${MICROSCOPE_SHELL:-default}"

# Share nix-env and default CARGO_HOME with the main checkout when running in a
# linked git worktree so worktrees reuse the cached dev-env and crate registry
# path (preventing Cargo fingerprint invalidation when sharing CARGO_TARGET_DIR).
cache_repo="$repo"
if [[ -f "$repo/.git" ]] && command -v git >/dev/null 2>&1; then
    git_dir="$(unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR; git -C "$repo" rev-parse --git-dir 2>/dev/null || true)"
    git_common_dir="$(unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR; git -C "$repo" rev-parse --git-common-dir 2>/dev/null || true)"
    if [[ -n "$git_dir" && -n "$git_common_dir" ]]; then
        [[ "$git_dir" == /* ]] || git_dir="$repo/$git_dir"
        [[ "$git_common_dir" == /* ]] || git_common_dir="$repo/$git_common_dir"
        git_dir="$(cd -- "$git_dir" 2>/dev/null && pwd -P || true)"
        git_common_dir="$(cd -- "$git_common_dir" 2>/dev/null && pwd -P || true)"
        if [[ -n "$git_dir" && -n "$git_common_dir" && "$git_dir" != "$git_common_dir" && "$git_common_dir" == */.git ]]; then
            main_repo="${git_common_dir%/.git}"
            if [[ -d "$main_repo" && ( -w "$main_repo/target/nix-env" || -w "$main_repo/target" || -w "$main_repo" ) ]]; then
                cache_repo="$main_repo"
            fi
        fi
    fi
fi
cache_dir="$cache_repo/target/nix-env"

keep=(
    HOME USER LOGNAME TERM COLORTERM NO_COLOR CLICOLOR CLICOLOR_FORCE

    XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS
    CARGO_HOME CARGO_TARGET_DIR RUST_BACKTRACE RUST_LOG

    MICROSCOPE_CACHE_DIR MICROSCOPE_CONFIG MICROSCOPE_FIXTURE_JOBS MICROSCOPE_FLIGHT_RECORDING
    MICROSCOPE_JOBS MICROSCOPE_MEMORY_MAX MICROSCOPE_UPDATE_SYSCALLS
    MICROSCOPE_UPDATE_V8 MICROSCOPE_UPDATE_CLI_REFERENCE
    MICROSCOPE_CA_FILE
    MICROSCOPE_RECORD_PROCESS MICROSCOPE_RECORD_SERVICE MICROSCOPE_RECORD_PROJECT
    MICROSCOPE_RECORD_POST_MS MICROSCOPE_DEV_AGENT_CONFIG
    MICROSCOPE_SERVICES_BINARY DATABASE_URL
    STORAGE_BUCKET STORAGE_ENDPOINT STORAGE_ACCESS_KEY STORAGE_SECRET_KEY STORAGE_PREFIX

    MICROSCOPE_SWARM_STEPS MICROSCOPE_SWARM_SEED
    MICROSCOPE_RING_LEASE_DIR MICROSCOPE_BPF_FAULTS MICROSCOPE_SHELL
    MICROSCOPE_E2E_SKIP_SERVICES MICROSCOPE_E2E_SOAK MICROSCOPE_SESSION_URL
    SOAK_MINUTES

    APPLE_DEVELOPER_ID_APP APPLE_DEVELOPER_ID_INSTALLER APPLE_NOTARY_PROFILE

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

# Isolate CARGO_HOME so host ~/.cargo/bin (which cargo searches before PATH) and
# ~/.cargo/config.toml cannot override Nix-pinned tools, while still sharing the
# host crate download cache when writable and outside this repo checkout.
if [[ -z "${CARGO_HOME:-}" ]]; then
    export CARGO_HOME="$cache_dir/cargo-home"
    mkdir -p "$CARGO_HOME"
    repo_real="$(cd -- "$repo" 2>/dev/null && pwd -P || printf '%s' "$repo")"
    home_real=""
    if [[ -n "${HOME:-}" ]]; then
        home_real="$(cd -- "$HOME" 2>/dev/null && pwd -P || printf '%s' "$HOME")"
    fi
    if [[ -n "$home_real" && "$home_real" != "$repo_real" && "$home_real" != "$repo_real/"* ]] \
        && mkdir -p "$HOME/.cargo/registry" "$HOME/.cargo/git" 2>/dev/null \
        && touch "$HOME/.cargo/registry/.probe.$$" 2>/dev/null; then
        rm -f "$HOME/.cargo/registry/.probe.$$"
        for sub in registry git; do
            if [[ ! -e "$CARGO_HOME/$sub" && ! -L "$CARGO_HOME/$sub" ]]; then
                ln -s "$HOME/.cargo/$sub" "$CARGO_HOME/$sub" 2>/dev/null || [[ -L "$CARGO_HOME/$sub" ]]
            fi
        done
    else
        for sub in registry git; do
            if [[ -L "$CARGO_HOME/$sub" ]]; then
                rm -f "$CARGO_HOME/$sub"
            fi
        done
    fi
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
    "$repo/nix/debian-python-debs.nix"
    "$repo/nix/debian-node-debs.nix"
)
if [[ "$shell_attr" == "default" || "$shell_attr" == "full" || "$shell_attr" == "profile" || "$shell_attr" == "rust-matrix" ]]; then
    hash_inputs+=(
        "$repo/tests/fixtures/rust/tokio/Cargo.lock"
        "$repo/tests/fixtures/rust/tokio/tokio-1.38/Cargo.lock"
        "$repo/tests/fixtures/rust/tokio/tokio-1.51/Cargo.lock"
        "$repo/tests/fixtures/rust/tokio/tokio-1.53/Cargo.lock"
        "$repo/tests/fixtures/rust/tokio/tokio-1.55/Cargo.lock"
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

hash_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

env_hash="$(
    {
        printf '%s\n' "$shell_attr"
        hash_sha256 "${hash_inputs[@]}"
    } | hash_sha256 | cut -d' ' -f1 | cut -c1-16
)"

mkdir -p "$cache_dir"
env_file="$cache_dir/${shell_attr}-${env_hash}.env"
profile="$cache_dir/${shell_attr}-${env_hash}.profile"

lock_dir="$cache_dir/.lock.d"
lock_held=0
release_lock() {
    if (( lock_held == 1 )); then
        rm -rf "$lock_dir"
        lock_held=0
    fi
}
current_boot_id=""
if [[ -r /proc/sys/kernel/random/boot_id ]]; then
    current_boot_id="$(cat /proc/sys/kernel/random/boot_id 2>/dev/null || true)"
fi

lock_holder_alive() {
    local pid="$1"
    local lock_boot_id=""
    if [[ "$pid" == "$$" ]]; then
        return 1
    fi
    if [[ -n "$current_boot_id" && -f "$lock_dir/boot_id" ]]; then
        lock_boot_id="$(cat "$lock_dir/boot_id" 2>/dev/null || true)"
        if [[ -n "$lock_boot_id" && "$lock_boot_id" != "$current_boot_id" ]]; then
            return 1
        fi
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
        return 1
    fi
    if [[ -r "/proc/$pid/cmdline" ]]; then
        local cmdline
        cmdline="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)"
        [[ "$cmdline" == *"dev.sh"* ]] || return 1
    elif command -v ps >/dev/null 2>&1; then
        local cmdline
        cmdline="$(ps -p "$pid" -o command= 2>/dev/null || true)"
        [[ "$cmdline" == *"dev.sh"* ]] || return 1
    fi
    return 0
}

acquire_lock() {
    local waited=0
    while ! mkdir "$lock_dir" 2>/dev/null; do
        local pid=""
        if [[ -f "$lock_dir/pid" ]]; then
            pid="$(cat "$lock_dir/pid" 2>/dev/null || true)"
        fi
        if [[ "$pid" =~ ^[0-9]+$ ]]; then
            if ! lock_holder_alive "$pid"; then
                rm -rf "$lock_dir"
                continue
            fi
            waited=0
        else
            waited=$((waited + 1))
            # If no PID appears after ~5s, the holder died between mkdir and writing its PID.
            if (( waited >= 50 )); then
                rm -rf "$lock_dir"
                waited=0
                continue
            fi
        fi
        sleep 0.1
    done
    lock_held=1
    trap release_lock EXIT INT TERM
    if [[ -n "$current_boot_id" ]]; then
        printf '%s\n' "$current_boot_id" > "$lock_dir/boot_id"
    fi
    printf '%s\n' "$$" > "$lock_dir/pid.tmp"
    mv "$lock_dir/pid.tmp" "$lock_dir/pid"
}

if [[ ! -s "$env_file" || ! -e "$profile" ]]; then
    acquire_lock
    if [[ ! -s "$env_file" || ! -e "$profile" ]]; then
        rm -f "$env_file" "$profile" "$profile"-*
        tmp="${env_file}.tmp.$$"
        nix --extra-experimental-features 'nix-command flakes' print-dev-env \
            --no-update-lock-file --profile "$profile" "$repo#$shell_attr" > "$tmp"
        mv "$tmp" "$env_file"
        # Prune stale cached envs for this shell attribute (only from the main
        # checkout so a linked worktree on another flake revision cannot evict it).
        if [[ "$cache_repo" == "$repo" ]]; then
            for old in "$cache_dir/${shell_attr}-"*.env "$cache_dir/${shell_attr}-"*.profile*; do
                [[ -e "$old" || -L "$old" ]] || continue
                case "$old" in
                    "$env_file"|"$profile"|"$profile"-*) ;;
                    *) rm -f "$old" ;;
                esac
            done
        fi
    fi
    release_lock
    trap - EXIT INT TERM
fi

# Nix `print-dev-env` emits bash 4+ syntax, which fails under macOS's `/bin/bash` (3.2)
# when `env -i` strips PATH. Resolve Nix's bash directly from the generated env script.
resolve_nix_bash() {
    local candidate
    candidate="$(sed -n "s/^SHELL='\\(\\/nix\\/store\\/[^']*\\/bin\\/bash\\)'$/\\1/p; s/^declare -x SHELL=\"\\(\\/nix\\/store\\/[^\"]*\\/bin\\/bash\\)\"$/\\1/p" "$1" | head -n 1)"
    if [[ -n "$candidate" && -x "$candidate" ]]; then
        printf '%s\n' "$candidate"
        return 0
    fi
    while IFS= read -r candidate; do
        if [[ -x "$candidate/bin/bash" ]]; then
            printf '%s\n' "$candidate/bin/bash"
            return 0
        fi
    done < <((grep -oE '/nix/store/[a-z0-9]+-bash(-interactive)?-[^/:;"'\'' ]+' "$1" || true) | awk '/bash-interactive/{print "0 "$0; next} {print "1 "$0}' | sort -u | cut -d' ' -f2-)
    printf '%s\n' "bash"
}

nix_bash="$(resolve_nix_bash "$env_file")"

# Build a clean hermetic environment containing only the allowlisted variables,
# then source the cached Nix dev-env script and exec the target command.
env_args=(-i "MICROSCOPE_HERMETIC=1")
for name in "${keep[@]}"; do
    if [[ -n "${!name+x}" ]]; then
        env_args+=("$name=${!name}")
    fi
done

exec env "${env_args[@]}" "$nix_bash" --norc -c '
    env_file="$1"
    shift
    # Nix print-dev-env saves/restores vars and runs shellHook with bash defaults.
    set +euo pipefail
    source "$env_file"
    exec "$@"
' _ "$env_file" "${cmd[@]}"
