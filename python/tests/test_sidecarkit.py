"""Unit tests for the sidecarkit Python bindings."""

from __future__ import annotations

import gc
import hashlib
import os
import sys
import tempfile
import threading
import unittest
from pathlib import Path

import sidecarkit


class TestSidecarKitPython(unittest.TestCase):
    def test_bundled_native_library_is_loaded(self) -> None:
        from sidecarkit import _native

        self.assertEqual(Path(_native.library._name), _native.library_path)
        self.assertEqual(_native.library_path.parent, Path(sidecarkit.__file__).parent)
        self.assertTrue(_native.library_path.is_file())
        self.assertGreaterEqual(sys.version_info[:2], (3, 7))

    def test_invalid_arguments_and_native_errors_are_reported(self) -> None:
        with self.assertRaises(ValueError):
            sidecarkit.resolve_layout("invalid\0name", "1.0.0", 1)
        for major in (-1, 2**32):
            with self.assertRaises(OverflowError):
                sidecarkit.resolve_layout("test", "1.0.0", major)
        with self.assertRaises(RuntimeError):
            sidecarkit.SidecarRuntime.start("invalid/name", "1.0.0", 1)
        with self.assertRaises(RuntimeError):
            sidecarkit.sha256_file("/sidecarkit-does-not-exist/file")
        # Errors must not poison the next successful result or its ownership.
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "路径.txt"
            path.write_bytes(b"native-ffi")
            self.assertEqual(
                sidecarkit.sha256_file(str(path)),
                hashlib.sha256(b"native-ffi").hexdigest(),
            )

    def test_explicit_endpoint_is_preserved(self) -> None:
        endpoint = (
            r"\\.\pipe\python-layout-override"
            if sys.platform == "win32"
            else "/tmp/python-layout.sock"
        )
        layout = sidecarkit.resolve_layout(
            "test", "1.0.0", 1, endpoint_override=endpoint
        )
        self.assertEqual(layout["endpoint"], endpoint)

    def test_suppressed_ensure_never_launches_the_executable(self) -> None:
        previous = os.environ.get("SIDECARKIT_MODE")
        os.environ["SIDECARKIT_MODE"] = "disabled"
        try:
            result = sidecarkit.ensure_running(
                "test", "1.0.0", 1, "/nonexistent/never-launch"
            )
            self.assertEqual(result["outcome"], "suppressed")
        finally:
            if previous is None:
                os.environ.pop("SIDECARKIT_MODE", None)
            else:
                os.environ["SIDECARKIT_MODE"] = previous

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
                runtime.close()
                self.assertIsNone(runtime.endpoint)
                self.assertIsNone(runtime.control_endpoint)
                self.assertFalse(runtime.is_shutdown_triggered())
                self.assertEqual(runtime.recommended_exit_code(), 0)
                with sidecarkit.SidecarRuntime.start(
                    "python-native-test", "1.0.0", 1, runtime_dir=tmp
                ) as replacement:
                    self.assertTrue(replacement.is_running)
        finally:
            if previous is None:
                os.environ.pop("SIDECARKIT_MODE", None)
            else:
                os.environ["SIDECARKIT_MODE"] = previous

    def test_adopted_and_newer_peers_keep_the_public_result_contract(self) -> None:
        previous = os.environ.get("SIDECARKIT_MODE")
        os.environ["SIDECARKIT_MODE"] = "force"
        try:
            with tempfile.TemporaryDirectory() as tmp:
                with sidecarkit.SidecarRuntime.start(
                    "python-peer-test", "2.0.0", 1, runtime_dir=tmp
                ):
                    for version, outcome in (
                        ("2.0.0", "adopted"),
                        ("1.0.0", "yield_to_newer"),
                    ):
                        with sidecarkit.SidecarRuntime.start(
                            "python-peer-test", version, 1, runtime_dir=tmp
                        ) as peer:
                            self.assertEqual(peer.outcome, outcome)
                            self.assertEqual(peer.peer_version, "2.0.0")
                            self.assertEqual(peer.peer_pid, os.getpid())
                            self.assertFalse(peer.is_running)
                            self.assertIsNone(peer.endpoint)
        finally:
            if previous is None:
                os.environ.pop("SIDECARKIT_MODE", None)
            else:
                os.environ["SIDECARKIT_MODE"] = previous

    def test_runtime_queries_and_close_can_race_without_reusing_the_handle(
        self,
    ) -> None:
        previous = os.environ.get("SIDECARKIT_MODE")
        os.environ["SIDECARKIT_MODE"] = "force"
        try:
            with tempfile.TemporaryDirectory() as tmp:
                runtime = sidecarkit.SidecarRuntime.start(
                    "python-race-test", "1.0.0", 1, runtime_dir=tmp
                )
                errors = []
                begin = threading.Barrier(5)

                def query():
                    try:
                        begin.wait(timeout=5)
                        for _ in range(200):
                            runtime.is_shutdown_triggered()
                            runtime.recommended_exit_code()
                            runtime.endpoint
                    except BaseException as error:
                        errors.append(error)

                workers = [threading.Thread(target=query) for _ in range(4)]
                for worker in workers:
                    worker.start()
                begin.wait(timeout=5)
                runtime.close()
                for worker in workers:
                    worker.join(timeout=5)
                    self.assertFalse(worker.is_alive())
                self.assertEqual(errors, [])
                self.assertFalse(runtime.is_running)
                abandoned = sidecarkit.SidecarRuntime.start(
                    "python-race-test", "1.0.0", 1, runtime_dir=tmp
                )
                del abandoned
                gc.collect()
                with sidecarkit.SidecarRuntime.start(
                    "python-race-test", "1.0.0", 1, runtime_dir=tmp
                ) as recovered:
                    self.assertTrue(recovered.is_running)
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
