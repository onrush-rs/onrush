# ADR 0014 — Hide CRUD operations on every edge

- Status: **accepted** (2026-12-09).
- Related: ADR 0001 (resource schema and actions), `docs/src/resources-orm.md`, `docs/src/mcp.md`, `docs/src/json-api.md`.

## Context

A resource that has no `update` or `destroy` still got both on every edge. The derived pages, the JSON routes, the MCP tools and the OpenAPI document listed them. A policy that always refuses was the only way to disable them. The call then failed with a 403, and an MCP client saw a tool that could never work. The schema is built in `ResourceSchema::actions` (`crates/onrush-orm/src/resource.rs`). The CRUD `ActionSpec`s there already carry an `edges` mask, and MCP already filters its tools with `enabled_on`.

## Options

1. **Per-edge opt-out** (`JsonApi::resource::<R>(..).only(..)`, `Mcp::resource_only(..)`). It needs one call for each edge, and the edges can disagree. The derived pages and `/schema` still list the operation.
2. **Detect a constant deny.** The macro cannot see through a policy body. A runtime probe is a guess.
3. **One resource-level attribute** that narrows the CRUD `ActionSpec`s. Every edge reads the same schema, so they agree.

## Decision

Option 3.

```rust
#[onrush::resource]
#[rush(operations(list, show, create))]
struct LedgerLine { /* .. */ }
```

- The attribute takes `list`, `show`, `create`, `update` and `destroy`. The default is all five.
- The macro calls `ActionSpec::not_exposed()` on each CRUD spec that is not listed. It clears the edge mask. `ActionSpec::enabled_on(edge)` and `ResourceSchema::exposes(name, edge)` answer for every edge.
- Derived HTML: `admin_check` answers 404 for a hidden operation, and the pages drop the matching controls. JSON: the member and collection routes mount only the listed verbs (405 for the others), and the OpenAPI document and `/schema` leave them out. MCP: `tools/list` omits them. Admin follows the derived HTML rule.
- Rust code is not an edge. `repo.destroy`, jobs and seeds still run the operation. Policies and owner scope stay in force for the operations that remain.
- Compile errors: an empty list, an unknown name, a repeated name, a second `operations` key.

## Consequences

- A hand-written `impl Resource` has no CRUD specs. `exposes` returns `true` for it, so nothing changes.
- An index page that links to `show` leads to a 404 if the resource hides `show` but keeps `list`. The docs say so.
- The change is additive. No existing resource sets the attribute.

## Test plan

`crates/onrush/tests/operations.rs` has four tests: the JSON routes (405 and the OpenAPI document), the MCP tool list, the derived HTML (404 and the missing controls), and the schema. The macro errors have compile-fail checks in `onrush-macros`.

## Implementation deviations

A typed action keeps its own `#[action(edges(..))]`. The attribute does not cover actions, by design: an action is already opt-in. A collection action still creates rows when `create` is left out.

Found in validation and fixed:

- The live streams of a derived mount (`GET {base}/live`, `{base}/{id}/live`) did not pass `admin_check`, so a resource without `list` or `show` still opened them. They now answer `404` for an operation that is not exposed.
- The index page of a trusted resource set `can.create` without asking the attribute, so it showed `New` for a resource without `create`.
- `routes!` cannot read the attribute: a `derived` line still declares all seven routes, and a `path!` to a hidden one compiles and answers `404`.
- The test plan gained a `tools/call` by name of a hidden MCP tool (`unknown tool`), the trusted `New` button and the live streams. The derived-page test matched an escaped `href`, so its "no edit link" check could not fail; it now matches the link text.
