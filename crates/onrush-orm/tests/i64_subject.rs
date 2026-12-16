//! The tests whose subject is an integer (`i64`) record key. The cases live in
//! `common/i64_subject_cases.rs`; the same bodies run on PostgreSQL (`postgres.rs`). Toasty
//! 0.12 stores an `#[auto] i64` key in 8 bytes on SQLite too, so they run on both backends.

#[path = "common/i64_subject_cases.rs"]
mod cases;

const SQLITE: &str = "sqlite::memory:";

#[tokio::test]
async fn predicates_into_a_child_without_a_filter_bridge_are_a_named_error_on_sqlite() {
    cases::predicates_into_a_child_without_a_filter_bridge_are_a_named_error(SQLITE, false).await;
}

#[tokio::test]
async fn sum_of_an_i64_key_filtered_on_a_uuid_column_on_sqlite() {
    cases::sum_of_an_i64_key_filtered_on_a_uuid_column(SQLITE, false).await;
}

/// The uuid twin of the first case, which SQLite accepts: the named error for a relation
/// predicate into a hand-written child without a filter bridge, and the aggregate path
/// where the same predicate works.
#[tokio::test]
async fn predicates_into_a_child_without_a_filter_bridge_are_a_named_error_on_sqlite_uuid() {
    cases::predicates_into_a_child_without_a_filter_bridge_are_a_named_error_uuid(SQLITE, false)
        .await;
}
