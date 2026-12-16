# Releasing onrush

## The rule

**Any scaffold-visible or breaking change means bump + tag before it ships.**

A registry install of `onrush-cli` pins `onrush` and `onrush-test` to its exact
version. Cargo’s `.cargo_vcs_info.json` records the commit for Git comparisons.
Git installs pin the full checkout commit. An export without Git or Cargo
metadata needs `ONRUSH_RELEASE_REV` set to the full 40-character commit ID.

## CI on main

A pull request runs the full CI. A push to main whose tree already passed CI as a pull request
(the branch was up to date with main when it merged) runs only the `gate` and `warm` jobs: `warm`
compiles library and binary tests to refresh the dependency cache for new pull requests. Every
other push to main runs the full CI: a merge of a branch that was behind main, and a direct push.

The PostgreSQL job runs two groups with separate service databases. The data group
tests the ORM, APIs, jobs and clock. The apps group tests authentication, the CLI
and example apps. Both groups are required. When grouping packages in a Cargo
invocation, check the selected test names across all packages in that invocation.

For resource attribute changes, run `just pre-push` locally. It checks formatting, the generator
tests, default scaffold snapshots, integer-key file checksums and compiler snapshots for
supported field attributes and mismatched parent keys. The first run
builds the trybuild fixture. CI still runs the full compiler suite.

The workspace job runs four groups in parallel. Each uses `--workspace` so Cargo resolves
features across the same set of packages. The groups select targets before linking.
The ORM group covers the ORM. The web group includes views, live and the test harness.
The API group covers JSON, MCP, admin, authentication and jobs. The remaining group
includes library and binary tests. Cargo selects every test target with the same name together, so
some tests run in a different group from their package. The `compile_fail` and `no_prelude`
targets have a separate job.

With cargo-nextest installed, use `python3 scripts/workspace_tests.py web` to reproduce a group
(`orm`, `web`, `api` or `rest`). After changing the split, run `just check-test-groups` to compare each
binary path, test name and ignored flag against an unsplit build in the same target directory.
The check also fails if a binary runs twice or is missing.

Push small, low-risk changes straight to main, with no pull request: docs, changelog fragments,
typos and version pins. CI then runs once, in full, after the push. Fix a failure forward on main.
Open a pull request for code, for changes that span crates, for security work, and when several
branches are in flight.

### DuckDB builds

Clippy, rustdoc and the book use `scripts/ci_duckdb.py` to link the official
Linux x86-64 library. The script checks the release against both Rust crates
in `Cargo.lock` and verifies the archive digest before extracting the shared
library. It enables every feature except the two `duckdb` switches that
compile C++ from source. When changing the engine or its build flags, test
the bundled build locally too.

```sh
cargo test --locked -p onrush --features duckdb --lib analytics::
```

Keep the pinned version and checksum in the script and [report guide](docs/src/reports.md)
together. The [linked example](docs/src/reports.md#query-a-dataset-with-duckdb)
exercises the same SQL with the precompiled library.

## Compatibility policy before 1.0

Before 1.0, onrush keeps no deprecation periods. The release that ships a replacement also
removes the old API. Describe the replacement in a Breaking entry in the changelog.
Keep the guides focused on the current API. Skip version-by-version upgrade chapters. Do not add a `#[deprecated]`
shim for onrush's own API. The exception is a feature that an external protocol deprecates
(the MCP specification) while real clients still use it. Policy of 2026-12-07.

Experimental crates are outside this policy. They are `onrush-cluster` (feature `cluster`),
`onrush-webmcp` (feature `webmcp`) and `onrush-storage-cloud` (feature `storage-cloud`). A change
to them needs no Breaking entry. CI still builds and tests them.
See `docs/src/experimental.md` and ADR 0007.

"Scaffold-visible" means: anything under `crates/onrush-cli/src/`, any public
API that generated code calls (grep the generators for the symbol), the
template/layout contract (`onrush:layout`, `page_template`, …), and defaults
the scaffold bakes in (port, env vars, directory names).

CI's `scaffold-smoke` job runs every generator (`gen resource` in HTML and `--json`,
`auth`, `job`, `mcp`, `live`, `mailer`, `tailwind`) against a fresh scaffold, lets each
apply its own wiring at the `// rush:…` anchors, and compiles and tests the result against
the workspace at HEAD on every PR, so generator/API skew fails before merge. A change to
what a generator prints or inserts must keep the lane green without hand edits.

The same job runs `python3 scripts/try-apps.py`. Use `just try-apps` to build the CLI and
run the three [SQLite workflows](examples/starter-apps) locally.

`scripts/smoke-generate.py` dry-runs each generator first and checks its report against the files the real run changed (so a generator that would fall back to a printed recipe, or a report that misses a touched path, fails the lane); `scripts/smoke-wire.py` carries only the optional passkeys setup and the session for the
actor-owned CRUD fixtures, and anything else it needs to patch is a generator bug. Adding
or moving an anchor in `templates/app_lib.rs.in` / `app_main.rs.in` is scaffold-visible:
update the `--id i64` pins, the uuid snapshots and the generator documentation. What it
cannot check is that a release tag names the intended version and source
commit. The tag-triggered release guard verifies that separately.

That gap is now guarded. **Run `just release-check vX.Y.Z` before tagging** —
it asserts the tag matches the CLI version, plus
every version entry, doc pin and changelog section a bump has to move with it:

```sh
just release-check v0.63.1
```

`release-guard.yml` runs the same script when a `v*` tag is pushed, and also
builds the CLI at the tagged commit, scaffolds an app, and reads the pin out of
its `Cargo.toml`. Treat that as a backstop: by the time it fails, the bad tag is
published, and a published tag can only be marked bad, not moved. The pre-tag
run is the one that saves you.

## Documentation review

For each upgrade, check the project README, generated README and app instructions,
reference guides, tutorials, runnable examples, rustdoc and code comments against the
changed behavior. Update the affected material in the release branch. Check that the
examples still run and follow the tutorial commands in a fresh app when a generator
changes. Build the book with `mdbook build docs`. See the contributor documentation
section in `AGENTS.md` for the doctest setup.

## Release steps

1. **Bump the version** — one file, the root `Cargo.toml`:
   - `[workspace.package] version = "X.Y.Z"` (every crate inherits it via
     `version.workspace = true`), and
   - every internal `onrush-* = { path = "…", version = "X.Y.Z" }` entry in
     `[workspace.dependencies]` (the `version` field must match the crates'
     inherited version or cargo refuses to resolve).
   - Validate cheaply: `cargo metadata -q > /dev/null` (also refreshes
     `Cargo.lock`; commit it).
   - **Exception**: `crates/onrush-mailer/Cargo.toml`'s `onrush-jobs` entry is
     a direct `path` dependency with its own hardcoded `version = "X.Y.Z"`,
     not `workspace = true` — Cargo doesn't allow a member to narrow an
     inherited dependency's `default-features`, which this one needs (see the
     comment there). Bump it by hand alongside the root `Cargo.toml` edit, or
     `cargo metadata` will fail to resolve it against the rest of the bumped
     workspace.
2. **Changelog** — first fold the fragments that PRs left in `changelog.d/`
   into the unreleased section, and commit the result:

   ```sh
   python3 scripts/changelog.py collect --dry-run | less   # review
   python3 scripts/changelog.py collect                    # writes CHANGELOG.md, deletes the fragments
   ```

   Then, in `CHANGELOG.md`, retitle the unreleased section to
   `## X.Y.Z — YYYY-MM-DD` (today's date) and open a fresh
   `## X.Y+1.0 (unreleased)` (or the next planned version) above it. Once a
   version is tagged its section is frozen: post-tag work goes in the new
   section, never appended under a shipped heading.
   The tag must point at the commit that dated the section: bullets left under an
   `(unreleased)` heading above it mean the tag would ship them, and
   `just release-check` fails on that.
3. **Check the examples.** Update exact versions in the guide, `AGENTS.md`,
   `REFERENCE.md`, rustdoc and crate READMEs. Update the umbrella `html_root_url`
   and versioned API snapshots. Preserve the versions in historical records.
   Run `scripts/check-release-pins.sh vX.Y.Z` and rehearse all workspace
   archives on stable Cargo from a clean commit.

   ```sh
   cargo +stable publish --locked --dry-run -p 'onrush*'
   python3 scripts/publish.py
   ```

   The second command checks the planned order and registry owners without
   uploading. Review any ownership changes before proceeding.
4. **Merge** — land the bump PR on `main` with green CI (the `scaffold-smoke`
   job is the release gate: it proves the code the new tag will pin actually
   compiles what the CLI emits).
5. **Tag the merge commit** — immediately, before anything else lands on
   `main` (the tag must contain exactly what the bumped CLI pins).

   Check first, on the commit you are about to tag. This is the step that
   catches an inverted bump-and-tag, which withdrew v0.6.1 and v0.7.0:

   ```sh
   git fetch origin main
   git checkout <merge-commit-sha>
   just release-check vX.Y.Z        # must pass before the next command
   ```

   Then tag and push:

   ```sh
   git tag vX.Y.Z <merge-commit-sha>
   git push origin vX.Y.Z
   ```

   Pushing the tag starts `release-guard.yml`. It checks the version, tests
   the Git scaffold and verifies every archive before publishing. The script
   derives the dependency order from Cargo metadata and uploads the CLI last.
   The final job installs the CLI from crates.io and tests a new app.
   Never move a published tag.

   For the initial release only, store a short-lived token for new Onrush
   crates as `CARGO_REGISTRY_TOKEN` in GitHub Actions. Allow at least four
   hours for [new crate limits](https://crates.io/docs/rate-limits).
   Remove the secret after the first release. Configure
   [Trusted Publishing](https://crates.io/docs/trusted-publishing) for each
   crate using `onrush-rs/onrush` and `release-guard.yml` before the next tag.
   Future tags use the official action to obtain a short-lived token.

   On a partial upload, check the failure and rerun the failed job. It checks
   every existing owner and skips a version only when its checksum and archived
   commit match and it has not been yanked. Keep internal test dependencies
   path-only to avoid publication cycles. To repair the workflow on `main`
   and retry an unchanged tag, use
   `gh workflow run release-guard.yml --ref main -f tag=vX.Y.Z`. This runs
   the current publisher against a clean checkout of that tag.

6. **Publish the GitHub release.** After the tag guard passes, copy the dated
   changelog section into a notes file outside the checkout. Use absolute links
   to the tagged docs. Publish from the verified tag and check the Latest label.

   ```sh
   gh release create v0.63.1 --verify-tag --latest --title "Onrush 0.63.1" --notes-file "$notes"
   gh release view --json tagName,url
   ```

7. **Deploy the documentation.** The docs workflow holds deployment while the
   CLI version is missing from crates.io. Run `gh workflow run docs.yml --ref main`
   after the registry smoke test. Verify the homepage, feature links and guide.

## Homepage and guide

Run `scripts/build-pages.sh` with Rust and mdBook 0.4 installed. Serve
`target/pages` with `python3 -m http.server 8000 --bind 127.0.0.1 --directory target/pages`.
The site example renders the homepage and feature walkthrough in memory.
The guide lives at `book/`. All three work under a project path or a custom domain.

The docs workflow uploads the complete `docs-site` preview for seven days.
Private repositories and pull requests only build the preview. At public launch,
select GitHub Actions under Settings → Pages, then run the docs workflow on
`main`. Later site and guide changes on `main` deploy automatically.
