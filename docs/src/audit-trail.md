# The Audit Trail

A business must answer one question: who changed this, and when? Who changed the price of a product? Who refunded an order?
The audit trail answers it.
Add `#[rush(audited)]` to a resource.
From then on, every write to the resource appends an **audit row** to the table `onrush_audit`.
The row goes into the same transaction as the write.
If the write rolls back, the row rolls back with it.
If the write commits, the row is there.

```rust
# use onrush::prelude::*;
/// A product with a price.
#[onrush::resource]
#[rush(audited)]
struct Sku {
    #[key] #[auto] id: Uuid,
    #[rush(required)] name: String,
    price: i64,
    #[rush(private)] cost: Option<String>,
    #[rush(actor)] owner_id: i64,
}
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Sku>().audit_trail().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let clerk = Actor::user(7);
let sku = repo
    .as_actor(clerk)
    .create_with(Changeset::new().put(Sku::NAME, "Tea").put(Sku::PRICE, 100_i64))
    .await?;
repo.as_actor(clerk)
    .update_with(sku.id, Changeset::new().put(Sku::PRICE, 120_i64))
    .await?;

let log = repo.audit_log::<Sku>(sku.id).await?;
assert_eq!(log.len(), 2);
assert_eq!(log[1].operation, "update");
assert_eq!(log[1].actor.user_id(), Some("7"));
let price = log[1].change("price").unwrap();
assert_eq!(price.before, Some(100.into()));
assert_eq!(price.after, Some(120.into()));
# Ok(())
# })
# }
```

`Repo::builder().register_all()` registers the audit table when any resource is audited.
If you register models one by one, add `.audit_trail()` as the example does.
`repo.sync_schema()` creates the table with the other tables.
`rush db baseline` and `rush db diff` handle it like a model table.
A write to an audited resource on a repo that has no audit table is an error that names the fix.

## What a row holds

| Column | Meaning |
|---|---|
| `resource` | The table name of the resource, for example `skus`. |
| `row_id` | The id of the row, as text. `*` for the summary of a big bulk write. |
| `operation` | `create`, `update`, `destroy`, `purge`, `restore`, or the name of a typed action (`publish`). A cascade uses `cascade_destroy` and `cascade_detach`. |
| actor | The user id, or `system`, or `anonymous`. |
| impersonator | The real operator, when the admin acted as another user. |
| workspace | Qualified workspace key for a [workspace root or descendant](workspaces.md), when known. |
| `at` | The time, in Unix seconds. |
| `rows` | How many rows the entry stands for: 1, or the row count of a summary. |
| changes | The changed fields, each with a `before` and an `after` value. |

Read a row as an `AuditEntry` from `onrush::orm::audit`.
Its `id` is a sequence number.
A later write has a higher number, so the number gives the order of the writes.

A change lists only fields that really changed.
The key and the framework-managed columns (`created_at`, `updated_at`, the soft-delete marker) are not fields of the trail.
The `operation` says what happened to them.
A write that changes no value leaves no row.
Ordinary field changes omit private values. A resource can separately opt into [document history](#keeping-document-versions), which retains the selected document in full.
A write that sets a private field lists it as changed, also when the value is the same.
A create does not list a field that it leaves null.

A create has no `before` value.
An update has both values.
A bulk write has no `before` value (see "Bulk writes" below).

## Private fields

For a private field or an attachment, `AuditChange` records only that the field changed.
The change has `redacted` set, and its `before` and `after` are empty.
This applies to every write path, including bulk writes.
If you enable [document history](#keeping-document-versions), the same audit row also holds a separate, complete copy of the selected document. That copy can contain private values.

## Columns with a read rule

A column with `#[rush(read_if = path::fn)]` is a column that some viewers may not read (see [Field read rules](authorization-actors.md#field-read-rules)).
The trail stores its values, so the trusted queries show them.
To show the trail to a viewer, add `.readable_by(actor)` to a query that names one resource.
A change to a column that the viewer may not read keeps its field name and has `redacted` set.
Its `before` and `after` are empty, as for a `private` column.
`AuditEntry::readable_by::<R>(&actor)` does the same for one entry.
`System` sees every value.
The admin show page uses it for the acting actor.

`#[rush(hide(..))]` is not a read rule.
It only changes the derived pages, and the trail does not know it.
A column with `hide(show)` is in the history with its values.
To keep a value out of the trail for a viewer, use `read_if`.
To keep the value out of storage, mark the field `private` and leave it out of document history.

## Who made the write

A write names its actor.

- `repo.as_actor(actor)` and the typed actions name the actor.
- `repo.trusted_as(actor)` names the actor too. The derived pages, the JSON API and MCP use it for a resource that is not actor-aware.
- A plain `repo.create`, `repo.update`, `repo.destroy` and the like are trusted writes with no actor. The row says `system`.
- A write inside `repo.transaction` is also `system`, unless the code uses `tx.as_actor(actor)` for the scoped queries or runs an action.

Use `as_actor` or `trusted_as` in code that serves a request, so the trail says who did it.
Use the plain repo in a job or a seed, where `system` is the truth.

### Impersonation

The admin can act as another user.
The audit row of such a write names the acting user as the actor and the real operator as the `impersonator`.

```rust
# use onrush::prelude::*;
# use onrush::orm::audit::impersonating;
# #[onrush::resource]
# #[rush(audited)]
# struct Cup {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] name: String,
#     #[rush(actor)] owner_id: i64,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Cup>().audit_trail().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
let (support, customer) = (Actor::user(1), Actor::user(2));
let cup = impersonating(
    support,
    repo.as_actor(customer).create_with(Changeset::new().put(Cup::NAME, "Mug")),
)
.await?;
let entry = &repo.audit_log::<Cup>(cup.id).await?[0];
assert_eq!(entry.actor.user_id(), Some("2"));
assert_eq!(entry.impersonator.as_deref(), Some("1"));
# Ok(())
# })
# }
```

The admin does this for you.
Call `impersonating` yourself if your own code acts on behalf of a user.
The operator is a value of the current task.
A `tokio::spawn` inside the future does not inherit it.

The `onrush::admin::audit` log target is a different thing.
It is a `tracing` event for each admin write made while impersonating, on every resource.
It is a log line, and you can lose it.
The audit trail is a table, and you can query it.
A write that the admin makes while impersonating, on an audited resource, produces both.
See [the admin chapter](admin.md#the-audit-event-and-the-audit-trail).

## Reading the trail

`repo.audit_log::<R>(id)` returns the history of one row, oldest first.
The history stays after the row is destroyed or purged.

`repo.audit_entries()` starts a query over the whole trail.
Filters combine with AND.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# #[rush(audited)]
# struct Pen {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] name: String,
# }
# fn main() -> Result<()> {
# tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
# let repo = Repo::builder().register::<Pen>().audit_trail().connect("sqlite::memory:").await?;
# repo.sync_schema().await?;
# repo.create_with(Changeset::new().put(Pen::NAME, "Biro")).await?;
let recent = repo
    .audit_entries()
    .resource::<Pen>()
    .operation("create")
    .actor(Actor::System)
    .since(0)
    .newest_first()
    .limit(50)
    .all()
    .await?;
assert_eq!(recent.len(), 1);
# Ok(())
# })
# }
```

Use `.for_row::<Order>(id)` to check the key type at compile time.
`.kind(onrush::orm::audit::AuditOperation::Update)` selects updates.
Call `.page(None, 25).await?` to fetch the first page. Render `entries`.
When `next` has a value, pass it to `.page(next, 25)` with the same filters
and sort order. The cursor skips the last row you saw. Choose a size from
1 to 200 and leave off `.limit()`.

The query reads the table as the trusted repo.
It applies no actor scope and no column read rule, unless you add `.readable_by(actor)`.
Gate your own page that shows it.
The audit trail names users and shows what they wrote.
Do not show it to a user who may not see it.

The admin show page of an audited record has a **History** section.
It lists the latest 100 rows, newest first.

The derived show page of an audited record has a **History** section too.
It lists the latest 20 entries, newest first.
Each entry has the time (in the app zone), the user, the operation and the changes (before and after).
The section follows these rules.

- Only a viewer who may change the row sees it: a viewer who may update it, or may run one of the actions that the mount lists (a resource with `operations(list, show)` has actions only). The `available` hint of an action does not matter, so a closed ticket keeps its History. A viewer who may only read the row sees no trail.
- A resource that is not actor-aware is trusted: the derived pages let every viewer update it, and they do not ask an edge `Policy`. So every viewer who reaches the page sees its History. Guard its routes.
- The page reads the trail with `readable_by(viewer)`. A column with `read_if` that the viewer may not read is left out (no field, no values). A private column shows a redacted change. The page never reads private snapshots.
- The page prints the user by the `#[rush(label)]` of the user model. Name the model with `claims_from::<User>(..)` or `Repo::builder().actor_model::<User>()`. A user whom the viewer may not read prints "(hidden)". Without a user model, the page prints `user <id>`, and `startup()` logs one `warn` that names the audited resources and the fix. The owner column of a derived page and the admin banner use the same labels, with the same rule. A write with no actor prints `system`.
- A change to a column that the page does not print is left out. This covers `hide(show)`. A `hide(show)` column is layout, not a secret. Use `private` for a secret. A column that is only redacted still shows that it changed, unless `hide(show)` or a read rule hides it.
- A foreign key with a labelled target prints the label of the row, before and after. A row that the viewer may not read prints "(hidden)", never its key.
- `ResourcePages::HISTORY_ROWS` sets the number of entries (default 20). `0` turns the section off.

## Which writes are recorded

The write funnel of the ORM records every row.
The funnel is the only place that writes a row of a resource.
So a new write path cannot forget the trail.

- `create`, `update`, `destroy`, `purge` and `restore`, on `Repo`, `TxRepo`, `ActorRepo` and `TrustedAs`.
- Typed actions: member actions, `run_many` (one row for each id) and collection actions. The `operation` is the name of the action.
- Bulk writes: `update_all`, `destroy_all`, `purge_all` and `delete_unless_last`.
- Cascades: a row that a delete takes with it, or detaches.

Raw SQL and raw Toasty calls are not recorded.
They do not pass through the funnel.

### Transactions

An audited write always runs in a transaction.
A single-row write on a plain `Repo` opens one for you.
A bulk write on a pooled connection opens one for you.
Inside your own `repo.transaction`, the audit row joins your transaction.
A rollback removes it.
A rolled-back savepoint removes the rows that it wrote.

An audited `update` reads the stored row first, for the `before` values.
On PostgreSQL it locks the row (`SELECT ... FOR UPDATE`).
On SQLite the write lock of the transaction already serializes writers.
So the `before` value is the value that the write replaced.

If the audit row cannot be written, the write fails and nothing changes.

### Bulk writes

A bulk write names its rows when it can.
It writes **one audit row for each affected row**, when the statement names at most 1000 rows.
Above that cap it writes **one summary row**: `row_id` is `*`, and `rows` holds the count.

A bulk write reads no row before it writes.
So the rows of a bulk update hold the new values and no `before` value.
If you need the before values, update the rows one at a time.

`Query::coarse_notice()` turns off the change-notice ids.
It does not turn off the audit rows.

### Cascades

A delete can take child rows with it.
If the child resource is audited, each child row gets a `cascade_destroy` row (a deleted child) or a `cascade_detach` row (a nullable foreign key set to `NULL`).
This holds when the parent is not audited.
Above the cap of ids, one summary row stands for the table.
A soft delete cascades nowhere, so it writes no such row.

An audited child makes a delete of its parent run in a transaction.
A plain `repo.destroy` opens one for you.
onrush does not know in advance which deletes reach an audited child.
So when any resource of the app is audited, every plain `destroy` and `purge` runs in a transaction, and every hard delete reads the rows that its cascade reaches.

## The change notices

The audit trail and the [change notices](live-views-pubsub.md) use the same hook point.
The write funnel records both.
A notice is sent after the commit.
The audit row is written before it, inside the transaction.
A notice never says more than before.
Notices stay off for a repo that turned them off (`change_notices(false)`).
The audit trail does not turn off with them.

## Limits

- The trail is append-only **from the API**. No onrush call updates or deletes a row. The database does not enforce it. To protect the table from the database role of the app, revoke `UPDATE` and `DELETE` on `onrush_audit`.
- onrush does not prune the table. Plan a retention rule for a large table.
- A resource that gets `#[rush(audited)]` has no history for the rows that it had before.
- A table of an app that is audited grows with every write. Each row holds JSON text for the changed fields.
- The hook of the resource (`#[rush(validate = ..)]`) and the policies run first. A refused write leaves no row.

## Recording why a write happened

Wrap the write future in `onrush::orm::audit::with_metadata(metadata, write).await?`. An `AuditMetadata` holds an optional reason (up to 2048 bytes), employee id and device id (128 bytes each). Take identities from the authenticated session. Keep secrets out of the reason. The actor and impersonator still come from the normal scope.

For a preview, call `metadata.validate()?` or use `#[form(validate = AuditMetadata::validate_reason)]` on a `String` field. Both use the same limits as `with_metadata`. For custom messages, compare the UTF-8 byte length against `AuditMetadata::MAX_REASON_BYTES` or `AuditMetadata::MAX_ID_BYTES`. A character can take several bytes.

Only writes polled inside the future inherit this context. A spawned task needs its own context. A trusted read returns `entry.metadata`. Applying `readable_by` removes it for every non-system viewer. Existing rows remain readable with no migration. Annotated entries store a JSON object in the changes column. Older readers only understand the original array format.

## Keeping document versions

Add `#[rush(history = payload)]` to a resource with a `JsonDoc<T>` field named `payload`. This enables auditing. Each create saves the document. Each single-row update saves the previous and new documents together with the lock versions when present. A rollback removes both copies. Bulk updates are refused. Deletes and restores still produce ordinary audit entries.

**This explicitly retains full copies in the audit table, even for a private field.** Include that table in your access, backup and retention plans. Purging the resource leaves the history in place. Ordinary `AuditEntry` results never expose these copies. Private field changes stay redacted.

Authorize access to the full document and scope the row before calling either trusted reader. Both reject `readable_by`. Field visibility alone cannot authorize an entire private document.

Use `trusted_history(viewer, cursor, size)` for a timeline. One query returns each event together with the revision from the same write. **The viewer only controls redaction of the event.** The revision contains the full documents. A delete or an older event without a snapshot has `revision: None`. Select what the page may show before passing data to a template.

```rust
# use onrush::prelude::*;
# #[onrush::resource(id = i64)]
# #[rush(history = payload)]
# struct HistoryReport {
#     #[rush(private)] payload: JsonDoc<String>,
# }
# async fn timeline(repo: &Repo, viewer: Actor, report_id: i64, cursor: Option<i64>) -> Result<()> {
// The caller has already checked access to this report and its private history.
let page = repo.audit_entries().for_row::<HistoryReport>(report_id)
    .trusted_history(viewer, cursor, 20).await?;
for item in page.entries {
    let version = item.revision.as_ref().and_then(|r| r.after.version);
    println!("{} {:?} {:?}", item.event.operation, item.event.actor, version);
}
# Ok(())
# }
```

Use `revisions(cursor, size)` when you only need snapshots. It skips events without documents.

```rust,ignore
let page = repo.audit_entries().workspace::<Business>(business_id)
    .for_row::<Report>(report_id).revisions(cursor, 20).await?;
for revision in page.entries {
    if let Some(old) = revision.before {
        let changes = onrush::orm::audit::document_diff(&old.document, &revision.after.document);
        // Use PathPart::Key and PathPart::Index to label the changed fields.
    }
}
```

Both readers scan 1 to 100 audit rows in descending id order. Follow `page.next` even for an empty page. Older entries and lifecycle events without snapshots still count toward the page size. Array indices start at zero. A missing key differs from a JSON null.
