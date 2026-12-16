//! Helpers for an app's own raw SQL (`toasty::sql::query(..).bind(..)`).
//!
//! The one trap is binding a `Uuid`: toasty-driver-sqlite (0.8, 0.11 and 0.12) has no `Value::Uuid` arm and
//! hits `todo!()`, so the request dies with a panic, while the same call works on
//! PostgreSQL. [`id_value`] picks the representation for the repo's backend, so one query
//! works on both:
//!
//! ```ignore
//! let rows = toasty::sql::query("SELECT title FROM posts WHERE id = ?1")
//!     .bind(onrush_orm::sql::id_value(&repo, post_id))
//!     .column_types([toasty::stmt::Type::String])
//!     .exec(&mut conn)
//!     .await?;
//! ```
//!
//! Decoding goes the other way round: declare a uuid column as `Type::Bytes` on BOTH backends
//! and turn the value into a [`Uuid`](crate::uuid::Uuid) with
//! [`FromSqlScalar`](crate::FromSqlScalar), which accepts a native uuid, 16 bytes or canonical
//! text and returns a clean error for anything else. Never declare `Type::Uuid`: toasty's
//! drivers panic under that hint when the live cell is not exactly a uuid (a BLOB on SQLite; a
//! drifted `bytea` or `text` column on PostgreSQL). onrush's own raw paths read uuids this way.

use onrush_core::AnyId;
use toasty::stmt::Value;

use crate::repo::{Repo, SqlBackend};

/// The raw-SQL bind value for a record or user id on `repo`'s backend.
///
/// - an integer id binds as an integer;
/// - a uuid binds as 16 bytes on SQLite (its default `BLOB` storage) and as a native uuid
///   on PostgreSQL.
///
/// A uuid column declared `#[column(type = text)]` stores hyphenated text instead: bind
/// `uuid.to_string()` there. Unsupported backends get the native form.
pub fn id_value(repo: &Repo, id: impl Into<AnyId>) -> Value {
    let id = id.into();
    if let Some(n) = id.as_i64() {
        return Value::I64(n);
    }
    match id.as_uuid() {
        Some(u) => uuid_value(repo.sql_backend(), u),
        // A kind added later binds NULL, which matches no row: fail closed.
        None => Value::Null,
    }
}

fn uuid_value(backend: Result<SqlBackend, String>, uuid: crate::uuid::Uuid) -> Value {
    match backend {
        Ok(SqlBackend::Sqlite) => Value::Bytes(uuid.as_bytes().to_vec()),
        _ => Value::Uuid(uuid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uuid::Uuid;

    #[test]
    fn a_uuid_binds_by_backend() {
        let u = Uuid::from_u128(7);
        assert_eq!(
            uuid_value(Ok(SqlBackend::Sqlite), u),
            Value::Bytes(u.as_bytes().to_vec())
        );
        assert_eq!(uuid_value(Ok(SqlBackend::Postgres), u), Value::Uuid(u));
        assert_eq!(uuid_value(Err("mysql".into()), u), Value::Uuid(u));
    }
}
