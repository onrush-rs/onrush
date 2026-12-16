//! The read side of a streamed export (ADR 0034): the rows of a resource that a
//! [`ListQuery`] selects, through the read scope of the caller, in windows.
//!
//! The JSON `GET {base}?format=csv` and the derived index (`?format=csv`) use it. Both read
//! one window at a time, so the whole table is never in memory.

use onrush_core::{Actor, Error, Result};

use crate::query::{FilterNode, FilterOp, FilterSpec, ListQuery, Query, SortDir};
use crate::repo::Repo;
use crate::resource::Resource;
use crate::value::Value;

/// Which rows an export may read.
#[derive(Debug, Clone)]
pub enum ExportScope {
    /// No scope: the trusted [`Repo::query`]. For a resource that is not actor-aware, behind an
    /// edge policy that the caller already checked.
    Trusted,
    /// The read scope of the actor: the owner rule or the declared `#[policy(read)]`, which
    /// onrush ANDs into every read (see [`ActorRepo::query`](crate::ActorRepo::query)).
    Actor(Actor),
    /// The read scope of the actor, narrowed to one parent (a `#[rush(parent)]` child). `parent`
    /// is the parent id as text (a URL segment). A hidden parent is a `404`.
    UnderParent {
        /// The caller.
        actor: Actor,
        /// The id of the parent, as in the URL.
        parent: String,
    },
}

impl Repo {
    /// `R`'s query for an export, narrowed to `scope`, with the filters and the sort of `list`.
    async fn export_query<R: Resource>(
        &self,
        scope: &ExportScope,
        list: &ListQuery,
    ) -> Result<Query<'_, R>> {
        let query = match scope {
            ExportScope::Trusted => self.query::<R>(),
            ExportScope::Actor(actor) => self.as_actor(*actor).query::<R>()?,
            ExportScope::UnderParent { actor, parent } => self
                .as_actor(*actor)
                .under_parent_of::<R>(parent)
                .await?
                .query::<R>()?,
        };
        Ok(list.apply(query))
    }

    /// How many rows an export of `list` reads.
    pub async fn export_count<R: Resource>(
        &self,
        scope: &ExportScope,
        list: &ListQuery,
    ) -> Result<u64> {
        self.export_query::<R>(scope, list).await?.count().await
    }

    /// The next window of an export of `list`: at most `limit` rows, in the order of `list`
    /// with the primary key as the last tie-break, that come **after** the row `after` (the
    /// last row of the previous window; `None` for the first window).
    ///
    /// The windows page by key (keyset), not by `OFFSET`. A row that another writer inserts
    /// or deletes while the export runs does not move the other rows: no row repeats, and no
    /// row that exists for the whole export is skipped. A row that a writer changes while the
    /// export runs shows in the window that reads it.
    pub async fn export_window<R: Resource>(
        &self,
        scope: &ExportScope,
        list: &ListQuery,
        after: Option<&R>,
        limit: usize,
    ) -> Result<Vec<R>> {
        let mut query = self.export_query::<R>(scope, list).await?;
        if let Some(row) = after {
            let node = after_node::<R>(list.order, row, query.is_sqlite())?;
            query = query.filter_dyn(node);
        }
        query.window(0, limit).await
    }
}

/// The filter that selects the rows after `row` in the order `(order, key ASC)`.
///
/// With a sort column `c` (direction `dir`) and the key `k`, a row comes after `row` when
/// `c` is past `row.c`, or `c` equals `row.c` and `k > row.k`. `NULL` sorts last in an
/// ascending order on PostgreSQL and first on SQLite (the reverse when descending), so the
/// `NULL` rows of a nullable column form a block at one end.
fn after_node<R: Resource>(
    order: Option<(&'static str, SortDir)>,
    row: &R,
    sqlite: bool,
) -> Result<FilterNode> {
    let [key] = R::primary_key_fields() else {
        return Err(Error::internal(format!(
            "`{}` has no single primary key: an export cannot page it",
            R::resource_schema().name
        )));
    };
    let value = |field: &'static str| {
        row.rush_column_value(field).ok_or_else(|| {
            Error::internal(format!(
                "an export of `{}` cannot read the column `{field}` of a row",
                R::resource_schema().name
            ))
        })
    };
    let cmp = |field: &'static str, op: FilterOp, value: Value| {
        FilterNode::Cmp(FilterSpec { field, op, value })
    };
    let past = |dir: SortDir| match dir {
        SortDir::Asc => FilterOp::Gt,
        SortDir::Desc => FilterOp::Lt,
    };
    let after_key = cmp(key, FilterOp::Gt, value(key)?);
    let Some((column, dir)) = order else {
        return Ok(after_key);
    };
    if column == *key {
        // `sort=-id`: the key alone, in its own direction.
        return Ok(cmp(key, past(dir), value(key)?));
    }
    let past = past(dir);
    let nullable = R::rush_nullable_columns().contains(&column);
    // Whether the block of `NULL` rows comes after every value.
    let nulls_last = matches!((sqlite, dir), (false, SortDir::Asc) | (true, SortDir::Desc));
    let is_null = FilterNode::Null {
        field: column,
        not: false,
    };
    let current = value(column)?;
    if matches!(current, Value::Null) {
        // `row` is in the `NULL` block: the rest of the block, then (when the block is first)
        // every row with a value.
        let rest = FilterNode::All(vec![is_null, after_key]);
        return Ok(if nulls_last {
            rest
        } else {
            FilterNode::Any(vec![
                rest,
                FilterNode::Null {
                    field: column,
                    not: true,
                },
            ])
        });
    }
    let mut any = vec![
        cmp(column, past, current.clone()),
        FilterNode::All(vec![cmp(column, FilterOp::Eq, current), after_key]),
    ];
    if nullable && nulls_last {
        any.push(is_null);
    }
    Ok(FilterNode::Any(any))
}
