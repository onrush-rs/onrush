#!/usr/bin/env bash
# Runs the combined code checks. Verify browser and infrastructure settings separately.
set -euo pipefail
: "${TEST_DATABASE_URL:?Set TEST_DATABASE_URL to an isolated real PostgreSQL database; this gate must not skip}"
case "$TEST_DATABASE_URL" in
  postgres://*|postgresql://*) ;;
  *) echo 'TEST_DATABASE_URL must use postgres:// or postgresql://; SQLite cannot satisfy this gate' >&2; exit 1 ;;
esac
cd "$(dirname "$0")/.."
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test -p onrush-orm --features postgres --test postgres --locked
cargo test -p onrush-auth --features onrush-orm/postgres --test reset_atomic --locked -- --ignored
cargo test -p onrush-jobs --features onrush-orm/postgres --test jobs --locked -- --ignored
cargo test -p onrush-auth --features passkeys --locked
cargo test -p onrush-mcp --features oauth-external,oauth-cimd --locked
cargo deny check
