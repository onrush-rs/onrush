#!/usr/bin/env python3
"""Changelog fragments: one file per change in changelog.d/, folded into CHANGELOG.md at release.

Concurrent PRs that all edit the top of CHANGELOG.md conflict on every merge. Instead each PR adds
`changelog.d/<slug>.md`, and the release step folds every fragment into the unreleased section of
CHANGELOG.md. See changelog.d/README.md for the fragment format.

    python3 scripts/changelog.py check              # validate every fragment (CI)
    python3 scripts/changelog.py collect [--dry-run] # fold fragments into CHANGELOG.md, delete them

Standard library only.
"""
import argparse
import re
import sys
from pathlib import Path

# The subsection headings a fragment may use, in the order CHANGELOG.md lists them.
SECTIONS = ["Breaking", "Added", "Changed", "Deprecated", "Removed", "Fixed", "Security", "Upgrade notes"]
NAME = re.compile(r"^[a-z0-9][a-z0-9._-]*\.md$")
UNRELEASED = re.compile(r"^## .*\(unreleased\)\s*$")


class FragmentError(Exception):
    pass


def parse_fragment(path):
    """Return [(section, [lines...])] for one fragment, or raise FragmentError naming the problem."""
    if not NAME.match(path.name):
        raise FragmentError(f"{path}: name it <slug>.md (lowercase letters, digits, '.', '_' or '-')")
    text = path.read_text(encoding="utf-8")
    lines = text.rstrip("\n").split("\n")
    out = []
    current = None
    for n, line in enumerate(lines, 1):
        if line.startswith("## ") or line.startswith("# "):
            raise FragmentError(f"{path}:{n}: only '### <Section>' headings belong in a fragment")
        if line.startswith("### "):
            section = line[4:].strip()
            if section not in SECTIONS:
                raise FragmentError(f"{path}:{n}: unknown section '{section}' (one of: {', '.join(SECTIONS)})")
            current = (section, [])
            out.append(current)
            continue
        if current is None:
            if line.strip():
                raise FragmentError(f"{path}:{n}: start with a '### <Section>' heading")
            continue
        current[1].append(line)
    if not out:
        raise FragmentError(f"{path}: empty fragment (start with a '### <Section>' heading)")
    for section, body in out:
        while body and not body[-1].strip():
            body.pop()
        while body and not body[0].strip():
            body.pop(0)
        if not body:
            raise FragmentError(f"{path}: section '{section}' has no entry")
        if not body[0].startswith("- "):
            raise FragmentError(f"{path}: section '{section}' must start with a '- ' bullet")
        for line in body:
            if line.rstrip() != line:
                raise FragmentError(f"{path}: trailing whitespace in '{line.strip()[:40]}'")
    return out


def fragments(directory):
    return sorted(p for p in Path(directory).glob("*.md") if p.name != "README.md")


def fold(changelog_text, parsed):
    """Insert every (section, lines) of `parsed` into the first unreleased section of the changelog."""
    lines = changelog_text.split("\n")
    start = next((i for i, l in enumerate(lines) if UNRELEASED.match(l)), None)
    if start is None:
        raise FragmentError("CHANGELOG.md has no '## <version> (unreleased)' section to fold into")
    end = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")), len(lines))
    for section, body in parsed:
        heads = [i for i in range(start + 1, end) if lines[i] == f"### {section}"]
        if heads:
            h = heads[0]
            nxt = next((i for i in range(h + 1, end) if lines[i].startswith("### ")), end)
            at = nxt
            while at > h + 1 and not lines[at - 1].strip():
                at -= 1
            insert = list(body)
        else:
            # A new subsection, placed by the canonical order of SECTIONS.
            order = SECTIONS.index(section)
            later = [i for i in range(start + 1, end)
                     if lines[i].startswith("### ") and lines[i][4:] in SECTIONS
                     and SECTIONS.index(lines[i][4:]) > order]
            at = later[0] if later else end
            while at > start + 1 and not lines[at - 1].strip():
                at -= 1
            insert = ["", f"### {section}", ""] + list(body)
        lines[at:at] = insert
        end += len(insert)
    return "\n".join(lines)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("command", choices=["check", "collect"])
    ap.add_argument("--dir", default="changelog.d")
    ap.add_argument("--changelog", default="CHANGELOG.md")
    ap.add_argument("--dry-run", action="store_true", help="collect: print the result, change nothing")
    args = ap.parse_args(argv)
    files = fragments(args.dir)
    errors, parsed = [], []
    for f in files:
        try:
            parsed.extend(parse_fragment(f))
        except FragmentError as e:
            errors.append(str(e))
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    if args.command == "check":
        print(f"{len(files)} changelog fragment(s) OK")
        return 0
    path = Path(args.changelog)
    try:
        result = fold(path.read_text(encoding="utf-8"), parsed)
    except FragmentError as e:
        print(e, file=sys.stderr)
        return 1
    if args.dry_run:
        sys.stdout.write(result)
        return 0
    path.write_text(result, encoding="utf-8")
    for f in files:
        f.unlink()
    print(f"folded {len(files)} fragment(s) into {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
