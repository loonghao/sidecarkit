"""Python 3.7 facade over sidecarkit's shared C ABI."""

import ctypes
import json
import threading
import weakref

from . import _native

EXIT_EVICTED = 42
EXIT_CONFIG_ERROR = 78


def py_evaluate_suppression(env_prefix=None):
    return _native.read_json(_native.suppression(_native.optional(env_prefix)))


def py_resolve_layout(
    service, version, protocol_major, runtime_dir=None, endpoint_override=None
):
    return _native.read_json(
        _native.layout(
            _native.encode(service),
            _native.encode(version),
            _native.protocol_major(protocol_major),
            _native.optional(runtime_dir),
            _native.optional(endpoint_override),
        )
    )


class SidecarRuntime:
    """An owned native runtime; close and handle queries are serialized."""

    @staticmethod
    def start(
        service, version, protocol_major, runtime_dir=None, endpoint_override=None
    ):
        handle, status = ctypes.c_void_p(), ctypes.c_void_p()
        code = _native.start(
            _native.encode(service),
            _native.encode(version),
            _native.protocol_major(protocol_major),
            _native.optional(runtime_dir),
            _native.optional(endpoint_override),
            ctypes.byref(handle),
            ctypes.byref(status),
        )
        try:
            if not status.value:
                raise RuntimeError("Native runtime start failed ({})".format(code))
            result = _native.read_json(status.value)
            if code < 0:
                raise RuntimeError("Native runtime start failed ({})".format(code))
            return SidecarRuntime(handle, result)
        except BaseException:
            _native.destroy(handle)
            raise

    def __init__(self, handle, status):
        self._lock = threading.RLock()
        self._handle = handle
        self._status = status
        self._cleanup = weakref.finalize(self, _native.destroy, handle)

    @property
    def outcome(self):
        return self._status["outcome"]

    @property
    def is_running(self):
        with self._lock:
            return bool(self._handle.value)

    @property
    def endpoint(self):
        with self._lock:
            return self._status.get("endpoint") if self._handle.value else None

    @property
    def control_endpoint(self):
        with self._lock:
            return self._status.get("control_endpoint") if self._handle.value else None

    @property
    def peer_version(self):
        peer = self._status.get("peer") or self._status.get("evicted_peer") or {}
        return peer.get("version")

    @property
    def peer_pid(self):
        peer = self._status.get("peer") or self._status.get("evicted_peer") or {}
        return peer.get("pid")

    def is_shutdown_triggered(self):
        with self._lock:
            return bool(_native.shutdown(self._handle))

    def recommended_exit_code(self):
        with self._lock:
            return _native.exit_code(self._handle)

    def close(self):
        with self._lock:
            self._cleanup()
            self._handle = ctypes.c_void_p()

    def __enter__(self):
        return self

    def __exit__(self, _exc_type=None, _exc_val=None, _exc_tb=None):
        self.close()


def py_ensure_running(
    service, version, protocol_major, executable, args=None, respect_test_guard=True
):
    arguments = [] if args is None else list(args)
    for argument in arguments:
        _native.encode(argument)
    result = _native.read_json(
        _native.ensure(
            _native.encode(service),
            _native.encode(version),
            _native.protocol_major(protocol_major),
            _native.encode(executable),
            json.dumps(arguments).encode("utf-8"),
            int(bool(respect_test_guard)),
        )
    )
    peer = result.pop("peer", None)
    if peer is not None:
        result.update(version=peer["version"], pid=peer["pid"])
    return result


def py_apply_staged_update(active_path, staged_path, expected_sha256):
    result = _native.read_json(
        _native.apply_update(
            _native.encode(active_path),
            _native.encode(staged_path),
            _native.encode(expected_sha256),
        )
    )
    result.pop("ok", None)
    return result


def py_rollback_update(active_path, backup_path):
    code = _native.rollback(_native.encode(active_path), _native.encode(backup_path))
    if code != 0:
        raise RuntimeError("Native rollback failed ({})".format(code))


def py_sha256_file(path):
    return _native.read_json(_native.sha256(_native.encode(path)))["sha256"]
