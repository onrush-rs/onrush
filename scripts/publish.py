#!/usr/bin/env python3
"""Check all registry names first. Upload only missing crates, CLI last."""

import argparse
import hashlib
import io
import json
import os
import subprocess
import tarfile
import time
import urllib.error
import urllib.request

OWNER = "inou"
REPO = "https://github.com/onrush-rs/onrush"


def order(packages):
    crates = {p["name"]: p for p in packages if p["publish"] != []}
    pending = {
        name: {d["name"] for d in p["dependencies"]
               if d["kind"] != "dev" and d["name"] in crates}
        for name, p in crates.items()
    }
    # The CLI can build earlier, but new apps also need the umbrella and test crates.
    pending["onrush-cli"].update(crates.keys() - {"onrush-cli"})
    while pending:
        ready = sorted(name for name, deps in pending.items() if not deps)
        if not ready:
            raise SystemExit(f"Dependency cycle: {sorted(pending)}")
        for name in ready:
            yield crates[name]
            del pending[name]
        for deps in pending.values():
            deps.difference_update(ready)


def fetch(url):
    request = urllib.request.Request(url, headers={"User-Agent": f"onrush-release ({REPO})"})
    for attempt in range(4):
        time.sleep(1)
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return response.read()
        except urllib.error.HTTPError as error:
            if error.code not in (429, 500, 502, 503, 504) or attempt == 3:
                raise
            time.sleep(10 * (attempt + 1))


def status(name, version, commit):
    url = f"https://crates.io/api/v1/crates/{name}"
    try:
        data = json.loads(fetch(url))
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return "new"
        raise
    owners = json.loads(fetch(f"{url}/owners"))["users"]
    if data["crate"]["id"] != name or {owner["login"] for owner in owners} != {OWNER}:
        raise SystemExit(f"Unexpected name or owners for {name}. Review before publishing.")
    existing = next((v for v in data["versions"] if v["num"] == version), None)
    if existing is None:
        return "update"
    # On a retry, never treat another commit or a yanked version as our release.
    archive = f"{name}-{version}"
    blob = fetch(f"https://static.crates.io/crates/{name}/{archive}.crate")
    if existing["yanked"] or hashlib.sha256(blob).hexdigest() != existing["checksum"]:
        raise SystemExit(f"Unavailable or invalid archive for {archive}")
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as package:
        vcs = json.load(package.extractfile(f"{archive}/.cargo_vcs_info.json"))
        if vcs["git"]["sha1"] != commit or vcs["git"].get("dirty"):
            raise SystemExit(f"{archive} does not match the clean release commit")
    return "published"


def upload(name):
    for attempt in range(3):
        # The complete workspace was already verified before obtaining a token.
        result = subprocess.run(
            ["cargo", "publish", "--locked", "--no-verify", "-p", name],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        )
        print(result.stdout, flush=True)
        if result.returncode == 0:
            return
        if "429 Too Many Requests" not in result.stdout or attempt == 2:
            raise SystemExit(f"Publishing {name} failed. Check the registry before resuming.")
        print("Registry rate limit reached. Waiting ten minutes.", flush=True)
        time.sleep(610)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--publish", action="store_true", help="upload after preflight")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    ))
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    packages = list(order(metadata["packages"]))
    version = packages[-1]["version"]
    if args.publish:
        if not os.environ.get("CARGO_REGISTRY_TOKEN"):
            raise SystemExit("Missing registry credential")
        tag = f"v{version}"
        if os.environ.get("RELEASE_TAG") != tag:
            raise SystemExit("Expected a matching release tag")
        tagged = subprocess.check_output(
            ["git", "rev-parse", f"refs/tags/{tag}^{{commit}}"], text=True
        ).strip()
        if tagged != commit:
            raise SystemExit("Expected a checkout of the tagged commit")
        if subprocess.check_output(["git", "status", "--porcelain"]):
            raise SystemExit("Release checkout must be clean")

    plan = []
    for package in packages:
        name = package["name"]
        if package["version"] != version or package["repository"] != REPO or not (
            name == "onrush" or name.startswith("onrush-")
        ):
            raise SystemExit(f"Unexpected release metadata for {name}")
        state = status(name, version, commit)
        print(f"{state:10} {name} {version}", flush=True)
        if state != "published":
            plan.append((name, state))

    if not args.publish:
        return
    # https://crates.io/docs/rate-limits allows five new names, then one per ten minutes.
    created = 0
    for name, state in plan:
        if state == "new" and created >= 5:
            print(f"Waiting ten minutes before registering {name}", flush=True)
            time.sleep(605)
        upload(name)
        created += state == "new"


if __name__ == "__main__":
    main()
