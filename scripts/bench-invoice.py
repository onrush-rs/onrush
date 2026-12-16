#!/usr/bin/env python3
"""Measure a fresh invoice editor against this checkout and discard the app."""
import argparse
import difflib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rush", type=Path, help="CLI built from the checkout")
    args = parser.parse_args()
    rush = args.rush.resolve()
    with tempfile.TemporaryDirectory(prefix="invoice-") as tmp:
        app = Path(tmp) / "invoice_bench"
        env = dict(os.environ, GITHUB_WORKSPACE=str(ROOT))
        env["CARGO_TARGET_DIR"] = str(Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve())

        def run(*cmd, cwd=app):
            proc = subprocess.run(cmd, cwd=cwd, env=env, text=True, stdout=subprocess.PIPE)
            if proc.returncode:
                sys.exit(proc.stdout or f"{cmd} failed")
            return proc.stdout

        run(rush, "new", app.name, cwd=tmp)
        run(rush, "gen", "form", "Invoice", "--editor")

        def editor_files():
            return [app / "src/forms/invoice.rs", *sorted(app.glob("templates/forms/invoice*.html"))]

        files = editor_files()
        original = {f: f.read_bytes() for f in files}
        run(sys.executable, ROOT / "scripts/smoke-repoint.py")
        shutil.copy(ROOT / "Cargo.lock", app)
        shutil.copy(ROOT / "scripts/fixtures/invoice_budget.rs", app / "tests")
        tests = ["cargo", "test", "--test", "invoice_editor", "--test", "invoice_budget"]
        start = time.monotonic()
        run(*tests, "--no-run")
        built = time.monotonic()
        log = run(*tests, "--locked", "--", "--nocapture")
        done = time.monotonic()
        operations = re.search(r"invoice_queries (.*)", log)
        if not operations:
            sys.exit("Missing statement counts")
        counts = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", operations[1])}
        # No app edits are needed today. If this changes, count and name
        # every hand edit rather than hiding one inside a fixture.
        edits = {}
        for file in sorted(set(files) | set(editor_files())):
            before = original.get(file, b"").decode().splitlines()
            after = file.read_text().splitlines() if file.exists() else []
            edits[file.name] = [line for line in difflib.ndiff(before, after)
                                if line.startswith(("+ ", "- "))]
        changed = [name for name, lines in edits.items() if lines]
        print(json.dumps({
            "generated_lines": {f.name: len(data.splitlines()) for f, data in original.items()},
            "handwritten_editor_lines": sum(line.startswith("+ ") for lines in edits.values() for line in lines),
            "workarounds": changed,
            "queries": counts,
            "build_seconds": round(built - start, 2),
            "test_seconds": round(done - built, 2),
        }, indent=2))
        if changed:
            sys.exit("Editor changed outside the generator")
        for operation, maximum in {"create": 4, "edit": 3, "rank": 2}.items():
            if counts[operation] > maximum:
                sys.exit(f"{operation} exceeded {maximum} statements")


if __name__ == "__main__":
    main()
