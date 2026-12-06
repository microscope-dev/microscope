#!/usr/bin/env bash
# Pushes the dev shell to Cachix so other machines download it instead of building it.
# Run it after changing flake.nix or flake.lock. Needs CACHIX_AUTH_TOKEN.

set -euo pipefail

cache=microscope

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if [[ -z "${CACHIX_AUTH_TOKEN:-}" ]]; then
    echo "error: set CACHIX_AUTH_TOKEN to a write token for the $cache cache" >&2
    exit 1
fi

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

nix --extra-experimental-features 'nix-command flakes' develop --profile "$dir/shell" --command true

# Cachix skips paths that cache.nixos.org already has.
nix --extra-experimental-features 'nix-command flakes' run --inputs-from . nixpkgs#cachix -- \
    push "$cache" "$(readlink -f "$dir/shell")"
