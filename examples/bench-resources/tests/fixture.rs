//! Keeps the budget fixture honest: if the shape drifts (a model dropped, the
//! route table shrinks) the A/B in `scripts/compile-budget.sh` no longer measures
//! what it claims to.

use bench_resources::{ROUTE_PATTERNS, sample_paths};

#[test]
fn the_route_table_has_the_expected_entries() {
    // 200 hand-written routes, plus the derived mounts (one entry per pattern):
    // `/memos` 9 (4 CRUD, `publish`, its bulk route, `draft`, 2 live), `/folders` 6
    // (4 CRUD, 2 live) and the nested `/entries` 6 (4 CRUD, 2 live).
    assert_eq!(ROUTE_PATTERNS.len(), 221);
    assert!(ROUTE_PATTERNS.iter().any(|(_, p)| *p == "/memos/publish"));
    assert!(
        ROUTE_PATTERNS
            .iter()
            .any(|(_, p)| *p == "/memos/{id}/publish")
    );
    assert!(
        ROUTE_PATTERNS
            .iter()
            .any(|(_, p)| *p == "/folders/{folder_id}/entries")
    );
}

#[test]
fn the_resources_register() {
    // `register_all` registers every `#[derive(Resource)]` model in the process.
    let _ = bench_resources::models::Account::TITLE;
    let _ = bench_resources::models::Memo::PUBLISHED;
    let builder = onrush::prelude::Repo::builder().register_all();
    drop(builder);
}

#[test]
fn path_macro_renders_both_spellings() {
    let paths = sample_paths(7, 9, Some("x"));
    assert_eq!(paths[0].as_str(), "/accounts/7");
    assert_eq!(paths[2].as_str(), "/accounts/7/attachments/9");
    assert_eq!(paths[3].as_str(), "/accounts?page=2&q=x");
}

/// `routes!` lives in a *library* crate here and the call sites in this
/// integration test are a different crate: `bench_resources::path!` must expand
/// without the caller importing any hidden helper macro (the arms are emitted
/// into the macro directly).
#[test]
fn macros_work_across_crates() {
    assert_eq!(
        bench_resources::path!("/accounts/{id}", 7).as_str(),
        "/accounts/7"
    );
    assert_eq!(
        bench_resources::path!("/accounts/{}", 7).as_str(),
        "/accounts/7"
    );
    assert_eq!(
        bench_resources::path!(
            "/accounts/{id}/attachments/{attachment_id}",
            id = 1,
            attachment_id = 2
        )
        .as_str(),
        "/accounts/1/attachments/2"
    );
    assert_eq!(
        bench_resources::path!(
            "/accounts/{id}/attachments/{attachment_id}",
            id = 1,
            attachment_id = 2,
            ?tab = "x"
        )
        .as_str(),
        "/accounts/1/attachments/2?tab=x"
    );
}

/// `Entry::number` is `#[rush(sequence(scope = folder_id))]`: the server counts the entries of
/// each folder from 1, and a second folder starts at 1 again. A client cannot set it.
#[tokio::test]
async fn entries_are_numbered_for_each_folder() {
    use bench_resources::models::{Entry, Folder};
    use onrush::prelude::*;

    let repo = Repo::builder()
        .register::<Folder>()
        .register::<Entry>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let owner = repo.as_actor(Actor::user(Uuid::new_v4()));
    let mut numbers = Vec::new();
    for name in ["inbox", "archive"] {
        let folder = owner
            .create_with::<Folder>(Changeset::new().put(Folder::NAME, name))
            .await
            .unwrap();
        // The fixture keeps its columns private, so read the key from the JSON form.
        let folder_id: Uuid =
            serde_json::from_value(serde_json::to_value(&folder).unwrap()["id"].clone()).unwrap();
        let entries = owner.under::<Folder>(folder_id).await.unwrap();
        for title in ["first", "second"] {
            let entry = entries
                .create_with::<Entry>(Changeset::new().put(Entry::TITLE, title))
                .await
                .unwrap();
            numbers.push(
                serde_json::to_value(&entry).unwrap()["number"]
                    .as_i64()
                    .unwrap(),
            );
        }
    }
    assert_eq!(numbers, [1, 2, 1, 2]);
}
