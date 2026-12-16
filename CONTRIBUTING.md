# Contributing to Onrush

A report that shows where you got stuck in a new app is useful. Include the exact command, expected result and the first relevant error. Use synthetic data. Report security issues through [the private channel](SECURITY.md).

## Try an unreleased commit

From a clean checkout of a commit already on `onrush-rs/onrush`, run this command to install its CLI. You need read access to that repository.

```sh
cargo install --locked --git https://github.com/onrush-rs/onrush --rev "$(git rev-parse HEAD)" onrush-cli
```

Continue with `rush new field_notes` in the [quick start](README.md#run-your-first-app). Both generated Onrush dependencies should use that same commit.

## Work on the framework

Clone the project with Git so the CLI can identify its source revision. Install Rust 1.95 through rustup. Run commands from the workspace root.

```sh
cargo build --locked -p onrush-cli
cargo test --locked -p onrush-cli --bin rush
cargo run --locked -p blog --example editor_review
```

The CLI tests need permission to bind a local socket. To exercise generated apps against your checkout, run `python3 scripts/try-apps.py` after building the CLI. This creates temporary SQLite projects and removes them on exit. A normal `rush new` uses Git dependencies and cannot fetch your unpushed commits.

## Before opening a pull request

1. Add a test that demonstrates the behavior. Test affected paths with both an allowed and a denied actor when changing access rules.
2. Run `cargo fmt --all --check` and `cargo test --locked -p <affected-crate>` with the package name substituted. Use `cargo clippy --locked -p <affected-crate> --all-targets -- -D warnings` for lint checks.
3. For generator changes, inspect a fresh app and run its generated tests. Review changes to snapshots before accepting them. See [the release checklist](RELEASING.md).
4. Update examples, the relevant tutorial and reference pages together. For site or guide changes, install mdBook 0.4.x and Python 3.9 or newer. Run `scripts/build-pages.sh` to render both and check their links. [Preview the result locally](RELEASING.md#homepage-and-guide).
5. For user-facing changes, add a [changelog fragment](changelog.d/README.md). Leave the workspace version and release tags to maintainers.

Describe the user-visible change, how you tested it and any remaining limitations. Keep one problem per pull request. Never attach a real database, a secret, a session or an unredacted log.
