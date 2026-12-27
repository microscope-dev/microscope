set shell := ["scripts/hermetic.sh", "bash", "--norc", "-euo", "pipefail", "-c"]
set script-interpreter := ["scripts/hermetic.sh", "bash", "--norc", "-euo", "pipefail"]
set positional-arguments := true

max_test_threads := "32"
decoding_fuzz_targets := "elf-symbols dwarf-load gopclntab js-source-map image core-dump perf-records capture chunk telemetry-ingest sql-parse macho-image macho-signature debug-map compact-unwind dyld-cache mach-exception macho-core visual-decode"
js_files := "web/src web/test web/e2e web/*.ts web/*.json editors/vscode"
dev_enroll_key := "mse_nvuwg4tponrw64dffvsgk5rnmvxhe33mnrwwk3tufvvwk6jb2nwhedoh"
miri_seeds := "0..8"
darwin_pure_rust_crates := "microscope-primitives microscope-core microscope-syscalls microscope-sql microscope-expr microscope-view-dsl microscope-visual"

[private]
default: check

# Fast <10s edit loop: diff-scoped fmt, invariant checks, fixture-free crate unit/proptests, and parallel web lint+unit.
[group('core')]
[script]
check *args:
    web_log="$(mktemp)"
    trap 'rm -f "$web_log"' EXIT
    (
        if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
            (cd web && pnpm install --frozen-lockfile --silent)
        fi
        if [[ ! -f web/generated/microscope.wasm ]] || [[ -n "$(find crates/microscope-primitives/src crates/microscope-syscalls/src crates/microscope-capture/src crates/microscope-data/src crates/microscope-wasm/src -newer web/generated/microscope.wasm -print -quit 2>/dev/null)" ]]; then
            unset RUSTFLAGS
            cargo build --quiet --locked -p microscope-wasm --target wasm32-unknown-unknown --profile wasm-dev
            mkdir -p web/generated
            out="target/wasm32-unknown-unknown/wasm-dev/microscope_wasm.wasm"
            cmp -s "$out" web/generated/microscope.wasm 2>/dev/null || cp "$out" web/generated/microscope.wasm
        fi
        mkdir -p web/generated
        cmp -s views/visualizers.wasm web/generated/visualizers.wasm 2>/dev/null || cp views/visualizers.wasm web/generated/visualizers.wasm
        web/node_modules/.bin/oxlint {{ js_files }}
        web/node_modules/.bin/oxfmt --check {{ js_files }}
        (cd web && ./node_modules/.bin/tsc)
        (cd web && ./node_modules/.bin/vitest run --project unit --silent=passed-only)
    ) >"$web_log" 2>&1 &
    web_pid=$!

    rust_rc=0
    set +e
    (
        set -euo pipefail
        mapfile -t changed_rs < <(git status --porcelain -- "*.rs" | awk '$1 !~ /D/ { print $NF }' | while read -r f; do [[ -f "$f" && "$f" != *.gen.rs ]] && printf "%s\n" "$f"; done)
        if (( ${#changed_rs[@]} > 0 )); then
            rustfmt --edition 2024 --check "${changed_rs[@]}"
        fi
        ./scripts/unsafe-sites.sh
        ./scripts/test-sleeps.sh
        ./scripts/arch-hygiene.sh
        ulimit -c 0
        test_threads="$(nproc)"
        if (( test_threads > {{max_test_threads}} )); then test_threads={{max_test_threads}}; fi

        pkg_filter=""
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
                exprs=()
                for pkg in "${!touched_pkgs[@]}"; do
                    exprs+=("package($pkg)")
                done
                IFS='|' pkg_filter="${exprs[*]}"
            fi
        fi

        if [[ -n "$pkg_filter" ]]; then
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" \
                cargo nextest run --profile check --workspace --exclude microscope \
                --test-threads "$test_threads" -E "$pkg_filter" \
                --lib --status-level fail --final-status-level slow --failure-output immediate
            if [[ "$(uname -s)" == Darwin ]]; then
                cargo check --quiet --workspace --lib --bins
            else
                cargo check --quiet --workspace --exclude microscope --lib
            fi
        else
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" XDG_CONFIG_HOME="$PWD/target/test-config" \
                cargo nextest run --profile check --workspace --exclude microscope \
                --test-threads "$test_threads" --lib --status-level fail --final-status-level slow \
                --failure-output immediate "$@"
            if [[ "$(uname -s)" == Darwin ]]; then
                cargo check --quiet --workspace --bins
            fi
        fi
    )
    rust_rc=$?
    set -e

    web_rc=0
    wait "$web_pid" || web_rc=$?
    if (( web_rc != 0 )); then
        echo "=== web check failed ===" >&2
        cat "$web_log" >&2
    fi
    (( rust_rc == 0 && web_rc == 0 ))

# Full pre-push / PR verification: lint, supply chain, integration suite, miri, web tests & e2e, docs.
[group('core')]
[script]
verify:
    just lint
    just test
    just miri
    just web-test
    just web-e2e
    just docs

# Deep stress & nightly gate: verify + CPU-loaded stress, 10k proptests, fuzz replay, miri 8..64, bench-smoke, node-load, BPF.
[group('core')]
[script]
stress:
    just verify
    cargo test --locked -p microscope-cli --lib duckdb_matches_interpreter_on_100k_generated_queries -- --ignored
    ulimit -c 0; MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
        ./scripts/nextest.sh --run-ignored only --test node --test go -E '(binary(node) & test(/^live::live_reads_under_/)) | (binary(go) & test(/_stress$/))'
    MICROSCOPE_E2E_SOAK=1 just web-e2e e2e/soak.spec.ts
    just kind-if-docker
    just props
    just fuzz-replay
    just miri-seeds "8..64"
    just web props
    just stress-load "3"
    just tool bench-smoke
    cargo build --quiet --profile test --bin microscope --bin microscope-tools
    ./target/debug/microscope-tools node-load --microscope target/debug/microscope --files 500 --runs 3
    just audit-bin "debug"
    just test-bpf-if-installed

# Format all Rust and TypeScript/JSON files in place.
[group('core')]
[script]
fmt:
    cargo fmt
    cargo fmt --manifest-path fuzz/Cargo.toml
    cargo fmt --manifest-path sdk/rust-probes/Cargo.toml
    cargo fmt --manifest-path sdk/rust-visualizer/Cargo.toml
    cargo fmt --manifest-path views/visualizers-wasm/Cargo.toml
    mapfile -t changed_fixtures < <(git status --porcelain -- "tests/fixtures/rust/*.rs" | awk '$1 !~ /D/ { print $NF }' | while read -r f; do [[ -f "$f" ]] && printf "%s\n" "$f"; done)
    if (( ${#changed_fixtures[@]} > 0 )); then
        rustfmt --edition 2024 "${changed_fixtures[@]}"
    fi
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
    ulimit -c 0
    test_threads="$(nproc)"
    if (( test_threads > {{max_test_threads}} )); then test_threads={{max_test_threads}}; fi
    if [[ "$(uname -s)" == Darwin ]]; then
        needs_fixtures=1
        has_profile=0
        has_target_selection=0
        for arg in "$@"; do
            if [[ "$arg" == "--lib" ]]; then needs_fixtures=0; fi
            if [[ "$arg" == "--test" || "$arg" == "--tests" || "$arg" == "--all-targets" ]]; then needs_fixtures=1; fi
            if [[ "$arg" == "-P" || "$arg" == "--profile" || "$arg" == --profile=* ]]; then has_profile=1; fi
            if [[ "$arg" == "-p" || "$arg" == "--package" || "$arg" == --package=* || "$arg" == "--workspace" || "$arg" == "--test" || "$arg" == --test=* ]]; then has_target_selection=1; fi
        done
        if (( needs_fixtures )); then
            just build-test-programs
        fi
        profile_args=()
        if (( ! has_profile )); then
            profile_args+=(--profile darwin)
        fi
        if (( $# == 0 )); then
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
                ./scripts/nextest.sh "${profile_args[@]}" --workspace --exclude microscope --lib --tests --test-threads "$test_threads"
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
                ./scripts/nextest.sh "${profile_args[@]}" -p microscope --test interfaces --test dap --test-threads "$test_threads"
            CARGO_TARGET_DIR="$PWD/target/sdk-probes" cargo test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c
        elif (( has_target_selection )); then
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
                ./scripts/nextest.sh "${profile_args[@]}" --test-threads "$test_threads" "$@"
        else
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
                ./scripts/nextest.sh "${profile_args[@]}" --workspace --exclude microscope --lib --tests --test-threads "$test_threads" "$@"
            MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
                ./scripts/nextest.sh "${profile_args[@]}" -p microscope --test interfaces --test dap --test-threads "$test_threads" "$@"
        fi
        exit 0
    fi
    needs_fixtures=1
    for arg in "$@"; do
        if [[ "$arg" == "--lib" ]]; then needs_fixtures=0; fi
        if [[ "$arg" == "--test" || "$arg" == "--tests" || "$arg" == "--all-targets" ]]; then needs_fixtures=1; break; fi
    done
    if (( needs_fixtures )); then
        just cache-warm
    fi
    MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
        ./scripts/nextest.sh --test-threads "$test_threads" "$@"
    if (( $# == 0 )); then
        CARGO_TARGET_DIR="$PWD/target/sdk-probes" cargo test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c
    fi

# Web UI commands: `just web [dev|lint|test|watch|build|preview|e2e|e2e-cloud|props|wasm|wasm-bench] [args]`.
[group('focused')]
[script]
web *ARGS:
    cmd="${1:-dev}"
    if (( $# > 0 )); then shift; fi
    ensure_deps() {
        if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
            (cd web && pnpm install --frozen-lockfile --silent)
        fi
    }
    case "$cmd" in
        dev)        ensure_deps; just wasm wasm-dev; cd web && ./node_modules/.bin/vite --host "${1:-0.0.0.0}" ;;
        lint)       just web-lint ;;
        test)       just web-test "$@" ;;
        watch)      ensure_deps; just wasm wasm-dev; cd web && ./node_modules/.bin/vitest --project unit --project browser ;;
        build)      just web-build ;;
        preview)    just web-build; cd web && ./node_modules/.bin/vite preview --host "${1:-0.0.0.0}" --outDir ../build/web ;;
        e2e)        just web-e2e "$@" ;;
        e2e-cloud)  MICROSCOPE_E2E_SKIP_SERVICES=0 just web-e2e "$@" ;;
        props)      ensure_deps; cd web && PROPTEST_CASES="${1:-10000}" ./node_modules/.bin/vitest run --project unit ;;
        wasm)       just wasm "$@" ;;
        wasm-bench)
            just wasm wasm
            cargo nextest run --cargo-quiet --status-level none --final-status-level none -p microscope-wasm --test parity --run-ignored only
            cd web && ./node_modules/.bin/vitest run --project bench --silent=false
            ;;
        0.0.0.0|127.0.0.1|localhost|*:*)
            ensure_deps; just wasm wasm-dev; cd web && ./node_modules/.bin/vite --host "$cmd" "$@"
            ;;
        *) echo "usage: just web [dev|lint|test|watch|build|preview|e2e|e2e-cloud|props|wasm|wasm-bench]" >&2; exit 2 ;;
    esac

# Run a libFuzzer target (`just fuzz TARGET [args]`) or replay all corpora (`just fuzz replay`).
[group('focused')]
[script]
fuzz *ARGS:
    if (( $# == 0 )); then echo "usage: just fuzz <TARGET|replay> [args...]" >&2; exit 2; fi
    if [[ "$1" == "replay" ]]; then exec just fuzz-replay; fi
    target="$1"; shift
    just build-test-programs
    leaks=1
    [[ " {{decoding_fuzz_targets}} " == *" $target "* ]] && leaks=0
    ASAN_OPTIONS="detect_leaks=$leaks" cargo fuzz run --codegen-units 16 "$target" -- -detect_leaks="$leaks" "$@"

# Developer tools & benchmarks: `just tool <bench|bench-smoke|cache-push|compiler-matrix|overhead|syscall-overhead|snapshot-pause|node-load|chunk-bench|dump|timings|unwind-oracle|probe-cost|profile-instructions|profile-heap|profile-counters|bench-large> [args]`.
[group('focused')]
[script("bash", "-euo", "pipefail")]
tool *ARGS:
    if (( $# == 0 )); then
        echo "usage: just tool <bench|bench-smoke|cache-push|compiler-matrix|overhead|syscall-overhead|snapshot-pause|node-load|chunk-bench|dump|timings|unwind-oracle|probe-cost|profile-instructions|profile-heap|profile-counters|bench-large> [args...]" >&2
        exit 2
    fi
    cmd="$1"; shift
    case "$cmd" in
        cache-push)      exec ./scripts/cache-push.sh ;;
        compiler-matrix)
            if [[ -n "${MICROSCOPE_COMPILER_MATRIX:-}" ]]; then exec ./scripts/compiler-matrix.sh "$@"; fi
            command -v nix >/dev/null 2>&1 || export PATH="$PATH:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:${HOME}/.nix-profile/bin"
            MICROSCOPE_SHELL=compiler-matrix exec ./scripts/dev.sh --command ./scripts/compiler-matrix.sh "$@"
            ;;
        bench|overhead|snapshot-pause)
            exec ./scripts/hermetic.sh bash --norc -euo pipefail -c '
                just build-test-programs
                cargo build --quiet --release --bin microscope-tools
                ./scripts/contained.sh ./target/release/microscope-tools "$@"
            ' _ "$cmd" "$@"
            ;;
        node-load)
            exec ./scripts/hermetic.sh bash --norc -euo pipefail -c '
                cargo build --quiet --release --bin microscope --bin microscope-tools
                ./target/release/microscope-tools "$@"
            ' _ "$cmd" "$@"
            ;;
        chunk-bench|unwind-oracle)
            exec ./scripts/hermetic.sh bash --norc -euo pipefail -c '
                cargo build --quiet --release --bin microscope-tools
                ./target/release/microscope-tools "$@"
            ' _ "$cmd" "$@"
            ;;
        dump|timings)
            exec ./scripts/hermetic.sh cargo run --quiet --profile test --bin microscope-tools -- "$cmd" "$@"
            ;;
        bench-smoke)
            exec ./scripts/hermetic.sh bash --norc -euo pipefail -c '
                cargo build --quiet --profile test --bin microscope-tools
                ./scripts/contained.sh ./target/debug/microscope-tools bench-smoke --corpus "$MICROSCOPE_BENCH_CORPUS" --budgets bench/smoke.json "$@"
            ' _ "$@"
            ;;
        syscall-overhead)
            exec ./scripts/hermetic.sh bash --norc -euo pipefail -c '
                launcher="${1:-/run/wrappers/bin/microscope-bpf}"; (( $# > 0 )) && shift
                just build-test-programs
                cargo build --quiet --release --bin microscope --bin microscope-tools
                ./scripts/contained.sh ./target/release/microscope-tools syscall-overhead --launcher "$launcher" "$@"
            ' _ "$@"
            ;;
        probe-cost)
            exec ./scripts/hermetic.sh bash --norc -euo pipefail -c '
                count="${1:-100000000}"
                just build-test-programs
                cargo build --quiet --release --bin microscope
                ./build/test-programs/probes cost "$count"
                ./target/release/microscope record -o /dev/null -- ./build/test-programs/probes cost-on "$count" | grep "a zone"
            ' _ "$@"
            ;;
        profile-instructions|profile-heap|profile-counters|bench-large)
            exec just "$cmd" "$@"
            ;;
        *) echo "unknown tool subcommand: $cmd" >&2; exit 2 ;;
    esac

# Run a real checkout through the dev agent and open a hot-reloading dashboard. Start services' dependencies with `just up` first.
[group('web')]
[script("bash", "-euo", "pipefail")]
checkout-example ADDRESS="127.0.0.1:7329":
    scripts/hermetic.sh bash --norc -euo pipefail -c '
        if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
            (cd web && pnpm install --frozen-lockfile --silent)
        fi
        just wasm wasm-dev
        cargo build --quiet --profile test --bin microscope
    '
    just --working-directory ../services --justfile ../services/justfile build
    exec scripts/hermetic.sh python3 -u scripts/checkout-hosted.py --serve "$1"

# --- Internal & CI compatibility recipes ---

[private]
[script("bash")]
install-hooks:
    git config core.hooksPath .githooks

[private]
[script("bash", "-euo", "pipefail")]
cache-push:
    exec ./scripts/cache-push.sh

[private]
build-test-programs:
    python3 ./scripts/build_fixtures.py

[private]
build-container PROFILE="release" *ARGS: web-build
    ./scripts/build-container.sh "$@"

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
    readelf -h "$binary" | grep -q 'Type:[[:space:]]*DYN' || { echo "error: $binary is not PIE" >&2; exit 1; }
    ! (readelf -lW "$binary" | grep -q INTERP || readelf -dW "$binary" | grep -q NEEDED) || { echo "error: $binary links dynamically" >&2; exit 1; }
    echo "$binary (static-PIE, musl $MICROSCOPE_MUSL_VERSION)"

# Build a stripped, signed release binary on macOS arm64 and audit that only Apple system dylibs are linked.
[group('core')]
[script]
build-release-macos *ARGS: web-build
    if [[ "$(uname -s)" != Darwin ]]; then
        echo "error: build-release-macos must run on macOS" >&2
        exit 1
    fi
    static_dir="$PWD/target/duckdb-static"
    static_lib="$static_dir/libduckdb_static.a"
    if [[ ! -f "$static_lib" || "$DUCKDB_LIB_DIR/libduckdb_static.a" -nt "$static_lib" ]]; then
        mkdir -p "$static_dir"
        llvm-libtool-darwin -static -o "$static_lib" \
            "$DUCKDB_LIB_DIR/libduckdb_static.a" \
            "$DUCKDB_LIB_DIR/libduckdb_generated_extension_loader.a" \
            "$DUCKDB_LIB_DIR"/lib*_extension.a
    fi
    export DUCKDB_STATIC=1
    export DUCKDB_LIB_DIR="$static_dir"
    cargo build --release --locked --bin microscope "$@"
    binary="target/release/microscope"
    while IFS= read -r nix_iconv; do
        [[ -n "$nix_iconv" ]] && llvm-install-name-tool -change "$nix_iconv" /usr/lib/libiconv.2.dylib "$binary"
    done < <(llvm-objdump --macho --dylibs-used "$binary" | awk '/\/nix\/store\/.*\/libiconv\.2\.dylib/ { print $1 }')
    llvm-strip -x "$binary"
    sign_args=(--debugger --hardened)
    if [[ -n "${APPLE_DEVELOPER_ID_APP:-}" ]]; then
        sign_args+=(--identity "$APPLE_DEVELOPER_ID_APP")
    fi
    ./scripts/sign.sh "${sign_args[@]}" "$binary"
    bad_dylibs="$(
        llvm-objdump --macho --dylibs-used "$binary" \
            | tail -n +2 \
            | awk '{ print $1 }' \
            | grep -Ev '^(/usr/lib/|/System/Library/Frameworks/)' || true
    )"
    if [[ -n "$bad_dylibs" ]]; then
        echo "error: $binary links non-system dylibs:" >&2
        printf '%s\n' "$bad_dylibs" >&2
        exit 1
    fi
    echo "$binary (aarch64-apple-darwin release, signed, Apple-system dylibs only)"

[private]
audit-bin PROFILE="release": (build-static PROFILE)
    cargo audit --db "$(./scripts/advisory-db.sh)" --no-fetch --deny warnings \
        --ignore RUSTSEC-2026-0367 --ignore RUSTSEC-2026-0368 --ignore RUSTSEC-2026-0369 --ignore RUSTSEC-2026-0429 \
        bin --max-binary-size 4294967296 "target/x86_64-unknown-linux-musl/$1/microscope"

[private]
[script]
lint:
    ./scripts/advisory-db.sh >/dev/null
    cargo fetch --locked --quiet
    cargo deny --frozen --config deny.toml check -D warnings
    for manifest in fuzz/Cargo.toml sdk/rust/Cargo.toml sdk/rust-probes/Cargo.toml sdk/rust-visualizer/Cargo.toml; do
        cargo fetch --locked --quiet --manifest-path "$manifest"
        cargo deny --frozen --manifest-path "$manifest" --config deny.toml check -D warnings \
            --allow advisory-not-detected --allow unmatched-skip --allow unnecessary-skip --allow unused-wrapper
    done
    cargo vet --locked
    ./scripts/unsafe-sites.sh
    ./scripts/test-sleeps.sh
    ./scripts/test-hygiene.sh
    ./scripts/arch-hygiene.sh
    cargo fmt --check
    if [[ "$(uname -s)" == Darwin ]]; then
        cargo clippy --workspace --exclude microscope --all-targets -- -D warnings
        cargo clippy -p microscope --lib --bins --test interfaces --test dap -- -D warnings
    else
        cargo clippy --all-targets --all-features -- -D warnings
    fi
    env -u RUSTFLAGS cargo clippy --quiet -p microscope-primitives -p microscope-syscalls -p microscope-capture -p microscope-data -p microscope-wasm --target wasm32-unknown-unknown -- -D warnings
    if [[ "$(uname -s)" == Linux ]]; then
        darwin_args=()
        for pkg in {{darwin_pure_rust_crates}}; do
            darwin_args+=(-p "$pkg")
        done
        env -u RUSTFLAGS cargo check --quiet "${darwin_args[@]}" --target aarch64-apple-darwin --lib
        CARGO_TARGET_DIR="$PWD/target/sdk-probes" env -u RUSTFLAGS cargo check --quiet --manifest-path sdk/rust-probes/Cargo.toml --target aarch64-apple-darwin --lib
    fi
    cargo check --quiet --manifest-path fuzz/Cargo.toml
    cargo fmt --check --manifest-path sdk/rust-probes/Cargo.toml
    CARGO_TARGET_DIR="$PWD/target/sdk-probes" cargo clippy --quiet --manifest-path sdk/rust-probes/Cargo.toml --all-targets --features c -- -D warnings
    cargo fmt --check --manifest-path sdk/rust-visualizer/Cargo.toml
    env -u RUSTFLAGS cargo clippy --quiet --manifest-path sdk/rust-visualizer/Cargo.toml --target wasm32-unknown-unknown -- -D warnings
    cargo fmt --check --manifest-path views/visualizers-wasm/Cargo.toml
    env -u RUSTFLAGS cargo clippy --quiet --manifest-path views/visualizers-wasm/Cargo.toml --target wasm32-unknown-unknown -- -D warnings

[private]
props CASES="10000" *ARGS: cache-warm
    ulimit -c 0; test_threads="$(nproc)"; if (( test_threads > {{max_test_threads}} )); then test_threads={{max_test_threads}}; fi; PROPTEST_CASES="$1" MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" ./scripts/nextest.sh --profile props --test-threads "$test_threads" --lib --bins "${@:2}"

[private]
[script]
test-bpf LAUNCHER="/run/wrappers/bin/microscope-bpf" *ARGS: build-test-programs
    if [[ ! -x "$1" ]]; then
        echo "error: $1 is missing. Import microscope's nixosModules.microscope-bpf or pass LAUNCHER." >&2
        exit 1
    fi
    ulimit -c 0
    MICROSCOPE_BPF_LAUNCHER="$1" MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
        ./scripts/nextest.sh --run-ignored only --test profiler --test python --test node -E 'test(/(^|::)bpf::/) | (binary(profiler) & test(/^profiler_kernel::/))' "${@:2}"

[private]
[script]
test-bpf-if-installed LAUNCHER="/run/wrappers/bin/microscope-bpf":
    if [[ ! -x "$1" ]]; then
        echo "WARNING: BPF engine tests SKIPPED ($1 missing)." >&2
        exit 0
    fi
    just test-bpf "$1"

[private]
[script]
kind-if-docker:
    if ! command -v docker >/dev/null 2>&1 || ! docker info >/dev/null 2>&1; then
        echo "WARNING: kind integration test SKIPPED (docker unavailable)." >&2
        exit 0
    fi
    ./scripts/kind.sh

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
    MIRIFLAGS="-Zmiri-strict-provenance" cargo miri test --quiet -p microscope-infra --test miri --test miri_global_allocator -- --skip concurrent "$@"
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
    cargo miri test --quiet -p microscope-infra --test miri --test miri_global_allocator -- concurrent "${filters[@]}" 2>&1 >/dev/null | seeds
    export CARGO_TARGET_DIR="$PWD/target/miri/sdk-probes"
    cargo miri test --quiet --manifest-path sdk/rust-probes/Cargo.toml --features c --lib -- concurrent "${filters[@]}" 2>&1 >/dev/null | seeds

[private]
[script]
cache-warm: build-test-programs
    cargo build --quiet --profile test --bin microscope-tools
    ./scripts/contained.sh ./target/debug/microscope-tools --cache target/image-cache warm build/test-programs

[private]
[script]
stress-load COUNT="3" *ARGS: build-test-programs
    unset _PYTHON_SYSCONFIGDATA_NAME
    cargo nextest run --no-run
    cpus="$(lscpu -p=CORE,SOCKET | grep -v '^#' | sort -u | wc -l)"
    ulimit -c 0
    if (( cpus <= 4 )); then
        cpu_quota="$(( cpus * 75 ))%"
        test_threads="$(( cpus + (cpus + 1) / 2 ))"
        burner_count=1
    else
        cpu_quota="$(( cpus * 50 ))%"
        test_threads="$(( cpus * 2 ))"
        burner_count="$(( cpus / 2 ))"
    fi
    if command -v systemd-run >/dev/null 2>&1 && systemd-run --user --scope -p "CPUQuota=$cpu_quota" -- true >/dev/null 2>&1; then
        export MICROSCOPE_CPU_QUOTA="$cpu_quota"
        mode="systemd"
    else
        burners=()
        trap 'kill "${burners[@]}" 2>/dev/null || true' EXIT
        for (( i = 0; i < burner_count; i++ )); do (while :; do :; done) & burners+=($!); done
        mode="burners($burner_count)"
    fi
    echo "[stress-load] cpus=$cpus quota=$cpu_quota threads=$test_threads mode=$mode"
    MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" \
        MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
        ./scripts/contained.sh setarch "$(uname -m)" \
        cargo nextest run --profile stress --test-threads "$test_threads" --stress-count "$1" "${@:2}"
    if (( ${SOAK_MINUTES:-0} > 0 )); then
        MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache" \
            MICROSCOPE_SOAK_SECONDS="$(( SOAK_MINUTES * 60 ))" \
            MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config" \
            ./scripts/contained.sh setarch "$(uname -m)" \
            cargo nextest run --profile soak --no-capture --run-ignored only --test tokio -E 'test(=soak::soak)'
    fi

[private]
[script]
agent-dev PROFILE="test" SERVER="http://127.0.0.1:3000" LAUNCHER="/run/wrappers/bin/microscope-bpf":
    cargo build --quiet --profile "$1" --bin microscope
    dir="$([[ "$1" == test ]] && echo debug || echo "$1")"
    export MICROSCOPE_ENROLL="${2%%://*}://{{dev_enroll_key}}@${2#*://}"
    export MICROSCOPE_STATE_DIR="$PWD/target/agent-dev" MICROSCOPE_CLOUD_METADATA=false
    export MICROSCOPE_RECORD_PROCESS="${MICROSCOPE_RECORD_PROCESS:-microscope-services}"
    export MICROSCOPE_RECORD_SERVICE="${MICROSCOPE_RECORD_SERVICE:-microscope-services}"
    export MICROSCOPE_RECORD_PROJECT="${MICROSCOPE_RECORD_PROJECT:-services}"
    export MICROSCOPE_RECORD_POST_MS="${MICROSCOPE_RECORD_POST_MS:-5000}"
    launcher=()
    [[ -x "$3" ]] && launcher=("$3")
    exec "${launcher[@]}" "./target/$dir/microscope" agent run --config "${MICROSCOPE_DEV_AGENT_CONFIG:-/dev/null}"

[private]
[script]
visualizers-wasm:
    RUSTFLAGS="--remap-path-prefix=$(pwd -P)=/microscope" cargo build --quiet --locked --manifest-path views/visualizers-wasm/Cargo.toml --target wasm32-unknown-unknown --release
    out="views/visualizers-wasm/target/wasm32-unknown-unknown/release/microscope_builtins_wasm.wasm"
    cmp -s "$out" views/visualizers.wasm 2>/dev/null || cp "$out" views/visualizers.wasm
    mkdir -p web/generated
    cmp -s views/visualizers.wasm web/generated/visualizers.wasm 2>/dev/null || cp views/visualizers.wasm web/generated/visualizers.wasm

[private]
[script]
wasm PROFILE="wasm":
    unset RUSTFLAGS
    cargo build --quiet --locked -p microscope-wasm --target wasm32-unknown-unknown --profile "$1"
    mkdir -p web/generated
    out="target/wasm32-unknown-unknown/$1/microscope_wasm.wasm"
    cmp -s "$out" web/generated/microscope.wasm 2>/dev/null || cp "$out" web/generated/microscope.wasm
    cmp -s views/visualizers.wasm web/generated/visualizers.wasm 2>/dev/null || cp views/visualizers.wasm web/generated/visualizers.wasm

[private]
[script]
web-build: (wasm "wasm")
    if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
        (cd web && pnpm install --frozen-lockfile --silent)
    fi
    cd web && ./node_modules/.bin/vite build --logLevel warn --outDir ../build/web --emptyOutDir

[private]
[script]
web-lint:
    if [[ ! -f web/node_modules/.modules.yaml || web/pnpm-lock.yaml -nt web/node_modules/.modules.yaml ]]; then
        (cd web && pnpm install --frozen-lockfile --silent)
    fi
    web/node_modules/.bin/oxlint {{ js_files }}
    web/node_modules/.bin/oxfmt --check {{ js_files }}
    cd web && ./node_modules/.bin/tsc

[private]
[script]
web-test *ARGS: web-lint (wasm "wasm-dev")
    if (( $# == 0 )); then
        cd web && ./node_modules/.bin/vitest run --project unit --project browser
    else
        cd web && ./node_modules/.bin/vitest run "$@"
    fi

[private]
[script]
web-e2e *ARGS: web-build
    cargo build --quiet --profile test --bin microscope
    if [[ "$(uname -s)" == Darwin ]]; then
        ./scripts/sign.sh --debugger ./target/debug/microscope >/dev/null
    fi
    node web/bundle-size.ts
    export MICROSCOPE_E2E_SKIP_SERVICES="${MICROSCOPE_E2E_SKIP_SERVICES:-1}"
    if [[ "$(uname -s)" == Darwin ]] && (( $# == 0 )); then
        cd web && ./node_modules/.bin/playwright test e2e/audit-checks.spec.ts e2e/dashboards.spec.ts e2e/dock.spec.ts
    else
        cd web && ./node_modules/.bin/playwright test "$@"
    fi

# Docs site: build (default) or dev (local server with hot reload).
[group('focused')]
[script]
docs CMD="build" *ARGS:
    case "$1" in
        build|dev) ;;
        *) echo "usage: just docs [build|dev] [ARGS...]" >&2; exit 2 ;;
    esac
    if [[ ! -f docs/node_modules/.modules.yaml || docs/pnpm-lock.yaml -nt docs/node_modules/.modules.yaml ]]; then
        (cd docs && pnpm install --frozen-lockfile --silent)
    fi
    cd docs && exec ./node_modules/.bin/vitepress "$1" . "${@:2}"

[private]
[script]
fuzz-replay: build-test-programs
    cargo fuzz build --codegen-units 16
    for target in $(cargo fuzz list); do
        leaks=1
        [[ " {{decoding_fuzz_targets}} " == *" $target "* ]] && leaks=0
        mkdir -p "fuzz/corpus/$target"
        ASAN_OPTIONS="detect_leaks=$leaks" ./scripts/contained.sh cargo fuzz run --codegen-units 16 "$target" -- -runs=0 -detect_leaks="$leaks"
    done

[private]
[script]
fuzz-nightly SECONDS="30": build-test-programs
    cargo fuzz build --codegen-units 16
    for target in $(cargo fuzz list); do
        leaks=1
        [[ " {{decoding_fuzz_targets}} " == *" $target "* ]] && leaks=0
        mkdir -p "fuzz/corpus/$target"
        ASAN_OPTIONS="detect_leaks=$leaks" ./scripts/contained.sh cargo fuzz run --codegen-units 16 "$target" -- -max_total_time="$1" -detect_leaks="$leaks"
    done

[private]
[script]
profile-instructions PROGRAM:
    cargo build --quiet --profile profiling --bin microscope-tools
    out="$(mktemp)"
    trap 'rm -f "$out"' EXIT
    valgrind --tool=callgrind --callgrind-out-file="$out" ./target/profiling/microscope-tools load "$1" >/dev/null 2>&1
    callgrind_annotate --inclusive=yes "$out" | grep -E 'PROGRAM TOTALS|microscope' | head -80

[private]
[script]
profile-heap PROGRAM:
    cargo build --quiet --profile profiling --features system-alloc --bin microscope-tools
    out="$(mktemp)"
    trap 'rm -f "$out"' EXIT
    valgrind --tool=dhat --dhat-out-file="$out" ./target/profiling/microscope-tools load "$1" >/dev/null 2>&1
    ./target/profiling/microscope-tools heap "$out"

[private]
profile-counters PROGRAM:
    cargo build --quiet --profile profiling --bin microscope-tools
    perf stat -e instructions:u,cycles:u,cache-references:u,cache-misses:u,branch-misses:u ./target/profiling/microscope-tools load "$1" >/dev/null

[private]
[script]
bench-large:
    large_commit="d089093868eba621d618c059b9bb7374dd61c9fe"
    large_digest="db849566d2cc0547bdb9c209da44075a9b6dd1b14b45b1814cadfce8ae44e480"
    dir="$PWD/target/bench/large"
    [[ -d "$dir/src" ]] || git worktree add --quiet --detach "$dir/src" "$large_commit"
    git -C "$dir/src" checkout --quiet --detach "$large_commit"
    (cd "$dir/src" && RUSTFLAGS="$RUSTFLAGS --remap-path-prefix=$dir/src=/microscope" CARGO_TARGET_DIR="$dir/target" cargo build --quiet --bin microscope)
    cp "$dir/target/debug/microscope" "$dir/microscope"
    digest="$(sha256sum "$dir/microscope" | cut -d' ' -f1)"
    [[ "$digest" == "$large_digest" ]] || { echo "error: large digest is $digest, not $large_digest" >&2; exit 1; }
    echo "$dir/microscope $digest"

[private]
[script("bash", "-euo", "pipefail")]
uat-vscode DIR="target/uat": build-test-programs
    cargo build --profile test
    PATH="$PWD/target/debug:$PATH" editors/vscode/test/run.sh "$1"
    sed -i "s#$PWD#\${root}#g" "$1"/vscode-*.log

[private]
[script("bash", "-euo", "pipefail")]
uat-nvim NVIM_DAP DIR="target/uat": build-test-programs
    cargo build --profile test
    rm -f "$2"/nvim-*.log
    PATH="$PWD/target/debug:$PATH" nvim --headless --clean -l editors/nvim/uat.lua "$1" "$PWD" "$2"
    sed -i "s#$PWD#\${root}#g" "$2"/nvim-*.log
