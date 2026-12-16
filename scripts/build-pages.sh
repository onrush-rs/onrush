#!/usr/bin/env bash
# Build the same self-contained directory for CI and local previews.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo run --locked -p site --example pages -- target/pages
mkdir -p target/pages/static/fonts
cp examples/site/static/fonts/* target/pages/static/fonts/
MDBOOK_OUTPUT__HTML__THEME="$PWD/examples/site/book-theme" \
    mdbook build docs --dest-dir "$PWD/target/pages/book"
python3 scripts/check-guide-links.py --pages target/pages
