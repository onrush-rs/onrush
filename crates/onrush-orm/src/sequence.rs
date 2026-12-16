//! Gap-free numbers for a resource (`#[rush(sequence)]`, ADR 0034).
//!
//! A `#[rush(sequence)]` column holds a human number: 1, 2, 3, and so on. The server assigns it
//! on create. `#[rush(sequence(scope = shop_id))]` counts for each value of another column.
//!
//! onrush owns one counter table, [`RushSequence`] (`rush_sequences`). A create takes the next
//! number with one statement, in the same transaction as the insert:
//!
//! ```sql
//! INSERT INTO rush_sequences (name, value) VALUES ($1, 1)
//! ON CONFLICT (name) DO UPDATE SET value = rush_sequences.value + 1
//! RETURNING value
//! ```
//!
//! - On PostgreSQL the update takes a row lock. A second create in the same scope waits until the
//!   first one commits or rolls back. So two creates never get the same number.
//! - On SQLite a write transaction already holds the one write lock.
//! - A rolled-back create rolls the counter back too. So the numbers have **no gaps**. The price
//!   is that creates in one scope run one after the other.
//!
//! A `destroy` does not give a number back. A number that a deleted row held stays a gap: that is
//! what an auditor expects of an invoice series.

use onrush_core::{Error, Result};
use toasty::Executor;

use crate::resource::{Changes, Resource};
use crate::value::Value;

/// The counter table that onrush owns. One row for each resource, column and scope. The app
/// never reads it. `rush db baseline` and `sync_schema` create it when a resource has a
/// `#[rush(sequence)]` column.
#[derive(Debug, toasty::Model)]
#[allow(dead_code)]
pub struct RushSequence {
    /// `table.column` for an unscoped sequence, `table.column:scope` for a scoped one.
    #[key]
    name: String,
    /// The last number that was handed out.
    value: i64,
}

/// What `#[rush(sequence)]` declares on a resource. `#[derive(Resource)]` generates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceSpec {
    /// The `i64` column that holds the number.
    pub field: &'static str,
    /// The column that scopes the count, from `sequence(scope = ..)`. `None` is one count for
    /// the whole table.
    pub scope: Option<&'static str>,
}

/// Register the counter model with a Toasty model set. Called once for a repo that has a
/// resource with a sequence.
pub(crate) fn register(models: &mut toasty::schema::ModelSet) {
    <RushSequence as toasty::schema::Model>::register(models);
}

/// The counter key of `spec` for the row that `changes` describes.
fn counter_name<R: Resource>(spec: SequenceSpec, changes: &Changes) -> Result<String> {
    let table = crate::changes::table_key::<R>();
    let Some(scope) = spec.scope else {
        return Ok(format!("{table}.{}", spec.field));
    };
    match changes.get(scope) {
        None | Some(Value::Null) => Err(Error::internal(format!(
            "`{}` numbers `{}` for each `{scope}`, and this create has no `{scope}`: set it \
             before the create (a `put`, the actor stamp, or the parent key)",
            R::resource_schema().name,
            spec.field,
        ))),
        Some(value) => Ok(format!(
            "{table}.{}:{}",
            spec.field,
            value.to_display_string()
        )),
    }
}

/// Take the next number of the sequence of `R` and write it into a copy of `changes`.
///
/// `exec` must be an open transaction, so the counter and the insert commit together. A value
/// that the caller put into the column is replaced: the server owns the number.
pub(crate) async fn assign<R: Resource>(
    exec: &mut dyn Executor,
    spec: SequenceSpec,
    changes: &Changes,
) -> Result<Changes> {
    let name = counter_name::<R>(spec, changes)?;
    let rows = toasty::sql::query(
        "INSERT INTO rush_sequences (name, value) VALUES ($1, 1) \
         ON CONFLICT (name) DO UPDATE SET value = rush_sequences.value + 1 RETURNING value",
    )
    .bind(name)
    .column_types([toasty::stmt::Type::I64])
    .exec(exec)
    .await
    .map_err(crate::repo::map_toasty_err)?;
    let number = rows
        .into_iter()
        .next()
        .and_then(|row| match row {
            toasty::stmt::Value::Record(record) => record.into_iter().next(),
            other => Some(other),
        })
        .and_then(|cell| match cell {
            toasty::stmt::Value::I64(n) => Some(n),
            toasty::stmt::Value::I32(n) => Some(i64::from(n)),
            _ => None,
        })
        .ok_or_else(|| Error::internal("the sequence counter returned no number"))?;
    let mut out = changes.clone();
    out.insert(spec.field.to_string(), Value::Int(number));
    Ok(out)
}
