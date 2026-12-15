#!/usr/bin/env bash
# Package a self-contained dynamic glibc container bundle in target/container.
set -euo pipefail

profile="${1:-release}"
shift || true

cargo auditable build --bin microscope \
    --profile "$([[ "$profile" == debug ]] && echo dev || echo "$profile")" "$@"
binary="target/$profile/microscope"
bundle="target/container"
lib_dir="/usr/local/lib/microscope"
rm -rf "$bundle"
mkdir -p "$bundle/bin" "$bundle/lib"

# Copy the exact Nix glibc/libstdc++/libduckdb runtime closure so the
# container never hits host/base-image glibc or libstdc++ version skew.
interp="$(readelf -lW "$binary" | awk '/Requesting program interpreter:/ {gsub(/[\[\]]/, "", $NF); print $NF}')"
if [[ -z "$interp" || ! -f "$interp" ]]; then
    echo "error: could not resolve ELF interpreter for $binary" >&2
    exit 1
fi
interp_name="$(basename "$interp")"
cp -L "$interp" "$bundle/lib/$interp_name"
chmod 0755 "$bundle/lib/$interp_name"

while read -r name path; do
    [[ -n "$path" && -f "$path" ]] || continue
    soname="$(basename "$name")"
    [[ "$soname" == "$interp_name" ]] && continue
    cp -L "$path" "$bundle/lib/$soname"
    chmod 0755 "$bundle/lib/$soname"
done < <(ldd "$binary" | awk '/=> \// {print $1, $3}')

cp "$binary" "$bundle/bin/microscope"
chmod 0755 "$bundle/bin/microscope"
if [[ "$profile" == release ]]; then
    strip "$bundle/bin/microscope"
    strip --strip-unneeded "$bundle/lib/libduckdb.so"
fi

patchelf --set-interpreter "$lib_dir/$interp_name" --set-rpath "$lib_dir" "$bundle/bin/microscope"
for so in "$bundle/lib"/*.so*; do
    [[ "$(basename "$so")" == "$interp_name" ]] && continue
    if readelf -dW "$so" | grep -qE 'RPATH|RUNPATH'; then
        patchelf --set-rpath '$ORIGIN' "$so"
    fi
done

# Poka-yoke checks: PIE, self-contained libs, no /nix/store leaks, DuckDB jemalloc present.
if ! readelf -h "$bundle/bin/microscope" | grep -q 'Type:[[:space:]]*DYN'; then
    echo "error: $bundle/bin/microscope is not PIE (expected ET_DYN)" >&2
    exit 1
fi
if readelf -lW "$bundle/bin/microscope" | grep -q '/nix/store'; then
    echo "error: $bundle/bin/microscope PT_INTERP still references /nix/store" >&2
    exit 1
fi
for elf in "$bundle/bin/microscope" "$bundle/lib"/*.so*; do
    if readelf -dW "$elf" | grep -q '/nix/store'; then
        echo "error: $elf dynamic section still references /nix/store" >&2
        exit 1
    fi
    while read -r needed; do
        if [[ ! -f "$bundle/lib/$needed" ]]; then
            echo "error: $elf requires $needed which is missing from $bundle/lib" >&2
            exit 1
        fi
    done < <(readelf -dW "$elf" | awk '/\(NEEDED\)/ {gsub(/[\[\]]/, "", $NF); print $NF}')
done
if [[ "$(nm -D "$bundle/lib/libduckdb.so" | grep -c 'JemallocExtension' || true)" -eq 0 ]]; then
    echo "error: $bundle/lib/libduckdb.so was built without JemallocExtension" >&2
    exit 1
fi
echo "$bundle (dynamic glibc, $(ls "$bundle/lib" | wc -l) runtime libs)"
