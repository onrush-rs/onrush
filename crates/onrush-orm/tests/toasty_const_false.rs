//! Canary: does Toasty execute a constant-`false` filter? onrush folds `is_in([])` and similar
//! predicates itself because Toasty 0.7 could not plan one. This test runs plain Toasty with an
//! empty `in_list` and a literal `false` filter on SQLite. See the comments in `field.rs` and
//! `query.rs`.

use onrush_orm::toasty;
use toasty::stmt::{IntoExpr, Path};

#[derive(Debug, toasty::Model)]
struct CfItem {
    #[key]
    #[auto]
    id: i64,
    name: String,
}

async fn db() -> toasty::Db {
    let mut models = toasty::schema::ModelSet::default();
    <CfItem as toasty::schema::Model>::register(&mut models);
    let mut b = toasty::Db::builder();
    b.models(models);
    let db = b.connect("sqlite::memory:").await.unwrap();
    db.push_schema().await.unwrap();
    db
}

#[tokio::test]
async fn an_empty_in_list_runs() {
    let db = db().await;
    let mut conn = db.connection().await.unwrap();
    CfItem::create().name("a").exec(&mut conn).await.unwrap();
    let path: Path<CfItem, i64> = CfItem::fields().id();
    let rows = CfItem::filter(path.in_list(Vec::<i64>::new()))
        .exec(&mut conn)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn a_literal_false_filter_runs() {
    let db = db().await;
    let mut conn = db.connection().await.unwrap();
    CfItem::create().name("a").exec(&mut conn).await.unwrap();
    let rows = CfItem::filter(IntoExpr::<bool>::into_expr(false))
        .exec(&mut conn)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn a_false_branch_inside_or_runs() {
    let db = db().await;
    let mut conn = db.connection().await.unwrap();
    CfItem::create().name("a").exec(&mut conn).await.unwrap();
    let path: Path<CfItem, i64> = CfItem::fields().id();
    let rows = CfItem::filter(IntoExpr::<bool>::into_expr(false).or(path.eq(1)))
        .exec(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
}
