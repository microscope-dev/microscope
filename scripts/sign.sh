#!/usr/bin/env bash
set -euo pipefail

if ! command -v rcodesign >/dev/null 2>&1; then
    exec "$(dirname "${BASH_SOURCE[0]}")/hermetic.sh" "$0" "$@"
fi

usage() {
    cat >&2 <<'EOF'
usage: scripts/sign.sh [--debugger|--get-task-allow|--plain|--entitlements <file>] [--hardened] [--identity <Developer ID>] <binary>
EOF
    exit 2
}

mode="debugger"
entitlements_file=""
hardened=0
identity=""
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
        --identity)
            (( $# >= 2 )) || usage
            identity="$2"
            shift 2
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
    tmp_plist="$(mktemp "${TMPDIR:-/tmp}/microscope-entitlements.XXXXXX.plist")"
    {
        cat <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
EOF
        for key in "$@"; do
            printf '    <key>%s</key>\n    <true/>\n' "$key"
        done
        cat <<'EOF'
</dict>
</plist>
EOF
    } > "$tmp_plist"
}

effective_plist=""
case "$mode" in
    debugger)
        write_entitlement_plist \
            "com.apple.security.cs.debugger" \
            "com.apple.security.cs.allow-dyld-environment-variables"
        effective_plist="$tmp_plist"
        ;;
    get-task-allow)
        write_entitlement_plist "com.apple.security.get-task-allow"
        effective_plist="$tmp_plist"
        ;;
    custom)
        if [[ ! -f "$entitlements_file" ]]; then
            echo "error: entitlements file not found: $entitlements_file" >&2
            exit 1
        fi
        effective_plist="$entitlements_file"
        ;;
    plain)
        if [[ -x /usr/bin/codesign ]]; then
            /usr/bin/codesign --remove-signature "$target" >/dev/null 2>&1 || true
        else
            tmp_plist="$(mktemp "${TMPDIR:-/tmp}/microscope-entitlements.XXXXXX.plist")"
            cat > "$tmp_plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict/>
</plist>
EOF
            effective_plist="$tmp_plist"
        fi
        ;;
esac

if [[ -n "$identity" ]]; then
    if [[ ! -x /usr/bin/codesign ]]; then
        echo "error: Developer ID signing requires /usr/bin/codesign" >&2
        exit 1
    fi
    cs_args=(--force --timestamp --sign "$identity")
    if (( hardened == 1 )); then
        cs_args+=(--options runtime)
    fi
    if [[ -n "$effective_plist" ]]; then
        cs_args+=(--entitlements "$effective_plist")
    fi
    /usr/bin/codesign "${cs_args[@]}" "$target"
else
    sign_args=()
    if [[ -n "$effective_plist" ]]; then
        sign_args+=(--entitlements-xml-file "$effective_plist")
    fi
    if (( hardened == 1 )); then
        sign_args+=(--code-signature-flags runtime)
    fi
    rcodesign sign ${sign_args[@]+"${sign_args[@]}"} "$target"
fi

if [[ -x /usr/bin/codesign ]]; then
    /usr/bin/codesign --verify --strict "$target"
else
    echo "warning: /usr/bin/codesign not found; skipping signature verification" >&2
fi
