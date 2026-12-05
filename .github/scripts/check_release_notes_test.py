"""Tests for check_release_notes.py.

Run: python3 .github/scripts/check_release_notes_test.py
"""
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from check_release_notes import check  # noqa: E402


class CheckTest(unittest.TestCase):
    def dir(self, **files):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        for name, body in files.items():
            with open(os.path.join(d.name, name), "w") as f:
                f.write(body)
        return d.name

    def test_stable_with_notes_passes_for_tag_or_version(self):
        d = self.dir(**{"v0.6.0.md": "## Highlights\n\nIt is faster.\n"})
        self.assertTrue(check("v0.6.0", d))
        self.assertTrue(check("0.6.0", d))

    def test_stable_without_notes_fails(self):
        with self.assertRaises(ValueError) as e:
            check("v0.6.0", self.dir())
        self.assertIn("v0.6.0.md", str(e.exception))

    def test_prerelease_needs_none_but_uses_one(self):
        self.assertFalse(check("v0.6.0-rc.1", self.dir()))
        self.assertTrue(check("v0.6.0-rc.1", self.dir(**{"v0.6.0-rc.1.md": "Try it.\n"})))

    def test_notes_of_another_version_do_not_count(self):
        with self.assertRaises(ValueError):
            check("v0.6.0", self.dir(**{"v0.5.0.md": "old\n"}))

    def test_empty_comment_only_and_todo_fail(self):
        for body in ["", "  \n", "<!-- write me -->\n", "## Highlights\n\nTODO\n"]:
            with self.assertRaises(ValueError, msg=body):
                check("v0.6.0", self.dir(**{"v0.6.0.md": body}))

    def test_oversized_fails(self):
        with self.assertRaises(ValueError):
            check("v0.6.0", self.dir(**{"v0.6.0.md": "x" * 60_001}))

    def test_not_a_version(self):
        with self.assertRaises(ValueError):
            check("main", self.dir())


if __name__ == "__main__":
    unittest.main()
