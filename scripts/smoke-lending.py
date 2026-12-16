#!/usr/bin/env python3
"""Build a lending desk with generators, then exercise the production router on loopback."""
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import time
import urllib.request

repo = Path(__file__).resolve().parents[1]
target = Path(os.environ.get("CARGO_TARGET_DIR", repo / "target")).resolve()
os.environ.update(GITHUB_WORKSPACE=str(repo), CARGO_TARGET_DIR=str(target),
                  PATH=f"{target}/debug:{os.environ['PATH']}", RUSH_NO_PIN_WARNING="1")


def run(*args):
    subprocess.run(args, check=True)


def exercise():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    os.environ.update(RUSH_ENV="production", BIND_IP="127.0.0.1", PORT=str(port),
                      DATABASE_URL=f"sqlite:{Path.cwd()}/pilot.db", RUSH_HOST="https://lending.example",
                      SECRET_KEY_BASE=subprocess.check_output(["rush", "gen", "secret"], text=True).strip(),
                      BACKUP_DIR=str(Path.cwd().parent / "snapshots"))
    run("rush", "doctor", "--production")
    server = subprocess.Popen([target / "debug/lending"])
    try:
        def get(path, **headers):
            req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", headers=headers)
            return urllib.request.urlopen(req, timeout=5)

        for _ in range(100):
            if server.poll() is not None:
                raise RuntimeError("production startup failed")
            try:
                get("/health").close()
                break
            except OSError:
                time.sleep(.1)
        run("sh", "deploy/health.sh")
        page = get("/?locale=pl").read().decode()
        assert 'lang="pl"' in page and 'action="/locale"' in page and 'value="en"' in page
        fragment = get("/", **{"HX-Request": "true", "Cookie": "locale=pl"}).read().decode()
        assert "<html" not in fragment and "language" in fragment and "counter" in fragment
        assert 'type="password"' in get("/login").read().decode()
        asset = re.search(r'/static/vendor/htmx\.min-[0-9a-f]{16}\.js', page)[0]
        with get(asset, **{"Accept-Encoding": "gzip"}) as script:
            assert script.headers.get("Content-Encoding") == "gzip"
            assert "immutable" in script.headers.get("Cache-Control", "")
        run("sh", "deploy/backup.sh")
        assert list(Path(os.environ["BACKUP_DIR"]).glob("*/complete"))
    finally:
        server.terminate()
        server.wait(timeout=10)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        os.chdir(work)
        run("rush", "new", "lending")
        os.chdir("lending")
        run("rush", "gen", "auth")
        run("rush", "gen", "resource", "Equipment", "name:string{required}", "user:references{actor}")
        run("rush", "gen", "resource", "Loan", "borrower:string{required}", "equipment:references", "--nested")
        run("rush", "gen", "i18n", "en", "pl")
        run("rush", "gen", "deployment")
        run("rush", "upgrade")
        run("python3", repo / "scripts/smoke-repoint.py", "auth", "locales")
        Path("Cargo.lock").write_bytes((repo / "Cargo.lock").read_bytes())
        run("cargo", "test", "--features", "asset-digest")
        run("cargo", "build", "--locked", "--bin", "lending", "--features", "asset-digest")
        run(target / "debug/lending", "assets", "digest")
        run("rush", "assets", "check")
        run("rush", "i18n", "check")
        exercise()
