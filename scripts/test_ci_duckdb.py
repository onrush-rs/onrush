"""Check the prebuilt library and feature selection without network access."""
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import ci_duckdb


class DuckDBTests(unittest.TestCase):
    def test_only_the_two_native_build_flags_are_omitted(self):
        packages = [
            {"name": "blog", "features": ["duckdb", "duckdb-linked", "postgres"]},
            {"name": "onrush", "features": ["duckdb", "duckdb-linked", "alert-history"]},
            {"name": "other", "features": ["duckdb", "new"]},
        ]
        for workspace in (False, True):
            with self.subTest(workspace=workspace):
                actual = ci_duckdb.selected_features(packages, workspace=workspace)
                expected = {"onrush/alert-history", "onrush/duckdb-linked"}
                if workspace:
                    expected.update({"blog/duckdb-linked", "blog/postgres", "other/duckdb", "other/new"})
                self.assertEqual(set(actual.split(",")), expected)

    def test_version_matches_both_crates_in_the_lockfile(self):
        lock = tomllib.loads((Path(__file__).resolve().parents[1] / "Cargo.lock").read_text())
        ci_duckdb.check_version(lock)
        for package in lock["package"]:
            if package["name"] == "libduckdb-sys":
                package["version"] = "1.99999.0"
        with self.assertRaises(ValueError):
            ci_duckdb.check_version(lock)

    def test_checksum_is_checked_before_extracting_anything(self):
        with tempfile.TemporaryDirectory() as tmp, patch("ci_duckdb.subprocess.run"):
            directory = Path(tmp)
            (directory / "duckdb.zip").write_bytes(b"unexpected response")
            with self.assertRaisesRegex(ValueError, "checksum"):
                ci_duckdb.install(directory)
            self.assertFalse((directory / "libduckdb.so").exists())
