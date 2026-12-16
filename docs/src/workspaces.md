# Workspaces

Mark the owner-scoped root with `#[rush(workspace)]`. The user must sign in.
The owner's read scope decides membership by default. A `#[policy(read)]` on the
root can grant access to teammates. It replaces the default read rule, so include
the owner if they should keep access.

```rust
# use onrush::prelude::*;
#[onrush::resource]
#[rush(workspace, audited)]
struct Office {
    #[key] #[auto] id: Uuid,
    #[rush(actor)] owner_id: i64,
    name: String,
    #[has_many] tickets: HasMany<OfficeTicket>,
}

#[onrush::resource]
#[rush(audited)]
struct OfficeTicket {
    #[key] #[auto] id: Uuid,
    #[index] #[rush(parent)] office_id: Uuid,
    #[belongs_to(key = office_id, references = id)]
    office: BelongsTo<Office>,
    #[rush(required)] title: String,
}

async fn process(repo: &Repo, user_id: i64, office_id: Uuid) -> Result<()> {
    let office = repo.workspace_for::<Office>(user_id, office_id).await?;
    office.transaction(async |tx| {
        tx.create_with::<OfficeTicket>(Changeset::new().put(OfficeTicket::TITLE, "Review")).await?;
        Ok(())
    }).await
}
# fn main() {}
```

Declare each directly scoped resource with a `#[rush(parent)]` key to the workspace.
Use the [nested resource](relationships.md) routes on HTML, JSON and MCP. The parent
comes from the route or MCP argument. Onrush checks it before reading children,
stamps it on create and refuses reassignment even in trusted repo updates. A member
of two offices still has to use the right office for each ticket. Child policies
continue to apply. A plain child on JSON and MCP still needs a write policy.

In a controller, narrow the request actor with
`conn.as_actor().await.under::<Office>(office_id).await?`. In a job, persist the
authenticated user's id and office id and call `workspace_for` on every attempt.
It resolves current claims and loads the office as that user. A scoped transaction
rechecks parent access at entry. Avoid caching handles between requests or jobs.

The scope applies to the declared parent relationship. A writable, checked
`belongs_to` key to another direct child of the same workspace type must name a row
in that workspace, even if a user can read both offices. Set such references one row
at a time. Server-only columns, `references_unchecked`, unrelated resources and raw
database calls require their own checks. Trusted
`Repo` and `System` access remain available for administration.

## History

`#[rush(audited)]` remains opt-in on each resource. Filter the trusted trail with
`repo.audit_entries().workspace::<Office>(office_id).all().await?` after authorizing
the reader. Entries carry a qualified `table/id` workspace key for the root and
its descendants. For example, when a report names its venue as its parent and
the venue names a business workspace as its parent, a write to the report
appears in the business history. The venue itself can be unaudited.

Onrush follows up to eight `#[rush(parent)]` links and ignores other foreign keys.
It looks up the workspace in the write transaction, before removing ancestors
in a cascade. Individual rows in a bulk write can belong to different workspaces.
A bulk summary keeps the workspace when the query selected one parent. Summaries
without that scope, unresolved chains and older entries without a workspace
stay outside the filter. Upgrading does not backfill old rows.

The audit filter does not grant access to descendant rows or extend the
direct-child reference checks. Authorize the reader for the history you return.
