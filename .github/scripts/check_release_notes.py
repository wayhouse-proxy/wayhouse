#!/usr/bin/env python3
"""Requires curated release notes for a stable release (#896).

Every stable version vX.Y.Z needs `.github/release-notes/vX.Y.Z.md`: plain prose for
people (highlights, breaking changes, upgrade notes). release.yml puts it above the
generated changelog on the GitHub release. A pre-release (`-rc.1`) may have one, and
needs none. A file that is empty, only comments, or still holds a `TODO` is refused.

Usage: check_release_notes.py <version-or-tag> [notes-dir]   (default .github/release-notes)
Tested by check_release_notes_test.py.
"""
import re
import sys
from pathlib import Path

VERSION = re.compile(r"v?([0-9]+\.[0-9]+\.[0-9]+)(-[0-9A-Za-z.-]+)?")
MAX_BYTES = 60_000  # a GitHub release body holds 125 000 characters; the changelog needs room


def check(version: str, notes_dir: str = ".github/release-notes") -> bool:
    """True when a valid notes file exists, False when none is needed; ValueError otherwise."""
    m = VERSION.fullmatch(version)
    if not m:
        raise ValueError(f"{version!r} is not a version")
    tag = f"v{m.group(1)}{m.group(2) or ''}"
    path = Path(notes_dir) / f"{tag}.md"
    if not path.is_file():
        if m.group(2):
            return False
        raise ValueError(
            f"no release notes for {tag}: write {path} (highlights, breaking changes, "
            "upgrade notes) and merge it to main (the release PR picks it up)"
        )
    raw = path.read_text(encoding="utf-8")
    text = re.sub(r"<!--.*?-->", "", raw, flags=re.S).strip()
    if not text:
        raise ValueError(f"{path} is empty")
    if re.search(r"\bTODO\b", text):
        raise ValueError(f"{path} still has a TODO")
    if len(raw.encode()) > MAX_BYTES:
        raise ValueError(f"{path} is over {MAX_BYTES} bytes")
    return True


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__)
    try:
        print("notes ok" if check(*sys.argv[1:]) else "pre-release without notes: fine")
    except ValueError as e:
        sys.exit(f"error: {e}")
