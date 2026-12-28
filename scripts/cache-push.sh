#!/usr/bin/env bash
# Pushes the dev shell to Cachix so other machines download it instead of building it.
# Run it after changing the dev shell. Cachix reads a write token from an exported
# CACHIX_AUTH_TOKEN or from `cachix authtoken`.

set -euo pipefail

cache=microscope

cd "$(dirname "${BASH_SOURCE[0]}")/.."

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

# Push default (full), core (minimal CI/dev), and web shells; Cachix deduplicates shared
# paths and skips anything cache.nixos.org already has.
profiles=()
for attr in default core web; do
    nix --extra-experimental-features 'nix-command flakes' develop ".#${attr}" \
        --profile "$dir/shell-${attr}" --command true
    profiles+=("$(readlink -f "$dir/shell-${attr}")")
done

nix --extra-experimental-features 'nix-command flakes' run --inputs-from . nixpkgs#cachix -- \
    push "$cache" "${profiles[@]}"
