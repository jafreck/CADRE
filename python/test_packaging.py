import base64
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from tools import package, promote


class PackageVersionTests(unittest.TestCase):
    def test_prereleases_use_canonical_wheel_versions(self) -> None:
        for cargo, python in (("0.1.0", "0.1.0"), ("0.1.0-rc.1", "0.1.0rc1"),
                              ("1.2.3-alpha.0", "1.2.3a0"), ("1.2.3-beta.15", "1.2.3b15")):
            with self.subTest(cargo=cargo):
                self.assertEqual(package.python_version(cargo), python)

    def test_unsupported_versions_are_not_silently_retagged(self) -> None:
        for cargo in ("0.1.0-rc.01", "0.1.0-rc1", "0.1.0+local", "1.2"):
            with self.subTest(cargo=cargo), self.assertRaises(ValueError):
                package.python_version(cargo)

    def test_explicit_tag_cannot_mask_a_mismatched_ci_tag(self) -> None:
        result = subprocess.run([sys.executable, package.__file__, "--tag", f"v{package.VERSION}"],
                                env={**os.environ, "GITHUB_REF": "refs/tags/v0.0.0-invalid"},
                                text=True, capture_output=True, timeout=10)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match Cargo.toml", result.stderr)


class PromotionTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        for target in package.TARGETS:
            folder = self.directory / f"cadre-{target}"
            folder.mkdir()
            version = package.VERSION
            python = package.python_version(version)
            (folder / "provenance.json").write_text(json.dumps({
                "target": target, "version": version, "pythonVersion": python,
                "commit": "revision", "dirty": False, "wheelTag": target,
            }))
            (folder / "protocol.json").write_text("{}")
            (folder / f"cadre-dev-sdk-{version}.tgz").write_bytes(b"sdk")
            (folder / f"cadre-dev-runtime-{target}-{version}.tgz").write_bytes(target.encode())
            (folder / f"cadre_dev-{python}-py3-none-{target}.whl").write_bytes(target.encode())
            (folder / "SHA256SUMS").write_text("".join(
                f"{package.digest(path)}  {path.name}\n" for path in sorted(folder.iterdir())))

    def test_wrong_revision_or_tampered_file_blocks_promotion(self) -> None:
        with self.assertRaisesRegex(ValueError, "provenance"):
            promote.collect(self.directory, "another")
        (self.directory / "cadre-win32-x64/protocol.json").write_text("changed")
        with self.assertRaisesRegex(ValueError, "Checksum"):
            promote.collect(self.directory, "revision")

    def test_partial_rerun_skips_only_matching_archives_and_publishes_sdk_last(self) -> None:
        packages, wheels = promote.collect(self.directory, "revision")
        first, *rest = packages.values()
        integrity = "sha512-" + base64.b64encode(hashlib.sha512(first.read_bytes()).digest()).decode()
        existing = {"dist": {"integrity": integrity}}
        pypi = {"urls": [{"filename": wheels[0].name, "digests": {"sha256": package.digest(wheels[0])}}]}
        with patch.object(promote, "metadata", side_effect=[existing, *[None for _ in rest], pypi]), \
                patch.object(subprocess, "run") as run:
            promote.publish(packages, wheels)
            self.assertEqual([call.args[0][2] for call in run.call_args_list[:-1]], rest)
            self.assertEqual(rest[-1], packages[package.SDK])
            self.assertEqual(run.call_args.args[0][4:], wheels[1:])
        with patch.object(promote, "metadata", return_value={"dist": {"integrity": "different"}}), \
                patch.object(subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "Different bytes"):
                promote.publish(packages, wheels)
            run.assert_not_called()
