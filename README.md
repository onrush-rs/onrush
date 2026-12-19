# Onrush

**Build a Rust web app from one resource definition.** Start with HTML pages, add a JSON API or give an agent MCP tools. Scoped reads and writes share the same access rules.

[Get started](docs/src/getting-started.md) · [Build a blog](docs/src/build-a-blog.md) · [Reference](REFERENCE.md) · [Changelog](CHANGELOG.md)

## Run your first app

Use Rust 1.95 or newer. SQLite is bundled. The first build downloads and compiles dependencies.

For an untagged build, [install by revision](CONTRIBUTING.md#try-an-unreleased-commit) and start below at `rush new`.

```sh
cargo install --locked onrush-cli
rush new field_notes
cd field_notes
rush gen resource Note 'title:string{required,max_length=140}' body:text
cargo test --test notes_crud
cargo run
```

Open [localhost:4321/notes](http://localhost:4321/notes). Create a note, then try submitting an empty title. The generated test exercises the same form through the router.

This local example lets anyone who can reach the app edit notes. Before sharing it, [add authentication](docs/src/authentication.md) and [scope access](docs/src/authorization-actors.md).

## What did the generator write?

Look in `src/resources/note.rs`. The model describes the data and the rules for accepting it.

```rust
use onrush::prelude::*;

#[onrush::resource]
pub struct Note {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 140)]
    pub title: String,
    #[rush(required, textarea)]
    pub body: String,
}
```

The generator also adds a route to `src/lib.rs` and a test in `tests/notes_crud.rs`. Onrush renders the default pages. Use `rush eject Note` to edit their templates, or `rush gen resource AuditEntry --model-only event:string` to keep a table internal.

## Try a real workflow

| Goal | Start here |
|---|---|
| Give two editors separate draft queues | [Publishing, monitoring and booking examples](examples/starter-apps/README.md) |
| Preview a correction and keep its history | [Editor tutorial](docs/src/tutorial/editor-review.md) |
| Add nested resources and many-to-many links | [Relationships](docs/src/relationships.md) |
| Tune slow database lookups | [Declare indexes and check query plans](docs/src/indexes.md) |
| Share one resource across HTTP and agent tools | [JSON API](docs/src/json-api.md) and [MCP](docs/src/mcp.md) |
| Detect unusual behavior and notify an operator | [Observability](docs/src/introspection-observability.md) |

## Beta status

Install [onrush-cli](https://crates.io/crates/onrush-cli) to get the `rush` command. `rush new` pins `onrush` and `onrush-test` to the same version as the CLI. Before 1.0, releases can change APIs and generated code. Read the [beta scope](docs/src/beta.md) for experimental features and current limits.

[Contribute](CONTRIBUTING.md) · [Report a security issue privately](SECURITY.md) · [MIT license](LICENSE)
