//! Framework-managed timestamps: `#[rush(created_at)]` / `#[rush(updated_at)]` `i64`
//! columns the server stamps from the clock — never from client input — exercised
//! against a real (in-memory) SQLite database.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, current_timestamp, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<Article>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[test]
fn timestamps_are_off_the_writable_surface_but_in_output() {
    // Not mass-assignable and not validated (absent from the public/permitted set)…
    assert_eq!(<Article as Resource>::permitted(), &["title"]);
    let schema = <Article as Resource>::resource_schema();
    let public: Vec<&str> = schema.fields.iter().map(|f| f.name).collect();
    assert_eq!(public, vec!["title"]);
    // …but they are real, queryable columns, so the derive still emits field handles.
    let _ = (Article::CREATED_AT, Article::UPDATED_AT);
}

#[tokio::test]
async fn create_stamps_both_timestamps_from_the_clock() {
    let repo = repo().await;
    let before = current_timestamp();
    let a: Article = repo
        .create::<Article>(&params(&[("title", "Hello")]))
        .await
        .unwrap();
    let after = current_timestamp();

    // Both stamped within the create window, and from the *same* clock read, so a freshly
    // created record has created_at == updated_at.
    assert!(
        a.created_at >= before && a.created_at <= after,
        "{}",
        a.created_at
    );
    assert_eq!(a.created_at, a.updated_at);

    // Serialized output carries them (they're not private).
    let json = serde_json::to_value(&a).unwrap();
    assert_eq!(json["created_at"], a.created_at);
    assert_eq!(json["updated_at"], a.updated_at);
}

#[tokio::test]
async fn client_cannot_set_timestamps_via_mass_assignment() {
    let repo = repo().await;
    let before = current_timestamp();
    // A client tries to forge the timestamps; cast drops them (not in `permitted`), so
    // the server's stamp wins.
    let a: Article = repo
        .create::<Article>(&params(&[
            ("title", "Forged"),
            ("created_at", "1"),
            ("updated_at", "1"),
        ]))
        .await
        .unwrap();
    assert!(
        a.created_at >= before,
        "client value 1 must not have stuck: {}",
        a.created_at
    );
}

#[tokio::test]
async fn update_advances_updated_at_and_preserves_created_at() {
    let repo = repo().await;
    let a: Article = repo
        .create::<Article>(&params(&[("title", "v1")]))
        .await
        .unwrap();
    let (created, first_updated) = (a.created_at, a.updated_at);

    // Epoch-second granularity: cross a whole-second boundary so the re-stamp is
    // observable. (One deliberately slow test; the others don't sleep.)
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let a: Article = repo
        .update::<Article>(a.id, &params(&[("title", "v2")]))
        .await
        .unwrap();
    assert_eq!(a.title, "v2");
    // created_at is immutable; updated_at moves forward.
    assert_eq!(a.created_at, created);
    assert!(
        a.updated_at > first_updated,
        "{} !> {}",
        a.updated_at,
        first_updated
    );
}

// A model with only `created_at` (no `updated_at`) still compiles and stamps on create.
#[derive(Clone, toasty::Model, Resource)]
struct Event {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(created_at)]
    created_at: i64,
}

#[tokio::test]
async fn created_at_alone_is_supported() {
    let repo = Repo::builder()
        .register::<Event>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let before = current_timestamp();
    let e: Event = repo
        .create::<Event>(&params(&[("name", "launch")]))
        .await
        .unwrap();
    assert!(e.created_at >= before);
}

// Make sure a model that declares no timestamp attributes is unaffected — the
// stamping machinery must be opt-in, not something every resource pays for.
#[derive(toasty::Model, Resource)]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

#[tokio::test]
async fn models_without_timestamp_attributes_are_unaffected() {
    let repo = Repo::builder()
        .register::<Plain>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let p: Plain = repo
        .create::<Plain>(&params(&[("name", "x")]))
        .await
        .unwrap();
    assert_eq!(p.name, "x");
}
