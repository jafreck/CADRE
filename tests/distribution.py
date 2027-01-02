"""Install only packed artifacts in a new project outside the source tree."""
import argparse
import filecmp
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DIST = ROOT / "target/packages"
TOOLS = ROOT / "node/node_modules"


def exercise(app: Path, providers: dict[str, Path | None], *, providers_only: bool) -> None:
    env = os.environ.copy()
    for name in ("CADRE_RUNTIME", "PYTHONPATH", "PYTHONHOME", "VIRTUAL_ENV", "NODE_PATH", "NODE_OPTIONS"):
        env.pop(name, None)
    env["PYTHONNOUSERSITE"] = "1"

    def run(*args: str | Path) -> str:
        result = subprocess.run(args, cwd=app, env=env, timeout=150, text=True, stdout=subprocess.PIPE)
        if result.returncode:
            print(result.stdout, file=sys.stderr)
            result.check_returncode()
        return result.stdout

    sdk, = DIST.glob("cadre-dev-sdk-*.tgz")
    runtime, = DIST.glob("cadre-dev-runtime-linux-x64-gnu-*.tgz")
    wheel, = DIST.glob("cadre_dev-*-py3-none-manylinux_2_39_x86_64.whl")
    (app / "package.json").write_text('{"private":true,"type":"module"}')
    run("npm", "install", "--ignore-scripts", "--offline", "--no-audit", "--no-fund", sdk, runtime)
    run("uv", "venv", "--offline", "--python", sys.executable, ".venv")
    python = app / ".venv/bin/python"
    run("uv", "pip", "install", "--offline", "--no-index", "--python", python, wheel)
    py_sdk = Path(run(python, "-c", "import cadre; print(cadre.__file__)").strip()).parent
    assert py_sdk.is_relative_to(app / ".venv")
    node_runtime = app / "node_modules/@cadre-dev/runtime-linux-x64-gnu/cadre-runtime"
    py_runtime = py_sdk / "cadre-runtime"
    # The provider job receives just the artifacts checked by the build job.
    if not providers_only:
        assert filecmp.cmp(node_runtime, ROOT / "target/release/cadre-runtime", shallow=False)
    assert filecmp.cmp(node_runtime, py_runtime, shallow=False)
    for installed in (node_runtime, py_runtime):
        assert os.access(installed, os.X_OK)
        assert run(installed, "schema") == (DIST / "protocol.json").read_text()
    print("Both installed executables match:", run(node_runtime, "--version").strip())

    # Never copy SDK sources, the local package link or a development binary.
    scenarios = Path("tests/integration")
    for folder in (scenarios, Path("tests/fixtures"), Path("examples")):
        shutil.copytree(ROOT / folder, app / folder, ignore=shutil.ignore_patterns("__pycache__"))
    for helper in ("transcript.py", "workspace.py", "baseline.py"):
        shutil.copy(ROOT / "tests" / helper, app / "tests")
    qualify = (python, "-m", "tests.integration.native.qualify")
    for name, tool in providers.items():
        if tool is not None:
            print(run(*qualify, name, tool.resolve(strict=True)), end="")
    if providers_only:
        return

    (app / "target").mkdir()
    run(TOOLS / ".bin/tsc", "--noEmit", "--strict", "--target", "esnext", "--module", "nodenext",
        "--allowImportingTsExtensions", "--typeRoots", TOOLS / "@types", "--types", "node",
        *sorted((app / scenarios).glob("*/*.ts")))
    run(TOOLS / ".bin/pyright", "--pythonpath", python, scenarios, "examples/python")

    assert run("node", "examples/node/word-count.mjs") == run(python, "examples/python/word_count.py") == "5\n"
    for name in ("sdk-parity", "scheduling", "native"):
        folder = scenarios / name
        node = run("node", folder / f"{name}.ts")
        assert node == run(python, folder / (name.replace("-", "_") + ".py"))
        if name == "sdk-parity":
            assert node == (app / folder / "sdk-parity.txt").read_text()
        print(node, end="")
    parity = scenarios / "sdk-parity"
    for command in (("node", parity / "sdk-parity.ts"), (python, parity / "sdk_parity.py")):
        bad = subprocess.run([*command, app / "tests/fixtures/peer.py"], cwd=app, env={**env, "CADRE_TEST_BAD_VERSION": "1"},
                             timeout=10, text=True, capture_output=True)
        assert bad.returncode != 0 and not bad.stdout and "Incompatible runtime" in bad.stderr, bad
    for test in ("factory", "migration"):
        print(run(python, "-m", f"tests.integration.{test}.test_{test}"), end="")
    print(run(python, "tests/baseline.py"), end="")
    print(run(*qualify, "fixture", app / "tests/fixtures/acp_peer.py"), end="")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--copilot", type=Path)
    parser.add_argument("--agy", type=Path)
    parser.add_argument("--providers-only", action="store_true",
                        help="qualify both providers against staged packages without a local build")
    args = parser.parse_args()
    if args.providers_only and not (args.copilot and args.agy):
        parser.error("--providers-only requires both --copilot and --agy")
    with tempfile.TemporaryDirectory(prefix="cadre-install-") as directory:
        exercise(Path(directory), {"copilot": args.copilot, "agy": args.agy}, providers_only=args.providers_only)
