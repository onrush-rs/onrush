# ADR 0001 — Resource spec & actions (the extension foundation)

- Status: **accepted (phased)** — Phases A, B, and C implemented. The
  `#[derive(Resource)]` macro covers constraints, relationships, identities, and
  custom-action declarations; `Actions::run` dispatches actions by name (CRUD + custom).
  Remaining: a type-erased dispatcher in the registry (for fully generic callers) and
  the Phase D ecosystem crates.
- Amended in 0.26: the string form (`#[rush(actions(..))]` with a hand-written
  `Actions::custom`) is removed. Typed actions (`#[onrush::actions]`, ADR 0004) are the only
  way to declare an action. The examples below show the original design.
- Context: discussion on whether rush can support an Ash-style extension ecosystem,
  where adding a dependency yields capability generated from a resource (e.g.
  `onrush-json` → a JSON API, `onrush-ai` → MCP tools, `onrush-auth` → authentication).

## 1. Problem

Ash's leverage comes from a **declarative, introspectable resource spec** plus a
**uniform action abstraction**. Extensions read that spec and generate behavior. rush
started with a *thin* resource: `Resource::permitted()` (field names) + a `changeset`
closure + the generated Toasty CRUD bridge. That's enough for a single hand-written
controller, but not enough for generic extensions — there is no machine-readable
description of a resource's fields, relationships, or operations to generate *from*.

`onrush-json` (merged) proved the consumption pattern — generic-over-`Resource` handlers
behind a blanket trait impl — but it could only read field names/types. To unlock
`onrush-ai` / `onrush-auth` / admin / OpenAPI, the resource needs a richer spec.

## 2. Decision

Grow the resource into an introspectable spec consumed by trait-driven extension
crates. Concretely:

1. **`ResourceSchema`** — a `&'static`, `Serialize`-able description of a resource:
   name, writable attributes (with types), and (Phase A) its **actions**; later, its
   relationships, identities, and per-attribute constraints.
2. **`ActionSpec`** — every operation described uniformly (`kind`, `accepts`,
   `member`, `returns`, `mutating`). Standard CRUD is generated; custom actions come
   with the proc-macro phase. This is the abstraction extensions enumerate.
3. **A process-wide registry** (via [`inventory`]) so extensions can *discover* every
   resource without the app enumerating them — the basis for an admin UI, an
   aggregate schema/OpenAPI document, or an MCP tool list.
4. **Extensions stay generic over `Resource`** (blanket impls / generic builders),
   the idiomatic Rust analogue of Ash's compile-time transformers. Rust has no
   cross-crate compile-time DSL state, so the "generation" happens as runtime,
   trait-driven, generic code over the spec — with arguably better type safety.

## 3. Why not compile-time transformers (the Ash mechanism)?

Elixir/Spark accumulates one DSL per resource that transformers from many extensions
all read and rewrite at compile time. Rust proc-macros see only their own input token
stream; there is no shared, cross-macro compile-time state. The faithful substitute is
**runtime trait composition over an introspectable value** (`ResourceSchema`) plus a
registry. It covers the practical value (JSON, AI tools, admin, auth) while keeping
everything statically typed.

## 4. Target data model (north star)

```rust
struct ResourceSchema {
    name: &'static str,
    primary_key: &'static str,
    attributes:    &'static [AttributeSpec],   // name, type, nullable, writable, pk, constraints
    relationships: &'static [RelationshipSpec], // belongs_to/has_many/... target by *name*
    identities:    &'static [IdentitySpec],     // unique keys (upsert, auth lookups)
    actions:       &'static [ActionSpec],
}
struct ActionSpec {
    name: &'static str, kind: ActionKind, accepts: &'static [&'static str],
    arguments: &'static [Argument], member: bool, returns: Returns, mutating: bool,
}
```

Relationships reference their target **by name** (a `&'static str`), not by type, to
avoid recursive generics / object-safety problems; resolution happens at runtime via
the registry.

**Execution** stays separate from description (the schema is pure data):

```rust
trait Actions: Resource {
    async fn run(repo: &Repo, action: &str, input: ActionInput) -> Result<ActionOutput<Self>>;
}
```

One uniform `run` is the whole leverage: an extension *enumerates* `schema.actions`,
exposes them in its protocol, and *dispatches* through `run`. For type-erased callers
(an MCP server, an admin), the registry stores a JSON-in/JSON-out runner per resource.

## 5. How extensions consume it

- **onrush-json**: map each `ActionSpec.kind` → HTTP verb/route; `/schema` serializes the
  spec (→ OpenAPI later); an aggregate index lists every registered resource.
- **onrush-ai**: each `ActionSpec` → one MCP tool; input JSON-schema from
  `accepts`+`arguments`+constraints; `mutating == false` ⇒ a read-only annotation; the
  handler calls `Actions::run`.
- **rush-admin**: iterate the registry; render lists from attributes, forms from each
  action's `accepts`/`arguments`/constraints.
- **onrush-auth**: a `User` resource with an `email` identity + custom `register`/`sign_in`
  actions; strategies dispatch via `run`; reuses rush's signed sessions.

## 6. The single-source-of-truth question (gates the rich spec)

Today validations live in an opaque `changeset = |p| {…}` closure, so the schema can't
see constraints. Populating constraints/relationships/custom-actions honestly requires
a **`#[derive(Resource)]` proc-macro** that reads field attributes and generates the
schema *and* the changeset from one declaration:

```rust
#[derive(Resource, toasty::Model, Serialize)]
#[rush(actions(publish))]
struct Post {
    #[key] #[auto] id: i64,
    #[rush(required, max_length = 140)] title: String,
    #[index] author_id: i64,
    #[belongs_to(key = author_id, references = id)] author: toasty::Deferred<User>, // Toasty's own
}
```

Constraints/actions are rush's `#[rush(...)]`; relationships reuse Toasty's attributes.

## 7. Constraints / trade-offs

- **Proc-macro cost** (Phase C): more build time, but removes the two-sources-of-truth
  problem (validations declared once).
- **Toasty coupling**: relationships are **read from Toasty's own** `#[belongs_to]`/
  `#[has_many]`/`#[has_one]` field attributes (in the token stream the derive already
  sees), so there's no second source of truth; the derive excludes those relation fields
  from the writable scalar columns.
- **`inventory` & dead-code**: relies on linker-section registration; `inventory` is
  designed to survive DCE. Resources must be linked into the binary to register
  (always true for ones the app uses).
- **Erased dispatch needs `Serialize`**: the registry stores schemas (no bound); a
  JSON runner needs `R: Serialize` and is therefore registered separately/opt-in.

## 8. Phased plan

- **Phase A (this change, non-breaking):** add `ActionSpec` and generate the standard
  CRUD actions into `ResourceSchema.actions`; add the `inventory` registry +
  `onrush_orm::schemas()`; upgrade `onrush-json` to surface actions in `/schema` and add an
  aggregate `schema index` endpoint. No new declaration syntax; nothing breaks.
- **Phase B (done):** the `Actions::run` execution trait — uniform dispatch by action
  name. CRUD names are handled by a provided default (it calls the `Repo`); the derive
  emits an empty `impl Actions` so every resource gets it; custom actions route to
  `Actions::custom`, which the app implements. **Remaining:** a *type-erased* JSON runner
  in the registry (so a fully generic caller — an MCP server — can dispatch without `R`;
  it needs `R: Serialize`, so it's opt-in per resource, future `onrush-ai` work).
- **Phase C (done):** `#[derive(Resource)]` proc-macro (`onrush-macros`): model fields +
  per-field `#[rush(...)]` constraints (`required`, `min_length`/`max_length`, `min`/`max`,
  `skip`), **Toasty's own** `#[belongs_to]`/`#[has_many]`/`#[has_one]` relationships and
  `#[unique]` identities (no second declaration), and `#[rush(actions(...))]`
  custom-action declarations — all from one declaration; path-resolves onrush-orm via
  `proc-macro-crate`. (It initially coexisted with the older field-list bridge macro,
  which it fully superseded; that macro was removed in 0.9.0.)
- **Phase D (started):** ecosystem crates over the spec. **Done:** `onrush-ai`
  (`McpServer::new().resource::<R>().routes("/mcp")` exposes each resource action as an
  MCP tool — input schema from field constraints; `tools/call` runs through
  `Actions::run`; type-erased dispatch per opt-in `R: Actions + Serialize`) and
  `onrush-auth` (Argon2id + signed-session login, on the resource layer). **Next:**
  `rush-openapi`, `rush-admin`. `onrush-auth` surfaced a gap to revisit: rush has no
  **generic query-by-field**, so "find user by email" stays app-side (Toasty's typed
  query) — a generic unique-lookup on identities would remove that.

## 9. Unique-field lookups

rush originally had no by-field query (only `fetch` by id), which forced auth's
"find user by email" to be app-side. `Repo::find_by(field, value)` closes that for the
common case: `#[derive(Resource)]` reads the model's `#[unique]` *text* fields and
generates a `rush_find_unique` bridge that dispatches to Toasty's generated
`filter_by_<field>` — so the lookup stays restricted to columns the database actually
indexes uniquely (returns at most one row), and there's still no arbitrary
where-by-column. It's the minimal capability auth/upsert need, not a general query DSL.

[`inventory`]: https://docs.rs/inventory
