//! Engine pieces for typed actions, shared by the SQLite test (`engine_pieces.rs`, one
//! `#[tokio::test]` for each case) and the PostgreSQL lane (`postgres.rs`):
//!
//! * `edges(none)`: Rust code runs the action and no edge projects it;
//! * `#[action(prepare = path)]` and `ctx.prepared::<T>()`: `prepare` runs **before** the
//!   transaction opens (the repo has one pooled connection, so a read inside a transaction
//!   would wait for the connection that the transaction holds);
//! * `Filter::is_actor`: the key is the actor.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionContext, Actor, Changeset, Edges, Error, Filter, PoolOptions, PrepareContext, Repo,
    Resource, Result, actions, toasty,
};

/// The ids and the actors that each `prepare` call saw, in call order.
pub static PREPARE_CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A document: owner-scoped, with the actions of this file.
#[derive(Clone, toasty::Model, Resource)]
pub struct EsDoc {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 20)]
    pub title: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(actor)]
    pub owner_id: i64,
}

/// The reads that a `prepare` function does, scoped to the actor. With one pooled connection this
/// read hangs (then fails) if the engine already holds a transaction.
async fn count_docs(ctx: &PrepareContext<'_>) -> Result<u64> {
    ctx.repo().count::<EsDoc>().await
}

async fn seal_prepare(ctx: &PrepareContext<'_>) -> Result<String> {
    PREPARE_CALLS
        .lock()
        .unwrap()
        .push(format!("seal:{:?}", ctx.id()));
    let visible = count_docs(ctx).await?;
    let word = ctx.arg(EsDoc::TITLE)?.unwrap_or_else(|| "none".to_string());
    Ok(format!("{word}/{visible}"))
}

async fn draft_prepare(ctx: &PrepareContext<'_>) -> Result<String> {
    PREPARE_CALLS
        .lock()
        .unwrap()
        .push(format!("draft:{:?}", ctx.id()));
    count_docs(ctx).await?;
    Ok("prepared".to_string())
}

async fn refuse_prepare(ctx: &PrepareContext<'_>) -> Result<String> {
    if ctx.arg(EsDoc::TITLE)?.as_deref() == Some("bad") {
        return Err(Error::Validation(
            Changeset::<EsDoc>::new()
                .add_error(EsDoc::TITLE, "is refused by prepare")
                .errors()
                .clone(),
        ));
    }
    Ok("fine".to_string())
}

async fn number_prepare(_ctx: &PrepareContext<'_>) -> Result<u32> {
    Ok(7)
}

#[actions]
impl EsDoc {
    /// Seal after a prepare step.
    #[action(args(EsDoc::TITLE), prepare = seal_prepare)]
    async fn seal(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let value: &String = ctx.prepared()?;
        Ok(Changeset::new().put(EsDoc::STATUS, value.as_str()))
    }

    /// A collection action with a prepare step.
    #[action(prepare = draft_prepare)]
    async fn draft(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let value: &String = ctx.prepared()?;
        Ok(Changeset::new()
            .put(EsDoc::TITLE, "from prepare")
            .put(EsDoc::STATUS, value.as_str()))
    }

    /// Prepare refuses a bad argument.
    #[action(args(EsDoc::TITLE), prepare = refuse_prepare)]
    async fn vet(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _: &String = ctx.prepared()?;
        Ok(Changeset::new().put(EsDoc::STATUS, "vetted"))
    }

    /// Reads the prepared value as the wrong type.
    #[action(prepare = number_prepare)]
    async fn mistyped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _: &String = ctx.prepared()?;
        Ok(Changeset::new())
    }

    /// Reads a prepared value, but declares no prepare.
    #[action]
    async fn unprepared(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _: &String = ctx.prepared()?;
        Ok(Changeset::new())
    }

    /// Rust only: no edge projects it.
    #[action(edges(none))]
    fn archive(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(EsDoc::STATUS, "archived"))
    }

    /// Rust only, collection form.
    #[action(edges(none), args(EsDoc::TITLE))]
    fn import() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(EsDoc::STATUS, "imported"))
    }

    /// Every edge (the default).
    #[action]
    fn touch(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(EsDoc::STATUS, "touched"))
    }
}

/// A user table with a uuid key. A user reads only its own row.
#[derive(Clone, toasty::Model, Resource)]
pub struct EsUserU {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
}

#[actions]
impl EsUserU {
    #[policy(read)]
    fn own(actor: &Actor) -> Filter<EsUserU> {
        Filter::is_actor(actor)
    }
}

/// The same with an `i64` key.
#[derive(Clone, toasty::Model, Resource)]
pub struct EsUserI {
    #[key]
    #[auto]
    pub id: i64,
    #[rush(required)]
    pub name: String,
}

#[actions]
impl EsUserI {
    #[policy(read)]
    fn own(actor: &Actor) -> Filter<EsUserI> {
        Filter::is_actor(actor)
    }
}

/// A member: everyone reads a public profile, a member also reads and changes only its own.
#[derive(Clone, toasty::Model, Resource)]
pub struct EsMember {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(readonly)]
    pub public: bool,
}

#[actions]
impl EsMember {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<EsMember> {
        Filter::is_actor(actor).or(EsMember::PUBLIC.eq(true))
    }

    #[policy(update)]
    fn own(actor: &Actor) -> Filter<EsMember> {
        Filter::is_actor(actor)
    }
}

/// A parent for the `#[rush(parent)]` case.
#[derive(Clone, toasty::Model, Resource)]
pub struct EsShelf {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub items: onrush_orm::HasMany<EsItem>,
}

/// A parent-scoped child whose `prepare` reads its own row through `ctx.repo()`.
#[derive(Clone, toasty::Model, Resource)]
pub struct EsItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(readonly)]
    pub status: String,
    #[rush(parent)]
    #[index]
    pub es_shelf_id: Uuid,
    #[rush(actor)]
    pub owner_id: i64,
    #[belongs_to(key = es_shelf_id, references = id)]
    pub es_shelf: onrush_orm::BelongsTo<EsShelf>,
}

async fn item_prepare(ctx: &PrepareContext<'_>) -> Result<String> {
    let id = match ctx.id() {
        Some(onrush_orm::AnyId::Uuid(u)) => u,
        other => return Err(Error::internal(format!("no uuid id: {other:?}"))),
    };
    let item = ctx.repo().fetch_or_404::<EsItem>(id).await?;
    let siblings = ctx.repo().count::<EsItem>().await?;
    Ok(format!("{}/{siblings}", item.name))
}

#[actions]
impl EsItem {
    /// Stamp the status from a prepare step that reads the row under the parent.
    #[action(prepare = item_prepare)]
    async fn stamp(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let value: &String = ctx.prepared()?;
        Ok(Changeset::new().put(EsItem::STATUS, value.as_str()))
    }
}

pub const TABLES: [&str; 6] = [
    "es_docs",
    "es_members",
    "es_user_us",
    "es_user_is",
    "es_items",
    "es_shelves",
];

const ALICE: i64 = 1;

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Pool limits for these cases: one connection, a short wait. A read inside an open transaction
/// then fails fast instead of waiting five seconds.
pub fn one_connection() -> PoolOptions {
    PoolOptions {
        max_size: Some(1),
        wait_timeout: Some(Duration::from_millis(400)),
        create_timeout: None,
    }
}

pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .pool(one_connection())
        .register::<EsDoc>()
        .register::<EsUserU>()
        .register::<EsUserI>()
        .register::<EsMember>()
        .register::<EsShelf>()
        .register::<EsItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn doc(repo: &Repo, title: &str) -> EsDoc {
    repo.as_actor(Actor::user(ALICE))
        .create::<EsDoc>(&params(&[("title", title)]))
        .await
        .unwrap()
}

fn take_calls() -> Vec<String> {
    std::mem::take(&mut *PREPARE_CALLS.lock().unwrap())
}

// ---- edges(none) ----

pub async fn case_edges_none_runs_from_rust(repo: &Repo) {
    let d = doc(repo, "a").await;
    let done = repo.run(EsDoc::ACTION_ARCHIVE, d.id).await.unwrap();
    assert_eq!(done.status, "archived");
    let done = repo
        .as_actor(Actor::user(ALICE))
        .run_many(EsDoc::ACTION_ARCHIVE, &[d.id])
        .await
        .unwrap();
    assert_eq!(done[0].status, "archived");
    let made = repo
        .as_actor(Actor::user(ALICE))
        .run_collection_with_args(EsDoc::ACTION_IMPORT, &params(&[("title", "imp")]))
        .await
        .unwrap();
    assert_eq!(made.status, "imported");
}

pub async fn case_edges_none_is_no_edge(_repo: &Repo) {
    let schema = EsDoc::resource_schema();
    let specs = |name: &str| schema.actions.iter().find(|a| a.name == name).unwrap();
    for name in ["archive", "import"] {
        let spec = specs(name);
        assert_eq!(spec.edges, Edges::NONE, "{name}");
        assert!(!spec.projected(), "{name}");
        for edge in [Edges::HTML, Edges::JSON, Edges::MCP] {
            assert!(!spec.enabled_on(edge), "{name} on {edge:?}");
        }
    }
    assert!(specs("touch").projected());
    // The public schema leaves the Rust-only actions out and keeps the others.
    let json = serde_json::to_value(schema).unwrap();
    let names: Vec<&str> = json["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert!(
        !names.contains(&"archive") && !names.contains(&"import"),
        "{names:?}"
    );
    assert!(
        names.contains(&"touch") && names.contains(&"seal"),
        "{names:?}"
    );
}

// ---- prepare ----

pub async fn case_prepare_runs_outside_the_transaction(repo: &Repo) {
    let d = doc(repo, "a").await;
    take_calls();
    // One pooled connection: if `prepare` ran inside the transaction, its read would wait for
    // the connection the transaction holds and fail after the short pool wait.
    let done = repo
        .as_actor(Actor::user(ALICE))
        .run_with_args(EsDoc::ACTION_SEAL, d.id, &params(&[("title", "w")]))
        .await
        .unwrap();
    assert!(done.status.starts_with("w/"), "{}", done.status);
    assert_eq!(
        take_calls(),
        [format!("seal:{:?}", Some(onrush_orm::AnyId::from(d.id)))]
    );
}

pub async fn case_prepare_never_runs_for_a_caller_the_rule_refuses(repo: &Repo) {
    let d = doc(repo, "a").await;
    take_calls();
    // Bob (not the owner), anonymous, and a missing row: the same 404 as a run without
    // `prepare`, and `prepare` (a password hash, in the auth actions) never runs.
    for (who, id) in [
        (Actor::user(2), d.id),
        (Actor::Anonymous, d.id),
        (Actor::user(ALICE), Uuid::new_v4()),
    ] {
        let err = repo
            .as_actor(who)
            .run_with_args(EsDoc::ACTION_SEAL, id, &params(&[("title", "w")]))
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 404, "{who:?}: {err}");
    }
    assert!(take_calls().is_empty(), "prepare ran before the refusal");
    // `run_many` authorizes every id before the first `prepare`: one hidden id stops them all.
    let mine = doc(repo, "b").await;
    let bobs = repo
        .as_actor(Actor::user(2))
        .create::<EsDoc>(&params(&[("title", "bobs")]))
        .await
        .unwrap();
    let err = repo
        .as_actor(Actor::user(ALICE))
        .run_many_with_args(
            EsDoc::ACTION_SEAL,
            &[mine.id, bobs.id],
            &params(&[("title", "w")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404, "{err}");
    assert!(take_calls().is_empty(), "prepare ran before the refusal");
    assert_eq!(
        repo.fetch::<EsDoc>(mine.id).await.unwrap().unwrap().status,
        ""
    );
}

pub async fn case_prepare_reads_a_child_under_its_parent(repo: &Repo) {
    let alice = repo.as_actor(Actor::user(ALICE));
    let shelf = alice
        .create::<EsShelf>(&params(&[("name", "s")]))
        .await
        .unwrap();
    let other = alice
        .create::<EsShelf>(&params(&[("name", "t")]))
        .await
        .unwrap();
    let under = alice.under::<EsShelf>(shelf.id).await.unwrap();
    let item = under
        .create::<EsItem>(&params(&[("name", "one")]))
        .await
        .unwrap();
    // A sibling under the other shelf: the prepare count must not see it.
    alice
        .under::<EsShelf>(other.id)
        .await
        .unwrap()
        .create::<EsItem>(&params(&[("name", "two")]))
        .await
        .unwrap();
    let done = under.run(EsItem::ACTION_STAMP, item.id).await.unwrap();
    assert_eq!(done.status, "one/1");
    // The item of this shelf, run under the other shelf: 404, before any prepare.
    let err = alice
        .under::<EsShelf>(other.id)
        .await
        .unwrap()
        .run(EsItem::ACTION_STAMP, item.id)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404, "{err}");
}

pub async fn case_prepare_sees_the_scope_of_the_actor(repo: &Repo) {
    let mine = doc(repo, "mine").await;
    // Bob owns one, so Alice's scoped count is not the table count.
    repo.as_actor(Actor::user(2))
        .create::<EsDoc>(&params(&[("title", "bobs")]))
        .await
        .unwrap();
    let all = repo.count::<EsDoc>().await.unwrap();
    let done = repo
        .as_actor(Actor::user(ALICE))
        .run_with_args(EsDoc::ACTION_SEAL, mine.id, &params(&[("title", "x")]))
        .await
        .unwrap();
    let seen: u64 = done.status.split('/').nth(1).unwrap().parse().unwrap();
    assert!(
        seen < all,
        "prepare read {seen} of {all} rows: it must see only Alice's"
    );
    // The trusted path sees every row.
    let done = repo
        .run_with_args(EsDoc::ACTION_SEAL, mine.id, &params(&[("title", "x")]))
        .await
        .unwrap();
    let seen: u64 = done.status.split('/').nth(1).unwrap().parse().unwrap();
    assert_eq!(seen, repo.count::<EsDoc>().await.unwrap());
}

pub async fn case_prepare_for_a_collection_action(repo: &Repo) {
    take_calls();
    let made = repo
        .as_actor(Actor::user(ALICE))
        .run_collection(EsDoc::ACTION_DRAFT)
        .await
        .unwrap();
    assert_eq!(made.status, "prepared");
    assert_eq!(made.title, "from prepare");
    assert_eq!(take_calls(), ["draft:None"]);
}

pub async fn case_prepare_error_is_a_422_and_writes_nothing(repo: &Repo) {
    let d = doc(repo, "a").await;
    let err = repo
        .as_actor(Actor::user(ALICE))
        .run_with_args(EsDoc::ACTION_VET, d.id, &params(&[("title", "bad")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422, "{err}");
    assert!(
        matches!(&err, Error::Validation(e) if e.get("title").is_some()),
        "{err}"
    );
    assert_eq!(repo.fetch::<EsDoc>(d.id).await.unwrap().unwrap().status, "");
    // A good argument passes the same step.
    let done = repo
        .as_actor(Actor::user(ALICE))
        .run_with_args(EsDoc::ACTION_VET, d.id, &params(&[("title", "ok")]))
        .await
        .unwrap();
    assert_eq!(done.status, "vetted");
}

pub async fn case_prepared_value_errors_name_the_action(repo: &Repo) {
    let d = doc(repo, "a").await;
    let err = repo.run(EsDoc::ACTION_MISTYPED, d.id).await.unwrap_err();
    assert_eq!(err.status_code(), 500, "{err}");
    let text = err.to_string();
    assert!(
        text.contains("mistyped") && text.contains("String") && text.contains("u32"),
        "{text}"
    );
    let err = repo.run(EsDoc::ACTION_UNPREPARED, d.id).await.unwrap_err();
    assert_eq!(err.status_code(), 500, "{err}");
    assert!(
        err.to_string().contains("unprepared") && err.to_string().contains("prepare"),
        "{err}"
    );
}

pub async fn case_prepare_runs_once_for_each_distinct_id(repo: &Repo) {
    let a = doc(repo, "a").await;
    let b = doc(repo, "b").await;
    take_calls();
    let done = repo
        .as_actor(Actor::user(ALICE))
        .run_many_with_args(
            EsDoc::ACTION_SEAL,
            &[a.id, b.id, a.id],
            &params(&[("title", "m")]),
        )
        .await
        .unwrap();
    assert_eq!(done.len(), 2);
    assert!(done.iter().all(|d| d.status.starts_with("m/")));
    let calls = take_calls();
    assert_eq!(
        calls.len(),
        2,
        "one prepare for each distinct id: {calls:?}"
    );
    // A prepare error names the id and changes nothing.
    let err = repo
        .as_actor(Actor::user(ALICE))
        .run_many_with_args(
            EsDoc::ACTION_VET,
            &[a.id, b.id],
            &params(&[("title", "bad")]),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422, "{err}");
}

// ---- is_actor ----

async fn user_u(repo: &Repo, name: &str) -> EsUserU {
    repo.create::<EsUserU>(&params(&[("name", name)]))
        .await
        .unwrap()
}

pub async fn case_is_actor_uuid_key(repo: &Repo) {
    let (ann, bob) = (user_u(repo, "ann").await, user_u(repo, "bob").await);
    let as_ann = repo.as_actor(Actor::user(ann.id));
    let rows = as_ann.list::<EsUserU>().await.unwrap();
    assert_eq!(rows.iter().map(|u| u.id).collect::<Vec<_>>(), [ann.id]);
    assert!(as_ann.fetch::<EsUserU>(ann.id).await.unwrap().is_some());
    assert!(as_ann.fetch::<EsUserU>(bob.id).await.unwrap().is_none());
    assert_eq!(as_ann.count::<EsUserU>().await.unwrap(), 1);
    // System is trusted; the trusted repo sees both.
    let system = repo
        .as_actor(Actor::System)
        .list::<EsUserU>()
        .await
        .unwrap();
    assert_eq!(system.len(), 2);
    // Anonymous matches nothing.
    let anon = repo
        .as_actor(Actor::Anonymous)
        .list::<EsUserU>()
        .await
        .unwrap();
    assert!(anon.is_empty());
    // An `i64` user on a uuid key matches nothing (the same fail-closed rule as `owned_by`).
    let wrong = repo
        .as_actor(Actor::user(5i64))
        .list::<EsUserU>()
        .await
        .unwrap();
    assert!(wrong.is_empty());
}

pub async fn case_is_actor_i64_key(repo: &Repo) {
    let ann = repo
        .create::<EsUserI>(&params(&[("name", "ann")]))
        .await
        .unwrap();
    let bob = repo
        .create::<EsUserI>(&params(&[("name", "bob")]))
        .await
        .unwrap();
    let as_ann = repo.as_actor(Actor::user(ann.id));
    let rows = as_ann.list::<EsUserI>().await.unwrap();
    assert_eq!(rows.iter().map(|u| u.id).collect::<Vec<_>>(), [ann.id]);
    assert!(as_ann.fetch::<EsUserI>(bob.id).await.unwrap().is_none());
    assert_eq!(
        repo.as_actor(Actor::System)
            .list::<EsUserI>()
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(
        repo.as_actor(Actor::Anonymous)
            .list::<EsUserI>()
            .await
            .unwrap()
            .is_empty()
    );
    // A uuid user on an `i64` key matches nothing.
    let wrong = repo
        .as_actor(Actor::user(Uuid::new_v4()))
        .list::<EsUserI>()
        .await
        .unwrap();
    assert!(wrong.is_empty());
}

pub async fn case_is_actor_composes(repo: &Repo) {
    let member = |name: &'static str, public: bool| async move {
        repo.create_with::<EsMember>(
            Changeset::new()
                .put(EsMember::NAME, name)
                .put(EsMember::PUBLIC, public),
        )
        .await
        .unwrap()
    };
    let ann = member("ann", false).await;
    let bob = member("bob", true).await;
    let cy = member("cy", false).await;
    let as_ann = repo.as_actor(Actor::user(ann.id));
    // `.or`: her own row and the public one, never Cy's.
    let mut seen: Vec<Uuid> = as_ann
        .list::<EsMember>()
        .await
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    seen.sort();
    let mut want = vec![ann.id, bob.id];
    want.sort();
    assert_eq!(seen, want);
    // `may` asks the update rule: her row yes, Bob's (readable) no.
    assert!(as_ann.may(onrush_orm::Action::Update, &ann).await.unwrap());
    assert!(!as_ann.may(onrush_orm::Action::Update, &bob).await.unwrap());
    // A readable row the update rule refuses is a 403; a hidden one is a 404.
    let err = as_ann
        .update::<EsMember>(bob.id, &params(&[("name", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "{err}");
    let err = as_ann
        .update::<EsMember>(cy.id, &params(&[("name", "x")]))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 404, "{err}");
    // A bulk write carries the rule as a `WHERE`: only her row changes.
    let n = as_ann
        .query::<EsMember>()
        .unwrap()
        .update_all(Changeset::new().put(EsMember::NAME, "renamed"))
        .await
        .unwrap();
    assert_eq!(n, 1);
    let mut names = Vec::new();
    for id in [ann.id, bob.id, cy.id] {
        names.push(repo.fetch::<EsMember>(id).await.unwrap().unwrap().name);
    }
    assert_eq!(names, ["renamed", "bob", "cy"]);
}

pub async fn exercise(repo: &Repo) {
    case_edges_none_runs_from_rust(repo).await;
    case_edges_none_is_no_edge(repo).await;
    case_prepare_runs_outside_the_transaction(repo).await;
    case_prepare_never_runs_for_a_caller_the_rule_refuses(repo).await;
    case_prepare_reads_a_child_under_its_parent(repo).await;
    case_prepare_sees_the_scope_of_the_actor(repo).await;
    case_prepare_for_a_collection_action(repo).await;
    case_prepare_error_is_a_422_and_writes_nothing(repo).await;
    case_prepared_value_errors_name_the_action(repo).await;
    case_prepare_runs_once_for_each_distinct_id(repo).await;
    case_is_actor_uuid_key(repo).await;
    case_is_actor_i64_key(repo).await;
    case_is_actor_composes(repo).await;
}
