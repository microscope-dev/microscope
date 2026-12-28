#!/usr/bin/env bash
# Nightly CI check: fetches the newest official Bun release, regenerates its
# JSC struct layout with scripts/bun-layouts.sh, verifies the crate builds,
# and runs the Bun integration tests against the newest release.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

arch="$(uname -m)"
os="$(uname -s)"
case "$os/$arch" in
    Linux/x86_64)
        bun_zip="bun-linux-x64.zip"
        webkit_platform="linux-amd64"
        arch_enum="X86_64"
        ;;
    Darwin/arm64)
        bun_zip="bun-darwin-aarch64.zip"
        webkit_platform="macos-arm64"
        arch_enum="Aarch64"
        ;;
    *)
        echo "unsupported platform: $os/$arch" >&2
        exit 1
        ;;
esac

fetch_url() {
    python3 -c '
import sys, urllib.request
url = sys.argv[1]
out = sys.argv[2] if len(sys.argv) > 2 else None
req = urllib.request.Request(url, headers={"User-Agent": "microscope-ci"})
with urllib.request.urlopen(req, timeout=120) as resp:
    data = resp.read()
if out:
    with open(out, "wb") as f:
        f.write(data)
else:
    sys.stdout.buffer.write(data)
' "$@"
}

unzip_to() {
    python3 -c '
import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as zf:
    zf.extractall(sys.argv[2])
' "$1" "$2"
}

tag="$(fetch_url https://api.github.com/repos/oven-sh/bun/releases/latest | jq -r '.tag_name')"
ver="${tag#bun-v}"
echo "Checking latest Bun release: $tag ($ver)"

fetch_url "https://github.com/oven-sh/bun/releases/download/${tag}/${bun_zip}" "$tmp/bun.zip"
unzip_to "$tmp/bun.zip" "$tmp/bun-unpack"
bun_bin="$(find "$tmp/bun-unpack" -name bun -type f | head -n 1)"
if [[ -z "$bun_bin" ]]; then
    echo "error: bun binary not found in $bun_zip" >&2
    exit 1
fi
chmod +x "$bun_bin"

if [[ "$os" == "Linux" ]]; then
    interp="$(patchelf --print-interpreter "$(command -v sh)" 2>/dev/null || true)"
    if [[ -n "$interp" ]]; then
        patchelf --set-interpreter "$interp" "$bun_bin" || true
    fi
fi

# Fetch matching WebKit prebuilt headers + ZigSourceProvider.h from the release tag.
webkit_commit="$("$bun_bin" -e 'console.log(process.versions.webkit || "")' | grep -Eo '[0-9a-f]{40}' | head -n 1 || true)"
if [[ -n "$webkit_commit" ]]; then
    hdr_dir="$tmp/headers"
    mkdir -p "$hdr_dir/webkit-src"
    if ! fetch_url "https://raw.githubusercontent.com/oven-sh/bun/${tag}/src/jsc/bindings/ZigSourceProvider.h" \
        "$hdr_dir/ZigSourceProvider.h" 2>/dev/null; then
        fetch_url "https://raw.githubusercontent.com/oven-sh/bun/${tag}/src/bun.js/bindings/ZigSourceProvider.h" \
            "$hdr_dir/ZigSourceProvider.h"
    fi
    fetch_url "https://github.com/oven-sh/WebKit/releases/download/autobuild-${webkit_commit}/bun-webkit-${webkit_platform}.tar.gz" \
        "$tmp/webkit.tgz"
    tar -xzf "$tmp/webkit.tgz" -C "$hdr_dir" --strip-components=1 bun-webkit/include bun-webkit/package.json
    tar -xzf "$tmp/webkit.tgz" -C "$hdr_dir" --strip-components=1 bun-webkit/compile_commands.json 2>/dev/null || true
    (
        export GIT_CONFIG_GLOBAL=/dev/null
        export GIT_CONFIG_SYSTEM=/dev/null
        if [[ -n "${NIX_SSL_CERT_FILE:-}" ]]; then
            export GIT_SSL_CAINFO="$NIX_SSL_CERT_FILE"
        fi
        cd "$hdr_dir/webkit-src"
        git init -q
        git remote add origin https://github.com/oven-sh/WebKit.git
        git config core.sparseCheckout true
        git sparse-checkout set Source/JavaScriptCore/dfg Source/JavaScriptCore/ftl Source/JavaScriptCore/jit Source/JavaScriptCore/b3
        git fetch -q --depth 1 --filter=blob:none origin "$webkit_commit"
        git checkout -q FETCH_HEAD
    )
    echo "Validating layout generation for Bun $ver (WebKit $webkit_commit)..."
    "$root/scripts/bun-layouts.sh" --dir "$hdr_dir" --version "$ver" --commit "$webkit_commit" --arch "$arch_enum" > "$tmp/layout.rs"
    head -n 20 "$tmp/layout.rs"
fi

# Run Bun integration tests pointing at the freshly downloaded Bun binary.
mkdir -p "$tmp/bun-root/$ver"
ln -s "$bun_bin" "$tmp/bun-root/$ver/bun"
MICROSCOPE_BUN_LATEST="$bun_bin" cargo nextest run --test bun --profile "${NEXTEST_PROFILE:-default}"
