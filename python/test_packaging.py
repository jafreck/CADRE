import os
import subprocess
import sys
import unittest

from tools import package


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
