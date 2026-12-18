#!/usr/bin/env python3
"""Mach-O arm64 fixture and LLVM oracle builder (cross-platform + native macOS)."""

from __future__ import annotations

import hashlib
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path.cwd()
SRC = ROOT / "tests/fixtures/macho"
OUT = ROOT / "build/test-programs/macho"
STAMP = OUT / ".macho.stamp"


def run(cmd: list[str], *, env: dict[str, str] | None = None, capture: bool = False) -> subprocess.CompletedProcess[str]:
    merged = os.environ.copy()
    merged["NIX_HARDENING_ENABLE"] = ""
    if env:
        merged.update(env)
    res = subprocess.run(
        cmd,
        env=merged,
        text=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
    )
    if res.returncode != 0:
        detail = ""
        if capture:
            detail = f"\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        raise RuntimeError(f"command failed ({res.returncode}): {' '.join(cmd)}{detail}")
    return res


def inputs_hash() -> str:
    h = hashlib.sha256()
    h.update(platform.system().encode())
    h.update(platform.machine().encode())
    h.update(Path(__file__).read_bytes())
    for p in sorted(SRC.rglob("*")):
        if p.is_file():
            h.update(str(p.relative_to(SRC)).encode())
            h.update(p.read_bytes())
    return h.hexdigest()


def write_oracles(binary: Path, *, dsym_dwarf: Path | None = None) -> None:
    target = dsym_dwarf if dsym_dwarf is not None else binary
    unwind = run(["llvm-objdump", "--macho", "--unwind-info", str(binary)], capture=True).stdout
    (binary.parent / f"{binary.name}.unwind.txt").write_text(unwind, encoding="utf-8")

    syms = run(["llvm-objdump", "--macho", "--syms", str(binary)], capture=True).stdout
    (binary.parent / f"{binary.name}.syms.txt").write_text(syms, encoding="utf-8")

    dwarf = run(
        ["llvm-dwarfdump", "--debug-info", "--debug-line", str(target)],
        capture=True,
    ).stdout
    (binary.parent / f"{binary.name}.dwarfdump.txt").write_text(dwarf, encoding="utf-8")


def build_cross_fixtures() -> None:
    # 1. Zig C Mach-O arm64 fixtures (works identically on Linux and macOS).
    zig_cache = OUT / ".zig-cache"
    zig_env = {"ZIG_GLOBAL_CACHE_DIR": str(zig_cache), "ZIG_LOCAL_CACHE_DIR": str(zig_cache)}
    for name, opt in (("zig-c-o0", "-O0"), ("zig-c-o2", "-O2")):
        out = OUT / name
        run(
            ["zig", "cc", "-target", "aarch64-macos", "-g", opt, str(SRC / "sample.c"), "-o", str(out)],
            env=zig_env,
        )
        write_oracles(out)

    # 2. Go Mach-O arm64 fixtures (compressed __zdebug_* + uncompressed __debug_*).
    go_env = {
        "GOOS": "darwin",
        "GOARCH": "arm64",
        "CGO_ENABLED": "0",
        "GOCACHE": str(OUT / ".go-cache"),
        "GOPATH": str(OUT / ".go-path"),
    }
    go_out = OUT / "go-arm64"
    run(
        ["go", "build", "-gcflags=all=-N -l", "-o", str(go_out), str(SRC / "sample.go")],
        env=go_env,
    )
    write_oracles(go_out)

    go_uncomp = OUT / "go-arm64-uncompressed"
    run(
        [
            "go",
            "build",
            "-gcflags=all=-N -l",
            "-ldflags=-compressdwarf=false",
            "-o",
            str(go_uncomp),
            str(SRC / "sample.go"),
        ],
        env=go_env,
    )
    write_oracles(go_uncomp)

    # 3. Universal / fat Mach-O binary (arm64 + x86_64 via Zig + llvm-lipo).
    arm64_slice = OUT / "fat-slice-arm64"
    x86_slice = OUT / "fat-slice-x86_64"
    fat_out = OUT / "fat-universal"
    run(["zig", "cc", "-target", "aarch64-macos", "-g", "-O0", str(SRC / "sample.c"), "-o", str(arm64_slice)], env=zig_env)
    run(["zig", "cc", "-target", "x86_64-macos", "-g", "-O0", str(SRC / "sample.c"), "-o", str(x86_slice)], env=zig_env)
    run(["llvm-lipo", "-create", str(arm64_slice), str(x86_slice), "-output", str(fat_out)])


def build_darwin_fixtures() -> None:
    # 1. Clang C O0 & O2 preserving N_OSO .o files + separate dSYM copies.
    for name, opt in (("clang-c-o0", "-O0"), ("clang-c-o2", "-O2")):
        obj = OUT / f"{name}.o"
        oso_bin = OUT / name
        run(["clang", "-g", opt, "-c", str(SRC / "sample.c"), "-o", str(obj)])
        run(["clang", "-g", opt, str(obj), "-o", str(oso_bin)])

        dsym_bin = OUT / f"{name}-dsym"
        shutil.copy2(oso_bin, dsym_bin)
        dsym_bundle = OUT / f"{name}-dsym.dSYM"
        if dsym_bundle.exists():
            shutil.rmtree(dsym_bundle)
        run(["dsymutil", str(dsym_bin), "-o", str(dsym_bundle)])
        dwarf_file = dsym_bundle / "Contents/Resources/DWARF" / dsym_bin.name
        write_oracles(dsym_bin, dsym_dwarf=dwarf_file)

    # 2. Clang C++ fixture with namespaces, templates, and dSYM.
    cpp_obj = OUT / "clang-cpp-o0.o"
    cpp_bin = OUT / "clang-cpp-o0"
    run(["clang++", "-std=c++20", "-g", "-O0", "-c", str(SRC / "sample.cpp"), "-o", str(cpp_obj)])
    run(["clang++", "-std=c++20", "-g", "-O0", str(cpp_obj), "-o", str(cpp_bin)])
    cpp_dsym = OUT / "clang-cpp-o0.dSYM"
    if cpp_dsym.exists():
        shutil.rmtree(cpp_dsym)
    run(["dsymutil", str(cpp_bin), "-o", str(cpp_dsym)])
    write_oracles(cpp_bin, dsym_dwarf=cpp_dsym / "Contents/Resources/DWARF" / cpp_bin.name)

    # 3. Rust fixture with .rlib archive member (N_OSO debug map + .dSYM parity).
    rlib = OUT / "librust_helper.rlib"
    rust_oso = OUT / "rust-oso"
    run([
        "rustc",
        "--crate-type=rlib",
        "--crate-name=rust_helper",
        "-g",
        "-C", "opt-level=0",
        "-C", "split-debuginfo=unpacked",
        str(SRC / "rust_helper.rs"),
        "-o", str(rlib),
    ])
    run([
        "rustc",
        "-g",
        "-C", "opt-level=0",
        "-C", "split-debuginfo=unpacked",
        "--extern", f"rust_helper={rlib}",
        str(SRC / "rust_main.rs"),
        "-o", str(rust_oso),
    ])
    rust_dsym_bin = OUT / "rust-dsym"
    shutil.copy2(rust_oso, rust_dsym_bin)
    rust_dsym = OUT / "rust-dsym.dSYM"
    if rust_dsym.exists():
        shutil.rmtree(rust_dsym)
    run(["dsymutil", str(rust_dsym_bin), "-o", str(rust_dsym)])
    write_oracles(rust_dsym_bin, dsym_dwarf=rust_dsym / "Contents/Resources/DWARF" / rust_dsym_bin.name)

    # 4. Signed Mach-O variants (LC_CODE_SIGNATURE flags + entitlements).
    sign_script = ROOT / "scripts/sign.sh"
    base_bin = OUT / "clang-c-o0"
    for suffix, flags in (
        ("signed-plain", ["--plain"]),
        ("signed-hardened", ["--hardened"]),
        ("signed-get-task-allow", ["--get-task-allow", "--hardened"]),
        ("signed-debugger", ["--debugger"]),
    ):
        dst = OUT / suffix
        shutil.copy2(base_bin, dst)
        run([str(sign_script), *flags, str(dst)])


def build_macho_fixtures() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    sig = inputs_hash()
    if STAMP.is_file() and STAMP.read_text(encoding="utf-8").strip() == sig:
        print(f"[cached] {OUT}", flush=True)
        return
    build_cross_fixtures()
    if platform.system() == "Darwin":
        build_darwin_fixtures()
    STAMP.write_text(sig + "\n", encoding="utf-8")
    print(f"[built ] {OUT}", flush=True)


if __name__ == "__main__":
    build_macho_fixtures()
