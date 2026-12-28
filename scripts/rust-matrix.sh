#!/usr/bin/env bash
# Runs the Tokio tests on programs from the oldest and the newest Rust and Tokio we support.
# Leaves those programs in build/test-programs, where the next `just test` replaces them.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# As `test_env` in the justfile.
export MIMALLOC_ALLOW_THP=0 MICROSCOPE_CACHE_DIR="$PWD/target/image-cache"
export MICROSCOPE_RING_LEASE_DIR="$PWD/target/ring-lease" XDG_CONFIG_HOME="$PWD/target/test-config"

failed=0
for rust in $MICROSCOPE_RUST_MATRIX; do
    version="$("$rust/bin/rustc" --version)"
    echo "$version"

    # One program asks for the old symbol names, which only nightly Rust allows.
    RUSTC="$rust/bin/rustc" RUSTC_BOOTSTRAP=1 python3 scripts/build_fixtures.py tokio
    if ! grep -qaF "rustc version ${version#rustc }" build/test-programs/tokio-workers-o0; then
        echo "error: the programs are from another compiler" >&2
        exit 1
    fi

    ./scripts/nextest.sh --test tokio --no-fail-fast "$@" || failed=1
done
exit "$failed"
