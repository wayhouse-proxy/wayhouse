#!/usr/bin/env python3
"""Requires curated release notes for a stable release (#896).

Every stable version vX.Y.Z needs `.github/release-notes/vX.Y.Z.md`: plain prose for
people (highlights, breaking changes, upgrade notes). release.yml puts it above the
generated changelog on the GitHub release. A pre-release (`-rc.1`) may have one, and
needs none. A file that is empty, only comments, or still holds a `TODO` is refused.

The first line (comments aside) is the release title: `## Wayhouse X.Y.Z: <main topics>`, with the
version of the file's own tag. release.yml uses it as the GitHub release title and drops it from the
body, so the body is the text below it, then the generated changelog.

Usage: check_release_notes.py <version-or-tag> [notes-dir]   (default .github/release-notes)
       check_release_notes.py --split <version-or-tag> <title-file> <body-file> [notes-dir]
Tested by check_release_notes_test.py.
"""
import re
import sys
from pathlib import Path

VERSION = re.compile(r"v?([0-9]+\.[0-9]+\.[0-9]+)(-[0-9A-Za-z.-]+)?")
MAX_BYTES = 60_000  # a GitHub release body holds 125 000 characters; the changelog needs room


MAX_TITLE = 120


def split(text: str, version: str, where: str) -> tuple[str, str]:
    """(title, body) of comment-free notes text; ValueError unless the first line is the title."""
    first, _, rest = text.partition("\n")
    first = first.rstrip()
    prefix = f"## Wayhouse {version}: "
    if not first.startswith(prefix):
        raise ValueError(
            f"{where}: the first line must be `## Wayhouse {version}: <main topics>`, got {first[:80]!r}"
        )
    topics = first[len(prefix):]
    if not topics.strip() or topics != topics.strip():
        raise ValueError(f"{where}: the title needs main topics after the colon")
    if len(first) - 3 > MAX_TITLE or not first.isprintable():
        raise ValueError(f"{where}: the title is over {MAX_TITLE} characters or has control characters")
    if not rest.strip():
        raise ValueError(f"{where}: no text below the title")
    return first[3:], rest.strip() + "\n"


def load(version: str, notes_dir: str = ".github/release-notes"):
    """(title, body) for the notes of `version`, None when a pre-release has none."""
    m = VERSION.fullmatch(version)
    if not m:
        raise ValueError(f"{version!r} is not a version")
    tag = f"v{m.group(1)}{m.group(2) or ''}"
    path = Path(notes_dir) / f"{tag}.md"
    if not path.is_file():
        if m.group(2):
            return None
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
    return split(text, tag[1:], str(path))


def check(version: str, notes_dir: str = ".github/release-notes") -> bool:
    """True when a valid notes file exists, False when none is needed; ValueError otherwise."""
    return load(version, notes_dir) is not None


if __name__ == "__main__":
    try:
        if len(sys.argv) in (5, 6) and sys.argv[1] == "--split":
            got = load(sys.argv[2], *sys.argv[5:])
            if got is None:  # a pre-release without notes: no files, the workflow falls back
                sys.exit(0)
            Path(sys.argv[3]).write_text(got[0] + "\n", encoding="utf-8")
            Path(sys.argv[4]).write_text(got[1], encoding="utf-8")
            sys.exit(0)
        if len(sys.argv) not in (2, 3):
            sys.exit(__doc__)
        print("notes ok" if check(*sys.argv[1:]) else "pre-release without notes: fine")
    except ValueError as e:
        sys.exit(f"error: {e}")
