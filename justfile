set shell := ["scripts/hermetic.sh", "bash", "--norc", "-euo", "pipefail", "-c"]
set script-interpreter := ["scripts/hermetic.sh", "bash", "--norc", "-euo", "pipefail"]
set positional-arguments := true

max_test_threads := "32"

test_features := "tools,ring-lease,bpf-faults"

decoding_fuzz_targets := "disassembly dispatch elf-symbols dwarf-load jit-code runtime-go runtime-tokio runtime-python runtime-node"

js_files := "web/src web/test web/e2e web/bombadil web/*.ts web/*.json editors/vscode views/visualizers"

dev_enroll_key := "mse_nvuwg4tponrw64dffvsgk5rnmvxhe33mnrwwk3tufvvwk6jb2nwhedoh"

# Slow multi-second fixture/matrix unit tests excluded from the <10s `just check` loop;
# all five still run in `just verify` and `just stress`.
slow_unit_filter := "not (test(=image::tests::damage_is_caught_by_the_checksum_or_by_validation) | test(=debug_info::v8::inspector_activation::tests::mutated_debian_activation_is_refused) | test(=debug_info::v8::conformance::every_build_in_the_matrix_binds_to_its_layout) | test(=debug_info::dwarf::tests::every_number_of_workers_loads_the_same_image) | test(=debug_info::cpython::conformance::each_described_interpreter_agrees_with_its_dwarf))"

[private]
default: check

# Fast <10s edit loop: diff-scoped fmt, invariant checks, crate-aware unit/sim/prop tests + workspace check, and parallel web lint+unit.
[group('core')]
[script]
check *args:
    web_log="$(mktemp)"
    trap 'rm -f "$web_log"' EXIT
    (
        if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
            (cd web && pnpm install --frozen-lockfile --silent)
        fi
        if [[ ! -f web/generated/microscope.wasm ]] || [[ -n "$(find crates/microscope-data/src crates/microscope-sql/src crates/microscope-wasm/src -newer web/generated/microscope.wasm -print -quit 2>/dev/null)" ]]; then
            {{just_executable()}} wasm-dev
        fi
        web/node_modules/.bin/oxlint {{ js_files }}
        web/node_modules/.bin/oxfmt --check {{ js_files }}
        (cd web && ./node_modules/.bin/tsc && ./node_modules/.bin/tsc -p ../sdk/web)
        (cd web && ./node_modules/.bin/vitest run --project unit --silent=passed-only)
    ) >"$web_log" 2>&1 &
    web_pid=$!

    rust_rc=0
    bash --norc -euo pipefail -c '
        mapfile -t changed_rs < <(git status --porcelain -- "*.rs" | awk "\$1 !~ /D/ { print \$NF }" | while read -r f; do [[ -f "$f" && "$f" != *.gen.rs ]] && printf "%s\n" "$f"; done)
        if (( ${#changed_rs[@]} > 0 )); then
            rustfmt --edition 2024 --check "${changed_rs[@]}"
        fi
        ./scripts/unsafe-sites.sh
        ./scripts/test-sleeps.sh
        if [[ ! -d build/golden ]]; then
            ./scripts/golden.sh build
        fi
        if [[ ! -f build/test-programs/.suite.stamp ]]; then
            ./scripts/build-test-programs.sh
        fi
        ulimit -c 0
        test_threads="$(nproc)"
        if (( test_threads > {{max_test_threads}} )); then test_threads={{max_test_threads}}; fi

        # Detect whether uncommitted Rust edits are scoped to 1-3 workspace crates under crates/.
        pkg_args=()
        if (( $# == 0 && ${#changed_rs[@]} > 0 )) && [[ -z "$(git status --porcelain -- "Cargo.toml" "crates/*/Cargo.toml" "Cargo.lock")" ]]; then
            all_in_crates=1
            declare -A touched_pkgs=()
            for f in "${changed_rs[@]}"; do
                if [[ "$f" =~ ^crates/([^/]+)/ ]]; then
                    touched_pkgs["${BASH_REMATCH[1]}"]=1
                else
                    all_in_crates=0
                    break
                fi
            done
            if (( all_in_crates == 1 && ${#touched_pkgs[@]} >= 1 && ${#touched_pkgs[@]} <= 3 )); then
                for pkg in "${!touched_pkgs[@]}"; do
                    pkg_args+=(-p "$pkg")
                done
            fi
        fi

        if (( ${#pkg_args[@]} > 0 )); then
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" \
                cargo nextest run --test-threads "$test_threads" "${pkg_args[@]}" \
                --lib --status-level fail --final-status-level slow --failure-output immediate \
                -E '\''{{slow_unit_filter}}'\''
            cargo check --quiet --workspace --exclude microscope --lib
        else
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" \
                cargo nextest run --workspace --exclude microscope --test-threads "$test_threads" \
                --lib --status-level fail --final-status-level slow --failure-output immediate \
                -E '\''{{slow_unit_filter}}'\'' "$@"
        fi
    ' -- "$@" || rust_rc=$?

    web_rc=0
    wait "$web_pid" || web_rc=$?
    if (( web_rc != 0 )); then
        echo "=== web check failed ===" >&2
        cat "$web_log" >&2
    fi
    if (( rust_rc != 0 || web_rc != 0 )); then
        exit 1
    fi

# Full pre-push / PR verification: full lint, supply chain, integration suite, miri, loom, web browser and e2e, docs.
[group('core')]
[script]
verify:
    {{just_executable()}} lint
    {{just_executable()}} test
    {{just_executable()}} miri
    {{just_executable()}} loom
    {{just_executable()}} web-test
    {{just_executable()}} web-e2e
    {{just_executable()}} docs

# Deep stress & nightly gate: verify + CPU-loaded stress, 10k proptests, fuzz replay, miri 0..64, loom mutants, sim, bench-smoke, BPF.
[group('core')]
[script]
stress:
    {{just_executable()}} verify
    cargo test --locked -p microscope-cli --lib duckdb_matches_interpreter_on_100k_generated_queries -- --ignored
    cargo test --locked -p microscope-agent --lib combined_receiver_load -- --ignored --nocapture
    ./scripts/kind.sh
    {{just_executable()}} props
    {{just_executable()}} fuzz-replay
    {{just_executable()}} miri-seeds "0..64"
    {{just_executable()}} loom "4"
    {{just_executable()}} loom-mutants
    {{just_executable()}} web-props
    {{just_executable()}} stress-load "3"
    {{just_executable()}} sim sweep "30"
    {{just_executable()}} bench-smoke
    {{just_executable()}} audit-bin "debug"
    {{just_executable()}} test-bpf-if-installed

# Format all Rust and TypeScript/JSON files in place.
[group('core')]
[script]
fmt:
    cargo fmt
    cargo fmt --manifest-path fuzz/Cargo.toml
    cargo fmt --manifest-path loom/Cargo.toml
    cargo fmt --manifest-path sdk/rust-probes/Cargo.toml
    if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
        (cd web && pnpm install --frozen-lockfile --silent)
    fi
    web/node_modules/.bin/oxfmt {{ js_files }}

# Enter the hermetic Nix development shell (set MICROSCOPE_SHELL=core for the lean orb shell).
[group('core')]
[script("bash", "-euo", "pipefail")]
dev *ARGS="":
    exec ./scripts/dev.sh "$@"

# Run Rust tests via nextest (pass nextest flags/filters; warms fixtures only when integration tests run).
[group('focused')]
[script]
test *ARGS:
    needs_fixtures=1
    for arg in "$@"; do
        if [[ "$arg" == "--lib" ]]; then needs_fixtures=0; fi
        if [[ "$arg" == "--test" || "$arg" == "--tests" || "$arg" == "--all-targets" ]]; then needs_fixtures=1; break; fi
    done
    if (( needs_fixtures )); then
        {{just_executable()}} cache-warm
    fi
    # Free-threaded fixtures need their own ABI, not the shell Python's sysconfig.
    unset _PYTHON_SYSCONFIGDATA_NAME
    ulimit -c 0
    test_threads="$(nproc)"
    if (( test_threads > {{max_test_threads}} )); then test_threads={{max_test_threads}}; fi
    MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" \
        ./scripts/nextest.sh --features {{test_features}} --test-threads "$test_threads" "$@"
    if (( $# == 0 )); then
        CARGO_TARGET_DIR="$PWD/target/sdk-probes" cargo test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c
    fi

# Web UI commands: `just web [dev|lint|test|watch|build|preview|e2e|props|bombadil|wasm|wasm-bench] [args]`.
[group('focused')]
[script]
web *ARGS:
    cmd="${1:-dev}"
    if (( $# > 0 )); then shift; fi
    case "$cmd" in
        dev)        {{just_executable()}} web-dev "$@" ;;
        lint)       {{just_executable()}} web-lint ;;
        test)       {{just_executable()}} web-test "$@" ;;
        watch)      {{just_executable()}} web-watch ;;
        build)      {{just_executable()}} web-build ;;
        preview)    {{just_executable()}} web-preview "$@" ;;
        e2e)        {{just_executable()}} web-e2e "$@" ;;
        props)      {{just_executable()}} web-props "$@" ;;
        bombadil)   {{just_executable()}} web-bombadil "$@" ;;
        wasm)       {{just_executable()}} wasm "$@" ;;
        wasm-bench) {{just_executable()}} wasm-bench ;;
        0.0.0.0|127.0.0.1|localhost|*:*) {{just_executable()}} web-dev "$cmd" "$@" ;;
        *) echo "usage: just web [dev|lint|test|watch|build|preview|e2e|props|bombadil|wasm|wasm-bench]" >&2; exit 2 ;;
    esac

# Deterministic simulator: `just sim [sweep SECONDS | replay SEED | shrink SEED]`.
[group('focused')]
[script]
sim *ARGS:
    cmd="${1:-sweep}"
    if (( $# > 0 )); then shift; fi
    {{just_executable()}} golden
    cargo build --quiet --profile sim --features sim --bin microscope-sim
    case "$cmd" in
        sweep)
            seconds="${1:-30}"
            MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" ./scripts/contained.sh ./target/sim/microscope-sim sweep --seconds "$seconds"
            ;;
        replay)
            MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" ./target/sim/microscope-sim replay "$@"
            ;;
        shrink)
            MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" ./scripts/contained.sh ./target/sim/microscope-sim shrink "$@"
            ;;
        *)
            if [[ "$cmd" =~ ^[0-9]+$ ]]; then
                MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" ./scripts/contained.sh ./target/sim/microscope-sim sweep --seconds "$cmd"
            else
                echo "usage: just sim [sweep SECONDS | replay SEED | shrink SEED]" >&2
                exit 2
            fi
            ;;
    esac

# Run a libFuzzer target (`just fuzz TARGET [args]`) or replay all corpora (`just fuzz replay`).
[group('focused')]
[script]
fuzz *ARGS:
    if (( $# == 0 )); then
        echo "usage: just fuzz <TARGET|replay> [args...]" >&2
        exit 2
    fi
    if [[ "$1" == "replay" ]]; then
        exec {{just_executable()}} fuzz-replay
    fi
    target="$1"; shift
    {{just_executable()}} build-test-programs
    leaks=1
    if [[ " {{decoding_fuzz_targets}} " == *" $target "* ]]; then leaks=0; fi
    ASAN_OPTIONS="detect_leaks=$leaks" cargo fuzz run "$target" -- -detect_leaks="$leaks" "$@"

# Developer tools & benchmarks: `just tool <bench|bench-smoke|cache-push|compiler-matrix|overhead|syscall-overhead|snapshot-pause|chunk-bench|dump|timings|unwind-oracle|probe-cost|profile-instructions|profile-heap|profile-counters|bench-large> [args]`.
[group('focused')]
[script("bash", "-euo", "pipefail")]
tool *ARGS:
    if (( $# == 0 )); then
        echo "usage: just tool <bench|bench-smoke|cache-push|compiler-matrix|overhead|syscall-overhead|snapshot-pause|chunk-bench|dump|timings|unwind-oracle|probe-cost|profile-instructions|profile-heap|profile-counters|bench-large> [args...]" >&2
        exit 2
    fi
    cmd="$1"; shift
    case "$cmd" in
        bench)                {{just_executable()}} bench "$@" ;;
        bench-smoke)          {{just_executable()}} bench-smoke "$@" ;;
        cache-push)           {{just_executable()}} cache-push "$@" ;;
        compiler-matrix)      {{just_executable()}} compiler-matrix "$@" ;;
        overhead)             {{just_executable()}} profile-overhead "$@" ;;
        syscall-overhead)     {{just_executable()}} syscall-overhead "$@" ;;
        snapshot-pause)       {{just_executable()}} bench-snapshots "$@" ;;
        chunk-bench)          {{just_executable()}} chunk-bench "$@" ;;
        dump)                 {{just_executable()}} dump "$@" ;;
        timings)              {{just_executable()}} timings "$@" ;;
        unwind-oracle)        {{just_executable()}} unwind-oracle "$@" ;;
        probe-cost)           {{just_executable()}} probe-cost "$@" ;;
        profile-instructions) {{just_executable()}} profile-instructions "$@" ;;
        profile-heap)         {{just_executable()}} profile-heap "$@" ;;
        profile-counters)     {{just_executable()}} profile-counters "$@" ;;
        bench-large)          {{just_executable()}} bench-large ;;
        *) echo "unknown tool subcommand: $cmd" >&2; exit 2 ;;
    esac

# --- Private / internal & integration compatibility recipes ---

[private]
[script("bash")]
install-hooks:
    git config core.hooksPath .githooks

[private]
[script("bash")]
install-vscode-symlink:
    ln -s "$PWD/editors/vscode" ~/.vscode/extensions/microscope.microscope-0.1.0

# Runs outside the hermetic shell, which would drop CACHIX_AUTH_TOKEN.
[private]
[script("bash", "-euo", "pipefail")]
cache-push:
    exec ./scripts/cache-push.sh

[private]
build-test-programs: golden
    ./scripts/build-test-programs.sh

[private]
golden:
    ./scripts/golden.sh build

[private]
golden-record NAME:
    ./scripts/golden.sh record "$1"

[private]
build *ARGS="": build-test-programs
    cargo build --profile test {{ARGS}}

[private]
build-debug *ARGS="":
    cargo build --profile test --config 'profile.test.package.microscope.debug=2' {{ARGS}}

[private]
[script]
build-container PROFILE="release" *ARGS: web-build
    cargo auditable build --bin microscope \
        --profile "$([[ "$1" == debug ]] && echo dev || echo "$1")" "${@:2}"
    binary="target/$1/microscope"
    bundle="target/container"
    lib_dir="/usr/local/lib/microscope"
    rm -rf "$bundle"
    mkdir -p "$bundle/bin" "$bundle/lib"

    # Copy the exact Nix glibc/libstdc++/libduckdb runtime closure so the
    # container never hits host/base-image glibc or libstdc++ version skew.
    interp="$(readelf -lW "$binary" | awk '/Requesting program interpreter:/ {gsub(/[\[\]]/, "", $NF); print $NF}')"
    if [[ -z "$interp" || ! -f "$interp" ]]; then
        echo "error: could not resolve ELF interpreter for $binary" >&2
        exit 1
    fi
    interp_name="$(basename "$interp")"
    cp -L "$interp" "$bundle/lib/$interp_name"
    chmod 0755 "$bundle/lib/$interp_name"

    while read -r name path; do
        [[ -n "$path" && -f "$path" ]] || continue
        soname="$(basename "$name")"
        [[ "$soname" == "$interp_name" ]] && continue
        cp -L "$path" "$bundle/lib/$soname"
        chmod 0755 "$bundle/lib/$soname"
    done < <(ldd "$binary" | awk '/=> \// {print $1, $3}')

    cp "$binary" "$bundle/bin/microscope"
    chmod 0755 "$bundle/bin/microscope"
    if [[ "$1" == release ]]; then
        strip "$bundle/bin/microscope"
        strip --strip-unneeded "$bundle/lib/libduckdb.so"
    fi

    patchelf --set-interpreter "$lib_dir/$interp_name" --set-rpath "$lib_dir" "$bundle/bin/microscope"
    for so in "$bundle/lib"/*.so*; do
        [[ "$(basename "$so")" == "$interp_name" ]] && continue
        if readelf -dW "$so" | grep -qE 'RPATH|RUNPATH'; then
            patchelf --set-rpath '$ORIGIN' "$so"
        fi
    done

    # Poka-yoke checks: PIE, self-contained libs, no /nix/store leaks, DuckDB jemalloc present.
    if ! readelf -h "$bundle/bin/microscope" | grep -q 'Type:[[:space:]]*DYN'; then
        echo "error: $bundle/bin/microscope is not PIE (expected ET_DYN)" >&2
        exit 1
    fi
    if readelf -lW "$bundle/bin/microscope" | grep -q '/nix/store'; then
        echo "error: $bundle/bin/microscope PT_INTERP still references /nix/store" >&2
        exit 1
    fi
    for elf in "$bundle/bin/microscope" "$bundle/lib"/*.so*; do
        if readelf -dW "$elf" | grep -q '/nix/store'; then
            echo "error: $elf dynamic section still references /nix/store" >&2
            exit 1
        fi
        while read -r needed; do
            if [[ ! -f "$bundle/lib/$needed" ]]; then
                echo "error: $elf requires $needed which is missing from $bundle/lib" >&2
                exit 1
            fi
        done < <(readelf -dW "$elf" | awk '/\(NEEDED\)/ {gsub(/[\[\]]/, "", $NF); print $NF}')
    done
    if [[ "$(nm -D "$bundle/lib/libduckdb.so" | grep -c 'JemallocExtension' || true)" -eq 0 ]]; then
        echo "error: $bundle/lib/libduckdb.so was built without JemallocExtension" >&2
        exit 1
    fi
    echo "$bundle (dynamic glibc, $(ls "$bundle/lib" | wc -l) runtime libs)"

[private]
[script]
build-static PROFILE="debug" *ARGS: web-build
    unset RUSTFLAGS
    export DUCKDB_STATIC=1
    export DUCKDB_LIB_DIR="$MICROSCOPE_DUCKDB_STATIC_LIB_DIR"
    export DUCKDB_INCLUDE_DIR="$MICROSCOPE_DUCKDB_STATIC_INCLUDE_DIR"
    cargo auditable build --target x86_64-unknown-linux-musl --bin microscope \
        --profile "$([[ "$1" == debug ]] && echo dev || echo "$1")" "${@:2}"
    binary="target/x86_64-unknown-linux-musl/$1/microscope"
    if ! readelf -h "$binary" | grep -q 'Type:[[:space:]]*DYN'; then
        echo "error: $binary is not PIE (expected ET_DYN)" >&2
        exit 1
    fi
    if readelf -lW "$binary" | grep -q INTERP || readelf -dW "$binary" | grep -q NEEDED; then
        echo "error: $binary links dynamically" >&2
        exit 1
    fi
    echo "$binary (static-PIE, musl $MICROSCOPE_MUSL_VERSION)"

[private]
audit-bin PROFILE="release": (build-static PROFILE)
    # zip 6.0.0 is only in libduckdb-sys's unused DUCKDB_DOWNLOAD_LIB build-dependencies; Nix always sets DUCKDB_LIB_DIR.
    cargo audit --db "$(./scripts/advisory-db.sh)" --no-fetch --deny warnings \
        --ignore RUSTSEC-2026-0367 --ignore RUSTSEC-2026-0368 --ignore RUSTSEC-2026-0369 --ignore RUSTSEC-2026-0429 \
        bin "target/x86_64-unknown-linux-musl/$1/microscope"

[private]
run *ARGS: build
    ./target/debug/microscope "$@"

[private]
[script]
lint:
    {{just_executable()}} deny
    {{just_executable()}} vet
    ./scripts/unsafe-sites.sh
    ./scripts/test-sleeps.sh
    cargo fmt --check
    cargo clippy --all-targets --all-features -- -D warnings
    CARGO_PROFILE_RELEASE_INCREMENTAL=true cargo clippy --release --all-targets --all-features -- -D warnings
    env -u RUSTFLAGS cargo clippy --quiet -p microscope-data -p microscope-wasm --target wasm32-unknown-unknown -- -D warnings
    cargo check --quiet --manifest-path fuzz/Cargo.toml
    cargo fmt --check --manifest-path sdk/rust-probes/Cargo.toml
    CARGO_TARGET_DIR="$PWD/target/sdk-probes" cargo clippy --quiet --manifest-path sdk/rust-probes/Cargo.toml --all-targets --features c -- -D warnings
    cargo fmt --check --manifest-path loom/Cargo.toml
    CARGO_TARGET_DIR="$PWD/target/loom" cargo clippy --quiet --manifest-path loom/Cargo.toml --all-targets -- -D warnings

[private]
[script]
deny *ARGS:
    ./scripts/advisory-db.sh >/dev/null
    cargo deny --locked check --config deny.toml --disable-fetch -D warnings "$@"
    for manifest in fuzz/Cargo.toml loom/Cargo.toml sdk/rust/Cargo.toml sdk/rust-probes/Cargo.toml; do
        cargo deny --locked --manifest-path "$manifest" check --config deny.toml --disable-fetch -D warnings \
            --allow advisory-not-detected --allow unmatched-skip --allow unnecessary-skip --allow unused-wrapper "$@"
    done

[private]
vet:
    cargo vet --locked

[private]
props CASES="10000" *ARGS: cache-warm
    ulimit -c 0; test_threads="$(nproc)"; if (( test_threads > {{max_test_threads}} )); then test_threads={{max_test_threads}}; fi; PROPTEST_CASES="$1" MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" ./scripts/nextest.sh --features {{test_features}} --profile props --test-threads "$test_threads" --lib --bins "${@:2}"

[private]
[script]
test-bpf LAUNCHER="/run/wrappers/bin/microscope-bpf" *ARGS: build-test-programs
    if [[ ! -x "$1" ]]; then
        echo "error: $1 is missing. The BPF engine's tests need CAP_BPF and CAP_PERFMON:" >&2
        echo "  import microscope's nixosModules.microscope-bpf, rebuild, and run this again;" >&2
        echo "  or pass a launcher that grants them: just test-bpf LAUNCHER" >&2
        exit 1
    fi
    ulimit -c 0
    MICROSCOPE_BPF_LAUNCHER="$1" MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" ./scripts/nextest.sh --features {{test_features}} --run-ignored only --test profiler --test python --test node -E 'test(/(^|::)bpf::/) | (binary(profiler) & test(/^profiler_kernel::/))' "${@:2}"

[private]
[script]
test-bpf-if-installed LAUNCHER="/run/wrappers/bin/microscope-bpf":
    if [[ ! -x "$1" ]]; then
        printf '\n%s\n%s\n%s\n\n' \
            "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" \
            "WARNING: the BPF engine's tests were SKIPPED: $1 is missing. Import nixosModules.microscope-bpf to run them." \
            "!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!" >&2
        exit 0
    fi
    {{just_executable()}} test-bpf "$1"

miri_seeds := "0..8"

[private]
[script]
miri-prepare:
    mkdir -p "$PWD/target/miri"
    stamp="$PWD/target/miri/.toolchain-stamp"
    want="$( { rustc -Vv; sha256sum Cargo.lock sdk/rust-probes/Cargo.lock; } | sha256sum | cut -d' ' -f1 )"
    if [[ ! -f "$stamp" || "$(cat "$stamp")" != "$want" ]]; then
        rm -rf "$PWD/target/miri"
        mkdir -p "$PWD/target/miri"
        printf '%s\n' "$want" > "$stamp"
    fi

[private]
[script]
miri *ARGS: miri-prepare && (miri-seeds miri_seeds ARGS)
    export CARGO_TARGET_DIR="$PWD/target/miri/workspace"
    export MIRI_SYSROOT="$PWD/target/miri/sysroot"
    cargo miri setup >/dev/null
    MIRIFLAGS="-Zmiri-strict-provenance" cargo miri test --quiet --test miri --test miri_global_allocator -- --skip concurrent "$@"
    export CARGO_TARGET_DIR="$PWD/target/miri/sdk-probes"
    MIRIFLAGS="-Zmiri-strict-provenance" cargo miri test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c --lib -- --skip concurrent "$@"

[private]
[script]
miri-seeds SEEDS *ARGS: miri-prepare
    export CARGO_TARGET_DIR="$PWD/target/miri/workspace"
    export MIRI_SYSROOT="$PWD/target/miri/sysroot"
    cargo miri setup >/dev/null
    export MIRIFLAGS="-Zmiri-strict-provenance -Zmiri-many-seeds=$1"
    filters=()
    for filter in "${@:2}"; do [[ -n "$filter" ]] && filters+=("$filter"); done
    seeds() { grep -v '^Trying seed: ' || true; }
    cargo miri test --quiet --test miri --test miri_global_allocator -- concurrent "${filters[@]}" 2>&1 >/dev/null | seeds
    export CARGO_TARGET_DIR="$PWD/target/miri/sdk-probes"
    cargo miri test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c --lib -- concurrent "${filters[@]}" 2>&1 >/dev/null | seeds

[private]
loom BOUND="3" *ARGS:
    CARGO_TARGET_DIR="$PWD/target/loom" LOOM_MAX_PREEMPTIONS="$1" cargo test --quiet --manifest-path loom/Cargo.toml --lib -- "${@:2}"

[private]
[script]
loom-mutants BOUND="3" *ARGS:
    out="$PWD/target/loom-mutants"
    crate="$out/crate"
    rm -rf "$crate" "$out/clean"
    mkdir -p "$crate/.cargo"
    cp -r loom/Cargo.toml loom/Cargo.lock loom/build.rs loom/src "$crate/"
    cp loom/mutants.toml "$crate/.cargo/mutants.toml"
    files=()
    while read -r path name; do
        cp "loom/src/$path" "$crate/src/$name.rs"
        if [[ -d "loom/src/${path%.rs}" ]]; then cp -r "loom/src/${path%.rs}" "$crate/src/$name"; fi
        files+=(--file "src/$name.rs")
    done < <(awk '/^#\[path = "/ { split($0, part, "\""); path = part[2]; next } path && /^mod / { sub(/^mod /, ""); sub(/;$/, ""); print path, $0; path = "" }' loom/src/lib.rs)
    sed -i '/^#\[path = "/d' "$crate/src/lib.rs"
    cd "$crate"
    export CARGO_TARGET_DIR="$out/target" LOOM_MAX_PREEMPTIONS="$1"
    cargo test --quiet --lib >/dev/null
    missed=0
    for planted in "$OLDPWD"/loom/mutants/*.patch; do
        name="$(basename "$planted" .patch)"
        cp -r src "$out/clean"
        if ! patch --quiet --batch -p1 < "$planted"; then
            echo "error: $name no longer applies; make it again against the source" >&2
            exit 1
        fi
        if ! cargo test --quiet --lib --no-run 2>/dev/null; then
            echo "error: $name does not build" >&2
            exit 1
        fi
        if timeout 300 cargo test --quiet --lib >/dev/null 2>&1; then
            echo "MISSED  $name: $(head -1 "$planted")"
            missed=1
        else
            echo "caught  $name"
        fi
        rm -rf src
        mv "$out/clean" src
    done
    if (( missed )); then exit 1; fi
    unset CARGO_TARGET_DIR
    LOOM_MAX_PREEMPTIONS="$1" cargo mutants --output "$out" --jobs 4 --cargo-test-arg=--lib "${files[@]}" "${@:2}"

[private]
[script]
cache-warm: build-test-programs
    cargo build --quiet --profile test --features {{test_features}} --bin microscope-tools
    ./scripts/contained.sh ./target/debug/microscope-tools --cache target/image-cache warm build/test-programs build/golden

[private]
[script]
stress-load COUNT="3" *ARGS: build-test-programs
    cargo nextest run --features {{test_features}} --no-run
    cpus="$(lscpu -p=CORE,SOCKET | grep -v '^#' | sort -u | wc -l)"
    delay_seed="${MICROSCOPE_TEST_DELAY_SEED:-0x5eede57}"
    echo "stress-load: MICROSCOPE_TEST_DELAY_SEED=${delay_seed} (replay with the same seed)" >&2
    ulimit -c 0
    quota_cmd=()
    if command -v systemd-run >/dev/null 2>&1 && systemd-run --user --scope -p CPUQuota=50% -- true >/dev/null 2>&1; then
        quota_cmd=(systemd-run --user --scope -p CPUQuota=50% --)
        echo "stress-load: throttling test cgroup with systemd-run CPUQuota=50%" >&2
    else
        burners=()
        trap 'kill "${burners[@]}" 2>/dev/null || true' EXIT
        for (( i = 0; i < cpus / 2; i++ )); do (while :; do :; done) & burners+=($!); done
    fi
    MICROSCOPE_TEST_DELAY_SEED="$delay_seed" XDG_CONFIG_HOME="$PWD/target/test-config" \
        "${quota_cmd[@]}" ./scripts/contained.sh setarch "$(uname -m)" \
        cargo nextest run --features {{test_features}} --test-threads "$(( cpus * 2 ))" --stress-count "$1" "${@:2}"
    if (( ${SOAK_MINUTES:-0} > 0 )); then
        MICROSCOPE_TEST_DELAY_SEED="$delay_seed" MICROSCOPE_SOAK_SECONDS="$(( SOAK_MINUTES * 60 ))" \
            XDG_CONFIG_HOME="$PWD/target/test-config" "${quota_cmd[@]}" ./scripts/contained.sh setarch "$(uname -m)" \
            cargo nextest run --features {{test_features}} --profile soak --no-capture --run-ignored only --test tokio -E 'test(=soak::soak)'
    fi

[private]
[script]
web-deps:
    if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
        (cd web && pnpm install --frozen-lockfile --silent)
    fi

[private]
[script]
docs-deps:
    if [[ ! -f docs/node_modules/.modules.yaml || docs/pnpm-lock.yaml -nt docs/node_modules/.modules.yaml ]]; then
        (cd docs && pnpm install --frozen-lockfile --silent)
    fi

[private]
docs: docs-deps
    cd docs && ./node_modules/.bin/vitepress build .

[private]
docs-dev: docs-deps
    cd docs && ./node_modules/.bin/vitepress dev .

[private]
web-dev HOST="0.0.0.0": web-deps wasm-dev
    cd web && ./node_modules/.bin/vite --host "$1"

# Run a real checkout through the dev agent and open a hot-reloading dashboard. Start services' dependencies with `just up` first.
[group('web')]
[script("bash", "-euo", "pipefail")]
checkout-example ADDRESS="127.0.0.1:7329": web-deps wasm-dev
    scripts/hermetic.sh cargo build --quiet --profile test --bin microscope
    just --working-directory ../services --justfile ../services/justfile build
    exec scripts/hermetic.sh python3 -u scripts/checkout-hosted.py --serve "$1"

[private]
web-preview HOST="0.0.0.0": web-build
    cd web && ./node_modules/.bin/vite preview --host "$1" --outDir ../build/web

[private]
[script]
agent-dev SERVER="http://127.0.0.1:3000" LAUNCHER="/run/wrappers/bin/microscope-bpf":
    cargo build --quiet --profile test --bin microscope
    export MICROSCOPE_ENROLL="${1%%://*}://{{dev_enroll_key}}@${1#*://}"
    export MICROSCOPE_STATE_DIR="$PWD/target/agent-dev" MICROSCOPE_CLOUD_METADATA=false
    export MICROSCOPE_DEBUG_ALLOW="${MICROSCOPE_DEBUG_ALLOW:-true}"
    export MICROSCOPE_RECORD_PROCESS="${MICROSCOPE_RECORD_PROCESS:-microscope-services}"
    export MICROSCOPE_RECORD_SERVICE="${MICROSCOPE_RECORD_SERVICE:-microscope-services}"
    export MICROSCOPE_RECORD_PROJECT="${MICROSCOPE_RECORD_PROJECT:-services}"
    export MICROSCOPE_RECORD_POST_MS="${MICROSCOPE_RECORD_POST_MS:-5000}"
    launcher=()
    if [[ -x "$2" ]]; then
        launcher=("$2")
    fi
    exec "${launcher[@]}" ./target/debug/microscope agent run --config /dev/null

[private]
[script]
agent-dev-release SERVER="http://127.0.0.1:3000" LAUNCHER="/run/wrappers/bin/microscope-bpf":
    cargo build --quiet --release --bin microscope
    export MICROSCOPE_ENROLL="${1%%://*}://{{dev_enroll_key}}@${1#*://}"
    export MICROSCOPE_STATE_DIR="$PWD/target/agent-dev" MICROSCOPE_CLOUD_METADATA=false
    export MICROSCOPE_DEBUG_ALLOW="${MICROSCOPE_DEBUG_ALLOW:-true}"
    export MICROSCOPE_RECORD_PROCESS="${MICROSCOPE_RECORD_PROCESS:-microscope-services}"
    export MICROSCOPE_RECORD_SERVICE="${MICROSCOPE_RECORD_SERVICE:-microscope-services}"
    export MICROSCOPE_RECORD_PROJECT="${MICROSCOPE_RECORD_PROJECT:-services}"
    export MICROSCOPE_RECORD_POST_MS="${MICROSCOPE_RECORD_POST_MS:-5000}"
    launcher=()
    if [[ -x "$2" ]]; then
        launcher=("$2")
    fi
    exec "${launcher[@]}" ./target/release/microscope agent run --config /dev/null

# Fast dev/test WASM build (skips fat LTO; only rebuilds when wasm/data sources change).
[private]
[script]
wasm-dev:
    unset RUSTFLAGS
    cargo build --quiet --locked -p microscope-wasm --target wasm32-unknown-unknown --profile wasm-dev
    mkdir -p web/generated
    out="target/wasm32-unknown-unknown/wasm-dev/microscope_wasm.wasm"
    if ! cmp -s "$out" web/generated/microscope.wasm 2>/dev/null; then
        cp "$out" web/generated/microscope.wasm
    fi

# Release fat-LTO WASM build for production bundles and benchmarks.
[private]
[script]
wasm:
    unset RUSTFLAGS
    cargo build --quiet --locked -p microscope-wasm --target wasm32-unknown-unknown --profile wasm
    mkdir -p web/generated
    out="target/wasm32-unknown-unknown/wasm/microscope_wasm.wasm"
    if ! cmp -s "$out" web/generated/microscope.wasm 2>/dev/null; then
        cp "$out" web/generated/microscope.wasm
    fi

[private]
wasm-bench-capture:
    cargo nextest run --cargo-quiet --status-level none --final-status-level none -p microscope-wasm --test parity --run-ignored only

[private]
wasm-bench: wasm wasm-bench-capture
    cd web && ./node_modules/.bin/vitest run --project bench --silent=false

[private]
[script]
web-build: web-deps wasm
    rm -rf build/web-next
    (cd web && ./node_modules/.bin/vite build --logLevel warn --outDir ../build/web-next --emptyOutDir)
    mkdir -p build/web
    (cd build/web && find . -type f) | while read -r file; do
        [[ -e "build/web-next/$file" ]] || rm "build/web/$file"
    done
    (cd build/web-next && find . -type f) | while read -r file; do
        if ! cmp -s "build/web-next/$file" "build/web/$file"; then
            mkdir -p "build/web/$(dirname "$file")"
            mv "build/web-next/$file" "build/web/$file"
        fi
    done
    find build/web -mindepth 1 -type d -empty -delete
    rm -rf build/web-next

[private]
[script]
web-lint: web-deps
    web/node_modules/.bin/oxlint {{ js_files }}
    web/node_modules/.bin/oxfmt --check {{ js_files }}
    cd web && ./node_modules/.bin/tsc && ./node_modules/.bin/tsc -p ../sdk/web

[private]
[script]
web-test *ARGS: web-lint wasm-dev
    if (( $# == 0 )); then
        cd web && ./node_modules/.bin/vitest run --project unit --project browser
    else
        cd web && ./node_modules/.bin/vitest run "$@"
    fi

[private]
web-watch: web-deps wasm-dev
    cd web && ./node_modules/.bin/vitest --project unit --project browser

[private]
web-props CASES="10000": web-deps
    cd web && PROPTEST_CASES="$1" ./node_modules/.bin/vitest run --project unit

[private]
[script]
web-e2e *ARGS: web-build
    cargo build --quiet --profile test --bin microscope
    node web/bundle-size.ts
    cd web && ./node_modules/.bin/playwright test "$@"

[private]
web-bombadil *ARGS: web-build
    cargo build --quiet --profile test --bin microscope
    node web/bombadil/run.ts "$@"

[private]
timings *ARGS:
    cargo run --quiet --profile test --features {{test_features}} --bin microscope-tools -- timings "$@"

[private]
unwind-oracle PROGRAM *ARGS:
    cargo build --quiet --release --features tools --bin microscope-tools
    ./target/release/microscope-tools unwind-oracle "$@"

[private]
[script("bash", "-euo", "pipefail")]
compiler-matrix *ARGS:
    if [[ -n "${MICROSCOPE_COMPILER_MATRIX:-}" ]]; then
        exec ./scripts/compiler-matrix.sh "$@"
    else
        if ! command -v nix >/dev/null 2>&1; then
            export PATH="$PATH:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:${HOME}/.nix-profile/bin"
        fi
        MICROSCOPE_SHELL=compiler-matrix exec ./scripts/dev.sh --command ./scripts/compiler-matrix.sh "$@"
    fi

[private]
dump PROGRAM *ARGS:
    cargo run --quiet --profile test --features {{test_features}} --bin microscope-tools -- dump "$@"

[private]
bench *ARGS: build-test-programs
    cargo build --quiet --release --features tools --bin microscope-tools
    ./scripts/contained.sh ./target/release/microscope-tools bench "$@"

[private]
profile-overhead *ARGS: build-test-programs
    cargo build --quiet --release --features tools --bin microscope-tools
    ./scripts/contained.sh ./target/release/microscope-tools overhead "$@"

[private]
chunk-bench *ARGS:
    cargo build --quiet --release --features tools --bin microscope-tools
    ./target/release/microscope-tools chunk-bench "$@"

[private]
bench-snapshots *ARGS:
    cargo build --quiet --release --features tools --bin microscope-tools
    ./scripts/contained.sh ./target/release/microscope-tools snapshot-pause "$@"

[private]
syscall-overhead LAUNCHER="/run/wrappers/bin/microscope-bpf" *ARGS: build-test-programs
    cargo build --quiet --release --bin microscope
    cargo build --quiet --release --features tools --bin microscope-tools
    ./scripts/contained.sh ./target/release/microscope-tools syscall-overhead --launcher "$1" "${@:2}"

[private]
bench-smoke *ARGS:
    cargo build --quiet --profile test --features {{test_features}} --bin microscope-tools
    ./scripts/contained.sh ./target/debug/microscope-tools bench-smoke --corpus "$MICROSCOPE_BENCH_CORPUS" --budgets bench/smoke.json "$@"

large_commit := "d089093868eba621d618c059b9bb7374dd61c9fe"
large_digest := "db849566d2cc0547bdb9c209da44075a9b6dd1b14b45b1814cadfce8ae44e480"

[private]
[script]
bench-large:
    dir="$PWD/target/bench/large"
    [[ -d "$dir/src" ]] || git worktree add --quiet --detach "$dir/src" {{large_commit}}
    git -C "$dir/src" checkout --quiet --detach {{large_commit}}
    (cd "$dir/src" && RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$dir/src=/microscope" CARGO_TARGET_DIR="$dir/target" cargo build --quiet --bin microscope)
    cp "$dir/target/debug/microscope" "$dir/microscope"
    digest="$(sha256sum "$dir/microscope" | cut -d' ' -f1)"
    if [[ -n "{{large_digest}}" && "$digest" != "{{large_digest}}" ]]; then
        echo "error: the large program's digest is $digest, not {{large_digest}}" >&2
        exit 1
    fi
    echo "$dir/microscope $digest"

[private]
[script]
profile-instructions PROGRAM:
    cargo build --quiet --profile profiling --features tools --bin microscope-tools
    out="$(mktemp)"
    trap 'rm -f "$out"' EXIT
    valgrind --tool=callgrind --callgrind-out-file="$out" ./target/profiling/microscope-tools load "$1" >/dev/null 2>&1
    callgrind_annotate --inclusive=yes "$out" | grep -E 'PROGRAM TOTALS|microscope' | head -80

[private]
[script]
profile-heap PROGRAM:
    cargo build --quiet --profile profiling --features tools,system-alloc --bin microscope-tools
    out="$(mktemp)"
    trap 'rm -f "$out"' EXIT
    valgrind --tool=dhat --dhat-out-file="$out" ./target/profiling/microscope-tools load "$1" >/dev/null 2>&1
    ./target/profiling/microscope-tools heap "$out"

[private]
profile-counters PROGRAM:
    cargo build --quiet --profile profiling --features tools --bin microscope-tools
    perf stat -e instructions:u,cycles:u,cache-references:u,cache-misses:u,branch-misses:u ./target/profiling/microscope-tools load "$1" >/dev/null

[private]
probe-cost COUNT="100000000": build-test-programs
    cargo build --quiet --release --bin microscope
    ./build/test-programs/probes cost {{COUNT}}
    ./target/release/microscope record -o /dev/null -- ./build/test-programs/probes cost-on {{COUNT}} | grep 'a zone'

[private]
[script]
fuzz-replay: build-test-programs
    cargo fuzz build
    for target in $(cargo fuzz list); do
        leaks=1
        if [[ " {{decoding_fuzz_targets}} " == *" $target "* ]]; then leaks=0; fi
        mkdir -p "fuzz/corpus/$target"
        ASAN_OPTIONS="detect_leaks=$leaks" ./scripts/contained.sh cargo fuzz run "$target" -- -runs=0 -detect_leaks="$leaks"
    done

[private]
[script("bash", "-euo", "pipefail")]
uat-vscode DIR="target/uat": build
    PATH="$PWD/target/debug:$PATH" editors/vscode/test/run.sh "$1"
    sed -i "s#$PWD#\${root}#g" "$1"/vscode-*.log

[private]
[script("bash", "-euo", "pipefail")]
uat-nvim NVIM_DAP DIR="target/uat": build
    rm -f "$2"/nvim-*.log
    PATH="$PWD/target/debug:$PATH" nvim --headless --clean -l editors/nvim/uat.lua "$1" "$PWD" "$2"
    sed -i "s#$PWD#\${root}#g" "$2"/nvim-*.log
