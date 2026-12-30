#!/usr/bin/env bash

set -euo pipefail

tables="$1/arch/x86/entry/syscalls"
out="$(dirname "$0")/../crates/microscope-syscalls/src/entries.gen.rs"

{
    echo "// Generated from the kernel's arch/x86/entry/syscalls/syscall_{64,32}.tbl"
    echo "// by scripts/syscall-entries.sh; do not edit."
    echo "//"
    echo "// Stores only exceptions to the default \`sys_<table_name>\` kernel entry point."
    echo "// An empty string marks a numbered syscall with no kernel entry point."
    echo
    echo "pub(super) const X86_64: &[(u32, &str)] = &["
    awk '!/^#/ && NF >= 3 && ($2 == "common" || $2 == "64") {
        entry = (NF >= 4 && $4 != "-") ? $4 : ""
        if (entry != "sys_" $3) printf "    (%s, \"%s\"),\n", $1, entry
    }' "$tables/syscall_64.tbl"
    echo "];"
    echo
    echo "pub(super) const X32: &[(u32, &str)] = &["
    awk '!/^#/ && NF >= 3 && ($2 == "common" || $2 == "x32") {
        entry = (NF >= 4 && $4 != "-") ? $4 : ""
        if (entry != "sys_" $3) printf "    (%s, \"%s\"),\n", $1, entry
    }' "$tables/syscall_64.tbl"
    echo "];"
    echo
    echo "pub(super) const X86_32: &[(u32, &str)] = &["
    awk '!/^#/ && NF >= 3 && $2 == "i386" {
        entry = (NF >= 5 && $5 != "-") ? $5 : (NF >= 4 && $4 != "-") ? $4 : ""
        if (entry != "sys_" $3) printf "    (%s, \"%s\"),\n", $1, entry
    }' "$tables/syscall_32.tbl"
    echo "];"
} > "$out"
