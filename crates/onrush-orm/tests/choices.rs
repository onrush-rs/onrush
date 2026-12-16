//! The rows of a reference `<select>` on SQLite (ADR 0011). The cases live in
//! `common/choices_cases.rs`; the PostgreSQL lane (`postgres.rs`) runs the same ones.

#[path = "common/choices_cases.rs"]
mod cases;

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            let repo = cases::sqlite_repo().await;
            cases::$name(&repo).await;
        }
    )*};
}

sqlite_case!(
    case_trusted_rows_sorted_by_label,
    case_no_label_no_select,
    case_actor_scope,
    case_int_key,
    case_parent_scoped_is_none,
    case_labels_by_key,
    case_label_with_and_filter,
);

#[tokio::test]
async fn case_the_cap_is_not_a_cut() {
    let repo = cases::sqlite_repo().await;
    cases::case_the_cap_is_not_a_cut(&repo).await;
}
