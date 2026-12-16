//! Boot-time check that every foreign key is stored like the key it references.
//!
//! Toasty (0.8, and still 0.12) joins a foreign key column to the referenced key column assuming both hold
//! the same storage type. When they do not (typically `#[column(type = text)]` on a
//! `Uuid` key but not on the `Uuid` foreign keys pointing at it), the failure is far from
//! the declaration: PostgreSQL panics inside the engine (`cast_expr: cannot cast ... to
//! Uuid`) on the first `include`, and SQLite compares a BLOB with text and silently
//! matches nothing. So [`RepoBuilder::connect`](crate::RepoBuilder::connect) refuses such
//! a schema up front, naming both columns and the fix.
//!
//! The check is about storage, not about the key type, and compares storage *classes*
//! (all integer widths are one class, `TEXT` and `VARCHAR(n)` are one class): an `i64`
//! auto key declared as a 4-byte integer (toasty 0.9 to 0.11 on SQLite) and an `i64` foreign
//! key declared as an 8-byte one join without complaint. So it cannot fire for an app that keeps
//! integer ids, however its columns are declared.

use toasty::schema::app::{FieldTy, Model};
use toasty::schema::mapping;

use onrush_core::{Error, Result};

/// The storage class two columns must share to be joinable.
fn class(ty: &toasty::schema::db::Type) -> std::mem::Discriminant<toasty::schema::db::Type> {
    use toasty::schema::db::Type;
    // Collapse the widths/lengths onto one representative of each class.
    let canonical = match ty {
        Type::Integer(_) | Type::UnsignedInteger(_) => Type::Integer(8),
        Type::Float(_) => Type::Float(8),
        Type::Text | Type::VarChar(_) => Type::Text,
        Type::Blob | Type::Binary(_) => Type::Blob,
        other => other.clone(),
    };
    std::mem::discriminant(&canonical)
}

/// Verify, for every `belongs_to` of `db`'s schema, that each foreign key column has the
/// same storage type as the key column it references. Returns an [`Error`] naming the
/// first mismatch (`table.column` against `table.column`, both storage types, and the
/// fix) instead of letting a query hit it later.
///
/// [`RepoBuilder::connect`](crate::RepoBuilder::connect) calls this for you; it is public so
/// a test or tool that builds a bare [`toasty::Db`] can run the same check.
pub fn check_fk_storage(db: &toasty::Db) -> Result<()> {
    let schema = db.schema();
    let primitive_column = |field: toasty::schema::app::FieldId| {
        schema
            .mapping
            .models
            .get(&field.model)
            .and_then(|m| m.fields.get(field.index))
            .and_then(mapping::Field::as_primitive)
            .map(|p| schema.db.column(p.column))
    };
    for model in schema.app.models() {
        let Model::Root(root) = model else { continue };
        for field in &root.fields {
            let FieldTy::BelongsTo(belongs_to) = &field.ty else {
                continue;
            };
            for pair in &belongs_to.foreign_key.fields {
                let (Some(fk), Some(key)) =
                    (primitive_column(pair.source), primitive_column(pair.target))
                else {
                    continue;
                };
                if class(&fk.storage_ty) == class(&key.storage_ty) {
                    continue;
                }
                let table =
                    |c: &toasty::schema::db::Column| schema.db.table(c.id.table).name.clone();
                let (fk_name, key_name) = (
                    format!("{}.{}", table(fk), fk.name),
                    format!("{}.{}", table(key), key.name),
                );
                return Err(Error::internal(format!(
                    "foreign key `{fk_name}` is stored as {:?} but references `{key_name}`, \
                     which is stored as {:?}; the database cannot join them (Toasty panics or \
                     silently matches nothing). Declare the same `#[column(type = ...)]` on \
                     both columns, or on neither",
                    fk.storage_ty, key.storage_ty
                )));
            }
        }
    }
    Ok(())
}

/// Refuse, on PostgreSQL, a `Uuid` model column stored as text (`#[column(type = text)]`).
///
/// Toasty (0.8, and still 0.12) panics inside its engine on PostgreSQL when a typed filter compares such a
/// column with a `Uuid` (`count()` filtered by it hits `todo!` in `stmt/ty.rs`), while on
/// SQLite the same query silently returns 0. So it is refused at connect, naming the
/// column and the fix, consistent with [`check_fk_storage`]. Native `uuid` is PostgreSQL's
/// default; SQLite keeps allowing text storage (a 16-byte BLOB is the supported one there).
pub(crate) fn check_pg_uuid_storage(db: &toasty::Db) -> Result<()> {
    let schema = db.schema();
    for model in schema.app.models() {
        let Model::Root(root) = model else { continue };
        for field in &root.fields {
            if !crate::aggregate::is_uuid_field(field) {
                continue;
            }
            let Some(column) = schema
                .mapping
                .models
                .get(&field.id.model)
                .and_then(|m| m.fields.get(field.id.index))
                .and_then(mapping::Field::as_primitive)
                .map(|p| schema.db.column(p.column))
            else {
                continue;
            };
            if matches!(
                column.storage_ty,
                toasty::schema::db::Type::Text | toasty::schema::db::Type::VarChar(_)
            ) {
                return Err(Error::internal(format!(
                    "uuid column `{}.{}` is declared `#[column(type = text)]`, which is not \
                     supported on PostgreSQL (Toasty panics on typed filters over a \
                     text-stored uuid there). Remove the `#[column(type = text)]` so it is \
                     stored as a native `uuid`",
                    schema.db.table(column.id.table).name,
                    column.name
                )));
            }
        }
    }
    Ok(())
}

/// Refuse a `#[unique]` index over a `Decimal` column on SQLite. SQLite keeps a decimal as
/// `TEXT`, so the index compares text: `1.5` and `1.50` would both insert, while PostgreSQL
/// (a native `numeric`) refuses the second. One declaration must mean one rule on both
/// backends, so the boot fails here and names the column.
pub(crate) fn check_sqlite_decimal_unique(db: &toasty::Db) -> Result<()> {
    let schema = db.schema();
    for table in &schema.db.tables {
        for index in table.indices.iter().filter(|i| i.unique && !i.primary_key) {
            for part in &index.columns {
                let column = schema.db.column(part.column);
                if crate::aggregate::is_decimal_model_column(db, &table.name, &column.name) {
                    return Err(Error::internal(format!(
                        "`{}.{}` is a `Decimal` column with `#[unique]`, which is not supported \
                         on SQLite: SQLite stores a decimal as TEXT, so `1.5` and `1.50` would \
                         both insert. Remove `#[unique]`, run on PostgreSQL, or use an `i64` of \
                         minor units with `#[rush(decimal)]`",
                        table.name, column.name
                    )));
                }
            }
        }
    }
    Ok(())
}
