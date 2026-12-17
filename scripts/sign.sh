#!/usr/bin/env bash
set -euo pipefail

if ! command -v rcodesign >/dev/null 2>&1; then
    exec "$(dirname "${BASH_SOURCE[0]}")/hermetic.sh" "$0" "$@"
fi

usage() {
    cat >&2 <<'EOF'
usage: scripts/sign.sh [--debugger|--get-task-allow|--plain|--entitlements <file>] [--hardened] <binary>
EOF
    exit 2
}

mode="debugger"
entitlements_file=""
hardened=0
target=""

while (( $# > 0 )); do
    case "$1" in
        --debugger)
            mode="debugger"
            entitlements_file=""
            shift
            ;;
        --get-task-allow)
            mode="get-task-allow"
            entitlements_file=""
            shift
            ;;
        --plain)
            mode="plain"
            entitlements_file=""
            shift
            ;;
        --entitlements)
            (( $# >= 2 )) || usage
            mode="custom"
            entitlements_file="$2"
            shift 2
            ;;
        --hardened)
            hardened=1
            shift
            ;;
        -h|--help)
            usage
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "error: unknown flag: $1" >&2
            usage
            ;;
        *)
            if [[ -n "$target" ]]; then
                echo "error: expected a single target binary" >&2
                usage
            fi
            target="$1"
            shift
            ;;
    esac
done

if (( $# > 0 )); then
    if [[ -n "$target" || $# -gt 1 ]]; then
        echo "error: expected a single target binary" >&2
        usage
    fi
    target="$1"
fi

[[ -n "$target" ]] || usage
if [[ ! -e "$target" ]]; then
    echo "error: target does not exist: $target" >&2
    exit 1
fi

tmp_plist=""
cleanup() {
    if [[ -n "$tmp_plist" ]]; then
        rm -f "$tmp_plist"
    fi
}
trap cleanup EXIT

write_entitlement_plist() {
    local key="$1"
    tmp_plist="$(mktemp "${TMPDIR:-/tmp}/microscope-entitlements.XXXXXX.plist")"
    cat > "$tmp_plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>${key}</key>
    <true/>
</dict>
</plist>
EOF
}

sign_args=()
case "$mode" in
    debugger)
        write_entitlement_plist "com.apple.security.cs.debugger"
        sign_args+=(--entitlements-xml-file "$tmp_plist")
        ;;
    get-task-allow)
        write_entitlement_plist "com.apple.security.get-task-allow"
        sign_args+=(--entitlements-xml-file "$tmp_plist")
        ;;
    custom)
        if [[ ! -f "$entitlements_file" ]]; then
            echo "error: entitlements file not found: $entitlements_file" >&2
            exit 1
        fi
        sign_args+=(--entitlements-xml-file "$entitlements_file")
        ;;
    plain)
        ;;
esac

if (( hardened == 1 )); then
    sign_args+=(--code-signature-flags runtime)
fi

rcodesign sign ${sign_args[@]+"${sign_args[@]}"} "$target"

if [[ -x /usr/bin/codesign ]]; then
    /usr/bin/codesign --verify --strict "$target"
else
    echo "warning: /usr/bin/codesign not found; skipping signature verification" >&2
fi
