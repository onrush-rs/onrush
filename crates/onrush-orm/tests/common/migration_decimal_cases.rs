//! `rush db diff` over exact `Decimal` columns: a NOT NULL one is added as `NUMERIC` with
//! default `0` (PostgreSQL) or as `TEXT` with default `'0'` (SQLite), never with the empty
//! string a plain text column gets, and an existing row reads back as zero. A nullable one is
//! added bare. The model then passes the schema check. Shared by `migrations.rs` (SQLite)
//! and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::{Repo, migrations, toasty};

pub mod v1 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "md_things"]
    pub struct MdThing {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
    }
}

pub mod v2 {
    use onrush_orm::{Decimal, Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "md_things"]
    pub struct MdThing {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        pub price: Decimal,
        pub rate: Option<Decimal>,
    }
}

/// `ty` and `default` are what the NOT NULL add must render (`TEXT`/`'0'` or `NUMERIC`/`0`).
pub async fn cases(url: &str, cascade: &str, ty: &str, default: &str) {
    let v1 = Repo::builder()
        .register::<v1::MdThing>()
        .connect(url)
        .await
        .unwrap();
    let mut conn = v1.db().connection().await.unwrap();
    toasty::sql::statement(format!("DROP TABLE IF EXISTS md_things{cascade}"))
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    v1.sync_schema().await.unwrap();
    let old = v1
        .create::<v1::MdThing>(&std::collections::BTreeMap::from([(
            "title".to_string(),
            "old row".to_string(),
        )]))
        .await
        .unwrap();

    let v2 = Repo::builder()
        .register::<v2::MdThing>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&v2).await.unwrap();
    let alters: Vec<_> = plan
        .to_sql()
        .lines()
        .filter(|l| l.starts_with("ALTER"))
        .map(str::to_string)
        .collect();
    let nullable_ty = ty;
    assert_eq!(
        alters,
        vec![
            format!(
                "ALTER TABLE \"md_things\" ADD COLUMN \"price\" {ty} NOT NULL DEFAULT {default};"
            ),
            format!("ALTER TABLE \"md_things\" ADD COLUMN \"rate\" {nullable_ty};"),
        ],
        "{}",
        plan.to_sql()
    );
    let mut conn = v2.db().connection().await.unwrap();
    for stmt in &alters {
        toasty::sql::statement(stmt.trim_end_matches(';').to_string())
            .exec(&mut conn)
            .await
            .unwrap();
    }
    drop(conn);
    v2.check_schema().await.expect("no drift after the add");
    assert!(migrations::diff(&v2).await.unwrap().is_empty());
    // The backfilled row reads back as an exact zero, not a parse error.
    let row = v2
        .fetch::<v2::MdThing>(old.id)
        .await
        .unwrap()
        .expect("the old row");
    assert_eq!(row.price.to_string(), "0");
    assert_eq!(row.rate, None);

    let mut conn = v2.db().connection().await.unwrap();
    let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS md_things{cascade}"))
        .exec(&mut conn)
        .await;
}
