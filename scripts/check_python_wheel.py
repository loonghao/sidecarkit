"""Check the interpreter floor, C ABI payload and Python 3.7 syntax."""

from __future__ import annotations

import ast
import sys
import zipfile
from email.parser import Parser
from pathlib import Path


def check(path: Path) -> None:
    if "-py3-none-" not in path.name or path.name.endswith("-any.whl"):
        raise AssertionError(
            "Expected an interpreter-independent native wheel: " + path.name
        )
    with zipfile.ZipFile(str(path)) as archive:
        metadata_names = [
            name for name in archive.namelist() if name.endswith(".dist-info/METADATA")
        ]
        if len(metadata_names) != 1:
            raise AssertionError("Expected one wheel metadata file")
        metadata = Parser().parsestr(archive.read(metadata_names[0]).decode("utf-8"))
        if metadata["Requires-Python"] != ">=3.7":
            raise AssertionError("Wheel metadata must support Python 3.7")
        libraries = [
            name
            for name in archive.namelist()
            if name.endswith((".dll", ".so", ".dylib", ".pyd"))
        ]
        if len(libraries) != 1 or libraries[0] not in (
            "sidecarkit/_sidecarkit_ffi.dll",
            "sidecarkit/_sidecarkit_ffi.so",
            "sidecarkit/_sidecarkit_ffi.dylib",
        ):
            raise AssertionError("Expected exactly one bundled C ABI library")
        if libraries[0].endswith(".dylib"):
            header = archive.read(libraries[0])[:8]
            if header[:4] != b"\xcf\xfa\xed\xfe":
                raise AssertionError("Expected a native 64-bit Mach-O library")
            architecture = {
                0x01000007: "x86_64",
                0x0100000C: "arm64",
            }.get(int.from_bytes(header[4:8], "little"))
            if architecture is None or not path.name.endswith(
                "_" + architecture + ".whl"
            ):
                raise AssertionError("macOS wheel tag must match its native library")
        if metadata.get_all("Requires-Dist"):
            raise AssertionError("Python runtime must use only the standard library")
        for name in archive.namelist():
            if name.endswith(".py"):
                source = archive.read(name).decode("utf-8")
                if sys.version_info >= (3, 8):
                    ast.parse(source, filename=name, feature_version=7)
                else:
                    ast.parse(source, filename=name)
    print("Verified Python 3.7 C ABI wheel: " + path.name)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit("Pass one or more built wheel paths")
    for argument in sys.argv[1:]:
        check(Path(argument))
