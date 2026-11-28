from __future__ import annotations

import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
BUILDER = ROOT / "build_pyz.py"
SOURCE_LAUNCHER = ROOT / "spenetctl"


def run(*arguments: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, *arguments], capture_output=True, check=False, text=True
    )


class ZipApplicationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.output = Path(self.temporary.name) / "spenetctl.pyz"
        result = run(str(BUILDER), str(self.output))
        self.assertEqual(0, result.returncode, result.stderr)

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def test_contains_only_the_runtime(self) -> None:
        with zipfile.ZipFile(self.output) as archive:
            names = archive.namelist()
        expected = ["__main__.py"] + [
            source.relative_to(ROOT).as_posix()
            for source in sorted((ROOT / "spenet").rglob("*.py"))
        ]
        self.assertEqual(sorted(expected), sorted(names))
        self.assertFalse(any("tests" in name or "__pycache__" in name for name in names))

    def test_build_is_reproducible_and_executable(self) -> None:
        first = hashlib.sha256(self.output.read_bytes()).digest()
        second_output = Path(self.temporary.name) / "second.pyz"
        result = run(str(BUILDER), str(second_output))
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertEqual(first, hashlib.sha256(second_output.read_bytes()).digest())
        if os.name != "nt":
            self.assertTrue(self.output.stat().st_mode & 0o111)
            direct = subprocess.run(
                [str(self.output), "--version"], capture_output=True, check=False, text=True
            )
            source = run(str(SOURCE_LAUNCHER), "--version")
            self.assertEqual(source.returncode, direct.returncode)
            self.assertEqual(source.stdout, direct.stdout)
            self.assertEqual(source.stderr, direct.stderr)

    def test_user_facing_contract_matches_the_source_launcher(self) -> None:
        invocations = (
            ("--version",),
            ("--help",),
            ("list", "--not-an-option", "--json"),
        )
        for arguments in invocations:
            with self.subTest(arguments=arguments):
                source = run(str(SOURCE_LAUNCHER), *arguments)
                archive = run(str(self.output), *arguments)
                self.assertEqual(source.returncode, archive.returncode)
                self.assertEqual(source.stdout, archive.stdout)
                self.assertEqual(source.stderr, archive.stderr)


if __name__ == "__main__":
    unittest.main()
