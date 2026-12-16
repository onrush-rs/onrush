# Run the local checks together. CI runs its workspace tests in parallel.
check: fmt clippy test features docs

# Fast checks for changes to resource attributes, generator rules and diagnostics.
pre-push: fmt
    cargo test --locked -p onrush-cli --bin rush -- generators::tests:: snapshots:: pins::
    cargo test --locked -p onrush-macros --test compile_fail -- ui trybuild=unknown_attribute.rs trybuild=cascade_unknown_attr_with_use.rs trybuild=typo_private_still_fails.rs trybuild=parent_wrong_key_type.rs

# Build and test three fresh SQLite apps. Keep them with `python3 scripts/try-apps.py --output DIR`.
try-apps:
    cargo build --locked -p onrush-cli
    python3 scripts/try-apps.py

# Verify the three CI groups against an unsplit nextest build.
check-test-groups:
    python3 scripts/workspace_tests.py verify

fmt:
    cargo fmt --all --check

clippy:
    cargo clippy --workspace --all-targets -- -D warnings

test:
    cargo test --workspace

# Feature-gated lanes off by default — a plain `cargo test --workspace` above
# never compiles or runs these, so CI lints and tests each separately.
features:
    cargo clippy -p onrush-core -p onrush-web -p onrush --features onrush/otel --all-targets -- -D warnings
    cargo clippy -p onrush-mailer --features smtp --all-targets -- -D warnings
    cargo test -p onrush-mailer --features smtp
    cargo clippy -p onrush-introspect --features jobs --all-targets -- -D warnings
    cargo test -p onrush-introspect --features jobs
    cargo clippy -p onrush-auth --features oauth --all-targets -- -D warnings
    cargo test -p onrush-auth --features oauth
    cargo test --locked -p onrush --features admin,i18n-error-pages,i18n-icu --test icu_derived
    cargo clippy -p onrush-mcp --features oauth-cimd --all-targets -- -D warnings
    cargo test -p onrush-mcp --features oauth-cimd --all-targets
    # The umbrella's extension features: --all-features proves every `pub use`
    # resolves, the bare build proves the default stays extension-free.
    cargo clippy -p onrush --all-features --all-targets -- -D warnings
    cargo clippy -p onrush --all-targets -- -D warnings
    # The tests' self dev-dependency enables extensions; --lib is the bare library.
    cargo clippy -p onrush --lib -- -D warnings
    cargo build -p blog --features postgres

docs:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps

# Asserts the tag matches the version the CLI stamps into every scaffold, plus
# the version entries, doc pins and changelog section a bump has to move with
# it. Tagging before bumping published a stale pin twice (v0.6.1, v0.7.0) and
# both releases were withdrawn — a published tag can't be moved.
#
# The same script runs in CI on a tag push (`release-guard.yml`), but that is a
# backstop: by then the bad tag exists. With no tag the tree is checked for
# internal consistency AND `git ls-remote --tags origin` must list the tag the
# docs pin, so that mode fails until the tag is pushed (run it after a bump
# merges and is tagged; on a bump branch pass the tag instead).
#
# Run BEFORE tagging, with the tag you intend to cut: `just release-check v0.63.1`
release-check tag="":
    ./scripts/check-release-pins.sh {{ tag }}

# Opt-in: needs a running Postgres (CI's `postgres` job uses a postgres:16
# service container). Point TEST_DATABASE_URL at your own instance.
test-postgres:
    TEST_DATABASE_URL=postgres://postgres:onrush@localhost:5432/onrush_test cargo test -p onrush-orm --features postgres --test postgres
