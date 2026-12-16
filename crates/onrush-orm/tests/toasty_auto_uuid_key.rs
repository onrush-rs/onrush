//! Upstream-Toasty regression guard for the shape every uuid-keyed onrush resource uses:
//! `#[key] #[auto] id: Uuid` on SQLite (K3). Plain Toasty only, like
//! `toasty_keys.rs`; the cases live in `common/toasty_uuid_key_cases.rs` so the
//! PostgreSQL lane (`postgres.rs`) runs the same assertions.
//!
//! Not here: a text-stored PK referenced by a BLOB/uuid FK. Toasty 0.8 panics on it
//! (PostgreSQL, `cast_expr`) or silently matches nothing (SQLite), so onrush refuses that
//! schema at connect time instead; that check (`check_fk_storage`) is exercised below.

#[path = "common/toasty_uuid_key_cases.rs"]
mod cases;

const SQLITE: &str = "sqlite::memory:";

#[tokio::test]
async fn auto_uuid_key_ids_unique_update_delete() {
    cases::ids_unique_update_delete(SQLITE, false).await;
}

#[tokio::test]
async fn auto_uuid_key_includes() {
    cases::includes(SQLITE, false).await;
}

#[tokio::test]
async fn auto_uuid_key_relation_filters_and_null() {
    cases::relation_filters_and_null(SQLITE, false).await;
}

#[tokio::test]
async fn text_pk_vs_blob_fk_is_refused() {
    cases::text_pk_vs_blob_fk_is_refused(SQLITE).await;
}

#[tokio::test]
async fn text_pk_and_text_fk_work() {
    cases::text_pk_and_text_fk_work(SQLITE, false).await;
}

/// Canary: `check_fk_storage` is needed while this fails; when it passes after a toasty
/// bump the check is purely defensive.
#[tokio::test]
#[ignore = "canary: run with --ignored after a toasty bump; when it passes, check_fk_storage is defensive"]
async fn canary_text_pk_vs_blob_fk_resolves() {
    cases::canary_text_pk_vs_blob_fk_resolves(SQLITE, false).await;
}

/// Canary for a typed filter over a text-stored uuid (`check_pg_uuid_storage` refuses it on
/// PostgreSQL; SQLite returned 0 in toasty 0.8).
#[tokio::test]
#[ignore = "canary: run with --ignored after a toasty bump; when it passes, check_pg_uuid_storage is defensive"]
async fn canary_typed_filter_over_text_uuid() {
    cases::canary_typed_filter_over_text_uuid(SQLITE, false).await;
}
