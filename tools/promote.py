"""Check the complete native artifact set before any registry writes."""
import argparse
import base64
import hashlib
import json
import os
import subprocess
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import urlopen

from tools.package import ROOT, SDK, TARGETS, VERSION, digest, output, python_version


def collect(directory: Path, commit: str) -> tuple[dict[str, Path], list[Path]]:
    packages: dict[str, Path] = {}
    wheels: list[Path] = []
    common: dict[str, str] = {}
    for target in TARGETS:
        folder = directory / f"cadre-{target}"
        meta = folder / "provenance.json"
        build = json.loads(meta.read_bytes())
        if (build["target"] != target or build["version"] != VERSION or build["commit"] != commit
                or build["dirty"] is not False or build["pythonVersion"] != python_version(VERSION)):
            raise ValueError(f"Unexpected build provenance: {meta}")
        sdk = folder / f"cadre-dev-sdk-{VERSION}.tgz"
        runtime = folder / f"cadre-dev-runtime-{target}-{VERSION}.tgz"
        wheel = folder / f"cadre_dev-{python_version(VERSION)}-py3-none-{build['wheelTag']}.whl"
        schema = folder / "protocol.json"
        checks = folder / "SHA256SUMS"
        files = {sdk, runtime, wheel, schema, meta}
        if wheel.parent != folder or set(folder.iterdir()) != files | {checks}:
            raise ValueError(f"Unexpected release files in {folder}")
        if checks.read_text() != "".join(f"{digest(path)}  {path.name}\n" for path in sorted(files)):
            raise ValueError(f"Checksum mismatch: {target}")
        for path in (sdk, schema):
            checksum = digest(path)
            if common.setdefault(path.name, checksum) != checksum:
                raise ValueError(f"Platform-dependent {path.name}: {target}")
        packages[f"@cadre-dev/runtime-{target}"] = runtime
        wheels.append(wheel)
    if len({wheel.name for wheel in wheels}) != len(TARGETS):
        raise ValueError("Duplicate wheel platform tags")
    packages[SDK] = directory / "cadre-linux-x64-gnu" / f"cadre-dev-sdk-{VERSION}.tgz"
    return packages, wheels


def metadata(url: str) -> dict | None:
    try:
        with urlopen(url, timeout=20) as response:
            return json.load(response)
    except HTTPError as exc:
        if exc.code != 404:
            raise
        return None


def publish(packages: dict[str, Path], wheels: list[Path]) -> None:
    # Preflight every existing file before resuming a partial publication.
    pending = []
    for name, path in packages.items():
        existing = metadata(f"https://registry.npmjs.org/{name.replace('/', '%2F')}/{VERSION}")
        if existing is None:
            pending.append(path)
        else:
            integrity = "sha512-" + base64.b64encode(hashlib.sha512(path.read_bytes()).digest()).decode()
            if existing["dist"]["integrity"] != integrity:
                raise ValueError(f"Different bytes already published for {name}@{VERSION}")
    pypi = metadata(f"https://pypi.org/pypi/cadre-dev/{python_version(VERSION)}/json")
    published = {entry["filename"]: entry["digests"]["sha256"] for entry in pypi["urls"]} if pypi else {}
    for path in wheels:
        if path.name in published and published[path.name] != digest(path):
            raise ValueError(f"Different bytes already published for {path.name}")
    for path in pending:
        subprocess.run(["npm", "publish", path, "--ignore-scripts", "--access", "public", "--provenance",
                        "--tag", "next" if "-" in VERSION else "latest"], check=True)
    missing = [path for path in wheels if path.name not in published]
    if missing:
        subprocess.run(["uv", "publish", "--trusted-publishing", "always", *missing], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--publish", action="store_true", help="promote a protected, approved GitHub Actions tag")
    args = parser.parse_args()
    revision = output("git", "rev-parse", "HEAD")
    archives, distributions = collect(ROOT / "target/promotion", revision)
    if args.publish:
        if (os.environ.get("GITHUB_REF") != f"refs/tags/v{VERSION}" or os.environ.get("GITHUB_SHA") != revision
                or os.environ.get("GITHUB_REF_PROTECTED") != "true" or os.environ.get("GITHUB_ACTIONS") != "true"):
            parser.error("Expected an approved, protected release tag")
        publish(archives, distributions)
    else:
        print("Verified", *archives.values(), *distributions, sep="\n")
