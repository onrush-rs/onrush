# Releasing onrush

## The rule

**Any scaffold-visible or breaking change means bump + tag before it ships.**

`rush new` and generator dependency recipes pin every generated onrush dependency
to the full Git commit used to build the CLI (`rev`, not a mutable tag). The CLI
build script embeds `git rev-parse HEAD`; archive builds must supply the full
40-character `ONRUSH_RELEASE_REV`. Release builds must use a clean tagged checkout.
The release guard checks that both scaffold pins equal the release checkout's commit.
Tags remain release names and installation selectors, and must match the workspace version.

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
3. **Doc pins** — generated scaffolds use the immutable source revision embedded
   by the CLI build script. Hand-written installation examples use release tags;
   update those examples to the new release:

   ```sh
   # the version you are moving OFF, escaped — e.g. v0\.13\.0 when cutting v0.14.0
   grep -rn 'vX\.Y\.Z' --exclude-dir=target --exclude-dir=.git \
     --exclude-dir=book --exclude=CHANGELOG.md .
   ```

   Grep for the *old version string*, not for `tag = "…"` — the pins are not
   all written the same way, and a `tag = "…"`-shaped `sed` silently misses
   `dependencies.md`'s `cargo add --git … --tag vX.Y.Z` form. As of v0.14.0 the
   hits are: 17 chapters under `docs/src/`, `README.md`, the illustrative pins
   in this file and `AGENTS.md`, `onrush-storage-cloud`'s README, the
   umbrella's crate-level doc example in `crates/onrush/src/lib.rs`, and the
   illustrative invocations in `justfile` and `scripts/check-release-pins.sh`.
   Since v0.22.0 the CLI install commands (`cargo install --locked --git … --tag
   vX.Y.Z onrush-cli` in `README.md`, five chapters and `examples/site`) are
   hits too: an untagged install builds `main`, whose scaffold pins an
   unreleased commit.

   One version string has no `v` and so escapes that grep: the umbrella's
   `#![doc(html_root_url = "https://docs.rs/onrush/X.Y.Z")]` in
   `crates/onrush/src/lib.rs`. Move it to the new version too (`just
   release-check` fails while it lags). A bare-version grep (`X\.Y\.Z`) also
   hits `#[deprecated(since = "X.Y.Z")]` attributes. Leave these historical versions alone.

   `just release-check vX.Y.Z` (step 5) verifies the pin-*shaped* hits, so a
   missed `tag = "…"` fails rather than shipping stale. It deliberately does not
   police prose that merely cites a version — the two lines just above are
   exactly that, and they are yours to keep current by reading this step.

   Two kinds of hit must **not** be rewritten: statements of fact about an
   older release (`presence.md`'s "presence ships in v0.4.0") and historical
   records (`CHANGELOG.md`). Read each hit rather than blanket `sed`-ing.

   Also check crate READMEs for the inverse: a crate added *after* the last tag
   tells readers to depend on `branch = "main"` because no tag contains it
   (`onrush-storage-cloud` did). Once the release ships it, that note becomes
   wrong and should go back to a normal tag pin.

   Skipping this step is how the docs came to pin `v0.4.0` for 92 commits —
   including a whole MCP protocol migration — while `main` moved on.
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

   A bump that lands without this step leaves every documented
   `tag = "vX.Y.Z"` line unresolvable (v0.16.0 did). `just release-check` with
   no argument asks `git ls-remote --tags origin` and fails while the tag the
   docs pin is missing; run it by hand after
   merging (CI does not run it without a tag). Offline it only warns; set
   `ONRUSH_REQUIRE_REMOTE_TAG=1` if you script it and want that to fail too.

   `release-guard.yml` re-runs the same checks on the pushed tag. If it fails
   there, the tag is already public — mark the release bad and cut the next
   patch rather than moving the tag.
6. **Publish the GitHub release.** After the tag guard passes, copy the dated
   changelog section into a notes file outside the checkout. Use absolute links
   to the tagged docs. Publish from the verified tag and check the Latest label.

   ```sh
   gh release create v0.63.1 --verify-tag --latest --title "Onrush 0.63.1" --notes-file "$notes"
   gh release view --json tagName,url
   ```

7. **[future] Publish to crates.io** — check namespace ownership first.
   Publish in dependency order, waiting for each
   index update. Before publishing, verify ownership of **every** publishable workspace
   crate using the generated inventory below. Stop on an unclaimed or unexpected
   owner; never continue past a name collision or substitute a registry package
   for an internal crate. Namespace ownership requires release-owner verification.
   Everything in a tier can go in any order once the tier above
   it has landed:

   ```
   1  onrush-core  onrush-macros  onrush-pubsub
   2  onrush-cluster  onrush-orm  onrush-presence  onrush-view
   3  onrush-web
   4  onrush-admin  onrush-auth  onrush-channels  onrush-i18n  onrush-jobs
      onrush-json  onrush-live  onrush-mcp  onrush-storage-cloud  onrush-test
   5  onrush-introspect  onrush-mailer  onrush-webmcp
   6  onrush            # the umbrella
   7  onrush-cli        # last: its scaffold pins this release commit
   ```

   The generator below computes the *minimum* constraint and will place
   `onrush-cli` in tier 3. The table above pushes it later on purpose —
   publishing later than required is always safe, and if a run aborts partway, a
   released CLI pointing at a half-published release is the worst thing to leave
   behind. `onrush` genuinely belongs last of the libraries: since the extension
   crates became optional dependencies of the umbrella (an app enables `auth`,
   `mailer`, … as *features* of one pinned dependency rather than adding a git
   line per crate), every crate in tiers 4 and 5 must be on the index before it
   can go up.

   Regenerate this list rather than hand-editing it — a new crate is easy to
   forget, and three were missing from the version of this list that predated
   v0.5.0:

   ```sh
   cargo metadata --no-deps --format-version 1 | python3 -c '
   import json,sys
   m=json.load(sys.stdin)
   p={x["name"]:x for x in m["packages"] if x.get("publish")!=[]}
   d={n:{y["name"] for y in v["dependencies"]
         if y["name"] in p and y["kind"] in (None,"build")} for n,v in p.items()}
   done=set()
   while len(done)<len(p):
       t=sorted(n for n in p if n not in done and d[n]<=done)
       if not t: sys.exit("cycle: "+", ".join(sorted(set(p)-done)))
       print("  ".join(t)); done|=set(t)'
   ```

   **Internal dev-dependencies must stay path-only** — `onrush-core = { path =
   "../onrush-core" }`, never `{ workspace = true }`. Cargo only strips a
   dev-dependency from the published manifest when it carries no version
   requirement; inheriting from `[workspace.dependencies]` brings
   `version = "X.Y.Z"` along, and crates.io then demands that version already
   exist. For example, a versioned test dependency on the umbrella in
   `onrush-auth` would create a cycle because the umbrella depends on
   `onrush-auth`. The release check rejects these edges before tagging.

   Check before a publish run:

   ```sh
   cargo metadata --no-deps --format-version 1 | python3 -c '
   import json,sys
   m=json.load(sys.stdin); n={x["name"] for x in m["packages"]}
   bad=[(p["name"],d["name"]) for p in m["packages"] if p.get("publish")!=[]
        for d in p["dependencies"]
        if d["name"] in n and d["kind"]=="dev" and d["req"]!="*"]
   print(bad or "ok")'
   ```

   Two other things that bite on a workspace this size:

   - **Rate limits.** crates.io throttles *new* crate names, and 23 of them in
     one sitting will hit it. Mail help@crates.io ahead of the run, or you
     stall halfway with a partially published framework.
   - **`--dry-run` can't rehearse this.** Until a crate's dependencies are
     actually on crates.io, `cargo publish --dry-run` fails exactly the way a
     real publish would. Only tier 1 gets a meaningful rehearsal.

## Homepage and guide

Run `scripts/build-pages.sh` with Rust and mdBook 0.4 installed. Serve
`target/pages` with `python3 -m http.server 8000 --bind 127.0.0.1 --directory target/pages`.
The site example renders the homepage and feature walkthrough in memory.
The guide lives at `book/`. All three work under a project path or a custom domain.

The docs workflow uploads the complete `docs-site` preview for seven days.
Private repositories and pull requests only build the preview. At public launch,
select GitHub Actions under Settings → Pages, then run the docs workflow on
`main`. Later site and guide changes on `main` deploy automatically.
