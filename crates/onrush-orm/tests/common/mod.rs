//! Fixtures shared by more than one integration-test binary.
//!
//! `Legacy` is the stand-in for a resource whose `Resource` impl is written by hand
//! rather than derived. The nine methods below have no default, so they are real CRUD
//! glue against Toasty's typed builders; the *query* bridge (`rush_query`,
//! `rush_query_count`, `rush_filter_expr`, `rush_model_id`) deliberately is not
//! implemented, so it falls through to the trait defaults. That is what `query.rs` and
//! `aggregates.rs` assert against — each of them names the resulting error.
//!
//! Included with `mod common;` (a `tests/` subdirectory is not itself a test target),
//! so each binary compiles its own copy.

#![allow(dead_code)]

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changes, FieldSpec, FieldType, FromValue, Resource, ResourceSchema, toasty};

// A model with a **hand-written** `impl Resource`: it gets CRUD, but the query
// bridge is generated from the model's fields by `#[derive(Resource)]`, so this one
// keeps the trait's defaults and the builder must say so explicitly.
#[derive(Debug, toasty::Model)]
pub struct Legacy {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
}

impl Resource for Legacy {
    type Id = Uuid;

    fn permitted() -> &'static [&'static str] {
        &["name"]
    }

    fn resource_schema() -> &'static ResourceSchema {
        // No typed field access, so nothing is queryable and no CRUD action is
        // declared — this fixture exists to reach the trait's default bridges.
        const SCHEMA: &ResourceSchema = &ResourceSchema::new("Legacy")
            .with_fields(&[FieldSpec::new("name", FieldType::Text, &[])]);
        SCHEMA
    }

    async fn rush_create(
        exec: &mut dyn toasty::Executor,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        Legacy::create()
            .name(onrush_orm::from_changes::<String>(changes, "name")?)
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_get(
        exec: &mut dyn toasty::Executor,
        id: Uuid,
    ) -> onrush_orm::Result<Option<Self>> {
        Legacy::filter_by_id(id)
            .first()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_list(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<Vec<Self>> {
        Legacy::all()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_update(
        exec: &mut dyn toasty::Executor,
        id: Uuid,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        let mut update = Legacy::filter_by_id(id).update();
        if let Some(v) = changes.get("name") {
            update = update.name(String::from_value(v)?);
        }
        update
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)?;
        Self::rush_get(exec, id)
            .await?
            .ok_or_else(|| onrush_orm::Error::not_found("Legacy not found"))
    }

    async fn rush_delete(exec: &mut dyn toasty::Executor, id: Uuid) -> onrush_orm::Result<bool> {
        let existed = Self::rush_get(exec, id).await?.is_some();
        if existed {
            Legacy::filter_by_id(id)
                .delete()
                .exec(exec)
                .await
                .map_err(onrush_orm::map_toasty_err)?;
        }
        Ok(existed)
    }

    async fn rush_count(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<u64> {
        Legacy::all()
            .count()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_find_unique(
        _exec: &mut dyn toasty::Executor,
        field: &str,
        _value: &str,
    ) -> onrush_orm::Result<Option<Self>> {
        Err(onrush_orm::Error::internal(format!(
            "no unique-field lookup for `{field}` on `Legacy`"
        )))
    }
}
