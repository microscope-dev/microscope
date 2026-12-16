#!/usr/bin/env bash
# Mechanical architecture guardrails (Poka-Yoke):
#   1. Production Rust files <= 1,500 lines (non-test, non-*.gen.rs).
#   2. Inherent `impl StructName` blocks <= 6 production files per struct.
#   3. Every workspace crate carries the `not(test)` panic/unwrap deny lint.
#   4. Workspace crate DAG layering rules (direct + transitive via Cargo.toml).
#   5. Intra-crate layering boundaries (backend/linux, present, dap).

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

python3 - <<'PY'
import collections
import re
import sys
import tomllib
from pathlib import Path

MAX_PROD_LINES = 1500
MAX_IMPL_FILES = 6

REQUIRED_DENY_LINTS = (
    "clippy::expect_used",
    "clippy::panic",
    "clippy::todo",
    "clippy::unimplemented",
    "clippy::unreachable",
    "clippy::unwrap_used",
)

errors: list[str] = []


def is_ignored_test_or_gen(path: Path) -> bool:
    name = path.name
    if (
        name.endswith(".gen.rs")
        or name in {"tests.rs", "properties.rs", "fake.rs", "sample.rs"}
        or name.endswith("_tests.rs")
    ):
        return True
    return "tests" in path.parts


# ---------------------------------------------------------------------------
# 1 & 2. File size cap (<= 1,500 LOC) and inherent `impl` sprawl cap (<= 6)
# ---------------------------------------------------------------------------
impl_pat = re.compile(
    r"^\s*impl(?:<[^>]*>)?\s+([A-Z][A-Za-z0-9_]*)\b(?!.*\bfor\b)", re.M
)
impl_files: dict[tuple[str, str, str], set[str]] = collections.defaultdict(set)

prod_files = [
    p
    for root in (Path("crates"), Path("src"))
    if root.exists()
    for p in root.rglob("*.rs")
    if not is_ignored_test_or_gen(p)
]

for path in sorted(prod_files):
    text = path.read_text(encoding="utf-8")
    line_count = text.count("\n") + (0 if not text or text.endswith("\n") else 1)
    if line_count > MAX_PROD_LINES:
        errors.append(
            f"file-size: {path} has {line_count} lines (limit {MAX_PROD_LINES}); split into focused submodules"
        )

    parts = path.parts
    if parts[0] == "crates":
        crate = parts[1]
        # Top-level module inside `crates/<crate>/src/` distinguishes sibling
        # structs sharing a common name (e.g. `cli::Session` vs `dap::Session`).
        top_mod = parts[3] if len(parts) > 3 and parts[2] == "src" else ""
        if top_mod.endswith(".rs"):
            top_mod = top_mod[:-3]
    else:
        crate = "root"
        top_mod = ""

    for match in impl_pat.finditer(text):
        struct_name = match.group(1)
        impl_files[(crate, top_mod, struct_name)].add(str(path))

for (crate, top_mod, struct_name), files in sorted(impl_files.items()):
    if len(files) > MAX_IMPL_FILES:
        scope = f"{crate}::{top_mod}::{struct_name}" if top_mod else f"{crate}::{struct_name}"
        errors.append(
            f"impl-sprawl: {scope} has inherent impl blocks in {len(files)} files "
            f"(limit {MAX_IMPL_FILES}): {', '.join(sorted(files))}"
        )


# ---------------------------------------------------------------------------
# 3. Strict `not(test)` panic/unwrap deny lint on every workspace crate
# ---------------------------------------------------------------------------
crate_roots = sorted(Path("crates").glob("*/src/lib.rs")) + [Path("src/main.rs")]
cfg_attr_pat = re.compile(r"#!\[cfg_attr\(\s*not\(test\)\s*,\s*deny\(([^)]*)\)\s*\)\]", re.S)

for root in crate_roots:
    if not root.exists():
        continue
    text = root.read_text(encoding="utf-8")
    denied: set[str] = set()
    for match in cfg_attr_pat.finditer(text):
        for item in match.group(1).split(","):
            token = item.strip()
            if token:
                denied.add(token)
    missing = [lint for lint in REQUIRED_DENY_LINTS if lint not in denied]
    if missing:
        errors.append(
            f"strict-lints: {root} is missing not(test) deny lints: {', '.join(missing)}"
        )

symbols_lib = Path("crates/microscope-symbols/src/lib.rs")
if symbols_lib.exists() and "#![forbid(unsafe_code)]" not in symbols_lib.read_text(encoding="utf-8"):
    errors.append("unsafe-policy: crates/microscope-symbols/src/lib.rs must declare #![forbid(unsafe_code)]")


# ---------------------------------------------------------------------------
# 4. Crate-layer DAG rules (direct + transitive non-dev dependencies)
# ---------------------------------------------------------------------------
direct_deps: dict[str, set[str]] = {}
workspace_crates: set[str] = set()


def collect_deps(table: dict) -> set[str]:
    names: set[str] = set()
    for key, val in table.get("dependencies", {}).items():
        if isinstance(val, dict) and "package" in val:
            names.add(val["package"])
        else:
            names.add(key)
    for target_cfg in table.get("target", {}).values():
        if isinstance(target_cfg, dict):
            for key, val in target_cfg.get("dependencies", {}).items():
                if isinstance(val, dict) and "package" in val:
                    names.add(val["package"])
                else:
                    names.add(key)
    return names


for manifest in sorted(Path("crates").glob("*/Cargo.toml")):
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    pkg_name = data["package"]["name"]
    workspace_crates.add(pkg_name)
    direct_deps[pkg_name] = collect_deps(data)


def transitive_deps(crate: str) -> set[str]:
    seen: set[str] = set()
    stack = list(direct_deps.get(crate, ()))
    while stack:
        dep = stack.pop()
        if dep in seen:
            continue
        seen.add(dep)
        if dep in direct_deps:
            stack.extend(direct_deps[dep])
    return seen


# `microscope-primitives` may depend on zero workspace crates (only external + microscope-probes).
prim_ws_deps = (direct_deps.get("microscope-primitives", set()) & workspace_crates) - {
    "microscope-probes"
}
if prim_ws_deps:
    errors.append(
        f"crate-dag: microscope-primitives must not depend on workspace crates: {sorted(prim_ws_deps)}"
    )

FORBIDDEN_EDGES: dict[str, tuple[str, ...]] = {
    "microscope-core": (
        "microscope-capture",
        "microscope-data",
        "microscope-expr",
        "microscope-view-dsl",
    ),
    "microscope-symbols": ("microscope-core",),
    "microscope-debuginfo": (
        "microscope-capture",
        "microscope-data",
        "microscope-expr",
        "microscope-view-dsl",
        "microscope-runtimes",
        "microscope-lang-node",
        "microscope-lang-python",
    ),
    "microscope-runtimes": (
        "microscope-expr",
        "microscope-view-dsl",
        "microscope-lang-node",
        "microscope-lang-python",
    ),
    "microscope-expr": ("wasmi", "microscope-view-dsl"),
    "microscope-wasm": ("microscope-sql",),
    "microscope-cli": ("microscope-agent", "kube", "k8s-openapi"),
}

for crate, forbidden in FORBIDDEN_EDGES.items():
    if crate not in direct_deps:
        continue
    reachable = transitive_deps(crate)
    for bad in forbidden:
        if bad in reachable:
            errors.append(f"crate-dag: {crate} must not depend on {bad}")


# ---------------------------------------------------------------------------
# 5. Intra-crate module boundaries
# ---------------------------------------------------------------------------
def strip_cfg_test_tail(text: str) -> str:
    idx = text.find("#[cfg(test)]")
    return text if idx == -1 else text[:idx]


linux_backend_dir = Path("crates/microscope-engine/src/backend/linux")
if linux_backend_dir.exists():
    for path in sorted(linux_backend_dir.rglob("*.rs")):
        if is_ignored_test_or_gen(path):
            continue
        prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
        if re.search(r"\bcrate::profiler\b", prod):
            errors.append(f"module-boundary: {path} must not import crate::profiler")

present_dir = Path("crates/microscope-cli/src/present")
if present_dir.exists():
    for path in sorted(present_dir.rglob("*.rs")):
        if is_ignored_test_or_gen(path):
            continue
        prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
        if re.search(r"\bcrate::cli\b", prod):
            errors.append(f"module-boundary: {path} must not import crate::cli")

dap_dir = Path("crates/microscope-cli/src/dap")
if dap_dir.exists():
    for path in sorted(dap_dir.rglob("*.rs")):
        if is_ignored_test_or_gen(path):
            continue
        prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
        if re.search(r"\bReplUi\b", prod):
            errors.append(f"module-boundary: {path} must not reference ReplUi")

if errors:
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(1)
PY
