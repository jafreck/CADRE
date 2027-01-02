"""Install only packed artifacts in a new project outside the source tree."""
import argparse
import filecmp
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "target/packages"
TOOLS = ROOT / "node/node_modules"


def digest(path: Path) -> str:
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def artifacts() -> tuple[Path, Path, Path, dict]:
    expected = "".join(f"{digest(path)}  {path.name}\n" for path in sorted(DIST.iterdir()) if path.name != "SHA256SUMS")
    assert (DIST / "SHA256SUMS").read_text() == expected, "Package checksum mismatch"
    build = json.loads((DIST / "provenance.json").read_text())
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    assert build["version"] == version
    sdk, = DIST.glob("cadre-dev-sdk-*.tgz")
    runtime, = DIST.glob("cadre-dev-runtime-*.tgz")
    wheel, = DIST.glob("cadre_dev-*.whl")
    assert sdk.name == f"cadre-dev-sdk-{version}.tgz"
    assert runtime.name == f"cadre-dev-runtime-{build['target']}-{version}.tgz"
    assert wheel.name == f"cadre_dev-{build['pythonVersion']}-py3-none-{build['wheelTag']}.whl"
    return sdk, runtime, wheel, build


def exercise(app: Path, providers: dict[str, Path | None], *, providers_only: bool, callbacks_only: bool) -> None:
    env = os.environ.copy()
    for name in ("CADRE_RUNTIME", "PYTHONPATH", "PYTHONHOME", "VIRTUAL_ENV", "NODE_PATH", "NODE_OPTIONS"):
        env.pop(name, None)
    env["PYTHONNOUSERSITE"] = "1"
    env["UV_LINK_MODE"] = "copy"
    env["PYTHONUTF8"] = "1"

    def run(*args: str | Path) -> str:
        result = subprocess.run(args, cwd=app, env=env, timeout=150, encoding="utf-8", stdout=subprocess.PIPE)
        if result.returncode:
            print(result.stdout, file=sys.stderr)
            result.check_returncode()
        return result.stdout

    def reject(message: str, *args: str | Path, **extra: str) -> None:
        result = subprocess.run(args, cwd=app, env={**env, **extra}, timeout=10, encoding="utf-8", capture_output=True)
        assert result.returncode != 0 and not result.stdout and message in result.stderr, result

    sdk, runtime, wheel, build = artifacts()
    target = build["target"]
    version = build["version"]
    executable = "cadre-runtime.exe" if os.name == "nt" else "cadre-runtime"
    (app / "package.json").write_text('{"private":true,"type":"module"}')
    run(shutil.which("npm") or "npm", "install", "--ignore-scripts", "--offline", "--no-audit", "--no-fund", sdk, runtime)
    run("uv", "venv", "--offline", "--python", sys.executable, ".venv")
    python = app / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    run("uv", "pip", "install", "--offline", "--no-index", "--python", python, wheel)
    py_sdk = Path(run(python, "-c", "import cadre; print(cadre.__file__)").strip()).parent
    assert py_sdk.resolve().is_relative_to(app / ".venv")
    assert run(python, "-c", "import importlib.metadata as m; print(m.version('cadre-dev'))").strip() == build["pythonVersion"]
    assert run(python, "-c", "import cadre; print(cadre._PROTOCOL)").strip() == str(build["protocolVersion"])
    node = app / "node_modules/@cadre-dev"
    node_sdk = node / "sdk"
    node_runtime = node / f"runtime-{target}" / executable
    py_runtime = py_sdk / executable
    assert node_sdk.resolve().is_relative_to(node) and node_runtime.resolve().is_relative_to(node)
    manifest = json.loads((node_sdk / "package.json").read_text())
    assert manifest["version"] == version
    assert manifest["optionalDependencies"] == {
        f"@cadre-dev/runtime-{name}": version for name in ("linux-x64-gnu", "darwin-x64", "darwin-arm64", "win32-x64")
    }
    assert not any(key in manifest for key in ("scripts", "dependencies", "os", "cpu", "libc"))
    native = json.loads((node_runtime.parent / "package.json").read_text())
    system, cpu, *_ = target.split("-")
    assert native["version"] == version and native["os"] == [system] and native["cpu"] == [cpu]
    assert native.get("libc") == (["glibc"] if system == "linux" else None)
    for package in (node_sdk, node_runtime.parent):
        assert (package / "README.md").is_file() and (package / "LICENSE").is_file()
    # The provider job receives just the artifacts checked by the build job.
    if not providers_only:
        assert filecmp.cmp(node_runtime, ROOT / "target/release" / executable, shallow=False)
    assert filecmp.cmp(node_runtime, py_runtime, shallow=False)
    assert digest(node_runtime) == build["runtimeSha256"]
    for installed in (node_runtime, py_runtime):
        assert os.access(installed, os.X_OK)
        assert run(installed, "schema") == (DIST / "protocol.json").read_text()
        assert run(installed, "--version").strip() == f"cadre-runtime {version}"
    print("Both installed executables match:", run(node_runtime, "--version").strip())

    # Never copy SDK sources, the local package link or a development binary.
    scenarios = Path("tests/integration")
    ignored = ["__pycache__", "node_modules", ".venv"]
    if system != "linux":
        ignored.append("native_pipe.py")  # Linux-only F_SETPIPE_SZ and rlimit fault injection.
    for folder in (scenarios, Path("tests/fixtures"), Path("examples")):
        shutil.copytree(ROOT / folder, app / folder, ignore=shutil.ignore_patterns(*ignored))
    for helper in ("transcript.py", "workspace.py", "baseline.py"):
        shutil.copy(ROOT / "tests" / helper, app / "tests")
    qualify = (python, "-m", "tests.integration.native.qualify")
    for name, tool in providers.items():
        if tool is not None:
            print(run(*qualify, name, tool.resolve(strict=True)), end="")
    if providers_only:
        return

    (app / "target").mkdir()
    callbacks = ("sdk-parity", "scheduling", "control-flow")
    folders = [app / scenarios / name for name in callbacks] if callbacks_only else list((app / scenarios).glob("*/"))
    run("node", TOOLS / "typescript/bin/tsc", "--noEmit", "--strict", "--target", "esnext", "--module", "nodenext",
        "--allowImportingTsExtensions", "--typeRoots", TOOLS / "@types", "--types", "node",
        *sorted(file for folder in folders for file in folder.glob("*.ts")))
    run("node", TOOLS / "pyright/index.js", "--pythonpath", python, *folders,
        "examples/python/word_count.py" if callbacks_only else "examples/python")

    assert run("node", "examples/node/word-count.mjs") == run(python, "examples/python/word_count.py") == "5\n"
    for name in callbacks:
        folder = scenarios / name
        trace = run("node", folder / f"{name}.ts")
        assert trace == run(python, folder / (name.replace("-", "_") + ".py"))
        if name == "sdk-parity":
            assert trace == (app / folder / "sdk-parity.txt").read_text()
        print(trace, end="")
    parity = scenarios / "sdk-parity"
    # Both SDKs launch <runtime> serve. Using Python as <runtime> works without Unix shebang dispatch.
    shutil.copy(app / "tests/fixtures/peer.py", app / "serve")
    for command, binary in ((("node", parity / "sdk-parity.ts"), node_runtime),
                            ((python, parity / "sdk_parity.py"), py_runtime)):
        reject("Incompatible runtime", *command, python, CADRE_TEST_BAD_VERSION="1")
        reject("Incompatible runtime", *command, python, CADRE_TEST_NO_CONTROLS="1")
        reject("absolute runtime path", *command, "cadre-runtime")
        moved = binary.rename(app / executable)
        try:
            reject("absolute runtime path", *command)
            assert run(*command, moved) == (app / parity / "sdk-parity.txt").read_text()
        finally:
            moved.rename(binary)

    js = ("node", "--input-type=module", "-e")
    open_node = 'import { Session } from "@cadre-dev/sdk"; await using s = await Session.open();'
    open_py = "from cadre import Session; Session()"
    metadata = node_runtime.parent / "package.json"
    original = metadata.read_bytes()
    try:
        metadata.write_text(json.dumps({**native, "version": "0.0.0-invalid"}))
        reject(f"runtime-{target}@{version}", *js, open_node)
    finally:
        metadata.write_bytes(original)
    reject("Unsupported Cadre runtime", *js, 'Object.defineProperty(process, "arch", { value: "ia32" });' + open_node)
    reject("Unsupported Cadre runtime", python, "-c", "import platform; platform.machine = lambda: 'i386';" + open_py)
    if system == "linux":
        reject("glibc 2.39", *js, 'process.report.getReport = () => ({header:{glibcVersionRuntime:"2.38"}});' + open_node)
        reject("glibc 2.39", python, "-c", "import os; os.confstr = lambda _: 'glibc 2.38';" + open_py)
    error = "INVALID_POLICY"
    reject(error, *js, 'import { Session } from "@cadre-dev/sdk"; import { resolve } from "node:path";'
           'await using s = await Session.open({policy:{root:resolve("missing-root")}});')
    reject(error, python, "-c", "import asyncio, os; from cadre import Session; "
           "asyncio.run(Session(policy={'root':os.path.abspath('missing-root')}).__aenter__())")
    if callbacks_only:
        print("Installed callback smoke tests passed; confinement and release qualification not tested.")
        return
    peer = ROOT / "target/release/examples" / ("native-peer.exe" if os.name == "nt" else "native-peer")
    print(run(python, "-m", "tests.integration.native.desktop", peer), end="")
    if system == "linux":
        # These fixtures use /proc, flock, shebangs and mount-namespace paths.
        native_trace = run("node", scenarios / "native/native.ts")
        assert native_trace == run(python, scenarios / "native/native.py")
        print(native_trace, end="")
        for test in ("factory", "migration"):
            print(run(python, "-m", f"tests.integration.{test}.test_{test}"), end="")
        print(run(python, "tests/baseline.py"), end="")
        print(run(*qualify, "fixture", app / "tests/fixtures/acp_peer.py"), end="")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--copilot", type=Path)
    parser.add_argument("--agy", type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--providers-only", action="store_true",
                       help="qualify both providers against staged packages without a local build")
    modes.add_argument("--callbacks-only", action="store_true", help="installation smoke test, not native qualification")
    args = parser.parse_args()
    if args.providers_only and not (args.copilot and args.agy):
        parser.error("--providers-only requires both --copilot and --agy")
    with tempfile.TemporaryDirectory(prefix="cadre install λ-") as directory:
        exercise(Path(directory).resolve(), {"copilot": args.copilot, "agy": args.agy},
                 providers_only=args.providers_only, callbacks_only=args.callbacks_only)
