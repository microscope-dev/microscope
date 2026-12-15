# Agent Instructions

@README.md

We practice Kaizen in our development processes and are always on the lookout to improve. When you find a potential way to improve how we work, flag it to the user for review. Our goal is to maximize total system quality as well as efficiency in our work process.

## Engineering Practices

Always work in the repository’s Nix development environment. Enter it with `./scripts/dev.sh` from the repo root. All tools are pinned via the nix flake.

After any change to the dev shell, such as `flake.nix`, `flake.lock`, `bench/corpus/`, or the tokio fixture `Cargo.lock` files, run `just cache-push` with a Cachix write token in an exported `CACHIX_AUTH_TOKEN`. Amp orb setup fails until Cachix has the new shell.

Use the `justfile` for project tasks. Run `just --list` to see available recipes.

- Keep our systems and code as simple and straightforward as possible, avoiding fancy tricks unless we have specific reason (performance, security, etc.).
- Always ask yourself "what is the best possible architecture for the system and code". We are very open to refactoring our architecture to find global quality maximums.
    - When you find a bug, ask yourself "what is the best possible fix, even if it's a large change" rather than simply putting a local band-aid in place. Present options to the user to choose from if unsure.
- Use all common rust best practices to maintain a high code quality (handle errors rigorously, newtype, make invalid states unrepresentable, etc.).
- Prefer state machines instead of long, complicated logic chains when managing complex logic flows.
- Never add unsafe code without checking with the user. Keep unsafe blocks as small as possible and always test them with miri.
- Never add dependencies without checking with the user.
- When exploring the code, use `rg` to scope down your searches to save tokens.
- We practice poka-yoke wherever possible to ensure our systems are mistake proof.

## Commands

Every repo follows the same five-verb `just` contract (run `just --list` for the full list):

- `just check` — Fast (<5s) edit loop: diff-scoped fmt, invariant checks, crate-aware deterministic unit/property tests + workspace typecheck, and web lint+unit (in parallel). Run after every edit.
- `just verify` — Pre-push / PR gate: full lint, supply chain (`deny`/`vet`), integration suite, `miri`, web browser and e2e tests, and docs.
- `just stress` — Deep / nightly gate: `verify` plus CPU-loaded stress, 10k proptests, fuzz replay, `miri 8..64`, `bench-smoke`, `audit-bin`, and BPF tests.
- `just fmt` — Format all Rust and TypeScript/JSON files in place.
- `just dev` — Enter the hermetic Nix shell (set `MICROSCOPE_SHELL=core` on Amp hosted orbs for the lean shell, `web` for Chromium-only web work, or `compiler-matrix` for multi-version GCC/Clang testing).

Focused commands: `just test [FILTER]`, `just web [dev|lint|test|e2e]`, `just fuzz <TARGET|replay>`, `just tool <compiler-matrix|bench|dump|unwind-oracle|...>`.

## Testing

- Always ensure our feedback loops are as fast as possible.
- Test each behavior at one owning layer instead of re-testing it at every layer above:
  - Pure parsers, codecs, SQL/eval logic, and state machines → fast `--lib` unit and property tests (`just check`), plus `fuzz/` targets only at untrusted-input boundaries.
  - `ptrace` / signal / `ESRCH` / DR0–DR3 kernel races → `FakeTrace` + `session_model.rs` in `microscope-engine` (do not use mocks for happy-path debugger flows).
  - Real DWARF/ELF/unwind and Python/Node/Tokio/Go semantics → real integration tests against real compilers and runtimes, batched per process/session. Scope multi-version matrices to version- or layout-sensitive tests.
  - CLI, DAP, VS Code, and Web UI → thin protocol, formatting, wiring, and sandbox tests only; do not re-test engine semantics or backend HTTP validation rules in UI suites.
- Keep tests honest and lean: exercise production entry points (no test-only `pub` leaks or Cargo features), avoid mirror oracles and tests of test helpers, and never duplicate what a proptest or external oracle already covers.
- Run `just check` as you iterate, `just verify` before pushing or merging, and `just stress` when hunting concurrency/load bugs.
- Cloud web E2E specs require `../services` (`just up` there) and run via `just web e2e-cloud`; standalone `just web-e2e` runs local Chromium E2E without Docker.

## Style Guide

- Keep code comments minimal, high-level, and written in simple, human-like language.
    - Explain *why* things are the way they are (invariants, subtle ordering, kernel/ABI/runtime quirks), and explain *how* only for genuinely complicated logic.
    - Prefer doc comments (`//!`, `///`, `/** ... */`) over inline comments where possible. Avoid trivial comments that restate the code.
    - Never leave load-bearing assumptions solely to comments or documentation. Systems and code must be correct by construction.
- Keep source files under 1,500 lines and test files under 2,000 lines (enforced by `scripts/test-hygiene.sh`), organized so the code is easy to consume later.

## Code Map

Rust workspace (`src/` facade + `crates/microscope-*/`), plus a TypeScript web UI (`web/`).

- `crates/microscope-core/src/`: core newtypes (`Pid`, `Tid`, `model.rs`), shared protocol types (`protocol.rs`), `timings/`, `ring.rs`
- `crates/microscope-data/src/`: capture files (`capture/`), columnar object storage (`object/`), profile queries/diffs (`analysis/`), syscall tables (`syscalls/`, `*.gen.rs` are generated), sanitization (`sanitize/`), symbols (`symbols/`), shared view queries (`view/`)
- `crates/microscope-wasm/src/`: browser WASM capture engine
- `crates/microscope-eval/src/`: expression language (parse in `syntax/`, bind, IR, interpret) + `view/` type visualizer DSL & built-in visualizers (`views/*.views`)
- `crates/microscope-debuginfo/src/`: ELF, DWARF, gopclntab, CPython, V8, GDB JIT, perf maps, JS source maps (`debug_info/`), indexed/cached per-binary facts (`image/`), stack unwinding (`unwind/`)
- `crates/microscope-runtimes/src/`: language runtimes (`go/`, `python/`, `node/`, `rust/`, `tokio/`, futures)
- `crates/microscope-engine/src/`: ptrace tracer, run control, stepping, breakpoints/watchpoints, frames, memory, core dumps, BPF (`bpf/`), perf (`perf/`), CDP inspector, syscalls (`backend/linux/`), sampling profiler (`profiler/`), multi-process groups (`group.rs`)
- `crates/microscope-agent/src/`: remote machine agent, cloud, inventory, wire protocol
- `crates/microscope-cli/src/`: CLI/REPL (`cli/`), Debug Adapter Protocol (`dap/`), shared formatting (`present/`)
- `crates/microscope-tools/src/`: internal developer tools, unwind oracle, benchmarks (`src/bin/microscope-tools.rs`)
- `src/`: thin root facade (`lib.rs`) + binaries (`microscope`, `microscope-tools`)
- `web/`: SolidJS TypeScript UI (`src/`), Vitest unit/browser suites (`test/`), Playwright E2E (`e2e/`)
- `tests/`: grouped integration test binaries (`debugger`, `profiler`, `interfaces`, `dap`, `go`, `python`, `node`, `tokio`); `tests/fixtures/<lang>/` debuggee programs; `tests/support/` harness helpers
- `fuzz/`, `bench/`: fuzz targets, benchmarks (Miri tests live in `crates/microscope-core/tests/` and `sdk/rust-probes`)
- `sdk/`: in-process probe SDKs per language; `editors/`: VS Code and Neovim integrations; `docs/`: user docs (VitePress)
