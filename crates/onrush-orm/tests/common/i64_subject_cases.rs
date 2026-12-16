//! U1b: tests whose subject is an integer (`i64`) record key, which U1b therefore does
//! not convert to uuid. They run their bodies on SQLite (`i64_subject.rs`) and on
//! PostgreSQL (`postgres.rs`, `postgres_i64_subject`).
//!
//! Every case takes the database URL and whether to reset its tables first (PostgreSQL
//! databases outlive a run; SQLite `:memory:` ones do not).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Changes, FieldRef, FieldSpec, FieldType, FromValue, Repo, Resource, ResourceSchema, migrations,
    toasty,
};

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Drop `tables` on the repo's database when `reset`, before `sync_schema` creates them.
async fn reset_tables(repo: &Repo, tables: &[&str]) {
    let mut conn = repo.db().connection().await.expect("acquires a connection");
    for t in tables {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {t} CASCADE"))
            .exec(&mut conn)
            .await;
    }
}

// --- relation predicates into a hand-written child; the aggregate sums the i64 key ------

// A derive parent whose has_many child has a **hand-written** `impl Resource`: the
// predicate needs the child's own filter bridge, which only `#[derive(Resource)]`
// generates.
#[derive(Clone, toasty::Model, Resource)]
pub struct Board {
    #[key]
    #[auto]
    id: i64,
    #[rush(required)]
    name: String,
    #[has_many]
    notes: toasty::Deferred<Vec<Note>>,
}

#[derive(Clone, Debug, toasty::Model)]
pub struct Note {
    #[key]
    #[auto]
    id: i64,
    text: String,
    #[index]
    board_id: i64,
    #[belongs_to(key = board_id, references = id)]
    board: toasty::Deferred<Board>,
}

impl Resource for Note {
    type Id = i64;

    fn permitted() -> &'static [&'static str] {
        &["text", "board_id"]
    }

    fn resource_schema() -> &'static ResourceSchema {
        // No typed field access, so no filter bridge and nothing queryable.
        const SCHEMA: &ResourceSchema = &ResourceSchema::new("Note").with_fields(&[
            FieldSpec::new("text", FieldType::Text, &[]),
            FieldSpec::new("board_id", FieldType::Integer, &[]),
        ]);
        SCHEMA
    }

    async fn rush_create(
        exec: &mut dyn toasty::Executor,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        Note::create()
            .text(onrush_orm::from_changes::<String>(changes, "text")?)
            .board_id(onrush_orm::from_changes::<i64>(changes, "board_id")?)
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_get(
        exec: &mut dyn toasty::Executor,
        id: i64,
    ) -> onrush_orm::Result<Option<Self>> {
        Note::filter_by_id(id)
            .first()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_list(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<Vec<Self>> {
        Note::all()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_update(
        exec: &mut dyn toasty::Executor,
        id: i64,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        let mut update = Note::filter_by_id(id).update();
        if let Some(v) = changes.get("text") {
            update = update.text(String::from_value(v)?);
        }
        if let Some(v) = changes.get("board_id") {
            update = update.board_id(i64::from_value(v)?);
        }
        update
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)?;
        Self::rush_get(exec, id)
            .await?
            .ok_or_else(|| onrush_orm::Error::not_found("Note not found"))
    }

    async fn rush_delete(exec: &mut dyn toasty::Executor, id: i64) -> onrush_orm::Result<bool> {
        let existed = Self::rush_get(exec, id).await?.is_some();
        if existed {
            Note::filter_by_id(id)
                .delete()
                .exec(exec)
                .await
                .map_err(onrush_orm::map_toasty_err)?;
        }
        Ok(existed)
    }

    async fn rush_count(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<u64> {
        Note::all()
            .count()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_find_unique(
        _exec: &mut dyn toasty::Executor,
        field: &str,
        _value: &str,
    ) -> onrush_orm::Result<Option<Self>> {
        Err(onrush_orm::Error::internal(format!(
            "no unique-field lookup for `{field}` on `Note`"
        )))
    }
}

pub async fn predicates_into_a_child_without_a_filter_bridge_are_a_named_error(
    url: &str,
    reset: bool,
) {
    let repo = Repo::builder()
        .register::<Board>()
        .register::<Note>()
        .connect(url)
        .await
        .unwrap();
    if reset {
        reset_tables(&repo, &["notes", "boards"]).await;
    }
    repo.sync_schema().await.unwrap();
    let board = repo
        .create::<Board>(&params(&[("name", "todo")]))
        .await
        .unwrap();

    // The child filter must be hand-built (a hand-written impl has no derived
    // consts); the child's default bridge then refuses with the actionable message —
    // never a silent non-filter.
    let text: FieldRef<Note, String> = FieldRef::new("text");
    let err = repo
        .query::<Board>()
        .filter(Board::NOTES.any(text.eq("x")))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(
        msg.contains("Note") && msg.contains("derive(Resource)"),
        "{msg}"
    );

    // The *aggregate* path is the documented asymmetry: it resolves the FK linkage
    // from Toasty's runtime schema (which every registered model has), so the same
    // predicate works under sum/avg/min/max/group_count even with such a child.
    let board_id = board.id.to_string();
    repo.create::<Note>(&params(&[("text", "x"), ("board_id", board_id.as_str())]))
        .await
        .unwrap();
    let n = repo
        .query::<Board>()
        .filter(Board::NOTES.any(text.eq("x")))
        .sum(Board::ID)
        .await
        .unwrap();
    assert_eq!(n, Some(board.id));
}

// --- the uuid twin of the above, so SQLite keeps this coverage (U1c) ------------------

// A derive parent whose has_many child has a **hand-written** `impl Resource`: the
// predicate needs the child's own filter bridge, which only `#[derive(Resource)]`
// generates.
#[derive(Clone, toasty::Model, Resource)]
#[table = "u_boards"]
pub struct UBoard {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(required)]
    rank: i64,
    #[has_many]
    notes: toasty::Deferred<Vec<UNote>>,
}

#[derive(Clone, Debug, toasty::Model)]
#[table = "u_notes"]
pub struct UNote {
    #[key]
    #[auto]
    id: Uuid,
    text: String,
    #[index]
    board_id: Uuid,
    #[belongs_to(key = board_id, references = id)]
    u_board: toasty::Deferred<UBoard>,
}

impl Resource for UNote {
    type Id = Uuid;

    fn permitted() -> &'static [&'static str] {
        &["text", "board_id"]
    }

    fn resource_schema() -> &'static ResourceSchema {
        // No typed field access, so no filter bridge and nothing queryable.
        const SCHEMA: &ResourceSchema = &ResourceSchema::new("UNote").with_fields(&[
            FieldSpec::new("text", FieldType::Text, &[]),
            FieldSpec::new("board_id", FieldType::Uuid, &[]),
        ]);
        SCHEMA
    }

    async fn rush_create(
        exec: &mut dyn toasty::Executor,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        UNote::create()
            .text(onrush_orm::from_changes::<String>(changes, "text")?)
            .board_id(onrush_orm::from_changes::<Uuid>(changes, "board_id")?)
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_get(
        exec: &mut dyn toasty::Executor,
        id: Uuid,
    ) -> onrush_orm::Result<Option<Self>> {
        UNote::filter_by_id(id)
            .first()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_list(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<Vec<Self>> {
        UNote::all()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_update(
        exec: &mut dyn toasty::Executor,
        id: Uuid,
        changes: &Changes,
    ) -> onrush_orm::Result<Self> {
        let mut update = UNote::filter_by_id(id).update();
        if let Some(v) = changes.get("text") {
            update = update.text(String::from_value(v)?);
        }
        if let Some(v) = changes.get("board_id") {
            update = update.board_id(Uuid::from_value(v)?);
        }
        update
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)?;
        Self::rush_get(exec, id)
            .await?
            .ok_or_else(|| onrush_orm::Error::not_found("UNote not found"))
    }

    async fn rush_delete(exec: &mut dyn toasty::Executor, id: Uuid) -> onrush_orm::Result<bool> {
        let existed = Self::rush_get(exec, id).await?.is_some();
        if existed {
            UNote::filter_by_id(id)
                .delete()
                .exec(exec)
                .await
                .map_err(onrush_orm::map_toasty_err)?;
        }
        Ok(existed)
    }

    async fn rush_count(exec: &mut dyn toasty::Executor) -> onrush_orm::Result<u64> {
        UNote::all()
            .count()
            .exec(exec)
            .await
            .map_err(onrush_orm::map_toasty_err)
    }

    async fn rush_find_unique(
        _exec: &mut dyn toasty::Executor,
        field: &str,
        _value: &str,
    ) -> onrush_orm::Result<Option<Self>> {
        Err(onrush_orm::Error::internal(format!(
            "no unique-field lookup for `{field}` on `UNote`"
        )))
    }
}

pub async fn predicates_into_a_child_without_a_filter_bridge_are_a_named_error_uuid(
    url: &str,
    reset: bool,
) {
    let repo = Repo::builder()
        .register::<UBoard>()
        .register::<UNote>()
        .connect(url)
        .await
        .unwrap();
    if reset {
        reset_tables(&repo, &["u_notes", "u_boards"]).await;
    }
    repo.sync_schema().await.unwrap();
    let board = repo
        .create::<UBoard>(&params(&[("name", "todo"), ("rank", "7")]))
        .await
        .unwrap();

    // The child filter must be hand-built (a hand-written impl has no derived
    // consts); the child's default bridge then refuses with the actionable message —
    // never a silent non-filter.
    let text: FieldRef<UNote, String> = FieldRef::new("text");
    let err = repo
        .query::<UBoard>()
        .filter(UBoard::NOTES.any(text.eq("x")))
        .all()
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    assert!(
        msg.contains("UNote") && msg.contains("derive(Resource)"),
        "{msg}"
    );

    // The *aggregate* path is the documented asymmetry: it resolves the FK linkage
    // from Toasty's runtime schema (which every registered model has), so the same
    // predicate works under sum/avg/min/max/group_count even with such a child.
    let board_id = board.id.to_string();
    repo.create::<UNote>(&params(&[("text", "x"), ("board_id", board_id.as_str())]))
        .await
        .unwrap();
    let n = repo
        .query::<UBoard>()
        .filter(UBoard::NOTES.any(text.eq("x")))
        .sum(UBoard::RANK)
        .await
        .unwrap();
    assert_eq!(n, Some(7));
}

// --- `diff` plans CREATE TABLE for an auto-increment i64 key -----------------------------

/// An existing table (so the differ has something to leave alone).
#[derive(Clone, toasty::Model, Resource)]
#[table = "gadgets"]
pub struct DiffGadget {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
}

/// A second model that exists only in code — its table is never synced, so the
/// differ must plan a CREATE TABLE (with the `#[unique]` index).
#[derive(Clone, toasty::Model, Resource)]
pub struct MigWidget {
    #[key]
    #[auto]
    pub id: i64,
    #[unique]
    #[rush(required)]
    pub slug: String,
    #[rush(required)]
    pub name: String,
}

/// The uuid twin of [`MigWidget`], so the differ's `CREATE TABLE` is covered for both key
/// types on SQLite.
#[derive(Clone, toasty::Model, Resource)]
pub struct MigWidgetUuid {
    #[key]
    #[auto]
    pub id: Uuid,
    #[unique]
    #[rush(required)]
    pub slug: String,
    #[rush(required)]
    pub name: String,
}

/// `key_ddl` is how the backend renders the key column in `CREATE TABLE`.
pub async fn diff_plans_create_table_for_missing_table(url: &str, reset: bool, key_ddl: &str) {
    diff_plans_create_table_for(url, reset, "mig_widgets", key_ddl, |r| {
        r.register::<MigWidget>()
    })
    .await
}

/// The same assertions over a uuid key.
pub async fn diff_plans_create_table_for_missing_table_uuid(url: &str, reset: bool, key_ddl: &str) {
    diff_plans_create_table_for(url, reset, "mig_widget_uuids", key_ddl, |r| {
        r.register::<MigWidgetUuid>()
    })
    .await
}

async fn diff_plans_create_table_for(
    url: &str,
    reset: bool,
    table: &str,
    key_ddl: &str,
    register: impl FnOnce(onrush_orm::RepoBuilder) -> onrush_orm::RepoBuilder,
) {
    let boot = Repo::builder()
        .register::<DiffGadget>()
        .connect(url)
        .await
        .unwrap();
    if reset {
        reset_tables(&boot, &["gadgets", table]).await;
    }
    boot.sync_schema().await.unwrap();
    drop(boot);

    // gadgets exists (registered with its own shape → no column drift); mig_widgets
    // does not exist at all.
    let repo = register(Repo::builder().register::<DiffGadget>())
        .connect(url)
        .await
        .unwrap();
    let plan = migrations::diff(&repo).await.unwrap();
    assert_eq!(plan.tables.len(), 1, "only the missing table changes");
    assert_eq!(plan.tables[0].table, table);

    let sql = plan.to_sql();
    // The exact statements Toasty's push_schema would run: the table with its
    // auto-increment primary key, NOT NULL scalars, and the #[unique] index.
    assert!(sql.contains(&format!("CREATE TABLE \"{table}\"")), "{sql}");
    assert!(sql.contains(key_ddl), "{sql}");
    assert!(sql.contains("\"slug\" TEXT NOT NULL"), "{sql}");
    assert!(
        sql.contains(&format!("CREATE UNIQUE INDEX \"index_{table}_by_slug\"")),
        "{sql}"
    );
}

// --- a raw-SQL aggregate over the i64 key, filtered on a uuid column ---------------------

/// Moved out of `uuid_cases.rs` (whose `UuidThing` is `Uuid`-keyed): summing a record key
/// is only meaningful for an integer key.
#[derive(Clone, toasty::Model, Resource)]
#[table = "i64_uuid_things"]
pub struct IntKeyUuidThing {
    #[key]
    #[auto]
    pub id: i64,
    #[rush(required)]
    pub name: String,
    #[unique]
    pub external_id: Uuid,
}

pub async fn sum_of_an_i64_key_filtered_on_a_uuid_column(url: &str, reset: bool) {
    let repo = Repo::builder()
        .register::<IntKeyUuidThing>()
        .connect(url)
        .await
        .unwrap();
    if reset {
        reset_tables(&repo, &["i64_uuid_things"]).await;
    }
    repo.sync_schema().await.unwrap();
    let a = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001);
    let b = Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0002);
    let one: IntKeyUuidThing = repo
        .create(&params(&[("name", "one"), ("external_id", &a.to_string())]))
        .await
        .unwrap();
    repo.create::<IntKeyUuidThing>(&params(&[("name", "two"), ("external_id", &b.to_string())]))
        .await
        .unwrap();
    assert_eq!(
        repo.query::<IntKeyUuidThing>()
            .filter(IntKeyUuidThing::EXTERNAL_ID.eq(a))
            .sum(IntKeyUuidThing::ID)
            .await
            .unwrap(),
        Some(one.id)
    );
}
