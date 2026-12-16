//! Lifecycle diagnostics: the unregistered-model guard, the unknown-changeset-key
//! guard, the checkbox false round-trip, and the schema self-check against a
//! deliberately drifted on-disk database.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, FieldRef, Repo, Resource, toasty};

/// A misspelled handle (`done` typed as `doen`): the compiler cannot catch a hand-built name,
/// so the write path must.
fn doen() -> FieldRef<Item, bool> {
    FieldRef::new("doen")
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    done: bool,
}

#[derive(Clone, toasty::Model, Resource)]
struct Orphan {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
}

// --- unregistered models fail with a named diagnostic, not a Toasty panic ---------

#[tokio::test]
async fn every_repo_method_names_an_unregistered_model() {
    // Only `Item` is registered; `Orphan` is declared but forgotten.
    let repo = Repo::builder()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    let assert_unregistered = |err: onrush_orm::Error| {
        assert_eq!(err.status_code(), 500);
        assert!(!err.is_public());
        let msg = err.to_string();
        assert!(
            msg.contains("`Orphan` is not registered with this Repo")
                && msg.contains(".register::<Orphan>()"),
            "diagnostic should name the model and the fix: {msg}"
        );
    };

    let p = params(&[("label", "x")]);
    assert_unregistered(repo.create::<Orphan>(&p).await.unwrap_err());
    assert_unregistered(
        repo.create_with::<Orphan>(Changeset::new().put(Orphan::LABEL, "x"))
            .await
            .unwrap_err(),
    );
    assert_unregistered(repo.fetch::<Orphan>(Uuid::nil()).await.unwrap_err());
    assert_unregistered(repo.fetch_or_404::<Orphan>(Uuid::nil()).await.unwrap_err());
    assert_unregistered(repo.list::<Orphan>().await.unwrap_err());
    assert_unregistered(
        repo.find_by_column::<Orphan>("label", "x")
            .await
            .unwrap_err(),
    );
    assert_unregistered(repo.update::<Orphan>(Uuid::nil(), &p).await.unwrap_err());
    assert_unregistered(
        repo.update_with::<Orphan>(Uuid::nil(), Changeset::new().put(Orphan::LABEL, "x"))
            .await
            .unwrap_err(),
    );
    assert_unregistered(repo.destroy::<Orphan>(Uuid::nil()).await.unwrap_err());
    assert_unregistered(repo.count::<Orphan>().await.unwrap_err());
    assert_unregistered(repo.query::<Orphan>().all().await.unwrap_err());
    assert_unregistered(repo.query::<Orphan>().count().await.unwrap_err());

    // The registered model keeps working, of course.
    assert_eq!(repo.count::<Item>().await.unwrap(), 0);
}

// --- unknown changeset keys are a loud internal error, never a silent drop --------

#[tokio::test]
async fn typoed_put_key_is_a_named_internal_error() {
    let repo = Repo::builder()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // `done` misspelled: previously this was silently dropped (the create succeeded
    // and the value was lost). Now the bridge errors and names the key.
    let cs = Changeset::new()
        .cast(&params(&[("name", "x")]), Item::NAME)
        .put(doen(), true);
    let err = repo.create_with::<Item>(cs).await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    assert!(!err.is_public());
    let msg = err.to_string();
    assert!(msg.contains("doen") && msg.contains("Item"), "{msg}");

    // Same guard on the update path.
    let item: Item = repo
        .create::<Item>(&params(&[("name", "x")]))
        .await
        .unwrap();
    let err = repo
        .update_with::<Item>(item.id, Changeset::new().put(doen(), true))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("doen"), "{err}");
}

// --- the checkbox false round-trip (H12), at the data layer ------------------------

#[tokio::test]
async fn checkbox_false_value_flips_the_column_on_update() {
    let repo = Repo::builder()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // Create checked (the form submits `done=false&done=true`; last-wins parsing
    // yields "true").
    let item: Item = repo
        .create::<Item>(&params(&[("name", "todo"), ("done", "true")]))
        .await
        .unwrap();
    assert!(item.done);

    // Un-check on the edit form: with the hidden input the browser now submits
    // `done=false` (instead of omitting the key entirely), and the update persists it.
    let updated: Item = repo
        .update::<Item>(item.id, &params(&[("name", "todo"), ("done", "false")]))
        .await
        .unwrap();
    assert!(!updated.done, "un-checking must persist false");

    // Re-check it (hidden `false` + checkbox `true`, last wins → "true").
    let updated: Item = repo
        .update::<Item>(item.id, &params(&[("name", "todo"), ("done", "true")]))
        .await
        .unwrap();
    assert!(updated.done);
}

/// A model whose only writable field is the checkbox — the shape that used to 400.
#[derive(Clone, toasty::Model, Resource)]
struct Toggle {
    #[key]
    #[auto]
    id: Uuid,
    enabled: bool,
}

#[tokio::test]
async fn single_checkbox_form_no_longer_trips_the_empty_changeset_400() {
    let repo = Repo::builder()
        .register::<Toggle>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // Unchecked submit: the hidden input means the params carry `enabled=false`
    // instead of nothing, so the changeset has one change and `apply` passes —
    // previously this was a public 400 "changeset has no changes to apply".
    let toggle: Toggle = repo
        .create::<Toggle>(&params(&[("enabled", "false")]))
        .await
        .unwrap();
    assert!(!toggle.enabled);

    let on: Toggle = repo
        .update::<Toggle>(toggle.id, &params(&[("enabled", "true")]))
        .await
        .unwrap();
    assert!(on.enabled);

    // …and back off: absent-then-false actually flips the column.
    let off: Toggle = repo
        .update::<Toggle>(toggle.id, &params(&[("enabled", "false")]))
        .await
        .unwrap();
    assert!(!off.enabled);
}

// --- schema self-check against a deliberately drifted on-disk database ------------

/// A scratch SQLite file in the OS tempdir, removed with its `-wal` and `-shm` files on drop.
struct TempDb(onrush_test::ScratchDir);

impl TempDb {
    fn new(tag: &str) -> Self {
        TempDb(onrush_test::ScratchDir::file(
            &format!("orm-lifecycle-{tag}"),
            "sqlite",
        ))
    }

    fn url(&self) -> String {
        format!("sqlite:{}", self.0.display())
    }
}

/// The same logical model in two versions: v2 gained a column. Same struct name, so
/// both map to the same table — exactly what happens when an app's model evolves
/// between runs against a persistent dev database.
mod v1 {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Article {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
    }
}

mod v2 {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Article {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        pub subtitle: String,
    }
}

#[tokio::test]
async fn sync_schema_names_a_drifted_column_at_boot() {
    let db = TempDb::new("drift");

    // Boot 1: the v1 model creates the table.
    {
        let repo = Repo::builder()
            .register::<v1::Article>()
            .connect(&db.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        repo.create::<v1::Article>(&params(&[("title", "hello")]))
            .await
            .unwrap();
    }

    // Boot 2: the model gained `subtitle`, the table didn't. Previously this booted
    // silently and the first insert panicked inside the driver; now boot itself fails
    // with the table, the column, and the remediation.
    let repo = Repo::builder()
        .register::<v2::Article>()
        .connect(&db.url())
        .await
        .unwrap();
    let err = repo.sync_schema().await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(
        msg.contains("articles") && msg.contains("subtitle"),
        "should name the table and the missing column: {msg}"
    );
    assert!(
        msg.contains("migrate") || msg.contains("delete the dev database"),
        "should carry a remediation: {msg}"
    );

    // The standalone probe reports the same thing.
    let err = repo.check_schema().await.unwrap_err();
    assert!(err.to_string().contains("subtitle"));
}

mod first_model {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Alpha {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
    }
}

mod second_model {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Beta {
        #[key]
        #[auto]
        pub id: Uuid,
        #[unique]
        #[rush(required)]
        pub slug: String,
        #[rush(required)]
        pub name: String,
    }
}

#[tokio::test]
async fn sync_schema_creates_a_table_the_push_never_reached() {
    use first_model::Alpha;
    use second_model::Beta;

    let db = TempDb::new("second-resource");

    // Boot 1: only Alpha exists, its table is created (with data).
    {
        let repo = Repo::builder()
            .register::<Alpha>()
            .connect(&db.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        repo.create::<Alpha>(&params(&[("name", "kept")]))
            .await
            .unwrap();
    }

    // Boot 2: the app gained Beta — the single most common tutorial action.
    // Toasty's push stops at "alphas already exists", so `betas` would never be
    // created by the push alone; sync_schema now creates it individually and
    // boot succeeds without `rm` -ing the dev database or writing a migration.
    let repo = Repo::builder()
        .register::<Alpha>()
        .register::<Beta>()
        .connect(&db.url())
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();

    // Both models work, and the existing data survived.
    repo.create::<Beta>(&params(&[("slug", "one"), ("name", "second")]))
        .await
        .unwrap();
    assert_eq!(repo.count::<Alpha>().await.unwrap(), 1);

    // The individually-created table carries its `#[unique]` index too — the
    // duplicate is rejected (surfaced as the field-keyed "has already been taken"
    // validation error, since Beta has exactly one single-column identity).
    let err = repo
        .create::<Beta>(&params(&[("slug", "one"), ("name", "again")]))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, onrush_orm::Error::Validation(e) if e.get("slug").is_some()),
        "{err}"
    );

    // And the next boot stays idempotent.
    repo.sync_schema().await.unwrap();
}

/// The same logical model in two versions: v2 gained `#[unique]` on an existing
/// column — the drift class that used to slip through every check silently
/// (duplicates kept inserting with no error anywhere).
mod loose {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Track {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub code: String,
    }
}

mod strict {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct Track {
        #[key]
        #[auto]
        pub id: Uuid,
        #[unique]
        #[rush(required)]
        pub code: String,
    }
}

#[tokio::test]
async fn sync_schema_names_a_missing_unique_index_at_boot() {
    let db = TempDb::new("index-drift");

    // Boot 1: no `#[unique]` — the table is created without the index.
    {
        let repo = Repo::builder()
            .register::<loose::Track>()
            .connect(&db.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
    }

    // Boot 2: the model gained `#[unique] code`. Previously this booted silently
    // and duplicates inserted; now boot fails naming the index, the columns, and
    // the migration fix.
    let repo = Repo::builder()
        .register::<strict::Track>()
        .connect(&db.url())
        .await
        .unwrap();
    let err = repo.sync_schema().await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(
        msg.contains("tracks") && msg.contains("index_tracks_by_code") && msg.contains("`code`"),
        "should name the table, the index, and its columns: {msg}"
    );
    assert!(
        msg.contains("rush db diff") && msg.contains("rush db migrate"),
        "should carry the migration remediation: {msg}"
    );

    // The standalone probe reports the same drift.
    let err = repo.check_schema().await.unwrap_err();
    assert!(err.to_string().contains("index_tracks_by_code"), "{err}");
}

#[tokio::test]
async fn check_schema_standalone_points_at_sync_schema() {
    // Connected but never synced: the standalone probe says exactly what to do.
    let repo = Repo::builder()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let err = repo.check_schema().await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("items") && msg.contains("sync_schema"),
        "should name the table and the fix: {msg}"
    );

    // After syncing, both the sync-integrated and the standalone check pass.
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.unwrap();
}

#[tokio::test]
async fn sync_schema_stays_idempotent_on_a_healthy_database() {
    let db = TempDb::new("idempotent");
    {
        let repo = Repo::builder()
            .register::<Item>()
            .connect(&db.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
    }
    // Second boot against the same healthy file: "already exists" is still fine.
    let repo = Repo::builder()
        .register::<Item>()
        .connect(&db.url())
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.create::<Item>(&params(&[("name", "persisted")]))
        .await
        .unwrap();
}
