//! The windows of a streamed export (`Repo::export_window`, ADR 0034) page by key: each window
//! starts after the last row of the one before. Shared by `export.rs` (SQLite) and the
//! PostgreSQL lane (`postgres.rs`), because the two order `NULL` differently.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, ExportScope, ListQuery, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "export_rows"]
pub struct ExRow {
    #[key]
    #[auto]
    pub id: Uuid,
    pub rank: i64,
    pub tag: Option<String>,
}

async fn add(repo: &Repo, rank: i64, tag: Option<&str>) -> ExRow {
    repo.create_with::<ExRow>(
        Changeset::new()
            .put(ExRow::RANK, rank)
            .put(ExRow::TAG, tag.map(str::to_string)),
    )
    .await
    .unwrap()
}

fn list(sort: Option<&str>) -> ListQuery {
    let params: BTreeMap<String, String> = sort
        .map(|s| BTreeMap::from([("sort".to_string(), s.to_string())]))
        .unwrap_or_default();
    ListQuery::parse::<ExRow>(&params, 20, 20).unwrap()
}

/// Every id of the export of `sort`, in windows of `size`. `between` runs after the first
/// window, as another writer would.
async fn export(
    repo: &Repo,
    sort: Option<&str>,
    size: usize,
    between: impl AsyncFnOnce(),
) -> Vec<Uuid> {
    let list = list(sort);
    let mut ids = Vec::new();
    let mut after: Option<ExRow> = None;
    let mut between = Some(between);
    loop {
        let rows = repo
            .export_window::<ExRow>(&ExportScope::Trusted, &list, after.as_ref(), size)
            .await
            .unwrap();
        ids.extend(rows.iter().map(|r| r.id));
        if let Some(f) = between.take() {
            f().await;
        }
        let done = rows.len() < size;
        after = rows.into_iter().last();
        if done || after.is_none() {
            return ids;
        }
    }
}

const SORTS: [Option<&str>; 6] = [
    None,
    Some("rank"),
    Some("-rank"),
    Some("tag"),
    Some("-tag"),
    Some("-id"),
];

pub async fn exercise(repo: &Repo) {
    // Ties on `rank` and a block of `NULL` tags, so the key and the `NULL` order matter.
    for (rank, tag) in [
        (3, Some("c")),
        (1, None),
        (2, Some("a")),
        (2, None),
        (1, Some("b")),
        (3, None),
        (2, Some("b")),
        (1, Some("a")),
        (4, None),
        (2, Some("c")),
        (5, Some("a")),
    ] {
        add(repo, rank, tag).await;
    }

    // With no other writer, the windows join into the one read of the whole list, in its order.
    for sort in SORTS {
        let whole = list(sort)
            .apply(repo.query::<ExRow>())
            .window(0, 1000)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>();
        for size in [1, 2, 3, 4, 11, 50] {
            let got = export(repo, sort, size, async || {}).await;
            assert_eq!(got, whole, "sort {sort:?}, windows of {size}");
        }
    }

    // Another writer deletes a row of the first window and inserts rows at both ends while the
    // export runs. No row repeats, and every row that exists for the whole export is in it once.
    // An `OFFSET` window would skip a row here.
    for sort in SORTS {
        let first: Vec<ExRow> = list(sort)
            .apply(repo.query::<ExRow>())
            .window(0, 3)
            .await
            .unwrap();
        let victim = first[0].id;
        let stable: BTreeSet<Uuid> = repo
            .list::<ExRow>()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .filter(|id| *id != victim)
            .collect();
        let got = export(repo, sort, 3, async || {
            assert!(repo.destroy::<ExRow>(victim).await.unwrap());
            add(repo, -100, Some("0")).await;
            add(repo, 100, Some("~")).await;
            add(repo, 0, None).await;
        })
        .await;
        let unique: BTreeSet<Uuid> = got.iter().copied().collect();
        assert_eq!(unique.len(), got.len(), "sort {sort:?}: a row repeats");
        let missing: Vec<&Uuid> = stable.difference(&unique).collect();
        assert!(
            missing.is_empty(),
            "sort {sort:?}: rows went missing: {missing:?}"
        );
    }
}
