#!/usr/bin/env bash
# Mechanical Python syntax, lint, and complexity guardrails (Poka-Yoke):
#   1. Bytecode syntax compilation (`py_compile`) of `agent/*.py`, the combined
#      agent bundle, `launch.py`, and `scripts/*.py` (without polluting __pycache__).
#   2. Runtime agent/launch size & hygiene caps:
#      - <= 600 lines per file
#      - <= 120 lines per function/method
#      - zero bare `except:` clauses
#      - every non-reraising `except Exception` / `except BaseException` carries
#        an explicit `# fail-safe:` or `# user-eval:` rationale
#      - `global` statements capped (<= 2 total across `agent/`, 0 in `launch.py`)
#      - zero `print(`, `breakpoint(`, or `pdb` calls in injected runtime code
#   3. Syntax and bare-except/debugger checks on `scripts/*.py`.
#   4. Optional `ruff check` when `ruff` is present in PATH.

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

python3 - <<'PY'
import ast
import py_compile
import sys
import tempfile
from pathlib import Path

MAX_RUNTIME_FILE_LINES = 600
MAX_RUNTIME_FN_LINES = 120
MAX_AGENT_GLOBALS = 2

errors: list[str] = []

agent_dir = Path("crates/microscope-lang-python/src/runtime/agent")
agent_files = sorted(agent_dir.glob("*.py")) if agent_dir.exists() else []
launch_file = Path("crates/microscope-lang-python/src/runtime/launch.py")
script_files = sorted(Path("scripts").glob("*.py")) if Path("scripts").exists() else []

if not agent_files:
    errors.append(f"missing modular agent sources in {agent_dir}")
if not launch_file.exists():
    errors.append(f"missing {launch_file}")

runtime_files = list(agent_files) + ([launch_file] if launch_file.exists() else [])

def handler_reraises(handler: ast.ExceptHandler) -> bool:
    return any(isinstance(node, ast.Raise) for node in ast.walk(handler))

def is_broad_exception_type(exc_type: ast.expr | None) -> str | None:
    if exc_type is None:
        return "bare"
    if isinstance(exc_type, ast.Name) and exc_type.id in ("Exception", "BaseException"):
        return exc_type.id
    if isinstance(exc_type, ast.Tuple):
        for elt in exc_type.elts:
            if isinstance(elt, ast.Name) and elt.id in ("Exception", "BaseException"):
                return elt.id
    return None

def check_compile(path: Path, tmpdir: Path, label: str | None = None) -> None:
    try:
        out = tmpdir / f"{(label or path.as_posix()).replace('/', '_')}.pyc"
        py_compile.compile(str(path), cfile=str(out), doraise=True)
    except py_compile.PyCompileError as exc:
        errors.append(f"syntax: {label or path}: {exc}")

with tempfile.TemporaryDirectory() as td:
    tmpdir = Path(td)

    # 1. Bytecode compile every individual file + combined agent bundle.
    for path in runtime_files + script_files:
        check_compile(path, tmpdir)

    if agent_files:
        combined = "\n".join(p.read_text(encoding="utf-8") for p in agent_files)
        combined_path = tmpdir / "combined_agent.py"
        combined_path.write_text(combined, encoding="utf-8")
        check_compile(combined_path, tmpdir, label="combined_agent.py")

    # 2. Structural & exception hygiene checks on runtime agent/launch Python.
    agent_globals = 0
    for path in runtime_files:
        source = path.read_text(encoding="utf-8")
        lines = source.splitlines()
        if len(lines) > MAX_RUNTIME_FILE_LINES:
            errors.append(
                f"file-size: {path} has {len(lines)} lines (limit {MAX_RUNTIME_FILE_LINES})"
            )

        try:
            tree = ast.parse(source, filename=str(path))
        except SyntaxError as exc:
            errors.append(f"parse: {path}: {exc}")
            continue

        file_globals = 0
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                span = (node.end_lineno or node.lineno) - node.lineno + 1
                if span > MAX_RUNTIME_FN_LINES:
                    errors.append(
                        f"fn-size: {path}:{node.lineno} `{node.name}` is {span} lines "
                        f"(limit {MAX_RUNTIME_FN_LINES})"
                    )
            elif isinstance(node, ast.Global):
                file_globals += 1
            elif isinstance(node, ast.ExceptHandler):
                kind = is_broad_exception_type(node.type)
                if kind == "bare":
                    errors.append(f"bare-except: {path}:{node.lineno} uses bare `except:`")
                elif kind in ("Exception", "BaseException"):
                    line_text = lines[node.lineno - 1] if 0 < node.lineno <= len(lines) else ""
                    if not handler_reraises(node) and not (
                        "# fail-safe:" in line_text or "# user-eval:" in line_text
                    ):
                        errors.append(
                            f"broad-except: {path}:{node.lineno} catches `{kind}` without "
                            f"re-raising or an explicit `# fail-safe:` / `# user-eval:` comment"
                        )
            elif isinstance(node, ast.Call):
                func = node.func
                if isinstance(func, ast.Name) and func.id in ("print", "breakpoint"):
                    errors.append(
                        f"forbidden-call: {path}:{node.lineno} calls `{func.id}()` in runtime code"
                    )
                elif (
                    isinstance(func, ast.Attribute)
                    and isinstance(func.value, ast.Name)
                    and func.value.id == "pdb"
                ):
                    errors.append(
                        f"forbidden-call: {path}:{node.lineno} calls `pdb.{func.attr}()` in runtime code"
                    )

        if path == launch_file and file_globals > 0:
            errors.append(f"global-state: {path} uses {file_globals} `global` statement(s) (limit 0)")
        elif path != launch_file:
            agent_globals += file_globals

    if agent_globals > MAX_AGENT_GLOBALS:
        errors.append(
            f"global-state: agent/*.py uses {agent_globals} `global` statements "
            f"(limit {MAX_AGENT_GLOBALS}); keep mutable state on `_AgentState`"
        )

    # 3. Cleanliness checks on scripts/*.py.
    for path in script_files:
        source = path.read_text(encoding="utf-8")
        try:
            tree = ast.parse(source, filename=str(path))
        except SyntaxError as exc:
            errors.append(f"parse: {path}: {exc}")
            continue
        for node in ast.walk(tree):
            if isinstance(node, ast.ExceptHandler) and node.type is None:
                errors.append(f"bare-except: {path}:{node.lineno} uses bare `except:`")
            elif isinstance(node, ast.Call):
                func = node.func
                if isinstance(func, ast.Name) and func.id == "breakpoint":
                    errors.append(f"forbidden-call: {path}:{node.lineno} calls `breakpoint()`")
                elif (
                    isinstance(func, ast.Attribute)
                    and isinstance(func.value, ast.Name)
                    and func.value.id == "pdb"
                    and func.attr == "set_trace"
                ):
                    errors.append(f"forbidden-call: {path}:{node.lineno} calls `pdb.set_trace()`")

if errors:
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(1)
PY

if command -v ruff >/dev/null 2>&1; then
    ruff check crates/microscope-lang-python/src/runtime/agent \
        crates/microscope-lang-python/src/runtime/launch.py \
        scripts/*.py
fi

PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_*.py'
