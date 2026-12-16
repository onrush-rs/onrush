//! Decimal aggregates and grouped aggregates, shared by the SQLite test
//! (`grouped_aggregates.rs`) and the PostgreSQL lane (`postgres.rs`). ADR 0025.
//!
//! The assertions compare the **text** of each result, because the point is that both
//! backends print the same value: `5.00`, not `5`.

#![allow(dead_code)]

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Decimal, Repo, Resource, SortDir, toasty};

pub fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "agg_sales"]
pub struct Sale {
    #[key]
    #[auto]
    pub id: Uuid,
    /// The payment method: the group key.
    pub method: String,
    /// A nullable key: one group for the `NULL`s.
    pub region: Option<String>,
    pub shop: Uuid,
    #[rush(scale = 2)]
    pub amount: Decimal,
    /// No declared scale: mixed scales are stored as written.
    pub plain: Option<Decimal>,
    pub qty: i64,
    pub ratio: Option<f64>,
    #[rush(actor)]
    pub owner_id: i64,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
pub async fn add(
    repo: &Repo,
    shop: Uuid,
    owner: i64,
    method: &str,
    region: Option<&str>,
    amount: &str,
    plain: Option<&str>,
    qty: i64,
    ratio: Option<f64>,
) -> Sale {
    let mut cs = Changeset::<Sale>::new()
        .put(Sale::METHOD, method)
        .put(Sale::SHOP, shop)
        .put(Sale::AMOUNT, dec(amount))
        .put(Sale::QTY, qty)
        .put(Sale::OWNER_ID, owner);
    if let Some(r) = region {
        cs = cs.put(Sale::REGION, r);
    }
    if let Some(p) = plain {
        cs = cs.put(Sale::PLAIN, dec(p));
    }
    if let Some(r) = ratio {
        cs = cs.put(Sale::RATIO, r);
    }
    repo.create_with(cs).await.unwrap()
}

fn txt(d: Option<Decimal>) -> Option<String> {
    d.map(|d| d.to_string())
}

fn pairs<K, V: ToString>(rows: Vec<(K, Option<V>)>) -> Vec<(K, Option<String>)> {
    rows.into_iter()
        .map(|(k, v)| (k, v.map(|v| v.to_string())))
        .collect()
}

pub async fn exercise(repo: &Repo) {
    let (s1, s2) = (Uuid::now_v7(), Uuid::now_v7());
    // cash: 2.50 + 2.50 - 1.25; plain 1.5, 2.50, -0.25
    add(
        repo,
        s1,
        1,
        "cash",
        Some("north"),
        "2.50",
        Some("1.5"),
        1,
        Some(1.5),
    )
    .await;
    add(
        repo,
        s1,
        1,
        "cash",
        Some("north"),
        "2.50",
        Some("2.50"),
        2,
        None,
    )
    .await;
    add(
        repo,
        s2,
        2,
        "cash",
        None,
        "-1.25",
        Some("-0.25"),
        3,
        Some(0.5),
    )
    .await;
    // card: 10.00 + 0.05; plain all NULL
    add(repo, s1, 1, "card", Some("south"), "10.00", None, 4, None).await;
    add(repo, s2, 2, "card", Some("south"), "0.05", None, 5, None).await;
    // voucher: exercises a one-third average
    add(repo, s2, 2, "voucher", None, "1", Some("1"), 6, None).await;
    add(repo, s2, 2, "voucher", None, "0", Some("0"), 7, None).await;
    add(repo, s2, 2, "voucher", None, "0", Some("0"), 8, None).await;
    // A trashed row never counts.
    let gone = add(
        repo,
        s2,
        2,
        "cash",
        Some("north"),
        "99.99",
        Some("99"),
        99,
        Some(9.0),
    )
    .await;
    repo.destroy::<Sale>(gone.id).await.unwrap();

    let q = || repo.query::<Sale>();

    // --- scalar aggregates keep the declared scale (R3-B3) ---------------------------------
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("cash"))
            .sum(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("3.75")
    );
    assert_eq!(
        txt(q()
            .filter(Sale::REGION.eq("north"))
            .sum(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("5.00"),
        "two 2.50 rows sum to 5.00, not 5"
    );
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("card"))
            .min(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("0.05")
    );
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("card"))
            .max(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("10.00")
    );
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("voucher"))
            .max(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("1.00"),
        "a value stored as `1` reads back as 1.00"
    );
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("card"))
            .avg(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("5.025"),
        "an average that needs more places than the scale keeps them"
    );
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("cash"))
            .avg(Sale::AMOUNT)
            .await
            .unwrap())
        .as_deref(),
        Some("1.25"),
        "an average that fits the scale is padded to it"
    );
    assert_eq!(
        txt(q()
            .filter(Sale::METHOD.eq("voucher"))
            .avg(Sale::PLAIN)
            .await
            .unwrap())
        .as_deref(),
        Some("0.3333333333333333333333333333")
    );

    // --- a column without a scale: the shortest form, the same on both backends ------------
    let cash = || q().filter(Sale::METHOD.eq("cash"));
    assert_eq!(
        txt(cash().sum(Sale::PLAIN).await.unwrap()).as_deref(),
        Some("3.75")
    );
    assert_eq!(
        txt(cash().max(Sale::PLAIN).await.unwrap()).as_deref(),
        Some("2.5")
    );
    assert_eq!(
        txt(cash().min(Sale::PLAIN).await.unwrap()).as_deref(),
        Some("-0.25")
    );
    assert_eq!(
        txt(cash().avg(Sale::PLAIN).await.unwrap()).as_deref(),
        Some("1.25")
    );
    // All NULL: no value.
    let card = || q().filter(Sale::METHOD.eq("card"));
    assert_eq!(card().sum(Sale::PLAIN).await.unwrap(), None);
    assert_eq!(card().avg(Sale::PLAIN).await.unwrap(), None);
    assert_eq!(card().min(Sale::PLAIN).await.unwrap(), None);
    assert_eq!(card().max(Sale::PLAIN).await.unwrap(), None);
    // No row at all.
    let none = || q().filter(Sale::METHOD.eq("nothing"));
    assert_eq!(none().sum(Sale::AMOUNT).await.unwrap(), None);
    assert_eq!(none().avg(Sale::AMOUNT).await.unwrap(), None);
    assert_eq!(none().min(Sale::AMOUNT).await.unwrap(), None);
    assert_eq!(none().max(Sale::AMOUNT).await.unwrap(), None);

    // --- grouped aggregates ----------------------------------------------------------------
    let by_method = pairs(q().group_sum(Sale::METHOD, Sale::AMOUNT).await.unwrap());
    let s = |m: &str, v: &str| (m.to_string(), Some(v.to_string()));
    assert_eq!(
        by_method,
        [s("card", "10.05"), s("cash", "3.75"), s("voucher", "1.00")]
    );
    assert_eq!(
        pairs(q().group_min(Sale::METHOD, Sale::AMOUNT).await.unwrap()),
        [s("card", "0.05"), s("cash", "-1.25"), s("voucher", "0.00")]
    );
    assert_eq!(
        pairs(q().group_max(Sale::METHOD, Sale::AMOUNT).await.unwrap()),
        [s("card", "10.00"), s("cash", "2.50"), s("voucher", "1.00")]
    );
    assert_eq!(
        pairs(q().group_avg(Sale::METHOD, Sale::AMOUNT).await.unwrap()),
        [
            s("card", "5.025"),
            s("cash", "1.25"),
            s("voucher", "0.3333333333333333333333333333")
        ]
    );
    // Unscaled column: an all-NULL group is present, with `None`.
    let none_s = |m: &str| (m.to_string(), None::<String>);
    assert_eq!(
        pairs(q().group_sum(Sale::METHOD, Sale::PLAIN).await.unwrap()),
        [none_s("card"), s("cash", "3.75"), s("voucher", "1")]
    );
    assert_eq!(
        pairs(q().group_min(Sale::METHOD, Sale::PLAIN).await.unwrap()),
        [none_s("card"), s("cash", "-0.25"), s("voucher", "0")]
    );
    assert_eq!(
        pairs(q().group_max(Sale::METHOD, Sale::PLAIN).await.unwrap()),
        [none_s("card"), s("cash", "2.5"), s("voucher", "1")]
    );
    assert_eq!(
        pairs(q().group_avg(Sale::METHOD, Sale::PLAIN).await.unwrap()),
        [
            none_s("card"),
            s("cash", "1.25"),
            s("voucher", "0.3333333333333333333333333333")
        ]
    );

    // A nullable key: the NULL group comes last. A filter applies before grouping.
    let by_region = q()
        .filter(Sale::METHOD.ne("voucher"))
        .group_sum(Sale::REGION, Sale::AMOUNT)
        .await
        .unwrap();
    assert_eq!(
        pairs(by_region),
        [
            (Some("north".to_string()), Some("5.00".to_string())),
            (Some("south".to_string()), Some("10.05".to_string())),
            (None, Some("-1.25".to_string())),
        ]
    );
    // A uuid key, an i64 value, a float value.
    let by_shop = q().group_sum(Sale::SHOP, Sale::QTY).await.unwrap();
    let mut want = vec![(s1, Some(1 + 2 + 4)), (s2, Some(3 + 5 + 6 + 7 + 8))];
    want.sort();
    assert_eq!(by_shop, want);
    // A group that mixes `NULL` and values: `min` and `max` skip the `NULL`s (each shop has
    // a row with no `plain`). On SQLite the `NULL` ranks after the values in both directions.
    let by_shop_min = pairs(q().group_min(Sale::SHOP, Sale::PLAIN).await.unwrap());
    let by_shop_max = pairs(q().group_max(Sale::SHOP, Sale::PLAIN).await.unwrap());
    let mut want_min = vec![
        (s1, Some("1.5".to_string())),
        (s2, Some("-0.25".to_string())),
    ];
    let mut want_max = vec![(s1, Some("2.5".to_string())), (s2, Some("1".to_string()))];
    want_min.sort();
    want_max.sort();
    assert_eq!(by_shop_min, want_min);
    assert_eq!(by_shop_max, want_max);
    assert_eq!(
        q().group_max(Sale::METHOD, Sale::QTY).await.unwrap(),
        [
            ("card".to_string(), Some(5)),
            ("cash".to_string(), Some(3)),
            ("voucher".to_string(), Some(8)),
        ]
    );
    assert_eq!(
        q().group_avg(Sale::METHOD, Sale::RATIO).await.unwrap(),
        [
            ("card".to_string(), None),
            ("cash".to_string(), Some(1.0)),
            ("voucher".to_string(), None),
        ]
    );
    assert_eq!(
        q().group_min(Sale::METHOD, Sale::METHOD).await.unwrap(),
        [
            ("card".to_string(), Some("card".to_string())),
            ("cash".to_string(), Some("cash".to_string())),
            ("voucher".to_string(), Some("voucher".to_string())),
        ]
    );
    // An empty set has no groups. `order_by`/`limit` are ignored, as for `group_count`.
    assert!(
        none()
            .group_sum(Sale::METHOD, Sale::AMOUNT)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        q().order_by(Sale::AMOUNT, SortDir::Desc)
            .limit(1)
            .group_sum(Sale::METHOD, Sale::QTY)
            .await
            .unwrap()
            .len(),
        3
    );
    // The groups agree with `group_count`.
    let counts = q().group_count(Sale::METHOD).await.unwrap();
    assert_eq!(
        counts,
        [
            ("card".to_string(), 2),
            ("cash".to_string(), 3),
            ("voucher".to_string(), 3)
        ]
    );

    // --- a transaction ---------------------------------------------------------------------
    let in_tx = repo
        .transaction(async |tx| {
            tx.query::<Sale>()
                .group_sum(Sale::METHOD, Sale::AMOUNT)
                .await
        })
        .await
        .unwrap();
    assert_eq!(pairs(in_tx), by_method);

    // --- a scoped query sees only the rows of its actor ------------------------------------
    let actor = repo.as_actor(Actor::user(2));
    let scoped = actor
        .query::<Sale>()
        .unwrap()
        .group_sum(Sale::METHOD, Sale::AMOUNT)
        .await
        .unwrap();
    assert_eq!(
        pairs(scoped),
        [s("card", "0.05"), s("cash", "-1.25"), s("voucher", "1.00")]
    );
}
