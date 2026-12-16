//! K4: `rush db diff` over a uuid column: a nullable one is added as `BLOB` (SQLite) or
//! `UUID` (PostgreSQL) and the model then passes the schema check; a NOT NULL one is
//! added nullable, with review lines for the backfill, since the database has nothing to
//! backfill existing rows with.
//! Shared by `migrations.rs` (SQLite) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use onrush_orm::{Repo, migrations, toasty};

pub mod v1 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "mu_things"]
    pub struct MuThing {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
    }
}

/// Gained a nullable uuid reference.
pub mod v2 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "mu_things"]
    pub struct MuThing {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        pub parent_ref: Option<Uuid>,
    }
}

/// Gained a NOT NULL uuid.
pub mod v3 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "mu_things"]
    pub struct MuThing {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        pub ext_id: Uuid,
    }
}

/// Gained a NOT NULL uuid stored as text: the same nullable add, as TEXT.
pub mod v4 {
    use onrush_orm::{Resource, toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "mu_things"]
    pub struct MuThing {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        #[column(type = text)]
        pub ext: Uuid,
    }
}

/// Gained a NOT NULL plain bytes column: unrenderable, but not a uuid (no `Option<Uuid>` hint).
pub mod v5 {
    use onrush_orm::{toasty, uuid::Uuid};

    #[derive(Clone, toasty::Model)]
    #[table = "mu_things"]
    pub struct MuThing {
        #[key]
        #[auto]
        pub id: Uuid,
        pub title: String,
        pub digest: Vec<u8>,
    }
}

/// `url` names a database the cases may create and drop `mu_things` in. `ty` is the
/// column type the nullable add must render (`BLOB` or `UUID`).
pub async fn cases(url: &str, cascade: &str, ty: &str) {
    let v1 = Repo::builder()
        .register::<v1::MuThing>()
        .connect(url)
        .await
        .unwrap();
    let mut conn = v1.db().connection().await.unwrap();
    toasty::sql::statement(format!("DROP TABLE IF EXISTS mu_things{cascade}"))
        .exec(&mut conn)
        .await
        .unwrap();
    drop(conn);
    v1.sync_schema().await.unwrap();

    // a nullable uuid column is added, with no default
    let v2 = Repo::builder()
        .register::<v2::MuThing>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&v2).await.unwrap();
    assert_eq!(
        plan.to_sql()
            .lines()
            .filter(|l| l.starts_with("ALTER"))
            .collect::<Vec<_>>(),
        vec![format!(
            "ALTER TABLE \"mu_things\" ADD COLUMN \"parent_ref\" {ty};"
        )],
        "{}",
        plan.to_sql()
    );
    // ...and applying it makes the model pass the schema check (the type is right)
    let mut conn = v2.db().connection().await.unwrap();
    toasty::sql::statement(format!(
        "ALTER TABLE \"mu_things\" ADD COLUMN \"parent_ref\" {ty}"
    ))
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);
    v2.check_schema()
        .await
        .expect("no drift after the nullable add");
    assert!(migrations::diff(&v2).await.unwrap().is_empty());

    // a NOT NULL uuid has no value for the rows that exist: the plan adds it as a nullable
    // column (never a bogus default), and the review lines carry the steps that finish it
    let v3 = Repo::builder()
        .register::<v3::MuThing>()
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&v3).await.unwrap();
    let sql = plan.to_sql();
    assert_eq!(
        sql.lines()
            .filter(|l| l.starts_with("ALTER"))
            .collect::<Vec<_>>(),
        vec![format!(
            "ALTER TABLE \"mu_things\" ADD COLUMN \"ext_id\" {ty};"
        )],
        "{sql}"
    );
    assert!(sql.contains("mu_things.ext_id"), "{sql}");
    assert!(sql.contains("NOT NULL in the model"), "{sql}");
    assert!(
        sql.contains("-- UPDATE \"mu_things\" SET \"ext_id\" = "),
        "{sql}"
    );
    assert!(sql.contains("run `rush db diff` again"), "{sql}");
    assert!(sql.contains("The nil uuid means nobody"), "{sql}");

    let v4 = Repo::builder().register::<v4::MuThing>().connect(url).await;
    if url.starts_with("postgres") {
        // a text-stored uuid is refused at connect on PostgreSQL
        assert!(
            v4.err()
                .expect("refused")
                .to_string()
                .contains("mu_things.ext")
        );
    } else {
        // stored as text: the same plan, with a TEXT column
        let sql = migrations::diff(&v4.unwrap()).await.unwrap().to_sql();
        assert!(
            sql.contains("ALTER TABLE \"mu_things\" ADD COLUMN \"ext\" TEXT;"),
            "{sql}"
        );
        assert!(sql.contains("mu_things.ext"), "{sql}");
    }

    // a NOT NULL bytes column that is no uuid keeps the generic unrenderable error
    let v5 = Repo::builder()
        .register::<v5::MuThing>()
        .connect(url)
        .await
        .unwrap();
    let err = migrations::diff(&v5).await.unwrap_err().to_string();
    assert!(err.contains("mu_things.digest"), "{err}");
    assert!(!err.contains("uuid"), "not a uuid column: {err}");
    assert!(err.contains("write this migration by hand"), "{err}");

    let mut conn = v3.db().connection().await.unwrap();
    let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS mu_things{cascade}"))
        .exec(&mut conn)
        .await;
}
