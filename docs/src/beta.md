# Beta scope

Onrush is ready for feedback on real applications. Start with a small workflow you can check end to end. Keep a backup before trying a new release on existing data.

## What to try first

Use Rust 1.95 or newer. The repository pins Rust 1.95 for CI. SQLite works out of the box. PostgreSQL has its own integration tests. Run concurrency tests on the database you deploy.

The main feedback areas are resource definitions, forms, derived pages, authorization, migrations, tests and generators. Use the same scoped data operations when you add JSON or MCP. A plain `Repo` is a trusted handle. A public demo resource without access rules is open to everyone who can reach its routes.

## What can change

Before 1.0, a release can change public APIs without a deprecation period. Read the release notes, pin one revision across dependencies and rerun your tests. Generated controllers and templates live in your app. Changing the framework dependency leaves those copies in place.

Treat `cluster`, `storage-cloud` and `webmcp` as experimental. Check their runtime requirements and failure modes separately. A passing SQLite test gives no assurance about cluster behavior or cloud storage. For production, practice a restore and test your own mail, storage and authentication configuration.

## Where to send feedback

For a bug, include the CLI version, Rust version, operating system, database and a small synthetic example. Follow [the contribution guide](https://github.com/onrush-rs/onrush/blob/main/CONTRIBUTING.md). Use [the private reporting policy](https://github.com/onrush-rs/onrush/blob/main/SECURITY.md) for security issues.
