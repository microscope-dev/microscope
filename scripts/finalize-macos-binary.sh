#!/usr/bin/env bash
set -euo pipefail

# Finalizes a release arm64 macOS `microscope` binary:
#   1. Rewrites any Nix-store libiconv reference to Apple's /usr/lib/libiconv.2.dylib.
#   2. Strips local symbols (`llvm-strip -x`).
#   3. Signs the binary (either via `rcodesign` with an explicit entitlements plist
#      for sandboxed Nix builds, or via `scripts/sign.sh --debugger --hardened`).
#   4. Audits Mach-O load commands to ensure only Apple system dylibs are linked.

usage() {
    cat >&2 <<'EOF'
usage: scripts/finalize-macos-binary.sh [--sandbox-entitlements <plist>] <binary>
EOF
    exit 2
}

sandbox_entitlements=""
binary=""

while (( $# > 0 )); do
    case "$1" in
        --sandbox-entitlements)
            (( $# >= 2 )) || usage
            sandbox_entitlements="$2"
            shift 2
            ;;
        -h|--help)
            usage
            ;;
        *)
            [[ -z "$binary" ]] || usage
            binary="$1"
            shift
            ;;
    esac
done

[[ -n "$binary" && -f "$binary" ]] || usage

while IFS= read -r nix_iconv; do
    [[ -n "$nix_iconv" ]] && llvm-install-name-tool -change "$nix_iconv" /usr/lib/libiconv.2.dylib "$binary"
done < <(llvm-objdump --macho --dylibs-used "$binary" | awk '/\/nix\/store\/.*\/libiconv\.2\.dylib/ { print $1 }')

llvm-strip -x "$binary"

if [[ -n "$sandbox_entitlements" ]]; then
    rcodesign sign \
        --entitlements-xml-file "$sandbox_entitlements" \
        --code-signature-flags runtime \
        "$binary"
else
    sign_args=(--debugger --hardened)
    if [[ -n "${APPLE_DEVELOPER_ID_APP:-}" ]]; then
        sign_args+=(--identity "$APPLE_DEVELOPER_ID_APP")
    fi
    "$(dirname "${BASH_SOURCE[0]}")/sign.sh" "${sign_args[@]}" "$binary"
fi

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
