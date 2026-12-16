"""Select every Rust feature in CI, using the official Linux DuckDB library.

The default app build still bundles DuckDB when the app asks for "duckdb".
Only the two features that opt into compiling the C++ sources are omitted here.
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import zipfile


VERSION = "1.5.6"
SHA256 = "b845005f5132a7d8180057c35e14a7626632258782f871a90861b19c1c03841b"
ARCHIVE = f"https://github.com/duckdb/duckdb/releases/download/v{VERSION}/libduckdb-linux-amd64.zip"


def selected_features(packages, *, workspace):
    flags = []
    for package in packages:
        name = package["name"]
        if not workspace and name != "onrush":
            continue
        for feature in package["features"]:
            if name in ("blog", "onrush") and feature == "duckdb":
                continue
            flags.append(f"{name}/{feature}")
    if "onrush/duckdb-linked" not in flags:
        raise ValueError("CI must include DuckDB analytics")
    return ",".join(sorted(flags))


def check_version(lock):
    # duckdb-rs 1.10506.x embeds DuckDB 1.5.6.
    major, minor, patch = map(int, VERSION.split("."))
    prefix = f"1.{major}{minor:02}{patch:02}."
    for name in ("duckdb", "libduckdb-sys"):
        versions = [p["version"] for p in lock["package"] if p["name"] == name]
        if len(versions) != 1 or not versions[0].startswith(prefix):
            raise ValueError(f"Check {name} {versions} and update the CI library and SHA-256")


def install(directory):
    archive = directory / "duckdb.zip"
    subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location",
                    "--proto", "=https", "--retry", "3", "--max-time", "90",
                    "--output", archive, ARCHIVE], check=True)
    with archive.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != SHA256:
            raise ValueError("DuckDB release checksum mismatch")
    with zipfile.ZipFile(archive) as release:
        release.extract("libduckdb.so", directory)
    archive.unlink()


def main():
    check_version(tomllib.loads(Path("Cargo.lock").read_text()))
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"]
    )
    packages = json.loads(metadata)["packages"]
    directory = Path(tempfile.mkdtemp(dir=os.environ["RUNNER_TEMP"], prefix="duckdb-"))
    install(directory)
    with open(os.environ["GITHUB_ENV"], "a") as out:
        print(f"DUCKDB_LIB_DIR={directory}", file=out)
        print(f"LD_LIBRARY_PATH={directory}", file=out)
        print(f"ONRUSH_FEATURES={selected_features(packages, workspace=False)}", file=out)
        print(f"WORKSPACE_FEATURES={selected_features(packages, workspace=True)}", file=out)


if __name__ == "__main__":
    main()
