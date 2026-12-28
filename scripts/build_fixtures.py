#!/usr/bin/env python3
"""Parallel, incrementally-cached test fixture builder for Microscope."""

from __future__ import annotations

import concurrent.futures
import filecmp
import glob
import os
import platform
import re
import shlex
import shutil
import stat
import subprocess
import sys
import threading
from pathlib import Path

ROOT = Path.cwd()
OUT = Path("build/test-programs")
STAMPS = OUT / ".stamps"
CACHE_TMP = Path("build/fixture-cache")
FIXTURES = Path("tests/fixtures")
C_DIR, CPP_DIR, GO_DIR, RUST_DIR, ZIG_DIR = (FIXTURES / d for d in ("c", "cpp", "go", "rust", "zig"))
TOKIO_DIR, TOKIO_TARGET = RUST_DIR / "tokio", Path("build/tokio-target")

SUITE_STAMP, SUITE_OUTPUTS, TOKIO_OUTPUTS = OUT / ".suite.stamp", OUT / ".suite.outputs", OUT / ".tokio.outputs"
FRAME_ORACLE_SCRIPT = Path("scripts/frame-variables-oracle.py")
STACK_GUARD, COROUTINE_ORACLE, GOSYM_ORACLE = OUT / "stack-guard-mappings", OUT / "coroutine-oracle", OUT / "gosym-oracle"
SYMBOL_ORACLE_DIR, DISASM_ORACLE_DIR = OUT / "symbol-oracles", OUT / "disassembly-oracles"

CORE_DEFAULT, CORE_HEADERLESS, CORE_HEADERS_ONLY, CORE_MEMORYLESS = "0x33", "0x23", "0x10", "0x0"
TOKIO_ALL = ("std-async", "panics", "workers", "server", "drivers", "steps", "cancel", "shapes", "values", "runtimes", "blocking", "migrate", "deadlock")
TOKIO_LTS = ("workers", "server", "drivers", "steps", "values", "runtimes", "blocking", "migrate", "deadlock")
TOKIO_LTS_RELEASES = ("1.51", "1.53")

CHECKOUT = f"checkout={ROOT}"
MAX_JOBS = max(1, int(os.environ.get("MICROSCOPE_FIXTURE_JOBS") or os.cpu_count() or 4))

if "NIX_CFLAGS_COMPILE" in os.environ:
    os.environ["NIX_CFLAGS_COMPILE"] = " ".join(re.sub(r"-frandom-seed=\S+", "", os.environ["NIX_CFLAGS_COMPILE"]).split())
for _py_var in ("_PYTHON_SYSCONFIGDATA_NAME", "PYTHONHOME", "PYTHONPATH"):
    os.environ.pop(_py_var, None)


class BuildError(RuntimeError):
    pass


class State:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.versions: dict[str, str] = {}
        self.rebuilt: dict[Path, bool] = {}
        self.declared: set[Path] = set()
        self.active_stamps: set[Path] = set()
        self.go_info: tuple[str, str, str] | None = None
        self.zig_version: str | None = None
        self.crt_files: tuple[str, str] | None = None

    def track(self, *paths: Path) -> None:
        with self.lock:
            self.declared.update(paths)

    def track_tree(self, directory: Path) -> None:
        if directory.exists():
            found = [Path(r) / f for r, _, fs in os.walk(directory) for f in fs]
            with self.lock:
                self.declared.update(found)

    def record_rebuilt(self, path: Path, was_rebuilt: bool) -> None:
        with self.lock:
            self.rebuilt[path] = was_rebuilt
            self.declared.add(path)

    def was_rebuilt(self, path: Path) -> bool:
        with self.lock:
            return self.rebuilt.get(path, True)

    def stamp_path(self, key: str) -> Path:
        safe = re.sub(r"[^a-zA-Z0-9._-]+", "_", key.replace("/", "__"))
        p = STAMPS / f"{safe}.stamp"
        with self.lock:
            self.active_stamps.add(p)
        return p


STATE = State()


def log(tag: str, msg: str | Path) -> None:
    print(f"[{tag:<6}] {msg}", flush=True)


def run_cmd(cmd: list[str], *, extra_env: dict[str, str | None] | None = None, cwd: Path | None = None, capture: bool = False, check: bool = True) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["NIX_HARDENING_ENABLE"] = ""
    if extra_env:
        for k, v in extra_env.items():
            env.pop(k, None) if v is None else env.__setitem__(k, v)
    try:
        res = subprocess.run(cmd, cwd=cwd, env=env, text=True, stdout=subprocess.PIPE if capture else None, stderr=subprocess.STDOUT if capture else None)
    except FileNotFoundError as exc:
        raise BuildError(f"tool not found on PATH: {cmd[0]}") from exc
    if check and res.returncode != 0:
        detail = f"\n{res.stdout}" if capture and res.stdout else ""
        raise BuildError(f"command failed ({res.returncode}): {shlex.join(cmd)}{detail}")
    return res


def require_env(name: str) -> str:
    val = os.environ.get(name, "")
    if not val:
        raise BuildError(f"{name} is unset; build inside the Nix shell")
    return val


def write_atomic(path: Path, content: str | bytes, executable: bool = False) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{threading.get_ident()}.tmp")
    tmp.write_bytes(content) if isinstance(content, bytes) else tmp.write_text(content, encoding="utf-8")
    if executable:
        tmp.chmod(0o755)
    os.replace(tmp, path)


def copy_if_changed(src: Path, dst: Path, executable: bool = False) -> bool:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if dst.is_file() and filecmp.cmp(src, dst, shallow=False):
        if executable and not os.access(dst, os.X_OK):
            dst.chmod(0o755)
        return False
    tmp = dst.with_name(f".{dst.name}.{threading.get_ident()}.tmp")
    shutil.copy2(src, tmp)
    mode = tmp.stat().st_mode | stat.S_IWUSR | (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH if executable else 0)
    tmp.chmod(mode)
    os.replace(tmp, dst)
    return True


def newest_mtime_ns(paths: list[Path]) -> int:
    newest = 0
    for p in paths:
        if p.is_dir():
            for root, _, files in os.walk(p):
                for name in files:
                    newest = max(newest, (Path(root) / name).stat().st_mtime_ns)
        elif p.exists():
            newest = max(newest, p.stat().st_mtime_ns)
    return newest


def read_tool_version(tool: str, args: tuple[str, ...] = ("--version",)) -> str:
    key = f"{tool}:{' '.join(args)}"
    with STATE.lock:
        if key in STATE.versions:
            return STATE.versions[key]
    out = run_cmd([tool, *args], capture=True).stdout.splitlines()[0]
    with STATE.lock:
        STATE.versions[key] = out
    return out


def read_go_info() -> tuple[str, str, str]:
    with STATE.lock:
        if STATE.go_info is not None:
            return STATE.go_info
    ver = run_cmd(["go", "version"], capture=True).stdout.strip()
    goos, goarch, goroot = run_cmd(["go", "env", "GOOS", "GOARCH", "GOROOT"], capture=True).stdout.splitlines()[:3]
    info = (ver, f"{goos}/{goarch}", goroot)
    with STATE.lock:
        STATE.go_info = info
    return info


def read_zig_version() -> str:
    with STATE.lock:
        if STATE.zig_version is not None:
            return STATE.zig_version
    expected = require_env("MICROSCOPE_ZIG_VERSION")
    actual = run_cmd(["zig", "version"], capture=True).stdout.strip()
    if actual != expected:
        raise BuildError(f"zig {actual} on PATH, expected {expected}")
    with STATE.lock:
        STATE.zig_version = actual
    return actual


def read_crt_files() -> tuple[str, str]:
    with STATE.lock:
        if STATE.crt_files is not None:
            return STATE.crt_files
    pair = tuple(run_cmd(["gcc", f"-print-file-name={n}"], capture=True).stdout.strip() for n in ("crtbeginS.o", "crtendS.o"))
    with STATE.lock:
        STATE.crt_files = pair  # type: ignore[assignment]
    return pair  # type: ignore[return-value]


def run_parallel(pool: concurrent.futures.ThreadPoolExecutor, tasks: list[tuple]) -> None:
    if not tasks:
        return
    futs = [pool.submit(fn, *args, **kwargs) for fn, args, kwargs in tasks]
    errors = [str(exc) for f in concurrent.futures.as_completed(futs) if (exc := f.exception()) is not None]
    if errors:
        raise BuildError("\n".join(errors))


def task(fn, *args, **kwargs) -> tuple:
    return (fn, args, kwargs)


def run_cached_build(
    inputs: list[Path], output: Path, metadata: str, cmd: list[str],
    *, extra_env: dict[str, str | None] | None = None, extra_outputs: tuple[Path, ...] = (), action=None,
) -> bool:
    output.parent.mkdir(parents=True, exist_ok=True)
    stamp = STATE.stamp_path(str(output))
    signature = f"{CHECKOUT}\nrandom-seed=none\n{metadata}\ncommand={shlex.join(cmd)}\n"
    all_inputs = list(inputs)
    out_prefix = f"{OUT}/"
    for word in cmd:
        cand = word.split("=", 1)[-1]
        if cand.startswith(out_prefix) and cand != str(output) and Path(cand).is_file():
            all_inputs.append(Path(cand))
        elif word.startswith(f"-L{OUT}"):
            lib_dir = Path(word[2:])
            for other in cmd:
                if other.startswith("-l"):
                    for ext in (".so", ".a"):
                        if (lp := lib_dir / f"lib{other[2:]}{ext}").is_file():
                            all_inputs.append(lp)

    if (
        output.is_file() and all(p.exists() for p in extra_outputs)
        and stamp.is_file() and stamp.read_text(encoding="utf-8") == signature
        and newest_mtime_ns(all_inputs) <= output.stat().st_mtime_ns
    ):
        STATE.record_rebuilt(output, False)
        STATE.track(*extra_outputs)
        log("cached", output)
        return False

    log("build", output)
    action() if action is not None else run_cmd(cmd, extra_env=extra_env)
    write_atomic(stamp, signature)
    STATE.record_rebuilt(output, True)
    STATE.track(*extra_outputs)
    return True


# ---------------------------------------------------------------------------
# Compiler builders
# ---------------------------------------------------------------------------


def build_program(tool: str, source: Path, output: Path, *flags: str, extra_outputs: tuple[Path, ...] = ()) -> None:
    ver = read_tool_version(tool)
    extra = list(extra_outputs)
    if "-gsplit-dwarf" in flags:
        extra.append(output.parent / f"{output.name}-{source.stem}.dwo")
    run_cached_build(
        [source], output, f"compiler={ver}\ntarget=x86_64-linux\nbackend={tool}",
        [tool, *flags, str(source), "-o", str(output)], extra_outputs=tuple(extra),
    )


def build_c(comp: str, src: Path, out: Path, *flags: str) -> None:
    build_program(comp, src, out, "-std=c17", "-Wall", "-Wextra", "-Werror", *flags)


def build_c_shared(comp: str, src: Path, out: Path, *flags: str) -> None:
    build_program(comp, src, out, "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", *flags)


def build_c_dir(comp: str, src_dir: Path, out: Path, *flags: str) -> None:
    sources = sorted(p for p in src_dir.glob("*.c") if p.is_file())
    if not sources:
        raise BuildError(f"C fixture has no source files: {src_dir}")
    ver = read_tool_version(comp)
    run_cached_build([src_dir], out, f"compiler={ver}\ntarget=x86_64-linux\nbackend={comp}", [comp, "-std=c17", "-Wall", "-Wextra", "-Werror", *flags, *(str(s) for s in sources), "-o", str(out)])


def build_cpp(comp: str, src: Path, out: Path, *flags: str) -> None:
    build_program(comp, src, out, "-std=c++20", "-Wall", "-Wextra", "-Werror", *flags)


def build_cpp_dir(comp: str, src_dir: Path, out: Path, *flags: str) -> None:
    sources = sorted(p for p in src_dir.glob("*.cpp") if p.is_file())
    ver = read_tool_version(comp)
    run_cached_build([src_dir], out, f"compiler={ver}\ntarget=x86_64-linux\nbackend={comp}", [comp, "-std=c++20", "-Wall", "-Wextra", "-Werror", *flags, *(str(s) for s in sources), "-o", str(out)])


def build_symbols_lib(comp: str, out: Path, soname: str | None = None) -> None:
    d = C_DIR / "elf-symbols"
    ver = read_tool_version(comp)
    run_cached_build([d], out, f"compiler={ver}\ntarget=x86_64-linux\nbackend={comp}", [comp, "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O2", f"-Wl,-soname,{soname or out.name}", str(d / "library.c"), str(d / "layout.S"), "-o", str(out)])


def build_disassembly(comp: str, out: Path, *flags: str) -> None:
    d = C_DIR / "disassembly"
    ver = read_tool_version(comp)
    run_cached_build([d], out, f"compiler={ver}\ntarget=x86_64-linux\nbackend={comp}", [comp, "-std=c17", "-Wall", "-Wextra", "-Werror", "-g3", "-gdwarf-5", "-Wl,-z,lazy", *flags, str(d / "main.c"), str(d / "layout.S"), str(d / "indirect.S"), "-o", str(out)])


def build_tls_modules(comp: str, out: Path, *flags: str) -> None:
    ver = read_tool_version(comp)
    run_cached_build([C_DIR / "tls-modules"], out, f"compiler={ver}\ntarget=x86_64-linux\nbackend={comp}", [comp, "-std=c17", "-Wall", "-Wextra", "-Werror", "-g3", "-gdwarf-5", "-pthread", *flags, "-o", str(out)])


def build_ubuntu_tls(kind: str, version: str, out: Path, compile_args: list[str], link_args: list[str]) -> None:
    root = Path(os.path.realpath(Path(require_env("MICROSCOPE_UBUNTU_GLIBC")) / version))
    zig_ver, gcc_ver = read_zig_version(), read_tool_version("gcc")
    crtbegin, crtend = read_crt_files()
    lib_dir, dev_dir = root / "lib", root / "dev"
    nonshared = sorted(glob.glob(str(dev_dir / "lib*_nonshared.a")))
    obj = CACHE_TMP / "ubuntu-tls" / f"{out.name}.o"

    def do_build() -> None:
        obj.parent.mkdir(parents=True, exist_ok=True)
        run_cmd(["zig", "cc", "-target", f"x86_64-linux-gnu.{version}", "-fno-sanitize=undefined", "-std=c17", "-Wall", "-Wextra", "-Werror", "-O0", "-g3", "-gdwarf-5", "-fPIE" if kind == "program" else "-fPIC", *compile_args, "-c", "-o", str(obj)])
        start = ["-pie", str(dev_dir / "Scrt1.o")] if kind == "program" else ["-shared", f"-Wl,-soname,{out.name}"]
        threads = [str(lib_dir / "libpthread.so.0"), str(lib_dir / "libdl.so.2")] if kind == "program" else []
        try:
            run_cmd(["gcc", "-nostdlib", *start, str(dev_dir / "crti.o"), crtbegin, str(obj), "-Wl,--as-needed", *link_args, *threads, str(lib_dir / "libc.so.6"), *nonshared, str(lib_dir / "ld-linux-x86-64.so.2"), crtend, str(dev_dir / "crtn.o"), "-o", str(out)])
        finally:
            obj.unlink(missing_ok=True)
        if kind == "program":
            run_cmd(["patchelf", "--set-interpreter", os.path.realpath(lib_dir / "ld-linux-x86-64.so.2"), "--set-rpath", f"$ORIGIN:{lib_dir}", str(out)])
        else:
            run_cmd(["patchelf", "--remove-rpath", str(out)])

    run_cached_build([C_DIR / "tls-modules"], out, f"compiler=zig {zig_ver}\nlinker={gcc_ver}\ntarget=x86_64-linux-gnu.{version}", ["ubuntu-tls", kind, str(root), version, str(out), *compile_args, "--", *link_args], action=do_build)


def build_rust(src: Path, out: Path, *flags: str) -> None:
    build_program("rustc", src, out, "--edition=2024", "-D", "warnings", "-C", "debuginfo=2", "-C", "codegen-units=1", "-C", "panic=abort", "-C", "link-arg=-lc", *flags)


def build_rust_plain(src: Path, out: Path, *flags: str) -> None:
    build_program("rustc", src, out, "--edition=2024", "-D", "warnings", "-C", "debuginfo=2", "-C", "codegen-units=1", *flags)


def build_go(pkg_dir: Path, out: Path, *flags: str, cgo: int = 0, cc: str | None = None, cflags: str | None = None, extra_outputs: tuple[Path, ...] = ()) -> None:
    ver, target, _ = read_go_info()
    if (pkg_dir / "go.mod").is_file():
        cmd = ["go", "-C", str(pkg_dir), "build", "-buildvcs=false", *flags, "-o", str(ROOT / out), "."]
    else:
        sources = sorted(str(p) for p in pkg_dir.glob("*.go") if p.is_file())
        if not sources:
            raise BuildError(f"Go fixture has no source files: {pkg_dir}")
        cmd = ["go", "build", "-buildvcs=false", *flags, "-o", str(out), *sources]
    env_args: dict[str, str | None] = {"CGO_ENABLED": str(cgo)}
    sig_env = [f"CGO_ENABLED={cgo}"]
    if cc:
        env_args["CC"], sig_env = cc, [*sig_env, f"CC={cc}"]
    if cflags:
        env_args["CGO_CFLAGS"], sig_env = cflags, [*sig_env, f"CGO_CFLAGS={cflags}"]
    run_cached_build([pkg_dir], out, f"compiler={ver}\ntarget={target}\nbackend=gc\nenv={' '.join(sig_env)}", cmd, extra_env=env_args, extra_outputs=extra_outputs)


def build_go_cmd(pkg: str, out: Path, *flags: str) -> None:
    ver, target, goroot = read_go_info()
    run_cached_build([Path(goroot) / "src" / pkg], out, f"compiler={ver}\ntarget={target}\nbackend=gc", ["go", "build", "-buildvcs=false", *flags, "-o", str(out), pkg], extra_env={"CGO_ENABLED": "0"})


def build_zig(src: Path, out: Path, *flags: str) -> None:
    ver = read_zig_version()
    run_cached_build([src], out, f"compiler=zig {ver}\ntarget=x86_64-linux-gnu\nbackend=llvm", ["zig", "build-exe", str(src), "-target", "x86_64-linux-gnu", "-fllvm", "-fno-strip", "-funwind-tables", *flags, f"-femit-bin={out}"])


def build_zig_self(src: Path, out: Path, *flags: str) -> None:
    ver = read_zig_version()
    run_cached_build([src], out, f"compiler=zig {ver}\ntarget=x86_64-linux-gnu\nbackend=self-hosted", ["zig", "build-exe", str(src), "-target", "x86_64-linux-gnu", "-fno-llvm", "-fno-strip", "-j1", "--global-cache-dir", str(CACHE_TMP / "zig-self-hosted-cache"), *flags, f"-femit-bin={out}"])


def build_gallery_fixture(lang: str, src: Path, out: Path, *flags: str) -> None:
    gallery = os.environ.get("MICROSCOPE_GALLERY_FIXTURES", "")
    if gallery and (prebuilt := Path(gallery) / out.name).is_file():
        resolved = Path(os.path.realpath(prebuilt))
        st = resolved.stat()
        stamp = STATE.stamp_path(str(out))
        sig = f"{CHECKOUT}\ngallery=prebuilt-v1\nsource={resolved}\nsize={st.st_size}\nmtime={st.st_mtime_ns}\n"
        if out.is_file() and stamp.is_file() and stamp.read_text(encoding="utf-8") == sig:
            STATE.record_rebuilt(out, False)
            log("cached", out)
            return
        log("copy", out)
        copy_if_changed(resolved, out, executable=True)
        write_atomic(stamp, sig)
        STATE.record_rebuilt(out, True)
        return

    tmp = CACHE_TMP / lang / out.name
    if lang == "odin":
        ver = read_tool_version("odin", ("version",))
        run_cached_build([src], out, f"compiler={ver}\ntarget=x86_64-linux\nbackend=llvm", ["odin", "build", str(src), "-file", "-debug", "-vet", "-strict-style", *flags, f"-out:{out}"])
    elif lang == "fortran":
        ver = read_tool_version("gfortran", ("-dumpfullversion",))
        tmp.mkdir(parents=True, exist_ok=True)
        run_cached_build([src], out, f"compiler=gfortran {ver}\ntarget=x86_64-linux", ["gfortran", "-g", "-Wall", "-Werror", "-Wno-maybe-uninitialized", "-J", str(tmp), *flags, "-o", str(out), str(src)], extra_env={"NIX_CFLAGS_COMPILE": None, "NIX_CFLAGS_COMPILE_FOR_BUILD": None})
    elif lang == "d":
        ver = read_tool_version("ldc2")
        run_cached_build([src], out, f"compiler={ver}\ntarget=x86_64-linux", ["ldc2", "-g", "-w", *flags, f"-od={tmp}", f"-of={out}", str(src)])
    elif lang == "nim":
        ver = read_tool_version("nim")
        run_cached_build([src], out, f"compiler={ver}\ntarget=x86_64-linux", ["nim", "c", "--skipUserCfg", "--skipParentCfg", "--hints:off", "--warningAsError:on", "--debugger:native", *flags, f"--nimcache:{tmp}", f"--out:{out}", str(src)])
    elif lang == "ada":
        ver = read_tool_version("gnatmake")
        tmp.mkdir(parents=True, exist_ok=True)
        cmd = ["gnatmake", "-q", "-g", "-gnat2022", "-gnatwa", "-gnatwe", *flags, "-o", str(ROOT / out), str(ROOT / src)]
        run_cached_build([src], out, f"compiler={ver}\ntarget=x86_64-linux", cmd, action=lambda: run_cmd(cmd, cwd=tmp, extra_env={"NIX_CFLAGS_COMPILE": None, "NIX_CFLAGS_COMPILE_FOR_BUILD": None}))


# ---------------------------------------------------------------------------
# Derivations & validators
# ---------------------------------------------------------------------------


def derive_stripped_library(inp: Path, out: Path, embedded: bool) -> None:
    emb = Path(f"{out}.embedded")

    def do_derive() -> None:
        for p in (out, emb, Path(f"{out}.embedded.xz")):
            p.unlink(missing_ok=True)
        run_cmd(["strip", "--strip-all", "-o", str(out), str(inp)])
        if embedded:
            dyn = {l.split()[0] for l in run_cmd(["nm", "-D", str(inp), "--format=posix", "--defined-only"], capture=True).stdout.splitlines() if l.strip()}
            fns = {p[0] for l in run_cmd(["nm", str(inp), "--format=posix", "--defined-only"], capture=True).stdout.splitlines() if len(p := l.split()) >= 2 and p[1] in ("T", "t", "D")}
            keep = CACHE_TMP / f"{out.name}.keep"
            keep.parent.mkdir(parents=True, exist_ok=True)
            keep.write_text("".join(f"{s}\n" for s in sorted(fns - dyn)), encoding="utf-8")
            xz = Path(f"{out}.embedded.xz")
            try:
                run_cmd(["objcopy", "--only-keep-debug", str(inp), str(emb)])
                run_cmd(["objcopy", "-S", "--remove-section", ".gdb_index", "--remove-section", ".comment", f"--keep-symbols={keep}", str(emb)])
                run_cmd(["xz", "--keep", "--force", str(emb)])
                run_cmd(["objcopy", "--add-section", f".gnu_debugdata={xz}", str(out)])
            finally:
                keep.unlink(missing_ok=True)
                xz.unlink(missing_ok=True)

    run_cached_build([inp], out, f"derivation=stripped-v1\nembedded={'yes' if embedded else 'no'}", ["derive-stripped", str(inp), str(out), str(embedded)], extra_outputs=(emb,) if embedded else (), action=do_derive)


def derive_split_debug(inp: Path, out: Path, layout: str, root: Path | None = None) -> None:
    def do_derive() -> None:
        dbg_tmp, out_tmp = Path(f"{out}.debug.tmp"), Path(f"{out}.tmp")
        run_cmd(["objcopy", "--only-keep-debug", str(inp), str(dbg_tmp)])
        run_cmd(["strip", "--strip-all", "-o", str(out_tmp), str(inp)])
        if layout == "debuglink":
            d = out.parent / ".debug"
            d.mkdir(parents=True, exist_ok=True)
            dbg = d / f"{out.name}.debug"
            os.replace(dbg_tmp, dbg)
            run_cmd(["objcopy", f"--add-gnu-debuglink={dbg}", str(out_tmp)])
        else:
            assert root is not None
            m = re.search(r"Build ID:\s*([0-9a-fA-F]+)", run_cmd(["readelf", "-n", str(inp)], capture=True).stdout)
            if not m:
                raise BuildError(f"{inp} has no build-id")
            bid = m.group(1)
            shutil.rmtree(root / ".build-id", ignore_errors=True)
            td = root / ".build-id" / bid[:2]
            td.mkdir(parents=True, exist_ok=True)
            os.replace(dbg_tmp, td / f"{bid[2:]}.debug")
        os.replace(out_tmp, out)

    extra_out = (out.parent / ".debug" / f"{out.name}.debug",) if layout == "debuglink" else (root / ".build-id",)  # type: ignore[operator]
    run_cached_build([inp], out, f"derivation=split-debug-v2\nlayout={layout}\nroot={root or ''}", ["derive-split-debug", str(inp), str(out), layout, str(root or "")], extra_outputs=extra_out, action=do_derive)
    STATE.track(out.parent / ".debug" / f"{out.name}.debug") if layout == "debuglink" else STATE.track_tree(root)  # type: ignore[arg-type]


def derive_altlink(src_binary: Path, debug_root: Path, altlink_root: Path) -> None:
    ready = altlink_root / "ready"

    def do_derive() -> None:
        shutil.rmtree(altlink_root, ignore_errors=True)
        shutil.copytree(debug_root, altlink_root)
        dbg = list((altlink_root / ".build-id").rglob("*.debug"))[0]
        alt = altlink_root / "altlink"
        alt.write_bytes(b"../../.dwz/microscope-fixture\x00\x01\x02\x03\x04")
        try:
            run_cmd(["objcopy", "--add-section", f".gnu_debugaltlink={alt}", str(dbg)])
        finally:
            alt.unlink(missing_ok=True)
        write_atomic(ready, "", executable=True)

    run_cached_build([src_binary], ready, "derivation=altlinked-v2", ["derive-altlink", str(debug_root), str(altlink_root)], action=do_derive)
    STATE.track_tree(altlink_root)


def derive_dwz(directory: Path, layout: str) -> None:
    ver = read_tool_version("dwz")
    out_dir = directory / {"whole": "dwz", "dwarf5": "dwarf5", "split": "split"}[layout]

    def do_derive() -> None:
        plain, debug_files = directory / "plain", []
        standard = ["-5"] if layout == "dwarf5" else []
        if layout in ("whole", "dwarf5"):
            shutil.rmtree(out_dir, ignore_errors=True)
            (out_dir / ".dwz").mkdir(parents=True, exist_ok=True)
            for name in ("shapes", "libshapes.so"):
                dst = out_dir / f"{name}.tmp"
                shutil.copy2(plain / name, dst)
                debug_files.append(dst)
            common = out_dir / ".dwz" / "shapes"
        else:
            root = directory / "debug-root"
            shutil.rmtree(out_dir, ignore_errors=True)
            shutil.rmtree(root, ignore_errors=True)
            out_dir.mkdir(parents=True, exist_ok=True)
            (root / ".dwz").mkdir(parents=True, exist_ok=True)
            for name in ("shapes", "libshapes.so"):
                m = re.search(r"Build ID:\s*([0-9a-fA-F]+)", run_cmd(["readelf", "-n", str(plain / name)], capture=True).stdout)
                if not m:
                    raise BuildError(f"{plain / name} has no build-id")
                bid = m.group(1)
                dd = root / ".build-id" / bid[:2]
                dd.mkdir(parents=True, exist_ok=True)
                df = dd / f"{bid[2:]}.debug"
                run_cmd(["objcopy", "--only-keep-debug", str(plain / name), str(df)])
                run_cmd(["strip", "--strip-all", "-o", str(out_dir / f"{name}.tmp"), str(plain / name)])
                debug_files.append(df)
            common = root / ".dwz" / "shapes"
        run_cmd(["dwz", *standard, "-m", str(common), "-r", *(str(f) for f in debug_files)])
        link = ".debug_sup" if layout == "dwarf5" else ".gnu_debugaltlink"
        for f in debug_files:
            if f" {link} " not in run_cmd(["readelf", "-S", str(f)], capture=True).stdout:
                raise BuildError(f"dwz left {f} sharing nothing ({link} missing)")
        for name in ("libshapes.so", "shapes"):
            os.replace(out_dir / f"{name}.tmp", out_dir / name)

    run_cached_build([directory / "plain"], out_dir / "shapes", f"derivation=dwz-v1\nlayout={layout}\ndwz={ver}", ["derive-dwz", str(directory), layout], extra_outputs=(out_dir / "libshapes.so",), action=do_derive)
    STATE.track_tree(out_dir)
    if layout == "split":
        STATE.track_tree(directory / "debug-root")


def derive_foreign_libc(inp: Path, out: Path) -> None:
    def do_derive() -> None:
        secs = run_cmd(["readelf", "-SW", str(inp)], capture=True).stdout
        note_off = next((int(c[3], 16) for l in secs.splitlines() if len(c := re.sub(r"^\s*\[\s*\d+\]", "", l).split()) >= 4 and c[0] == ".note.gnu.build-id"), None)
        if note_off is None:
            raise BuildError(f"{inp} has no build-id note")
        data = bytearray(inp.read_bytes())
        data[note_off + 16] ^= 0xFF
        write_atomic(out, bytes(data), executable=True)

    run_cached_build([inp], out, "derivation=foreign-libc-v2", ["derive-foreign-libc", str(inp), str(out)], action=do_derive)


def cached_validation(output: Path, key: str, sig: str, fn) -> None:
    stamp = STATE.stamp_path(f"val__{output}__{key}")
    if not STATE.was_rebuilt(output) and stamp.is_file() and stamp.read_text(encoding="utf-8") == sig:
        return
    fn()
    write_atomic(stamp, sig)


def _disasm_fn(out: Path, func: str) -> str:
    lines, inside = [], False
    for line in run_cmd(["objdump", "-d", "--no-show-raw-insn", str(out)], capture=True).stdout.splitlines():
        if not inside and f"<{func}>:" in line:
            inside = True
        if inside:
            if not line.strip():
                break
            lines.append(line)
    return "\n".join(lines)


def require_tail_jump(out: Path, caller: str, callee: str) -> None:
    def check() -> None:
        if not re.search(rf"\sjmp\s+[^<]*<{re.escape(callee)}>", _disasm_fn(out, caller)):
            raise BuildError(f"{out} does not tail-jump from {caller} to {callee}")
    cached_validation(out, f"tail-{caller}-{callee}", f"tail-v1:{caller}:{callee}\n", check)


def require_instruction(out: Path, func: str, pattern: str) -> None:
    def check() -> None:
        if not re.search(pattern, _disasm_fn(out, func)):
            raise BuildError(f"{out} function {func} does not contain {pattern}")
    cached_validation(out, f"insn-{func}-{pattern}", f"insn-v1:{func}:{pattern}\n", check)


def require_musl(out: Path) -> None:
    def check() -> None:
        m = re.search(r"Requesting program interpreter:\s*(.+)\]", run_cmd(["readelf", "-lW", str(out)], capture=True).stdout)
        if m:
            if not Path(m.group(1)).name.startswith("ld-musl-"):
                raise BuildError(f"{out} runs on {m.group(1)}, not musl")
        elif not re.search(r" __copy_tls$", run_cmd(["nm", str(out)], capture=True).stdout, re.MULTILINE):
            raise BuildError(f"{out} is not statically linked with musl")
    cached_validation(out, "musl", "musl-v1\n", check)


def require_static_glibc(out: Path, threads: bool) -> None:
    def check() -> None:
        phdrs = run_cmd(["readelf", "-lW", str(out)], capture=True).stdout
        syms = run_cmd(["nm", str(out)], capture=True).stdout
        if "Requesting program interpreter" in phdrs or not re.search(r" __libc_setup_tls$", syms, re.MULTILINE):
            raise BuildError(f"{out} is not statically linked with glibc")
        if bool(re.search(r" __nptl_version$", syms, re.MULTILINE)) != threads:
            raise BuildError(f"{out} thread-library link mismatch (expected {threads})")
    cached_validation(out, "static-glibc", f"static-glibc-v1:{threads}\n", check)


def require_ubuntu_glibc(out: Path, version: str, pthread: bool) -> None:
    libs = os.path.realpath(Path(require_env("MICROSCOPE_UBUNTU_GLIBC")) / version / "lib")

    def check() -> None:
        loaded = run_cmd([str(out)], extra_env={"LD_TRACE_LOADED_OBJECTS": "1"}, capture=True).stdout
        out_real = os.path.realpath(OUT)
        for line in loaded.splitlines():
            p = line.split()
            if not p or p[0] == "linux-vdso.so.1":
                continue
            path = p[2] if len(p) >= 3 and p[1] == "=>" else p[0]
            if not (path.startswith(libs + "/") or path.startswith(out_real + "/")):
                raise BuildError(f"{out} loads {path}, not Ubuntu glibc {version}")
        if bool(re.search(r"^\s*libpthread\.so\.0 => ", loaded, re.MULTILINE)) != pthread:
            raise BuildError(f"{out} libpthread mismatch (expected {pthread})")
    cached_validation(out, "ubuntu-glibc", f"ubuntu-glibc-v1:{libs}:{pthread}\n", check)


def require_no_code(out: Path) -> None:
    def check() -> None:
        for line in run_cmd(["readelf", "-lW", str(out)], capture=True).stdout.splitlines():
            p = line.split()
            if p and p[0] == "LOAD" and len(p) >= 2 and "E" in p[-2]:
                raise BuildError(f"{out} has an executable segment")
    cached_validation(out, "no-code", "no-code-v1\n", check)


def require_dwarf_operation(out: Path, pattern: str) -> None:
    def check() -> None:
        if not re.search(pattern, run_cmd(["objdump", "--dwarf=info,loc", str(out)], capture=True).stdout, re.MULTILINE):
            raise BuildError(f"{out} does not exercise {pattern}")
    cached_validation(out, f"dwarf-{pattern}", f"dwarf-v1:{pattern}\n", check)


def require_symbols_layout(lib: Path, tables: str) -> None:
    def check() -> None:
        secs = run_cmd(["readelf", "-SW", str(lib)], capture=True).stdout
        syms = run_cmd(["readelf", "-sW", str(lib)], capture=True).stdout
        if ".debug_info" in secs:
            raise BuildError(f"{lib}: has DWARF debug information")
        sym, emb = " .symtab " in secs, " .gnu_debugdata " in secs
        if (tables == "full" and not (sym and not emb)) or (tables == "dynamic" and (sym or emb)) or (tables == "embedded" and not (not sym and emb)):
            raise BuildError(f"{lib}: unexpected symbol table layout for {tables}")
        if tables == "embedded":
            es = run_cmd(["readelf", "-sW", f"{lib}.embedded"], capture=True).stdout
            if not re.search(r" FUNC\s+LOCAL .* lib_static_helper$", es, re.MULTILINE) or re.search(r" asm_sized$", es, re.MULTILINE):
                raise BuildError(f"{lib}: MiniDebugInfo symbol mismatch")
        if tables in ("dynamic", "embedded") and "lib_static_helper" in syms:
            raise BuildError(f"{lib}: still names lib_static_helper")
        a = {p[7]: (int(p[1], 16), int(p[2], 0)) for l in syms.splitlines() if len(p := l.split()) >= 8 and p[7] in ("asm_noreturn_caller", "asm_after_noreturn", "asm_nested_outer", "asm_nested_inner")}
        if len(a) != 4 or not (a["asm_noreturn_caller"][0] + a["asm_noreturn_caller"][1] == a["asm_after_noreturn"][0] and a["asm_nested_outer"][0] < a["asm_nested_inner"][0] and sum(a["asm_nested_inner"]) < sum(a["asm_nested_outer"])):
            raise BuildError(f"{lib}: asm layout changed")
    cached_validation(lib, f"symbols-layout-{tables}", f"symbols-layout-v1:{tables}\n", check)


def require_needed_lib(exe: Path, soname: str) -> None:
    def check() -> None:
        if f"Shared library: [{soname}]" not in run_cmd(["readelf", "-dW", str(exe)], capture=True).stdout:
            raise BuildError(f"{exe} does not load {soname}")
    cached_validation(exe, f"needed-{soname}", f"needed-v1:{soname}\n", check)


# ---------------------------------------------------------------------------
# Core dumps & oracles
# ---------------------------------------------------------------------------


def core_signature(signal: int, cfilter: str, inputs: list[Path], cmd: list[str]) -> str:
    lines = [CHECKOUT, "generator=gcore-v2", f"gdb={read_tool_version('gdb')}", f"signal={signal}", f"filter={cfilter}", f"command={shlex.join(cmd)}"]
    for p in [*inputs, STACK_GUARD]:
        st = os.stat(p)
        lines.append(f"{p} {st.st_mtime_ns} {st.st_size}")
    return "\n".join(lines) + "\n"


def core_is_current(core: Path, sig: str) -> bool:
    stamp = STATE.stamp_path(str(core))
    return core.is_file() and core.stat().st_size > 0 and Path(f"{core}.log").is_file() and stamp.is_file() and stamp.read_text(encoding="utf-8") == sig


def generate_core(core: Path, signal: int, cfilter: str, inputs: list[Path], cmd: list[str], *, extra_env: dict[str, str | None] | None = None) -> bool:
    core.parent.mkdir(parents=True, exist_ok=True)
    log_path = Path(f"{core}.log")
    sig = core_signature(signal, cfilter, inputs, cmd)
    if core_is_current(core, sig):
        STATE.record_rebuilt(core, False)
        STATE.track(log_path)
        log("cached", core)
        return False

    log("core", core)
    tmp = Path(f"{core}.{threading.get_ident()}.tmp")
    tmp.unlink(missing_ok=True)
    wrapper = 'ulimit -c unlimited; printf "%s\\n" "$1" >/proc/self/coredump_filter && shift && exec "$@"'
    res = run_cmd([
        "bash", "-c", wrapper, "_", cfilter, "setarch", platform.machine(),
        "gdb", "-nx", "-batch", "-q", "-iex", "set auto-load off", "-iex", "set debuginfod enabled off",
        "-ex", "set disable-randomization off", "-ex", "set pagination off", "-ex", "set confirm off",
        "-ex", f"set exec-wrapper {STACK_GUARD}", "-ex", "run",
        "-ex", 'printf "microscope-signal=%d\\n", $_siginfo.si_signo', "-ex", f"gcore {tmp}", "-ex", "kill",
        "--args", *cmd,
    ], extra_env=extra_env, capture=True, check=False)
    lines = res.stdout.splitlines()
    if f"microscope-signal={signal}" not in lines or f"Saved corefile {tmp}" not in lines or not tmp.is_file() or tmp.stat().st_size == 0:
        tmp.unlink(missing_ok=True)
        raise BuildError(f"gcore failed for {core} (signal {signal}):\n{res.stdout}")
    if any("Memory read failed for corefile section" in l and " at 0xffffffffff600000." not in l for l in lines):
        tmp.unlink(missing_ok=True)
        raise BuildError(f"gcore could not read all of {tmp}:\n{res.stdout}")
    os.replace(tmp, core)
    write_atomic(log_path, res.stdout + ("" if res.stdout.endswith("\n") else "\n"))
    write_atomic(STATE.stamp_path(str(core)), sig)
    STATE.record_rebuilt(core, True)
    STATE.track(log_path)
    return True


def generate_core_without(name: str, deleted: str) -> None:
    d = OUT / f"core-missing-{name}"
    core, inputs, cmd = d / "crash.core", [OUT / "crash-gcc-o0", OUT / "libcrash.so"], [str(d / "crash-gcc-o0"), "segv"]
    d.mkdir(parents=True, exist_ok=True)
    if not core_is_current(core, core_signature(11, CORE_DEFAULT, inputs, cmd)):
        shutil.copy2(OUT / "crash-gcc-o0", d / "crash-gcc-o0")
        shutil.copy2(OUT / "libcrash.so", d / "libcrash.so")
        generate_core(core, 11, CORE_DEFAULT, inputs, cmd)
    else:
        STATE.record_rebuilt(core, False)
        STATE.track(Path(f"{core}.log"))
        log("cached", core)
    (d / deleted).unlink(missing_ok=True)
    kept = "libcrash.so" if deleted == "crash-gcc-o0" else "crash-gcc-o0"
    if not (d / kept).is_file():
        shutil.copy2(OUT / kept, d / kept)
    STATE.track(d / kept)


def generate_foreign_core() -> None:
    d = OUT / "core-foreign"
    core, inputs, cmd = d / "crash.core", [OUT / "crash-gcc-o0", OUT / "libcrash.so", OUT / "libc-foreign.so.6"], [str(d / "crash-gcc-o0"), "segv"]
    d.mkdir(parents=True, exist_ok=True)
    if not core_is_current(core, core_signature(11, CORE_DEFAULT, inputs, cmd)):
        shutil.copy2(OUT / "crash-gcc-o0", d / "crash-gcc-o0")
        shutil.copy2(OUT / "libcrash.so", d / "libcrash.so")
        shutil.copy2(OUT / "libc-foreign.so.6", d / "libc.so.6")
        generate_core(core, 11, CORE_DEFAULT, inputs, cmd)
        shutil.copy2(OUT / "crash-gcc-o0-rebuilt", d / "crash-gcc-o0")
        shutil.copy2(OUT / "libcrash-rebuilt.so", d / "libcrash.so")
    else:
        STATE.record_rebuilt(core, False)
        STATE.track(Path(f"{core}.log"))
        log("cached", core)
    (d / "libc.so.6").unlink(missing_ok=True)
    STATE.track(d / "crash-gcc-o0", d / "libcrash.so")


def generate_symbol_oracle(elf: Path, name: str | None = None, frames: bool = True) -> None:
    SYMBOL_ORACLE_DIR.mkdir(parents=True, exist_ok=True)
    oracle = SYMBOL_ORACLE_DIR / f"{name or elf.name}.readelf"
    header = f"microscope-symbol-oracle-v4 {os.path.realpath(elf)}"
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= elf.stat().st_mtime_ns and oracle.read_text(encoding="utf-8", errors="replace").splitlines()[:1] == [header]:
        log("cached", oracle)
        return
    log("oracle", oracle)
    parts = [header + "\n", run_cmd(["readelf", "-SW", str(elf)], capture=True).stdout, run_cmd(["readelf", "-sW", str(elf)], capture=True).stdout]
    if frames:
        parts.append(run_cmd(["readelf", "-wf", str(elf)], capture=True).stdout)
        plt = run_cmd(["objdump", "-d", "-j", ".plt", "-j", ".plt.sec", "-j", ".plt.got", str(elf)], capture=True, check=False).stdout
        parts.append("".join(f"{l}\n" for l in plt.splitlines() if l.endswith("@plt>:")))
    write_atomic(oracle, "".join(parts))


def generate_backtrace_oracle(prog: Path, core: Path) -> None:
    oracle = Path(f"{core}.gdb-backtrace")
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= core.stat().st_mtime_ns:
        log("cached", oracle)
        return
    log("oracle", oracle)
    out = run_cmd(["gdb", "-nx", "-batch", "-q", "-iex", "set auto-load off", "-iex", "set debuginfod enabled off", "-ex", "set backtrace past-main on", "-ex", "set backtrace past-entry on", "-ex", "bt", str(prog), str(core)], capture=True, check=False).stdout
    frames: list[str] = []
    for line in out.splitlines():
        if line.startswith("#0 "):
            frames = [line]
        elif line.startswith("#"):
            frames.append(line)
    write_atomic(oracle, "".join(f"{l}\n" for l in frames))


def generate_frame_oracle(prog: Path, core: Path) -> None:
    oracle = Path(f"{core}.gdb-frame-variables")
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= max(core.stat().st_mtime_ns, FRAME_ORACLE_SCRIPT.stat().st_mtime_ns):
        log("cached", oracle)
        return
    log("oracle", oracle)
    tmp = Path(f"{oracle}.{threading.get_ident()}.tmp")
    tmp.unlink(missing_ok=True)
    res = run_cmd(["gdb", "-nx", "-batch", "-q", "-iex", "set auto-load off", "-iex", "set debuginfod enabled off", "-x", str(FRAME_ORACLE_SCRIPT), str(prog), str(core)], extra_env={"MICROSCOPE_FRAME_ORACLE": str(tmp)}, capture=True, check=False)
    if res.returncode != 0 or not tmp.is_file() or tmp.stat().st_size == 0:
        tmp.unlink(missing_ok=True)
        raise BuildError(f"gdb did not record frame variables for {core}:\n{res.stdout}")
    os.replace(tmp, oracle)


def generate_function_type_oracle(prog: Path) -> None:
    oracle = Path(f"{prog}.gdb-function-types")
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= prog.stat().st_mtime_ns:
        log("cached", oracle)
        return
    log("oracle", oracle)
    names = ("unary", "unary_pointer", "operation", "operations[0]", "no_arguments", "with_variadic", "chooser", "unprototyped", "handlers.on_event", "handlers.on_done", "namer", "constant_function", "null_function")
    rows = []
    for name in names:
        out = run_cmd(["gdb", "-nx", "-batch", "-q", "-iex", "set auto-load off", "-iex", "set debuginfod enabled off", "-ex", f"whatis {name}", "-ex", f"print {name}", str(prog)], capture=True, check=False).stdout
        typ, target = "", ""
        for line in out.splitlines():
            if line.startswith("type = "):
                typ = line[7:]
            elif line.startswith("$1 = "):
                target = m.group(1) if (m := re.search(r"<([^>]*)>$", line)) else ""
        rows.append(f"{name}\t{typ}\t{target}\n")
    write_atomic(oracle, "".join(rows))


def generate_gosym_oracle(prog: Path) -> None:
    oracle = Path(f"{prog}.gosym")
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= max(prog.stat().st_mtime_ns, GOSYM_ORACLE.stat().st_mtime_ns):
        log("cached", oracle)
        return
    log("oracle", oracle)
    write_atomic(oracle, run_cmd([str(GOSYM_ORACLE), str(prog)], capture=True).stdout)


def generate_disassembly_oracle(elf: Path) -> None:
    DISASM_ORACLE_DIR.mkdir(parents=True, exist_ok=True)
    oracle = DISASM_ORACLE_DIR / f"{elf.name}.objdump"
    header = f"microscope-disassembly-oracle-v1 {os.path.realpath(elf)}"
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= elf.stat().st_mtime_ns and oracle.read_text(encoding="utf-8", errors="replace").splitlines()[:1] == [header]:
        log("cached", oracle)
        return
    log("oracle", oracle)
    write_atomic(oracle, f"{header}\n{run_cmd(['objdump', '-d', '-z', '-w', str(elf)], capture=True).stdout}")


def generate_coroutine_oracle(prog: Path) -> None:
    oracle = Path(f"{prog}.coroutines")
    STATE.track(oracle)
    if oracle.is_file() and oracle.stat().st_size > 0 and oracle.stat().st_mtime_ns >= max(prog.stat().st_mtime_ns, COROUTINE_ORACLE.stat().st_mtime_ns):
        log("cached", oracle)
        return
    log("oracle", oracle)
    dump = CACHE_TMP / f"{oracle.name}.{threading.get_ident()}.info"
    dump.parent.mkdir(parents=True, exist_ok=True)
    try:
        with dump.open("wb") as fh:
            subprocess.run(["readelf", "--debug-dump=info", str(prog)], stdout=fh, stderr=subprocess.DEVNULL, check=True)
        unique = sorted(set(run_cmd([str(COROUTINE_ORACLE), str(dump)], capture=True).stdout.splitlines()))
        write_atomic(oracle, "".join(f"{l}\n" for l in unique))
    finally:
        dump.unlink(missing_ok=True)


# ---------------------------------------------------------------------------
# Tokio 3-target-dir parallel builder & WASM kernels
# ---------------------------------------------------------------------------


def build_tokio_group(release: str, variants: list[tuple[str, str, str, str, tuple[str, ...]]], crates: str) -> list[Path]:
    target_dir = TOKIO_TARGET / release
    rustc_ver, tokio_mtime = read_tool_version("rustc"), newest_mtime_ns([TOKIO_DIR])
    lock_file = TOKIO_DIR / f"tokio-{release}" / "Cargo.lock" if release in TOKIO_LTS_RELEASES else TOKIO_DIR / "Cargo.lock"
    lock_args = ["--config", f"resolver.lockfile-path='{ROOT / lock_file}'"] if release in TOKIO_LTS_RELEASES else []
    outputs, checkout_stamp, cleaned = [], target_dir / ".checkout", False

    for variant, profile, flags, features, packages in variants:
        prof_dir = "debug" if profile == "dev" else profile
        outs = [OUT / f"tokio-{pkg}-{variant}" for pkg in packages]
        outputs.extend(outs)
        stamp = STATE.stamp_path(f"tokio__{variant}")
        sig = f"{CHECKOUT}\nrustc={rustc_ver}\ncrates={crates}\nlock={lock_file}\nvariant={variant}\nprofile={profile}\nflags={flags}\nfeatures={features}\npackages={' '.join(packages)}\n"
        if stamp.is_file() and stamp.read_text(encoding="utf-8") == sig and all(o.is_file() and tokio_mtime <= o.stat().st_mtime_ns for o in outs):
            for o in outs:
                STATE.record_rebuilt(o, False)
            log("cached", f"tokio fixtures ({variant})")
            continue

        env_args: dict[str, str | None] = {"CARGO_TARGET_DIR": str(target_dir), "RUSTFLAGS": f"{os.environ.get('RUSTFLAGS', '')} -D warnings {flags}".strip()}
        ws = ["--quiet", "--offline", "--locked", "--manifest-path", str(TOKIO_DIR / "Cargo.toml"), "--profile", profile, "--config", "source.crates-io.replace-with='vendored'", "--config", f"source.vendored.directory='{crates}'", *lock_args]
        pkg_args = [a for pkg in packages for a in ("--package", pkg)]
        if not cleaned and checkout_stamp.is_file() and checkout_stamp.read_text(encoding="utf-8").strip() != CHECKOUT:
            run_cmd(["cargo", "clean", *ws, *pkg_args], extra_env=env_args)
            cleaned = True
        log("cargo", f"tokio fixtures ({variant})")
        run_cmd(["cargo", "build", *ws, *pkg_args, *(["--features", features] if features else [])], extra_env=env_args)
        write_atomic(checkout_stamp, CHECKOUT + "\n")
        for pkg, out_path in zip(packages, outs):
            STATE.record_rebuilt(out_path, copy_if_changed(target_dir / prof_dir / pkg, out_path, executable=True))
        write_atomic(stamp, sig)
    return outputs


def build_tokio_fixtures(pool: concurrent.futures.ThreadPoolExecutor) -> list[Path]:
    crates = require_env("MICROSCOPE_FIXTURE_CRATES")
    t154 = sorted(Path(crates).glob("tokio-1.54.*"))
    t154_src = str(t154[0]) if t154 else f"{crates}/tokio-1.54.1"
    groups = {
        "1.54": [
            ("o0", "dev", "", "", (*TOKIO_ALL, "scale", "corrupt", "profile")),
            ("o3", "release", "", "", (*TOKIO_ALL, "profile")),
            ("abort", "abort", "", "", ("panics",)),
            ("lines", "lines", "", "", ("workers",)),
            ("stripped", "stripped", "", "", ("workers",)),
            ("remapped", "dev", f"--remap-path-prefix={t154_src}=/vendor/tokio", "", ("workers",)),
            ("unstable", "dev", "--cfg tokio_unstable", "", ("workers",)),
            ("traced", "dev", "--cfg tokio_unstable", "workers/tracing", ("workers",)),
            ("parking-lot", "dev", "", "workers/parking-lot", ("workers",)),
            ("wrapped", "dev", "", "workers/wrapped", ("workers",)),
            ("legacy", "dev", "-Z unstable-options -C symbol-mangling-version=legacy", "", ("panics", "workers")),
        ],
        "1.53": [("1.53-o0", "dev", "", "", TOKIO_LTS), ("1.53-o3", "release", "", "", TOKIO_LTS)],
        "1.51": [("1.51-o0", "dev", "", "", TOKIO_LTS), ("1.51-o3", "release", "", "", TOKIO_LTS)],
    }

    tokio_outs: list[Path] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as tpool:
        for fut in [tpool.submit(build_tokio_group, rel, vs, crates) for rel, vs in groups.items()]:
            tokio_outs.extend(fut.result())

    post: list[tuple] = []
    for variant, pkgs in (("o0", (*TOKIO_ALL, "scale", "corrupt", "profile")), ("o3", (*TOKIO_ALL, "profile"))):
        for pkg in pkgs:
            p = OUT / f"tokio-{pkg}-{variant}"
            post.append(task(generate_coroutine_oracle, p))
            tokio_outs.append(Path(f"{p}.coroutines"))

    core_env: dict[str, str | None] = {"TRUTH_CORE": "1", "MALLOC_ARENA_MAX": "1"}
    for name in ("o0", "o3", "1.51-o0", "1.51-o3", "1.53-o0", "1.53-o3"):
        w, r = OUT / f"tokio-workers-{name}", OUT / f"tokio-runtimes-{name}"
        post.extend([
            task(generate_core, Path(f"{w}.core"), 5, CORE_DEFAULT, [w], [str(w)], extra_env=core_env),
            task(generate_core, Path(f"{w}-current.core"), 5, CORE_DEFAULT, [w], [str(w), "current"], extra_env=core_env),
            task(generate_core, Path(f"{r}.core"), 5, CORE_DEFAULT, [r], [str(r)], extra_env=core_env),
        ])
        tokio_outs.extend([Path(f"{w}.core"), Path(f"{w}.core.log"), Path(f"{w}-current.core"), Path(f"{w}-current.core.log"), Path(f"{r}.core"), Path(f"{r}.core.log")])
    for name in ("o0", "o3", "1.51-o3", "1.53-o3"):
        v = OUT / f"tokio-values-{name}"
        post.append(task(generate_core, Path(f"{v}.core"), 5, CORE_DEFAULT, [v], [str(v)], extra_env=core_env))
        tokio_outs.extend([Path(f"{v}.core"), Path(f"{v}.core.log")])

    run_parallel(pool, post)
    write_atomic(TOKIO_OUTPUTS, "".join(f"{p}\n" for p in sorted(set(tokio_outs))))
    return tokio_outs


def build_visualizer_rlib() -> None:
    out = OUT / "libmicroscope_visualizer.rlib"
    cmd = [
        "rustc", "--edition=2024", "--target", "wasm32-unknown-unknown",
        "--crate-type", "rlib", "--crate-name", "microscope_visualizer",
        "-C", "opt-level=s", "-C", "panic=abort",
        "sdk/rust-visualizer/src/lib.rs", "-o", str(out),
    ]
    run_cached_build(
        [Path("sdk/rust-visualizer")],
        out,
        f"compiler={read_tool_version('rustc')}\ntarget=wasm32-unknown-unknown",
        cmd,
        extra_env={"RUSTFLAGS": "", "CARGO_ENCODED_RUSTFLAGS": ""},
    )


def build_visualizer_wasm(src: Path, out: Path) -> None:
    rlib = OUT / "libmicroscope_visualizer.rlib"
    cmd = [
        "rustc", "--edition=2024", "--target", "wasm32-unknown-unknown",
        "--crate-type", "cdylib", "-C", "opt-level=s", "-C", "panic=abort", "-C", "strip=symbols",
        "--extern", f"microscope_visualizer={rlib}",
        str(src), "-o", str(out),
    ]
    run_cached_build(
        [src, rlib],
        out,
        f"compiler={read_tool_version('rustc')}\ntarget=wasm32-unknown-unknown",
        cmd,
        extra_env={"RUSTFLAGS": "", "CARGO_ENCODED_RUSTFLAGS": ""},
    )


def visualizer_wasm_tasks() -> list[tuple]:
    return [
        task(build_visualizer_wasm, C_DIR / "life/life.rs", OUT / "life.wasm"),
        task(build_visualizer_wasm, CPP_DIR / "tree/tree.rs", OUT / "tree.wasm"),
        task(build_visualizer_wasm, RUST_DIR / "chess/chess-board.rs", OUT / "chess-board.wasm"),
        task(build_visualizer_wasm, Path("web/e2e/visualizers/cells.rs"), OUT / "cells.wasm"),
    ]


def build_visualizer_fixtures() -> None:
    build_visualizer_rlib()
    with concurrent.futures.ThreadPoolExecutor(max_workers=MAX_JOBS) as pool:
        run_parallel(pool, visualizer_wasm_tasks())


def build_wasm_kernels() -> list[tuple]:
    def rust_btree() -> None:
        out, ref = OUT / "rust-btree.wasm", Path("views/kernels/rust-btree.wasm")
        cmd = ["zig", "build-exe", "-target", "wasm32-freestanding", "-O", "ReleaseSmall", "-fno-entry", "-rdynamic", "--stack", "16384", "--dep", "microscope_kernel", "-Mroot=views/kernels/rust-btree.zig", "-Mmicroscope_kernel=sdk/zig/microscope_kernel.zig", f"-femit-bin={out}"]
        def go() -> None:
            run_cmd(cmd)
            if not filecmp.cmp(out, ref, shallow=False):
                raise BuildError(f"{ref} is not what its source builds: copy {out} there")
        run_cached_build([Path("views/kernels/rust-btree.zig"), Path("sdk/zig/microscope_kernel.zig"), ref], out, f"compiler=zig {read_zig_version()}\ntarget=wasm32-freestanding", cmd, action=go)

    def tutorial_tree() -> None:
        out = OUT / "tutorial-tree.wasm"
        run_cached_build([C_DIR / "tutorial/tree.c", Path("sdk/c")], out, f"compiler=zig {read_zig_version()}\ntarget=wasm32-freestanding", ["zig", "cc", "--target=wasm32-freestanding", "-Os", "-nostdlib", "-Wl,--no-entry", "-Wl,-z,stack-size=16384", "-Isdk/c", str(C_DIR / "tutorial/tree.c"), "-o", str(out)])

    def embedded_rust() -> None:
        out, kdir = OUT / "embedded-views-rust-tree.wasm", RUST_DIR / "embedded-views/kernel"
        cmd = ["cargo", "build", "--quiet", "--release", "--target", "wasm32-unknown-unknown", "-Zbuild-std=core,panic_abort", "--manifest-path", str(kdir / "Cargo.toml")]
        def go() -> None:
            run_cmd(cmd, extra_env={"RUSTFLAGS": "", "CARGO_ENCODED_RUSTFLAGS": "", "CARGO_TARGET_DIR": "build/kernels"})
            copy_if_changed(Path("build/kernels/wasm32-unknown-unknown/release/tree.wasm"), out)
        run_cached_build([kdir], out, f"compiler={read_tool_version('rustc')}\ntarget=wasm32-unknown-unknown", cmd, action=go)

    return [task(rust_btree), task(tutorial_tree), task(embedded_rust), *visualizer_wasm_tasks()]


# ---------------------------------------------------------------------------
# Suite caching & stale-output GC
# ---------------------------------------------------------------------------


def suite_signature() -> str:
    tools = ("gcc", "g++", "clang", "clang++", "clang++-libc++", "musl-gcc", "musl-clang", "rustc", "cargo", "go", "zig", "odin", "gfortran", "ldc2", "nim", "gnatmake", "objdump", "gdb", "setarch", "dwz")
    env_keys = ("GOOS", "GOARCH", "GLIBC_STATIC_LIBRARIES", "MICROSCOPE_FIXTURE_CRATES", "MICROSCOPE_NODE", "MICROSCOPE_CPYTHON", "MICROSCOPE_V8_TORQUE", "MICROSCOPE_UBUNTU_GLIBC", "MICROSCOPE_GALLERY_FIXTURES", "MICROSCOPE_ZIG_VERSION")
    lines = [CHECKOUT, "suite-v2", *(f"{k}={os.environ.get(k, '')}" for k in env_keys)]
    lines.extend(f"{p} {os.stat(p).st_mtime_ns}" for t in tools if (p := shutil.which(t)))
    return "\n".join(lines) + "\n"


def suite_is_current(sig: str) -> bool:
    if not (SUITE_STAMP.is_file() and SUITE_OUTPUTS.is_file() and SUITE_STAMP.read_text(encoding="utf-8") == sig):
        return False
    watched = [FIXTURES, Path("sdk"), Path("views/kernels"), Path("web/e2e/visualizers"), Path("scripts/gosym-oracle"), Path("scripts/coroutine-oracle"), Path("scripts/stack-guard-mappings.c"), Path(__file__).resolve(), FRAME_ORACLE_SCRIPT]
    if newest_mtime_ns(watched) > SUITE_STAMP.stat().st_mtime_ns:
        return False
    return all(Path(l).exists() for l in SUITE_OUTPUTS.read_text(encoding="utf-8").splitlines() if l)


def gc_stale_outputs() -> None:
    keep = set(STATE.declared) | set(STATE.active_stamps) | {SUITE_STAMP, SUITE_OUTPUTS, TOKIO_OUTPUTS}
    removed_files, removed_tokio = 0, 0
    for root, dirs, files in os.walk(OUT, topdown=False):
        rp = Path(root)
        for name in files:
            if (p := rp / name) not in keep:
                p.unlink(missing_ok=True)
                removed_files += 1
        for d in dirs:
            try:
                (rp / d).rmdir()
            except OSError:
                pass
    if TOKIO_TARGET.is_dir():
        for entry in TOKIO_TARGET.iterdir():
            if entry.name not in {"1.54", "1.53", "1.51"}:
                shutil.rmtree(entry, ignore_errors=True) if entry.is_dir() and not entry.is_symlink() else entry.unlink(missing_ok=True)
                removed_tokio += 1
    if removed_files or removed_tokio:
        log("gc", f"removed {removed_files} stale fixture files and {removed_tokio} old tokio target dirs")


# ---------------------------------------------------------------------------
# Full fixture manifest & staged parallel execution
# ---------------------------------------------------------------------------


def build_all() -> None:
    glibc_static = require_env("GLIBC_STATIC_LIBRARIES")
    cpython_dir, node_dir, v8_torque = Path(require_env("MICROSCOPE_CPYTHON")), Path(require_env("MICROSCOPE_NODE")), Path(require_env("MICROSCOPE_V8_TORQUE"))
    require_env("MICROSCOPE_UBUNTU_GLIBC")
    zig_ver = read_zig_version()
    gcc_meta = f"compiler={read_tool_version('gcc')}\ntarget=x86_64-linux\nbackend=gcc"
    rust_sdk_meta = f"compiler={read_tool_version('rustc')}\ntarget=x86_64-linux\nbackend=rustc"

    O0_PIE = ("-O0", "-g3", "-fPIE", "-pie")
    O0_PIE_PT = (*O0_PIE, "-pthread")
    D5_O0_FP = ("-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fPIE", "-pie")
    D5_O2_NOFP = ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-fPIE", "-pie")
    D5_O0_FP_PT = (*D5_O0_FP, "-pthread")
    D5_O2_NOFP_PT = (*D5_O2_NOFP, "-pthread")
    R_O0, R_O2 = ("-C", "opt-level=0", "-C", "force-frame-pointers=yes"), ("-C", "opt-level=2", "-C", "force-frame-pointers=no")
    GO_O0, GO_PIE = ("-buildmode=pie", "-gcflags=all=-N -l"), ("-buildmode=pie",)
    Z_DBG, Z_SAFE, Z_FAST = ("-O", "Debug", "-fPIE", "-fno-omit-frame-pointer"), ("-O", "ReleaseSafe", "-fPIE", "-fomit-frame-pointer"), ("-O", "ReleaseFast", "-fPIE", "-fomit-frame-pointer")
    RPATH = ("-Wl,-rpath,$ORIGIN",)

    with concurrent.futures.ThreadPoolExecutor(max_workers=MAX_JOBS) as pool:
        run_parallel(pool, [
            task(build_c, "gcc", Path("scripts/stack-guard-mappings.c"), STACK_GUARD, "-O2"),
            task(build_go, Path("scripts/coroutine-oracle"), COROUTINE_ORACLE),
            task(build_go, Path("scripts/gosym-oracle"), GOSYM_ORACLE),
            task(build_visualizer_rlib),
        ])

        tokio_runner = concurrent.futures.ThreadPoolExecutor(max_workers=1)
        tokio_fut = tokio_runner.submit(build_tokio_fixtures, pool)
        try:
            # Wave A: shared libs, rlibs, wasm kernels, and all standalone fixtures.
            wave_a: list[tuple] = [
                *build_wasm_kernels(),
                task(build_c_shared, "gcc", C_DIR / "shared/library.c", OUT / "libglobals.so", "-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer"),
                task(run_cached_build, [C_DIR / "embedded-views", Path("sdk/c")], OUT / "libembedded-views.so", gcc_meta, ["gcc", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O0", "-g3", "-gdwarf-5", "-Isdk/c", str(C_DIR / "embedded-views/library.c"), "-o", str(OUT / "libembedded-views.so")]),
                task(build_c_shared, "gcc", C_DIR / "moved-code/library.c", OUT / "libmoved-code.so", "-O0", "-g3", "-gdwarf-5"),
                task(build_c_shared, "gcc", C_DIR / "tls-accessors/library.c", OUT / "libtls-accessors.so", "-O2", "-g3", "-gdwarf-5", "-mtls-dialect=gnu"),
                task(build_c_shared, "gcc", C_DIR / "tls-accessors/library.c", OUT / "libtls-accessors-desc.so", "-O2", "-g3", "-gdwarf-5", "-mtls-dialect=gnu2"),
                task(build_c_shared, "gcc", C_DIR / "module-frames/library.c", OUT / "libmodule-frames.so", "-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer"),
                task(build_c, "gcc", C_DIR / "basic.c", OUT / "split/basic-debuglink.full", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_c, "gcc", C_DIR / "basic.c", OUT / "split/basic-build-id.full", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-Wl,--build-id"),
                task(build_c_shared, "gcc", C_DIR / "module-frames/library.c", OUT / "split/libmodule-frames.so.full", "-O0", "-g3", "-gdwarf-5", "-Wl,--build-id", "-Wl,-soname,libmodule-frames.so"),
                task(build_symbols_lib, "gcc", OUT / "libelf-symbols-gcc.so"),
                task(build_symbols_lib, "clang", OUT / "libelf-symbols-clang.so"),
                task(build_symbols_lib, "gcc", OUT / "libelf-symbols-stripped.so.full", "libelf-symbols-stripped.so"),
                task(build_symbols_lib, "gcc", OUT / "libelf-symbols-minidebug.so.full", "libelf-symbols-minidebug.so"),
                task(build_c_shared, "gcc", C_DIR / "tls-modules/library.c", OUT / "libtls-modules.so", "-O0", "-g3", "-gdwarf-5"),
                task(build_c_shared, "gcc", C_DIR / "tls-modules/plugin.c", OUT / "libtls-plugin.so", "-O0", "-g3", "-gdwarf-5"),
                task(build_c_shared, "musl-gcc", C_DIR / "tls-modules/library.c", OUT / "libtls-modules-musl.so", "-O0", "-g3", "-gdwarf-5"),
                task(build_c_shared, "musl-gcc", C_DIR / "tls-modules/plugin.c", OUT / "libtls-plugin-musl.so", "-O0", "-g3", "-gdwarf-5"),
                task(build_c_shared, "gcc", C_DIR / "locations/library.c", OUT / "liblocations.so", "-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer"),
                task(build_c_shared, "gcc", C_DIR / "data-library/library.c", OUT / "libdata.so", "-O0", "-g3", "-gdwarf-5", "-nostdlib"),
                task(build_c_shared, "gcc", C_DIR / "crash/library.c", OUT / "libcrash.so", "-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-Wl,--build-id"),
                task(build_c_shared, "gcc", C_DIR / "crash/library.c", OUT / "libcrash-rebuilt.so", "-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-Wl,--build-id", "-DCRASH_REBUILT"),
                task(build_go, GO_DIR / "hosted", OUT / "libgo-hosted.so", "-buildmode=c-shared", "-gcflags=all=-N -l", cgo=1, cc="gcc", cflags="-g -O0", extra_outputs=(OUT / "libgo-hosted.h",)),
                task(run_cached_build, [Path("sdk/rust")], OUT / "libmicroscope_views.rlib", rust_sdk_meta, ["rustc", "--edition=2024", "-D", "warnings", "--crate-type", "rlib", "--crate-name", "microscope_views", "sdk/rust/src/lib.rs", "-o", str(OUT / "libmicroscope_views.rlib")]),
                task(run_cached_build, [Path("sdk/rust-probes")], OUT / "libmicroscope_probes.rlib", rust_sdk_meta, ["rustc", "--edition=2024", "-D", "warnings", "-C", "opt-level=2", "--crate-type", "rlib", "--crate-name", "microscope_probes", "--cfg", 'feature="enabled"', "sdk/rust-probes/src/lib.rs", "-o", str(OUT / "libmicroscope_probes.rlib")]),
                task(run_cached_build, [Path("sdk/rust-probes")], OUT / "libmicroscope_probes_c.so", rust_sdk_meta, ["rustc", "--edition=2024", "-D", "warnings", "-C", "opt-level=2", "--crate-type", "cdylib", "--crate-name", "microscope_probes", "--cfg", 'feature="enabled"', "--cfg", 'feature="c"', "sdk/rust-probes/src/lib.rs", "-o", str(OUT / "libmicroscope_probes_c.so")]),
            ]
            for ver in ("2.27", "2.31", "2.35"):
                wave_a.append(task(build_ubuntu_tls, "library", ver, OUT / f"libtls-modules-glibc{ver}.so", [str(C_DIR / "tls-modules/library.c")], []))
                wave_a.append(task(build_ubuntu_tls, "library", ver, OUT / f"libtls-plugin-glibc{ver}.so", [str(C_DIR / "tls-modules/plugin.c")], []))

            shapes_v = [("g++", OUT / "dwz/gcc-o0", ("-O0",)), ("g++", OUT / "dwz/gcc-o2", ("-O2",)), ("clang++", OUT / "dwz/clang-o2", ("-O2", "-gdwarf-4"))]
            for comp, d, fl in shapes_v:
                meta = f"compiler={read_tool_version(comp)}\ntarget=x86_64-linux\nbackend={comp}"
                wave_a.append(task(run_cached_build, [CPP_DIR / "shapes"], d / "plain/libshapes.so", meta, [comp, "-std=c++20", "-Wall", "-Wextra", "-Werror", "-g", *fl, "-Wl,--build-id", "-shared", "-fPIC", "-Wl,-soname,libshapes.so", str(CPP_DIR / "shapes/library.cpp"), str(CPP_DIR / "shapes/geometry.cpp"), "-o", str(d / "plain/libshapes.so")]))

            step_v = [("g++", OUT / "cpp-stepping/gcc-o0", ("-O0",)), ("clang++", OUT / "cpp-stepping/clang-o0", ("-O0",)), ("clang++-libc++", OUT / "cpp-stepping/libcxx-o0", ("-O0",)), ("clang++", OUT / "cpp-stepping/clang-cet", ("-O0", "-fcf-protection=full"))]
            for comp, d, fl in step_v:
                meta = f"compiler={read_tool_version(comp)}\ntarget=x86_64-linux\nbackend={comp}"
                wave_a.append(task(run_cached_build, [CPP_DIR / "stepping"], d / "libstepping.so", meta, [comp, "-std=c++20", "-Wall", "-Wextra", "-Werror", "-g", *fl, "-shared", "-fPIC", "-Wl,-soname,libstepping.so", str(CPP_DIR / "stepping/library.cpp"), "-o", str(d / "libstepping.so")]))
            for comp, sub in (("g++", "gcc-og"), ("clang++", "clang-og")):
                wave_a.append(task(build_program, comp, CPP_DIR / "stepping/inline.cpp", OUT / f"cpp-stepping/{sub}/inline", "-std=c++17", "-Wall", "-Wextra", "-Werror", "-g", "-Og"))

            # C standalone fixtures
            for name in ("basic", "attach", "signal-query-filter", "attach-restart", "attach-fork", "spin", "process-environment", "output-streams", "line-sliding", "terminate", "signal-policy", "signals", "fatal-signal", "interrupt", "memfd-exec", "fork", "fork-orphans", "vfork", "signal-altstack", "program-trap", "job-control", "reexec", "exec-target", "process-tree"):
                wave_a.append(task(build_c, "gcc", C_DIR / f"{name}.c", OUT / name, *O0_PIE))
            for name in ("attach-threads", "attach-sleepers", "attach-clones", "attach-exited-leader", "attach-leader-exits", "syscalls", "exited-leader", "threads", "thread-burst", "vfork-threads", "thread-exec", "exec-other", "hot-calls", "thread-stress"):
                wave_a.append(task(build_c, "gcc", C_DIR / f"{name}.c", OUT / name, *O0_PIE_PT))
            for src, pref in (("records.c", "records-c"), ("enums.c", "enums-c"), ("variables-parameters.c", "variables-parameters"), ("frames.c", "frames")):
                for comp in ("gcc", "clang"):
                    wave_a.append(task(build_c, comp, C_DIR / src, OUT / f"{pref}-{comp}-o0", *D5_O0_FP))
                    wave_a.append(task(build_c, comp, C_DIR / src, OUT / f"{pref}-{comp}-o2", *D5_O2_NOFP))
            for comp in ("gcc", "clang"):
                for lvl in ("o0", "o2"):
                    wave_a.append(task(build_c, comp, C_DIR / "returns.c", OUT / f"returns-c-{comp}-{lvl}", f"-O{lvl[1]}", "-g3", "-gdwarf-5", "-fPIE", "-pie"))
                for lvl in ("o0", "o1"):
                    wave_a.append(task(build_c, comp, C_DIR / "variables-inline.c", OUT / f"variables-inline-{comp}-{lvl}", f"-O{lvl[1]}", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fPIE", "-pie"))
                wave_a.append(task(build_c, comp, C_DIR / "inline.c", OUT / f"inline-{comp}-o1", "-O1", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fPIE", "-pie"))
                wave_a.append(task(build_c, comp, C_DIR / "inline.c", OUT / f"inline-{comp}-o2", *D5_O2_NOFP))
                wave_a.append(task(build_c, comp, C_DIR / "inline-threads.c", OUT / f"inline-threads-{comp}-o2", *D5_O2_NOFP_PT))
                wave_a.append(task(build_c, comp, C_DIR / "function-types.c", OUT / f"function-types-{comp}-o0", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"))
                wave_a.append(task(build_c, comp, C_DIR / "types.c", OUT / f"types-c-{comp}-o0", *D5_O0_FP))
                wave_a.append(task(build_c, comp, C_DIR / "tls.c", OUT / f"globals-tls-{comp}", *D5_O0_FP_PT))
                wave_a.append(task(build_c, comp, C_DIR / "floats.c", OUT / f"floats-c-{comp}", *O0_PIE))
                wave_a.append(task(build_c, comp, C_DIR / "repeated-calls.c", OUT / f"repeated-calls-{comp}-o0", "-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie"))
                wave_a.append(task(build_c, comp, C_DIR / "tail-calls.c", OUT / f"tail-calls-{comp}-o2", *D5_O2_NOFP))
                wave_a.append(task(build_c, comp, C_DIR / "watch-locals.c", OUT / f"watch-locals-{comp}-o0", *D5_O0_FP_PT))
                wave_a.append(task(build_c, comp, C_DIR / "variables.c", OUT / f"variables-{comp}-o0", *D5_O0_FP))
                wave_a.append(task(build_c, comp, C_DIR / "variables.c", OUT / f"variables-{comp}-o2", "-O2", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fPIE", "-pie"))
            for name in ("hit-count-threads", "hit-count-spin", "hit-count-signals", "trap-jump", "watch-threads", "watch-steady", "watch-attach", "variables-threads"):
                wave_a.append(task(build_c, "gcc", C_DIR / f"{name}.c", OUT / name, *D5_O0_FP_PT))
            for comp, src, name, fl in [
                ("gcc", "basic.c", "basic-relocated", (*O0_PIE, f"-ffile-prefix-map={ROOT}=/nonexistent/microscope")),
                ("gcc", "basic.c", "basic-64k", (*O0_PIE, "-Wl,-z,max-page-size=0x10000")),
                ("gcc", "basic.c", "basic-split-dwarf", ("-O0", "-g3", "-gsplit-dwarf", "-fPIE", "-pie")),
                ("gcc", "basic.c", "basic.o", ("-O0", "-g3", "-c")),
                ("musl-gcc", "attach-threads.c", "attach-threads-musl", O0_PIE_PT),
                ("gcc", "syscall-sweep.c", "syscall-sweep", ("-O1", "-g")),
                ("gcc", "syscall-burst.c", "syscall-burst", ("-O2", "-g")),
                ("gcc", "syscall-load.c", "syscall-load", ("-O1", "-g", "-fno-omit-frame-pointer", "-pthread")),
                ("gcc", "syscall-exceptions.c", "syscall-exceptions", ("-O1", "-g", "-fno-omit-frame-pointer")),
                ("gcc", "profile-calls.c", "profile-calls", ("-O2", "-g", "-fno-omit-frame-pointer")),
                ("gcc", "refuse-ptrace.c", "refuse-ptrace", ("-O2", "-g")),
                ("gcc", "profile-kernel.c", "profile-kernel", ("-O2", "-g", "-fno-omit-frame-pointer")),
                ("gcc", "profile-bigframe.c", "profile-bigframe", ("-O2", "-g", "-fomit-frame-pointer")),
                ("gcc", "profile-inline.c", "profile-inline", ("-O2", "-g", "-fno-omit-frame-pointer")),
                ("gcc", "profile-deep.c", "profile-deep", ("-O2", "-g", "-fno-omit-frame-pointer")),
                ("clang", "profile-inline.c", "profile-inline-clang-split", ("-O2", "-g", "-gsplit-dwarf", "-fdebug-compilation-dir=.", "-fno-omit-frame-pointer")),
                ("gcc", "catch.c", "catch-gcc-o0", D5_O0_FP_PT),
                ("clang", "catch.c", "catch-clang-o2-nopie", ("-g3", "-gdwarf-5", "-pthread", "-O2", "-fomit-frame-pointer", "-no-pie")),
                ("gcc", "catch.c", "catch-spin", ("-O0", "-g3", "-DSPIN", "-pthread")),
                ("gcc", "syscalls.c", "syscalls-nolines", ("-O0", "-fPIE", "-pie", "-pthread")),
                ("gcc", "variables.c", "variables-gcc-nopie", ("-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fno-pie", "-no-pie")),
                ("gcc", "command-names.c", "command-names", D5_O0_FP),
                ("gcc", "realigned.c", "realigned-gcc-o0", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("gcc", "realigned.c", "realigned-gcc-o2", ("-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("clang", "realigned.c", "realigned-clang-o2", ("-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("gcc", "pieces.c", "pieces-gcc-o0", D5_O0_FP),
                ("gcc", "pieces.c", "pieces-gcc-o2", ("-O2", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("clang", "pieces.c", "pieces-clang-o2", ("-O2", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "variables-static.c", "variables-static-gcc-o2", D5_O2_NOFP),
                ("clang", "variables-static.c", "variables-static-clang-o2", D5_O2_NOFP),
                ("gcc", "variables-static.c", "variables-static-gcc-nopie", ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie")),
                ("gcc", "shared/main.c", "globals-shared", (*D5_O0_FP, "-ldl")),
                ("gcc", "code-copy.c", "code-copy", ("-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("gcc", "null-call.c", "null-call", D5_O0_FP),
                ("musl-gcc", "threads.c", "threads-musl", O0_PIE_PT),
                ("musl-gcc", "threads.c", "threads-musl-static", ("-O0", "-g3", "-static", "-pthread")),
                ("gcc", "strings.c", "strings-c-gcc-o0", O0_PIE),
                ("gcc", "glibc.c", "glibc-c-gcc-o0", O0_PIE),
                ("gcc", "glibc.c", "glibc-c-gcc-o2", ("-O2", "-g3", "-fPIE", "-pie")),
                ("clang", "glibc.c", "glibc-c-clang-o0", O0_PIE),
                ("gcc", "signal-steps.c", "signal-steps", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("clang", "signal-steps.c", "signal-steps-clang", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "measure.c", "measure-gcc-nodebug", ("-O0", "-fPIE", "-pie")),
                ("clang", "measure.c", "measure-clang-nopie-lazy", ("-O1", "-fno-pie", "-no-pie", "-Wl,-z,lazy")),
                ("gcc", "measure.c", "measure-gcc-static", ("-O0", "-static", f"-L{glibc_static}")),
                ("gcc", "thread-steps.c", "thread-steps-gcc-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("clang", "thread-steps.c", "thread-steps-clang-o2", ("-O2", "-g3", "-fPIE", "-pie", "-pthread")),
                ("gcc", "step.c", "step", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "step-targets.c", "step-targets-gcc-o0", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("clang", "step-targets.c", "step-targets-clang-o0", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("gcc", "step-targets.c", "step-targets-gcc-o2", ("-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("gcc", "jump.c", "jump", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "stepping-boundaries.c", "stepping-boundaries-gcc-o0", D5_O0_FP),
                ("clang", "stepping-boundaries.c", "stepping-boundaries-clang-o0", D5_O0_FP),
                ("gcc", "stepping-boundaries.c", "stepping-boundaries-gcc-o2", D5_O2_NOFP),
                ("clang", "stepping-boundaries.c", "stepping-boundaries-clang-o2", ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-mno-red-zone", "-fPIE", "-pie")),
                ("gcc", "tail-frames.c", "tail-frames-gcc-o2", D5_O2_NOFP),
                ("gcc", "tail-frames.c", "tail-frames-gcc-o2-dwarf4", ("-O2", "-g3", "-gdwarf-4", "-fomit-frame-pointer", "-fPIE", "-pie")),
                ("clang", "tail-frames.c", "tail-frames-clang-o2", D5_O2_NOFP),
                ("gcc", "profile-stacks.c", "profile-stacks-gcc-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("gcc", "profile-stacks.c", "profile-stacks-gcc-o2-nofp", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("clang", "profile-stacks.c", "profile-stacks-clang-o2", ("-O2", "-g3", "-fno-omit-frame-pointer", "-fno-pie", "-no-pie", "-pthread")),
                ("clang", "profile-stacks.c", "profile-stacks-clang-o2-nofp", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("clang", "profile-stacks.c", "profile-stacks-clang-o2-nocfi", ("-O2", "-fno-omit-frame-pointer", "-fno-asynchronous-unwind-tables", "-fno-unwind-tables", "-fPIE", "-pie", "-pthread", "-s")),
                ("musl-gcc", "profile-stacks.c", "profile-stacks-musl", ("-O2", "-g3", "-fno-omit-frame-pointer", "-static", "-pthread")),
                ("musl-gcc", "profile-stacks.c", "profile-stacks-musl-nofp", ("-O2", "-g3", "-fomit-frame-pointer", "-static", "-pthread")),
                ("gcc", "profile-stacks.c", "profile-stacks-gcc-mold", ("-O2", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-fuse-ld=mold", "-pthread")),
                ("gcc", "profile-attach.c", "profile-attach-gcc-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("clang", "profile-attach.c", "profile-attach-clang-o2-nofp", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("gcc", "profile-attach-children.c", "profile-attach-children-gcc-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "profile-signals.c", "profile-signals-gcc-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("clang", "profile-signals.c", "profile-signals-clang-o2-nofp", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "profile-vdso.c", "profile-vdso", ("-O2", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "profile-undescribed.c", "profile-undescribed", ("-O2", "-g3", "-mno-red-zone", "-fno-pie", "-no-pie")),
                ("gcc", "profile-moved-jit.c", "profile-moved-jit", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "profile-phases.c", "profile-phases", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("gcc", "profile-offcpu.c", "profile-offcpu", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("gcc", "profile-switches.c", "profile-switches", ("-O1", "-g", "-fno-omit-frame-pointer", "-pthread")),
                ("gcc", "profile-moments.c", "profile-moments", ("-O2", "-g3", "-fno-omit-frame-pointer", "-fno-optimize-sibling-calls", "-fPIE", "-pie")),
                ("gcc", "profile-slow-load.c", "profile-slow-load", ("-O2", "-g3", "-fno-omit-frame-pointer", "-fno-optimize-sibling-calls", "-fPIE", "-pie")),
                ("gcc", "profile-recursion.c", "profile-recursion", ("-O1", "-g", "-fno-omit-frame-pointer", "-fno-optimize-sibling-calls")),
                ("gcc", "overhead.c", "overhead", ("-O2", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("gcc", "step-over-libc.c", "step-over-libc", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "orphan-frames.c", "orphan-frames", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "assembly-after-code.c", "assembly-after-code", ("-O0", "-g3", "-fno-toplevel-reorder", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "undescribed-caller.c", "undescribed-caller", ("-O0", "-g3", "-fno-toplevel-reorder", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "freestanding-entry.c", "freestanding-entry", ("-O0", "-g3", "-static", "-nostdlib", "-fno-pie", "-no-pie", "-fno-stack-protector")),
                ("gcc", "freestanding-entry.c", "freestanding-entry-bare", ("-O0", "-g3", "-static", "-nostdlib", "-fno-pie", "-no-pie", "-fno-stack-protector", "-DBARE_ENTRY")),
                ("clang", "freestanding-entry.c", "freestanding-entry-clang", ("-O0", "-g3", "-static", "-nostdlib", "-fno-pie", "-fno-stack-protector")),
                ("gcc", "unwind.c", "unwind-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "unwind.c", "unwind-o2", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "unwind.c", "unwind-nopie", ("-O2", "-g3", "-fomit-frame-pointer", "-no-pie")),
                ("clang", "unwind.c", "unwind-clang-o2", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie")),
                ("gcc", "frames.c", "frames-gcc-o2-nopie", ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie")),
                ("gcc", "watch.c", "watch-gcc-o0", D5_O0_FP),
                ("clang", "watch.c", "watch-clang-o2", D5_O2_NOFP),
                ("gcc", "watch.c", "watch-gcc-o2-nopie", ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie")),
                ("gcc", "hit-counts.c", "hit-counts-gcc-o0", D5_O0_FP),
                ("clang", "hit-counts.c", "hit-counts-clang-o0", D5_O0_FP),
                ("clang", "hit-counts.c", "hit-counts-clang-o2", D5_O2_NOFP),
                ("gcc", "hit-counts.c", "hit-counts-gcc-o2-nopie", ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie")),
                ("gcc", "watch-steady.c", "watch-steady-spin", (*D5_O0_FP_PT, "-DSPIN")),
                ("gcc", "watch-slot-thief.c", "watch-slot-thief-main", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-pthread", "-DSTOLEN_SLOTS=3")),
                ("gcc", "watch-slot-thief.c", "watch-slot-thief-worker", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-pthread", "-DSTOLEN_SLOTS=4", "-DSTOLEN_BY_WORKER")),
                ("gcc", "watch-orphaner.c", "watch-orphaner", ("-O0", "-g")),
                ("gcc", "vdso.c", "vdso-gcc-o0", D5_O0_FP),
                ("gcc", "vdso.c", "vdso-gcc-o2", D5_O2_NOFP),
                ("clang", "vdso.c", "vdso-clang-o2-nopie", ("-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie")),
            ]:
                wave_a.append(task(build_c, comp, C_DIR / src, OUT / name, *fl))

            wave_a.extend([
                task(build_c_dir, "gcc", C_DIR / "pointer-memory", OUT / "pointer-memory-gcc-o0", *D5_O0_FP),
                task(build_c_dir, "gcc", C_DIR / "expressions", OUT / "expressions-c-gcc-o0-pie", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_c_dir, "gcc", C_DIR / "expressions", OUT / "expressions-c-gcc-o2-nopie", "-O2", "-g3", "-gdwarf-5", "-fno-pie", "-no-pie"),
                task(build_c_dir, "clang", C_DIR / "expressions", OUT / "expressions-c-clang-o0-nopie", "-O0", "-g3", "-gdwarf-5", "-fno-pie", "-no-pie"),
                task(build_c_dir, "clang", C_DIR / "expressions", OUT / "expressions-c-clang-o2-pie", "-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_c_dir, "gcc", C_DIR / "same-names", OUT / "same-names", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_c_dir, "gcc", C_DIR / "globals", OUT / "globals-c-gcc-o0", *D5_O0_FP),
                task(build_c_dir, "clang", C_DIR / "globals", OUT / "globals-c-clang-o0", *D5_O0_FP),
                task(build_c_dir, "gcc", C_DIR / "globals", OUT / "globals-c-gcc-o2", *D5_O2_NOFP),
                task(build_c_dir, "clang", C_DIR / "globals", OUT / "globals-c-clang-o2", *D5_O2_NOFP),
                task(build_c_dir, "gcc", C_DIR / "globals", OUT / "globals-c-gcc-nopie", "-O0", "-g3", "-gdwarf-5", "-fno-omit-frame-pointer", "-no-pie"),
                task(build_c_dir, "gcc", C_DIR / "life", OUT / "life", *O0_PIE),
                task(build_c_dir, "gcc", C_DIR / "metrics", OUT / "metrics", *O0_PIE, "-lm"),
                task(build_disassembly, "gcc", OUT / "disassembly-gcc-o0", "-O0", "-fno-omit-frame-pointer", "-fPIE", "-pie"),
                task(build_disassembly, "clang", OUT / "disassembly-clang-o2-nopie", "-O2", "-fomit-frame-pointer", "-no-pie"),
                task(build_disassembly, "gcc", OUT / "disassembly-gcc-mold", "-O0", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-fuse-ld=mold"),
                task(build_tls_modules, "musl-gcc", OUT / "tls-modules-musl-gcc-static", "-O0", "-static", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/main.c"), str(C_DIR / "tls-modules/library.c")),
                task(build_tls_modules, "musl-clang", OUT / "tls-modules-musl-clang-static-pie", "-O2", "-static-pie", "-fPIE", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/main.c"), str(C_DIR / "tls-modules/library.c")),
                task(build_tls_modules, "musl-clang", OUT / "tls-modules-musl-clang-static-pie-64k", "-O2", "-static-pie", "-Wl,-z,max-page-size=0x10000,-z,noseparate-code", "-fPIE", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/main.c"), str(C_DIR / "tls-modules/library.c")),
                task(build_tls_modules, "gcc", OUT / "tls-modules-gcc-static", "-O0", "-static", str(C_DIR / "tls-modules/main.c"), f"-L{glibc_static}", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/library.c")),
                task(build_tls_modules, "clang", OUT / "tls-modules-clang-static-pie", "-O2", "-static-pie", "-fPIE", str(C_DIR / "tls-modules/main.c"), f"-L{glibc_static}", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/library.c")),
                task(build_tls_modules, "gcc", OUT / "tls-modules-single-thread-gcc-static-pie", "-O0", "-static-pie", "-fPIE", str(C_DIR / "tls-modules/single-thread.c"), f"-L{glibc_static}", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/library.c")),
                task(build_tls_modules, "clang", OUT / "tls-modules-single-thread-clang-static", "-O2", "-static", str(C_DIR / "tls-modules/single-thread.c"), f"-L{glibc_static}", "-DSTATIC_BUILD", str(C_DIR / "tls-modules/library.c")),
            ])

            # C++ standalone fixtures
            for version, node in (("12.4", "22"), ("13.6", "24"), ("14.6", "26")):
                for comp in ("g++", "clang++"):
                    wave_a.append(task(build_cpp, comp, CPP_DIR / "inspector-string-view.cpp", OUT / f"inspector-string-view-{version}-{comp}", "-O0", "-isystem", str(v8_torque / version / "v8/include"), "-isystem", str(node_dir / node / "include")))
            for base in ("variables", "records", "globals", "enums"):
                for comp, tag in (("g++", "gcc"), ("clang++", "clang")):
                    wave_a.append(task(build_cpp, comp, CPP_DIR / f"{base}.cpp", OUT / f"{base}-cpp-{tag}-o0", *D5_O0_FP))
                    wave_a.append(task(build_cpp, comp, CPP_DIR / f"{base}.cpp", OUT / f"{base}-cpp-{tag}-o2", *D5_O2_NOFP))
            for opt in ("o0", "o2"):
                for comp, tag in (("g++", "gcc"), ("clang++", "clang"), ("clang++-libc++", "libcxx")):
                    wave_a.append(task(build_cpp, comp, CPP_DIR / "containers.cpp", OUT / f"containers-cpp-{tag}-{opt}", f"-O{opt[1]}", "-std=c++23", "-g3", "-gdwarf-5", "-fPIE", "-pie"))
            for comp, src, name, fl in [
                ("g++", "returns.cpp", "returns-cpp-gcc-o0", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("g++", "returns.cpp", "returns-cpp-gcc-o2", ("-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("clang++", "returns.cpp", "returns-cpp-clang-o2", ("-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("g++", "overloads.cpp", "overloads-cpp-gcc-o0", ("-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie")),
                ("g++", "overloads.cpp", "overloads-cpp-gcc-nodebug", ("-O0", "-fPIE", "-pie")),
                ("clang++", "strings.cpp", "strings-cpp-clang-o0", ("-O0", "-g3", "-gdwarf-5", "-fstandalone-debug", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("g++", "types.cpp", "types-cpp-gcc-dwarf4", ("-O0", "-g3", "-gdwarf-4", "-fdebug-types-section", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("g++", "types.cpp", "types-cpp-gcc-dwarf5", ("-O0", "-g3", "-gdwarf-5", "-fdebug-types-section", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("g++", "templates.cpp", "templates-cpp-gcc-o0", D5_O0_FP),
                ("clang++", "templates.cpp", "templates-cpp-clang-o0", D5_O0_FP),
                ("g++", "templates.cpp", "templates-cpp-gcc-dwarf4", ("-O0", "-g3", "-gdwarf-4", "-fdebug-types-section", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("clang++-libc++", "templates.cpp", "templates-cpp-libcxx-o0", D5_O0_FP),
                ("g++", "containers.cpp", "containers-cpp-gcc-oldabi", ("-O0", "-std=c++23", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-D_GLIBCXX_USE_CXX11_ABI=0")),
                ("g++", "containers.cpp", "containers-cpp-gcc-debug", ("-O0", "-std=c++23", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-D_GLIBCXX_DEBUG")),
                ("g++", "containers.cpp", "containers-cpp-gcc-static", ("-O0", "-std=c++23", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-static-libstdc++")),
                ("clang++", "containers.cpp", "containers-cpp-clang-simple", ("-O0", "-std=c++23", "-g3", "-gdwarf-5", "-gsimple-template-names", "-fPIE", "-pie")),
                ("clang++-libc++", "containers.cpp", "containers-cpp-libcxx-standalone", ("-O0", "-std=c++23", "-g3", "-gdwarf-5", "-fstandalone-debug", "-fPIE", "-pie")),
                ("g++", "profile-stacks.cpp", "profile-stacks-cpp-gcc-o2-nofp", ("-O2", "-g3", "-fomit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("clang++", "profile-stacks.cpp", "profile-stacks-cpp-clang-o0", ("-O0", "-g3", "-fno-omit-frame-pointer", "-fPIE", "-pie", "-pthread")),
                ("clang++", "profile-names.cpp", "profile-names-cpp-clang-g1", ("-O2", "-g1", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
            ]:
                wave_a.append(task(build_cpp, comp, CPP_DIR / src, OUT / name, *fl))
            wave_a.extend([
                task(build_cpp_dir, "g++", CPP_DIR / "expressions", OUT / "expressions-cpp-gcc-o0", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_cpp_dir, "clang++", CPP_DIR / "expressions", OUT / "expressions-cpp-clang-o2", "-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_cpp_dir, "g++", CPP_DIR / "keys", OUT / "keys-cpp-gcc-o0", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_cpp_dir, "clang++", CPP_DIR / "keys", OUT / "keys-cpp-clang-o2", "-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_cpp_dir, "clang++-libc++", CPP_DIR / "keys", OUT / "keys-cpp-libcxx-o0", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie"),
                task(build_cpp_dir, "g++", CPP_DIR / "tree", OUT / "tree", *O0_PIE),
            ])

            # Rust standalone fixtures
            for base in ("variables", "records", "enums", "globals", "expressions", "generics", "stepping-boundaries", "watch"):
                wave_a.append(task(build_rust, RUST_DIR / f"{base}.rs", OUT / f"{base}-rust-o0", *R_O0))
                wave_a.append(task(build_rust, RUST_DIR / f"{base}.rs", OUT / f"{base}-rust-o2", *R_O2))
            for src, name, fl in [
                ("syscalls.rs", "syscalls-rust-o0", R_O0),
                ("syscalls.rs", "syscalls-rust-release", ("-C", "opt-level=3", "-C", "debuginfo=0", "-C", "strip=debuginfo")),
                ("strings.rs", "strings-rust-o0", R_O0), ("floats.rs", "floats-rust", R_O0),
                ("profile-stacks.rs", "profile-stacks-rust-o0", R_O0), ("profile-stacks.rs", "profile-stacks-rust-o2-nofp", R_O2),
                ("crash.rs", "crash-rust-o0", R_O0), ("crash.rs", "crash-rust-nodebug", ("-C", "opt-level=0", "-C", "debuginfo=0", "-C", "strip=debuginfo")),
            ]:
                wave_a.append(task(build_rust, RUST_DIR / src, OUT / name, *fl))
            for base in ("containers", "returns", "keys"):
                for lvl in ("0", "2"):
                    wave_a.append(task(build_rust_plain, RUST_DIR / f"{base}.rs", OUT / f"{base}-rust-o{lvl}", "-C", f"opt-level={lvl}"))
            wave_a.append(task(build_rust_plain, RUST_DIR / "profile/main.rs", OUT / "profile", "-C", "opt-level=0", "--crate-name", "profile"))

            # Go fixtures
            for pkg in ("expressions", "records", "globals", "enums", "generics", "containers", "names", "stdlib", "values"):
                wave_a.append(task(build_go, GO_DIR / pkg, OUT / f"{pkg}-go-o0", *GO_O0))
                wave_a.append(task(build_go, GO_DIR / pkg, OUT / f"{pkg}-go-o2", *GO_PIE))
            for pkg in ("workers", "stacks", "profile", "siblings", "watched", "torture", "steps", "defers", "failing", "ranges", "panic"):
                wave_a.append(task(build_go, GO_DIR / pkg, OUT / f"{pkg}-go-o0", *GO_O0))
                wave_a.append(task(build_go, GO_DIR / pkg, OUT / f"{pkg}-go-o2"))
            for pkg, name, fl in [
                ("variables", "variables-go-o0", GO_O0), ("exec", "exec-go-o0", GO_O0), ("strings", "strings-go-o0", GO_O0),
                ("charts", "charts", GO_O0), ("watch", "watch-go-o0", GO_O0), ("frames", "frames-go-o2", GO_PIE),
                ("preempt", "preempt-go", GO_PIE), ("corrupt", "corrupt-go", ()), ("scale", "scale-go", ()),
                ("spin", "spin-go-o0", ("-gcflags=all=-N -l",)), ("spin", "spin-go-o2", ()), ("spin", "spin-go-stripped", ("-ldflags=-s -w",)),
                ("waits", "profile-go-waits", ()), ("overhead", "overhead-go", ()),
                ("server", "server-go-o0", GO_O0), ("server", "server-go-trimpath", ("-trimpath",)), ("served", "served-go", GO_PIE),
                ("growing", "growing-go", GO_O0), ("crash", "crash-go-o0", GO_O0), ("crash", "crash-go-nodwarf", (*GO_O0, "-ldflags=-w")),
                ("callers", "callers-go", ()), ("callers", "callers-go-stripped", ("-buildmode=pie", "-ldflags=-s -w")),
            ]:
                wave_a.append(task(build_go, GO_DIR / pkg, OUT / name, *fl))
            wave_a.extend([
                task(build_go_cmd, "cmd/gofmt", OUT / "gofmt-go-o0", *GO_O0),
                task(build_go_cmd, "cmd/gofmt", OUT / "gofmt-go-o2"),
                task(build_go, GO_DIR / "cgo", OUT / "cgo-go-gcc", *GO_O0, cgo=1, cc="gcc", cflags="-g -O0"),
                task(build_go, GO_DIR / "cgo", OUT / "cgo-go-clang", cgo=1, cc="clang", cflags="-g -O2"),
                task(build_go, GO_DIR / "cgo", OUT / "cgo-go-omitfp", cgo=1, cc="gcc", cflags="-g -O2 -fomit-frame-pointer"),
                task(build_go, GO_DIR / "cgo", OUT / "cgo-go-pie", *GO_PIE, cgo=1, cc="gcc", cflags="-g -O2 -fomit-frame-pointer"),
                task(build_go, GO_DIR / "callers", OUT / "callers-go-external-stripped", "-ldflags=-linkmode=external -s -w", cgo=1),
            ])

            # Zig fixtures
            for base in ("returns", "containers", "keys"):
                wave_a.append(task(build_zig, ZIG_DIR / f"{base}.zig", OUT / f"{base}-zig-o0", *Z_DBG))
                wave_a.append(task(build_zig, ZIG_DIR / f"{base}.zig", OUT / f"{base}-zig-o2", *Z_SAFE))
            for base in ("expressions", "variables", "records", "enums", "globals", "stepping-boundaries", "watch"):
                wave_a.append(task(build_zig, ZIG_DIR / f"{base}.zig", OUT / f"{base}-zig-o0", *Z_DBG))
                wave_a.append(task(build_zig, ZIG_DIR / f"{base}.zig", OUT / f"{base}-zig-o2", *Z_FAST))
            wave_a.extend([
                task(build_zig, ZIG_DIR / "generics.zig", OUT / "generics-zig-o0", *Z_DBG),
                task(build_zig_self, ZIG_DIR / "generics.zig", OUT / "generics-zig-self-hosted", "-O", "Debug"),
                task(build_zig, ZIG_DIR / "floats.zig", OUT / "floats-zig", "-O", "Debug"),
                task(build_zig, ZIG_DIR / "globals.zig", OUT / "globals-zig-nopie", "-O", "Debug", "-fno-PIE", "-fno-omit-frame-pointer"),
                task(build_zig, ZIG_DIR / "variables-threads.zig", OUT / "variables-threads-zig", *Z_DBG),
                task(build_zig, ZIG_DIR / "samples.zig", OUT / "samples", *Z_DBG),
                task(build_zig, ZIG_DIR / "crash.zig", OUT / "crash-zig-o0", *Z_DBG),
                task(build_zig_self, ZIG_DIR / "returns.zig", OUT / "returns-zig-self-hosted", "-O", "Debug"),
                task(build_zig_self, ZIG_DIR / "containers.zig", OUT / "containers-zig-self-hosted", "-O", "Debug"),
            ])

            # Exotic DWARF gallery fixtures (13 binaries: MICROSCOPE_GALLERY_FIXTURES or compiled)
            for lang, src, name, fl in [
                ("odin", "odin/values.odin", "values-odin-o0", ("-o:none",)), ("odin", "odin/values.odin", "values-odin-o2", ("-o:speed",)),
                ("odin", "odin/containers.odin", "containers-odin-o0", ("-o:none",)), ("odin", "odin/containers.odin", "containers-odin-o2", ("-o:speed",)),
                ("fortran", "fortran/values.f90", "values-fortran-o0", ("-O0",)), ("fortran", "fortran/values.f90", "values-fortran-o2", ("-O2",)),
                ("d", "d/values.d", "values-d-o0", ("-O0",)),
                ("d", "d/containers.d", "containers-d-o0", ("-O0",)), ("d", "d/containers.d", "containers-d-o2", ("-O2",)),
                ("nim", "nim/values.nim", "values-nim-gcc-o0", ("--cc:gcc", "--opt:none")), ("nim", "nim/values.nim", "values-nim-clang-o2", ("--cc:clang", "--opt:speed")),
                ("ada", "ada/values.adb", "values-ada-o0", ("-O0",)), ("ada", "ada/values.adb", "values-ada-o2", ("-O2",)),
            ]:
                wave_a.append(task(build_gallery_fixture, lang, FIXTURES / src, OUT / name, *fl))

            # Python C extensions & Node addons (Wave 6B matrix)
            for interp in ("3.12", "3.14", "3.14t", "3.15"):
                inc, d = f"-I{cpython_dir / interp / 'include'}", OUT / f"python-extension-{interp}"
                wave_a.append(task(build_program, "gcc", FIXTURES / "python/extension.c", d / "microscope_extension.so", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O0", "-g", inc))
                wave_a.append(task(build_program, "gcc", FIXTURES / "python/extension.c", d / "microscope_bare.so", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O0", "-g0", "-s", "-DMODULE=microscope_bare", inc))

            n26 = f"-I{node_dir / '26/include'}"
            wave_a.extend([
                task(build_program, "gcc", FIXTURES / "node/addon.c", OUT / "node-addon.node", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O0", "-g", n26),
                task(build_program, "gcc", FIXTURES / "node/frameless.c", OUT / "node-frameless.node", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O2", "-g", "-fomit-frame-pointer", "-mno-red-zone", n26),
                task(build_program, "gcc", Path("sdk/node/microscope.c"), OUT / "node-microscope.node", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O2", "-g", n26, "-ldl", "-pthread"),
                task(build_program, "gcc", FIXTURES / "node/inspector-lifetime.c", OUT / "node-inspector-lifetime.node", "-std=c17", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O0", "-g", "-pthread", n26),
            ])
            for entry, v8_ver in (("26", "14.6"), ("24", "13.6"), ("nixpkgs-24", "13.6"), ("debian-24", "13.6"), ("22", "12.4")):
                wave_a.append(task(build_program, "g++", FIXTURES / "node/fast.cc", OUT / f"node-fast-{entry}.node", "-std=c++20", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC", "-O1", "-g", "-isystem", str(node_dir / entry / "include"), "-idirafter", str(v8_torque / v8_ver / "v8/include")))

            run_parallel(pool, wave_a)

            # Wave B: derivations from Wave A & executables linking Wave A artifacts.
            wave_b: list[tuple] = [
                task(derive_stripped_library, OUT / "libelf-symbols-stripped.so.full", OUT / "libelf-symbols-stripped.so", False),
                task(derive_stripped_library, OUT / "libelf-symbols-minidebug.so.full", OUT / "libelf-symbols-minidebug.so", True),
                task(derive_split_debug, OUT / "split/basic-debuglink.full", OUT / "split/basic-debuglink", "debuglink"),
                task(derive_split_debug, OUT / "split/basic-build-id.full", OUT / "split/basic-build-id", "build-id", OUT / "split/debug-root"),
                task(derive_split_debug, OUT / "split/libmodule-frames.so.full", OUT / "split/libmodule-frames.so", "debuglink"),
                task(run_cached_build, [C_DIR / "embedded-views", Path("sdk/c"), OUT / "libembedded-views.so"], OUT / "embedded-views", gcc_meta, ["gcc", "-std=c17", "-Wall", "-Wextra", "-Werror", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-Isdk/c", str(C_DIR / "embedded-views/main.c"), "-o", str(OUT / "embedded-views"), f"-L{OUT}", "-lembedded-views", *RPATH]),
                task(run_cached_build, [C_DIR / "tutorial", Path("sdk/c"), OUT / "tutorial-tree.wasm"], OUT / "tutorial", gcc_meta, ["gcc", "-std=c17", "-Wall", "-Wextra", "-Werror", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", "-Isdk/c", f"-Wa,-I{OUT}", str(C_DIR / "tutorial/tutorial.c"), "-o", str(OUT / "tutorial")]),
                task(build_c, "gcc", C_DIR / "moved-code/main.c", OUT / "moved-code", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", f"-L{OUT}", "-lmoved-code", *RPATH),
                task(build_c, "gcc", C_DIR / "tls-accessors/main.c", OUT / "tls-accessors", "-O2", "-g3", "-gdwarf-5", "-fPIE", "-pie", f"-L{OUT}", "-ltls-accessors", *RPATH),
                task(build_c, "gcc", C_DIR / "module-frames/main.c", OUT / "module-frames-gcc-o0", *D5_O0_FP, f"-L{OUT}", "-lmodule-frames", *RPATH),
                task(build_c, "clang", C_DIR / "module-frames/main.c", OUT / "module-frames-clang-o2", *D5_O2_NOFP, f"-L{OUT}", "-lmodule-frames", *RPATH),
                task(build_c, "gcc", C_DIR / "module-frames/main.c", OUT / "module-frames-gcc-nopie", "-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie", f"-L{OUT}", "-lmodule-frames", *RPATH),
                task(build_tls_modules, "gcc", OUT / "tls-modules-gcc", "-O0", "-fPIE", "-pie", '-DPLUGIN="libtls-plugin.so"', str(C_DIR / "tls-modules/main.c"), f"-L{OUT}", *RPATH, "-ltls-modules"),
                task(build_tls_modules, "musl-gcc", OUT / "tls-modules-musl-gcc-o0", "-O0", "-fPIE", "-pie", '-DPLUGIN="libtls-plugin-musl.so"', str(C_DIR / "tls-modules/main.c"), f"-L{OUT}", *RPATH, "-ltls-modules-musl"),
                task(build_c, "gcc", C_DIR / "locations/main.c", OUT / "locations-gcc-o2", *D5_O2_NOFP, f"-L{OUT}", "-llocations", *RPATH),
                task(build_c, "gcc", C_DIR / "locations/main.c", OUT / "locations-gcc-o2-nopie", "-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie", f"-L{OUT}", "-llocations", *RPATH),
                task(build_c, "clang", C_DIR / "locations/main.c", OUT / "locations-clang-o2", *D5_O2_NOFP, f"-L{OUT}", "-llocations", *RPATH),
                task(build_c, "gcc", C_DIR / "data-library/main.c", OUT / "data-library", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", f"-L{OUT}", "-ldata", *RPATH),
                task(build_c, "gcc", C_DIR / "crash/main.c", OUT / "crash-gcc-o0", *D5_O0_FP_PT, "-Wl,--build-id", f"-L{OUT}", "-lcrash", *RPATH),
                task(build_c, "gcc", C_DIR / "crash/main.c", OUT / "crash-gcc-o0-rebuilt", *D5_O0_FP_PT, "-Wl,--build-id", "-DCRASH_REBUILT", f"-L{OUT}", "-lcrash", *RPATH),
                task(build_c, "clang", C_DIR / "crash/main.c", OUT / "crash-clang-o2", *D5_O2_NOFP_PT, f"-L{OUT}", "-lcrash", *RPATH),
                task(build_c, "gcc", C_DIR / "crash/main.c", OUT / "crash-gcc-o2-nopie", "-O2", "-g3", "-gdwarf-5", "-fomit-frame-pointer", "-no-pie", "-pthread", f"-L{OUT}", "-lcrash", *RPATH),
                task(build_c, "gcc", C_DIR / "go-host/main.c", OUT / "go-host", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", f"-L{OUT}", "-lgo-hosted", *RPATH),
                task(run_cached_build, [RUST_DIR / "embedded-views", OUT / "embedded-views-rust-tree.wasm", OUT / "libmicroscope_views.rlib"], OUT / "embedded-views-rust", rust_sdk_meta, ["rustc", "--edition=2024", "-D", "warnings", "-C", "debuginfo=2", "-C", "codegen-units=1", "-C", "opt-level=0", "--crate-name", "embedded_views", "--extern", f"microscope_views={OUT / 'libmicroscope_views.rlib'}", str(RUST_DIR / "embedded-views/main.rs"), "-o", str(OUT / "embedded-views-rust")], extra_env={"MICROSCOPE_TREE_KERNEL": str(OUT / "embedded-views-rust-tree.wasm")}),
                task(run_cached_build, [RUST_DIR / "probes", OUT / "libmicroscope_probes.rlib"], OUT / "probes", rust_sdk_meta, ["rustc", "--edition=2024", "-D", "warnings", "-C", "debuginfo=2", "-C", "opt-level=2", "--crate-name", "probes", "--extern", f"microscope_probes={OUT / 'libmicroscope_probes.rlib'}", str(RUST_DIR / "probes/main.rs"), "-o", str(OUT / "probes")]),
                task(run_cached_build, [RUST_DIR / "chess", OUT / "chess-board.wasm", OUT / "libmicroscope_views.rlib"], OUT / "chess", rust_sdk_meta, ["rustc", "--edition=2024", "-D", "warnings", "-C", "debuginfo=2", "-C", "codegen-units=1", "-C", "opt-level=0", "--crate-name", "chess", "--extern", f"microscope_views={OUT / 'libmicroscope_views.rlib'}", str(RUST_DIR / "chess/main.rs"), "-o", str(OUT / "chess")], extra_env={"MICROSCOPE_CHESS_VISUALIZER": str(OUT / "chess-board.wasm")}),
            ]
            for ver in ("2.27", "2.31", "2.35"):
                wave_b.append(task(build_ubuntu_tls, "program", ver, OUT / f"tls-modules-glibc{ver}", [f'-DPLUGIN="libtls-plugin-glibc{ver}.so"', str(C_DIR / "tls-modules/main.c")], [f"-L{OUT}", f"-ltls-modules-glibc{ver}"]))
            for ver in ("2.31", "2.35"):
                wave_b.append(task(build_ubuntu_tls, "program", ver, OUT / f"tls-modules-single-thread-glibc{ver}", [str(C_DIR / "tls-modules/single-thread.c")], [f"-L{OUT}", f"-ltls-modules-glibc{ver}"]))
            for comp, d, fl in shapes_v:
                meta = f"compiler={read_tool_version(comp)}\ntarget=x86_64-linux\nbackend={comp}"
                wave_b.append(task(run_cached_build, [CPP_DIR / "shapes", d / "plain/libshapes.so"], d / "plain/shapes", meta, [comp, "-std=c++20", "-Wall", "-Wextra", "-Werror", "-g", *fl, "-Wl,--build-id", str(CPP_DIR / "shapes/main.cpp"), str(CPP_DIR / "shapes/geometry.cpp"), str(d / "plain/libshapes.so"), *RPATH, "-o", str(d / "plain/shapes")]))
            for comp, d, fl in step_v:
                meta = f"compiler={read_tool_version(comp)}\ntarget=x86_64-linux\nbackend={comp}"
                wave_b.append(task(run_cached_build, [CPP_DIR / "stepping", d / "libstepping.so"], d / "stepping", meta, [comp, "-std=c++20", "-Wall", "-Wextra", "-Werror", "-g", *fl, "-fPIE", "-pie", "-Wl,-z,lazy", str(CPP_DIR / "stepping/main.cpp"), str(d / "libstepping.so"), *RPATH, "-o", str(d / "stepping")]))

            run_parallel(pool, wave_b)

            # Wave C: Wave-B dependent builds, dwz, altlink, foreign libc, and binary validations.
            sym_variants = [
                ("gcc-o0", "gcc", "gcc", ("-O0", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("clang-o2", "clang", "clang", ("-O2", "-fomit-frame-pointer", "-fPIE", "-pie")),
                ("gcc-nopie", "gcc", "gcc", ("-O2", "-fomit-frame-pointer", "-no-pie")),
                ("stripped", "stripped", "gcc", ("-O0", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
                ("minidebug", "minidebug", "gcc", ("-O0", "-fno-omit-frame-pointer", "-fPIE", "-pie")),
            ]
            toolchain_libc = next(Path(p[2]) for l in run_cmd(["ldd", str(OUT / "crash-gcc-o0")], capture=True).stdout.splitlines() if len(p := l.split()) >= 3 and p[0] == "libc.so.6")
            wave_c: list[tuple] = [
                task(derive_altlink, OUT / "split/basic-build-id", OUT / "split/debug-root", OUT / "split/altlink-root"),
                task(derive_foreign_libc, toolchain_libc, OUT / "libc-foreign.so.6"),
                task(build_c, "gcc", C_DIR / "module-frames/main.c", OUT / "split/module-frames", "-O0", "-g3", "-gdwarf-5", "-fPIE", "-pie", f"-L{OUT / 'split'}", "-lmodule-frames", *RPATH),
                task(require_no_code, OUT / "libdata.so"),
                *(task(require_symbols_layout, OUT / f"libelf-symbols-{k}.so", t) for k, t in (("gcc", "full"), ("clang", "full"), ("stripped", "dynamic"), ("minidebug", "embedded"))),
                *(task(require_musl, OUT / n) for n in ("attach-threads-musl", "threads-musl", "threads-musl-static", "tls-modules-musl-gcc-o0", "tls-modules-musl-gcc-static", "tls-modules-musl-clang-static-pie", "tls-modules-musl-clang-static-pie-64k")),
                *(task(require_static_glibc, OUT / n, t) for n, t in (("tls-modules-gcc-static", True), ("tls-modules-clang-static-pie", True), ("tls-modules-single-thread-gcc-static-pie", False), ("tls-modules-single-thread-clang-static", False))),
                *(task(require_ubuntu_glibc, OUT / n, v, p) for n, v, p in (("tls-modules-glibc2.27", "2.27", True), ("tls-modules-glibc2.31", "2.31", True), ("tls-modules-glibc2.35", "2.35", False), ("tls-modules-single-thread-glibc2.31", "2.31", False), ("tls-modules-single-thread-glibc2.35", "2.35", False))),
                *(task(require_dwarf_operation, OUT / n, pat) for n, pat in (
                    ("variables-gcc-o2", r"DW_OP_implicit_pointer"), ("variables-gcc-o2", r"DW_OP_implicit_pointer:.* 4"),
                    ("pieces-gcc-o2", r"DW_OP_implicit_value.*DW_OP_piece"), ("pieces-gcc-o2", r"DW_OP_piece: 8; DW_OP_piece: 8"),
                    ("pieces-clang-o2", r"DW_OP_reg14 \(r14\); DW_OP_piece"), ("variables-static-clang-o2", r"DW_OP_addrx"),
                    ("variables-static-gcc-nopie", r"DW_OP_addr:"), ("types-cpp-gcc-dwarf4", r"DW_AT_type.*signature:"),
                    ("types-cpp-gcc-dwarf5", r"DW_AT_type.*signature:"), ("templates-cpp-gcc-dwarf4", r"DW_AT_type.*signature:"),
                    ("templates-cpp-libcxx-o0", r"DW_AT_name.*: __1$"), ("variables-go-o0", r"DW_AT_language.*Go"),
                    ("variables-go-o0", r"main\.inspectScalars"), ("enums-go-o0", r"DW_TAG_constant"),
                    ("variables-zig-o0", rf"DW_AT_producer.*zig {re.escape(zig_ver)}"), ("variables-zig-o0", r"variables\.inspectScalars"),
                    ("stepping-boundaries-zig-o0", r"DW_TAG_inlined_subroutine"), ("locations-gcc-o2", r"DW_OP_piece"),
                    ("locations-gcc-o2", r"DW_OP_entry_value"), ("locations-gcc-o2", r"DW_OP_GNU_parameter_ref"),
                    ("locations-gcc-o2", r"DW_OP_implicit_pointer"), ("locations-clang-o2", r"DW_OP_piece"),
                    ("locations-clang-o2", r"DW_AT_call_tail_call"), ("crash-clang-o2", r"DW_OP_reg17 \(xmm0\)"),
                )),
                *(task(require_tail_jump, OUT / n, a, b) for n, a, b in (
                    *((f"tail-calls-{c}-o2", a, b) for c in ("gcc", "clang") for a, b in (("outer_tail", "add_one"), ("outer_chain", "chain_helper"), ("descend_tail", "mutual_tail"))),
                    *((f"tail-frames-{v}", a, b) for v in ("gcc-o2", "gcc-o2-dwarf4", "clang-o2") for a, b in (("top", "middle"), ("middle", "leaf"), ("either", "leaf"))),
                    ("watch-locals-gcc-o0", "tail_caller", "tail_callee"), ("watch-locals-clang-o0", "tail_caller", "tail_callee"),
                )),
                *(task(require_instruction, OUT / f"watch-{v}", f, p) for v in ("gcc-o0", "clang-o2", "gcc-o2-nopie") for f, p in (("repeated_store", r"rep stos"), ("paired_store", r"movdqu"), ("failed_exchange", r"lock cmpxchg"))),
                *(task(derive_dwz, OUT / f"dwz/{v}", lay) for v in ("gcc-o0", "gcc-o2", "clang-o2") for lay in ("whole", "dwarf5")),
                task(derive_dwz, OUT / "dwz/gcc-o2", "split"),
                *(task(build_c, comp, C_DIR / "elf-symbols/main.c", OUT / f"elf-symbols-{name}", "-g3", "-gdwarf-5", *fl, f"-L{OUT}", f"-lelf-symbols-{lib}", *RPATH) for name, lib, comp, fl in sym_variants),
            ]
            run_parallel(pool, wave_c)

            # Wave D: non-Tokio core dumps + binary oracles.
            fifo = OUT / "node-tasks.fifo"
            if not (fifo.exists() and stat.S_ISFIFO(fifo.stat().st_mode)):
                fifo.unlink(missing_ok=True)
                os.mkfifo(fifo)
            STATE.track(fifo)

            crash0, crash0_in = OUT / "crash-gcc-o0", [OUT / "crash-gcc-o0", OUT / "libcrash.so"]
            vdso_v = ("gcc-o0", "gcc-o2", "clang-o2-nopie")
            wave_d: list[tuple] = [
                *(task(require_needed_lib, OUT / f"elf-symbols-{n}", f"libelf-symbols-{lib}.so") for n, lib, _, _ in sym_variants),
                *(task(generate_symbol_oracle, OUT / f"elf-symbols-{n}") for n, _, _, _ in sym_variants),
                *(task(generate_core, OUT / f"elf-symbols-{n}.core", 4, CORE_DEFAULT, [OUT / f"elf-symbols-{n}", OUT / f"libelf-symbols-{lib}.so"], [str(OUT / f"elf-symbols-{n}")]) for n, lib, _, _ in sym_variants),
                *(task(generate_symbol_oracle, OUT / f"libelf-symbols-{l}.so") for l in ("gcc", "clang", "stripped", "minidebug")),
                task(generate_symbol_oracle, OUT / "libelf-symbols-minidebug.so.embedded", "libelf-symbols-minidebug.so.embedded", False),
                task(generate_symbol_oracle, OUT / "libelf-symbols-stripped.so.full"),
                *(task(generate_symbol_oracle, Path(m.group(1))) for l in run_cmd(["ldd", str(OUT / "elf-symbols-gcc-o0")], capture=True).stdout.splitlines() if (m := re.search(r"(?:=>\s+|^\s+)(/\S+)", l)) and re.search(r"/(?:libc\.so|ld-linux)", m.group(1))),
                *(task(generate_core, OUT / f"crash-{v}-{k}.core", sig, CORE_DEFAULT, [OUT / f"crash-{v}", OUT / "libcrash.so"], [str(OUT / f"crash-{v}"), k]) for v in ("gcc-o0", "clang-o2", "gcc-o2-nopie") for k, sig in (("segv", 11), ("abort", 6))),
                *(task(generate_core, OUT / f"python-{f}-{i}.core", 6, CORE_DEFAULT, [FIXTURES / f"python/{f}.py", FIXTURES / "python/truth.py", cpython_dir / i / "python"], [str(cpython_dir / i / "python"), "-I", "-B", str(FIXTURES / f"python/{f}.py"), "--abort"]) for i in ("3.13", "3.14t", "3.15", "debian-3.13") for f in ("stacks", "locals")),
                *(task(generate_core, OUT / f"node-{f}-{e}.core", 6, CORE_DEFAULT, [FIXTURES / f"node/{f}.js", FIXTURES / "node/truth.js", node_dir / e / "node"], ["env", "-i", str(node_dir / e / "node"), *(["--allow-natives-syntax"] if f == "tiers" else []), str(FIXTURES / f"node/{f}.js"), "--abort"]) for e in ("26", "24", "22") for f in ("stacks", "tiers", "awaits")),
                *(task(generate_core, OUT / f"node-tasks-{e}.core", 6, CORE_DEFAULT, [FIXTURES / "node/tasks.js", FIXTURES / "node/truth.js", node_dir / e / "node"], ["env", "-i", str(node_dir / e / "node"), str(FIXTURES / "node/tasks.js"), str(fifo), "--abort"]) for e in ("26", "24", "22")),
                task(generate_core, OUT / "code-copy.core", 6, CORE_DEFAULT, [OUT / "code-copy"], [str(OUT / "code-copy"), "abort"]),
                task(generate_core, OUT / "code-copy-file.core", 6, CORE_DEFAULT, [OUT / "code-copy"], [str(OUT / "code-copy"), "abort", "file"]),
                task(generate_core, OUT / "crash-gcc-o0-headerless.core", 11, CORE_HEADERLESS, crash0_in, [str(crash0), "segv"]),
                task(generate_core, OUT / "crash-gcc-o0-headers-only.core", 11, CORE_HEADERS_ONLY, crash0_in, [str(crash0), "segv"]),
                task(generate_core, OUT / "crash-gcc-o0-memoryless.core", 11, CORE_MEMORYLESS, crash0_in, [str(crash0), "segv"]),
                task(generate_core_without, "library", "libcrash.so"),
                task(generate_core_without, "executable", "crash-gcc-o0"),
                task(generate_foreign_core),
                task(generate_core, OUT / "tls-modules-musl-gcc-o0.core", 6, CORE_DEFAULT, [OUT / "tls-modules-musl-gcc-o0", OUT / "libtls-modules-musl.so", OUT / "libtls-plugin-musl.so"], [str(OUT / "tls-modules-musl-gcc-o0"), "abort"]),
                *(task(generate_core, OUT / f"panic-go-{v}.core", 6, CORE_DEFAULT, [OUT / f"panic-go-{v}"], ["env", "GOTRACEBACK=crash", str(OUT / f"panic-go-{v}")]) for v in ("o0", "o2")),
                *(task(generate_core, OUT / f"crash-{l}-o0.core", 11, CORE_DEFAULT, [OUT / f"crash-{l}-o0"], [str(OUT / f"crash-{l}-o0")]) for l in ("rust", "go", "zig")),
                *(task(generate_core, OUT / f"frames-{v}.core", 11, CORE_DEFAULT, [OUT / f"frames-{v}"], [str(OUT / f"frames-{v}"), "crash"]) for v in ("gcc-o0", "gcc-o2", "gcc-o2-nopie", "clang-o0", "clang-o2")),
                *(task(generate_core, OUT / f"tls-modules-{v}.core", 6, CORE_DEFAULT, [OUT / f"tls-modules-{v}"], [str(OUT / f"tls-modules-{v}"), "abort"]) for v in ("musl-clang-static-pie", "gcc-static", "single-thread-clang-static")),
                *(task(generate_core, OUT / f"tls-modules-glibc{v}.core", 6, CORE_DEFAULT, [OUT / f"tls-modules-glibc{v}", OUT / f"libtls-modules-glibc{v}.so", OUT / f"libtls-plugin-glibc{v}.so"], [str(OUT / f"tls-modules-glibc{v}"), "abort"]) for v in ("2.27", "2.31", "2.35")),
                *(task(generate_core, OUT / f"locations-{v}.core", 6, CORE_DEFAULT, [OUT / f"locations-{v}", OUT / "liblocations.so"], [str(OUT / f"locations-{v}"), "abort"]) for v in ("gcc-o2", "gcc-o2-nopie", "clang-o2")),
                *(task(generate_core, OUT / f"vdso-{v}-{m}.core", 11, CORE_DEFAULT, [OUT / f"vdso-{v}"], [str(OUT / f"vdso-{v}"), m]) for v in vdso_v for m in ("clock", "time")),
                *(task(generate_function_type_oracle, OUT / f"function-types-{c}-o0") for c in ("gcc", "clang")),
                *(task(generate_gosym_oracle, OUT / n) for n in ("callers-go", "callers-go-stripped")),
                *(task(generate_disassembly_oracle, OUT / n) for n in ("crash-gcc-o0", "crash-gcc-o2-nopie", "crash-clang-o2", "crash-rust-o0", "crash-zig-o0", "libcrash.so", "libelf-symbols-gcc.so", "libelf-symbols-stripped.so")),
            ]
            run_parallel(pool, wave_d)

            # Wave E: core-dependent gdb backtrace & frame-variables oracles.
            wave_e: list[tuple] = [
                *(task(generate_frame_oracle, OUT / f"frames-{v}", OUT / f"frames-{v}.core") for v in ("gcc-o0", "gcc-o2", "gcc-o2-nopie", "clang-o0", "clang-o2")),
                *(task(generate_frame_oracle, OUT / f"locations-{v}", OUT / f"locations-{v}.core") for v in ("gcc-o2", "gcc-o2-nopie", "clang-o2")),
                *(task(generate_frame_oracle, OUT / f"crash-{v}", OUT / f"crash-{v}-{k}.core") for v in ("gcc-o0", "clang-o2", "gcc-o2-nopie") for k in ("segv", "abort")),
                *(task(generate_frame_oracle, OUT / f"crash-{l}-o0", OUT / f"crash-{l}-o0.core") for l in ("rust", "go", "zig")),
                *(task(generate_backtrace_oracle, OUT / f"vdso-{v}", OUT / f"vdso-{v}-{m}.core") for v in vdso_v for m in ("clock", "time")),
                *(task(generate_frame_oracle, OUT / f"vdso-{v}", OUT / f"vdso-{v}-{m}.core") for v in vdso_v for m in ("clock", "time")),
                *(task(generate_backtrace_oracle, OUT / f"elf-symbols-{n}", OUT / f"elf-symbols-{n}.core") for n, _, _, _ in sym_variants),
            ]
            run_parallel(pool, wave_e)
            tokio_fut.result()
        finally:
            tokio_runner.shutdown(wait=True)


def main() -> int:
    OUT.mkdir(parents=True, exist_ok=True)
    STAMPS.mkdir(parents=True, exist_ok=True)
    if sys.argv[1:]:
        if sys.argv[1:] == ["visualizers"]:
            build_visualizer_fixtures()
            return 0
        if sys.argv[1:] == ["macho"]:
            from build_macho_fixtures import build_macho_fixtures
            build_macho_fixtures()
            return 0
        if sys.argv[1:] != ["tokio"]:
            print(f"usage: {sys.argv[0]} [tokio|macho|visualizers]", file=sys.stderr)
            return 2
        with concurrent.futures.ThreadPoolExecutor(max_workers=MAX_JOBS) as pool:
            run_parallel(pool, [
                task(build_c, "gcc", Path("scripts/stack-guard-mappings.c"), STACK_GUARD, "-O2"),
                task(build_go, Path("scripts/coroutine-oracle"), COROUTINE_ORACLE),
            ])
            build_tokio_fixtures(pool)
        return 0

    if platform.system() == "Darwin":
        build_visualizer_fixtures()
        from build_macho_fixtures import build_macho_fixtures
        build_macho_fixtures()
        return 0

    sig = suite_signature()
    if suite_is_current(sig):
        log("cached", OUT)
        from build_macho_fixtures import build_macho_fixtures
        build_macho_fixtures()
        return 0
    build_all()
    gc_stale_outputs()
    write_atomic(SUITE_OUTPUTS, "".join(f"{p}\n" for p in sorted(STATE.declared)))
    write_atomic(SUITE_STAMP, sig)
    from build_macho_fixtures import build_macho_fixtures
    build_macho_fixtures()
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except BuildError as exc:
        print(f"error: {exc}", file=sys.stderr)
        sys.exit(1)
