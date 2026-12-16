# ADR 0023 — A typed edge policy (`ResourceRef`) and a per-mount `Mcp::resource_without`

- Status: **accepted** (2026-12-09). The maintainer approved the direction (dogfood findings 5.11 and 5.7).
- Snapshot: file references are for `main` at `838c9cc9` (0.29.0 plus the 0.30 work).
- Evidence: `scratch-pos2/COMPARISON.md`, findings 5.11 and 5.7; run 1, `NOTES.md` step 5.

## 1. Context

### 1.1 The policy matched a resource by string (5.11)

`Policy::authorize` (`crates/onrush-web/src/authz.rs`, the trait near line 585) took `resource: &str`.
A policy matched it with `match (resource, action)` or `resource == "Order"`. Two faults follow.
A typo (`"Ordr"`) compiles. It then allows or denies the wrong resource without a sound.
A rename of the struct does not reach the string. The `Action` half was already typed.

Every edge built the string from `R::resource_schema().name`: JSON (`onrush-json/src/lib.rs`
`authorize`), MCP (`McpCtx::authorize`, `crud.rs`), derived HTML, admin pages, the choices and the
reference reader in `onrush-web`.

### 1.2 The MCP tool list shows tools that always refuse (5.7)

`Mcp::resource::<Order>()` lists `order_create`. In the POS app the create policy refuses everyone,
and a collection action `order_open` is the only way to make an order. The client sees a tool that
cannot work. `#[rush(operations(..))]` hides the tool, but on every edge (HTML, JSON, schema).

### 1.3 Token scopes (ADR 0016)

The MCP edge checks the scope of a tool class before the tool runs. An edge `Policy` cannot read
the scopes of the token, so a rule such as "refund needs `orders:refund`" must live in the tool.

## 2. Options

**Item 1.**

- A. Keep `&str`. Add `ctx.resource_is::<R>()`. Rejected: two ways to match, and the string stays.
- B. Replace `&str` by a `ResourceRef` value: a `Copy` handle with `is::<R>()`, `name()` and
  `schema()`. Chosen. Pre-1.0 policy: replace, no parallel API, no shim.
- C. Make `Policy` generic over the resource type. Rejected: one policy serves many resources.

Identity of a typed `ResourceRef` is the Rust type (`TypeId`), not the schema name. The schema
name is the bare struct name, so `a::Account` and `b::Account` share it. Nothing refuses that at
boot: `Repo::register` takes both (with distinct `#[table]` names), `JsonApi` mounts both at two
bases, and two `Mcp` endpoints can each hold one behind one shared policy. A name match would let
`is::<a::Account>()` allow `b::Account` (the class of bug of the ADR 0015 review). The registry of
choices and references (`RegisteredChoices`) gains `type_id`, so it gives a typed reference too.

A hand-written MCP tool can still guard a thing with no type: `ResourceRef::named("reports")`.
A named reference has no `TypeId`. It never equals a typed reference, `is::<R>()` is `false` for
it, and the policy matches it with `is_named("reports")` (which is `false` for every typed
reference). So neither side can be confused with the other by a shared name.

Refusing duplicate schema names at registration was the other option. It was rejected: it breaks
apps that legitimately keep two same-named models in two modules, and it would not protect a
policy that two separately-built routers share.

**Item 2.**

- (a) A per-mount narrowing `Mcp::resource_without::<R>([Action::Create, ..])`. Chosen. The tool is
  not registered, so no token and no policy reaches it on this endpoint.
- (b) Filter the list by asking `may_create` for the caller. Rejected. A listing must stay cheap
  and cacheable (ADR 0016 and #439 made token listings `private`). A per-caller probe costs a
  policy call and a row read for each tool on each listing. A create policy that reads the row
  has no row to read.
- JSON: the same narrowing is not cheap. `JsonApi` threads `read_only` through the router, the
  nested mount, `/schema` and OpenAPI. A second dimension means a new state in each of them.
  The JSON edge also has no tool list: a missing route is an ordinary `405`. Not done. A client of
  JSON that needs fewer operations uses `resource_read_only` or `#[rush(operations(..))]`.

**Scopes.** Add `AuthzContext::scopes: &[String]` (and `has_scope`). It is small: the MCP context
already holds the scopes, and it builds the `AuthzContext` for each call. Done.

## 3. Decision and exact API

```rust
// onrush_web::authz (also in the prelude)
#[derive(Clone, Copy)]
pub struct ResourceRef { /* name, schema */ }
impl ResourceRef {
    pub fn of<R: Resource>() -> Self;                 // typed: identity is TypeId::of::<R>()
    pub const fn named(name: &'static str) -> Self;   // a guard with no resource type
    pub fn is<R: Resource>(&self) -> bool;            // compares the type; false for `named`
    pub fn is_named(&self, name: &str) -> bool;       // only a `named` reference matches
    pub fn name(&self) -> &'static str;               // for logs, not for decisions
    pub fn schema(&self) -> Option<&'static ResourceSchema>;
}                                                      // Debug, Display, Eq (typed: by type)

trait Policy {
    async fn authorize(&self, ctx: &AuthzContext<'_>, resource: ResourceRef,
                       action: Action, id: Option<AnyId>) -> Result<()>;
}
fn enforce(policy, ctx, resource: ResourceRef, action, id) -> Result<()>;
McpCtx::authorize(&self, resource: ResourceRef, action, id) -> Result<()>;

AuthzContext { /* .. */ pub scopes: &'a [String] }
AuthzContext::with_scopes(self, &'a [String]) -> Self;
AuthzContext::has_scope(&self, &str) -> bool;

Mcp::resource_without::<R>(self, hidden: impl IntoIterator<Item = Action>) -> Self;
```

`resource_without` takes `Action::{List, Show, Create, Update, Destroy}` for the built-in tools and
`Action::Custom("name")` for a typed action (its `{name}_many` twin goes with it). A `Custom` name
that is no typed action of `R`, and a built-in operation that `R` does not have, panic at startup:
`Mcp::resource_without::<Order>: the resource has no typed action `payy``. A typo cannot leave a
tool exposed.

`McpCtx::authorize` takes a `ResourceRef` too. A hand-written tool that guards a thing with no type
writes `ResourceRef::named("reports")`.

## 4. Migration and breaking impact

Breaking: each `impl Policy` changes `resource: &str` to `resource: ResourceRef`. A comparison
`resource == "Post"` becomes `resource.is::<Post>()`. `resource.name()` gives the old string.
Each caller of `enforce` or `McpCtx::authorize` passes a `ResourceRef`. `AuthzContext` is
`#[non_exhaustive]`, so the new `scopes` field is not breaking. The CLI templates write only
`AllowAll`, so they do not change.

## 5. Test plan

- `crates/onrush-mcp/tests/resource_without.rs`: the tool list without `create` and `destroy`; a
  typed action left out by name; a misspelled name panics; a policy that matches by type; the
  `ResourceRef` equality and `Display`.
- `crates/onrush-mcp/tests/tool_scopes.rs`: the policy sees the scopes of the token.
- `tests/typed_policy.rs` in `onrush-web` (derived actions, collection actions, `many`, index
  buttons), `onrush-json` (every route) and `onrush-mcp` (every tool, two endpoints): a policy
  that allows only `Post` refuses `Comment` and a same-named `other::Post`, and each reverse.
  A policy that matches `is_named("Post")` matches none of them.
- Every existing policy test changed to the typed signature. They cover JSON, MCP, derived HTML,
  admin and the nested pages.
- Removal checks: a `resource_without` that keeps every tool fails two tests; a context that drops
  `with_scopes` fails the scope test.
- No data-layer change, so no PostgreSQL lane has new cases.

## 6. Implementation deviations

- Review (2026-12-10): the first cut compared names, and `of::<Order>() == named("Order")`. The
  identity is now the `TypeId` (section 2), `from_schema` is gone (every edge has the type, or the
  registry's `type_id`), and `is_named` is new. Removal checks: a name comparison in `is` fails the
  same-named tests on all three edges; a wrong `type_id` in the choices or references registry
  fails the existing select and label tests; an untyped reference in the MCP tools, the index
  views or the admin check fails the new tests and two admin tests.
