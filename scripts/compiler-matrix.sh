#!/usr/bin/env bash
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

quick=0
compilers_override=""
jobs="$(nproc)"
if (( jobs > 16 )); then jobs=16; fi
profile="test"

usage() {
    cat >&2 <<'EOF'
usage: scripts/compiler-matrix.sh [--compilers c1,c2,...] [--quick] [--jobs N] [--profile test|release]

Compiles representative C and C++ fixtures across GCC/Clang versions and DWARF/optimization
profiles, then validates `microscope-tools dump` and `microscope-tools unwind-oracle`
(asserting 0 bad unwind steps) on every cell in the matrix.
EOF
    exit 2
}

while (( $# > 0 )); do
    case "$1" in
        --compilers)
            shift
            [[ $# -gt 0 ]] || usage
            compilers_override="$1"
            shift
            ;;
        --quick)
            quick=1
            shift
            ;;
        --jobs|-j)
            shift
            [[ $# -gt 0 ]] || usage
            jobs="$1"
            shift
            ;;
        --profile)
            shift
            [[ $# -gt 0 ]] || usage
            profile="$1"
            shift
            ;;
        -h|--help)
            usage
            ;;
        *)
            usage
            ;;
    esac
done

declare -a compilers=()
if [[ -n "$compilers_override" ]]; then
    IFS=',' read -r -a compilers <<< "$compilers_override"
elif [[ -n "${MICROSCOPE_COMPILER_MATRIX:-}" ]]; then
    IFS=',' read -r -a compilers <<< "$MICROSCOPE_COMPILER_MATRIX"
else
    for candidate in gcc-13 gcc-14 gcc-15 gcc-16 clang-18 clang-19 clang-20 clang-21 clang-22; do
        if command -v "$candidate" >/dev/null 2>&1; then
            compilers+=("$candidate")
        fi
    done
    if (( ${#compilers[@]} == 0 )); then
        for candidate in gcc clang; do
            if command -v "$candidate" >/dev/null 2>&1; then
                compilers+=("$candidate")
            fi
        done
    fi
fi

if (( ${#compilers[@]} == 0 )); then
    echo "error: no C/C++ compilers found in PATH (enter \`MICROSCOPE_SHELL=compiler-matrix just dev\`)" >&2
    exit 1
fi

for cc in "${compilers[@]}"; do
    if ! command -v "$cc" >/dev/null 2>&1; then
        echo "error: compiler not found in PATH: $cc" >&2
        exit 1
    fi
done

declare -a flag_names=()
declare -a flag_values=()
if (( quick )); then
    flag_names=("O0-dwarf4" "O2-dwarf5-split")
    flag_values=("-O0 -gdwarf-4" "-O2 -gdwarf-5 -gsplit-dwarf")
else
    flag_names=("O0-dwarf4" "O2-dwarf4" "O2-dwarf5" "O2-dwarf5-split" "O2-dwarf4-no-fp")
    flag_values=(
        "-O0 -gdwarf-4"
        "-O2 -gdwarf-4"
        "-O2 -gdwarf-5"
        "-O2 -gdwarf-5 -gsplit-dwarf"
        "-O2 -gdwarf-4 -fomit-frame-pointer"
    )
fi

case "$profile" in
    test)
        cargo build --quiet --profile test --features tools --bin microscope-tools
        tools_bin="$repo/target/debug/microscope-tools"
        ;;
    release)
        cargo build --quiet --release --features tools --bin microscope-tools
        tools_bin="$repo/target/release/microscope-tools"
        ;;
    *)
        echo "error: --profile must be 'test' or 'release', got '$profile'" >&2
        exit 2
        ;;
esac

work_dir="$(mktemp -d)"
trap 'rm -rf "$work_dir"' EXIT

cxx_for() {
    case "$1" in
        gcc-*)   printf 'g++-%s\n' "${1#gcc-}" ;;
        gcc)     printf 'g++\n' ;;
        clang-*) printf 'clang++-%s\n' "${1#clang-}" ;;
        clang)   printf 'clang++\n' ;;
        *)       printf '%s++\n' "$1" ;;
    esac
}

run_cell() {
    local cc="$1"
    local cxx="$2"
    local profile_name="$3"
    local flags="$4"
    local cell_id="${cc}__${profile_name}"
    local cell_dir="$work_dir/$cell_id"
    local log="$work_dir/${cell_id}.log"
    local result="$work_dir/${cell_id}.result"
    mkdir -p "$cell_dir"

    local started ended elapsed rc=0
    started="$(date +%s)"

    (
        set -euo pipefail
        cd "$cell_dir"
        # shellcheck disable=SC2086
        "$cc" $flags "$repo/tests/fixtures/c/unwind.c" -o unwind
        # shellcheck disable=SC2086
        "$cc" $flags "$repo/tests/fixtures/c/inline.c" -o inline
        # shellcheck disable=SC2086
        "$cxx" -std=c++20 $flags "$repo/tests/fixtures/cpp/records.cpp" -o records
        # shellcheck disable=SC2086
        "$cxx" -std=c++20 $flags "$repo/tests/fixtures/cpp/templates.cpp" -o templates

        # 1. Execute every compiled fixture to confirm toolchain runtime sanity.
        ./unwind
        ./inline
        ./records
        ./templates

        # 2. Verify full DWARF/ELF debug-info load and canonical dump on all 4 binaries.
        "$tools_bin" dump ./unwind --output unwind.dump
        grep -q 'deepest' unwind.dump
        grep -q 'middle' unwind.dump
        grep -q 'outer' unwind.dump

        "$tools_bin" dump ./inline --output inline.dump
        grep -q 'caller' inline.dump
        grep -q 'leaf' inline.dump

        "$tools_bin" dump ./records --output records.dump
        grep -q 'inspect_records' records.dump

        "$tools_bin" dump ./templates --output templates.dump
        grep -q 'templates_target' templates.dump

        # 3. Single-step unwind oracle: assert 0 bad steps across live, sample, and copy-cfi.
        oracle_out="$("$tools_bin" unwind-oracle ./unwind --copies 16384 --examples 1)"
        printf '%s\n' "$oracle_out"
        checked_paths=0
        while IFS= read -r line; do
            if [[ "$line" =~ ^==\ ([^:]+):\ ([0-9]+)\ bad\ steps ]]; then
                checked_paths=$((checked_paths + 1))
                if (( BASH_REMATCH[2] != 0 )); then
                    echo "FAIL: unwind-oracle reported ${BASH_REMATCH[2]} bad steps on ${BASH_REMATCH[1]} for $cc ($profile_name)"
                    exit 1
                fi
            fi
        done <<< "$oracle_out"
        if (( checked_paths < 3 )); then
            echo "FAIL: expected >=3 unwind-oracle paths, saw $checked_paths"
            exit 1
        fi

        # Also check inline-heavy binary under unwind-oracle on optimized DWARF profiles.
        if [[ "$profile_name" == "O2-dwarf5" || "$profile_name" == "O2-dwarf4-no-fp" ]]; then
            oracle_out="$("$tools_bin" unwind-oracle ./inline --copies 16384 --examples 1)"
            printf '%s\n' "$oracle_out"
            checked_paths=0
            while IFS= read -r line; do
                if [[ "$line" =~ ^==\ ([^:]+):\ ([0-9]+)\ bad\ steps ]]; then
                    checked_paths=$((checked_paths + 1))
                    if (( BASH_REMATCH[2] != 0 )); then
                        echo "FAIL: inline unwind-oracle reported ${BASH_REMATCH[2]} bad steps on ${BASH_REMATCH[1]} for $cc ($profile_name)"
                        exit 1
                    fi
                fi
            done <<< "$oracle_out"
            if (( checked_paths < 3 )); then
                echo "FAIL: expected >=3 inline unwind-oracle paths, saw $checked_paths"
                exit 1
            fi
        fi
    ) >"$log" 2>&1 || rc=$?
    ended="$(date +%s)"
    elapsed=$((ended - started))
    if (( rc == 0 )); then
        printf 'PASS\t%s\t%s\t%ss\n' "$cc" "$profile_name" "$elapsed" >"$result"
    else
        printf 'FAIL\t%s\t%s\t%ss\n' "$cc" "$profile_name" "$elapsed" >"$result"
    fi
    return "$rc"
}

echo "Running compiler matrix (${#compilers[@]} compilers x ${#flag_names[@]} profiles = $(( ${#compilers[@]} * ${#flag_names[@]} )) cells, jobs=$jobs)..."
for cc in "${compilers[@]}"; do
    printf '  %-10s %s\n' "$cc" "$("$cc" --version | head -1)"
done

declare -a pids=()
declare -a cell_ids=()
running=0

for cc in "${compilers[@]}"; do
    cxx="$(cxx_for "$cc")"
    for i in "${!flag_names[@]}"; do
        profile_name="${flag_names[$i]}"
        flags="${flag_values[$i]}"
        cell_ids+=("${cc}__${profile_name}")
        run_cell "$cc" "$cxx" "$profile_name" "$flags" &
        pids+=("$!")
        running=$((running + 1))
        if (( running >= jobs )); then
            wait -n || true
            running=$((running - 1))
        fi
    done
done

for pid in "${pids[@]}"; do
    wait "$pid" || true
done

echo
printf '%-10s %-18s %-6s %s\n' "COMPILER" "PROFILE" "STATUS" "TIME"
printf '%-10s %-18s %-6s %s\n' "--------" "-------" "------" "----"

passed=0
failed=0
for cell_id in "${cell_ids[@]}"; do
    if [[ -f "$work_dir/${cell_id}.result" ]]; then
        IFS=$'\t' read -r status cc profile_name elapsed < "$work_dir/${cell_id}.result"
        printf '%-10s %-18s %-6s %s\n' "$cc" "$profile_name" "$status" "$elapsed"
        if [[ "$status" == "PASS" ]]; then
            passed=$((passed + 1))
        else
            failed=$((failed + 1))
        fi
    else
        printf '%-10s %-18s %-6s %s\n' "$cell_id" "-" "FAIL" "-"
        failed=$((failed + 1))
    fi
done

echo
echo "Summary: $passed passed, $failed failed ($((passed + failed)) total cells)."

if (( failed > 0 )); then
    echo
    echo "=== Failure logs ===" >&2
    for cell_id in "${cell_ids[@]}"; do
        if [[ ! -f "$work_dir/${cell_id}.result" ]] || grep -q '^FAIL' "$work_dir/${cell_id}.result"; then
            echo "--- $cell_id ---" >&2
            [[ -f "$work_dir/${cell_id}.log" ]] && cat "$work_dir/${cell_id}.log" >&2
        fi
    done
    exit 1
fi
