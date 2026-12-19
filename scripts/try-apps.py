#!/usr/bin/env python3
"""Generate and test three independent SQLite apps against the current checkout."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
EXAMPLES = ROOT / "examples/starter-apps"
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
APPS = {
    "press": (
        "Article title:string{required} body:text{required} published:bool --index user_id,published",
        ['get "/drafts" => workflow::drafts;'],
    ),
    "probes": (
        "Reading host:string{required,index} latency:int{required,min=0} healthy:bool "
        "sample:string{required,unique(scope=user_id)}",
        ['post "/probe" => workflow::record;', 'get "/status" => workflow::status;'],
    ),
    "bookings": (
        "Reservation room:string{required} slot:int{required,min=1,unique(scope=room)}",
        [],
    ),
}


def lines(files):
    return sum(len(f.read_text().splitlines()) for f in files)


def trial(root, name, model, routes):
    app = root / name
    rush = TARGET / "debug/rush"
    subprocess.run([rush, "new", name], cwd=root, check=True)

    def run(*args):
        subprocess.run(args, cwd=app, check=True)

    run(rush, "gen", "auth")
    run(rush, "gen", "resource", *model.split(), "user:references{actor}")
    run(sys.executable, ROOT / "scripts/smoke-repoint.py", "auth")
    shutil.copy(ROOT / "Cargo.lock", app)
    source = app / "src"
    generated = lines(source.rglob("*.rs"))
    html = lines((app / "templates").rglob("*.html"))
    tests = lines((app / "tests").rglob("*.rs"))

    if routes:
        shutil.copy(EXAMPLES / f"{name}.rs", source / "workflow.rs")
        lib = source / "lib.rs"
        text = lib.read_text()
        anchor = "    // rush:routes\n"
        if text.count(anchor) != 1:
            sys.exit("Expected one route anchor in the generated app")
        block = "".join(f"    {route}\n" for route in routes)
        modules = "\npub mod resources;\n"
        if text.count(modules) != 1:
            sys.exit("Expected one resources module in the generated app")
        text = text.replace(anchor, block + anchor)
        lib.write_text(text.replace(modules, modules + "pub mod workflow;\n"))

    test = app / "tests/workflow.rs"
    test.write_text(f"use {name}::resources::user::User;\n"
                    + (EXAMPLES / "second_browser.rs").read_text()
                    + "\n" + (EXAMPLES / f"{name}_test.rs").read_text())
    extra = lines(source.rglob("*.rs")) - generated
    print(f"{name}: generated {generated} Rust, {html} HTML, {tests} test lines. "
          f"Added {extra} Rust, {lines([test])} test lines.", flush=True)
    (crud,) = (app / "tests").glob("*_crud.rs")
    run("cargo", "test", "--config", ROOT / ".cargo/config.toml",
        "--test", crud.stem, "--test", "workflow")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="keep apps in a new directory")
    args = parser.parse_args()
    os.environ.update(GITHUB_WORKSPACE=str(ROOT), CARGO_TARGET_DIR=str(TARGET),
                      RUSH_NO_PIN_WARNING="1")
    for key in ("DATABASE_URL", "TEST_DATABASE_URL", "RUSH_ENV"):
        os.environ.pop(key, None)
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        if args.output:
            root = args.output.resolve()
            root.mkdir()
        for name, (model, routes) in APPS.items():
            trial(root, name, model, routes)


if __name__ == "__main__":
    main()
