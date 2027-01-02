"""Pack the same release executable into the Linux npm dependency and Python wheel."""
import json
import os
import platform
import re
import shutil
import subprocess
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/release/cadre-runtime"
DIST = ROOT / "target/packages"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
RUNTIME = "@cadre-dev/runtime-linux-x64-gnu"
SDK = json.loads((ROOT / "node/package.json").read_text())["name"]


def check_target() -> None:
    if platform.system() != "Linux" or platform.machine() != "x86_64" or not os.confstr("CS_GNU_LIBC_VERSION"):
        raise SystemExit("Only Linux x86-64 glibc is qualified")
    versions = subprocess.check_output(["readelf", "--version-info", BINARY], text=True)
    required = max((int(m), int(n)) for m, n in re.findall(r"GLIBC_(\d+)\.(\d+)", versions))
    if required > (2, 39):
        raise SystemExit(f"Runtime requires glibc {required}, newer than the candidate platform tag")
    if subprocess.check_output([BINARY, "--version"], text=True).strip() != f"cadre-runtime {VERSION}":
        raise SystemExit("Release executable version does not match Cargo.toml")


def npm(directory: Path, name: str, **properties: object) -> None:
    manifest = {"name": name, "version": VERSION, "license": "MIT", "os": ["linux"],
                "cpu": ["x64"], "libc": ["glibc"], **properties}
    (directory / "package.json").write_text(json.dumps(manifest, indent=2) + "\n")
    shutil.copy(ROOT / "LICENSE", directory)
    subprocess.run(["npm", "pack", "--silent", "--ignore-scripts", "--pack-destination", DIST],
                   cwd=directory, check=True)


def wheel(directory: Path) -> None:
    package = directory / "cadre"
    package.mkdir(parents=True)
    for name in ("__init__.py", "run.py", "transport.py", "portable.py", "wire.py", "py.typed"):
        shutil.copy(ROOT / "python/cadre" / name, package)
    shutil.copy(BINARY, package)
    info = directory / f"cadre_dev-{VERSION}.dist-info"
    info.mkdir()
    shutil.copy(ROOT / "LICENSE", info)
    (info / "METADATA").write_text(
        f"Metadata-Version: 2.1\nName: cadre-dev\nVersion: {VERSION}\n"
        "Summary: Cadre workflow SDK and runtime\nLicense: MIT\nRequires-Python: >=3.12\n"
    )
    (info / "WHEEL").write_text(
        "Wheel-Version: 1.0\nRoot-Is-Purelib: false\nTag: py3-none-manylinux_2_39_x86_64\n"
    )
    subprocess.run(["uvx", "--from", "wheel==0.46.3", "wheel", "pack", directory, "-d", DIST], check=True)


def main() -> None:
    check_target()
    DIST.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as temp:
        runtime, sdk = Path(temp, "runtime"), Path(temp, "sdk")
        runtime.mkdir()
        sdk.mkdir()
        shutil.copy(BINARY, runtime)
        npm(runtime, RUNTIME, exports="./cadre-runtime")
        for module in ("cadre", "run", "transport", "portable", "wire"):
            for ext in ("js", "d.ts"):
                shutil.copy(ROOT / "node/dist/src" / f"{module}.{ext}", sdk)
        npm(sdk, SDK, type="module", engines={"node": ">=26"}, dependencies={RUNTIME: VERSION},
            exports={"types": "./cadre.d.ts", "default": "./cadre.js"})
        wheel(Path(temp, "wheel"))
    (DIST / "protocol.json").write_bytes(subprocess.check_output([BINARY, "schema"]))


if __name__ == "__main__":
    main()
