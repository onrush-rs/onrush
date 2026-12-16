//! K6: owner columns of either kind. A `Uuid` owner with `Actor::user(uuid)` and the two
//! kind mismatches (an `Int` actor against a `Uuid` owner, a `Uuid` actor against an
//! `i64` owner), through every owner stamp, filter and compare. Shared by the SQLite test
//! (`uuid_owner.rs`) and the PostgreSQL lane (`postgres.rs`), so both backends run the
//! same assertions.
//!
//! A scoping path that still built `Value::Int` would silently match nothing for a uuid
//! owner (fail closed but broken), so every verb is checked for *finding* the actor's own
//! rows as well as for refusing foreign ones.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Error, Repo, Resource, Value, toasty};

/// A uuid-keyed resource owned by a uuid user.
#[derive(Clone, toasty::Model, Resource)]
pub struct UoDoc {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(actor)]
    pub owner_id: Uuid,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

/// An `i64`-owned resource, for the other direction of the kind mismatch.
#[derive(Clone, toasty::Model, Resource)]
pub struct UoOld {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub title: String,
    #[rush(actor)]
    pub owner_id: i64,
}

pub const TABLES: [&str; 2] = ["uo_docs", "uo_olds"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// A mismatch refusal is a 401, never rows and never a 500.
fn assert_401<T: std::fmt::Debug>(res: Result<T, Error>, what: &str) {
    match res {
        Ok(v) => panic!("{what}: expected a 401, got Ok({v:?})"),
        Err(e) => assert_eq!(e.status_code(), 401, "{what}: {e}"),
    }
}

pub async fn exercise(repo: &Repo) {
    let alice = Uuid::now_v7();
    let bob = Uuid::now_v7();
    let me = repo.as_actor(Actor::user(alice));
    let other = repo.as_actor(Actor::user(bob));
    let system = repo.as_actor(Actor::System);

    // --- create stamps the actor's uuid ----------------------------------------
    let a = me
        .create::<UoDoc>(&params(&[("title", "a1")]))
        .await
        .unwrap();
    assert_eq!(a.owner_id, alice, "create stamps the uuid owner");
    let _a2 = me
        .create::<UoDoc>(&params(&[("title", "a2")]))
        .await
        .unwrap();
    let b = other
        .create::<UoDoc>(&params(&[("title", "b1")]))
        .await
        .unwrap();
    assert_eq!(b.owner_id, bob);
    // A client-supplied owner is dropped in favour of the actor.
    let forged = me
        .create::<UoDoc>(&params(&[
            ("title", "forged"),
            ("owner_id", &bob.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(forged.owner_id, alice);

    // --- list / count / query / paginate see only own rows ----------------------
    assert_eq!(me.list::<UoDoc>().await.unwrap().len(), 3);
    assert_eq!(other.list::<UoDoc>().await.unwrap().len(), 1);
    assert_eq!(me.count::<UoDoc>().await.unwrap(), 3);
    assert_eq!(other.count::<UoDoc>().await.unwrap(), 1);
    assert_eq!(me.query::<UoDoc>().unwrap().all().await.unwrap().len(), 3);
    assert_eq!(me.query::<UoDoc>().unwrap().count().await.unwrap(), 3);
    let page = me.query::<UoDoc>().unwrap().paginate(1, 2).await.unwrap();
    assert_eq!(page.len(), 2, "the first page of two");
    let page2 = me.query::<UoDoc>().unwrap().paginate(2, 2).await.unwrap();
    assert_eq!(page2.len(), 1, "own rows only: 3 in total, not 4");
    assert!(
        me.query::<UoDoc>()
            .unwrap()
            .all()
            .await
            .unwrap()
            .iter()
            .all(|d| d.owner_id == alice)
    );
    assert_eq!(
        system.list::<UoDoc>().await.unwrap().len(),
        4,
        "System sees all"
    );
    assert_eq!(system.count::<UoDoc>().await.unwrap(), 4);
    assert_eq!(
        system.query::<UoDoc>().unwrap().count().await.unwrap(),
        4,
        "System's query is unscoped"
    );

    // --- a foreign uuid gets 404 / false from every member verb ----------------
    assert!(me.fetch::<UoDoc>(a.id).await.unwrap().is_some());
    assert!(other.fetch::<UoDoc>(a.id).await.unwrap().is_none());
    assert!(matches!(
        other.fetch_or_404::<UoDoc>(a.id).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        other
            .update::<UoDoc>(a.id, &params(&[("title", "x")]))
            .await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        other
            .update_with::<UoDoc>(a.id, UoDoc::changeset(&params(&[("title", "x")])))
            .await,
        Err(Error::NotFound(_))
    ));
    assert!(!other.destroy::<UoDoc>(a.id).await.unwrap());
    assert_eq!(
        me.update::<UoDoc>(a.id, &params(&[("title", "mine")]))
            .await
            .unwrap()
            .title,
        "mine",
        "the owner's own update works"
    );
    assert!(me.destroy::<UoDoc>(a.id).await.unwrap());
    assert!(!other.restore::<UoDoc>(a.id).await.unwrap());
    assert!(me.restore::<UoDoc>(a.id).await.unwrap());
    assert!(!other.purge::<UoDoc>(a.id).await.unwrap());
    assert!(me.purge::<UoDoc>(a.id).await.unwrap());
    assert!(repo.fetch::<UoDoc>(a.id).await.unwrap().is_none());
    assert!(
        other.fetch::<UoDoc>(b.id).await.unwrap().is_some(),
        "bob still owns his row"
    );

    // --- create_with: the owner put is checked against the uuid stamp -----------
    let same_uuid = me
        .create_with::<UoDoc>(
            UoDoc::changeset(&params(&[("title", "w1")])).put(UoDoc::OWNER_ID, alice),
        )
        .await
        .unwrap();
    assert_eq!(same_uuid.owner_id, alice);
    let same_text = me
        .create_with::<UoDoc>(Changeset::from_raw(
            UoDoc::changeset(&params(&[("title", "w2")]))
                .into_raw()
                .put("owner_id", alice.to_string()),
        ))
        .await
        .unwrap();
    assert_eq!(
        same_text.owner_id, alice,
        "a text uuid equal to the stamp is accepted"
    );
    for foreign in [
        Value::Uuid(bob),
        Value::Text(bob.to_string()),
        Value::Int(7),
        Value::Text("not-a-uuid".into()),
    ] {
        let res = me
            .create_with::<UoDoc>(Changeset::from_raw(
                UoDoc::changeset(&params(&[("title", "w3")]))
                    .into_raw()
                    .put("owner_id", foreign.clone()),
            ))
            .await;
        match res {
            Err(e) => assert_eq!(e.status_code(), 403, "{foreign:?}: {e}"),
            Ok(_) => panic!("{foreign:?}: a conflicting owner put must be refused"),
        }
    }
    // update_with / update_all refuse to reassign the owner.
    let mine = me
        .create::<UoDoc>(&params(&[("title", "re")]))
        .await
        .unwrap();
    let res = me
        .update_with::<UoDoc>(mine.id, Changeset::new().put(UoDoc::OWNER_ID, bob))
        .await;
    assert_eq!(res.unwrap_err().status_code(), 403);
    let res = me
        .query::<UoDoc>()
        .unwrap()
        .update_all(Changeset::new().put(UoDoc::OWNER_ID, bob))
        .await;
    assert_eq!(res.unwrap_err().status_code(), 403);
    // A seeded bulk write only touches own rows.
    let touched = me
        .query::<UoDoc>()
        .unwrap()
        .update_all(Changeset::new().put(UoDoc::TITLE, "bulk"))
        .await
        .unwrap();
    let alice_rows = repo
        .as_actor(Actor::System)
        .query::<UoDoc>()
        .unwrap()
        .all()
        .await
        .unwrap()
        .into_iter()
        .filter(|d| d.owner_id == alice)
        .count();
    assert_eq!(touched as usize, alice_rows);
    assert_eq!(
        repo.fetch::<UoDoc>(b.id).await.unwrap().unwrap().title,
        "b1",
        "bob's row was not touched by alice's bulk update"
    );

    // --- kind mismatch, an Int actor against a Uuid owner ------------------------
    let int_actor = repo.as_actor(Actor::user(5_i64));
    assert_401(
        int_actor.create::<UoDoc>(&params(&[("title", "x")])).await,
        "create",
    );
    assert_401(
        int_actor
            .create_with::<UoDoc>(UoDoc::changeset(&params(&[("title", "x")])))
            .await,
        "create_with",
    );
    assert_401(int_actor.list::<UoDoc>().await, "list");
    assert_401(int_actor.count::<UoDoc>().await, "count");
    assert_401(int_actor.query::<UoDoc>().map(|_| ()), "query");
    assert_401(int_actor.owner_filter_node::<UoDoc>(), "owner_filter_node");
    // Member actions: unequal, so 404 / false, never the row.
    assert!(int_actor.fetch::<UoDoc>(b.id).await.unwrap().is_none());
    assert!(matches!(
        int_actor
            .update::<UoDoc>(b.id, &params(&[("title", "x")]))
            .await,
        Err(Error::NotFound(_))
    ));
    assert!(!int_actor.destroy::<UoDoc>(b.id).await.unwrap());
    assert!(!int_actor.restore::<UoDoc>(b.id).await.unwrap());
    assert!(!int_actor.purge::<UoDoc>(b.id).await.unwrap());

    // --- kind mismatch, a Uuid actor against an i64 owner ------------------------
    let old = repo
        .as_actor(Actor::user(5_i64))
        .create::<UoOld>(&params(&[("title", "old")]))
        .await
        .unwrap();
    assert_eq!(
        old.owner_id, 5,
        "an Int actor still owns an i64 owner column"
    );
    assert_eq!(
        repo.as_actor(Actor::user(5_i64))
            .list::<UoOld>()
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo.as_actor(Actor::user(5_i64))
            .query::<UoOld>()
            .unwrap()
            .count()
            .await
            .unwrap(),
        1
    );
    assert_401(
        me.create::<UoOld>(&params(&[("title", "x")])).await,
        "uuid actor create",
    );
    assert_401(
        me.create_with::<UoOld>(UoOld::changeset(&params(&[("title", "x")])))
            .await,
        "uuid actor create_with",
    );
    assert_401(me.list::<UoOld>().await, "uuid actor list");
    assert_401(me.count::<UoOld>().await, "uuid actor count");
    assert_401(me.query::<UoOld>().map(|_| ()), "uuid actor query");
    assert!(me.fetch::<UoOld>(old.id).await.unwrap().is_none());
    assert!(matches!(
        me.update::<UoOld>(old.id, &params(&[("title", "x")])).await,
        Err(Error::NotFound(_))
    ));
    assert!(!me.destroy::<UoOld>(old.id).await.unwrap());
    // Nothing leaked or changed.
    assert_eq!(
        repo.fetch::<UoOld>(old.id).await.unwrap().unwrap().title,
        "old"
    );
}
