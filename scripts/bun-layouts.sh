#!/usr/bin/env bash
# Generates crates/microscope-lang-bun/src/extract/layouts.gen.rs from the
# pinned Bun + WebKit headers in $MICROSCOPE_BUN_HEADERS (and optionally merges
# or appends entries for a specific header directory via --dir).

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source_file="$root/scripts/bun-layouts.cpp"

usage() {
    echo "usage: $0 [--output PATH] [--dir HEADER_DIR --version VER --commit SHA --arch X86_64|Aarch64]" >&2
    exit 2
}

output="$root/crates/microscope-lang-bun/src/extract/layouts.gen.rs"
single_dir=""
single_ver=""
single_commit=""
single_arch=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --output) output="$2"; shift 2 ;;
        --dir) single_dir="$2"; shift 2 ;;
        --version) single_ver="$2"; shift 2 ;;
        --commit) single_commit="$2"; shift 2 ;;
        --arch) single_arch="$2"; shift 2 ;;
        *) usage ;;
    esac
done

host_arch="$(uname -m)"
case "$host_arch" in
    x86_64|amd64) host_suffix="x86_64-linux"; host_enum="X86_64" ;;
    arm64|aarch64) host_suffix="aarch64-darwin"; host_enum="Aarch64" ;;
    *) echo "unsupported host arch: $host_arch" >&2; exit 1 ;;
esac

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# Stub headers required only to parse Bun's ZigSourceProvider.h standalone.
stubs="$tmp/stubs"
mkdir -p "$stubs"
cat > "$stubs/headers.h" <<'EOF'
#pragma once
#include <cstdint>
#include <memory>
struct bun_ModuleInfoDeserialized {};
struct ModuleInfoStub {
    operator bun_ModuleInfoDeserialized*() const { return nullptr; }
    operator std::unique_ptr<bun_ModuleInfoDeserialized>() const { return nullptr; }
    ModuleInfoStub& operator=(std::nullptr_t) { return *this; }
};
struct ResolvedSource {
    ModuleInfoStub module_info;
    uint32_t tag;
    bool already_bundled;
    bool depends_on_more_than_source;
    bool is_static;
};
EOF
cat > "$stubs/root.h" <<'EOF'
#pragma once
#include <wtf/text/WTFString.h>
#include <wtf/text/StringView.h>
#include <wtf/text/TextPosition.h>
using WTF::String;
using WTF::StringView;
using WTF::TextPosition;
#ifndef JSC_DECLARE_HOST_FUNCTION
#define JSC_DECLARE_HOST_FUNCTION(name) void name()
#endif
EOF

compile_and_dump() {
    local dir="$1"
    local ver="$2"
    local commit="$3"
    local arch="$4"

    local extra_defines=("-DNDEBUG=1")
    if [[ -f "$dir/compile_commands.json" ]]; then
        while IFS= read -r def; do
            [[ -n "$def" && "$def" != "-DNDEBUG=1" ]] && extra_defines+=("$def")
        done < <(jq -r '.[0].command' "$dir/compile_commands.json" \
            | tr ' ' '\n' \
            | grep -E '^-D(ENABLE_|USE_|HAVE_|BUILDING_|CPU_|OS_|NDEBUG)' \
            | sort -u)
    fi

    # Link only internal WebKit headers not already present in include/JavaScriptCore
    # so `#pragma once` sees one canonical path per header.
    local extra_inc="$tmp/extra-$ver-$arch"
    rm -rf "$extra_inc"
    mkdir -p "$extra_inc"
    for sub in dfg ftl jit b3; do
        if [[ -d "$dir/webkit-src/Source/JavaScriptCore/$sub" ]]; then
            for hdr in "$dir/webkit-src/Source/JavaScriptCore/$sub"/*.h; do
                [[ -f "$hdr" ]] || continue
                local base_hdr
                base_hdr="$(basename "$hdr")"
                if [[ ! -f "$dir/include/JavaScriptCore/$base_hdr" && ! -e "$extra_inc/$base_hdr" ]]; then
                    ln -s "$hdr" "$extra_inc/$base_hdr"
                fi
            done
        fi
    done

    local includes=(
        "-I$stubs"
        "-I$dir"
        "-I$dir/include"
        "-I$dir/include/JavaScriptCore"
        "-I$extra_inc"
    )
    if [[ -d "$dir/include/wtf/unicode" ]]; then
        includes+=("-I$dir/include/wtf/unicode")
    fi

    local bin="$tmp/bun-layouts-$ver-$arch"
    clang++ -std=c++23 -O0 -w -DRELEASE_WITHOUT_OPTIMIZATIONS=1 \
        "${extra_defines[@]}" \
        "${includes[@]}" \
        "$source_file" -o "$bin"
    "$bin" "$ver" "$commit" "$arch"
}

if [[ -n "$single_dir" ]]; then
    if [[ -z "$single_ver" || -z "$single_commit" || -z "$single_arch" ]]; then
        usage
    fi
    compile_and_dump "$single_dir" "$single_ver" "$single_commit" "$single_arch"
    exit 0
fi

if [[ -z "${MICROSCOPE_BUN_HEADERS:-}" ]]; then
    echo "MICROSCOPE_BUN_HEADERS is not set; run this inside 'just dev'" >&2
    exit 1
fi

entries="$tmp/entries.rs"
: > "$entries"
count=0

shopt -s nullglob
for dir in "$MICROSCOPE_BUN_HEADERS"/*-"$host_suffix"; do
    base="$(basename "$dir")"
    ver="${base%-"$host_suffix"}"
    commit="$(jq -r '.version' "$dir/package.json" | sed -E 's/^.*-([0-9a-f]{40})$/\1/')"
    compile_and_dump "$dir" "$ver" "$commit" "$host_enum" >> "$entries"
    count=$((count + 1))
done

if [[ "$count" -eq 0 ]]; then
    echo "no header directories matching *-$host_suffix under $MICROSCOPE_BUN_HEADERS" >&2
    exit 1
fi

# Preserve Generated { ... } entries for other architectures when updating an
# existing layouts.gen.rs in place.
preserved="$tmp/preserved.rs"
: > "$preserved"
if [[ -f "$output" ]]; then
    awk -v skip="arch: Arch::$host_enum," '
        /^    Generated \{/ { in_block = 1; block = $0 "\n"; next }
        in_block {
            block = block $0 "\n"
            if (/^    \},/) {
                in_block = 0
                if (index(block, skip) == 0) {
                    printf "%s", block
                }
            }
        }
    ' "$output" > "$preserved"
fi

mkdir -p "$(dirname "$output")"
{
    cat <<'EOF'
// @generated by scripts/bun-layouts.sh from each Bun release's WebKit and Bun headers. Do not edit.
#![allow(
    clippy::unreadable_literal,
    reason = "generated offsets, written as the headers' offsetof gives them"
)]

use super::{Arch, Generated};
use crate::layout::{Constant, Field};

pub(super) const GENERATED: &[Generated] = &[
EOF
    if [[ "$host_enum" == "X86_64" ]]; then
        cat "$entries"
        cat "$preserved"
    else
        cat "$preserved"
        cat "$entries"
    fi
    cat <<'EOF'
];
EOF
} > "$tmp/layouts.rs"

mv "$tmp/layouts.rs" "$output"
echo "wrote $output ($count $host_enum layouts)"
