#!/usr/bin/env python3
"""Check built chapter links and GitHub source links against this checkout, offline."""
import re
import sys
from functools import cache
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]
BOOK = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT / "docs/book").resolve()
GITHUB = "/onrush-rs/onrush/blob/main/"


class Page(HTMLParser):
    def __init__(self, path):
        super().__init__()
        self.anchors = set()
        self.links = []
        self.feed(path.read_text())

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if "id" in attrs:
            self.anchors.add(attrs["id"])
        if tag == "a" and attrs.get("href"):
            self.links.append(attrs["href"])


@cache
def page(path):
    return Page(path)


def check(chapter, link):
    url = urlsplit(link)
    anchor = unquote(url.fragment)
    path = unquote(url.path)
    if url.netloc == "github.com" and path.startswith(GITHUB):
        target = ROOT / path[len(GITHUB):]
        if not target.is_file():
            return "missing source"
        if target.suffix != ".md":
            return
        if target.read_text().strip().startswith("{{#include ../../crates/"):
            return "GitHub cannot expand a book include"
        if target.parent.name == "docs" and "crates" in target.parts:
            target = BOOK / target.with_suffix(".html").name
        elif target.is_relative_to(ROOT / "docs/src"):
            target = BOOK / target.relative_to(ROOT / "docs/src").with_suffix(".html")
        else:
            return
    elif url.scheme or url.netloc:
        return
    else:
        target = (chapter.parent / path).resolve() if path else chapter
        if target.is_dir():
            target /= "index.html"
    if not target.is_file():
        return "missing destination"
    if anchor and target.suffix == ".html" and anchor not in page(target).anchors:
        return "missing heading"


if not (BOOK / "index.html").is_file():
    sys.exit("Build the book first with mdbook build docs")
errors = set()
# Before mdBook rewrites .md links, catch GitHub links to the include stubs.
for source in (ROOT / "docs/src").rglob("*.md"):
    if source.name == "SUMMARY.md":
        continue
    for link in re.findall(r"\]\(([^) ]+\.md)(?:#[^)]*)?\)", source.read_text()):
        if ":" in link or link.startswith("/"):
            continue
        target = (source.parent / link).resolve()
        if target.is_relative_to(ROOT / "docs/src") and target.is_file() and target.read_text().strip().startswith("{{#include ../../crates/"):
            errors.add(f"{source.name}: GitHub cannot expand {link}, link to the chapter in crates/")
count = 0
for chapter in BOOK.rglob("*.html"):
    if chapter.name in {"print.html", "404.html"}:
        continue
    for link in page(chapter).links:
        count += 1
        problem = check(chapter, link)
        if problem:
            errors.add(f"{chapter.relative_to(BOOK)}: {problem}: {link}")
if errors:
    sys.exit("\n".join(sorted(errors)))
print(f"Checked {count} links in the built book")
