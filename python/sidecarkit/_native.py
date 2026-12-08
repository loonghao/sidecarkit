"""Private ownership and type declarations for the bundled C ABI."""

import ctypes
import json
import operator
import sys
from pathlib import Path


suffix = {"win32": ".dll", "darwin": ".dylib"}.get(sys.platform, ".so")
# Keep the library name distinct from Python modules: Unix imports prefer .so
# over .py and would otherwise treat the C ABI as a CPython extension.
library_path = Path(__file__).with_name("_sidecarkit_ffi" + suffix)
library = ctypes.CDLL(str(library_path))
pointer = ctypes.c_void_p
text = ctypes.c_char_p
integer = ctypes.c_int32
major = ctypes.c_uint32


def _bind(name, arguments, result):
    function = getattr(library, "sidecarkit_" + name)
    function.argtypes = arguments
    function.restype = result
    return function


free_string = _bind("free_string", [pointer], None)
suppression = _bind("evaluate_suppression_json", [text], pointer)
layout = _bind(
    "resolve_layout_with_endpoint_json", [text, text, major, text, text], pointer
)
start = _bind(
    "runtime_start",
    [text, text, major, text, text, ctypes.POINTER(pointer), ctypes.POINTER(pointer)],
    integer,
)
destroy = _bind("runtime_destroy", [pointer], None)
shutdown = _bind("runtime_is_shutdown_triggered", [pointer], integer)
exit_code = _bind("runtime_recommended_exit_code", [pointer], integer)
ensure = _bind("ensure_running_json", [text, text, major, text, text, integer], pointer)
apply_update = _bind("apply_staged_update_json", [text, text, text], pointer)
rollback = _bind("rollback_update", [text, text], integer)
sha256 = _bind("sha256_file_json", [text], pointer)


def encode(value):
    if not isinstance(value, str):
        raise TypeError("expected a string")
    if "\0" in value:
        raise ValueError("NUL is not allowed in C ABI strings")
    return value.encode("utf-8")


def optional(value):
    return None if value is None else encode(value)


def protocol_major(value):
    value = operator.index(value)
    if not 0 <= value <= 0xFFFFFFFF:
        raise OverflowError("protocol_major must fit uint32")
    return value


def read_json(address):
    if not address:
        raise RuntimeError("The native library returned no result")
    try:
        value = json.loads(ctypes.string_at(address).decode("utf-8"))
    finally:
        free_string(address)
    if "error" in value:
        raise RuntimeError(value["error"])
    return value
