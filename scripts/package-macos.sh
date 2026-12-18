#!/usr/bin/env bash
set -euo pipefail

# Packages a signed arm64 macOS `microscope` binary into:
#   - dist/microscope-<version>-aarch64-apple-darwin.tar.gz
#   - dist/microscope-<version>-aarch64-apple-darwin.pkg
#
# When `APPLE_DEVELOPER_ID_INSTALLER` is set (and `--unsigned` is not passed),
# signs the `.pkg` with Developer ID Installer via `/usr/bin/productbuild`.
# When `APPLE_NOTARY_PROFILE` (a keychain profile created via `xcrun notarytool
# store-credentials`) is also set, submits both `.tar.gz` (zipped) and `.pkg`
# to `/usr/bin/xcrun notarytool`, staples the `.pkg` via `/usr/bin/xcrun stapler`,
# and verifies Gatekeeper acceptance via `/usr/sbin/spctl`.

usage() {
    cat >&2 <<'EOF'
usage: scripts/package-macos.sh [--binary <path>] [--out-dir <dir>] [--version <ver>] [--unsigned]
EOF
    exit 2
}

binary="target/release/microscope"
out_dir="dist"
version=""
unsigned=0

while (( $# > 0 )); do
    case "$1" in
        --binary)
            (( $# >= 2 )) || usage
            binary="$2"
            shift 2
            ;;
        --out-dir)
            (( $# >= 2 )) || usage
            out_dir="$2"
            shift 2
            ;;
        --version)
            (( $# >= 2 )) || usage
            version="$2"
            shift 2
            ;;
        --unsigned)
            unsigned=1
            shift
            ;;
        -h|--help)
            usage
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage
            ;;
    esac
done

if [[ "$(uname -s)" != Darwin ]]; then
    echo "error: scripts/package-macos.sh must run on macOS" >&2
    exit 1
fi
if [[ ! -x "$binary" ]]; then
    echo "error: binary not found or not executable: $binary" >&2
    exit 1
fi

if [[ -z "$version" ]]; then
    version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
    version="${version:-0.1.0}"
fi

mkdir -p "$out_dir"
work_dir="$(mktemp -d "${TMPDIR:-/tmp}/microscope-pkg.XXXXXX")"
trap 'rm -rf "$work_dir"' EXIT

if [[ -x /usr/bin/codesign ]]; then
    /usr/bin/codesign --verify --strict "$binary"
else
    echo "warning: /usr/bin/codesign not found; skipping signature verification" >&2
fi

tar_stage="$work_dir/microscope-${version}-aarch64-apple-darwin"
mkdir -p "$tar_stage"
cp -p "$binary" "$tar_stage/microscope"
tarball="$out_dir/microscope-${version}-aarch64-apple-darwin.tar.gz"
tar -C "$work_dir" -czf "$tarball" "microscope-${version}-aarch64-apple-darwin"

pkg_root="$work_dir/pkg-root"
mkdir -p "$pkg_root/usr/local/bin"
cp -p "$binary" "$pkg_root/usr/local/bin/microscope"
chmod 0755 "$pkg_root/usr/local/bin/microscope"

component_pkg="$work_dir/microscope-component.pkg"
final_pkg="$out_dir/microscope-${version}-aarch64-apple-darwin.pkg"

if [[ ! -x /usr/bin/pkgbuild || ! -x /usr/bin/productbuild ]]; then
    echo "warning: /usr/bin/pkgbuild or /usr/bin/productbuild unavailable; skipping .pkg generation" >&2
    echo "packaged: $tarball"
    exit 0
fi

/usr/bin/pkgbuild \
    --root "$pkg_root" \
    --identifier "dev.microscope.cli" \
    --version "$version" \
    --install-location "/" \
    "$component_pkg"

installer_id="${APPLE_DEVELOPER_ID_INSTALLER:-}"
pb_args=(--package "$component_pkg")
if (( unsigned == 0 )) && [[ -n "$installer_id" ]]; then
    pb_args+=(--sign "$installer_id" --timestamp)
fi
/usr/bin/productbuild "${pb_args[@]}" "$final_pkg"

notary_profile="${APPLE_NOTARY_PROFILE:-}"
if (( unsigned == 0 )) && [[ -n "$installer_id" && -n "$notary_profile" ]]; then
    if [[ ! -x /usr/bin/xcrun ]]; then
        echo "error: notarization requires /usr/bin/xcrun" >&2
        exit 1
    fi
    notary_zip="$work_dir/microscope-${version}-aarch64-apple-darwin.zip"
    /usr/bin/ditto -c -k --keepParent "$binary" "$notary_zip" 2>/dev/null || \
        (cd "$tar_stage" && zip -q "$notary_zip" microscope)
    /usr/bin/xcrun notarytool submit "$notary_zip" --keychain-profile "$notary_profile" --wait
    /usr/bin/xcrun notarytool submit "$final_pkg" --keychain-profile "$notary_profile" --wait
    /usr/bin/xcrun stapler staple "$final_pkg"
    if [[ -x /usr/sbin/spctl ]]; then
        /usr/sbin/spctl --assess --type install --verbose=4 "$final_pkg"
    fi
else
    echo "note: built local ad-hoc/unsigned installer; set APPLE_DEVELOPER_ID_INSTALLER and APPLE_NOTARY_PROFILE for release notarization" >&2
fi

echo "packaged: $tarball"
echo "packaged: $final_pkg"
