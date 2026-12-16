//! `#[rush(sequence)]` on SQLite. The cases live in `common/sequence_cases.rs`.

#[path = "common/sequence_cases.rs"]
mod cases;

use onrush_orm::Repo;

async fn repo(url: &str) -> Repo {
    // Only `SeqOrder` is registered: the counter table follows by itself.
    let repo = Repo::builder()
        .register::<cases::SeqOrder>()
        .register::<cases::SeqTicket>()
        .connect(url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn numbers_for_each_scope_on_sqlite() {
    cases::exercise(&repo("sqlite::memory:").await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_never_share_a_number_on_sqlite() {
    let dir = onrush_test::unique_temp_dir("orm-sequence").with_extension("sqlite");
    let url = format!("sqlite:{}", dir.display());
    let repo = repo(&url).await;
    cases::race(&repo, 24).await;
    for suffix in ["", "-wal", "-shm", "-rush-migrate.lock"] {
        let mut p = dir.clone().into_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

/// An app with migrations has no `sync_schema`: `rush db baseline` and `rush db diff` must plan
/// the counter table, and a counter that `migrate` made must work.
#[tokio::test]
async fn migrations_plan_and_create_the_counter_table() {
    use onrush_orm::migrations;
    let base = onrush_test::unique_temp_dir("orm-sequence-migrate");
    std::fs::create_dir_all(&base).unwrap();
    let dir = base.join("migrations");
    let url = format!("sqlite:{}", base.join("app.sqlite").display());
    let repo = Repo::builder()
        .register::<cases::SeqOrder>()
        .register::<cases::SeqTicket>()
        .connect(&url)
        .await
        .unwrap();

    let plan = migrations::diff(&repo).await.unwrap();
    let tables: Vec<&str> = plan.tables.iter().map(|t| t.table.as_str()).collect();
    assert!(tables.contains(&"rush_sequences"), "{tables:?}");
    assert!(tables.contains(&"seq_orders"), "{tables:?}");
    migrations::write_migration(&dir, "add_sequences", &plan).unwrap();
    migrations::migrate(&repo, &dir).await.unwrap();
    assert!(migrations::diff(&repo).await.unwrap().is_empty());

    cases::exercise(&repo).await;
    let _ = std::fs::remove_dir_all(&base);

    // An app with no sequence resource has no counter table in its plan.
    #[derive(Clone, onrush_orm::toasty::Model, onrush_orm::Resource)]
    #[table = "seq_plain"]
    struct Plain {
        #[key]
        #[auto]
        id: onrush_orm::uuid::Uuid,
        name: String,
    }
    let repo = Repo::builder()
        .register::<Plain>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    assert!(plan.tables.iter().all(|t| t.table != "rush_sequences"));
}

mod nested {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Actor, BelongsTo, HasMany, Repo, Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "seq_shops"]
    pub struct SeqShop {
        #[key]
        #[auto]
        pub id: Uuid,
        pub name: String,
        #[rush(actor)]
        pub owner_id: i64,
        #[has_many]
        pub lines: HasMany<SeqLine>,
    }

    /// Numbered for each shop, under the parent, audited and soft-deleted.
    #[derive(Clone, toasty::Model, Resource)]
    #[table = "seq_lines"]
    #[rush(audited)]
    #[unique(shop_id, number)]
    pub struct SeqLine {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(parent)]
        #[index]
        pub shop_id: Uuid,
        #[rush(sequence(scope = shop_id))]
        pub number: i64,
        pub note: String,
        #[rush(soft_delete)]
        pub deleted_at: Option<i64>,
        #[belongs_to(key = shop_id, references = id)]
        pub seq_shop: BelongsTo<SeqShop>,
    }

    fn note(text: &str) -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::from([("note".to_string(), text.to_string())])
    }

    /// A create through `under` numbers each parent on its own (the parent key is the scope), the
    /// audit row records the number, and a soft delete and a restore keep it.
    #[tokio::test]
    async fn a_nested_audited_soft_deleted_sequence() {
        let repo = Repo::builder()
            .register::<SeqShop>()
            .register::<SeqLine>()
            .audit_trail()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        let me = repo.as_actor(Actor::user(1));
        let shop_name = |n: &str| std::collections::BTreeMap::from([("name".into(), n.into())]);
        let north = me.create::<SeqShop>(&shop_name("north")).await.unwrap();
        let south = me.create::<SeqShop>(&shop_name("south")).await.unwrap();

        let line = async |shop: Uuid, text: &str| {
            me.under::<SeqShop>(shop)
                .await
                .unwrap()
                .create::<SeqLine>(&note(text))
                .await
                .unwrap()
        };
        let n1 = line(north.id, "a").await;
        let n2 = line(north.id, "b").await;
        let s1 = line(south.id, "c").await;
        assert_eq!((n1.number, n2.number, s1.number), (1, 2, 1));

        // The audit row of the create holds the number the counter gave.
        let log = repo.audit_log::<SeqLine>(n2.id).await.unwrap();
        let number = log[0].change("number").and_then(|c| c.after.clone());
        assert_eq!(number, Some(serde_json::json!(2)), "{log:?}");

        // A soft delete keeps the number taken; a restore brings the row back with it.
        assert!(repo.destroy::<SeqLine>(n2.id).await.unwrap());
        let n3 = line(north.id, "d").await;
        assert_eq!(n3.number, 3);
        assert!(repo.restore::<SeqLine>(n2.id).await.unwrap());
        let back = repo.fetch::<SeqLine>(n2.id).await.unwrap().unwrap();
        assert_eq!(back.number, 2);
        assert_eq!(line(north.id, "e").await.number, 4);
    }
}

/// The chapter says: the unique index `(shop_id, number)` serves a lookup by `shop_id`, onrush
/// adds no index of its own, and the scope column needs no `#[index]`. A `belongs_to` and a
/// `has_many` over the scope column work without it, and the plan has no `(shop_id)` index.
mod scope_without_index {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{BelongsTo, Changeset, HasMany, Repo, Resource, migrations, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "seqx_shops"]
    pub struct SeqxShop {
        #[key]
        #[auto]
        pub id: Uuid,
        pub name: String,
        #[has_many]
        pub orders: HasMany<SeqxOrder>,
    }

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "seqx_orders"]
    #[unique(shop_id, number)]
    pub struct SeqxOrder {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(readonly)]
        pub shop_id: Uuid,
        #[belongs_to(key = shop_id, references = id)]
        pub seqx_shop: BelongsTo<SeqxShop>,
        #[rush(sequence(scope = shop_id))]
        pub number: i64,
    }

    #[tokio::test]
    async fn the_scope_column_needs_no_index_of_its_own() {
        let repo = Repo::builder()
            .register::<SeqxShop>()
            .register::<SeqxOrder>()
            .connect("sqlite::memory:")
            .await
            .unwrap();

        let plan = migrations::diff(&repo).await.unwrap();
        let base = onrush_test::unique_temp_dir("orm-sequence-noindex");
        let dir = base.join("migrations");
        let file = migrations::write_migration(&dir, "shops", &plan).unwrap();
        let sql = std::fs::read_to_string(file).unwrap();
        let indexes: Vec<&str> = sql.lines().filter(|l| l.contains("INDEX")).collect();
        assert!(
            indexes.iter().all(|l| !l.contains("(\"shop_id\")")),
            "{indexes:?}"
        );
        assert!(
            indexes
                .iter()
                .any(|l| l.contains("UNIQUE") && l.contains("(\"shop_id\", \"number\")")),
            "{indexes:?}"
        );
        let _ = std::fs::remove_dir_all(&base);

        repo.sync_schema().await.unwrap();
        let shop = repo
            .create_with::<SeqxShop>(Changeset::new().put(SeqxShop::NAME, "north"))
            .await
            .unwrap();
        for expected in [1, 2] {
            let order = repo
                .create_with::<SeqxOrder>(Changeset::new().put(SeqxOrder::SHOP_ID, shop.id))
                .await
                .unwrap();
            assert_eq!(order.number, expected);
        }
        let by_shop = repo
            .query::<SeqxOrder>()
            .filter(SeqxOrder::SHOP_ID.eq(shop.id))
            .count()
            .await
            .unwrap();
        assert_eq!(by_shop, 2);
        let loaded = repo
            .query::<SeqxShop>()
            .preload(SeqxShop::ORDERS)
            .first()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.orders.get().len(), 2);
        // The cascade goes through the `has_many`.
        assert!(repo.destroy::<SeqxShop>(shop.id).await.unwrap());
        assert_eq!(repo.count::<SeqxOrder>().await.unwrap(), 0);
    }
}
