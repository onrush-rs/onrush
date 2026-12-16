# Relationships

You declare relationships **once, to Toasty**.
onrush reads the `#[belongs_to]`, `#[has_many]` and `#[has_one]` attributes from the model.
From these attributes, onrush builds:

- the `RelationshipSpec`s of the schema
- typed handles for loading
- generator support
- defined destroy semantics

The many-to-many shorthand expands into a Toasty path through a join resource.

## Declaring both sides

This is the standard pair: a `Comment` that belongs to a `Post`:

```rust

use onrush::prelude::*;

#[onrush::resource]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 140)]
    title: String,
    // The inverse side. `HasMany` (an alias of `toasty::Deferred<Vec<_>>`) keeps the collection lazy: ordinary queries
    // do not pay for it. `.preload(Post::COMMENTS)` loads it when you ask.
    #[has_many]
    comments: HasMany<Comment>,
}

#[onrush::resource]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 500)]
    body: String,
    // The FK column: a plain scalar that you can write, validate and query.
    // `#[index]` is REQUIRED for the has_many of the parent to register.
    #[index]
    post_id: Uuid,
    // The relation field: lazy by default. It pairs with has_many of Post.
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
}
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# Ok(())
# })
# }
```

Each piece has a purpose:

| Declaration | On | Required? | What it gives you |
|---|---|---|---|
| `post_id: Uuid` + `#[index]` | child | yes | The FK column. It is an ordinary writable attribute. It is in `permitted()`, has a typed `Comment::POST_ID` handle, and takes `#[rush(...)]` constraints. The index is mandatory for the parent side to register. |
| `#[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>` | child | yes | The relation. The schema shows it as `RelKind::BelongsTo` (with the FK recorded). It is not a writable scalar. It has a typed `Comment::POST` handle for `.preload(...)`. |
| `#[has_many] comments: HasMany<Comment>` | parent | **no, but strongly recommended** | The inverse side. It gives you `Post::COMMENTS` for `.preload(...)`, the relation accessors of Toasty, and **defined destroy semantics** (next section). Without it, a `belongs_to` still works for everything on the child side. |

Two Toasty rules apply:

- **Pairing is by field name.** A `#[has_many]` pairs automatically with the `belongs_to` field of the child that has the **name of the parent model** (snake_case): `Post` ↔ `post`.
  For any other field name, put `#[has_many(pair = <field>)]` on the parent.
- **`Deferred` or eager.** A relation field can be eager (`Vec<Comment>`, `Post`).
  Then *every* query loads it.
  A relation field can also be lazy (`HasMany<…>`, `BelongsTo<…>` or `HasOne<…>`, the prelude aliases of `toasty::Deferred<…>`).
  Then nothing loads it until you call `.preload(...)` (or use the accessors of Toasty).

`ActorRepo` reads (`query`, `list`, `fetch`, …) refuse these relations:

- an eager relation to an **actor-aware** model (`#[rush(actor)]`)
- an eager relation to a plain `toasty::Model` with no `Resource` impl (onrush cannot see what it loads, so it fails closed)

Every query would load the children. The children are not owner-scoped, so the rows of another owner would come back.
Make that field `Deferred` (see [Authorization](authorization-actors.md)).

Generated code and the examples use `Deferred` everywhere.
You state your loading intent at the query, and you never pay for it implicitly.
The schema build rejects eager cycles (two models that eagerly load each other). `Repo::connect` then fails.
For a nullable FK, wrap the target: `Option<Uuid>` + `Deferred<Option<Post>>`.

## Many-to-many

A post can have several tags. Each tag can belong to several posts.
Keep one row in `PostTag` for each pair. The join can hold extra information,
such as why you chose the tag for that post.

```rust
use onrush::prelude::*;

#[onrush::resource]
struct Post {
    title: String,
    #[many_to_many(through = PostTag, editable)]
    tags: ManyToMany<Tag>,
}

#[onrush::resource]
struct Tag {
    #[rush(label)]
    name: String,
    #[many_to_many(through = PostTag)]
    posts: ManyToMany<Post>,
}

// The link has its own ID, plus a unique pair. The note describes this use
// of the tag, so it belongs here rather than on every post with that tag.
#[onrush::resource]
#[unique(post_id, tag_id)]
struct PostTag {
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: BelongsTo<Post>,
    #[index]
    tag_id: Uuid,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
    #[rush(default = "")]
    note: String,
}

# #[tokio::main]
# async fn main() -> Result<()> {
#     let repo = Repo::builder().register::<Post>().register::<Tag>().register::<PostTag>().connect("sqlite::memory:").await?;
#     repo.sync_schema().await?;
#     let post = repo.create_with::<Post>(Changeset::new().put(Post::TITLE, "A day in Gdańsk")).await?;
#     let city = repo.create_with::<Tag>(Changeset::new().put(Tag::NAME, "Cities")).await?;
#     let travel = repo.create_with::<Tag>(Changeset::new().put(Tag::NAME, "Travel")).await?;
repo.attach_with(&post, Post::TAGS, &city,
    Changeset::new().put(PostTag::NOTE, "Cover photo")).await?;
repo.attach(&post, Post::TAGS, &travel).await?;

let posts = repo.query::<Post>()
    .filter(Post::TAGS.any(Tag::NAME.eq("Travel")))
    .preload(Post::TAGS)
    .all().await?;
assert_eq!(posts[0].tags.get().len(), 2);

repo.sync(&post, Post::TAGS, [city.id]).await?;
assert_eq!(repo.list::<PostTag>().await?[0].note, "Cover photo");
repo.detach(&post, Post::TAGS, &city).await?;
assert_eq!(repo.count::<Tag>().await?, 2);
# Ok(())
# }
```

Use `#[onrush::resource]` on each endpoint. The macro reuses a direct
`HasMany<PostTag>` or adds one named `tags_links`. Declaring the reverse field
lets you query `Tag::POSTS` and cascade link deletion from either side. Deleting
a link leaves both endpoints in place.

The join needs its own key, two distinct endpoint types, indexed writable keys
that match their IDs, and a unique pair in either order. Use the conventional
names `post`, `post_id`, `tag` and `tag_id`. Links use hard deletes.
Register all three resources. The [generator walkthrough](tutorial/relationships.md#share-tags-between-posts)
writes these declarations for you.

- `attach` adds a missing link. `attach_with` sets extra fields on insert.
  Repeating either call keeps existing fields. Use an ordinary join update to change them.
- `sync` replaces the set in one transaction. Duplicate IDs count once.
  Pass `[]` to clear it. A failed insert or removal rolls the entire edit back.
- `.any(...)` and `.none(...)` filter posts in SQL. Use `.get()` only after a preload.
  For protected links or targets use `repo.as_actor(actor).related(&post, Post::TAGS).await?`.
  This checks each resource's read rules separately. Scoped preloads and predicates
  through a protected resource are refused.
- A scoped write locks the post, checks update permission and checks access to
  the targets and join rows. Join policies, validation and auditing still apply.

Add `editable` only on the side you want to expose. This enables a separate
picker on derived and admin edit pages, [JSON](json-api.md#relationship-ids)
and [MCP](mcp.md#relationship-tools) on flat mounts. New links need defaults
for any extra required data. For user-supplied link details, write an action
or controller using `attach_with`. Run the full example with
`cargo run -p blog --example post_tags`.

### Search large lists

With up to 200 visible options, the form shows the full list. With more rows
and a text `#[rush(label)]` column, derived and admin forms use htmx to search
the database. Each search returns up to 30 matches plus the visible current
selection. Enter more of the label to narrow the results. A search accepts up
to 256 bytes. It applies the target's read policy and the field's `choices` filter.

An editable link picker still accepts at most 200 selected IDs. It sends the
original IDs with the new selection. If somebody else has changed the links,
the server returns 409. Reload and review their changes before saving again.
A plain `sync` call or a JSON replacement still replaces the set directly.

## Save a form together

For a single parent and one collection, try the [editor tutorial](tutorial/relationships.md#try-the-generated-editor).
`NestedEditor::new("/editors/invoices", "lines", "forms/invoice.html")`
uses the parent and child schemas. The template places `{{ editor }}` inside
`<div id="rush-editor">`. In a custom form, use `Form::nested_row` to give
each child field an indexed name such as `lines[7][qty]`. Use
`Form::refresh_on_change` on a select to post the form to its action and
replace the target with the result.

Suppose a line has writable references to a supplier and a product.
If the product belongs to the supplier, selecting a supplier refreshes
that row's product choices. Give both targets a label. The link must be
unambiguous and the product's supplier key must be readable and queryable.
The editor checks the viewer's access and the fields' `choices` filters on
refresh and save. With more than 200 choices and a text `#[rush(label)]`,
the supplier and product selects each get a search input. Each row keeps
its own search term. The response includes up to 30 matches and the current
selection when it is still allowed. Computed labels need a custom search
for large lists. If the pair must match on API calls or background writes
too, enforce it in the data layer.

With `#[rush(lock_version)]`, the editor signs the visible values when it
loads the form. If a save conflicts, it compares those values with the
submission and the latest readable fields. It retries once when the edits
are independent. Overlaps, a second race and edits without valid original
values need review. The 409 page keeps the typed values next to the saved
ones. **Save reviewed changes** checks the revisions shown during review.

A previously displayed, versioned line can disappear. The editor keeps its
submitted values and marks it for removal. Leave **Remove** checked to
discard it, or uncheck it to create a new line under the current policies.
A missing parent or an unknown line without proof still returns 404.

### Customize a nested editor

```rust,ignore
NestedEditor::<Invoice, Line>::new("/editors/invoices", "lines", "forms/invoice.html")
    .layout(
        |form| form.map_field("title", |field| field.label("Reference")),
        |row| row.fields_first(&["item", "qty"]),
    )
    .totals(|_conn, lines| {
        let units: i128 = lines.iter()
            .filter_map(|line| line.get(Line::QTY))
            .map(i128::from).sum();
        vec![("Units".into(), units.to_string())]
    })
```

`map_field` and `fields_first` customize the direct fields the viewer can
see. Keep the hidden revision controls. The totals callback gets a changeset
per active row with the visible form values. Handle incomplete fields and
keep the calculation free of writes. The response replaces only the totals,
so typing can continue. Recompute amounts that matter for a save in the data
layer. In a hand-built form use `Form::live_outputs` and `Form::search_select`
with a same-origin POST handler that renders the matching elements. A refresh
has no submit button intent and must never trigger a save.

### Save from a custom handler

Use `conn.input().typed_rows::<LineInput>("lines")?` for fields like
`lines[0][qty]`. Turn each row into a changeset and give the whole vector
to `create_nested`. The child needs a `#[rush(parent)]` key to the parent.
The method returns the saved parent and children in input order. If any row
fails, the transaction rolls back. The method creates one level of children.

When a form lets people add and drop rows, keep the submitted indices.
`db.create_nested_rows(parent, "lines", rows).await?` takes a
`BTreeMap<usize, Changeset<Line>>`. A bad quantity in row 7 gives the field
error `lines[7][qty]`, even when rows 1 to 6 are gone.

To edit an invoice, pass a parent changeset and one operation per submitted
line. Here both models have a `#[rush(lock_version)]` field.

```rust,ignore
let edits = std::collections::BTreeMap::from([
    (0, NestedEdit::Update {
        id: line_id, version: Some(line_revision), changes: corrected,
    }),
    (2, NestedEdit::Remove { id: old_id, version: Some(old_revision) }),
    (7, NestedEdit::Create(new_line)),
]);
let (invoice, saved) = db.update_nested(
    invoice_id, Some(invoice_revision), title_change, "lines", edits,
).await?;
assert_eq!(saved[&7].invoice_id, invoice.id);
```

Read revisions from the submitted form. Pass `None` for a model without a
revision. Use `conn.as_actor().await` for `db`. The transaction checks the
parent first and scopes every line to it. A stale revision gives 409.
A duplicate line ID, a failed rule or a line from another invoice also
rolls back the entire edit. The returned map includes created and updated
lines. An omitted line stays as it was. Only `Remove` deletes a line.

To save a title and tags in the same transaction, call
`db.update_linked(&invoice, changes, Invoice::TAGS, ids).await?`.
A failed link edit rolls back the title too. For a resource with
`#[rush(lock_version)]`, the method checks the revision of the supplied row.
If you reload it on submit, compare the posted revision with that row first.
For a change to links alone use `sync`.

Run `cargo run -p blog --example invoice_form` in the framework checkout.
The example submits two lines, checks rollback and tries a stale edit.

## A foreign key from a client names a row the actor can read

The database enforces that a key names an existing row (see below), and it cannot know what an actor may read.
So the write path of an actor checks a key that came from client input.
When an actor creates or updates a row and sends a `belongs_to` key, onrush reads the target row with the read scope of the actor, in the transaction of the write.
A row that is hidden, deleted or missing is a `422` on the key field: `is not a valid choice`. The answer is the same for all three.
A key that your own code sets with `put` is trusted and is not checked.
The rule is in [Authorization & Actors](authorization-actors.md#foreign-keys-the-key-must-name-a-row-the-actor-can-read).
`#[rush(references_unchecked)]` on the key column turns it off for one column.

## What happens on destroy (read this one)

The database holds a `FOREIGN KEY` for each `belongs_to` (from 0.30; see [the next section](#the-database-keeps-the-keys)).
The *engine* of Toasty plans the delete of the children, from the declared relation shape.
The constraint is the safety net under that plan.
There are four cases. An onrush integration test pins each case:

| Declaration shape | Child FK | `repo.destroy::<Post>(id)` does |
|---|---|---|
| both sides declared | `Uuid` (non-nullable) | **cascade**: the children are deleted (an engine-planned `DELETE`, in the same execution plan) |
| both sides declared | `Option<Uuid>` (nullable) | **nullify**: the children's FK is set `NULL` (`UPDATE … SET post_id = NULL`) |
| only `belongs_to` (no `#[has_many]` on the parent) | `Uuid` (non-nullable) | **fails**: the database refuses the delete (a `400`), and no row changes |
| only `belongs_to` (no `#[has_many]` on the parent) | `Option<Uuid>` (nullable) | the database sets the key `NULL` (`ON DELETE SET NULL`), with no change notice |
| a required `#[has_one]` (`HasOne<Profile>`, not `HasOne<Option<Profile>>`) | any | `repo.destroy::<Profile>(id)` **also deletes the parent** `User`, and the parent's own children cascade as above. This pair has no constraint |

So: **declare the parent side.**
It is optional for reads, but it gives destroy a defined meaning, and it sends the change notices.
If you keep a one-sided `belongs_to` on purpose, delete the children yourself before the parent.
Use the FK-filter pattern below, or a bulk `destroy_all()` of the children.
Before 0.30, a one-sided `belongs_to` silently orphaned the children.

Four notes:

- A cascade or nullify also sends [change notices](live-views-pubsub.md) for the rows that it deletes or changes. A live view of the children therefore refreshes.
  A soft delete of the parent does not cascade, so it sends none.
- Toasty 0.12 runs a plan of more than one statement in a transaction (inside a `repo.transaction`, in a savepoint). If a statement of the plan fails, the database rolls back all of the plan. No row is deleted and no notice is sent.
  For an invariant over more than one repo call, wrap the calls in [`repo.transaction`](transactions.md). Every validated repo verb is available inside it, and any `Err` rolls back the whole scope.
- A bulk delete cascades, as a single `destroy` does. `query().destroy_all()`, `purge_all()` and `delete_unless_last()` follow the declared relations.
  - A required key deletes the children. A nullable `belongs_to` detaches them. The walk follows grandchildren, required `has_one` parents and trees.
  - All statements run in one transaction. If one statement fails, no row changes and no notice goes out.
  - The cascade touches only the children of the rows that the statement deletes. The owner scope, the `under` scope and the policy filter of the query choose those rows.
  - No policy or owner rule runs again on a child. A single `destroy` does the same.
  - A soft `destroy_all` is an `UPDATE` of the marker. It does not cascade. `purge_all` does cascade, and it deletes a child with `soft_delete` for good.
  - A model without relations pays nothing. A model with relations pays one temporary table and one bounded `SELECT` for each reached table.
  - On PostgreSQL, the role needs the `TEMPORARY` privilege on the database. `PUBLIC` has it by default. Without it, the bulk delete fails with an error that names the privilege, and no row changes.
  - The children get the same notices as for a single `destroy`.
- A delete that other rows still block is a `409 Conflict`. A required key with no `has_many` cascade blocks the delete of its parent (`NO ACTION`, see [The database keeps the keys](#the-database-keeps-the-keys)).
  - The message names the blocker: `Product is still used by 3 order lines`. It counts the rows of each blocking table (up to 1000, then "more than 1000"). A soft-deleted row counts, because it still holds the key.
  - The message does not count the rows of a blocking model that a read rule guards (`#[rush(actor)]`, a `#[policy]`, or a parent with such a rule), **unless the caller's read rule covers every row**. The count would otherwise tell the caller about rows that it cannot read. The message then names the model only: `Product is still used by notes`.
  - The count is shown when the delete runs as a user (`repo.as_actor(user)`, an action, a derived page of an actor-aware resource) and the read rule of the blocking model is `Filter::always()` for that user. For a nested child this must hold for its parent chain too. A manager whose rule is `if actor.has_role("manager") { Filter::always() } else { Filter::owned_by(actor) }` reads `Product is still used by 3 order lines`. A cashier reads `Product is still used by order lines`. The rule is all or nothing: onrush never shows "at least N visible", because a visible count still reveals that hidden rows exist. A delete with no user (`Repo`, `System`) never counts a guarded blocker. A bulk delete never does. A `trusted_as(user)` or `transaction_as(user, ..)` delete can count for that user, by the same rule.
  - `destroy`, `purge`, `destroy_all` and `purge_all` do this, and so do the same calls inside a `repo.transaction`. The count runs in the same transaction, before the delete. The database stays the real guard: a row that appears after the count, or a key that no model declares, still fails the delete with the generic message `these rows are still used by other records`. `delete_unless_last` gives only this generic `409`.
  - A bulk delete says `Some of these products are still used by 3 order lines`, and deletes nothing.
  - On the edges: the derived HTML page redirects (`303`) to the record with an error flash, JSON answers `409` with `{"code": "conflict", …}`, and an MCP tool answers with an error result that carries the message.
  - The message has no table or column name and no driver text.
- The database refuses an *insert* or an *update* with a dangling FK (`post_id: 999999`) with a `400` (`the request violates a data-relationship constraint`). Only a delete is a `409`.
  The constraint does not know what an actor may read. Where that matters, the comment handler of the blog example calls `conn.under::<Post>()`, which reads the post under the scope of the actor, before it creates the comment.

## The database keeps the keys

`sync_schema()` and `rush db baseline` write a `FOREIGN KEY` clause for each `#[belongs_to]`, in the `CREATE TABLE` of the child.
So a hand-written `DELETE`, a bug or another program cannot leave an orphan.

- **On delete.** A required key is `ON DELETE NO ACTION`: a delete that leaves a child behind fails at the end of the statement.
  A nullable key is `ON DELETE SET NULL`: the database does the detach that onrush does.
  `CASCADE` is not used. onrush deletes the children itself, so it can send change notices and count rows.
- **Order.** Tables are created parent first. A self reference (a tree) needs no order. SQLite takes every key inline.
  On PostgreSQL, a key that closes a cycle is an `ALTER TABLE … ADD CONSTRAINT` after the later table.
- **SQLite** enforces keys on each connection (`PRAGMA foreign_keys = ON`). The Toasty driver sets it for every pooled connection.
- **Soft delete** is an `UPDATE`, so it never meets the constraint. A soft-deleted parent keeps its children. See [Soft delete and the guard](#soft-delete-and-the-guard).
- **Exceptions.** A `belongs_to` that is the pair of a required `has_one` gets no constraint, and neither does a key that references no primary or unique key.
  Toasty creates a required `has_one` pair in one call and inserts the child first, which an immediate constraint refuses.
  For the same reason, `Post::create().comments([..])` (a parent and its children in one Toasty call) fails when `Post` has an `#[auto] Uuid` key (the default).
  Toasty knows that key before the insert, so it inserts the children first.
  An `i64` parent is inserted first, because the children need the key that the database assigns.
  `Comment::create().post(Post::create()..)` also inserts the parent first.
  onrush never uses a nested create: its own create writes one row.
  Create the parent first, then each child. Or build the repo with `Repo::builder().foreign_keys(false)` to write no constraint.
- **An old database** has no constraints: `sync_schema` creates missing tables and never alters one.
  The boot logs a warning for each key that the database lacks. `rush db diff` plans the keys: an `ADD CONSTRAINT` on PostgreSQL, an `ADD COLUMN … REFERENCES` for a new nullable column on SQLite, and a table rebuild for any other key on SQLite. See [Migrations](migrations.md#foreign-keys-on-an-existing-database).


## Soft delete and the guard

The `409 Conflict` "still used by" guard belongs to a **hard** delete. If you add `#[rush(soft_delete)]` to a resource, `destroy` stops being a hard delete. It stamps the marker, and the parent is hidden. The `409` is gone for `destroy`, even when a required key points at the row. This is by design. The row still holds its children, and `restore` brings the parent back with them.

| Call on a `soft_delete` parent with children | Result |
|---|---|
| `destroy`, `destroy_all` | The parent is hidden. No `409`. The children keep their key and still exist. No cascade, no child notice. |
| `purge`, `purge_all` | A real `DELETE`. The `409` guard runs. A hidden parent counts as a blocker, because it still holds the key. |
| `destroy` on a resource with no `soft_delete` | A hard delete. The `409` guard runs. |

To keep the guard for `destroy` on a `soft_delete` resource, choose one:

- **Refuse in an action.** Write a typed action (`delist`) that counts the children on the trusted transaction, for example `ctx.unscoped_tx().await.query::<OrderLine>().filter(OrderLine::PRODUCT_ID.eq(self.id)).count().await?`. If the count is not zero, return `Error::invalid("Product is used by order lines.")`. Else call `destroy::<Product>(self.id)` on the same transaction and return `Changeset::unchanged()`. Then hide `destroy` from the edges with `#[rush(operations(list, show, create, update))]`. The count is trusted on purpose: a scoped count sees only the children that the actor can read.
- **Hard delete.** Remove `soft_delete`, or call `purge` where you want the guard. `purge` also removes the history that a `restore` needs.
- **Cascade by hand.** Declare `has_many` and call `purge`, to delete the children with the parent.

Writes to a hidden row are a different matter. A refund of an order may need to restock a product that the shop delisted since the sale. Use `tx.with_trashed()`: see [Write a hidden row on purpose](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#write-a-hidden-row-on-purpose).

## Loading patterns

### One parent's children: the FK-filter pattern

The FK column is an ordinary typed field handle. So the standard query builder covers "children of this parent".
The query goes to SQL, and there is no relationship-specific API to learn:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 500)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let post = repo.create_with::<Post>(Post::changeset(&std::collections::BTreeMap::new()).put(Post::TITLE, "Hello")).await?;
# repo.create_with::<Comment>(Comment::changeset(&std::collections::BTreeMap::new()).put(Comment::BODY, "spam here").put(Comment::POST_ID, post.id)).await?;
let comments: Vec<Comment> = repo
    .query::<Comment>()
    .filter(Comment::POST_ID.eq(post.id))
    .order_by(Comment::ID, SortDir::Asc)
    .all()
    .await?;

let n = repo.query::<Comment>().filter(Comment::POST_ID.eq(post.id)).count().await?;
# Ok(())
# })
# }
```

Use this pattern for a show page: you have one parent, you want its children, and you need one query.

### Many parents' children: `preload` (the N+1 story)

The N+1 trap is a *list* page. You load 50 posts, then you ask for the comments of each post in a loop. This makes 51 queries.
The onrush answer is `.preload(...)`, which maps to `include()` of Toasty.
It loads the relation **in the same query execution**, and the rows come back with the relation filled:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 500)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let post = repo.create_with::<Post>(Post::changeset(&std::collections::BTreeMap::new()).put(Post::TITLE, "Hello")).await?;
# repo.create_with::<Comment>(Comment::changeset(&std::collections::BTreeMap::new()).put(Comment::BODY, "spam here").put(Comment::POST_ID, post.id)).await?;
let posts: Vec<Post> = repo
    .query::<Post>()
    .preload(Post::COMMENTS)             // typed: RelationRef<Post, Comment>
    .order_by(Post::ID, SortDir::Desc)
    .all()
    .await?;

for post in &posts {
    // Loaded. `.get()` would PANIC without the preload (see below).
    let comments: &Vec<Comment> = post.comments.get();
    println!("{}: {} comments", post.title, comments.len());
}
# Ok(())
# })
# }
```

`preload` works in both directions (`.preload(Comment::POST)` loads the post of each comment).
It works with filters, ordering and limits. `count()` ignores preloads.
If you preload an *eager* (non-`Deferred`) relation field, nothing happens, because every query loads those fields anyway.

**The `Deferred` contract is strict.** A `Deferred` field that you did *not* preload is unloaded. If you read it with `.get()`, it **panics**.
There is no implicit per-row lazy query behind your back, because that would be a silent N+1.
Call `is_unloaded()` if a code path can receive both shapes.
Treat a panic here as a missing `.preload(...)` at the query.

Three things `preload` does **not** do:

- It does not traverse. `.preload(Post::COMMENTS)` loads comments, not the relations of the comments.
  The onrush builder cannot express nested includes. For them, use Toasty (`repo.db()`).
- It does not filter parents by children. The relation *predicates* do that (next section).
  `preload` decides what is **loaded**. `.any(…)` and `.none(…)` decide what **matches**.
  They work together: filter by a predicate, preload the relation, and use one execution.
- It does not serialize. The generated `Serialize` of the derive omits relation fields completely, loaded or not.
  So the JSON response shape never depends on what a handler preloaded. To get nested output, build it explicitly.

### Read several collections as the viewer

Call `db.preload_many(&posts, Post::TAGS).await?` to get a map from each post
ID to its visible tags. An empty collection has an entry too. Use the same
method with `Post::COMMENTS` or with two consecutive collections such as
`Company::BILLS.through(Bill::LINES)`. Each direct step needs a single
unambiguous foreign key back to its parent.

On an actor handle, the method checks the source rows again. A missing or
unreadable parent returns 404. Each step applies the viewer's read rules.
IDs are read in batches of 200. This leaves the model's own cache untouched.
Use the map to render the page and project rows for the viewer as usual.

For a direct `#[has_many]` collection, calculate totals in SQL without
loading the children. The same parent can appear twice on the page.

```rust,ignore
let lines = db.group_related(&invoices, Invoice::LINES)?;
let counts = lines.count().await?;
let units = lines.sum(Line::QTY).await?;
let averages = lines.avg(Line::PRICE).await?;
```

Each operation checks the parents again and groups visible lines by parent
ID in batches. A parent with no visible lines gets zero for the count.
Sums and averages give `None` for an empty group or all-null values.
A field hidden from the viewer cannot be aggregated. Use `preload_many`
for links through a join or a second collection.

To filter and sort parents by a direct collection, use the actor handle.
These queries rank invoices by line count and by total units.

```rust,ignore
let busy = db.order_by_count(Invoice::LINES, SortDir::Desc)
    .at_least(2).at_most(10).limit(20).all().await?;
let largest = db.order_by_sum(Invoice::LINES, Line::QTY, SortDir::Desc)
    .at_least(6_i64).offset(0).limit(10).all().await?;
```

Both bounds are inclusive. Equal scores use ascending parent ID. An empty
count is zero. An empty sum sorts last in either direction and fails either
bound. Use an integer or `Decimal` for totals. SQL groups, filters and
orders the visible rows before applying the offset and limit. SQLite carries
signed decimal chunks using integer arithmetic. PostgreSQL uses native numeric
totals. The app receives the requested IDs and fetches their records in
batches of 200, checking the viewer's scope again.

In development the browser and API pipelines warn about three or more
similar reads in one request. The warning groups reads by model, operation
and filter column when available. It records no values. A loop can be
intentional, so check the call site. In a test, wrap a future with
`onrush::orm::diagnose_reads(work).await` to get its result and the groups.
Spawned tasks have their own scope.

For counts and totals in one query with HTML, CSV, JSON and MCP output, see [Datasets and reports](reports.md).

### Filtering parents by their children

"Posts that *have* a spam comment": a condition on the children decides the parent set.
The `has_many` handles have two quantifiers. They go to SQL as a subquery on the child table (never a loop over parents):

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 500)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let post = repo.create_with::<Post>(Post::changeset(&std::collections::BTreeMap::new()).put(Post::TITLE, "Hello")).await?;
# repo.create_with::<Comment>(Comment::changeset(&std::collections::BTreeMap::new()).put(Comment::BODY, "spam here").put(Comment::POST_ID, post.id)).await?;
// At least one matching child:
let flagged = repo.query::<Post>()
    .filter(Post::COMMENTS.any(Comment::BODY.like("%spam%")))
    .all()
    .await?;

// No matching child (vacuously true for a post with no comments at all):
let clean = repo.query::<Post>()
    .filter(Post::COMMENTS.none(Comment::BODY.like("%spam%")))
    .all()
    .await?;
# Ok(())
# })
# }
```

The child filter is typed against the **child** model. `Post::COMMENTS.any(Post::TITLE.eq(…))` does not compile.
It is a full filter: it works with `or`, `and` and `any_of`, and it nests (`Forum::THREADS.any(Thread::REPLIES.any(…))` reaches grandchildren).
The predicate is another `Filter<Post>`, so it chains with ordinary filters, `order_by`, pagination, `count()`, `preload` and the aggregates.

The same predicates work on [many-to-many collections](#many-to-many).
The `belongs_to` side has no quantifier, because there is at most one parent.

"Comments whose post is published" is a `repo.db()` join today.
"Comments of *this* post" stays the FK filter above.
`.any()` on `Comment::POST` is a compile error, not a runtime surprise.
The relation handles carry their kind in the type (`RelationRef<Post, Comment, ManyRel>` or `…, OneRel>`).

**The nullable-FK case is handled for you.** Take a nullable FK (`writer_id: Option<Uuid>`).
An *orphaned* child (FK `NULL`) belongs to no parent.
SQL `NOT IN` has a known trap here: one `NULL` in the subquery, and `.none(…)` silently matches *no* parents at all.
The generated bridge guards the subquery with `fk IS NOT NULL`. So orphans do not take part, and `.none(…)` answers the question that you asked.
An integration test pins this against Toasty upgrades.

### Counts on a list page

Preload and read `.len()`. This takes one query for the page, with no count for each row:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 500)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let post = repo.create_with::<Post>(Post::changeset(&std::collections::BTreeMap::new()).put(Post::TITLE, "Hello")).await?;
# repo.create_with::<Comment>(Comment::changeset(&std::collections::BTreeMap::new()).put(Comment::BODY, "spam here").put(Comment::POST_ID, post.id)).await?;
let posts = repo.query::<Post>().preload(Post::COMMENTS).all().await?;
// post.comments.get().len() for each
# Ok(())
# })
# }
```

For a single count without the rows, prefer the FK filter: `repo.query::<Comment>().filter(Comment::POST_ID.eq(id)).count()`.
For **counts per parent without loading rows**, group on the FK:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 140)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
# #[onrush::resource]
# struct Comment {
#     #[key] #[auto] id: Uuid,
#     #[rush(required, max_length = 500)] body: String,
#     #[index] post_id: Uuid,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let post = repo.create_with::<Post>(Post::changeset(&std::collections::BTreeMap::new()).put(Post::TITLE, "Hello")).await?;
# repo.create_with::<Comment>(Comment::changeset(&std::collections::BTreeMap::new()).put(Comment::BODY, "spam here").put(Comment::POST_ID, post.id)).await?;
// One query: [(post_id, comment_count), …], keys ascending.
let per_post: Vec<(Uuid, u64)> = repo.query::<Comment>()
    .group_count(Comment::POST_ID)
    .await?;
# Ok(())
# })
# }
```

Parents with zero children do not appear in the result (SQL `GROUP BY` semantics).
Combine it with the post list, and use 0 for the missing ids.
Filters work with it: `.filter(Comment::BODY.like("%spam%")).group_count(Comment::POST_ID)` counts only spam for each post.
See [the query builder](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#the-query-builder-repoquerypost) for the rest of the aggregate set (`sum`, `avg`, `min`, `max`, and the grouped `group_sum`, `group_avg`, `group_min`, `group_max`) and their `NULL` semantics.

## The generator

`rush gen resource` has a `references` type (alias `belongs_to`):

```sh
rush gen resource Post title:string body:text published:bool
rush gen resource Comment body:text post:references
```

`post:references` names the **relation**. The generator derives the parent struct from it: `post` → `Post`.
The generator writes both child-side declarations and the import:

- the indexed `post_id: Uuid` FK column
- the `#[belongs_to]` relation field
- the `use crate::resources::post::Post;` import

The type of the FK column is the key type of the parent (see below).
A uuid FK is `#[rush(required)]`.
An `i64` FK, to an existing PostgreSQL parent, stays **bare**. So nested-create handlers that set the FK on the server stay the obvious path.

Constraints work with the FK column. An explicit `{required}` is honored. `user:references{actor}` makes the FK the `#[rush(actor)]` owner column.

**The FK follows the key of its parent.** The generator reads `pub id: <T>` from `src/resources/post.rs`:

- When `Post` has a `Uuid` key, the column is `pub post_id: Uuid`. This is the default, and it also applies in an `i64` app.
- When `Post` has an `i64` key, the column is `i64`, even in a uuid app. The generator prints no note.

A uuid FK is `#[rush(required)]` and a text input in the generated form.

An absent bare `Uuid` has no default.
So a blank form field must be a validation error.

If the file of the parent does not exist yet, the FK takes the id type of the app, and the command prints a note.
If a hand-edited `pub id` is neither `i64` nor `Uuid`, the FK takes the id type of the app, with a warning.
A foreign key must be stored like the key that it references. `Repo::connect` checks this.
See [Choosing the id type](cli.md#choosing-the-id-type---id).

With a single reference the generator leaves the parent file alone. The [join generator](cli.md#generate-a-join) can update both endpoints. It prints the exact lines to paste into `Post`. The `use` line goes at the top of the file, and the field goes inside the struct:

```rust
# use onrush::prelude::*;
# mod resources {
#     pub mod comment {
#         use onrush::prelude::*;
#         #[onrush::resource]
#         pub struct Comment {
#             #[key] #[auto] pub id: Uuid,
#             #[rush(required)] pub body: String,
#             #[index] pub post_id: Uuid,
#             #[belongs_to(key = post_id, references = id)] pub post: BelongsTo<crate::Post>,
#         }
#     }
# }
use crate::resources::comment::Comment;

#[onrush::resource]
pub struct Post {
#     #[key] #[auto] pub id: Uuid,
    // … title and the other fields …
    #[has_many]
    pub comments: HasMany<Comment>,
}
# fn main() {}
```

**How the generated controller scopes.** The flat generated child index lists everything.
Parent-scoped listing usually lives on the **show page of the parent**.
The generated controller has the exact FK-filter snippet to paste there, as a comment above `index`.
The show page of the child links each record to its parent (`/posts/{post_id}`), and the form takes the FK as an input.
For a child that lives under its parent, add `--nested` (next sections).

## Parent-scoped resources: `#[rush(parent)]`

A child that makes sense only under its parent says so on its foreign key.
The attribute marks the one FK column that the framework stamps from the parent of the request.
Every edge mounts the resource **nested**:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
#     #[has_many] comments: HasMany<Comment>,
# }
#[onrush::resource]
struct Comment {
    #[key] #[auto] id: Uuid,
    #[rush(required, max_length = 500)] body: String,
    #[rush(parent)] #[index] post_id: Uuid,          // stamped from the path/argument, never castable
    #[rush(actor)] author_id: i64,                   // optional: an actor-aware child
    #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,   // names the parent model
}

onrush::routes! {
    resources "/posts" => derived Post {
        resources "/comments" => derived Comment;    // /posts/{post_id}/comments[/new|/{id}[/edit]]
    }
}
// JSON: JsonApi::new().resource::<Comment>("/api/posts/{post_id}/comments")
// MCP:  Mcp::new("app").resource::<Comment>()   // every tool takes a required `post_id` argument
# fn main() {}
```

The attribute has these requirements. Each one is a compile error, at the attribute:

- Each resource has exactly one.
- The FK is a plain column of the key type of the parent (not an `Option`).
- The matching `#[belongs_to(key = <fk>, ..)] x: BelongsTo<Parent>` relation names the parent model.
- You do not combine it with `readonly` (it implies `readonly`), `private`, `actor`, `skip`, `attachment`, a timestamp, `soft_delete`, or `datetime`/`decimal`.
- You do not combine it with a validation constraint. The key is never client input, so a constraint would validate nothing.

`Resource::parent_field()` reads it back.

### The parent check lives in the data layer: `ActorRepo::under`

The check is not an edge convention.
An actor reaches a parent-scoped child **only through a handle that is narrowed to its parent**:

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
#     #[rush(required, max_length = 500)] body: String,
#     #[rush(readonly)] pinned: bool,
#     #[rush(parent)] #[index] post_id: Uuid,
#     #[rush(actor)] author_id: i64,
#     #[belongs_to(key = post_id, references = id)] post: BelongsTo<Post>,
# }
# #[onrush::actions]
# impl Comment {
#     /// Pin a comment.
#     #[action]
#     fn pin(&self) -> Result<Changeset<Self>> { Ok(Changeset::new().put(Comment::PINNED, true)) }
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Post>().register::<Comment>().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# let none = std::collections::BTreeMap::new();
# let post = repo.create_with::<Post>(Post::changeset(&none).put(Post::TITLE, "Hello")).await?;
# let post_id = post.id;
# let actor = Actor::user(1i64);
# let first = repo
#     .create_with::<Comment>(Comment::changeset(&none).put(Comment::BODY, "first").put(Comment::POST_ID, post_id).put(Comment::AUTHOR_ID, 1i64))
#     .await?;
# let id = first.id;
# let params = std::collections::BTreeMap::from([("body".to_string(), "edited".to_string())]);
let comments = repo.as_actor(actor).under::<Post>(post_id).await?;   // 404 unless the actor can read the post
let page = comments.query::<Comment>()?.order_by(Comment::ID, SortDir::Desc).paginate(1, 25).await?;
let one = comments.fetch_or_404::<Comment>(id).await?;               // another post's comment: 404
comments.update::<Comment>(id, &params).await?;
comments.create::<Comment>(&params).await?;                          // post_id stamped
comments.run(Comment::ACTION_PIN, id).await?;                        // typed actions too
# assert_eq!(comments.count::<Comment>().await?, 2);
# assert!(repo.as_actor(actor.clone()).fetch::<Comment>(id).await.is_err());   // no `under`: a loud 500
# Ok(())
# })
# }
```

`under` reads the parent through the scope of the actor (its owner rule or `#[policy(read)]`; a plain parent is a trusted read).
If the parent is itself parent-scoped, `under` also reads up its own chain.
For example, a post under a hidden blog hides its comments too.
A cyclic chain deeper than `MAX_PARENT_DEPTH` is a `500`.
A hidden, missing or malformed parent is a `404` before any child is touched.
The returned `ActorRepo` behaves as follows:

- **Reads** carry `post_id = <post>` as a mandatory filter.
  The reads are `fetch`, `list`, `count`, `find_by`, `query` with its aggregates, `paginate` and bulk writes.
  The filter is in the same SQL as the own read scope of the child. No builder method can drop it.
- **Writes by key** load the row **locked, inside the own transaction of the write**, with the key match in that SELECT.
  The writes are `update`, `update_with`, `destroy`, `restore`, `purge` and `run`.
  A comment of another post, or one that moved to another post since the handle was made, gives a `404` (`destroy`/`restore`/`purge`: `false`).
  Nothing is written.
  The match is made on the stored row at write time, not once when `under` ran.
- **`create` and `create_with` stamp** the key.
  A changeset that does a `put` of a different parent is a `403`.
  No write (`update_with`, the changeset of a typed action) may change the key (`403`).
- **`may`** is `false` for a record of another post.
- The handle is narrowed to the parent **type**, not to its name.
  `under::<forum::Post>(id)` does not reach a `blog::Comment` whose parent is `blog::Post`, even with equal keys. This is a loud `500`.

The own rules of the child apply on top, unchanged: owner rule, `#[policy]`, validation, and the hook.
So both levels must allow the request.

A rule of the child can also depend on the **parent row**, for example "no payment on a paid order".
Give the `#[policy]` of the child a third argument, `fn(&Actor, &Payment, &Order) -> Access`.
The data layer passes the parent row, locked in the transaction of the write, so the rule holds on every edge and for a race.
See [A policy that reads the parent](authorization-actors.md#a-policy-that-reads-the-parent).

A rule that must also bind `Actor::System` (a job, a webhook, a seed) is an `#[invariant]`: `fn(&Payment, &Order) -> Result<()>`.
The engine locks the parent before the write, as for a policy. See [An invariant](authorization-actors.md#an-invariant-a-rule-that-binds-system-too).

A rule over the **siblings** (the lines add up to the total, the payments never exceed it) is an aggregate invariant on the parent: `#[invariant(aggregate, touched_by(Line, Payment))] async fn(&Order, &mut InvariantCtx) -> Result<()>`.
The engine judges each touched parent once, before the commit, with the parent row locked. See [An aggregate invariant](authorization-actors.md#an-aggregate-invariant-a-rule-over-sibling-rows).

A child that is **not** actor-aware is as open as its parent: whoever can read the post reads and writes its comments.
This is the rule of the data layer and of the derived pages.
The JSON mount and the MCP tools are deny-by-default, so they use only the half that a rule covers (ADR 0020).
Under an actor-aware parent they list and show such a child with no edge `Policy`, because the read rule of the parent decides.
No rule says who may write the child, so its writes and typed actions there still need an edge `Policy`.
A chain with no actor-aware link has no rule at all, and the JSON and MCP edges deny every route until you install a `Policy`.
To give the child its own rules, add an owner column, or `#[policy(read)]` together with the write policies.
`Actor::System` is trusted as always.
It is unrestricted on a plain handle. On a handle from `under`, it is narrowed (filters and stamp).
A trusted `Repo` call (no actor) is unchanged.

**Without `under`, an actor cannot reach the child at all.**
These paths fail with a `500` (`Error::internal`) that names `under::<Post>(..)`:

- every non-`System` `ActorRepo` path (`fetch`, `list`, `count`, `query`, `find_by`, `update`, `destroy`, `restore`, `purge`, `create`, `run`, `may`, `fetch_updatable`, ...)
- `conn.record::<Comment>()` and `conn.as_actor()` in a hand-written controller
- `Actions::run_as`
- the scoped `ctx.tx()` of an action (use `ctx.tx().await.under::<Post>(id)`)
- `attachments::store_as_actor` and `purge_as_actor` (check the parent with `under`, then call them with `Actor::System`)

This is a programmer error. It is never an unscoped read and never a quiet `404`.
In a controller, use `conn.under::<Post>()` (the parent from the `{post_id}` segment).
You can also use `conn.child_record(..)` or `conn.child_query(..)`, which narrow in the same way.
`admin_resource::<Comment>(..)` is refused at mount, because a flat listing of every row has no parent to check.
Use `admin_resource_nested::<Post>(base, |nest| nest.child::<Comment>("/comments"))` to mount it under its parent.

Every edge is built on this handle and has no parent logic of its own:

1. **Load the parent first, under the own read scope of the parent** (`ActorRepo::under`).
   A hidden, missing or malformed parent is a `404` (a tool error "not found" on MCP) before any child is touched.
   So you cannot comment on, list under, or probe through a parent that you cannot read.
   `conn.parent::<P>()` follows the same chain.
2. **List** and **read members** (show, edit, update, destroy, typed actions) through the handle.
   So `/posts/A/comments/<a comment of B>` is a `404`.
3. **Create** stamps the FK.
   **Update** never changes it: it is outside the mass-assignable surface, and a `put` of it is refused.
   So a child cannot move to another parent.

**A flat mount is refused**, so the key never becomes castable or unscoped without notice.
These cases fail:

- A derived flat `resources "/comments" => derived Comment;` is a compile error.
- The builder equivalents (`derived_resources`, `JsonApi::resource` with a base that has no placeholder) panic at boot.
- A *derived* nested child without `#[rush(parent)]` is a compile error.
- A *derived* nested child whose `belongs_to` names a different model than the derived parent it sits under is a compile error.

On HTML, the placeholder of a derived parent is the type name in snake case plus `_id` (`Post` -> `post_id`, `BlogPost` -> `blog_post_id`).
`as person_id` overrides it.
Under a controller parent, it is the singular of the path, as before.

Template context:

- `resource.base_path` of the derived pages is the nested URL as requested (`/posts/7/comments`).
- `resource.parent_url` is the page of the parent (`/posts/7`).
- `resource.table` is the own segment of the child (`comments`, so the override is `comments_index.html`).

`rush gen resource Comment body:text post:references --nested` writes exactly this form:

- the model with `#[rush(parent)]`
- one `resources "/comments" => derived …;` line inside the block of the parent (derived or controller parent)
- the end-to-end tests

It writes no controller and no templates.
`--eject` adds the templates.
`--id i64` stays on the controller form below.

The hand-written controller pattern below (`conn.parent()`, `child_query`, `child_record`) keeps working for a child **without** `#[rush(parent)]`.
For a child with it, these calls narrow through `under`.
The attribute lets the derived HTML, JSON and MCP engines (and the data layer itself) do the same steps for you.

## Nested routes: `/posts/{post_id}/comments`

The FK-filter pattern lists the children of one parent on the show page of the parent.
When the children have their own pages, nest them.
Nest one level, declared in the `resources` block of the parent in `routes!` (see [Controllers & Routing](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-web/docs/controllers-routing.md#nested-resources)):

```rust
# use onrush::prelude::*;
# struct PostsController;
# impl Controller for PostsController {
#     fn base_path() -> &'static str { "/posts" }
# }
# struct CommentsController;
# impl Controller for CommentsController {
#     fn base_path() -> &'static str { "/comments" }
# }
onrush::routes! {
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
}
# fn main() {}
```

`rush gen resource Comment body:text post:references --nested --controller` generates all of it.
Plain `--nested` writes the derived form of the previous section instead.
It adds these things to the flat `references` output:

- **The FK is `#[rush(readonly)]`**, not `required`.
  It is not a form field, and the server drops a posted `post_id`.
  `create` stamps it from the parent in the URL with `Comment::changeset(conn.input()).put(Comment::POST_ID, post.id)`.
- **Every action starts with `conn.parent::<Post>()`**, which reads the parent through the scope of the actor.
  A post that the requester cannot see is a `404`. It can be the post of someone else, or one that a `#[policy(read)]` hides.
  The `404` applies on `/posts/{id}/comments`, `/new`, `create`, and every member route.
  So a comment can be neither created under that post nor read through it.
- **Members use `conn.child_record(Comment::POST_ID, &post)`.**
  The FK of the comment must equal the parent in the path.
  So `/posts/A/comments/<id of a comment on B>` is a `404` for show, edit, update and destroy.
- **The index uses `conn.child_query(Comment::POST_ID, &post)`.**
  This is the own scoped query of the child.
  The owner rule or read policy of the child applies on top of the rules of the parent.
  You create an owner-scoped child through `conn.as_actor()`, which stamps the owner.

The generated tests build their parents from the own schema of the model (`onrush_test::create_sample`).
So they need no knowledge of the fields of the parent.
When the parent has a writable `belongs_to` key, `create_sample` first creates a sample row of its target, because the database refuses a key that names no row.
If the parent is not yet a `resources` statement in `routes!`, the generator prints the block to paste. It does not edit the file.

## The worked example: the blog

`examples/blog` is the full flow (`src/lib.rs`): `Post` with `#[has_many] comments`, and `Comment` with the FK and `#[belongs_to]`.

- **Index**: `.preload(Post::COMMENTS)` and a comment count for each post. This takes one query, with no N+1.
- **Show**: a comment form that posts to the nested path `POST /posts/{post_id}/comments`.
  The parent id comes from the *path*, so a client cannot send a comment to another post by editing a hidden field.
  `Comment` marks its FK `#[rush(parent)]`. The handler calls `conn.under::<Post>()`.
  This call reads the post under the scope of the actor. A hidden post is a 404.
  The handler creates the comment on that handle, so the data layer stamps the FK.
  The live comment list reads through `socket.actor_repo().under::<Post>(id)`. It subscribes with `subscribe_child_changes::<Comment>(id)`, so a new comment appears with no reload.
- **Invariant**: `Comment` declares `#[invariant(create)] fn post_is_live(_: &Comment, post: &Post)`. A trashed post takes no new comment, and the rule binds `Actor::System` and the trusted `Repo` too. The engine locks the post row first. A test writes through all three.
- **Purge**: one `purge::<Post>(id)` on the `ActorRepo` of the author. The comments go with it, because the inverse side is declared and the FK is non-nullable (the cascade case in the table above).
  "Empty the trash" is one bulk `purge_all()` on the trashed posts of the author. It cascades in the same way.
  `Post` is `soft_delete`, so `destroy::<Post>(id)` only hides the post. A soft delete does not cascade.
  The test suite asserts at the repo level that the comment count drops to zero after a purge.

## Schema and introspection

Relationships appear in the `ResourceSchema`. They also appear in `rush schema`, the JSON `/schema` endpoints, and `describe_resource` of MCP:

```json
{ "name": "post", "kind": "belongs_to", "target": "Post", "foreign_key": "post_id" }
```

The relation *field* is not in `permitted()` and not in the serialized output. The FK *column* stays a normal attribute that you can write and validate.

## Beyond the builder

The sections above describe a small, typed surface on purpose.
Toasty can express more:

- relation-scoped queries (`post.comments().exec(...)`)
- `all`-quantified child filters ("posts whose *every* comment matches")
- multi-step `via` relations
- nested includes
- parent-side joins from the `belongs_to` direction

You can reach all of these through `repo.db()`. Use `onrush::orm::map_toasty_err` for consistent error mapping.
See [Resources & the ORM](https://github.com/onrush-rs/onrush/blob/main/crates/onrush-orm/docs/resources-orm.md#advanced-the-toasty-query-api).

Counted predicates ("posts with at least N comments") are outside the builder *and* the typed layer of Toasty today.
For these, use raw SQL (`toasty::sql::query`).
