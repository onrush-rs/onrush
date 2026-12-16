//! D8 follow-up: eager/preloaded relations through a PLAIN `toasty::Model` (no `Resource`
//! impl) cannot be inspected by onrush, so they fail closed on `ActorRepo` reads.
use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Hutch {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_one]
    mid: Option<Mid>,
}

// Plain toasty model: no Resource derive.
#[derive(Clone, Debug, toasty::Model)]
struct Mid {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[unique]
    hutch_id: Uuid,
    #[belongs_to(key = hutch_id, references = id)]
    #[allow(dead_code)]
    hutch: toasty::Deferred<Hutch>,
    #[has_many]
    gizmos: Vec<Gizmo>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Gizmo {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    mid_id: Uuid,
    #[belongs_to(key = mid_id, references = id)]
    mid: toasty::Deferred<Mid>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Pen {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_one]
    nib: toasty::Deferred<Option<Nib>>,
}

#[derive(Clone, Debug, toasty::Model)]
struct Nib {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[unique]
    pen_id: Uuid,
    #[belongs_to(key = pen_id, references = id)]
    #[allow(dead_code)]
    pen: toasty::Deferred<Pen>,
    #[has_many]
    inks: Vec<Ink>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Ink {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    writer_id: i64,
    #[index]
    nib_id: Uuid,
    #[belongs_to(key = nib_id, references = id)]
    nib: toasty::Deferred<Nib>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn eager_relation_through_plain_model_is_refused() {
    let repo = Repo::builder()
        .register::<Hutch>()
        .register::<Mid>()
        .register::<Gizmo>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // Through the plain `Repo`: `ActorRepo::create` refuses Hutch like the reads do.
    let c: Hutch = repo
        .create_with(
            onrush_orm::Changeset::new()
                .cast(&params(&[("name", "c")]), Hutch::NAME)
                .put(Hutch::OWNER_ID, 1),
        )
        .await
        .unwrap();
    let mid = Mid::create()
        .label("m")
        .hutch_id(c.id)
        .exec(&mut repo.db().connection().await.unwrap())
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Gizmo>(&params(&[
            ("body", "user2-PRIVATE"),
            ("mid_id", &mid.id.to_string()),
        ]))
        .await
        .unwrap();
    let me = repo.as_actor(Actor::user(1));
    match me.list::<Hutch>().await {
        Ok(rows) => {
            let leaked: Vec<(String, i64)> = rows
                .iter()
                .flat_map(|c| c.mid.iter())
                .flat_map(|m| m.gizmos.iter())
                .map(|g| (g.body.clone(), g.writer_id))
                .collect();
            panic!("LEAK via list through plain model: {leaked:?}");
        }
        Err(e) => {
            assert_eq!(e.status_code(), 500);
            let m = e.to_string();
            assert!(m.contains("`mid`") && m.contains("not a `Resource`"), "{m}");
            assert!(m.contains("toasty::Deferred"), "{m}");
        }
    }
    assert_eq!(
        Hutch::eager_actor_exposure().as_deref(),
        Some("mid (a non-Resource model)")
    );
    // System is exempt.
    repo.as_actor(Actor::System).list::<Hutch>().await.unwrap();
}

#[tokio::test]
async fn preload_through_plain_model_is_refused() {
    assert!(Pen::NIB.target_exposes_actor());
    let repo = Repo::builder()
        .register::<Pen>()
        .register::<Nib>()
        .register::<Ink>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let p = repo
        .as_actor(Actor::user(1))
        .create::<Pen>(&params(&[("name", "p")]))
        .await
        .unwrap();
    let nib = Nib::create()
        .label("n")
        .pen_id(p.id)
        .exec(&mut repo.db().connection().await.unwrap())
        .await
        .unwrap();
    repo.as_actor(Actor::user(2))
        .create::<Ink>(&params(&[
            ("body", "user2-PRIVATE-ink"),
            ("nib_id", &nib.id.to_string()),
        ]))
        .await
        .unwrap();
    let me = repo.as_actor(Actor::user(1));
    match me.query::<Pen>().unwrap().preload(Pen::NIB).all().await {
        Ok(rows) => {
            let leaked: Vec<(String, i64)> = rows
                .iter()
                .filter_map(|p| p.nib.get().as_ref())
                .flat_map(|n| n.inks.iter())
                .map(|g| (g.body.clone(), g.writer_id))
                .collect();
            panic!("LEAK via seeded preload through plain model: {leaked:?}");
        }
        Err(e) => {
            assert_eq!(e.status_code(), 500);
            let m = e.to_string();
            assert!(m.contains("preload") && m.contains("non-`Resource`"), "{m}");
        }
    }
}
