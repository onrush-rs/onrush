"""Split the workspace by Cargo target, keeping workspace-wide feature resolution."""

import argparse
import json
import subprocess
from collections import defaultdict


GROUPS = ("orm", "web", "api", "rest")
COMPILE_TESTS = {"compile_fail": "onrush-macros", "no_prelude": "onrush"}


def group_for(package):
    if package == "onrush-orm":
        return "orm"
    if package in ("onrush-web", "onrush-live", "onrush-view", "onrush-test"):
        return "web"
    if package in ("onrush-mcp", "onrush-json", "onrush-admin", "onrush-auth", "onrush-jobs"):
        return "api"
    return "rest"


def split(packages):
    # Cargo's --test NAME selects *all* packages with that name. Keep them
    # together, even when their packages would normally run on different jobs.
    owners = defaultdict(list)
    args = {group: [] for group in GROUPS}
    args["rest"] = ["--lib", "--bins"]
    extra_targets = set()
    counts = dict.fromkeys(GROUPS, 0)
    for package in packages:
        for target in package["targets"]:
            if not target["test"]:
                continue
            kind, name = target["kind"][0], target["name"]
            if kind == "test":
                owners[name].append(package["name"])
            else:
                if kind in ("example", "bench"):
                    extra_targets.add((kind, name))
                counts["rest"] += 1

    for kind, name in sorted(extra_targets):
        args["rest"].extend([f"--{kind}", name])

    for name, package in COMPILE_TESTS.items():
        if owners.pop(name, []) != [package]:
            raise ValueError(f"check the compile-tests job for {package}::{name}")

    # Place unambiguous groups first, then assign each shared name to
    # the least loaded of its owners. Sort so metadata order never matters.
    candidates = {name: {group_for(p) for p in pkgs} for name, pkgs in owners.items()}
    for name in sorted(owners, key=lambda n: (len(candidates[n]), -len(owners[n]), n)):
        group = min(candidates[name], key=lambda g: (counts[g], g))
        args[group].extend(["--test", name])
        counts[group] += len(owners[name])
    if not all(args.values()):
        raise ValueError("an empty group would run the full workspace")
    return args


def inventory(targets):
    output = subprocess.check_output(
        [
            "cargo", "nextest", "list", "--locked", "--workspace", "--profile", "ci",
            "--message-format", "json", *targets,
        ]
    )
    # The binary path includes Cargo's build hash. A different feature
    # selection can change the binary even if test names stay the same.
    return {
        key: (suite["binary-path"], suite["testcases"])
        for key, suite in json.loads(output)["rust-suites"].items()
    }


def verify(groups):
    expected = inventory([])
    for name, package in COMPILE_TESTS.items():
        del expected[f"{package}::{name}"]
    summaries = []
    for group, targets in groups.items():
        actual = inventory(targets)
        for key, suite in actual.items():
            if expected.pop(key, None) != suite:
                raise SystemExit(f"{group}: extra, repeated or changed binary or tests: {key}")
        count = sum(len(cases) for _, cases in actual.values())
        summaries.append(f"{group}: {len(actual)} binaries, {count} tests")
    if expected:
        raise SystemExit(f"missing binaries: {sorted(expected)}")
    print("\n".join(summaries))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group", choices=(*GROUPS, "verify"))
    group = parser.parse_args().group
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    )
    groups = split(json.loads(metadata)["packages"])
    if group == "verify":
        verify(groups)
    else:
        # A nextest filter alone still compiles and links the entire suite.
        command = ["cargo", "nextest", "run", "--locked", "--workspace", "--profile", "ci"]
        raise SystemExit(subprocess.call([*command, *groups[group]]))


if __name__ == "__main__":
    main()
