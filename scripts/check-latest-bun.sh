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
        webkit_pkg="@oven/bun-webkit-linux-amd64"
        arch_enum="X86_64"
        ;;
    Darwin/arm64)
        bun_zip="bun-darwin-aarch64.zip"
        webkit_pkg="@oven/bun-webkit-macos-arm64"
        arch_enum="Aarch64"
        ;;
    *)
        echo "unsupported platform: $os/$arch" >&2
        exit 1
        ;;
esac

tag="$(curl -fsSL https://api.github.com/repos/oven-sh/bun/releases/latest | jq -r '.tag_name')"
ver="${tag#bun-v}"
echo "Checking latest Bun release: $tag ($ver)"

curl -fsSL "https://github.com/oven-sh/bun/releases/download/${tag}/${bun_zip}" -o "$tmp/bun.zip"
unzip -q "$tmp/bun.zip" -d "$tmp/bun-unpack"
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
webkit_commit="$(curl -fsSL "https://raw.githubusercontent.com/oven-sh/bun/${tag}/cmake/tools/SetupWebKit.cmake" \
    | grep -Eo '[0-9a-f]{40}' | head -n 1 || true)"
if [[ -n "$webkit_commit" ]]; then
    hdr_dir="$tmp/headers"
    mkdir -p "$hdr_dir/webkit-src/Source/JavaScriptCore"
    curl -fsSL "https://raw.githubusercontent.com/oven-sh/bun/${tag}/src/bun.js/bindings/ZigSourceProvider.h" \
        -o "$hdr_dir/ZigSourceProvider.h"
    pkg_tar_url="$(curl -fsSL "https://registry.npmjs.org/${webkit_pkg}" \
        | jq -r --arg c "$webkit_commit" '.versions | to_entries[] | select(.key | endswith($c)) | .value.dist.tarball' \
        | head -n 1)"
    if [[ -n "$pkg_tar_url" ]]; then
        curl -fsSL "$pkg_tar_url" -o "$tmp/webkit.tgz"
        tar -xzf "$tmp/webkit.tgz" --strip-components=1 -C "$hdr_dir"
        git clone --depth 1 --filter=blob:none --sparse https://github.com/oven-sh/WebKit.git "$hdr_dir/webkit-src" >/dev/null 2>&1 || true
        (cd "$hdr_dir/webkit-src" && git sparse-checkout set Source/JavaScriptCore/dfg Source/JavaScriptCore/ftl Source/JavaScriptCore/jit Source/JavaScriptCore/b3 && git fetch --depth 1 origin "$webkit_commit" && git checkout "$webkit_commit") >/dev/null 2>&1 || true
        echo "Validating layout generation for Bun $ver (WebKit $webkit_commit)..."
        "$root/scripts/bun-layouts.sh" --dir "$hdr_dir" --version "$ver" --commit "$webkit_commit" --arch "$arch_enum" > "$tmp/layout.rs"
        head -n 20 "$tmp/layout.rs"
    fi
fi

# Run Bun integration tests pointing at the freshly downloaded Bun binary.
mkdir -p "$tmp/bun-root/$ver"
ln -s "$bun_bin" "$tmp/bun-root/$ver/bun"
MICROSCOPE_BUN_LATEST="$bun_bin" cargo nextest run --test bun --profile "${NEXTEST_PROFILE:-default}"
