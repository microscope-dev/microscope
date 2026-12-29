# microscope — Agent Instructions

Linux `x86-64` and macOS `arm64` observability tool combining interactive debugging, core-dump analysis, sampling profiling, and eBPF/ptrace syscall tracing in one binary (`microscope`), plus a SolidJS web UI (`web/`) and DAP server (`microscope dap`).

Also follow org-wide practices in `../meta/AGENTS.md` (kaizen, high quality bar, no LLM-slop prose, ask before adding dependencies or `unsafe`).

## Commands

All `just` recipes run inside the pinned Nix dev shell via `scripts/hermetic.sh`. Run standalone commands via `./scripts/dev.sh --command ...`—never use host compilers or toolchains. On macOS, the only permitted host tools are the Apple OS/CLT utilities invoked by absolute path: `/usr/bin/lldb`, `/usr/bin/codesign`, `/usr/bin/security`, `/usr/sbin/spctl`, `/usr/bin/pkgbuild`, `/usr/bin/productbuild`, `/usr/bin/xcrun` (`notarytool`/`stapler`), and read-only oracles `/usr/bin/sample`, `/usr/bin/vmmap`, and `/usr/bin/leaks` (log a warning rather than hard-failing when absent). For ad-hoc macOS code signing, use `./scripts/sign.sh` (wraps Nix `rcodesign` and cross-checks with `/usr/bin/codesign` when present).

| Command | Purpose |
| --- | --- |
| `just check` | Fast (<10s) inner loop: diff-scoped `rustfmt`, `unsafe-sites`, `test-sleeps`, `arch-hygiene`, crate-scoped deterministic unit/proptests, and parallel web lint+unit. Run after every edit. |
| `just verify` | Pre-push / PR gate: `just lint` (`deny`, `vet`, hygiene, `fmt`, workspace + `wasm32` + `fuzz` + `sdk/rust-probes` clippy), full `just test` (fixtures + all integration suites + `sdk/rust-probes`), `just miri`, `just web-test`, `just web-e2e`, and `just docs`. |
| `just stress` | Deep/nightly gate: `verify` plus 100k SQL-vs-DuckDB diff, Go/Node stress, web E2E soak, 10k Rust & web proptests, ASAN `fuzz-replay`, `miri 8..64`, CPU-loaded stress, `bench-smoke`, `node-load`, `audit-bin`, and BPF tests. |
| `just fmt` | Format all Rust (`workspace`, `fuzz/`, `sdk/rust-probes/`) and web TypeScript/JSON files. |
| `just dev` | Enter the Nix shell (`MICROSCOPE_SHELL=core`, `web`, `compiler-matrix`, or `rust-matrix` for specialized shells). |

Focused recipes: `just test [FILTER]`, `just build-release-macos`, `just web [dev|lint|test|e2e|e2e-cloud|props|wasm]`, `just fuzz <TARGET|replay>`, `just tool <bench|bench-smoke|compiler-matrix|rust-matrix|unwind-oracle|dump|...>`. For macOS release packaging (`.tar.gz` + `.pkg` + optional notarization), run `./scripts/package-macos.sh`.

After changing the dev shell (`flake.nix`, `flake.lock`, `bench/corpus/`, or tokio fixture lockfiles), run `just cache-push` with `CACHIX_AUTH_TOKEN` set so Amp orb setup stays green.

## Architecture & Mechanical Guardrails

`scripts/arch-hygiene.sh` runs in both `just check` and `just lint` and mechanically enforces:

- **Size & sprawl caps**: Production Rust files ≤ 1,500 lines (excluding `*.gen.rs`), test files ≤ 2,000 lines (`scripts/test-hygiene.sh`), and inherent `impl StructName` blocks in ≤ 6 production files per struct.
- **No production panics**: Every workspace crate and `src/main.rs` denies `clippy::{unwrap_used, expect_used, panic, todo, unimplemented, unreachable}` under `not(test)`.
- **Strict crate DAG**:
  - `microscope-primitives` depends on no other workspace crate (except `microscope-probes`).
  - `microscope-core` never depends on `capture`, `data`, `expr`, or `view-dsl`.
  - `microscope-symbols` is `#![forbid(unsafe_code)]`, enforces `ParseBudget::SERVER`, and never depends on `microscope-core`.
  - `microscope-debuginfo` never depends on `capture`, `data`, `expr`, `view-dsl`, `runtimes`, `lang-node`, or `lang-python`.
  - `microscope-expr` has zero `wasmi` (isolated in `microscope-view-dsl`); `microscope-wasm` never depends on `microscope-sql`.
  - `microscope-cli` never depends on `microscope-agent`, `kube`, or `k8s-openapi`.
- **Intra-crate boundaries**:
  - `microscope-engine/src/backend/linux/` never imports `crate::profiler`. Read-only inspection lives in platform-neutral `inspect/` over `TargetView<'a, P>`; shared `/proc/<pid>/maps`, intervals, live memory, and symbolization live in `process_atlas/`; core dumps use standalone `PostMortemDriver`.
  - `Controller<P>` coordinates 4 sub-engines (`ModuleRegistry`, `TrapManager`, `StepEngine`, `RuntimeCoordinator`)—keep logic in the owning sub-engine, not on `Controller<P>`.
  - `microscope-cli/src/present/` never imports `crate::cli`; `dap/` embeds `CommandSession` and never touches `ReplUi`.
- **Cross-repo compatibility**: `../services` pins `microscope-data` (zero-logic re-export facade) and `microscope-sql`. Keep facade re-exports intact or coordinate a lockstep PR in `../services`.
- **Unsafe & dependencies**: Never add `unsafe` or new dependencies without asking the user. All `unsafe` sites must be allowlisted in `scripts/unsafe-sites.sh` and tested with Miri. Use `cfg` target dependencies instead of adding new Cargo features.
- **When moving/renaming files or crates**, check: `scripts/unsafe-sites.sh`, `scripts/test-hygiene.sh`, `scripts/arch-hygiene.sh`, `justfile`, `.config/nextest.toml`, `Cargo.toml`, and `supply-chain/config.toml`.

## Engineering & Testing Practices

- Prefer simple, explicit designs and state machines over ad-hoc flag chains; make invalid states unrepresentable with newtypes.
- Isolate bug fixes from refactors and pair every bug fix with a regression test.
- Keep comments minimal and human-written: explain *why* (invariants, kernel/ABI quirks), prefer doc comments, and make invariants enforceable in types or tests rather than comments alone.
- Test each behavior once at its owning layer:
  - Pure parsers, codecs, SQL/expr/view logic, state machines → fast `--lib` unit & property tests (`just check`) + `fuzz/` at untrusted boundaries.
  - Default to `proptest!`, `prop_state_machine!`, golden snapshots, table-driven cases, and fuzz corpus seeds for bug fixes in parsers, codecs, evaluators, and state machines instead of standalone 80-line imperative tests.
  - `ptrace` / signal / `ESRCH` / DR0–DR3 kernel races → `FakeTrace` + `session_model.rs` in `microscope-engine` (do not mock happy-path debugger flows).
  - Real DWARF/ELF/unwind & language runtime semantics → batched real integration tests in `tests/`.
  - CLI, DAP, editors, Web UI → thin protocol, formatting, wiring, and sandbox tests only; do not re-test engine semantics in UI suites.
  - Hitting the 2,000-line test file cap (`scripts/test-hygiene.sh`) is a signal to introduce builders, tables, or property tests—never to clone helper preambles into an overflow file.
- Exercise production entry points (no test-only `pub` leaks or banned Cargo features: `fuzzing`, `loom`, `ring-lease`, `bpf-faults`, `bpf-walk-timing`, `testing`).
- Cloud E2E specs require `../services` (`just up`) via `just web e2e-cloud`; `just web-e2e` runs local Chromium E2E without Docker.

## Code Map

Workspace (`src/` thin facade + 23 `crates/microscope-*/` crates + `web/`):

- **Layer 0–1 (Foundation & Data):**
  - `microscope-primitives`: zero-dependency wire/telemetry enums, catalogs, shared test strategies (`wasm32`-clean)
  - `microscope-infra`: `credentials`, `timings/`, `pool`, `ring` (+ Miri tests in `tests/`)
  - `microscope-core`: core newtypes (`model/`), debugger `protocol`, `type_identity`, `view` protocol types
  - `microscope-symbols`: `#![forbid(unsafe_code)]` ELF/Mach-O/DWARF/gopclntab symbolization (`parse_object`) & `USCOPESY` container
  - `microscope-syscalls`: Linux x86-64 and Darwin arm64 (`@bsd`, `@mach`) syscall tables & decoders (`*.gen.rs` generated)
  - `microscope-capture`: columnar SoA `Capture`, `USCOPEOB` container, `CaptureRecorder`/`CaptureMerger`, `analysis/`, `view/`
  - `microscope-sanitize`: capture/text redaction & sanitizer policies
  - `microscope-sql`: SQL parser & capture query interpreter
  - `microscope-data`: zero-logic compatibility re-export facade for `../services`, `fuzz/`, and `examples/`
  - `microscope-cloud-wire`: agent/cloud HTTP wire types & `AgentArgs` CLI definition
  - `microscope-visual`: `microscope_visual_v1` host codec, validator, and `wasmi` visualizer runner
  - `microscope-wasm`: browser WASM capture engine (+ TS protocol parity tests in `tests/parity.rs`)
- **Layer 2 (Debuginfo & Evaluation):**
  - `microscope-debuginfo`: ELF, DWARF, gopclntab, GDB JIT, perf maps, JS source maps, `USCOPEIM` cache + `ImageExtension` hooks, stack unwinder (language-runtime-free)
  - `microscope-expr`: expression parser (`AmbiguousPrefix`), binder, IR, interpreter (zero `wasmi`)
  - `microscope-view-dsl`: `.views` DSL, built-in `views/*.views`, and isolated `wasmi` kernel runner
- **Layer 3 (Runtimes & Engine):**
  - `microscope-runtimes`: capability-split `RuntimeModel` traits + Go, Rust, Tokio runtimes
  - `microscope-lang-python`: CPython layouts (`PYTHON01` extension) & Python runtime
  - `microscope-lang-node`: V8 layouts (`V8NODE01` extension), Torque conformance, Node.js/V8 runtime
  - `microscope-engine`: Linux `ptrace`/eBPF/perf/CDP backend (`backend/linux/`) and macOS Mach/arm64 backend (`backend/macos/`, sole macOS `unsafe` file `sys.rs`), platform-neutral `inspect/` (`TargetView`), `post_mortem` (ELF + Mach-O `MH_CORE`), `process_atlas/`, staged `profiler/`, multi-process `group/`
- **Layer 4 (Surfaces & Tooling):**
  - `microscope-telemetry`: OTLP/telemetry export & ingestion
  - `microscope-agent`: remote fleet agent, Kubernetes discovery (`k8s.rs`), spooling & upload
  - `microscope-cli`: CLI/REPL (`cli/` with `CommandSession` + `ReplUi`), DAP (`dap/`), leaf formatting (`present/`)
  - `microscope-tools`: internal developer tools, `unwind-oracle`, benchmarks
  - `src/`: root public facade (`lib.rs`) and `microscope` binary (`main.rs`)
- **Non-Rust:** `web/` (SolidJS UI, Vitest `test/`, Playwright `e2e/`), `tests/` (grouped integration binaries + `fixtures/`), `fuzz/` (23 libFuzzer targets, including `visual_decode`), `bench/`, `sdk/` (`rust-probes` + language SDKs), `editors/` (VS Code, Neovim), `docs/` (VitePress).
