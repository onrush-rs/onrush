//! K3: a uuid-keyed resource through the whole onrush surface (`Repo`, `ActorRepo`,
//! `TxRepo`, `Actions`, relations, pagination), shared by the SQLite test
//! (`uuid_keys.rs`) and the PostgreSQL lane (`postgres.rs`) so both backends run exactly
//! the same assertions. The owner column stays `i64` (owners change in K6).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionCall, ActionOutput, Actions, Actor, Error, Repo, Resource, SortDir, Value, toasty,
};

#[derive(Clone, toasty::Model, Resource)]
pub struct KrDoc {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[has_many(pair = doc)]
    pub notes: toasty::Deferred<Vec<KrNote>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct KrNote {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub body: String,
    #[index]
    pub doc_id: Uuid,
    #[belongs_to(key = doc_id, references = id)]
    pub doc: toasty::Deferred<KrDoc>,
}

/// A text-stored Uuid key, and a default-storage Uuid foreign key to it: a misdeclared
/// schema that `Repo::connect` must refuse.
#[derive(Clone, toasty::Model, Resource)]
pub struct KrMixPost {
    #[key]
    #[auto]
    #[column(type = text)]
    pub id: Uuid,
    #[has_many(pair = post)]
    pub kids: toasty::Deferred<Vec<KrMixKid>>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct KrMixKid {
    #[key]
    #[auto]
    pub id: Uuid,
    #[index]
    pub post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    pub post: toasty::Deferred<KrMixPost>,
}

pub const TABLES: [&str; 4] = ["kr_notes", "kr_docs", "kr_mix_kids", "kr_mix_posts"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Every `Repo`/`ActorRepo`/`TxRepo`/`Actions` verb with a `Uuid` key. `repo` has `KrDoc`
/// and `KrNote` registered and their tables created empty.
pub async fn exercise(repo: &Repo) {
    // --- Repo: create, fetch, update, list, count -------------------------------
    let a = repo
        .as_actor(Actor::user(1))
        .create::<KrDoc>(&params(&[("title", "a")]))
        .await
        .unwrap();
    assert_eq!(a.id.get_version_num(), 7, "toasty mints v7");
    assert_eq!(a.owner_id, 1);
    let json = serde_json::to_value(&a).unwrap();
    assert_eq!(
        json["id"],
        a.id.to_string(),
        "a uuid key serializes as a string"
    );

    let got = repo.fetch::<KrDoc>(a.id).await.unwrap().unwrap();
    assert_eq!(got.title, "a");
    assert!(repo.fetch::<KrDoc>(Uuid::nil()).await.unwrap().is_none());
    assert!(matches!(
        repo.fetch_or_404::<KrDoc>(Uuid::nil()).await,
        Err(Error::NotFound(_))
    ));
    let renamed = repo
        .update::<KrDoc>(a.id, &params(&[("title", "a2")]))
        .await
        .unwrap();
    assert_eq!(renamed.title, "a2");
    let again = repo
        .update_with::<KrDoc>(a.id, KrDoc::changeset(&params(&[("title", "a3")])))
        .await
        .unwrap();
    assert_eq!(again.title, "a3");
    assert_eq!(repo.count::<KrDoc>().await.unwrap(), 1);

    // --- ActorRepo: owner-scoped member verbs by Uuid ---------------------------
    let me = repo.as_actor(Actor::user(1));
    let other = repo.as_actor(Actor::user(2));
    assert!(me.fetch::<KrDoc>(a.id).await.unwrap().is_some());
    assert!(other.fetch::<KrDoc>(a.id).await.unwrap().is_none());
    assert!(matches!(
        other.fetch_or_404::<KrDoc>(a.id).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        other
            .update::<KrDoc>(a.id, &params(&[("title", "x")]))
            .await,
        Err(Error::NotFound(_))
    ));
    assert!(
        !other.destroy::<KrDoc>(a.id).await.unwrap(),
        "a foreign record is hidden, not destroyed"
    );
    let mine = me
        .update_with::<KrDoc>(a.id, KrDoc::changeset(&params(&[("title", "mine")])))
        .await
        .unwrap();
    assert_eq!(mine.title, "mine");
    assert_eq!(me.list::<KrDoc>().await.unwrap().len(), 1);
    assert_eq!(other.list::<KrDoc>().await.unwrap().len(), 0);

    // Soft delete, restore and purge by Uuid.
    assert!(me.destroy::<KrDoc>(a.id).await.unwrap());
    assert!(repo.fetch::<KrDoc>(a.id).await.unwrap().is_none(), "hidden");
    assert!(!other.restore::<KrDoc>(a.id).await.unwrap());
    assert!(me.restore::<KrDoc>(a.id).await.unwrap());
    assert!(repo.fetch::<KrDoc>(a.id).await.unwrap().is_some());
    assert!(!other.purge::<KrDoc>(a.id).await.unwrap());
    assert!(me.purge::<KrDoc>(a.id).await.unwrap());
    assert!(repo.fetch::<KrDoc>(a.id).await.unwrap().is_none());
    assert!(!repo.purge::<KrDoc>(a.id).await.unwrap(), "already gone");

    // --- TxRepo: commit and rollback --------------------------------------------
    let committed = repo
        .transaction(async |tx| {
            let d: KrDoc = tx
                .create_with(
                    KrDoc::changeset(&params(&[("title", "tx")])).put(KrDoc::OWNER_ID, 1_i64),
                )
                .await?;
            assert!(
                tx.fetch::<KrDoc>(d.id).await?.is_some(),
                "sees its own write"
            );
            let renamed = tx
                .update::<KrDoc>(d.id, &params(&[("title", "tx2")]))
                .await?;
            assert_eq!(renamed.title, "tx2");
            Ok(d)
        })
        .await
        .unwrap();
    assert_eq!(
        repo.fetch_or_404::<KrDoc>(committed.id)
            .await
            .unwrap()
            .title,
        "tx2"
    );
    let rolled: Result<(), Error> = repo
        .transaction(async |tx| {
            let d: KrDoc = tx
                .create_with(
                    KrDoc::changeset(&params(&[("title", "gone")])).put(KrDoc::OWNER_ID, 1_i64),
                )
                .await?;
            assert!(tx.destroy::<KrDoc>(committed.id).await?);
            assert!(tx.fetch::<KrDoc>(d.id).await?.is_some());
            Err(Error::bad_request("roll back"))
        })
        .await;
    assert!(rolled.is_err());
    assert_eq!(
        repo.count::<KrDoc>().await.unwrap(),
        1,
        "the rolled-back create and destroy left no trace"
    );
    assert!(repo.destroy::<KrDoc>(committed.id).await.unwrap());

    // --- Actions: show, update, destroy with ActionCall::new().id(uuid) --------
    let doc = repo
        .as_actor(Actor::user(1))
        .create::<KrDoc>(&params(&[("title", "act")]))
        .await
        .unwrap();
    let ActionOutput::Record(shown) = KrDoc::run(repo, "show", ActionCall::new().id(doc.id))
        .await
        .unwrap()
    else {
        panic!("show returns a record");
    };
    assert_eq!(shown.id, doc.id);
    let ActionOutput::Record(updated) = KrDoc::run(
        repo,
        "update",
        ActionCall::new()
            .id(doc.id)
            .params(params(&[("title", "act2")])),
    )
    .await
    .unwrap() else {
        panic!("update returns a record");
    };
    assert_eq!(updated.title, "act2");
    assert!(matches!(
        KrDoc::run(repo, "show", ActionCall::new()).await,
        Err(Error::BadRequest(_))
    ));
    // run_as: owner-scoped.
    assert!(matches!(
        KrDoc::run_as(repo, Actor::user(2), "show", ActionCall::new().id(doc.id)).await,
        Err(Error::NotFound(_))
    ));
    assert!(
        KrDoc::run_as(repo, Actor::user(1), "show", ActionCall::new().id(doc.id))
            .await
            .is_ok()
    );
    assert!(matches!(
        KrDoc::run(repo, "destroy", ActionCall::new().id(doc.id)).await,
        Ok(ActionOutput::Unit)
    ));

    // --- Relations over a Uuid FK; pagination tie-break by id -------------------
    let parent = repo
        .as_actor(Actor::user(1))
        .create::<KrDoc>(&params(&[("title", "parent")]))
        .await
        .unwrap();
    for i in 0..5 {
        // The FK arrives as a string param, as from a form or JSON body.
        repo.create::<KrNote>(&params(&[
            ("body", &format!("n{i}")),
            ("doc_id", &parent.id.to_string()),
        ]))
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    let junk = repo
        .create::<KrNote>(&params(&[("body", "x"), ("doc_id", "not-a-uuid")]))
        .await
        .unwrap_err();
    assert!(matches!(junk, Error::Validation(_)), "got: {junk}");
    let fk_filtered = repo
        .query::<KrNote>()
        .filter(KrNote::DOC_ID.eq(parent.id))
        .all()
        .await
        .unwrap();
    assert_eq!(fk_filtered.len(), 5);
    let with_notes = repo
        .query::<KrDoc>()
        .filter(KrDoc::NOTES.any(KrNote::BODY.eq("n3")))
        .all()
        .await
        .unwrap();
    assert_eq!(with_notes.len(), 1);
    assert_eq!(with_notes[0].id, parent.id);
    let without = repo
        .query::<KrDoc>()
        .filter(KrDoc::NOTES.none(KrNote::BODY.eq("n3")))
        .count()
        .await
        .unwrap();
    assert_eq!(without, 0);
    // A live doc with no notes at all: `none` must find it (an always-empty `none`, the
    // silent NOT IN failure this guards against, would still give 0 above).
    let bare = repo
        .as_actor(Actor::user(1))
        .create::<KrDoc>(&params(&[("title", "bare")]))
        .await
        .unwrap();
    let without = repo
        .query::<KrDoc>()
        .filter(KrDoc::NOTES.none(KrNote::BODY.eq("n3")))
        .all()
        .await
        .unwrap();
    assert_eq!(
        without.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![bare.id]
    );
    assert!(
        repo.as_actor(Actor::System)
            .purge::<KrDoc>(bare.id)
            .await
            .unwrap()
    );
    let found = repo
        .query::<KrNote>()
        .filter_dyn(onrush_orm::FilterNode::Cmp(onrush_orm::FilterSpec {
            field: "id",
            op: onrush_orm::FilterOp::Eq,
            value: Value::Uuid(fk_filtered[0].id),
        }))
        .first()
        .await
        .unwrap();
    assert_eq!(found.unwrap().id, fk_filtered[0].id);

    // Every note ties on this sort key; the id tie-break keeps pages disjoint and complete.
    let mut seen = Vec::new();
    for page in 1..=3 {
        let p = repo
            .query::<KrNote>()
            .order_by(KrNote::DOC_ID, SortDir::Asc)
            .paginate(page, 2)
            .await
            .unwrap();
        assert_eq!(p.total, 5);
        seen.extend(p.items.into_iter().map(|n| n.id));
    }
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(seen.len(), 5);
    assert_eq!(unique.len(), 5, "no duplicates across pages");
    assert_eq!(
        seen, unique,
        "ties are broken by ascending id (v7: insert order)"
    );
}

/// The misdeclared text-PK / uuid-FK schema is refused at connect, naming both columns.
pub async fn mixed_storage_is_refused(url: &str) {
    let err = Repo::builder()
        .register::<KrMixPost>()
        .register::<KrMixKid>()
        .connect(url)
        .await
        .err()
        .expect("connect refuses a foreign key stored unlike its key");
    let msg = err.to_string();
    assert!(msg.contains("kr_mix_kids.post_id"), "{msg}");
    assert!(msg.contains("kr_mix_posts.id"), "{msg}");
    assert!(msg.contains("#[column(type = ...)]"), "{msg}");
}
