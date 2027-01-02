"""Stage unqualified packages from one native release build. Never cross-tag binaries."""
import argparse
import asyncio
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/release" / ("cadre-runtime.exe" if os.name == "nt" else "cadre-runtime")
DIST = ROOT / "target/packages"
CARGO = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
VERSION = CARGO["version"]
SDK = json.loads((ROOT / "node/package.json").read_text())["name"]
REPOSITORY = "https://github.com/jafreck/CADRE"
TARGETS = ("linux-x64-gnu", "darwin-x64", "darwin-arm64", "win32-x64")


def python_version(version: str) -> str:
    number = r"(?:0|[1-9]\d*)"
    match = re.fullmatch(fr"({number}\.{number}\.{number})(?:-(alpha|beta|rc)\.({number}))?", version)
    if not match:
        raise ValueError(f"Expected X.Y.Z or X.Y.Z-(alpha|beta|rc).N, got {version}")
    base, stage, serial = match.groups()
    return base + ({"alpha": "a", "beta": "b", "rc": "rc"}[stage] + serial if stage else "")


def output(*args: str | Path) -> str:
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def platform_tag(target: str) -> str:
    if target == "linux-x64-gnu":
        with BINARY.open("rb") as binary:
            header = binary.read(20)
        if header[:6] != b"\x7fELF\x02\x01" or header[18:20] != b"\x3e\x00":
            raise SystemExit("Expected an x86-64 Linux executable")
        versions = output("readelf", "--version-info", BINARY)
        required = max((int(m), int(n)) for m, n in re.findall(r"GLIBC_(\d+)\.(\d+)", versions))
        if required > (2, 39):
            raise SystemExit(f"Runtime requires glibc {required}, newer than the candidate platform tag")
        return "manylinux_2_39_x86_64"
    if target == "win32-x64":
        with BINARY.open("rb") as binary:
            binary.seek(0x3c)
            binary.seek(int.from_bytes(binary.read(4), "little"))
            if binary.read(6) != b"PE\0\0\x64\x86":
                raise SystemExit("Expected an x86-64 Windows executable")
        return "win_amd64"
    if target in ("darwin-arm64", "darwin-x64"):
        arch = "arm64" if target == "darwin-arm64" else "x86_64"
        if output("lipo", "-archs", BINARY) != arch:
            raise SystemExit(f"Expected a native {arch} macOS executable")
        # Tag no earlier than the host under test, not Rust's theoretical deployment minimum.
        major = int(platform.mac_ver()[0].split(".")[0])
        if major < 11:
            raise SystemExit("macOS builds require macOS 11 or newer")
        return f"macosx_{major}_0_{arch}"
    raise SystemExit(f"Unsupported packaging target: {target}")


async def check_runtime() -> None:
    from cadre import Session

    if output(BINARY, "--version") != f"cadre-runtime {VERSION}":
        raise SystemExit("Release executable version does not match Cargo.toml")
    # Use the actual SDK handshakes: a matching protocol number alone isn't sufficient.
    async with Session(runtime=str(BINARY)):
        pass
    output("node", "--input-type=module", "-e", 'import { Session } from "./node/dist/src/cadre.js";'
           'await using session = await Session.open({runtime:process.argv[1]});', BINARY)


def npm(directory: Path, dist: Path, name: str, description: str, **properties: object) -> None:
    manifest = {"name": name, "version": VERSION, "license": CARGO["license"], "description": description,
                "repository": {"type": "git", "url": f"git+{REPOSITORY}.git"}, **properties}
    (directory / "package.json").write_text(json.dumps(manifest, indent=2) + "\n", newline="\n")
    for file in ("README.md", "LICENSE"):
        (directory / file).write_text((ROOT / file).read_text(encoding="utf-8"), encoding="utf-8", newline="\n")
    subprocess.run([shutil.which("npm") or "npm", "pack", "--silent", "--ignore-scripts", "--pack-destination", dist],
                   cwd=directory, check=True)


def node_packages(temp: Path, dist: Path, target: str) -> None:
    runtime, sdk = temp / "runtime", temp / "sdk"
    runtime.mkdir()
    sdk.mkdir()
    shutil.copy(BINARY, runtime)
    system, cpu, *_ = target.split("-")
    npm(runtime, dist, f"@cadre-dev/runtime-{target}", f"Cadre workflow runtime for {target}",
        os=[system], cpu=[cpu], exports={".": f"./{BINARY.name}", "./package.json": "./package.json"},
        **({"libc": ["glibc"]} if system == "linux" else {}))
    source = ROOT / "node/src"
    for module in source.rglob("*.ts"):
        for ext in ("js", "d.ts"):
            file = module.relative_to(source).with_suffix(f".{ext}")
            compiled = ROOT / "node/dist/src" / file
            (sdk / file).parent.mkdir(parents=True, exist_ok=True)
            (sdk / file).write_text(compiled.read_text(encoding="utf-8"), encoding="utf-8", newline="\n")
    npm(sdk, dist, SDK, "Cadre workflow SDK for Node.js", type="module", engines={"node": ">=26"},
        optionalDependencies={f"@cadre-dev/runtime-{platform}": VERSION for platform in TARGETS},
        exports={"types": "./cadre.d.ts", "default": "./cadre.js"})


def wheel(directory: Path, dist: Path, target: str, tag: str, version: str) -> None:
    package = directory / "cadre"
    package.mkdir(parents=True)
    source = ROOT / "python/cadre"
    for module in (*source.rglob("*.py"), source / "py.typed"):
        file = package / module.relative_to(source)
        file.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(module, file)
    shutil.copy(BINARY, package)
    (package / "runtime-target").write_text(target)
    info = directory / f"cadre_dev-{version}.dist-info"
    (info / "licenses").mkdir(parents=True)
    shutil.copy(ROOT / "LICENSE", info / "licenses")
    (info / "METADATA").write_text(
        f"Metadata-Version: 2.4\nName: cadre-dev\nVersion: {version}\n"
        f"Summary: Cadre workflow SDK and runtime\nLicense-Expression: {CARGO['license']}\nLicense-File: LICENSE\n"
        f"Requires-Python: >=3.12\nProject-URL: Repository, {REPOSITORY}\nDescription-Content-Type: text/markdown\n\n"
        + (ROOT / "README.md").read_text(encoding="utf-8"), encoding="utf-8", newline="\n"
    )
    (info / "WHEEL").write_text(f"Wheel-Version: 1.0\nRoot-Is-Purelib: false\nTag: py3-none-{tag}\n", newline="\n")
    subprocess.run(["uvx", "--from", "wheel==0.46.3", "wheel", "pack", directory, "-d", dist], check=True)


def digest(path: Path) -> str:
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", help="check v<Cargo version> (also checked automatically on GitHub tag builds)")
    args = parser.parse_args()
    ref = os.environ.get("GITHUB_REF", "")
    for tag in (args.tag, ref.removeprefix("refs/tags/") if ref.startswith("refs/tags/") else None):
        if tag is not None and tag != f"v{VERSION}":
            parser.error(f"Tag {tag} does not match Cargo.toml (expected v{VERSION})")
    version = python_version(VERSION)
    sys.path.insert(0, str(ROOT / "python"))
    from cadre import _PROTOCOL
    from cadre.runtime import _target

    target = _target()
    wheel_tag = platform_tag(target)
    asyncio.run(check_runtime())
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as directory:
        temp = Path(directory)
        dist = temp / "packages"
        dist.mkdir()
        node_packages(temp, dist, target)
        wheel(temp / "wheel", dist, target, wheel_tag, version)
        (dist / "protocol.json").write_bytes(subprocess.check_output([BINARY, "schema"]))
        provenance = {
            "qualified": False, "target": target, "wheelTag": wheel_tag, "version": VERSION, "pythonVersion": version,
            "protocolVersion": _PROTOCOL, "runtimeSha256": digest(BINARY), "commit": output("git", "rev-parse", "HEAD"),
            "dirty": bool(output("git", "status", "--porcelain")), "host": platform.platform(),
            "rustc": output("rustc", "--version"), "node": output("node", "--version"), "python": platform.python_version(),
        }
        (dist / "provenance.json").write_text(json.dumps(provenance, indent=2) + "\n", newline="\n")
        checksums = "".join(f"{digest(path)}  {path.name}\n" for path in sorted(dist.iterdir()))
        (dist / "SHA256SUMS").write_text(checksums, newline="\n")
        if DIST.exists():
            DIST.rename(temp / "previous")
        dist.rename(DIST)


if __name__ == "__main__":
    main()
