#!/usr/bin/env python3
"""Nightly CI check against the latest Go releases.

Runs the Go tests on programs from the newest release of each Go that go.dev
supports, and from the newest release candidate. Fails too when the flake pins
an older one. Leaves those programs in build/test-programs, where the next
`just test` replaces them. Arguments name the releases to check, as go1.27.5.
"""

import hashlib
import io
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HEADERS = {"User-Agent": "microscope-ci"}
PACKAGES = ("microscope", "microscope-debuginfo", "microscope-runtimes")
TESTS = "binary(go) or (binary(debugger) and test(/(^|_|::)go_/)) or test(/::(go|gopclntab)::/)"
VERSION = re.compile(r"go1\.(\d+)(?:\.(\d+)|(beta|rc)(\d+))?")


def fetch(url: str) -> bytes:
    req = urllib.request.Request(url, headers=HEADERS)
    with urllib.request.urlopen(req, timeout=120) as resp:
        return resp.read()


def order(version: str) -> tuple[int, int, int]:
    """1.28beta1 < 1.28rc1 < 1.28 < 1.28.1, and first what old releases were called."""
    match = VERSION.fullmatch(version)
    if match is None:
        return 0, 0, 0
    major, point, early, number = match.groups()
    if early:
        return int(major), {"beta": -2, "rc": -1}[early], int(number)
    return int(major), int(point or 0), 0


def newest_releases() -> dict[int, dict]:
    """The newest release of the two supported majors and of the next one, by major."""
    every = json.loads(fetch("https://go.dev/dl/?mode=json&include=all"))
    newest: dict[int, dict] = {}
    for release in every:
        major = order(release["version"])[0]
        if major not in newest or order(release["version"]) > order(newest[major]["version"]):
            newest[major] = release
    stable = sorted(major for major, release in newest.items() if release["stable"])[-2:]
    return {major: release for major, release in sorted(newest.items()) if major >= stable[0]}


def outdated(newest: dict[int, dict]) -> list[str]:
    """Which Go in the flake is not the newest release of its major."""
    behind = []
    for go in ("go", os.environ["MICROSCOPE_GO_NEXT"]):
        pinned = subprocess.check_output([go, "version"], text=True).split()[2]
        latest = newest.get(order(pinned)[0])
        if latest is None:
            behind.append(f"the flake has {pinned}, which is no longer supported")
        elif latest["version"] != pinned:
            behind.append(f"the flake has {pinned}, and {latest['version']} is out")
    return behind


def install(release: dict) -> Path:
    """Always at the same place, since the programs name their source files."""
    directory = ROOT / "target/go-releases" / release["version"]
    if directory.exists():
        return directory / "bin"

    file = next(f for f in release["files"] if (f["os"], f["arch"], f["kind"]) == ("linux", "amd64", "archive"))
    archive = fetch(f"https://go.dev/dl/{file['filename']}")
    if hashlib.sha256(archive).hexdigest() != file["sha256"]:
        raise RuntimeError(f"{file['filename']} does not have the checksum that go.dev lists")
    directory.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=directory.parent) as unpacked:
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
            tar.extractall(unpacked, filter="data")
        (Path(unpacked) / "go").rename(directory)
    return directory / "bin"


def passes(version: str, go_bin: Path) -> bool:
    build = ROOT / "target"
    # With both, the programs have the maps of either side of Go 1.28.
    old_and_new = order(version)[0] >= 28
    env = {
        **os.environ,
        "PATH": f"{go_bin}:{os.environ['PATH']}",
        "GOTOOLCHAIN": "local",
        "MICROSCOPE_GO_NEXT": shutil.which("go") if old_and_new else os.environ["MICROSCOPE_GO_NEXT"],
        # As `test_env` in the justfile.
        "MIMALLOC_ALLOW_THP": "0",
        "MICROSCOPE_CACHE_DIR": str(build / "image-cache"),
        "MICROSCOPE_RING_LEASE_DIR": str(build / "ring-lease"),
        "XDG_CONFIG_HOME": str(build / "test-config"),
    }
    used = subprocess.check_output(["go", "version"], env=env, text=True).split()[2]
    if used != version:
        raise RuntimeError(f"expected {version} on PATH, found {used}")

    subprocess.run([sys.executable, "scripts/build_fixtures.py", "go"], cwd=ROOT, env=env, check=True)
    packages = [argument for package in PACKAGES for argument in ("-p", package)]
    tests = ["--no-fail-fast", *packages, "--lib", "--test", "go", "--test", "debugger", "-E", TESTS]
    return subprocess.run(["./scripts/nextest.sh", *tests], cwd=ROOT, env=env, check=False).returncode == 0


def main() -> None:
    if (platform.system(), platform.machine()) != ("Linux", "x86_64"):
        sys.exit("the Go test programs are for Linux on x86_64")

    newest = newest_releases()
    problems = outdated(newest)
    only = sys.argv[1:]
    for release in newest.values():
        if only and release["version"] not in only:
            continue
        version = release["version"]
        print(f"Checking {version}", flush=True)
        if not passes(version, install(release)):
            problems.append(f"the tests fail with {version}")

    if problems:
        sys.exit("\n".join(f"error: {problem}" for problem in problems))


if __name__ == "__main__":
    main()
