# Changelog

Unreleased entries are written as fragments in `changelog.d/` (see its
README) and folded in here at release time.

## 0.65.0 (unreleased)

## 0.64.0 — 2026-12-19

### Added

- `rush gen resource` accepts `'status:string{index}'` and repeatable `--index venue_id,day`. It checks column names and avoids duplicate indexes on reference keys.
- `Repo::index_advice` reports slow equality lookups and overlapping indexes. The development agent and MCP expose `index_advice` and `explain_query` for SQLite and PostgreSQL.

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
