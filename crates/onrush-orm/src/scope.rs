//! The actor scope of a read, shared by every handle that reads as an actor:
//! [`ActorRepo`](crate::ActorRepo) (autocommit) and [`ScopedTx`](crate::ScopedTx) (inside a
//! transaction). One implementation means one rule: a read through either carries the same
//! filters, refuses the same models and hides the same rows.
//!
//! A scope is an actor and, once the handle is narrowed to a parent
//! (`ActorRepo::under`, `ScopedTx::under`), the [`ParentGuard`] of that parent.

use onrush_core::{Actor, Error, Result};

use crate::parent::{ParentGuard, trusted_gate};
use crate::query::{BulkScope, FilterNode, Query, Target};
use crate::resource::Resource;

/// How a parent-scoped `R` is reached with this actor and narrowing: `None` for a resource
/// without `#[rush(parent)]` (and for `System` on a plain handle), the guard when the handle is
/// narrowed to `R`'s parent, otherwise a loud refusal: no actor-scoped path reaches a child
/// without the parent check.
pub(crate) fn child_guard<'g, R: Resource>(
    actor: &Actor,
    under: Option<&'g ParentGuard>,
) -> Result<Option<&'g ParentGuard>> {
    // `#[rush(sign_in_required)]` holds on every actor-scoped path, the trusted one of a child
    // that is not actor-aware (under its parent) included.
    crate::repo::sign_in_gate::<R>(actor)?;
    let Some(link) = R::RUSH_PARENT else {
        return Ok(None);
    };
    match under {
        Some(g) if g.parent_type == (link.parent_type)() => Ok(Some(g)),
        _ if actor.is_system() => Ok(None),
        _ => Err(Error::internal(format!(
            "`{model}` is parent-scoped (`#[rush(parent)] {field}`): an actor reaches it \
             through its parent, `repo.as_actor(actor).under::<{parent}>(id).await?` (in a \
             transaction: `tx.as_actor(actor).under::<{parent}>(id).await?`, or \
             `ctx.tx().await.under::<{parent}>(id).await?` in an action; \
             `conn.child_record`/`conn.under` in a controller), never directly",
            model = R::resource_schema().name,
            field = link.field,
            parent = link.parent,
        ))),
    }
}

/// Whether `R` is read and written trusted for this actor: `System`, or a child that is not
/// actor-aware under its (already read) parent.
pub(crate) fn trusted<R: Resource>(actor: &Actor, guard: Option<&ParentGuard>) -> bool {
    actor.is_system() || (guard.is_some() && !R::rush_actor_aware())
}

/// The scope every actor-scoped read of `R` carries, as a raw [`FilterNode`]: the declared
/// `#[policy(read)]` filter, else the owner rule, plus the parent key match of a narrowed
/// handle. Refused for an unscoped read (`System`).
pub(crate) fn read_filter_node<R: Resource>(
    actor: &Actor,
    under: Option<&ParentGuard>,
) -> Result<FilterNode> {
    let guard = child_guard::<R>(actor, under)?;
    let scope = if trusted::<R>(actor, guard) {
        None
    } else {
        crate::policy::read_scope::<R>(actor)?
    };
    match (scope, guard) {
        (Some(scope), Some(g)) => Ok(FilterNode::All(vec![scope, g.node::<R>()?])),
        (Some(scope), None) => Ok(scope),
        // A child that is not actor-aware (or `System`) under its parent: the key match is
        // the whole scope.
        (None, Some(g)) => g.node::<R>(),
        (None, None) => Err(Error::internal(
            "read_filter_node is not meaningful for the System actor — System is \
             unscoped; query the resource directly with `Repo::query`",
        )),
    }
}

/// The [`Query`] of `actor` over `R` on `target`: seeded with the read scope (and, for a child
/// under its parent, the parent key) as a mandatory filter no builder method can drop, and
/// with the write rules of the resource as the guards of its bulk writes. For a trusted read
/// (`System`, no narrowing) it is the plain, unscoped query.
pub(crate) fn query<'a, R: Resource>(
    target: Target<'a>,
    actor: &Actor,
    under: Option<&ParentGuard>,
) -> Result<Query<'a, R>> {
    // The bulk writes of this query write as `actor` (the audit trail names it).
    query_scoped::<R>(target, actor, under).map(|q| q.audited_as(*actor))
}

fn query_scoped<'a, R: Resource>(
    target: Target<'a>,
    actor: &Actor,
    under: Option<&ParentGuard>,
) -> Result<Query<'a, R>> {
    let guard = child_guard::<R>(actor, under)?;
    if trusted::<R>(actor, guard) {
        return match guard {
            // Trusted but narrowed: the key match is a seed no builder method can drop.
            Some(g) => {
                if !actor.is_system() {
                    trusted_gate::<R>("reading")?;
                }
                Query::seeded(target, g.node::<R>()?, (BulkScope::Plain, BulkScope::Plain))
                    .map(|q| q.under_parent(&g.fk))
            }
            None => Ok(Query::new(target)),
        };
    }
    let seed = read_filter_node::<R>(actor, under)?;
    let query = Query::seeded(target, seed, crate::policy::bulk_scopes::<R>(actor))?;
    Ok(match guard {
        Some(g) => query.under_parent(&g.fk),
        None => query,
    })
}
