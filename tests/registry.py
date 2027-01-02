"""Smoke-test public installs in a fresh project, without development overrides."""
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from tools.package import ROOT, SDK, VERSION, python_version


def main() -> None:
    env = dict(os.environ)
    for name in ("CADRE_RUNTIME", "PYTHONPATH", "PYTHONHOME", "VIRTUAL_ENV", "NODE_PATH", "NODE_OPTIONS"):
        env.pop(name, None)
    with tempfile.TemporaryDirectory() as directory:
        app = Path(directory)
        for source in (ROOT / "tests/integration/control-flow").glob("*.*"):
            shutil.copy(source, app)
        (app / "package.json").write_text('{"private":true,"type":"module"}')
        subprocess.run([shutil.which("npm") or "npm", "install", "--ignore-scripts", "--include=optional",
                        f"{SDK}@{VERSION}"], cwd=app, env=env, check=True)
        subprocess.run(["uv", "venv", "--python", sys.executable], cwd=app, env=env, check=True)
        python = app / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        subprocess.run(["uv", "pip", "install", "--python", python, "--only-binary", ":all:",
                        f"cadre-dev=={python_version(VERSION)}"], cwd=app, env=env, check=True)
        node = subprocess.check_output(["node", "control-flow.ts"], cwd=app, env=env, text=True, timeout=60)
        trace = subprocess.check_output([python, "control_flow.py"], cwd=app, env=env, text=True, timeout=60)
        if node != trace:
            raise RuntimeError("Registry installs produced different traces")
        print(trace, end="")


if __name__ == "__main__":
    main()
