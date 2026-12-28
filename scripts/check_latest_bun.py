#!/usr/bin/env python3
"""Nightly CI check against the latest official tagged Bun release.

Fetches the newest non-prerelease `bun-v*` release from GitHub, validates
JSC/Bun struct layout generation via `scripts/bun-layouts.sh`, and runs the
Bun integration tests (`tests/bun`) against that release.
"""

import json
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HEADERS = {"User-Agent": "microscope-ci"}
PLATFORMS = {
    ("Linux", "x86_64"): ("bun-linux-x64.zip", "linux-amd64", "X86_64"),
    ("Darwin", "arm64"): ("bun-darwin-aarch64.zip", "macos-arm64", "Aarch64"),
}


def fetch(url: str) -> bytes:
    req = urllib.request.Request(url, headers=HEADERS)
    with urllib.request.urlopen(req, timeout=120) as resp:
        return resp.read()


def download(url: str, dest: Path) -> None:
    dest.write_bytes(fetch(url))


def latest_official_release() -> tuple[str, str]:
    release = json.loads(fetch("https://api.github.com/repos/oven-sh/bun/releases/latest"))
    tag = release.get("tag_name", "")
    if release.get("draft") or release.get("prerelease") or not tag.startswith("bun-v"):
        raise RuntimeError(f"unexpected latest Bun release metadata: {tag!r}")
    return tag, tag.removeprefix("bun-v")


def prepare_bun(tmp: Path, tag: str, bun_zip: str, system: str) -> Path:
    zip_path = tmp / "bun.zip"
    unpack_dir = tmp / "bun-unpack"
    download(f"https://github.com/oven-sh/bun/releases/download/{tag}/{bun_zip}", zip_path)
    with zipfile.ZipFile(zip_path) as zf:
        zf.extractall(unpack_dir)

    bun_bin = next((p for p in unpack_dir.rglob("bun") if p.is_file()), None)
    if bun_bin is None:
        raise RuntimeError(f"bun binary not found in {bun_zip}")
    bun_bin.chmod(bun_bin.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    if system == "Linux":
        sh = shutil.which("sh")
        if sh:
            interp = subprocess.run(
                ["patchelf", "--print-interpreter", sh],
                capture_output=True,
                text=True,
                check=False,
            ).stdout.strip()
            if interp:
                subprocess.run(["patchelf", "--set-interpreter", interp, str(bun_bin)], check=True)
    return bun_bin


def validate_layout(tmp: Path, bun_bin: Path, tag: str, ver: str, webkit_platform: str, arch_enum: str) -> None:
    raw_webkit = subprocess.check_output(
        [str(bun_bin), "-e", "console.log(process.versions.webkit || '')"],
        text=True,
    )
    match = re.search(r"[0-9a-f]{40}", raw_webkit)
    if not match:
        raise RuntimeError(f"could not determine WebKit commit from Bun {ver}: {raw_webkit!r}")
    webkit_commit = match.group(0)

    hdr_dir = tmp / "headers"
    webkit_src = hdr_dir / "webkit-src"
    webkit_src.mkdir(parents=True)

    zig_header = hdr_dir / "ZigSourceProvider.h"
    try:
        download(f"https://raw.githubusercontent.com/oven-sh/bun/{tag}/src/jsc/bindings/ZigSourceProvider.h", zig_header)
    except urllib.error.HTTPError:
        download(f"https://raw.githubusercontent.com/oven-sh/bun/{tag}/src/bun.js/bindings/ZigSourceProvider.h", zig_header)

    tarball = tmp / "webkit.tgz"
    download(
        f"https://github.com/oven-sh/WebKit/releases/download/autobuild-{webkit_commit}/bun-webkit-{webkit_platform}.tar.gz",
        tarball,
    )
    with tarfile.open(tarball, "r:gz") as tf:
        for member in tf.getmembers():
            if member.name.startswith("bun-webkit/include") or member.name in (
                "bun-webkit/package.json",
                "bun-webkit/compile_commands.json",
            ):
                rel = Path(member.name).relative_to("bun-webkit")
                if rel.parts:
                    member.name = rel.as_posix()
                    tf.extract(member, hdr_dir, filter="data")

    git_env = {**os.environ, "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_SYSTEM": "/dev/null"}
    if ca := os.environ.get("NIX_SSL_CERT_FILE"):
        git_env["GIT_SSL_CAINFO"] = ca

    for cmd in (
        ["git", "init", "-q"],
        ["git", "remote", "add", "origin", "https://github.com/oven-sh/WebKit.git"],
        ["git", "config", "core.sparseCheckout", "true"],
        ["git", "sparse-checkout", "set", "Source/JavaScriptCore/dfg", "Source/JavaScriptCore/ftl", "Source/JavaScriptCore/jit", "Source/JavaScriptCore/b3"],
        ["git", "fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", webkit_commit],
        ["git", "checkout", "-q", "FETCH_HEAD"],
    ):
        subprocess.run(cmd, cwd=webkit_src, env=git_env, check=True)

    print(f"Validating layout generation for Bun {ver} (WebKit {webkit_commit})...")
    layout = subprocess.check_output(
        [
            str(ROOT / "scripts/bun-layouts.sh"),
            "--dir",
            str(hdr_dir),
            "--version",
            ver,
            "--commit",
            webkit_commit,
            "--arch",
            arch_enum,
        ],
        text=True,
    )
    print("\n".join(layout.splitlines()[:20]))


def main() -> None:
    system, machine = platform.system(), platform.machine()
    key = (system, machine)
    if key not in PLATFORMS:
        sys.exit(f"unsupported platform: {system}/{machine}")
    bun_zip, webkit_platform, arch_enum = PLATFORMS[key]

    tag, ver = latest_official_release()
    print(f"Checking latest official Bun release: {tag} ({ver})")

    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        bun_bin = prepare_bun(tmp, tag, bun_zip, system)
        validate_layout(tmp, bun_bin, tag, ver, webkit_platform, arch_enum)

        profile = os.environ.get("NEXTEST_PROFILE", "default")
        env = {**os.environ, "MICROSCOPE_BUN_LATEST": str(bun_bin)}
        subprocess.run(
            ["cargo", "nextest", "run", "--test", "bun", "--profile", profile],
            cwd=ROOT,
            env=env,
            check=True,
        )


if __name__ == "__main__":
    main()
