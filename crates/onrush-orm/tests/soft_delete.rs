//! Soft deletes (`#[rush(soft_delete)]`): `destroy` hides rows, default reads exclude
//! them, and `restore`/`purge`/`query().with_trashed()` reach the hidden rows on
//! purpose. Exercised against a real (in-memory) SQLite database.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    #[rush(required)]
    slug: String,
    title: String,
    views: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A repo seeded with three notes (slugs a/b/c, views 10/20/30). Returns the repo and
/// the id of note "b" (the one most tests hide).
async fn seeded() -> (Repo, Uuid) {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for (slug, views) in [("a", "10"), ("b", "20"), ("c", "30")] {
        repo.create::<Note>(&params(&[
            ("slug", slug),
            ("title", slug),
            ("views", views),
        ]))
        .await
        .unwrap();
    }
    let b = repo.find_by(Note::SLUG, "b").await.unwrap().unwrap();
    (repo, b.id)
}

#[test]
fn marker_is_off_the_writable_surface_and_the_output_specs() {
    assert_eq!(<Note as Resource>::permitted(), &["slug", "title", "views"]);
    assert!(
        !<Note as Resource>::resource_schema()
            .fields
            .iter()
            .any(|f| f.name == "deleted_at")
    );
    assert_eq!(<Note as Resource>::soft_delete_field(), Some("deleted_at"));
    // No edge returns a hidden row, so the output schema has no marker.
    assert!(
        !<Note as Resource>::output_fields()
            .iter()
            .any(|f| f.name == "deleted_at")
    );
}

#[tokio::test]
async fn the_marker_serializes_only_on_a_hidden_row() {
    let (repo, b) = seeded().await;
    let live = repo.fetch_or_404::<Note>(b).await.unwrap();
    let json = serde_json::to_value(&live).unwrap();
    assert!(json.get("deleted_at").is_none(), "{json}");
    assert_eq!(json["slug"], "b");

    assert!(repo.destroy::<Note>(b).await.unwrap());
    let rows = repo.query::<Note>().with_trashed().all().await.unwrap();
    let hidden = rows.iter().find(|n| n.id == b).unwrap();
    let json = serde_json::to_value(hidden).unwrap();
    assert!(json["deleted_at"].as_i64().unwrap() > 0, "{json}");
    // A live row next to it still has no marker.
    let other = rows.iter().find(|n| n.id != b).unwrap();
    assert!(
        serde_json::to_value(other)
            .unwrap()
            .get("deleted_at")
            .is_none()
    );
    // `Debug` prints the field in both cases.
    assert!(format!("{live:?}").contains("deleted_at: None"));
}

#[tokio::test]
async fn destroy_hides_the_row_from_every_default_read() {
    let (repo, b) = seeded().await;
    assert!(repo.destroy::<Note>(b).await.unwrap());

    // list / count / fetch / find_by / query all skip the hidden row.
    assert_eq!(repo.list::<Note>().await.unwrap().len(), 2);
    assert_eq!(repo.count::<Note>().await.unwrap(), 2);
    assert!(repo.fetch::<Note>(b).await.unwrap().is_none());
    assert!(repo.find_by(Note::SLUG, "b").await.unwrap().is_none());
    assert_eq!(repo.query::<Note>().count().await.unwrap(), 2);
    assert!(
        repo.query::<Note>()
            .filter(Note::SLUG.eq("b"))
            .first()
            .await
            .unwrap()
            .is_none()
    );
    // Aggregates skip it too: sum of the two live rows' views (10 + 30).
    assert_eq!(
        repo.query::<Note>().sum(Note::VIEWS).await.unwrap(),
        Some(40)
    );
}

#[tokio::test]
async fn with_trashed_sees_hidden_rows() {
    let (repo, b) = seeded().await;
    repo.destroy::<Note>(b).await.unwrap();

    assert_eq!(
        repo.query::<Note>().with_trashed().count().await.unwrap(),
        3
    );
    assert_eq!(
        repo.query::<Note>()
            .with_trashed()
            .all()
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        repo.query::<Note>()
            .with_trashed()
            .sum(Note::VIEWS)
            .await
            .unwrap(),
        Some(60)
    );
    // …and a specific hidden row is reachable to inspect/restore.
    assert!(
        repo.query::<Note>()
            .with_trashed()
            .filter(Note::SLUG.eq("b"))
            .first()
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn destroy_is_idempotent_and_reports_what_it_hid() {
    let (repo, b) = seeded().await;
    assert!(repo.destroy::<Note>(b).await.unwrap()); // hid a live row
    assert!(!repo.destroy::<Note>(b).await.unwrap()); // already hidden → false
    assert!(!repo.destroy::<Note>(Uuid::nil()).await.unwrap()); // missing → false
}

#[tokio::test]
async fn restore_brings_a_hidden_row_back() {
    let (repo, b) = seeded().await;
    repo.destroy::<Note>(b).await.unwrap();
    assert_eq!(repo.count::<Note>().await.unwrap(), 2);

    assert!(repo.restore::<Note>(b).await.unwrap()); // restored
    assert_eq!(repo.count::<Note>().await.unwrap(), 3);
    assert!(repo.fetch::<Note>(b).await.unwrap().is_some());

    // Restoring a live (or missing) row is a no-op.
    assert!(!repo.restore::<Note>(b).await.unwrap());
    assert!(!repo.restore::<Note>(Uuid::nil()).await.unwrap());
}

#[tokio::test]
async fn purge_hard_deletes_even_a_live_row() {
    let (repo, b) = seeded().await;
    // Purge removes the row entirely — gone even from with_trashed, and unrestorable.
    assert!(repo.purge::<Note>(b).await.unwrap());
    assert_eq!(
        repo.query::<Note>().with_trashed().count().await.unwrap(),
        2
    );
    assert!(!repo.restore::<Note>(b).await.unwrap());
    assert!(!repo.purge::<Note>(b).await.unwrap()); // already gone
}

#[tokio::test]
async fn paginate_excludes_trashed_by_default_and_includes_with_trashed() {
    let (repo, b) = seeded().await;
    repo.destroy::<Note>(b).await.unwrap();

    let live = repo.query::<Note>().paginate(1, 10).await.unwrap();
    assert_eq!(live.total, 2);
    assert_eq!(live.items.len(), 2);

    let all = repo
        .query::<Note>()
        .with_trashed()
        .paginate(1, 10)
        .await
        .unwrap();
    assert_eq!(all.total, 3);
    assert_eq!(all.items.len(), 3);
}

// A model WITHOUT a soft-delete column: destroy hard-deletes, and restore is a loud error.
#[derive(Clone, toasty::Model, Resource)]
struct Hard {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

#[tokio::test]
async fn non_soft_delete_resource_hard_deletes_and_refuses_restore() {
    let repo = Repo::builder()
        .register::<Hard>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let h: Hard = repo
        .create::<Hard>(&params(&[("name", "x")]))
        .await
        .unwrap();

    assert_eq!(<Hard as Resource>::soft_delete_field(), None);
    assert!(repo.destroy::<Hard>(h.id).await.unwrap());
    assert_eq!(repo.count::<Hard>().await.unwrap(), 0); // really gone

    // restore on a non-soft-delete resource is an explicit internal error.
    let h2: Hard = repo
        .create::<Hard>(&params(&[("name", "y")]))
        .await
        .unwrap();
    let err = repo.restore::<Hard>(h2.id).await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(
        err.to_string().contains("not a soft-delete resource"),
        "{err}"
    );
    // purge still works (== hard delete) on a non-soft resource.
    assert!(repo.purge::<Hard>(h2.id).await.unwrap());
}

/// The soft-delete marker column must not appear in `queryable_fields` (the JSON
/// API's `sort`/`filter[...]` allowlist — PRODUCT-GAPS-2026-07.md G-5): every
/// spec-based read auto-injects `deleted_at IS NULL` unless the query opts into
/// `with_trashed()`, so filtering on the marker itself would validate and then
/// always return zero rows — a confusing dead end a public API shouldn't offer.
#[test]
fn soft_delete_marker_is_excluded_from_queryable_fields() {
    let schema = <Note as Resource>::resource_schema();
    assert!(
        schema
            .queryable_fields
            .iter()
            .all(|f| f.name != "deleted_at"),
        "{:?}",
        schema.queryable_fields
    );
    // Every other column is still there — the exclusion is specific to the marker.
    for name in ["id", "slug", "title", "views"] {
        assert!(
            schema.queryable_fields.iter().any(|f| f.name == name),
            "expected {name} in queryable_fields: {:?}",
            schema.queryable_fields
        );
    }
}

#[tokio::test]
async fn hidden_rows_cannot_be_updated_and_extreme_windows_do_not_panic() {
    let (repo, id) = seeded().await;
    repo.destroy::<Note>(id).await.unwrap();
    let error = repo
        .update::<Note>(id, &params(&[("title", "changed")]))
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 404);
    let error = repo
        .transaction(async |tx| {
            tx.update::<Note>(id, &params(&[("title", "changed")]))
                .await
        })
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), 404);
    assert!(
        repo.query::<Note>()
            .paginate(usize::MAX, 100)
            .await
            .is_err()
    );
    assert!(repo.query::<Note>().limit(usize::MAX).all().await.is_err());
    repo.restore::<Note>(id).await.unwrap();
    assert_eq!(repo.fetch::<Note>(id).await.unwrap().unwrap().title, "b");
}
