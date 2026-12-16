//! K4: `onrush_orm::sql::id_value` binds a record id in an app's own raw `toasty::sql`
//! query on both backends (a Uuid panics the SQLite driver if bound directly). Shared by
//! `sql_id_value.rs` (SQLite) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, SqlBackend, sql::id_value, toasty};

#[derive(Clone, toasty::Model, Resource)]
pub struct IvDoc {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct IvNum {
    #[key]
    #[auto]
    pub id: i64,
    #[rush(required)]
    pub title: String,
}

pub const TABLES: [&str; 2] = ["iv_docs", "iv_nums"];

fn params(title: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("title".to_string(), title.to_string())])
}

fn placeholder(repo: &Repo) -> &'static str {
    match repo.sql_backend() {
        Ok(SqlBackend::Postgres) => "$1",
        _ => "?1",
    }
}

async fn titles(repo: &Repo, sql: String, bind: toasty::stmt::Value) -> Vec<String> {
    let mut conn = repo.db().connection().await.unwrap();
    let rows = toasty::sql::query(sql)
        .bind(bind)
        .column_types([toasty::stmt::Type::String])
        .exec(&mut conn)
        .await
        .unwrap();
    rows.into_iter()
        .map(|row| match row {
            toasty::stmt::Value::Record(r) => match r.into_iter().next() {
                Some(toasty::stmt::Value::String(s)) => s,
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        })
        .collect::<Vec<_>>()
}

/// `repo` has `IvDoc` and `IvNum` registered and their tables created empty.
pub async fn cases(repo: &Repo) {
    uuid_cases(repo).await;
    num_cases(repo).await;
}

/// The i64 half: an `i64` binds as an integer. Needs a backend that accepts `IvNum`.
pub async fn num_cases(repo: &Repo) {
    let num = repo.create::<IvNum>(&params("a num")).await.unwrap();
    let ph = placeholder(repo);
    let found = titles(
        repo,
        format!("SELECT title FROM iv_nums WHERE id = {ph}"),
        id_value(repo, num.id),
    )
    .await;
    assert_eq!(found, vec!["a num".to_string()]);
}

/// The uuid half, which runs on both backends. `repo` has `IvDoc` registered.
pub async fn uuid_cases(repo: &Repo) {
    let doc = repo.create::<IvDoc>(&params("a doc")).await.unwrap();
    repo.create::<IvDoc>(&params("another")).await.unwrap();
    let ph = placeholder(repo);

    // a uuid, from the typed value and from an erased AnyId
    for bind in [
        id_value(repo, doc.id),
        id_value(repo, onrush_orm::AnyId::from(doc.id)),
    ] {
        let found = titles(
            repo,
            format!("SELECT title FROM iv_docs WHERE id = {ph}"),
            bind,
        )
        .await;
        assert_eq!(found, vec!["a doc".to_string()]);
    }
    // an unknown uuid matches nothing
    let found = titles(
        repo,
        format!("SELECT title FROM iv_docs WHERE id = {ph}"),
        id_value(repo, Uuid::from_u128(1)),
    )
    .await;
    assert!(found.is_empty());
    // the helper is a bind value, not SQL: it carries the right representation
    match (repo.sql_backend(), id_value(repo, doc.id)) {
        (Ok(SqlBackend::Sqlite), toasty::stmt::Value::Bytes(b)) => assert_eq!(b.len(), 16),
        (Ok(SqlBackend::Postgres), toasty::stmt::Value::Uuid(u)) => assert_eq!(u, doc.id),
        (backend, value) => panic!("{backend:?} bound {value:?}"),
    }
}
