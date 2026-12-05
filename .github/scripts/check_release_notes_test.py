"""Tests for check_release_notes.py.

Run: python3 .github/scripts/check_release_notes_test.py
"""
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from check_release_notes import check, load  # noqa: E402

H = "## Wayhouse 0.6.0: faster tunnels\n\n"


class CheckTest(unittest.TestCase):
    def dir(self, **files):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        for name, body in files.items():
            with open(os.path.join(d.name, name), "w") as f:
                f.write(body)
        return d.name

    def test_stable_with_notes_passes_for_tag_or_version(self):
        d = self.dir(**{"v0.6.0.md": H + "## Highlights\n\nIt is faster.\n"})
        self.assertTrue(check("v0.6.0", d))
        self.assertTrue(check("0.6.0", d))

    def test_stable_without_notes_fails(self):
        with self.assertRaises(ValueError) as e:
            check("v0.6.0", self.dir())
        self.assertIn("v0.6.0.md", str(e.exception))

    def test_prerelease_needs_none_but_uses_one(self):
        self.assertFalse(check("v0.6.0-rc.1", self.dir()))
        self.assertTrue(check("v0.6.0-rc.1", self.dir(**{"v0.6.0-rc.1.md": "## Wayhouse 0.6.0-rc.1: preview\n\nTry it.\n"})))

    def test_notes_of_another_version_do_not_count(self):
        with self.assertRaises(ValueError):
            check("v0.6.0", self.dir(**{"v0.5.0.md": "## Wayhouse 0.5.0: old\n\nold\n"}))

    def test_empty_comment_only_and_todo_fail(self):
        for body in ["", "  \n", "<!-- write me -->\n", H + "TODO\n"]:
            with self.assertRaises(ValueError, msg=body):
                check("v0.6.0", self.dir(**{"v0.6.0.md": body}))

    def test_oversized_fails(self):
        with self.assertRaises(ValueError):
            check("v0.6.0", self.dir(**{"v0.6.0.md": "x" * 60_001}))

    def test_title_and_body_are_split(self):
        d = self.dir(**{"v0.6.0.md": "<!-- c -->\n" + H + "Body.\n\n### More\n"})
        self.assertEqual(load("v0.6.0", d), ("Wayhouse 0.6.0: faster tunnels", "Body.\n\n### More\n"))
        self.assertIsNone(load("v0.6.0-rc.1", self.dir()))

    def test_bad_titles_fail(self):
        for first in [
            "Wayhouse 0.6.0: x",             # no heading marker
            "# Wayhouse 0.6.0: x",           # wrong level
            "## wayhouse 0.6.0: x",          # lower case
            "## Wayhouse 0.5.0: x",          # another version
            "## Wayhouse 0.6.0:",            # no topics
            "## Wayhouse 0.6.0:  x",         # extra space
            "## Wayhouse 0.6.0: " + "x" * 120,
            "## Wayhouse 0.6.0: x\x1b[0m",
            "## Highlights",
        ]:
            with self.assertRaises(ValueError, msg=first):
                check("v0.6.0", self.dir(**{"v0.6.0.md": first + "\n\nText.\n"}))
        with self.assertRaises(ValueError):  # a title alone is no notes
            check("v0.6.0", self.dir(**{"v0.6.0.md": H}))

    def test_not_a_version(self):
        with self.assertRaises(ValueError):
            check("main", self.dir())


if __name__ == "__main__":
    unittest.main()
