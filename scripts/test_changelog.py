"""Tests for scripts/changelog.py (run: python3 -m unittest discover -s scripts -p 'test_changelog.py')."""
import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import changelog  # noqa: E402

CHANGELOG = """# Changelog

## 0.18.0 (unreleased)

### Breaking

- **Old break.** text

### Changed

- **Old change.** text

## 0.17.0 — 2026-10-13

### Added

- **Released.** text
"""


class Fragments(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name) / "changelog.d"
        self.dir.mkdir()
        self.log = Path(self.tmp.name) / "CHANGELOG.md"
        self.log.write_text(CHANGELOG)

    def tearDown(self):
        self.tmp.cleanup()

    def frag(self, name, text):
        (self.dir / name).write_text(text)

    def run_cmd(self, *args):
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            return changelog.main([*args, "--dir", str(self.dir), "--changelog", str(self.log)])

    def test_collect_appends_to_existing_and_creates_missing_sections_in_order(self):
        self.frag("b4.md", "### Breaking\n\n- **New break (B4).** text\n  continued\n")
        self.frag("x4.md", "### Added\n\n- **New thing (X4).** text\n\n### Changed\n\n- **New change.** text\n")
        self.assertEqual(self.run_cmd("collect"), 0)
        out = self.log.read_text()
        unreleased = out.split("## 0.17.0")[0]
        self.assertIn("- **Old break.** text\n- **New break (B4).** text\n  continued\n\n### Added", unreleased)
        self.assertIn("### Added\n\n- **New thing (X4).** text\n\n### Changed", unreleased)
        self.assertIn("- **Old change.** text\n- **New change.** text\n", unreleased)
        # The released section is untouched and the fragments are gone.
        self.assertTrue(out.endswith("## 0.17.0 — 2026-10-13\n\n### Added\n\n- **Released.** text\n"))
        self.assertEqual(changelog.fragments(self.dir), [])

    def test_a_new_last_section_goes_before_the_next_release(self):
        self.frag("sec.md", "### Security\n\n- **Fix.** text\n")
        self.assertEqual(self.run_cmd("collect"), 0)
        out = self.log.read_text()
        self.assertIn("- **Old change.** text\n\n### Security\n\n- **Fix.** text\n\n## 0.17.0", out)

    def test_dry_run_changes_nothing(self):
        self.frag("a.md", "### Added\n\n- **A.** text\n")
        self.assertEqual(self.run_cmd("collect", "--dry-run"), 0)
        self.assertEqual(self.log.read_text(), CHANGELOG)
        self.assertEqual(len(changelog.fragments(self.dir)), 1)

    def test_check_rejects_bad_fragments(self):
        bad = {
            "nohead.md": "- **A.** text\n",
            "badsec.md": "### Improvements\n\n- **A.** text\n",
            "empty.md": "### Added\n\n",
            "nobullet.md": "### Added\n\nsome prose\n",
            "Upper.md": "### Added\n\n- **A.** text\n",
            "h2.md": "## 0.18.0\n### Added\n\n- **A.** text\n",
        }
        for name, text in bad.items():
            with self.subTest(name=name):
                for f in changelog.fragments(self.dir):
                    f.unlink()
                self.frag(name, text)
                self.assertEqual(self.run_cmd("check"), 1)

    def test_check_accepts_the_readme_and_good_fragments(self):
        (self.dir / "README.md").write_text("# not a fragment\n")
        self.frag("good-one.md", "### Fixed\n\n- **A.** text\n")
        self.assertEqual(self.run_cmd("check"), 0)


if __name__ == "__main__":
    unittest.main()
