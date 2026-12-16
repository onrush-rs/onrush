#!/usr/bin/env python3
"""Run one `rush gen …` (or `rush eject …`) in the scaffold-smoke app and check its `--dry-run` report against the real run.

Usage (from the app directory): smoke-generate.py <path to rush> <gen args…>
                                smoke-generate.py <path to rush> eject <eject args…>

1. `rush gen <args> --dry-run` (`rush eject <args> --dry-run`) must succeed, write nothing, and print a JSON report whose
   anchored `edits` have no `missing-anchor` or `conflict` status (the scaffold carries every
   anchor, so a generator that would fall back to printing a recipe fails the lane here, by name).
2. `rush gen <args>` then runs for real.
3. The paths the real run created or modified (with their kind) must be exactly the report's
   `files`: Cargo.toml, the mod roots and tests/common/mod.rs included.
"""
import hashlib
import json
import os
import subprocess
import sys

SKIP_DIRS = {"target", ".git", "node_modules", "storage"}
SKIP_EXT = (".db", ".sqlite", ".sqlite3", ".db-wal", ".db-shm")


def snapshot():
    files = {}
    for dirpath, dirnames, filenames in os.walk("."):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
        for name in filenames:
            path = os.path.join(dirpath, name)
            if name.endswith(SKIP_EXT) or os.path.islink(path):
                continue
            with open(path, "rb") as f:
                files[os.path.relpath(path, ".").replace(os.sep, "/")] = hashlib.sha256(f.read()).hexdigest()
    return files


def fail(msg):
    sys.exit(f"smoke-generate: rush {label} {' '.join(args)}: {msg}")


rush, *args = sys.argv[1:]
# `eject` is a top-level command, every other first word is a generator.
if args and args[0] == "eject":
    command, args = ["eject"], args[1:]
    label = "eject"
else:
    command = ["gen"]
    label = "gen"
before = snapshot()

dry = subprocess.run([rush, *command, *args, "--dry-run"], capture_output=True, text=True)
if dry.returncode != 0:
    fail(f"--dry-run failed:\n{dry.stderr}")
if snapshot() != before:
    fail("--dry-run wrote to the app")
report = json.loads(dry.stdout)
stuck = [e for e in report["edits"] if e["status"] in ("missing-anchor", "conflict")]
if stuck:
    fail(f"would not wire the app itself: {json.dumps(stuck, indent=1)}")

real = subprocess.run([rush, *command, *args], capture_output=True, text=True)
sys.stdout.write(real.stdout)
sys.stderr.write(real.stderr)
if real.returncode != 0:
    fail("failed")
after = snapshot()
changed = {
    path: ("create" if path not in before else "modify")
    for path, digest in after.items()
    if before.get(path) != digest
}
reported = {f["path"]: f["kind"] for f in report["files"]}
if changed != reported:
    fail(
        "the --dry-run report differs from what the run changed:\n"
        f"  only in the run:    {sorted(set(changed.items()) - set(reported.items()))}\n"
        f"  only in the report: {sorted(set(reported.items()) - set(changed.items()))}"
    )
