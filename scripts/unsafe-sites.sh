#!/usr/bin/env bash

set -euo pipefail

allowed=(
  crates/microscope-engine/src/backend/linux/sys.rs                # pre_exec, raw ptrace requests, tgkill
  crates/microscope-engine/src/backend/linux/perf/sys.rs           # perf_event_open, its ioctls and mapping
  crates/microscope-engine/src/backend/linux/syscalls/ptrace.rs    # the SIGURG handler
  crates/microscope-engine/src/backend/macos/sys.rs                # sole macOS Mach/libSystem FFI module
  crates/microscope-infra/src/ring.rs                              # perf ring shared memory
  crates/microscope-infra/src/timings/alloc.rs                     # the counting allocator
  crates/microscope-infra/tests/miri.rs                            # the tests of the files above
  crates/microscope-cli/src/cli/config/files.rs                    # remove_var before any thread starts
  crates/microscope-cli/src/lib.rs                                 # the same, and mimalloc option before threads start
  crates/microscope-cli/src/sys.rs                                 # TIOCGWINSZ ioctl for TTY geometry
  src/bin/microscope-tools.rs                                      # mimalloc's option before any thread starts
  crates/microscope-debuginfo/src/image/backing.rs                 # mapping image cache entries
  crates/microscope-wasm/src/exports.rs                            # #[no_mangle] wasm exports; no unsafe operations
  crates/microscope-visual-wasm/src/exports.rs                     # #[no_mangle] wasm exports; no unsafe operations
  tests/support/ghostty_vt.rs                                      # test-only libghostty-vt C FFI & PTY setup
  tests/support/memory_cap.rs                                      # the tests' capped allocator
  tests/support/mod.rs                                             # tgkill
)

failed=0
for manifest in Cargo.toml fuzz/Cargo.toml; do
  if ! grep -qx 'unsafe_code = "deny"' "$manifest"; then
    echo "error: $manifest no longer denies unsafe_code" >&2
    failed=1
  fi
done

uses_unsafe_code() {
  awk 'index($0, "unsafe_code") && !index($0, "forbid(unsafe_code)") { found = 1; exit 0 } END { exit(found ? 0 : 1) }' "$1"
}

for entry in "${allowed[@]}"; do
  if [[ ! -f "$entry" ]]; then
    echo "error: stale unsafe-sites allowlist entry does not exist: $entry" >&2
    failed=1
  elif ! uses_unsafe_code "$entry"; then
    echo "error: stale unsafe-sites allowlist entry no longer uses unsafe_code: $entry" >&2
    failed=1
  fi
done

while IFS= read -r -d '' file; do
  [[ -f "$file" ]] || continue
  uses_unsafe_code "$file" || continue
  if [[ " ${allowed[*]} " != *" $file "* ]]; then
    echo "error: $file allows unsafe code; keep it in the files scripts/unsafe-sites.sh lists" >&2
    failed=1
  fi
done < <(git ls-files -z --cached --others --exclude-standard -- '*.rs' ':!:sdk/')

exit "$failed"
