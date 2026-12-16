#!/usr/bin/env python3
"""Point a scaffolded app's pinned git deps at this checkout (scaffold-smoke lanes).

The scaffold pins the CLI build's immutable commit, but the smoke tests need the
working tree, including uncommitted changes. Cargo resolves a git reference even when
every crate from it is [patch]ed, so a patch section cannot help: rewrite the pinned
lines to path deps on the checkout instead, keeping whatever features the line carries.

Run from the app directory with GITHUB_WORKSPACE set to the checkout. Optional
arguments are umbrella features that must be on the `onrush` line (a generator that
should have enabled one and did not fails the lane here, by name).
"""
import os
import pathlib
import re
import sys

workspace = os.environ["GITHUB_WORKSPACE"]
manifest = pathlib.Path("Cargo.toml")
src = manifest.read_text()


def to_path(m):
    crate, rest = m.group(1), m.group(2)
    return f'{crate} = {{ path = "{workspace}/crates/{crate}"{rest}}}'


src, n = re.subn(
    r'^(onrush[a-z0-9-]*) = \{ git = "https://github\.com/onrush-rs/onrush", (?:tag|rev) = "[^"]+"([^}]*)\}',
    to_path,
    src,
    flags=re.M,
)
if n < 2:  # onrush (features = [...]) + the onrush-test dev-dependency
    sys.exit(f"expected to rewrite at least 2 pinned onrush deps, rewrote {n}")
line = next((l for l in src.splitlines() if l.startswith("onrush = ")), "")
for feature in sys.argv[1:]:
    if f'"{feature}"' not in line:
        sys.exit(f"the generators did not enable onrush's `{feature}` feature:\n{src}")
manifest.write_text(src)
