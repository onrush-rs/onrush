# Admin UI (onrush-admin)

The `onrush-admin` extension crate gives a `Resource` a writable HTML admin. You write no
template and no handler for each resource.

The admin does not run as `System`. Each read and each write runs as an explicit actor. By
default, that actor is the user who is signed in. The operator can switch to Anonymous or to
another user. The rules of the app then apply to that user, exactly as they apply in the app.

## Add the dependency

onrush is not on crates.io yet. Depend on it from git. Use the same release tag as the rest of
your app (the pin of the scaffold):

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["admin"] }
```

## Mount an admin

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# onrush::routes! {
#     resources "/posts" => derived Post;
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let app = Onrush::new(Config::for_test(), repo.clone()).startup().await?;
# let state = app.state().clone();
use onrush::prelude::*;
use onrush::admin::AdminResources;

let admin = Router::new()
    .admin_resource::<Post>("/admin/posts")
    .admin_resource::<Comment>("/admin/comments");
let router = PolicyRouter::browser(admin.merge(routes()), state);
# let _ = router;
# Ok(())
# })
# }
```

Mount the admin inside the browser pipeline. The pipeline gives the admin its session and its
CSRF check. A write outside it answers `500` and changes nothing. This includes the API
pipeline (`PolicyRouter::api`): it checks CSRF only when a session cookie comes with the
request.

Each `admin_resource` call gives the resource these routes:

| Route | Page |
|---|---|
| `GET {base}` | A paginated table (`?page=`, `?per_page=`; 25 by default, 200 at most; `?sort=field` or `?sort=-field` orders it) |
| `GET {base}/new`, `POST {base}` | The create form and the create |
| `GET {base}/{id}` | The record, its action forms, an edit link and a delete button |
| `GET {base}/{id}/edit`, `PATCH {base}/{id}` | The edit form and the update |
| `DELETE {base}/{id}` | The destroy (a form sends `_method=DELETE`) |
| `POST {base}/{id}/{action}` | A typed member action |
| `POST {base}/{action}` | A typed collection action, or a `many` action over checked rows |
| `POST {base}/_actor` | The actor picker (see below) |

## One engine

The admin pages are the engine of the derived pages (`onrush::crud`). The admin has no form
code and no validation code of its own.

- Forms come from `form_for`. Each form shows the writable columns only.
- The names of the columns follow the derived pages: `#[rush(title = "..")]` names a column, and
  `#[rush(hide(index, show, form))]` leaves it out of a page (layout only: for a secret, use `read_if` or `private`).
- A `belongs_to` key is named by its relation ("Category"). If the target has a `#[rush(label)]`
  column or a `label_with` function, the index and the show page print the label of the target,
  not the raw key. The label links to the admin page of the target when the app mounts one flat
  `admin_resource` for it. The admin reads the label as the **acting** actor. A row that the
  acting actor cannot read, or that does not exist, prints `(hidden)`.
- The create and edit forms show a `<select>` for a writable key, with the same rows. `choices`
  narrows the rows, as on a derived page. The select is a help only: the data layer still checks
  the key on write (see [Authorization](authorization-actors.md)).
- A column with `#[rush(read_if = path::fn)]` follows the **acting** actor, not the operator. When a manager acts as a cashier, the table, the show page, the form and the history have no value of a column that the cashier may not read (see [Field read rules](authorization-actors.md#field-read-rules)).
- Validation, the `422` re-render with the kept input, CSRF and the `_method` override work as
  they work on a derived page.
- Each typed action of the resource that projects to the HTML edge gets a form. A member
  action is on the show page. A collection action is on the index page. A `#[action(many)]`
  action is a button over the checkboxes of the index page.
  The `revoke_sessions` action of `onrush-auth` is an example. Declare it with `edges(html)`,
  and the show page of a user gets a "sign out everywhere" button. Gate it with a
  `#[policy(action = revoke_sessions)]`. Without it, the `update` policy decides. With
  neither, the owner rule refuses every user. The app's validation hook does not judge this
  write, so you can sign out a user whose row breaks an app rule (see `authentication.md`).
- The admin keeps its own URL base and its own chrome: a header, the actor banner and the
  picker. A template of the app, such as `posts_index.html`, never replaces an admin page.
- The admin pages speak the language of the visitor when the app installs a locale resolver
  (`onrush_i18n::error_pages_locale`). The messages are `onrush-admin-*` and the same
  `onrush-*` texts of the derived pages. The i18n chapter lists them.
- A `#[rush(private)]` column is in no list, no form and no page.

## Editing many-to-many links

On a writable flat resource, [an editable relationship](relationships.md#many-to-many)
gets its own multi-select on the edit page. Give the target a `#[rush(label)]`
column. The picker follows the current actor's visibility. Above 200 options
it [searches by text label](relationships.md#search-large-lists) with htmx.
Select up to 200 IDs. A stale selection returns 409. Save the selection
separately. Saving the ordinary fields leaves links alone. Create the record
first so that the links have an ID to reference.

## Every call runs as an explicit actor

No code path of the admin builds `System`. The seat that holds the actor refuses it.

- **A resource with an owner or a `#[policy]`** (it is actor-aware). The admin uses
  `repo.as_actor(actor)`. The owner rule and the `#[policy]` rules apply to the acting actor.
  A row that the actor cannot read is `404`. A write that a policy refuses is `403`. A new row
  belongs to the acting actor.
- **A resource that is not actor-aware.** Nothing scopes its rows, so the installed edge
  `Policy` must grant each write: `Create`, `Update`, `Destroy` and `Custom(name)`. No policy
  means deny. The policy receives the acting actor in `ctx.actor`. While the operator
  impersonates, it also receives the real actor in `ctx.impersonator` (see below).
- **Controls follow the acting actor.** The pages show a control only when the acting actor
  can use it (`can.create`, `can.edit`, `can.destroy`, `actions[].allowed`). This is cosmetic.
  Each route checks again on the server.

## The actor picker

Every admin page shows a banner:

> Acting as **Bea** (you are **Ada**)

The banner prints each user by the `#[rush(label)]` of the user model (or its `label_with`
function), when the app names that model with `Repo::builder().actor_model::<User>()` or
`claims_from::<User>(..)`. The labels are read as the signed-in operator, with the rule of the
derived pages. The banner never prints the label of a user whom the operator may not read. For
that user, and in an app without a user model, it prints the id that the operator chose: `user 2`.
The name from `AdminActorChoices`, if any, goes first: `Bea (user 2)`.

The banner has a reset control and a picker.

1. The default acting actor is the actor of the session (`conn.actor()`). The check for a
   revoked session applies.
2. The picker offers **Anonymous**, and **another user**. Type the id as a uuid or as an
   integer, to match the user key of the app.
3. A select list can replace the text box. Install `AdminActorChoices`:

```rust
# use onrush::prelude::*;
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
use onrush::admin::AdminActorChoices;

let app = Onrush::new(config, repo).manage(AdminActorChoices::new(|state| async move {
    // `state` is the `AppState`. Return `(id, label)` pairs.
    vec![(AnyId::from(1), "Ada".to_string()), (AnyId::from(2), "Bea".to_string())]
}));
# let _ = app;
# Ok(())
# })
# }
```

The list is a convenience only. The server accepts any valid id that the impersonation gate
allows. With a user model that has a label, an option prints the label of a user that the
operator may read. For any other user, it prints the name that you gave, then the id: `Bea (user 2)`.

Switching is a `POST {base}/_actor`. The browser pipeline checks its CSRF token. The form has
`mode` (`self`, `anonymous` or `user`), `user_id` or `choice`, and `return` (a local path).
The edge `Policy` is not asked about the switch. The switch changes only your own session, and
the impersonation gate decides who may choose another user.

The chosen actor is in the signed session under the key `_rush_admin_actor`. Only admin routes
read it. The stored value names the real actor too. When the real session ends, the choice ends
with it. A logout, a revoked session and a sign-in as another user all end it.

## Impersonation

Choosing a user other than yourself is impersonation.

> **Warning.** In development, each person who can open the admin can act as any user. This
> includes a visitor who is not signed in. The admin does not check who the real actor is. Only
> two gates apply: the admin is on in development and in-process tests only, and the Host must be an allowed
> development host. Do not expose a development server on a shared network.

- In development and in an in-process test (a `Config::for_test()` config), it is allowed for
  every actor.
- In production, it needs an explicit opt-in. The closure receives the **real** actor and
  returns `true` for each actor that may impersonate:

```rust
# use onrush::prelude::*;
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let config = Config::for_test();
# let repo = Repo::builder().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
use onrush::admin::AdminImpersonation;

let app = Onrush::new(config, repo).manage(AdminImpersonation::allow(|real: &Actor| {
    real.user_any_id() == Some(AnyId::from(1)) // only the user with id 1
}));
# let _ = app;
# Ok(())
# })
# }
```

- Without the opt-in, production can act only as yourself or as Anonymous. The picker hides the
  user form, and the server answers a user choice with `403`.
- The server checks the opt-in on every request. A stored choice that the opt-in no longer
  allows has no effect.

### A policy for admins only

The edge `Policy` answers for the acting actor (`ctx.actor`), so the rights of that user apply.
While the operator impersonates, `ctx.impersonator` is `Some(real)`: the signed-in session actor,
after the revocation check. On every other request it is `None`.

Use the two fields for two questions:

1. **Who may operate the admin?** Ask this about the operator: `ctx.impersonator`, else
   `ctx.actor`.
2. **What may the request do with the data?** Ask this about `ctx.actor`.

```rust

use onrush::prelude::*;

#[onrush::resource]
struct Note {
    #[key] #[auto] id: Uuid,
    #[rush(required)] body: String,
}

struct AdminOnly;

#[async_trait]
impl Policy for AdminOnly {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        let is_admin = |actor: &Actor| actor.user_any_id() == Some(AnyId::from(1));
        // 1. Only an admin operates the admin, also while the admin acts as another user.
        let operator = ctx.impersonator.as_ref().unwrap_or(&ctx.actor);
        if !is_admin(operator) {
            return Err(Error::forbidden("admins only"));
        }
        // 2. The data question is for the acting actor.
        if resource.is::<Note>() && action == Action::Destroy && !is_admin(&ctx.actor) {
            return Err(Error::forbidden("only an admin destroys a note"));
        }
        Ok(())
    }
}
# fn main() {}
```

With this policy, an admin who acts as user 2 sees only the rows of user 2 on an actor-aware
resource, and cannot destroy a note. User 2 cannot open the admin.

### The audit event

Each write made while the acting actor differs from the real actor emits one `tracing` event,
after the write ends. It also covers a refused write: a refusal of the edge `Policy`, a record
that the acting actor cannot read or update, and invalid input. The `new` and `edit` form pages
write nothing, so they emit no event.

| Field | Value |
|---|---|
| target | `onrush::admin::audit` |
| `real_actor` | `user:7` or `anonymous` |
| `acting_actor` | `user:2` or `anonymous` |
| `resource` | The model name, for example `Post` |
| `operation` | `create`, `update`, `destroy`, or the name of an action |
| `id` | The record id (an action over many rows lists its ids) |
| `outcome` | `ok`, `invalid`, `denied` or `error:{status}` |

The start of an impersonation, and a refusal of one, emit an event with `operation=impersonate`.

To route the events, filter on the target. For example, `RUST_LOG=onrush::admin::audit=info`
shows them. To send them to a file, add a `tracing_subscriber` layer with
`Targets::new().with_target("onrush::admin::audit", Level::INFO)`.

### The audit event and the audit trail

The audit event is a log line. It is not a record that you can query. It covers refused writes
too, and every resource.

The [audit trail](audit-trail.md) is a database table. A resource that carries `#[rush(audited)]`
writes one row for each change, in the transaction of the change. A write that the admin makes
while impersonating, on an audited resource, produces both. The event says that the admin did
it. The row says what changed. The row names the acting user and, as the `impersonator`, the
real operator.

On an admin mount of an audited resource, the show page has a **History** section. It lists the
latest 100 rows of the trail of the record, newest first. A `private` field shows "changed (value
not recorded)". The derived show page has its own History section: see the [audit trail](audit-trail.md).

## Gating

These gates apply to every admin mount.

- **Development and in-process tests only, unless you opt in.** Everywhere else, each admin
  route answers with the styled `404` of the framework, before it reads the database. A test
  that boots the app from `Config::for_test()` opens the admin like development, so the test
  can drive it. If the app installs an edge `Policy` on the admin's router group, the test
  asks it, as production does (reads and writes both), so a test can assert that only admins
  open the back office. With no `Policy`, a read and a write on an actor-aware resource need none.
  `config.test_harness = false` turns on every production rule. `RUSH_ENV=test` with `Config::from_env()` does **not** open it: a deployed
  server in the test environment (a staging or preview host) follows the production rules.
  The Host header is client input, so the loopback rule alone is not a gate. To lift this gate, install
  `.manage(onrush::admin::allow_in_production())`. If you call the function and discard the
  result, the admin stays off. Protect the admin with authentication or a private network.
- **Allowed Host.** Development and in-process tests need an allowed Host: a loopback name, or a name in
  `DevHosts`. A refusal is a `403` with a short plain-text reason. `TestClient` sends
  `Host: localhost` for you.
- **A Policy outside development and in-process tests.** The installed edge `Policy` must grant each operation,
  `List` included. No policy means deny. An in-process test that installs a `Policy` asks it in the same way. A page that shows again after a refused action asks
  the policy too: the index asks for `List`, and the record page asks for `Show`.
- **No flat page for a `#[rush(parent)]` resource.** A flat page of a child would skip the read
  scope of its parent. `admin_resource` panics at boot and names the column and the nested
  form. Mount the child under its parent (next section).

## Nested pages for a child

A child with `#[rush(parent)]` gets admin pages under its parent. Name the parent and each
child in one call:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] body: String,
#     #[rush(parent)] #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
use onrush::prelude::*;
use onrush::admin::AdminResources;

let admin = Router::new().admin_resource_nested::<Post>("/admin/posts", |nest| {
    nest.child::<Comment>("/comments")
});
# let _ = admin;
```

The call mounts the pages of `Post` as `admin_resource` does. It also mounts the seven pages
and the typed actions of `Comment` at `/admin/posts/{post_id}/comments`. The placeholder is the
parent type in snake case plus `_id`, as in `routes!`.

- Every page opens the parent first, as the acting actor. A hidden, missing or malformed
  parent is a `404`. The admin then reads and writes the child through
  `repo.as_actor(actor).under::<Post>(id)`. It is never `System`.
- A child of another parent is a `404`, on every route. A create stamps the parent key. A form
  cannot send another key or move a child.
- The show page of the parent links to each child index. Each child page links back to the
  parent.
- The banner, the picker and the impersonation gate work as on a flat mount. The picker
  returns to the child page. The picker route is the one of the parent (`{base}/_actor`).
- Outside development, and in an in-process test that installs a `Policy`, the edge `Policy` must also grant `Show` on the parent, for each
  child page. The policy gets the id of the parent.
- A child that is not actor-aware needs the edge `Policy` to grant each write. The policy sees
  the acting actor in `ctx.actor` and the real operator in `ctx.impersonator`. An actor-aware
  child follows its owner rule and `#[policy]`, on top of the parent's read scope.
- A write made while impersonating is audited with `resource` set to the child.
- The call panics at boot when a child has no `#[rush(parent)]` column or one that names
  another parent, and when the parent is itself a child. Nesting has one level.
- The call also panics when a child segment overlaps a route of the parent: `/edit`, an
  action of the parent, or another child.

## Test the admin

The admin is open under `Config::for_test()`. See "Testing the admin" in [Testing](testing.md) for a recipe: sign in, open the admin, act as another user, submit a form, and assert the impersonator in the audit trail.

## Limits

- The forms leave out a `#[rush(readonly)]`, `parent` or `actor` foreign key, as the derived pages
  do. A server must set it.
- A writable foreign key with no `<select>` (for example, the target has no label) is
  a plain input when it is `required`. When it is optional, the form leaves it out.
- No auto-discovered index of resources. Link your own page to each `admin_resource` base.
- The index has no filtering, sorting or search.
- The admin copy is in English unless the app installs a locale resolver (see "One engine").
- A user id in the picker is not checked against a user table. An unknown id acts as a user
  that owns nothing.
