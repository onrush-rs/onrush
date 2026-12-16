# ADR 0020 — API gaps from the second POS run

- Status: **accepted** (2026-12-10). The maintainer approved the direction: fix each finding of
  the second POS dogfooding run "airtight". "Implementation deviations" (the last section)
  records where the code differs.
- Snapshot: file and line references are for `main` at `98b6258b` (release 0.29.0 plus the 0.30
  work up to #440).
- Source: `scratch-pos2/COMPARISON.md`, findings N8, N9, N10 and 3.1.
- Related: ADR 0004 (typed actions on every edge), ADR 0014 (hide CRUD operations), ADR 0015
  (reference scope on write), ADR 0016 (MCP tool scopes).

## 0. Decisions in one paragraph

1. **Nested children (N8a).** On the generated edges, the data layer decides an operation
   without an edge `Policy` only when a data-layer rule covers it. An actor-aware resource has
   rules for every operation. A plain child under an actor-aware parent (up the chain) has one
   for its **reads** only: the parent's read rule. So JSON and MCP now list and show such a
   child with no `Policy`, and its writes and typed actions stay deny-by-default. A chain with
   no actor-aware link stays deny-by-default for every operation. The derived pages do not
   change.
2. **Read-only mounts (N8b).** `JsonApi::resource_read_only::<R>(base)` and
   `Mcp::resource_read_only::<R>()` mount the read routes and tools only.

3. **Test overrides (N9).** `Config::manage_override(value)` replaces a managed value at boot.
4. **Parent key in actions (N10).** `ActionContext::parent_id::<P>()`. No new hook on the derived
   `create`: a collection action is the tool for a server-set create.
5. **Flat references (3.1).** `rush gen resource X post:references` writes derived pages.

## 1. N8a: a nested child that is not actor-aware

### 1.1 What exists

- `onrush-json/src/nested.rs` `gate` asked `R::rush_actor_aware()`. A child with no `#[rush(actor)]`
  and no `#[policy]` took the deny branch (`authorize`, "no authorization policy is configured
  for this API", `onrush-web/src/authz.rs:631`). So `GET /api/orders/{id}/lines` was a `403` with no
  `Policy`.
- `onrush-mcp/src/crud.rs` `tool_for` and `many_tool_for` set `data_layer_decides = actor_aware`
  and had the same effect: a tool error.
- The data layer says the opposite. `ActorRepo::under` (`onrush-orm/src/repo.rs`, doc of `under`)
  states that a child that is not actor-aware "is as open as its parent". The derived pages ask
  only the data layer for such a child, and
  `parent_cases::case_plain_child_is_as_open_as_its_parent` pins it.
- The JSON and MCP nested tests used `AllowAll` for a plain child, so the mismatch was never run
  without a policy.
- A parent read goes through `load_parent_row`. For a parent that is **not** actor-aware this is
  a trusted read (`trusted_gate`): anyone reads it.

### 1.2 Options

1. **Make the derived pages deny** a plain child without an edge `Policy`. Rejected: the data
   layer rule is documented and tested, and every existing derived app would break.
2. **Document the difference.** Rejected: the finding asks for one rule.
3. **Open every parent-scoped child on JSON and MCP.** Rejected: under a parent that is not
   actor-aware the parent read is trusted, so this would open the whole chain to anyone and drop
   the deny-by-default rule.
4. **A child inherits the gate of its parent.** Accepted.

### 1.3 Decision

`Resource::rush_data_layer_gates_reads()` (hidden, with a default body) is
`rush_actor_aware() || RUSH_PARENT.is_some_and(|link| (link.parent_gated)())`. `ParentLink` gets
the field `parent_gated: fn() -> bool`, which the derive sets to the parent's own
`rush_data_layer_gates_reads`. So the answer climbs the chain: it is true when an actor-aware
resource exists up the chain, and false for a chain of plain resources.

- JSON: the nested `gate` skips the deny-by-default rule for `Action::List` and `Action::Show`
  when `rush_data_layer_gates_reads()`, and for every action when `rush_actor_aware()`.
  `deny_unguarded` (the `many` routes) asks `rush_actor_aware` only. An installed `Policy` is
  still asked first.
- MCP: `data_layer_decides = actor_aware || (read_tool && parent.gated)`, where `read_tool` is
  the built-in `list` or `show`. The `_many` tool asks `actor_aware` only.
- Derived pages and the Rust API do not change.

Writes (decided at validation). The first cut opened writes too: "whoever can read the parent
reads and writes the child", the rule of the data layer and of the derived pages. That made
the canonical example dangerous: a `Post` whose `#[policy(read)]` shows published posts to
anyone, with a plain `Comment` child mounted on JSON, let an anonymous caller create, edit and
delete every comment of a published post, with no `Policy` installed. Before this ADR the same
mount was a `403`. A read rule says who may see a row. It says nothing about who may change the
rows under it, and the JSON and MCP edges are deny-by-default where no rule decides. So the
edges open only the reads. To open the writes, install an edge `Policy` or give the child rules
of its own (an owner column, or `#[policy(read)]` with the write policies: a resource with a
policy and no owner column reads nobody by default). The derived pages keep the data-layer rule,
which is their documented rule for every resource that is not actor-aware ("guard its
routes"). A chain with no actor-aware link gets nothing new: JSON and MCP deny every route
without a `Policy`.

## 2. N8b: read-only mounts

### 2.1 What exists

`#[rush(operations(..))]` narrows every edge at once (ADR 0014). A mount cannot be narrowed on
its own. The POS wrote an edge `Policy` that refuses writes to make a public catalogue.
A policy does not remove the routes, the OpenAPI operations or the MCP tools.

### 2.2 Options

1. `.resource::<R>(base).read_only()` (a modifier on the last mount). Rejected: it needs hidden
   "last mount" state in the builder.
2. A second parameter on `resource`. Rejected: a breaking change for every call.
3. **A second method.** Accepted: `resource_read_only`.

### 2.3 Exact API

```rust,ignore
JsonApi::new().resource_read_only::<Product>("/api/catalogue")   // nested bases work too
Mcp::new("shop").resource_read_only::<Product>()
```

- JSON: routes `GET {base}`, `GET {base}/{id}`, `GET {base}/schema`. `POST`, `PUT`, `PATCH`,
  `DELETE` on the collection and member paths are `405`. No typed action (member, collection,
  `many`) has a route (`404`, or `405` where the path shares a member route). The OpenAPI
  document and `/schema` list only `list` and `show`. `#[rush(operations(..))]` still narrows
  further.
- MCP: the tools `{name}_list` and `{name}_show` only, with the scope class `Read`. The other
  tools are unknown to the endpoint.
- Reads follow the scope of the resource and an installed `Policy`, as on a full mount. The
  derived pages and the Rust API are not affected. A second, full mount of the same resource
  elsewhere is not affected (JSON: another base; MCP: a tool name registered twice is a startup
  panic, so a full and a read-only registration of one resource on one `Mcp` conflict).
- There is no error to name: the call is a missing route or tool.

## 3. N9: a seam for test doubles

### 3.1 What exists

`AppState::manage` runs only before the state is shared, so `build_app` owns every managed value.
The generated auth tests put a `Mailer` on the router as an `Extension`: a handler sees it, a job
(`ctx.get::<Mailer>()`) does not. The POS branched on `config.environment.is_test()` in
`build_app` and put its OAuth test client in the production MCP config.

### 3.2 Options

1. `build_app_with(config, |app| app.manage(..))` in the scaffold. Rejected: every app edits
   `build_app`, and an old app has no seam until it does.
2. `onrush_test::TestApp::override::<T>(v)`. Rejected: `build_app` returns an `Onrush` that has
   started, and the state is shared by then.
3. **A list of overrides on `Config`, applied by `startup()`.** Accepted. Tests already pass a
   `Config` to `build_app`, so no signature changes, no scaffold edit and no test branch.

### 3.3 Decision and exact API

```rust,ignore
let config = Config::for_test().manage_override(MemoryMailer::new()); // T: Clone + Send + Sync
let (app, router) = my_app::build_app(config).await?;
```

- `startup()` applies every override after the app's own `.manage(..)` and before the boot steps. An
  override wins whatever the order in `build_app`, and a boot step sees it. A type the app does not
  manage is added. A second override of one type replaces the first. The replaced value logs at
  `debug`, not `warn` (it is the point).
- Each build copies the value (`T: Clone`), so one `Config` can build several apps and the test
  keeps its own handle (a `MemoryAdapter` shares its mailbox between clones).
- `Config::validate` refuses an override in production (`Config::manage_override is for tests`).
- Only a value that the app reads from the state after `startup()` is replaced. A value that
  `build_app` copies earlier (into a router or a job runner) keeps the production value. The book
  says so.
- A double that is not a managed value (the POS OAuth client) still needs a seam in `build_app`.
  The book shows the pattern: `build_app` reads `state.get::<TestClients>()`, which is `None` in
  production, and the test overrides it. This is data, not an environment branch.
- `Config` gets the public field `overrides: ManagedOverrides` (an opaque type with `Default`).
  A struct literal that writes every field and has no `..` no longer compiles (a breaking
  change). A literal with `..Config::for_test()` keeps compiling.
- The scaffold's generated auth tests use it. The old `Extension<Mailer>` lookup in the generated
  handlers stays for an app that already layers one.

## 4. N10: the parent in an action, and a server-set create

### 4.1 What exists

Every nested run already passes the parent guard to the engine (`run_collection(.., guard)`,
`run_member_in_tx`). `ActionContext` did not keep it. The derived `create` is `create_step`
(`onrush-web/src/crud.rs`, `pub(crate)`): it casts `conn.input()` and writes no `put`.

### 4.2 Decision

- `ActionContext::parent_id::<P>() -> Result<P::Id>` reads the guard. It is set on every edge,
  because every edge reaches the engine through `under`. A run with no parent, or under another
  parent type, is a `500` that names both (a bug in the action). It works for member actions too.
- No `ResourcePages::prepare_create`. The `validate` hook has no database. `extend_context` only adds
  keys to a page. A server-set create is a **collection action** that takes the writable fields
  with `args(..)`, reads other rows through `ctx.tx()` and the parent through `ctx.parent_id`, and
  `put`s the result. It runs through the create path (rules, hook, policies), it has an edge
  on JSON, MCP and the derived index form, and `#[rush(operations(..))]` can hide the plain create.
  A second create hook would give two ways to do one thing, and a derived `create` that diverges
  from the JSON and MCP `create`. The book (Resources & the ORM) says this in one place.

## 5. 3.1: flat references on derived pages

### 5.1 What exists

`derived_blockers` listed every `references` field, so `rush gen resource Comment post:references`
wrote a controller. The derived form already renders a foreign key as a `<select>` when the target
has `#[rush(label)]` and a text input when it has none (ADR 0017), and the data layer checks a key
from a client (ADR 0015).

### 5.2 Decision

- A plain (not `{actor}`) `references` field no longer blocks the derived output. The FK stays
  writable (`#[rush(required)]` for a uuid), so the form carries it.
- `{actor}` references keep the controller (the owner column is not on the form). A resource with an
  `{actor}` column and a plain reference also keeps it: its isolation test needs a parent row.
  `--id i64` and attachments are unchanged.
- The generator reads the target's file. When it has no `#[rush(label)]` (or no file), it prints a
  note that names the target and the field.
- The generated test follows the JSON test: a fresh database has no parent row, so
  `create_refuses_an_unknown_parent_and_lists` asserts the `422` (`is not a valid choice`), and a
  comment says how to seed a parent. The lifecycle tests that need a record (create, show, update,
  delete) are dropped for this shape, since none can run without a parent. `new_form_renders` stays.
- Scope cut: the generator does not create the parent through the repo. That needs the parent's
  required fields and their types, which only a source parser could guess, and it would be wrong for
  a hand-edited model. The refusal test is deterministic and says what to do.

## 6. Test plan

- JSON nested, plain child under an actor-aware parent, no `Policy`: list and show work for an
  anonymous and a signed-in caller, a hidden parent is `404`, and create, update (`PUT`,
  `PATCH`), destroy and a typed action are `403` for both and for the parent's owner. Nothing is
  written. A plain grandchild under a plain child of an actor-aware root reads the same way. A
  plain child under a plain parent: `403` for reads and writes.
- MCP: list and show work, the write tools and the typed action are tool errors for a stranger
  and for the parent's owner.
- Read-only JSON: flat and nested; writes and actions are `405` or `404`, nothing is written, the
  OpenAPI document and `/schema` list reads only, a full mount of the same resource still writes.
- Read-only MCP: `tools/list` has exactly the read tools, the write tools are refused.
- Override: replaces a managed value before boot steps, adds a missing one, survives a second build
  from a cloned config, and a production config refuses it. The generated auth tests (41) pass
  through it in a scaffolded app.
- `parent_id`: collection actions on the derived pages, JSON and MCP, and member and collection
  actions through the Rust API (SQLite and PostgreSQL: `collection_cases`); a run with no parent and
  one under the wrong type are `500`.
- Generator: a flat reference writes derived pages (no controller), the note, the refusal test; the
  `{actor}` and `--id i64` cases keep the controller; snapshots and pins re-blessed. A scaffolded
  app runs the generated tests.
- Removal: restore `actor_aware`-only gating (the plain-child tests fail on MCP and JSON);
  ignore the `read_only` flag (the read-only tests fail); skip the override loop in `startup`
  (the override tests fail); drop the guard from `ActionContext::new` (the four `parent_id` tests
  fail).

## 7. Implementation deviations

- Validation narrowed N8a to reads (section 1.3, "Writes"), renamed the hidden method to
  `rush_data_layer_gates_reads`, and made the `Config` field public with an opaque type, so
  `..Config::for_test()` keeps compiling (the introspect tests use it).
- `Onrush::manage` after `startup()` keeps an override of the same type (found at validation:
  it replaced the override).
- The first cut of N8a used `parent.is_some()`. The root of a chain that is not actor-aware has a
  trusted parent read, so that opened the chain to anyone. `ParentLink::parent_gated` makes the
  answer climb the chain (section 1.3).
- `Mcp::resource` and `Mcp::resource_read_only` of one resource on one `Mcp` conflict (a tool name
  registered twice is a startup panic), so a full and a read-only MCP mount of one resource need two
  `Mcp` values.
- Not done: PostgreSQL lanes for the JSON, MCP and web items (SQLite only: those edges add no SQL).
  The `ctx.parent_id` data-layer case runs on both.
