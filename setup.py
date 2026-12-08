"""Package the shared C ABI without linking to a Python interpreter."""

import json
import platform
import shutil
import subprocess
from pathlib import Path

from setuptools import Distribution, setup
from setuptools.command.build_py import build_py

try:
    from setuptools.command.bdist_wheel import bdist_wheel
except ImportError:  # setuptools < 70.1 on Python 3.7.
    from wheel.bdist_wheel import bdist_wheel


class NativeBuild(build_py):
    def run(self):
        super().run()
        library = None
        command = [
            "vx",
            "cargo",
            "build",
            "--release",
            "-p",
            "sidecarkit-ffi",
            "--message-format=json-render-diagnostics",
        ]
        with subprocess.Popen(
            command, stdout=subprocess.PIPE, universal_newlines=True
        ) as process:
            for line in process.stdout:
                message = json.loads(line)
                if (
                    message.get("reason") == "compiler-artifact"
                    and message["target"]["name"] == "sidecarkit_ffi"
                ):
                    for filename in message["filenames"]:
                        if Path(filename).suffix in (".dll", ".so", ".dylib"):
                            library = Path(filename)
            if process.wait() != 0:
                raise RuntimeError("The sidecarkit C ABI build failed")
        if library is None:
            raise RuntimeError("Cargo did not report a sidecarkit shared library")
        target = (
            Path(self.build_lib) / "sidecarkit" / ("_sidecarkit_ffi" + library.suffix)
        )
        shutil.copy2(str(library), str(target))


class NativeDistribution(Distribution):
    def has_ext_modules(self):
        return True


class NativeWheel(bdist_wheel):
    def get_tag(self):
        # This library uses the C ABI through ctypes, not the CPython ABI.
        platform_tag = super().get_tag()[2]
        if platform_tag.startswith("macosx_") and platform_tag.endswith("_universal2"):
            # A universal Python does not make Cargo's native library universal.
            platform_tag = platform_tag[: -len("universal2")] + platform.machine()
        return "py3", "none", platform_tag


setup(
    distclass=NativeDistribution,
    cmdclass={"build_py": NativeBuild, "bdist_wheel": NativeWheel},
)
