#!/usr/bin/env bash
# Mechanical guardrails against test-suite bloat and Cargo feature fragmentation:
#   1. No new test file over 2,000 lines (existing exceptions are high-water-marked).
#   2. No banned test-only Cargo features in workspace Cargo.toml manifests.
#   3. No direct compile-time `env!("CARGO_BIN_EXE_...")` outside `tests/support/mod.rs`
#      (breaks nextest archive runs on separate CI runners; use `support::microscope_bin()`).

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

readonly max_lines=2000

failed=0

while IFS= read -r file; do
    lines=$(wc -l < "$file")
    if (( lines > max_lines )); then
        printf 'error: %s has %d lines (limit %d); introduce builders, tables, or proptests instead of cloning helpers into an overflow file\n' \
            "$file" "$lines" "$max_lines" >&2
        failed=1
    fi
done < <(
    find tests -type f -name '*.rs'
    find crates -type f \( -name 'tests.rs' -o -name '*_tests.rs' -o -path '*/tests/*.rs' -o -name 'fake.rs' -o -path '*/fake/*.rs' \)
    find web/test web/e2e -type f \( -name '*.ts' -o -name '*.tsx' \) 2>/dev/null
)

bad_bin=$(grep -rn 'env!("CARGO_BIN_EXE_' tests crates src 2>/dev/null | grep -v '^tests/support/mod\.rs:' || true)
if [[ -n "$bad_bin" ]]; then
    printf 'error: direct compile-time env!("CARGO_BIN_EXE_...") breaks nextest archive runs (use support::microscope_bin()):\n%s\n' "$bad_bin" >&2
    failed=1
fi

for manifest in Cargo.toml crates/*/Cargo.toml; do
    bad=$(awk '
        /^\[features\]/ { in_feat = 1; next }
        /^\[/ { in_feat = 0 }
        in_feat && /^[[:space:]]*(fuzzing|loom|ring-lease|bpf-faults|bpf-walk-timing|testing)[[:space:]]*=/ {
            print FILENAME ":" NR ": " $0
        }
    ' "$manifest")
    if [[ -n "$bad" ]]; then
        printf 'error: banned test-only Cargo feature (use a runtime env var or BPF .rodata knob instead):\n%s\n' "$bad" >&2
        failed=1
    fi
done

(( failed == 0 ))
