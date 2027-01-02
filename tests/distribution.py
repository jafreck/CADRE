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


def exercise(app: Path, providers: dict[str, Path | None]) -> None:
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
    for installed in (node_runtime, py_sdk / "cadre-runtime"):
        assert os.access(installed, os.X_OK) and filecmp.cmp(installed, ROOT / "target/release/cadre-runtime", shallow=False)
        assert run(installed, "schema") == (DIST / "protocol.json").read_text()
    print("Both installed executables match:", run(node_runtime, "--version").strip())

    # Copy the original applications, never an SDK source directory or dev binary.
    for folder, names in {
        "node": "review-a.ts review-d.ts native.ts factory.ts migration.ts fixture.ts qualify.ts",
        "python": "review_a.py review_d.py native.py factory.py migration.py fixture.py",
        "tests": "factory.py migration.py workspace.py store.sql offline_check.py oracle.py acp_peer.py "
                 "work-plan.json role-schemas.json peer.py qualify.py transcript.py baseline.py",
    }.items():
        (app / folder).mkdir()
        for name in names.split():
            shutil.copy(ROOT / folder / name, app / folder)
    (app / "target").mkdir()
    run(TOOLS / ".bin/tsc", "--noEmit", "--strict", "--target", "esnext", "--module", "nodenext",
        "--allowImportingTsExtensions", "--typeRoots", TOOLS / "@types", "--types", "node",
        *sorted((app / "node").glob("*.ts")))
    run(TOOLS / ".bin/pyright", "--pythonpath", python, "python")

    for name in ("review-a", "review-d", "native"):
        node = run("node", f"node/{name}.ts")
        assert node == run(python, "python/" + name.replace("-", "_") + ".py")
        if name == "review-a":
            assert node == (ROOT / "tests/review-a.txt").read_text()
        print(node, end="")
    for command in (("node", "node/review-a.ts"), (python, "python/review_a.py")):
        bad = subprocess.run([*command, app / "tests/peer.py"], cwd=app, env={**env, "CADRE_TEST_BAD_VERSION": "1"},
                             timeout=10, text=True, capture_output=True)
        assert bad.returncode != 0 and not bad.stdout and "Incompatible runtime" in bad.stderr, bad
    for test in ("factory", "migration"):
        print(run(python, f"tests/{test}.py"), end="")
    print(run(python, "tests/baseline.py"), end="")
    for name, tool in {"fixture": app / "tests/acp_peer.py", **providers}.items():
        if tool is not None:
            print(run(python, "tests/qualify.py", name, tool.resolve(strict=True)), end="")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--copilot", type=Path)
    parser.add_argument("--agy", type=Path)
    with tempfile.TemporaryDirectory(prefix="cadre-install-") as directory:
        exercise(Path(directory), vars(parser.parse_args()))
