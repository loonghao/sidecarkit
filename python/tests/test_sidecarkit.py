"""Unit tests for the sidecarkit Python bindings."""

from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path

import sidecarkit


class TestSidecarKitPython(unittest.TestCase):
    def test_native_extension_is_loaded(self) -> None:
        from sidecarkit import _sidecarkit

        self.assertTrue(str(_sidecarkit.__file__).endswith((".pyd", ".so")))
        self.assertGreaterEqual(sys.version_info[:2], (3, 7))

    def test_runtime_context_releases_its_lease(self) -> None:
        previous = os.environ.get("SIDECARKIT_MODE")
        os.environ["SIDECARKIT_MODE"] = "force"
        try:
            with tempfile.TemporaryDirectory() as tmp:
                with sidecarkit.SidecarRuntime.start(
                    "python-native-test", "1.0.0", 1, runtime_dir=tmp
                ) as runtime:
                    self.assertTrue(runtime.is_running)
                    self.assertEqual(runtime.outcome, "running")
                    self.assertIn("python-native-test-v1", runtime.endpoint)
                self.assertFalse(runtime.is_running)
                with sidecarkit.SidecarRuntime.start(
                    "python-native-test", "1.0.0", 1, runtime_dir=tmp
                ) as replacement:
                    self.assertTrue(replacement.is_running)
        finally:
            if previous is None:
                os.environ.pop("SIDECARKIT_MODE", None)
            else:
                os.environ["SIDECARKIT_MODE"] = previous

    def test_protocol_major_isolation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            v1 = sidecarkit.resolve_layout("dcc-buddy", "1.0.0", 1, runtime_dir=tmp)
            v2 = sidecarkit.resolve_layout("dcc-buddy", "2.0.0", 2, runtime_dir=tmp)
            self.assertNotEqual(v1["endpoint"], v2["endpoint"])
            self.assertNotEqual(v1["lock_path"], v2["lock_path"])
            self.assertIn("dcc-buddy-v2", v2["endpoint"])

    def test_suppression_detects_pytest_and_force_override(self) -> None:
        prev_pytest = os.environ.get("PYTEST_CURRENT_TEST")
        prev_mode = os.environ.get("DCC_BUDDY_MODE")
        try:
            os.environ["PYTEST_CURRENT_TEST"] = "tests/test_ui.py::test_demo"
            os.environ.pop("DCC_BUDDY_MODE", None)
            rep = sidecarkit.evaluate_suppression("DCC_BUDDY")
            self.assertTrue(rep["is_suppressed"])

            os.environ["DCC_BUDDY_MODE"] = "force"
            forced = sidecarkit.evaluate_suppression("DCC_BUDDY")
            self.assertFalse(forced["is_suppressed"])
            self.assertTrue(forced["allow_ui"])
        finally:
            if prev_pytest is None:
                os.environ.pop("PYTEST_CURRENT_TEST", None)
            else:
                os.environ["PYTEST_CURRENT_TEST"] = prev_pytest
            if prev_mode is None:
                os.environ.pop("DCC_BUDDY_MODE", None)
            else:
                os.environ["DCC_BUDDY_MODE"] = prev_mode

    def test_atomic_swap_and_rollback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            active = Path(tmp) / "daemon.exe"
            staged = Path(tmp) / "daemon.new.exe"
            active.write_bytes(b"old-v1")
            staged.write_bytes(b"new-v2")
            digest = sidecarkit.sha256_file(str(staged))

            receipt = sidecarkit.apply_staged_update(str(active), str(staged), digest)
            self.assertEqual(active.read_bytes(), b"new-v2")

            sidecarkit.rollback_update(receipt["active_path"], receipt["backup_path"])
            self.assertEqual(active.read_bytes(), b"old-v1")


if __name__ == "__main__":
    unittest.main()
