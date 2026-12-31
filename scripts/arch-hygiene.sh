#!/usr/bin/env bash
# Mechanical architecture guardrails (Poka-Yoke):
#   1. Production Rust files <= 1,500 lines (non-test, non-*.gen.rs).
#   2. Inherent `impl StructName` blocks <= 6 production files per struct.
#   3. Every workspace crate carries the `not(test)` panic/unwrap deny lint.
#   4. Workspace crate DAG layering rules (direct + transitive via Cargo.toml).
#   5. Intra-crate layering boundaries (backend/linux, present, dap).
#   6. OS neutrality, backend isolation, and host-tool policy.
#   7. No middle dots as separators in text people read.
#   8. No leaked personal/local identifiers or host paths in tracked files.
#   9. No plan/placeholder scar tissue (`Phase N`, `epic N`, `Placeholder` UI).
#  10. Every fuzz target in `fuzz/Cargo.toml` has >= 1 seed in `fuzz/corpus/<target>/`.
#  11. No production crate/module-wide `#![allow(...)]` blankets (except allowlisted
#      `unsafe_code` with `reason`) and `reason = "..."` required on production
#      `#[allow(...)]` / `#[expect(...)]` attributes.

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

python3 - <<'PY'
import collections
import re
import subprocess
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
    rel = path.as_posix()
    if (
        name.endswith(".gen.rs")
        or name in {"tests.rs", "properties.rs", "fake.rs"}
        or name.endswith("_tests.rs")
        or rel == "crates/microscope-debuginfo/src/image/sample.rs"
    ):
        return True
    return "tests" in path.parts or "fake" in path.parts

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
        "microscope-lang-bun",
        "microscope-lang-node",
        "microscope-lang-python",
    ),
    "microscope-runtimes": (
        "microscope-expr",
        "microscope-view-dsl",
        "microscope-lang-bun",
        "microscope-lang-node",
        "microscope-lang-python",
    ),
    "microscope-expr": ("wasmi", "microscope-view-dsl"),
    "microscope-wasm": ("microscope-sql", "microscope-visual", "wasmi"),
    "microscope-visual-wasm": ("microscope-sql", "microscope-data"),
    "microscope-telemetry": ("microscope-engine",),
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
_CFG_TEST_ATTR_RE = re.compile(r"#\[cfg\((?:test|all\(\s*test\b[^)]*\))\)\]")

def _skip_rust_item(text: str, pos: int) -> int:
    """Advances past one Rust item starting at `pos` (after `#[cfg(test)]`),
    handling comments, strings, char literals, and balanced `{ ... }` or `;`."""
    n = len(text)
    depth = 0
    saw_brace = False
    i = pos
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            nl = text.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and nxt == "*":
            end = text.find("*/", i + 2)
            i = n if end == -1 else end + 2
            continue
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "{":
            depth += 1
            saw_brace = True
        elif ch == "}":
            depth -= 1
            if saw_brace and depth <= 0:
                return i + 1
        elif ch == ";" and not saw_brace and depth == 0:
            return i + 1
        i += 1
    return n

def strip_cfg_test_tail(text: str) -> str:
    """Strips every `#[cfg(test)]` / `#[cfg(all(test, ...))]` item from `text`
    without truncating subsequent production items."""
    out: list[str] = []
    cursor = 0
    while True:
        m = _CFG_TEST_ATTR_RE.search(text, cursor)
        if not m:
            out.append(text[cursor:])
            break
        out.append(text[cursor : m.start()])
        end = _skip_rust_item(text, m.end())
        out.append("\n" * text[m.start() : end].count("\n"))
        cursor = end
    return "".join(out)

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

# ---------------------------------------------------------------------------
# 6. Cross-OS engine neutrality, backend isolation, cfg allowlist, and host-tool policy
# ---------------------------------------------------------------------------
NEUTRAL_ENGINE_DIRS = (
    "control",
    "inspect",
    "profiler",
    "group",
    "process_atlas",
    "core_file",
    "target",
    "arch",
)
FORBIDDEN_NEUTRAL_RE = re.compile(
    r"\b(?:crate::backend::(?:linux|macos)|nix::|libc::|mach2::)"
)
for sub in NEUTRAL_ENGINE_DIRS:
    sub_dir = Path("crates/microscope-engine/src") / sub
    if not sub_dir.exists():
        continue
    for path in sorted(sub_dir.rglob("*.rs")):
        if is_ignored_test_or_gen(path):
            continue
        prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
        # Ignore comments so doc comments describing Linux/macOS APIs don't false-positive.
        code_lines = [
            line for line in prod.splitlines() if not line.lstrip().startswith("//")
        ]
        code = "\n".join(code_lines)
        match = FORBIDDEN_NEUTRAL_RE.search(code)
        if match:
            errors.append(
                f"os-neutrality: {path} references `{match.group(0)}` in OS-neutral production code"
            )

# backend/linux/ and backend/macos/ must never import each other.
for own, other in (("linux", "macos"), ("macos", "linux")):
    own_dir = Path(f"crates/microscope-engine/src/backend/{own}")
    if not own_dir.exists():
        continue
    other_re = re.compile(rf"\b(?:crate::backend|super)::{other}\b")
    for path in sorted(own_dir.rglob("*.rs")):
        if is_ignored_test_or_gen(path):
            continue
        prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
        if re.search(r"\bcrate::profiler\b", prod):
            errors.append(f"module-boundary: {path} must not import crate::profiler")
        code = "\n".join(
            line for line in prod.splitlines() if not line.lstrip().startswith("//")
        )
        if other_re.search(code):
            errors.append(f"backend-isolation: {path} must not import backend::{other}")

# cfg(target_os / cfg(target_arch production allowlist.
CFG_TARGET_ALLOWLIST = {
    # Infra allocator / timing / thread-pool / ring host hooks
    "crates/microscope-infra/src/timings/mod.rs",
    "crates/microscope-infra/src/timings/alloc.rs",
    "crates/microscope-infra/src/timings/counters.rs",
    "crates/microscope-infra/src/timings/cpu.rs",
    "crates/microscope-infra/src/pool.rs",
    "crates/microscope-infra/src/ring.rs",
    # Debuginfo mmap backing & host-arch default
    "crates/microscope-debuginfo/src/image/backing.rs",
    "crates/microscope-debuginfo/src/debug_info/mod.rs",
    "crates/microscope-debuginfo/src/debug_info/dwarf/mod.rs",
    # Build scripts
    "crates/microscope-engine/build.rs",
    "crates/microscope-lang-python/build.rs",
    "crates/microscope-lang-node/build.rs",
    "crates/microscope-lang-bun/build.rs",
    # Layer 4 host OS adapter seams
    "crates/microscope-telemetry/src/sys.rs",
    "crates/microscope-cli/src/sys.rs",
    "crates/microscope-agent/src/run.rs",
    # Developer tools & root binary entrypoints
    "crates/microscope-tools/src/tools/mod.rs",
    "src/lib.rs",
    "src/main.rs",
    "src/bin/microscope-tools.rs",
}
CFG_TARGET_RE = re.compile(
    r"\bcfg(?:_attr)?!\s*\((?![^)]*target_arch\s*=\s*\"wasm32\")[^)]*target_(?:os|arch)"
    r"|\bcfg\s*\((?![^)]*target_arch\s*=\s*\"wasm32\")[^)]*target_(?:os|arch)"
)
for path in sorted(prod_files):
    rel = path.as_posix()
    if (
        rel.startswith("crates/microscope-engine/src/backend/")
        or rel in CFG_TARGET_ALLOWLIST
        or rel.startswith("crates/microscope-wasm/")
    ):
        continue
    prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
    code = "\n".join(
        line for line in prod.splitlines() if not line.lstrip().startswith("//")
    )
    if CFG_TARGET_RE.search(code):
        errors.append(
            f"cfg-hygiene: {rel} uses target_os/target_arch outside engine/src/backend/ and the allowlist"
        )

# PlatformCapabilities::for_os must match TargetOs exhaustively with no wildcard arm.
cap_file = Path("crates/microscope-engine/src/target/capability.rs")
if cap_file.exists():
    cap_text = cap_file.read_text(encoding="utf-8")
    m = re.search(r"pub const fn for_os\s*\([^)]*\)\s*->\s*Self\s*\{(.*?)\n    \}", cap_text, re.S)
    if not m:
        errors.append("capabilities: could not locate PlatformCapabilities::for_os")
    elif re.search(r"^\s*_\s*=>", m.group(1), re.M):
        errors.append("capabilities: PlatformCapabilities::for_os must not have a wildcard `_ =>` arm")

# Host binary invocations outside /nix/store must stay within the AGENTS.md macOS allowlist.
ALLOWED_HOST_TOOLS = {
    "/usr/bin/lldb",
    "/usr/bin/codesign",
    "/usr/bin/security",
    "/usr/sbin/spctl",
    "/usr/bin/pkgbuild",
    "/usr/bin/productbuild",
    "/usr/bin/xcrun",
    "/usr/bin/sample",
    "/usr/bin/vmmap",
    "/usr/bin/leaks",
}
HOST_CMD_RE = re.compile(r'Command::new\(\s*"(/(?:usr|opt)/[^"]+)"\s*\)')
FORBIDDEN_PREFIX_RE = re.compile(r'Command::new\(\s*"(?:/opt/homebrew|/usr/local)/[^"]*"\s*\)')
for path in sorted(prod_files):
    prod = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
    for match in FORBIDDEN_PREFIX_RE.finditer(prod):
        errors.append(f"host-tool-policy: {path} invokes forbidden host prefix: {match.group(0)}")
    for match in HOST_CMD_RE.finditer(prod):
        tool = match.group(1)
        if tool not in ALLOWED_HOST_TOOLS:
            errors.append(
                f"host-tool-policy: {path} invokes unallowlisted host binary `{tool}`"
            )

# ---------------------------------------------------------------------------
# 7. Middle dots as separators. A doubled dot stands for an unreadable byte.
# ---------------------------------------------------------------------------
dot_pat = re.compile("(?<!\u00b7)\u00b7(?!\u00b7)|&middot;|\\\\u00b7", re.I)
web_files = [
    p
    for root in ("web/src", "views")
    for p in Path(root).rglob("*")
    if p.suffix in {".ts", ".tsx", ".js", ".css", ".views"}
]
for path in sorted(prod_files + web_files):
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if dot_pat.search(line):
            errors.append(f"separator: {path}:{number} uses a middle dot; use a comma or spacing")

# ---------------------------------------------------------------------------
# 8. No leaked personal/local identifiers or host paths in tracked files
# ---------------------------------------------------------------------------
PERSONAL_ID_RE = re.compile(r"\b(?:jcalabro|jlinux\d*|jmac\d*)\b", re.I)
HOME_PATH_RE = re.compile(r"(?:^|[^A-Za-z0-9_.\-])/(?:home|Users)/([a-z][a-z0-9._-]*)")
SYNTHETIC_USERS = frozenset({"alice", "ann", "bob", "dev", "example", "me", "u", "user"})

def is_test_or_fixture_path(rel: str) -> bool:
    p = Path(rel)
    if (
        rel.startswith(("tests/", "web/test/", "web/e2e/"))
        or p.name in {"tests.rs", "properties.rs", "fake.rs"}
        or p.name.endswith("_tests.rs")
        or "tests" in p.parts
        or "fixtures" in p.parts
    ):
        return True
    return False

tracked_files = subprocess.check_output(
    ["git", "ls-files"], text=True
).splitlines()

for rel in tracked_files:
    if (
        rel.startswith("docs/")
        or rel == "scripts/arch-hygiene.sh"
        or rel.endswith((".lock", "pnpm-lock.yaml", ".wasm", ".png", ".jpg", ".ico"))
    ):
        continue
    path = Path(rel)
    if not path.is_file():
        continue
    raw_bytes = path.read_bytes()
    if b"\x00" in raw_bytes[:8192]:
        continue
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError:
        continue

    for number, line in enumerate(text.splitlines(), 1):
        match = PERSONAL_ID_RE.search(line)
        if match:
            errors.append(
                f"leaked-identifier: {rel}:{number} contains personal/local identifier `{match.group(0)}`"
            )

    if path.suffix == ".rs" and not is_test_or_fixture_path(rel):
        # Production Rust: disallow any /home/<user> or /Users/<user>; inside
        # #[cfg(test)] items allow only generic synthetic usernames.
        prod_text = strip_cfg_test_tail(text)
        for number, line in enumerate(prod_text.splitlines(), 1):
            match = HOME_PATH_RE.search(line)
            if match:
                errors.append(
                    f"leaked-path: {rel}:{number} contains local home path `{match.group(0).strip()}` in production code"
                )
        for number, line in enumerate(text.splitlines(), 1):
            for match in HOME_PATH_RE.finditer(line):
                if match.group(1) not in SYNTHETIC_USERS:
                    errors.append(
                        f"leaked-path: {rel}:{number} contains non-synthetic home path `{match.group(0).strip()}`"
                    )
    else:
        in_test_file = is_test_or_fixture_path(rel)
        for number, line in enumerate(text.splitlines(), 1):
            for match in HOME_PATH_RE.finditer(line):
                user = match.group(1)
                if not (in_test_file and user in SYNTHETIC_USERS):
                    errors.append(
                        f"leaked-path: {rel}:{number} contains local home path `{match.group(0).strip()}`"
                    )

# ---------------------------------------------------------------------------
# 9. No plan/placeholder scar tissue (`Phase N`, `epic N`, `Placeholder` UI)
# ---------------------------------------------------------------------------
PHASE_SCAR_RE = re.compile(r"\bPhase\s+[0-9]")
for root in (Path("crates"), Path("src")):
    if not root.exists():
        continue
    for path in sorted(root.rglob("*.rs")):
        if path.name.endswith(".gen.rs"):
            continue
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            stripped = line.lstrip()
            if (
                stripped.startswith("//")
                or stripped.startswith("/*")
                or stripped.startswith("*")
            ) and PHASE_SCAR_RE.search(line):
                errors.append(
                    f"scar-tissue: {path}:{number} references plan milestone `{PHASE_SCAR_RE.search(line).group(0)}`"
                )

EPIC_SCAR_RE = re.compile(r"\bepic\s+[0-9]", re.I)
PLACEHOLDER_UI_RE = re.compile(r"\bPlaceholder\b")
web_src_dir = Path("web/src")
if web_src_dir.exists():
    for path in sorted(web_src_dir.rglob("*")):
        if not path.is_file() or path.suffix not in {".ts", ".tsx", ".js", ".jsx", ".css"}:
            continue
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            epic_match = EPIC_SCAR_RE.search(line)
            if epic_match:
                errors.append(
                    f"scar-tissue: {path}:{number} references `{epic_match.group(0)}`"
                )
            if PLACEHOLDER_UI_RE.search(line) and "/Placeholder" not in line:
                errors.append(
                    f"scar-tissue: {path}:{number} contains `Placeholder` UI string"
                )

# ---------------------------------------------------------------------------
# 10. Every fuzz target in fuzz/Cargo.toml has >= 1 corpus seed
# ---------------------------------------------------------------------------
fuzz_manifest = Path("fuzz/Cargo.toml")
if fuzz_manifest.exists():
    fuzz_data = tomllib.loads(fuzz_manifest.read_text(encoding="utf-8"))
    registered_targets: set[str] = set()
    for bin_entry in fuzz_data.get("bin", []):
        target_name = bin_entry["name"]
        target_path = Path("fuzz") / bin_entry["path"]
        registered_targets.add(target_path.as_posix())
        corpus_dir = Path("fuzz/corpus") / target_name
        seeds = [f for f in corpus_dir.rglob("*") if f.is_file()] if corpus_dir.exists() else []
        if not seeds:
            errors.append(
                f"fuzz-seeds: fuzz target `{target_name}` ({target_path}) has 0 seeds in {corpus_dir}/"
            )
    for target_file in sorted(Path("fuzz/fuzz_targets").glob("*.rs")):
        if target_file.as_posix() not in registered_targets:
            errors.append(
                f"fuzz-seeds: {target_file} is not registered as a [[bin]] in fuzz/Cargo.toml"
            )

# ---------------------------------------------------------------------------
# 11. Production lint-blanket & `reason = "..."` enforcement
# ---------------------------------------------------------------------------
def load_unsafe_allowlist() -> set[str]:
    script = Path("scripts/unsafe-sites.sh")
    if not script.exists():
        return set()
    m = re.search(r"allowed=\((.*?)\)", script.read_text(encoding="utf-8"), re.S)
    if not m:
        return set()
    entries: set[str] = set()
    for line in m.group(1).splitlines():
        item = line.split("#", 1)[0].strip()
        if item:
            entries.add(item)
    return entries

def iter_rust_attributes(text: str):
    """Yields `(line_no, is_inner, attr_text)` for Rust attributes outside strings/comments."""
    i = 0
    n = len(text)
    line = 1
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch == "/" and nxt == "/":
            nl = text.find("\n", i + 2)
            if nl == -1:
                break
            line += 1
            i = nl + 1
            continue
        if ch == "/" and nxt == "*":
            # Nested block comments.
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "\n":
                    line += 1
                elif text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    i += 2
                    continue
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    i += 2
                    continue
                i += 1
            continue
        # Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if ch == "r" and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_") or (text[i - 1] in "bc" and (i == 1 or not (text[i - 2].isalnum() or text[i - 2] == "_")))):
            j = i + 1
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                j += 1
                end_seq = '"' + ("#" * hashes)
                end_pos = text.find(end_seq, j)
                if end_pos == -1:
                    break
                line += text[i : end_pos + len(end_seq)].count("\n")
                i = end_pos + len(end_seq)
                continue
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    if i + 1 < n and text[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if text[i] == "\n":
                    line += 1
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "'" and i + 2 < n:
            # Char literal (distinguished from lifetime by closing `'`).
            if text[i + 1] == "\\":
                end_q = text.find("'", i + 2)
                if end_q != -1 and end_q - i <= 12 and "\n" not in text[i:end_q]:
                    i = end_q + 1
                    continue
            elif text[i + 2] == "'":
                i += 3
                continue
        if ch == "#" and (nxt == "[" or (nxt == "!" and i + 2 < n and text[i + 2] == "[")):
            start = i
            start_line = line
            is_inner = nxt == "!"
            j = i + (3 if is_inner else 2)
            depth = 1
            in_str = False
            while j < n and depth > 0:
                c = text[j]
                if c == "\n":
                    line += 1
                if in_str:
                    if c == "\\":
                        if j + 1 < n and text[j + 1] == "\n":
                            line += 1
                        j += 2
                        continue
                    if c == '"':
                        in_str = False
                else:
                    if c == '"':
                        in_str = True
                    elif c == "[":
                        depth += 1
                    elif c == "]":
                        depth -= 1
                j += 1
            yield start_line, is_inner, text[start:j]
            i = j
            continue
        i += 1

UNSAFE_ALLOWLIST = load_unsafe_allowlist()
INNER_ALLOW_RE = re.compile(r"^#!\[(?:cfg_attr\([^,]+,\s*)?(?:allow|expect)\s*\(")
INNER_UNSAFE_ONLY_RE = re.compile(
    r'^#!\[allow\(\s*unsafe_code\s*,\s*reason\s*=\s*"[^"]+"\s*,?\s*\)\]$'
)
OUTER_LINT_RE = re.compile(r"^#\[(?:cfg_attr\([^,]+,\s*)?(?:allow|expect)\s*\(")
CFG_TEST_ONLY_ATTR_RE = re.compile(r"^#\[cfg_attr\(\s*(?:test|all\(\s*test\b)")
HAS_REASON_RE = re.compile(r'\breason\s*=\s*"[^"]+"')

for path in sorted(prod_files):
    rel = path.as_posix()
    prod_text = strip_cfg_test_tail(path.read_text(encoding="utf-8"))
    for line_no, is_inner, attr in iter_rust_attributes(prod_text):
        compact = " ".join(attr.split())
        if is_inner and INNER_ALLOW_RE.match(compact):
            if not (rel in UNSAFE_ALLOWLIST and INNER_UNSAFE_ONLY_RE.match(compact)):
                errors.append(
                    f"lint-blanket: {rel}:{line_no} uses crate/module-wide `{compact}`; "
                    f"fix the lint or scope to individual items with a `reason`"
                )
        elif not is_inner and OUTER_LINT_RE.match(compact):
            if CFG_TEST_ONLY_ATTR_RE.match(compact):
                continue
            if not HAS_REASON_RE.search(compact):
                errors.append(
                    f"lint-reason: {rel}:{line_no} is missing `reason = \"...\"` on `{compact}`"
                )

if errors:
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(1)
PY
