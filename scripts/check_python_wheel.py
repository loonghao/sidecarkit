"""Check the shipped interpreter floor, stable ABI tag and Python 3.7 syntax."""

from __future__ import annotations

import ast
import sys
import zipfile
from email.parser import Parser
from pathlib import Path


def check(path: Path) -> None:
    if "-cp37-abi3-" not in path.name:
        raise AssertionError("Expected a CPython 3.7 stable-ABI wheel: " + path.name)
    with zipfile.ZipFile(str(path)) as archive:
        metadata_names = [
            name for name in archive.namelist() if name.endswith(".dist-info/METADATA")
        ]
        if len(metadata_names) != 1:
            raise AssertionError("Expected one wheel metadata file")
        metadata = Parser().parsestr(archive.read(metadata_names[0]).decode("utf-8"))
        if metadata["Requires-Python"] != ">=3.7":
            raise AssertionError("Wheel metadata must support Python 3.7")
        for name in archive.namelist():
            if name.endswith(".py"):
                source = archive.read(name).decode("utf-8")
                if sys.version_info >= (3, 8):
                    ast.parse(source, filename=name, feature_version=7)
                else:
                    ast.parse(source, filename=name)
    print("Verified Python 3.7 stable-ABI wheel: " + path.name)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        raise SystemExit("Pass one or more built wheel paths")
    for argument in sys.argv[1:]:
        check(Path(argument))
