# Changelog

Unreleased entries are written as fragments in `changelog.d/` (see its
README) and folded in here at release time.

## 0.64.0 (unreleased)

## 0.63.1 — 2026-12-16

### Added

- Install the CLI with `cargo install --locked onrush-cli`. New apps use the same release of `onrush` and `onrush-test`. Git builds keep their commit pins.
- `rush doctor` and `rush upgrade --apply-pins` understand exact registry versions.
- The homepage and guide use the new swallow logo, lighter type and highlighted Rust examples.

### Fixed

- Packaged CLI builds read the release commit from Cargo’s archive metadata.

## 0.63.0 — 2026-12-16

### Added

- Public beta quick start, stability guidance, contribution guide and private security reporting instructions.
- A guided introduction on the example site with an install command and runnable examples.

### Fixed

- Internal test dependencies use local paths so that publishing the framework crates does not require the umbrella crate first.
