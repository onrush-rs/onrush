//! `#[rush(sequence)]`: a gap-free number for each scope (ADR 0034). Shared by `sequence.rs`
//! (SQLite) and the PostgreSQL lane (`postgres.rs`).

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use onrush_orm::uuid::Uuid;
use onrush_orm::{Error, Repo, Resource, toasty};

/// An order: numbered 1, 2, 3 for each shop.
#[derive(Clone, toasty::Model, Resource)]
#[table = "seq_orders"]
#[unique(shop_id, number)]
pub struct SeqOrder {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(readonly)]
    pub shop_id: Uuid,
    #[rush(sequence(scope = shop_id))]
    pub number: i64,
    #[unique]
    pub code: String,
}

/// A ticket: one count for the whole table.
#[derive(Clone, toasty::Model, Resource)]
#[table = "seq_tickets"]
pub struct SeqTicket {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(sequence)]
    #[unique]
    pub number: i64,
    pub note: String,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn order(repo: &Repo, shop: Uuid, code: &str) -> onrush_orm::Result<SeqOrder> {
    repo.create_with::<SeqOrder>(
        SeqOrder::changeset(&params(&[("code", code)])).put(SeqOrder::SHOP_ID, shop),
    )
    .await
}

pub async fn exercise(repo: &Repo) {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());

    // Each scope counts from 1, on its own.
    let numbers = [
        order(repo, a, "a1").await.unwrap().number,
        order(repo, a, "a2").await.unwrap().number,
        order(repo, b, "b1").await.unwrap().number,
        order(repo, a, "a3").await.unwrap().number,
        order(repo, b, "b2").await.unwrap().number,
    ];
    assert_eq!(numbers, [1, 2, 1, 3, 2]);

    // The client cannot choose the number: a sent `number` is dropped.
    let sent =
        SeqOrder::changeset(&params(&[("code", "a4"), ("number", "99")])).put(SeqOrder::SHOP_ID, a);
    assert_eq!(repo.create_with::<SeqOrder>(sent).await.unwrap().number, 4);

    // A server `put` does not choose it either: the counter owns the number.
    let put = SeqOrder::changeset(&params(&[("code", "a5")]))
        .put(SeqOrder::SHOP_ID, a)
        .put(SeqOrder::NUMBER, 50);
    assert_eq!(repo.create_with::<SeqOrder>(put).await.unwrap().number, 5);

    // A create that fails after the number was taken hands the number back: no gap.
    let dup = order(repo, a, "a1").await;
    assert!(matches!(dup, Err(Error::Validation(_))), "{dup:?}");
    assert_eq!(order(repo, a, "a6").await.unwrap().number, 6);

    // A destroyed row keeps its number: the next one does not reuse it.
    let last = order(repo, a, "a7").await.unwrap();
    assert!(repo.destroy::<SeqOrder>(last.id).await.unwrap());
    assert_eq!(order(repo, a, "a8").await.unwrap().number, 8);

    // An update cannot move the number or the scope: a moved number could block the counter.
    let kept = order(repo, b, "b-kept").await.unwrap();
    for change in [
        onrush_orm::Changeset::<SeqOrder>::new().put(SeqOrder::NUMBER, 99),
        onrush_orm::Changeset::<SeqOrder>::new().put(SeqOrder::SHOP_ID, a),
    ] {
        let refused = repo.update_with::<SeqOrder>(kept.id, change).await;
        assert!(
            matches!(&refused, Err(e) if e.status_code() == 500 && e.to_string().contains("fixed")),
            "{refused:?}"
        );
    }
    let bulk = repo
        .query::<SeqOrder>()
        .filter(SeqOrder::ID.eq(kept.id))
        .update_all(onrush_orm::Changeset::<SeqOrder>::new().put(SeqOrder::NUMBER, 99))
        .await;
    assert!(
        matches!(&bulk, Err(e) if e.status_code() == 500),
        "{bulk:?}"
    );
    // Another column still updates.
    let edited = repo
        .update_with::<SeqOrder>(
            kept.id,
            onrush_orm::Changeset::<SeqOrder>::new().put(SeqOrder::CODE, "b-edited"),
        )
        .await
        .unwrap();
    assert_eq!((edited.number, edited.shop_id), (kept.number, b));
    assert!(repo.destroy::<SeqOrder>(kept.id).await.unwrap());

    // The number is stored: a read returns it.
    let all = repo
        .query::<SeqOrder>()
        .filter(SeqOrder::SHOP_ID.eq(b))
        .all()
        .await
        .unwrap();
    let got: BTreeSet<i64> = all.iter().map(|o| o.number).collect();
    assert_eq!(got, BTreeSet::from([1, 2]));

    // One count for the whole table, through the params path.
    let t = |note: &str| {
        let note = note.to_string();
        async move { repo.create::<SeqTicket>(&params(&[("note", &note)])).await }
    };
    assert_eq!(t("x").await.unwrap().number, 1);
    assert_eq!(t("y").await.unwrap().number, 2);

    // The same number is refused by the database under the unique index, even from a caller
    // that skips the counter (a raw insert is out of scope; the index is the backstop).
    let all_orders = repo.list::<SeqOrder>().await.unwrap();
    let pairs: BTreeSet<(Uuid, i64)> = all_orders.iter().map(|o| (o.shop_id, o.number)).collect();
    assert_eq!(pairs.len(), all_orders.len());
}

/// `n` concurrent creates in one scope: every number from 1 to `n` appears exactly once.
pub async fn race(repo: &Repo, n: usize) {
    let shop = Uuid::new_v4();
    let mut tasks = Vec::new();
    for i in 0..n {
        let repo = repo.clone();
        tasks.push(tokio::spawn(async move {
            order(&repo, shop, &format!("race-{shop}-{i}"))
                .await
                .map(|o| o.number)
        }));
    }
    let mut numbers = Vec::new();
    for task in tasks {
        numbers.push(task.await.unwrap().expect("a racing create succeeds"));
    }
    numbers.sort_unstable();
    assert_eq!(
        numbers,
        (1..=n as i64).collect::<Vec<_>>(),
        "every number once, none twice, none skipped"
    );
}
