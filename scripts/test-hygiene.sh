#!/usr/bin/env bash
# Mechanical guardrails against test-suite bloat and Cargo feature fragmentation:
#   1. No new test file over 2,000 lines (existing exceptions are high-water-marked).
#   2. No banned test-only Cargo features in workspace Cargo.toml manifests.

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

readonly max_lines=2000

# Existing files above max_lines; caps may only shrink, never grow.
declare -A allow_lines=(
    ["crates/microscope-engine/src/backend/linux/tests.rs"]=4464
    ["tests/profiler/syscalls.rs"]=3228
    ["crates/microscope-debuginfo/src/image/tests.rs"]=2836
    ["tests/debugger/values.rs"]=2613
    ["crates/microscope-eval/src/eval/fake.rs"]=2441
    ["tests/debugger/stepping.rs"]=2439
    ["crates/microscope-data/src/analysis/tests.rs"]=2388
    ["tests/debugger/watchpoints.rs"]=2299
    ["tests/debugger/post_mortem.rs"]=2208
    ["crates/microscope-data/src/object/tests.rs"]=2090
)

failed=0

while IFS= read -r file; do
    lines=$(wc -l < "$file")
    limit="${allow_lines[$file]:-$max_lines}"
    if (( lines > limit )); then
        printf 'error: %s has %d lines (limit %d); split or trim instead of appending\n' \
            "$file" "$lines" "$limit" >&2
        failed=1
    fi
done < <(
    find tests -type f -name '*.rs'
    find crates -type f \( -name 'tests.rs' -o -name '*_tests.rs' -o -path '*/tests/*.rs' -o -name 'fake.rs' \)
    find web/test web/e2e -type f \( -name '*.ts' -o -name '*.tsx' \) 2>/dev/null
)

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
