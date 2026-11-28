import argparse
import hashlib
import json
import platform
import shutil
import subprocess
import sys
import sysconfig
import tempfile
import time
from importlib.metadata import distribution
from pathlib import Path

from worker import VERSION as API2_VERSION
from worker_api3 import VERSION as API3_VERSION

API3_ENTRY = "worker_api3.py"
API3_WEB = "web-api3"


def build(output, host_api):
    root = Path(__file__).resolve().parent
    entry = API3_ENTRY if host_api == 3 else "worker.py"
    web = API3_WEB if host_api == 3 else "web"
    version = API3_VERSION if host_api == 3 else API2_VERSION
    operating_system = {"linux": "linux", "darwin": "macos", "win32": "windows"}[
        sys.platform
    ]
    architecture = {"amd64": "x86_64", "arm64": "aarch64"}.get(
        platform.machine().lower(), platform.machine().lower()
    )
    name = f"EMP-mod-aero-{operating_system}-{architecture}"
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="aero-build-") as temporary:
        scratch = Path(temporary)
        licenses = scratch / "licenses"
        licenses.mkdir()
        python_license = next(
            path
            for path in [
                Path(sysconfig.get_path("stdlib")) / "LICENSE.txt",
                Path(sys.base_prefix) / "LICENSE.txt",
            ]
            if path.is_file()
        )
        shutil.copyfile(python_license, licenses / "PYTHON-LICENSE.txt")
        (licenses / "PYINSTALLER-LICENSE.txt").write_text(
            distribution("pyinstaller").read_text("licenses/COPYING.txt"),
            encoding="utf-8",
        )
        subprocess.run(
            [
                sys.executable,
                "-m",
                "PyInstaller",
                "--noconfirm",
                "--onefile",
                "--exclude-module",
                "readline",
                "--exclude-module",
                "curses",
                "--exclude-module",
                "tkinter",
                "--name",
                name,
                "--distpath",
                str(output),
                "--workpath",
                str(scratch / "work"),
                "--specpath",
                str(scratch),
                "--add-data",
                str(root / web) + ":web",
                "--add-data",
                str(licenses) + ":licenses",
                str(root / entry),
            ],
            check=True,
        )
    asset = output / (name + (".exe" if operating_system == "windows" else ""))
    started = time.monotonic()
    if host_api == 2:
        result = subprocess.run(
            [str(asset)],
            input=b"",
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=5,
            check=True,
        )
        hello = json.loads(result.stdout)
        assert hello == {
            "module": "aero",
            "version": version,
            "module_version": version,
            "protocol": 1,
            "host_api": 2,
        }, hello
    checksum = asset.with_name(asset.name + ".sha256")
    checksum.write_text(
        hashlib.sha256(asset.read_bytes()).hexdigest() + "  " + asset.name + "\n",
        encoding="utf-8",
    )
    report = {"asset": str(asset), "checksum": str(checksum), "version": version}
    if host_api == 2:
        report["cold_start_and_exit_seconds"] = round(time.monotonic() - started, 3)
    print(json.dumps(report))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path)
    parser.add_argument("--host-api", type=int, choices=(2, 3), default=2)
    args = parser.parse_args()
    default = Path(__file__).resolve().parent / "artifacts"
    build(args.output or (default / "3" if args.host_api == 3 else default), args.host_api)
