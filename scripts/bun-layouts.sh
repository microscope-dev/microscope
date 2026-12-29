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

# Merge freshly generated host-arch entries with any preserved other-arch entries
# from an existing layouts.gen.rs, then delta-encode each entry against the best
# preceding entry.
mkdir -p "$(dirname "$output")"
python3 - "$entries" "$output" "$host_enum" "$tmp/layouts.rs" <<'PY'
import pathlib, re, sys

entries_path, existing_path, host_enum, out_path = sys.argv[1:5]

def parse_generated(text):
    items = []
    for block in re.split(r'\n?    Generated \{', text):
        m_ver = re.search(r'version:\s*"([^"]+)"', block)
        if not m_ver:
            continue
        ver = m_ver.group(1)
        commit = re.search(r'webkit_commit:\s*"([^"]+)"', block).group(1)
        arch = re.search(r'arch:\s*(Arch::\w+)', block).group(1)
        m_base = re.search(r'base:\s*Some\(\("([^"]+)",\s*(Arch::\w+)\)\)', block)
        base = (m_base.group(1), m_base.group(2)) if m_base else None
        fields_sec = block.split('fields: &[')[1].split('],')[0]
        fields = [(k, int(v)) for k, v in re.findall(r'\((Field::\w+),\s*(\d+)\)', fields_sec)]
        consts_sec = block.split('constants: &[')[1].split('],')[0]
        consts = [(k, int(v)) for k, v in re.findall(r'\((Constant::\w+),\s*(\d+)\)', consts_sec)]
        items.append({
            'version': ver,
            'webkit_commit': commit,
            'arch': arch,
            'base': base,
            'fields': fields,
            'consts': consts,
        })
    return items

def expand_all(items):
    by_key = {}
    expanded = []
    for item in items:
        if item['base'] is not None:
            b = by_key[item['base']]
            fmap, forder = dict(b['fmap']), list(b['forder'])
            cmap, corder = dict(b['cmap']), list(b['corder'])
        else:
            fmap, forder, cmap, corder = {}, [], {}, []
        for k, v in item['fields']:
            if k not in fmap:
                forder.append(k)
            fmap[k] = v
        for k, v in item['consts']:
            if k not in cmap:
                corder.append(k)
            cmap[k] = v
        rec = {
            'version': item['version'],
            'webkit_commit': item['webkit_commit'],
            'arch': item['arch'],
            'fmap': fmap,
            'forder': forder,
            'cmap': cmap,
            'corder': corder,
        }
        by_key[(item['version'], item['arch'])] = rec
        expanded.append(rec)
    return expanded

fresh = expand_all(parse_generated(pathlib.Path(entries_path).read_text()))
preserved = []
existing_file = pathlib.Path(existing_path)
if existing_file.exists():
    for rec in expand_all(parse_generated(existing_file.read_text())):
        if rec['arch'] != f'Arch::{host_enum}':
            preserved.append(rec)

combined = (fresh + preserved) if host_enum == 'X86_64' else (preserved + fresh)

out = [
    "// @generated by scripts/bun-layouts.sh from each Bun release's WebKit and Bun headers. Do not edit.\n",
    "#![allow(\n",
    "    clippy::unreadable_literal,\n",
    "    reason = \"generated offsets, written as the headers' offsetof gives them\"\n",
    ")]\n\n",
    "use super::{Arch, Generated};\n",
    "use crate::layout::{Constant, Field};\n\n",
    "pub(super) const GENERATED: &[Generated] = &[\n",
]

for idx, rec in enumerate(combined):
    best_cost = len(rec['fmap']) + len(rec['cmap'])
    best = None
    for j in range(idx):
        cand = combined[j]
        changed_f = [(k, rec['fmap'][k]) for k in rec['forder'] if cand['fmap'].get(k) != rec['fmap'][k]]
        changed_c = [(k, rec['cmap'][k]) for k in rec['corder'] if cand['cmap'].get(k) != rec['cmap'][k]]
        cost = len(changed_f) + len(changed_c)
        if cost < best_cost:
            best_cost = cost
            best = (cand['version'], cand['arch'], changed_f, changed_c)

    if best is None:
        base_str = "None"
        fields_out = [(k, rec['fmap'][k]) for k in rec['forder']]
        consts_out = [(k, rec['cmap'][k]) for k in rec['corder']]
    else:
        bver, barch, fields_out, consts_out = best
        base_str = f'Some(("{bver}", {barch}))'

    out.append("    Generated {\n")
    out.append(f'        version: "{rec["version"]}",\n')
    out.append(f'        webkit_commit: "{rec["webkit_commit"]}",\n')
    out.append(f"        arch: {rec['arch']},\n")
    out.append(f"        base: {base_str},\n")
    if fields_out:
        out.append("        fields: &[\n")
        for k, v in fields_out:
            out.append(f"            ({k}, {v}),\n")
        out.append("        ],\n")
    else:
        out.append("        fields: &[],\n")
    if consts_out:
        out.append("        constants: &[\n")
        for k, v in consts_out:
            out.append(f"            ({k}, {v}),\n")
        out.append("        ],\n")
    else:
        out.append("        constants: &[],\n")
    out.append("    },\n")

out.append("];\n")
pathlib.Path(out_path).write_text("".join(out))
PY

mv "$tmp/layouts.rs" "$output"
echo "wrote $output ($count $host_enum layouts, delta-encoded)"
