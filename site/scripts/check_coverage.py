#!/usr/bin/env python3
"""Fails when something users can see is not mentioned in the hand-written docs.

Checks that every config key, command-line flag, metric, runtime feature flag and Cargo feature
appears in the Manual (docs/manual/ and the guides sync_docs.py places there; the design
chapters and the Deep dive do not count), and every API route, screen and environment variable
somewhere in the hand-written Markdown under docs/ (the generated Reference pages do not count,
they list everything by construction). It also fails on a flag named without its `-file`
ending, which the programs do not accept. Known gaps are listed in docs/coverage-allowlist.txt, one
`kind name` per line; an entry that is now documented is an error too, so the list only shrinks.

Usage: check_coverage.py [--write-allowlist] [--report]. Stdlib only.
"""
import glob
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import reference as ref  # noqa: E402
import sync_docs  # noqa: E402

DOCS = os.path.join(ref.REPO, "docs")
ALLOWLIST = os.path.join(DOCS, "coverage-allowlist.txt")
# Dev tooling and test-only switches: not something an operator runs or sets.
DEV_CRATES = {"wayhouse-bench", "wayhouse-settings"}
USER_FEATURE_CRATES = {"wayhouse", "wayhouse-controller"}
SKIP = ("superpowers", "design-system", "reference")
# Kinds an operator sets or reads: these must be in the Manual.
MANUAL_KINDS = {"config", "flag", "metric", "feature", "cargo-feature"}
# Pages that keep old names on purpose: the decision log and the migration guide.
HISTORY = ("09-technology-choices.md", "migrating.md")


def pages():
    """(path relative to docs/, text) of every hand-written page."""
    for path in glob.glob(os.path.join(DOCS, "**", "*.md"), recursive=True):
        rel = os.path.relpath(path, DOCS).replace(os.sep, "/")
        if rel.split("/")[0] not in SKIP:
            with open(path, encoding="utf-8") as f:
                yield rel, f.read()


def manual():
    return "\n".join(text for rel, text in pages() if sync_docs.dest_of(rel)[0].startswith("manual/"))


def stale_flags():
    """`--x` in a page when only `--x-file` exists."""
    flags = {i["flag"] for c in ref.cli_flags() for i in c["items"]}
    renamed = {f[: -len("-file")] for f in flags if f.endswith("-file")} - flags
    rx = re.compile(r"(?<![\w-])(--[a-z][a-z0-9-]*)(?![\w*-])")
    return sorted("%s: %s" % (rel, m) for rel, text in pages() if rel not in HISTORY
                  for m in set(rx.findall(text)) & renamed)


def corpus():
    parts = []
    # The OpenAPI documents are generated from the handlers' own annotations and rendered as the
    # per-route API reference, so a route in one of them counts as documented.
    for path in glob.glob(os.path.join(DOCS, "reference", "openapi", "*.json")):
        with open(path, encoding="utf-8") as f:
            parts.append(f.read())
    parts += [text for _, text in pages()]
    return "\n".join(parts)


def items():
    """Yields (kind, name, regex that proves it is documented)."""
    for k in ref.config_keys():
        leaf = k["path"].rsplit(".", 1)[-1].replace("[]", "")
        yield "config", k["path"], re.compile(r"(?<![\w-])%s(?::|`)" % re.escape(leaf))
    seen = set()
    for c in ref.cli_flags():
        if c["crate"] in DEV_CRATES:
            continue
        for i in c["items"]:
            if i["flag"].startswith("--") and i["flag"] not in seen:
                seen.add(i["flag"])
                yield "flag", i["flag"], re.compile(r"(?<![\w-])%s(?![\w-])" % re.escape(i["flag"]))
    for m in ref.metrics():
        yield "metric", m["name"], re.compile(r"\b%s\b" % m["name"])
    for r in ref.api_routes():
        if r["path"].endswith(("{*rest}", "{*any}")):
            continue
        pat = re.sub(r"\\\{[^}]*\\\}", r"[{:<]?[\\w.*-]+[}>]?", re.escape(r["path"]))
        yield "api", r["path"], re.compile(r"(?<![\w/{}-])%s(?![\w/-])" % pat)
    for s in ref.ui_screens():
        yield "screen", s["path"], re.compile(r"`%s`|\(%s\)" % (re.escape(s["path"]), re.escape(s["path"])))
    for e in ref.env_vars():
        yield "env", e["name"], re.compile(r"\b%s\b" % e["name"])
    for f in ref.runtime_flags():
        yield "feature", f["name"], re.compile(r"(?<![\w.])%s(?![\w])" % re.escape(f["name"]))
    done = set()
    for f in ref.cargo_features():
        if f["name"] not in done and f["crate"] in USER_FEATURE_CRATES:
            done.add(f["name"])
            yield "cargo-feature", f["name"], re.compile(r"`%s`" % re.escape(f["name"]))


# A parser that finds (almost) nothing must fail the check, not pass it. Set well below today's
# counts (config 163, flag ~170, metric 46, feature 14, cargo-feature 3).
MINIMUM = {"config": 100, "flag": 100, "metric": 30, "feature": 10, "cargo-feature": 3}


def main(argv):
    found = {}
    for kind, _, _ in items():
        found[kind] = found.get(kind, 0) + 1
    short = ["%s: found %d, expected at least %d (did the source layout change? fix reference.py)"
             % (k, found.get(k, 0), n) for k, n in MINIMUM.items() if found.get(k, 0) < n]
    if short:
        print("\n".join(short))
        return 1
    text, by_hand = corpus(), manual()
    missing = sorted("%s %s" % (k, n) for k, n, rx in items()
                     if not rx.search(by_hand if k in MANUAL_KINDS else text))
    total = sum(1 for _ in items())
    if "--write-allowlist" in argv:
        with open(ALLOWLIST, "w", encoding="utf-8") as f:
            f.write("# Documentation gaps that are known. Shrink this list by documenting the item and\n"
                    "# deleting its line; check_coverage.py fails on a documented item that is still listed.\n"
                    "# Format: <kind> <name>\n")
            f.write("\n".join(missing) + "\n")
        print("wrote %d entries" % len(missing))
        return 0
    allowed = set()
    if os.path.exists(ALLOWLIST):
        with open(ALLOWLIST, encoding="utf-8") as f:
            allowed = {l.strip() for l in f if l.strip() and not l.startswith("#")}
    new = [m for m in missing if m not in allowed]
    stale = sorted(allowed - set(missing))
    print("%d of %d items documented, %d known gaps" % (total - len(missing), total, len(missing)))
    if "--report" in argv:
        by_kind = {}
        for m in missing:
            by_kind.setdefault(m.split()[0], []).append(m.split()[1])
        for k, v in sorted(by_kind.items()):
            print("%s (%d): %s" % (k, len(v), ", ".join(v)))
    for m in new:
        print("undocumented: %s  (document it in docs/, or add it to docs/coverage-allowlist.txt)" % m)
    for m in stale:
        print("now documented, remove from docs/coverage-allowlist.txt: %s" % m)
    wrong = stale_flags()
    for w in wrong:
        print("no such flag (did you mean the -file form?): %s" % w)
    return 1 if new or stale or wrong else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
