//! D8 re-land: an *eager* (non-`Deferred`) relation is loaded by every query, so an
//! actor-aware model reachable through one would bypass owner scoping. `ActorRepo` reads of
//! such a model are refused (fail closed); `System` and the plain `Repo` are unaffected.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Repo, Resource, toasty};

// --- direct eager has_many to an actor-aware child (verifier probe 1) ----------------
#[derive(Clone, toasty::Model, Resource)]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[unique]
    code: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    items: Vec<Item>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    bin: toasty::Deferred<Bin>,
}

// --- Deferred relations only: the supported shape ------------------------------------
#[derive(Clone, toasty::Model, Resource)]
struct Chest {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    parts: toasty::Deferred<Vec<Part>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Part {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    chest_id: Uuid,
    #[belongs_to(key = chest_id, references = id)]
    chest: toasty::Deferred<Chest>,
}

// --- nested: Deferred actor-aware -> plain -> eager actor-aware (verifier probe 2) ----
#[derive(Clone, toasty::Model, Resource)]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    trays: toasty::Deferred<Vec<Tray>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Tray {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[index]
    shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: toasty::Deferred<Shelf>,
    #[has_many]
    gems: Vec<Gem>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Gem {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    tray_id: Uuid,
    #[belongs_to(key = tray_id, references = id)]
    tray: toasty::Deferred<Tray>,
}

// --- transitive eager: actor-aware -> eager plain -> eager actor-aware ----------------
#[derive(Clone, toasty::Model, Resource)]
struct Cabinet {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    drawers: Vec<Drawer>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Drawer {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[index]
    cabinet_id: Uuid,
    #[belongs_to(key = cabinet_id, references = id)]
    cabinet: toasty::Deferred<Cabinet>,
    #[has_many]
    notes: Vec<Note>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    drawer_id: Uuid,
    #[belongs_to(key = drawer_id, references = id)]
    drawer: toasty::Deferred<Drawer>,
}

/// A row owned by `owner`, created through the plain `Repo`: `ActorRepo::create` refuses a
/// model with an eager relation to an actor-aware model, like the reads do.
async fn owned<R: Resource>(repo: &Repo, owner: i64, pairs: &[(&str, &str)]) -> R {
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| *k).collect();
    repo.create_with::<R>(
        // `R` is generic and the column names come from the caller, so there is no handle:
        // the untyped changeset is the tool here.
        onrush_orm::Changeset::<R>::from_raw(
            onrush_orm::RawChangeset::new()
                .cast(&params(pairs), &keys)
                .put("owner_id", owner),
        ),
    )
    .await
    .unwrap()
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Bin>()
        .register::<Item>()
        .register::<Chest>()
        .register::<Part>()
        .register::<Shelf>()
        .register::<Tray>()
        .register::<Gem>()
        .register::<Cabinet>()
        .register::<Drawer>()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

/// The refusal must be an internal (developer) error naming the field and the fix.
fn assert_refused<T>(res: onrush_orm::Result<T>, field: &str) {
    let err = match res {
        Ok(_) => panic!("expected the eager-relation refusal for `{field}`, got Ok"),
        Err(e) => e,
    };
    assert_eq!(err.status_code(), 500, "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("`{field}`")) && msg.contains("toasty::Deferred"),
        "message must name the field and the fix, got: {msg}"
    );
}

#[tokio::test]
async fn eager_has_many_to_actor_aware_child_is_refused_on_every_actor_read() {
    let repo = setup().await;
    let b: Bin = owned(&repo, 1, &[("name", "mine"), ("code", "b1")]).await;
    // Another user's item under this bin. Set by the server: an actor could not name the bin.
    repo.create_with::<Item>(
        Changeset::new()
            .put(Item::BODY, "user2-private")
            .put(Item::WRITER_ID, 2)
            .put(Item::BIN_ID, b.id),
    )
    .await
    .unwrap();
    let me = repo.as_actor(Actor::user(1));
    assert_refused(me.query::<Bin>().map(|_| ()), "items");
    assert_refused(me.list::<Bin>().await, "items");
    assert_refused(me.fetch::<Bin>(b.id).await, "items");
    assert_refused(me.fetch_or_404::<Bin>(b.id).await, "items");
    assert_refused(me.find_by_column::<Bin>("code", "b1").await, "items");
    // `create` returns the new row with its eager relations, so it is gated the same way.
    assert_refused(
        me.create::<Bin>(&params(&[("name", "new"), ("code", "b2")]))
            .await,
        "items",
    );
    assert_refused(
        me.update::<Bin>(b.id, &params(&[("name", "x")])).await,
        "items",
    );
    // A foreign actor is refused too (same gate, before any lookup).
    assert_refused(repo.as_actor(Actor::user(3)).list::<Bin>().await, "items");
}

#[tokio::test]
async fn system_and_plain_repo_still_read_models_with_eager_actor_aware_children() {
    let repo = setup().await;
    let b: Bin = owned(&repo, 1, &[("name", "mine"), ("code", "b1")]).await;
    repo.create_with::<Item>(
        Changeset::new()
            .put(Item::BODY, "p")
            .put(Item::WRITER_ID, 2)
            .put(Item::BIN_ID, b.id),
    )
    .await
    .unwrap();
    let sys = repo.as_actor(Actor::System);
    assert_eq!(sys.list::<Bin>().await.unwrap()[0].items.len(), 1);
    assert_eq!(sys.query::<Bin>().unwrap().all().await.unwrap().len(), 1);
    assert_eq!(repo.list::<Bin>().await.unwrap()[0].items.len(), 1);
    // `count` loads no rows, so it stays available to the actor.
    assert_eq!(
        repo.as_actor(Actor::user(1)).count::<Bin>().await.unwrap(),
        1
    );
}

#[tokio::test]
async fn deferred_relations_keep_working_for_actors() {
    let repo = setup().await;
    let c = repo
        .as_actor(Actor::user(1))
        .create::<Chest>(&params(&[("name", "c")]))
        .await
        .unwrap();
    repo.create_with::<Part>(
        Changeset::new()
            .put(Part::BODY, "p")
            .put(Part::WRITER_ID, 2)
            .put(Part::CHEST_ID, c.id),
    )
    .await
    .unwrap();
    let me = repo.as_actor(Actor::user(1));
    assert_eq!(me.list::<Chest>().await.unwrap().len(), 1);
    assert!(me.fetch::<Chest>(c.id).await.unwrap().is_some());
    assert_eq!(me.query::<Chest>().unwrap().all().await.unwrap().len(), 1);
}

#[tokio::test]
async fn preload_through_a_plain_child_with_an_eager_actor_aware_grandchild_is_refused() {
    let repo = setup().await;
    let s = repo
        .as_actor(Actor::user(1))
        .create::<Shelf>(&params(&[("name", "mine")]))
        .await
        .unwrap();
    let t = repo
        .create::<Tray>(&params(&[("label", "t"), ("shelf_id", &s.id.to_string())]))
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Gem>(&params(&[
            ("body", "user2-private"),
            ("tray_id", &t.id.to_string()),
        ]))
        .await
        .unwrap();
    let me = repo.as_actor(Actor::user(1));
    // The preload target (`Tray`) is not actor-aware, but it eagerly loads `Gem`, which is.
    let res = me
        .query::<Shelf>()
        .unwrap()
        .preload(Shelf::TRAYS)
        .all()
        .await;
    match res {
        Ok(_) => panic!("preload must be refused"),
        Err(e) => {
            assert_eq!(e.status_code(), 500, "{e}");
            assert!(e.to_string().contains("cannot preload"), "{e}");
        }
    }
    // Without the preload the seeded query is fine (Shelf's own relation is Deferred).
    assert_eq!(me.query::<Shelf>().unwrap().all().await.unwrap().len(), 1);
    // System may preload.
    let rows = repo
        .as_actor(Actor::System)
        .query::<Shelf>()
        .unwrap()
        .preload(Shelf::TRAYS)
        .all()
        .await
        .unwrap();
    assert_eq!(rows[0].trays.get()[0].gems.len(), 1);
}

#[tokio::test]
async fn relation_predicate_to_a_plain_child_is_still_allowed() {
    // A predicate only filters on the child columns named in it; it loads nothing, so a
    // non-actor-aware target is fine even though that target eagerly loads an actor-aware
    // model (the rows *returned* are Shelf rows, whose own relations are Deferred).
    let repo = setup().await;
    let s = repo
        .as_actor(Actor::user(1))
        .create::<Shelf>(&params(&[("name", "mine")]))
        .await
        .unwrap();
    repo.create::<Tray>(&params(&[("label", "t"), ("shelf_id", &s.id.to_string())]))
        .await
        .unwrap();
    let n = repo
        .as_actor(Actor::user(1))
        .query::<Shelf>()
        .unwrap()
        .filter(Shelf::TRAYS.any(Tray::LABEL.eq("t")))
        .count()
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn transitive_eager_exposure_names_the_full_field_path() {
    let repo = setup().await;
    let _: Cabinet = owned(&repo, 1, &[("name", "c")]).await;
    let me = repo.as_actor(Actor::user(1));
    let err = me.list::<Cabinet>().await.unwrap_err();
    assert_eq!(err.status_code(), 500);
    let msg = err.to_string();
    // `drawers` is eager to a plain model, which eagerly loads actor-aware `Note` via `notes`.
    assert!(msg.contains("`drawers.notes`"), "{msg}");
    assert!(msg.contains("toasty::Deferred"), "{msg}");
}

#[tokio::test]
async fn resource_reports_its_eager_exposure() {
    assert_eq!(Bin::eager_actor_exposure().as_deref(), Some("items"));
    assert_eq!(
        Cabinet::eager_actor_exposure().as_deref(),
        Some("drawers.notes")
    );
    assert_eq!(Chest::eager_actor_exposure(), None);
    assert_eq!(Shelf::eager_actor_exposure(), None);
    assert_eq!(Tray::eager_actor_exposure().as_deref(), Some("gems"));
}
