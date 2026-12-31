#!/usr/bin/env python3
"""Regression tests for scripts/build_fixtures.py cache invalidation."""

from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_fixtures


class SuiteStampInvalidationTest(unittest.TestCase):
    def _seed_current_suite(self, root: Path) -> tuple[Path, Path, Path, str]:
        out = root / "test-programs"
        stamps = out / ".stamps"
        out.mkdir(parents=True)
        stamps.mkdir(parents=True)
        artifact = out / "variables-go-o0"
        artifact.write_bytes(b"pinned")
        suite_stamp = out / ".suite.stamp"
        suite_outputs = out / ".suite.outputs"
        sig = "checkout=test\nsuite-v2\n"
        suite_stamp.write_text(sig, encoding="utf-8")
        suite_outputs.write_text(f"{artifact}\n", encoding="utf-8")
        # Ensure watched paths look older than suite_stamp.
        future_ns = suite_stamp.stat().st_mtime_ns + 60_000_000_000
        os.utime(suite_stamp, ns=(future_ns, future_ns))
        return out, stamps, suite_stamp, sig

    def _run_partial(
        self,
        subcommand: str,
        *,
        fail_midway: bool = False,
    ) -> tuple[bool, bool, bool]:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            out, stamps, suite_stamp, sig = self._seed_current_suite(root)
            suite_outputs = out / ".suite.outputs"

            def fake_run_parallel(_pool, _tasks) -> None:
                if fail_midway:
                    raise build_fixtures.BuildError("boom")

            with (
                mock.patch.object(build_fixtures, "OUT", out),
                mock.patch.object(build_fixtures, "STAMPS", stamps),
                mock.patch.object(build_fixtures, "SUITE_STAMP", suite_stamp),
                mock.patch.object(build_fixtures, "SUITE_OUTPUTS", suite_outputs),
                mock.patch.object(build_fixtures, "newest_mtime_ns", return_value=0),
                mock.patch.object(build_fixtures, "_go_tasks", return_value=[]),
                mock.patch.object(build_fixtures, "_go_output_tasks", return_value=[]),
                mock.patch.object(build_fixtures, "run_parallel", side_effect=fake_run_parallel),
                mock.patch.object(build_fixtures, "build_tokio_fixtures", return_value=[]),
                mock.patch.object(build_fixtures, "build_visualizer_fixtures"),
                mock.patch.object(sys, "argv", ["build_fixtures.py", subcommand]),
            ):
                before = build_fixtures.suite_is_current(sig)
                if fail_midway:
                    with self.assertRaises(build_fixtures.BuildError):
                        build_fixtures.main()
                else:
                    self.assertEqual(build_fixtures.main(), 0)
                stamp_exists = suite_stamp.exists()
                after = build_fixtures.suite_is_current(sig)
                return before, stamp_exists, after

    def test_partial_subcommands_invalidate_suite_stamp(self) -> None:
        for subcommand in ("go", "tokio", "visualizers"):
            with self.subTest(subcommand=subcommand):
                before, stamp_exists, after = self._run_partial(subcommand)
                self.assertTrue(before)
                self.assertFalse(
                    stamp_exists,
                    f"`build_fixtures.py {subcommand}` left stale .suite.stamp behind",
                )
                self.assertFalse(after)

    def test_failed_partial_build_still_invalidates_suite_stamp(self) -> None:
        before, stamp_exists, after = self._run_partial("go", fail_midway=True)
        self.assertTrue(before)
        self.assertFalse(stamp_exists)
        self.assertFalse(after)


if __name__ == "__main__":
    unittest.main()
