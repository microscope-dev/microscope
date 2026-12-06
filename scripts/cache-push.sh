#!/usr/bin/env bash
# Pushes the dev shell to Cachix so other machines download it instead of building it.
# Run it after changing the dev shell. Cachix reads a write token from an exported
# CACHIX_AUTH_TOKEN or from `cachix authtoken`.

set -euo pipefail

cache=microscope

cd "$(dirname "${BASH_SOURCE[0]}")/.."

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

nix --extra-experimental-features 'nix-command flakes' develop --profile "$dir/shell" --command true

# Cachix skips paths that cache.nixos.org already has.
nix --extra-experimental-features 'nix-command flakes' run --inputs-from . nixpkgs#cachix -- \
    push "$cache" "$(readlink -f "$dir/shell")"
