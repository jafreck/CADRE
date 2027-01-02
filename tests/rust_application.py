"""Build a standalone application from the public crate, without a runtime executable."""
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        app = Path(directory)
        (app / "src").mkdir()
        shutil.copy(ROOT / "examples/rust/word_count.rs", app / "src/main.rs")
        shutil.copy(ROOT / "Cargo.lock", app)
        (app / "Cargo.toml").write_text(f"""\
[package]
name = "cadre-consumer"
version = "0.0.0"
edition = "2024"

[dependencies]
cadre = {{ path = {json.dumps((ROOT / "rust").as_posix())} }}
tokio = {{ version = "1", features = ["macros", "rt"] }}
""", encoding="utf-8")
        env = dict(os.environ, CARGO_TARGET_DIR=str(ROOT / "target"), CADRE_RUNTIME="no-executable")
        output = subprocess.check_output(["cargo", "run", "--offline", "--quiet"], cwd=app, env=env, text=True)
        assert output == "5\n", output
