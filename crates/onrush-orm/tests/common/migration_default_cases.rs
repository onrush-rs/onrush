//! `rush db diff` over `#[rush(default = ..)]`: an added column carries its declared default,
//! a NOT NULL column without one lists its zero fill, and applying the file leaves the rows
//! that existed with the declared values. Shared by `migrations.rs` (SQLite) and the
//! PostgreSQL lane (`postgres.rs`). ADR 0018.

#![allow(dead_code)]

use onrush_orm::{Repo, migrations, toasty};

pub mod v1 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "md_products"]
    pub struct MdProduct {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
    }
}

/// Gained five columns with a default, one NOT NULL column without, one nullable column.
pub mod v2 {
    use onrush_orm::{Decimal, Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "md_products"]
    pub struct MdProduct {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
        #[rush(default = true)]
        pub active: bool,
        #[rush(default = 3)]
        pub stock: i64,
        #[rush(default = "it's new")]
        pub label: String,
        #[rush(default = "1.5", scale = 2)]
        pub tax: Decimal,
        #[rush(default = 0.5)]
        pub ratio: f64,
        #[rush(default = "n/a")]
        pub note: Option<String>,
        /// No default: the existing rows get a zero.
        pub score: i64,
        pub nickname: Option<String>,
    }
}

/// Run the cases on the database at `url`. `cascade` is the `DROP TABLE` suffix of the dialect.
/// `bool_true` is how its `ADD COLUMN` writes `true`; `dec_one_five` is the `1.50` literal.
pub async fn cases(url: &str, cascade: &str, bool_true: &str, dec_one_five: &str) {
    let v1 = Repo::builder()
        .register::<v1::MdProduct>()
        .connect(url)
        .await
        .unwrap();
    let mut conn = v1.db().connection().await.unwrap();
    toasty::sql::statement(format!("DROP TABLE IF EXISTS md_products{cascade}"))
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    v1.sync_schema().await.unwrap();
    let params = std::collections::BTreeMap::from([("name".to_string(), "old".to_string())]);
    v1.create::<v1::MdProduct>(&params).await.unwrap();

    let v2 = Repo::builder()
        .register::<v2::MdProduct>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&v2).await.unwrap();
    let sql = plan.to_sql();
    // The `ADD COLUMN` line of one column, whatever type the dialect spells.
    let line = |column: &str| {
        let head = format!("ALTER TABLE \"md_products\" ADD COLUMN \"{column}\" ");
        sql.lines()
            .find(|l| l.starts_with(&head))
            .unwrap_or_else(|| panic!("no ADD COLUMN for {column} in:\n{sql}"))
            .to_string()
    };
    // The declared default is the DEFAULT of the added column, in the dialect's own literals.
    assert!(line("active").ends_with(&format!(" NOT NULL DEFAULT {bool_true};")));
    assert!(line("stock").ends_with(" NOT NULL DEFAULT 3;"));
    assert!(line("label").ends_with(" NOT NULL DEFAULT 'it''s new';"));
    assert!(line("tax").ends_with(&format!(" NOT NULL DEFAULT {dec_one_five};")));
    assert!(line("ratio").ends_with(" NOT NULL DEFAULT 0.5;"));
    // A nullable column keeps NULL as its type zero, so its declared default is still written.
    assert!(line("note").ends_with(" DEFAULT 'n/a';") && !line("note").contains("NOT NULL"));
    // No declared default: the type zero, and a note that says so.
    assert!(line("score").ends_with(" NOT NULL DEFAULT 0;"), "{sql}");
    let notes = migrations::backfill_notes(&plan);
    assert_eq!(
        notes.len(),
        1,
        "only `score` has no declared default: {notes:?}"
    );
    assert!(notes[0].contains("md_products.score"), "{notes:?}");
    assert!(notes[0].contains("#[rush(default = ..)]"), "{notes:?}");
    assert!(
        sql.contains("-- review: backfill:"),
        "the file keeps the note:\n{sql}"
    );
    assert!(
        plan.summary().contains("review notes"),
        "{}",
        plan.summary()
    );
    // A nullable column with no default is added plain.
    assert!(line("nickname").ends_with(" TEXT;"), "{sql}");

    // Apply the plan: the row that existed has the declared values, and no drift is left.
    // Run the statements directly: a ledger on this database would stop the `sync_schema` of
    // the other tests that share it.
    let mut conn = v2.db().connection().await.unwrap();
    for statement in plan.tables.iter().flat_map(|t| &t.statements) {
        toasty::sql::statement(statement.clone())
            .exec(&mut conn)
            .await
            .unwrap();
    }
    drop(conn);
    assert!(migrations::diff(&v2).await.unwrap().is_empty());
    let row = v2.list::<v2::MdProduct>().await.unwrap().remove(0);
    assert!(row.active, "the existing row got the declared `true`");
    assert_eq!(row.stock, 3);
    assert_eq!(row.label, "it's new");
    assert_eq!(row.tax, "1.5".parse().unwrap());
    assert_eq!(row.ratio, 0.5);
    assert_eq!(row.note.as_deref(), Some("n/a"));
    assert_eq!(row.score, 0, "the zero fill");
    assert_eq!(row.nickname, None);
    // A new row takes the same defaults from the app, whatever the table's own DEFAULT is.
    let params = std::collections::BTreeMap::from([
        ("name".to_string(), "new".to_string()),
        ("score".to_string(), "9".to_string()),
    ]);
    let created = v2.create::<v2::MdProduct>(&params).await.unwrap();
    assert!(created.active && created.stock == 3 && created.label == "it's new");
}
