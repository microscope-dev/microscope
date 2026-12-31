#!/usr/bin/env bash
set -euo pipefail

# Packages a static-PIE Linux x86_64 `microscope` binary (musl) into a
# relocatable offline archive:
#   - dist/microscope-<version>-x86_64-unknown-linux-musl.tar.gz
#   - dist/microscope-<version>-x86_64-unknown-linux-musl.tar.gz.sha256
#   - dist/microscope-<version>-x86_64-unknown-linux-musl.manifest.json
#
# By default packages `target/x86_64-unknown-linux-musl/release/microscope`
# built via `just build-static release`.

usage() {
    cat >&2 <<'EOF'
usage: scripts/package-linux.sh [--binary <path>] [--out-dir <dir>] [--version <ver>]
EOF
    exit 2
}

binary="target/x86_64-unknown-linux-musl/release/microscope"
out_dir="dist"
version=""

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
        -h|--help)
            usage
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage
            ;;
    esac
done

if [[ "$(uname -s)" != Linux ]]; then
    echo "error: scripts/package-linux.sh must run on Linux" >&2
    exit 1
fi
if [[ ! -x "$binary" ]]; then
    echo "error: binary not found or not executable: $binary (run 'just build-static release' first)" >&2
    exit 1
fi

if ! readelf -h "$binary" | grep -q 'Type:[[:space:]]*DYN'; then
    echo "error: $binary is not a PIE executable" >&2
    exit 1
fi
if readelf -lW "$binary" | grep -q 'INTERP' || readelf -dW "$binary" | grep -q 'NEEDED'; then
    echo "error: $binary has dynamic loader or shared library dependencies; build with 'just build-static release'" >&2
    exit 1
fi

if [[ -z "$version" ]]; then
    version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
    version="${version:-0.1.0}"
fi

version_output="$("$binary" --version | head -n 1)"
build_id="$(printf '%s\n' "$version_output" | sed -n 's/.*(\([^)]*\)).*/\1/p')"
build_id="${build_id:-unknown}"
bin_sha256="$(sha256sum "$binary" | awk '{print $1}')"

mkdir -p "$out_dir"
work_dir="$(mktemp -d "${TMPDIR:-/tmp}/microscope-linux-pkg.XXXXXX")"
trap 'rm -rf "$work_dir"' EXIT

pkg_name="microscope-${version}-x86_64-unknown-linux-musl"
stage="$work_dir/$pkg_name"
mkdir -p "$stage"
cp -p "$binary" "$stage/microscope"
chmod 0755 "$stage/microscope"
cp -p scripts/smoke-offline-linux.sh "$stage/smoke-offline-linux.sh"
chmod 0755 "$stage/smoke-offline-linux.sh"

cat > "$stage/MANIFEST.json" <<EOF
{
  "name": "microscope",
  "version": "${version}",
  "build_id": "${build_id}",
  "target": "x86_64-unknown-linux-musl",
  "linkage": "static-pie",
  "binary_sha256": "${bin_sha256}",
  "runtime_requirements": {
    "local_profiling": {
      "shared_libraries": [],
      "dynamic_loader": "none (static-PIE musl)",
      "kernel": "Linux x86_64 with perf_event_open",
      "permissions": "kernel.perf_event_paranoid <= 1 (or CAP_PERFMON); CAP_BPF + CAP_PERFMON optional for kernel stacks and eBPF syscall tracing"
    },
    "remote_telemetry_and_cloud": {
      "network": "outbound HTTPS for upload, auth, and fleet agent",
      "tls_roots": "system CA bundle (or SSL_CERT_FILE) when talking to HTTPS endpoints"
    }
  }
}
EOF

(cd "$stage" && sha256sum microscope smoke-offline-linux.sh MANIFEST.json > SHA256SUMS)

tarball="$out_dir/${pkg_name}.tar.gz"
tar -C "$work_dir" -czf "$tarball" "$pkg_name"
sha256sum "$tarball" > "${tarball}.sha256"
cp "$stage/MANIFEST.json" "$out_dir/${pkg_name}.manifest.json"

echo "packaged: $tarball"
echo "checksum: ${tarball}.sha256"
echo "manifest: $out_dir/${pkg_name}.manifest.json"
