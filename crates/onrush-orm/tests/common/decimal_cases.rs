//! The exact-`Decimal` column cases, shared by the SQLite test (`decimal.rs`) and the
//! PostgreSQL lane (`postgres.rs`), so both backends run the same write and read
//! assertions, query block included (ADR 0012). PostgreSQL runs every comparison, order and
//! aggregate on a native `numeric`. SQLite stores a decimal as TEXT and runs the same ones
//! through the exact key expressions of `decimal_text`, so the answers must match.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::str::FromStr;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Decimal, Error, FieldType, Repo, Resource, SortDir, Value, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "dec_items"]
pub struct DecItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(required, min = 0, max = 1000000)]
    pub price: Decimal,
    pub rate: Option<Decimal>,
}

pub fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn make(repo: &Repo, name: &str, price: &str) -> DecItem {
    repo.create::<DecItem>(&params(&[("name", name), ("price", price)]))
        .await
        .unwrap_or_else(|e| panic!("create {name} {price}: {e}"))
}

fn names(rows: &[DecItem]) -> Vec<&str> {
    rows.iter().map(|r| r.name.as_str()).collect()
}

fn invalid(err: Error) -> onrush_orm::ValidationErrors {
    match err {
        Error::Validation(v) => v,
        other => panic!("expected a validation error, got {other}"),
    }
}

/// The schema reports the new kind, and a decimal is a string in JSON.
pub fn schema_cases() {
    let schema = DecItem::resource_schema();
    let kind = |n: &str| {
        schema
            .fields
            .iter()
            .find(|f| f.name == n)
            .map(|f| f.field_type)
    };
    assert_eq!(kind("price"), Some(FieldType::Numeric));
    assert_eq!(kind("rate"), Some(FieldType::Numeric));
    let queryable = schema
        .queryable_fields
        .iter()
        .find(|f| f.name == "price")
        .map(|f| f.field_type);
    assert_eq!(queryable, Some(FieldType::Numeric));
}

/// Create, read, update and the cast errors. `repo` has `DecItem` registered, table empty.
pub async fn exercise_writes(repo: &Repo) {
    // Scale is kept exactly, a negative and a 28-place value round trip.
    let a = make(repo, "a", "19.99").await;
    assert_eq!(a.price, dec("19.99"));
    assert_eq!(a.price.to_string(), "19.99");
    assert_eq!(a.rate, None);
    let b = make(repo, "b", " 1.50 ").await;
    assert_eq!(b.price.to_string(), "1.50", "trailing zero scale is kept");
    let created: DecItem = repo
        .create::<DecItem>(&params(&[
            ("name", "c"),
            ("price", "7"),
            ("rate", "-0.0000000000000000000000000001"),
        ]))
        .await
        .unwrap();
    assert_eq!(created.rate, Some(dec("-0.0000000000000000000000000001")));
    let fetched = repo.fetch::<DecItem>(created.id).await.unwrap().unwrap();
    assert_eq!(
        fetched.rate.unwrap().to_string(),
        "-0.0000000000000000000000000001"
    );
    assert_eq!(fetched.price.to_string(), "7");

    // A large value: 28 digits of integer part.
    let big = make(repo, "big", "1000000").await;
    let huge = repo
        .create_with::<DecItem>(
            Changeset::new()
                .put(DecItem::NAME, "huge")
                .put(DecItem::PRICE, dec("79228162514264337593543950335")),
        )
        .await;
    // `max = 1000000` is enforced on a server `put` too.
    assert!(
        matches!(huge, Err(Error::Validation(_))),
        "put respects max"
    );
    assert_eq!(big.price, dec("1000000"));
    let wide = repo
        .create_with::<DecItem>(
            Changeset::new()
                .put(DecItem::NAME, "wide")
                .put(DecItem::PRICE, dec("1.0000000000000000000000000001"))
                .put(DecItem::RATE, dec("79228162514264337593543950335")),
        )
        .await
        .unwrap();
    let wide = repo.fetch::<DecItem>(wide.id).await.unwrap().unwrap();
    assert_eq!(wide.price.to_string(), "1.0000000000000000000000000001");
    assert_eq!(
        wide.rate.unwrap().to_string(),
        "79228162514264337593543950335"
    );

    // Serialized as a JSON string, never a number.
    let json = serde_json::to_value(&a).unwrap();
    assert_eq!(json["price"], serde_json::json!("19.99"));
    assert_eq!(json["rate"], serde_json::Value::Null);

    // Update: partial, a blank nullable clears, the scale follows the new text.
    let updated = repo
        .update::<DecItem>(a.id, &params(&[("price", "20.500"), ("rate", "")]))
        .await
        .unwrap();
    assert_eq!(updated.price.to_string(), "20.500");
    let kept = repo
        .update::<DecItem>(a.id, &params(&[("name", "a2")]))
        .await
        .unwrap();
    assert_eq!(
        kept.price.to_string(),
        "20.500",
        "an absent field keeps its value"
    );

    // A typed `put` takes a Decimal.
    let put = repo
        .update_with::<DecItem>(a.id, Changeset::new().put(DecItem::PRICE, dec("3.14159")))
        .await
        .unwrap();
    assert_eq!(put.price, dec("3.14159"));

    // Cast errors are keyed field errors, never a raw 400.
    for bad in [
        "abc", "1e3", "1.2.3", "NaN", "--1", ".", "1,5", "0x10", "1 000",
    ] {
        let errors = invalid(
            repo.create::<DecItem>(&params(&[("name", "x"), ("price", bad)]))
                .await
                .unwrap_err(),
        );
        assert_eq!(
            errors.get("price").unwrap(),
            &["is not a valid decimal number".to_string()],
            "input {bad:?}"
        );
    }
    // More digits than a Decimal holds is refused, never rounded.
    let errors = invalid(
        repo.create::<DecItem>(&params(&[
            ("name", "x"),
            ("price", "1.00000000000000000000000000001"), // 29 decimal places
        ]))
        .await
        .unwrap_err(),
    );
    assert!(errors.get("price").is_some());
    // Bounds use the exact value.
    let errors = invalid(
        repo.create::<DecItem>(&params(&[("name", "x"), ("price", "-0.01")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(
        errors.get("price").unwrap(),
        &["must be greater than or equal to 0".to_string()]
    );
    let errors = invalid(
        repo.create::<DecItem>(&params(&[("name", "x"), ("price", "1000000.01")]))
            .await
            .unwrap_err(),
    );
    assert_eq!(
        errors.get("price").unwrap(),
        &["must be less than or equal to 1000000".to_string()]
    );
    // `required` owns blankness.
    let errors = invalid(
        repo.create::<DecItem>(&params(&[("name", "x"), ("price", "")]))
            .await
            .unwrap_err(),
    );
    assert!(errors.get("price").is_some());

    // A float is never stored: it would carry its own rounding error.
    let err = repo
        .create_with::<DecItem>(
            // A float for a `Decimal` column does not fit the typed `put`: the raw changeset
            // carries it to the write path, which must refuse it.
            Changeset::from_raw(
                onrush_orm::RawChangeset::new()
                    .put("name", "f")
                    .put("price", Value::Float(0.1)),
            ),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("never an f64"),
        "a float is refused by name: {err}"
    );
}

/// Reads that never compare a decimal work on both backends.
pub async fn exercise_plain_reads(repo: &Repo) {
    let all = repo.list::<DecItem>().await.unwrap();
    assert!(all.len() >= 3);
    assert_eq!(repo.count::<DecItem>().await.unwrap(), all.len() as u64);
    // `IS NULL` is a plain nullable test and runs on both.
    let without_rate = repo
        .query::<DecItem>()
        .filter(DecItem::RATE.is_null())
        .all()
        .await
        .unwrap();
    assert!(!without_rate.is_empty());
    let with_rate = repo
        .query::<DecItem>()
        .filter(DecItem::RATE.is_not_null())
        .count()
        .await
        .unwrap();
    assert!(with_rate >= 1);
    // Filtering on a text column and ordering by one is unaffected.
    let _ = repo
        .query::<DecItem>()
        .filter(DecItem::NAME.eq("b"))
        .order_by(DecItem::NAME, SortDir::Asc)
        .all()
        .await
        .unwrap();
}

/// Comparisons, order and aggregates on a `Decimal`, the same answers on both backends. `repo` is
/// empty.
pub async fn exercise_queries(repo: &Repo) {
    for (n, p) in [
        ("a", "1.50"),
        ("b", "10"),
        ("c", "2.5"),
        ("d", "1.5"),
        ("e", "0.25"),
    ] {
        make(repo, n, p).await;
    }
    let q = |f: onrush_orm::Filter<DecItem>| async move {
        let rows = repo
            .query::<DecItem>()
            .filter(f)
            .order_by(DecItem::NAME, SortDir::Asc)
            .all()
            .await
            .unwrap();
        rows.into_iter().map(|r| r.name).collect::<Vec<_>>()
    };
    // 1.5 equals 1.50 as a number, not as text.
    assert_eq!(q(DecItem::PRICE.eq(dec("1.5"))).await, ["a", "d"]);
    assert_eq!(q(DecItem::PRICE.eq(dec("1.500"))).await, ["a", "d"]);
    assert_eq!(q(DecItem::PRICE.ne(dec("1.5"))).await, ["b", "c", "e"]);
    // 10 sorts after 2.5 (text order would put "10" first).
    assert_eq!(q(DecItem::PRICE.gt(dec("2"))).await, ["b", "c"]);
    assert_eq!(q(DecItem::PRICE.ge(dec("2.5"))).await, ["b", "c"]);
    assert_eq!(q(DecItem::PRICE.lt(dec("1.5"))).await, ["e"]);
    assert_eq!(q(DecItem::PRICE.le(dec("1.5"))).await, ["a", "d", "e"]);
    assert_eq!(
        q(DecItem::PRICE.gt(2)).await,
        ["b", "c"],
        "an i64 bound works too"
    );
    assert_eq!(
        q(DecItem::PRICE.is_in([dec("10"), dec("0.250")])).await,
        ["b", "e"]
    );
    assert_eq!(
        q(DecItem::PRICE.is_not_in([dec("10"), dec("0.25")])).await,
        ["a", "c", "d"]
    );
    let asc = repo
        .query::<DecItem>()
        .order_by(DecItem::PRICE, SortDir::Asc)
        .order_by(DecItem::NAME, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(names(&asc), ["e", "a", "d", "c", "b"]);
    let desc = repo
        .query::<DecItem>()
        .order_by(DecItem::PRICE, SortDir::Desc)
        .order_by(DecItem::NAME, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(names(&desc), ["b", "c", "a", "d", "e"]);

    let sum = repo.query::<DecItem>().sum(DecItem::PRICE).await.unwrap();
    assert_eq!(sum, Some(dec("15.75")));
    let avg = repo.query::<DecItem>().avg(DecItem::PRICE).await.unwrap();
    assert_eq!(avg, Some(dec("3.15")));
    let min = repo.query::<DecItem>().min(DecItem::PRICE).await.unwrap();
    assert_eq!(min, Some(dec("0.25")));
    let max = repo.query::<DecItem>().max(DecItem::PRICE).await.unwrap();
    assert_eq!(max, Some(dec("10")));
    // No row, no sum; a nullable column that is all NULL has none either.
    let none = repo
        .query::<DecItem>()
        .filter(DecItem::NAME.eq("zzz"))
        .sum(DecItem::PRICE)
        .await
        .unwrap();
    assert_eq!(none, None);
    assert_eq!(
        repo.query::<DecItem>().sum(DecItem::RATE).await.unwrap(),
        None
    );

    // A bulk update binds a decimal natively, and a bulk filter compares numerically.
    let n = repo
        .query::<DecItem>()
        .filter(DecItem::PRICE.lt(dec("2")))
        .update_all(Changeset::new().put(DecItem::RATE, dec("0.5")))
        .await
        .unwrap();
    assert_eq!(n, 3);
    assert_eq!(q(DecItem::RATE.eq(dec("0.50"))).await, ["a", "d", "e"]);
    let gone = repo
        .query::<DecItem>()
        .filter(DecItem::PRICE.ge(dec("10")))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(gone, 1);
}

/// The same query answers as a Rust oracle, over negatives, mixed scales and values far past an
/// `i64`, with windows, `paginate`, `count` and the aggregates. `repo` is empty. The oracle
/// compares `Decimal`s, so SQLite (text) and PostgreSQL (`numeric`) must both match it.
pub async fn exercise_query_edges(repo: &Repo) {
    use onrush_orm::{Filter, ListQuery};
    let values = [
        "-79228162514264337593543950335",
        "-1000.5",
        "-10",
        "-2",
        "-1.50",
        "-0.0000000000000000000000000001",
        "0",
        "0.0000000000000000000000000001",
        "0.05",
        "1.5",
        "2",
        "10",
        "99999999999999.99",
        "79228162514264337593543950335",
    ];
    for (i, v) in values.iter().enumerate() {
        repo.create_with::<DecItem>(
            Changeset::new()
                .put(DecItem::NAME, format!("n{i:02}"))
                .put(DecItem::PRICE, dec("1"))
                .put(DecItem::RATE, dec(v)),
        )
        .await
        .unwrap();
    }
    // A scale never changes a comparison: `1.5` is `1.50`, `0` is `0.00`.
    repo.create_with::<DecItem>(
        Changeset::new()
            .put(DecItem::NAME, "scaled")
            .put(DecItem::PRICE, dec("1"))
            .put(DecItem::RATE, dec("1.500")),
    )
    .await
    .unwrap();
    let mut all: Vec<(String, Decimal)> = values
        .iter()
        .enumerate()
        .map(|(i, v)| (format!("n{i:02}"), dec(v)))
        .collect();
    all.push(("scaled".into(), dec("1.500")));
    let oracle = |keep: &dyn Fn(&Decimal) -> bool| -> Vec<String> {
        let mut rows: Vec<_> = all.iter().filter(|(_, d)| keep(d)).collect();
        rows.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        rows.into_iter().map(|(n, _)| n.clone()).collect()
    };
    let run = |f: Filter<DecItem>| async move {
        repo.query::<DecItem>()
            .filter(f)
            .order_by(DecItem::RATE, SortDir::Asc)
            .order_by(DecItem::NAME, SortDir::Asc)
            .all()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect::<Vec<_>>()
    };
    for t in [
        "0",
        "1.5",
        "1.50",
        "-1.5",
        "2",
        "-0.00000000000000000000000000005",
        "100",
        "-100",
        "99999999999999.99",
        "79228162514264337593543950335",
        "-79228162514264337593543950335",
    ] {
        let t = dec(t);
        assert_eq!(
            run(DecItem::RATE.eq(t)).await,
            oracle(&|d| *d == t),
            "eq {t}"
        );
        assert_eq!(
            run(DecItem::RATE.ne(t)).await,
            oracle(&|d| *d != t),
            "ne {t}"
        );
        assert_eq!(
            run(DecItem::RATE.gt(t)).await,
            oracle(&|d| *d > t),
            "gt {t}"
        );
        assert_eq!(
            run(DecItem::RATE.ge(t)).await,
            oracle(&|d| *d >= t),
            "ge {t}"
        );
        assert_eq!(
            run(DecItem::RATE.lt(t)).await,
            oracle(&|d| *d < t),
            "lt {t}"
        );
        assert_eq!(
            run(DecItem::RATE.le(t)).await,
            oracle(&|d| *d <= t),
            "le {t}"
        );
        assert_eq!(
            repo.query::<DecItem>()
                .filter(DecItem::RATE.ge(t))
                .count()
                .await
                .unwrap() as usize,
            oracle(&|d| *d >= t).len(),
            "count ge {t}"
        );
    }
    // The whole table in both directions, and a combined filter.
    assert_eq!(run(DecItem::NAME.like("%")).await, oracle(&|_| true));
    let desc: Vec<String> = repo
        .query::<DecItem>()
        .order_by(DecItem::RATE, SortDir::Desc)
        .order_by(DecItem::NAME, SortDir::Desc)
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    let mut want = oracle(&|_| true);
    want.reverse();
    assert_eq!(desc, want);
    assert_eq!(
        run(DecItem::RATE.gt(dec("-3")).and(DecItem::RATE.lt(dec("2")))).await,
        oracle(&|d| *d > dec("-3") && *d < dec("2"))
    );
    assert_eq!(
        run(DecItem::RATE.lt(dec("-5")).or(DecItem::RATE.gt(dec("50")))).await,
        oracle(&|d| *d < dec("-5") || *d > dec("50"))
    );
    assert_eq!(
        run(DecItem::RATE.is_in([dec("1.50"), dec("-10"), dec("77")])).await,
        oracle(&|d| *d == dec("1.5") || *d == dec("-10"))
    );
    assert_eq!(
        run(DecItem::RATE.is_not_in([dec("1.5"), dec("0")])).await,
        oracle(&|d| *d != dec("1.5") && !d.is_zero())
    );

    // Windows and pages over a sorted decimal.
    let sorted = oracle(&|_| true);
    let window = repo
        .query::<DecItem>()
        .order_by(DecItem::RATE, SortDir::Asc)
        .order_by(DecItem::NAME, SortDir::Asc)
        .limit(4)
        .offset(3)
        .all()
        .await
        .unwrap();
    assert_eq!(names(&window), sorted[3..7]);
    let first = repo
        .query::<DecItem>()
        .order_by(DecItem::RATE, SortDir::Desc)
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.name, "n13");
    let page = repo
        .query::<DecItem>()
        .filter(DecItem::RATE.gt(dec("-3")))
        .order_by(DecItem::RATE, SortDir::Asc)
        .paginate(2, 3)
        .await
        .unwrap();
    let kept = oracle(&|d| *d > dec("-3"));
    assert_eq!(page.total as usize, kept.len());
    assert_eq!(names(&page.items), kept[3..6]);

    // A client list (`filter[rate]=…&sort=-rate`) answers the same.
    let params: BTreeMap<String, String> = [("filter[rate]", "1.5"), ("sort", "-rate")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let list = ListQuery::parse::<DecItem>(&params, 10, 100).unwrap();
    let page = list
        .apply(repo.query::<DecItem>())
        .paginate(1, 10)
        .await
        .unwrap();
    assert_eq!(page.total, 2);

    // Aggregates are exact, whatever the scale.
    let small: Decimal = all
        .iter()
        .filter(|(n, _)| n != "n00" && n != "n13")
        .map(|(_, d)| *d)
        .sum();
    let in_range = || {
        DecItem::RATE
            .gt(dec("-79228162514264337593543950335"))
            .and(DecItem::RATE.lt(dec("79228162514264337593543950335")))
    };
    let sum = repo
        .query::<DecItem>()
        .filter(in_range())
        .sum(DecItem::RATE)
        .await
        .unwrap();
    assert_eq!(sum, Some(small));
    let count = Decimal::from(all.len() as i64 - 2);
    let avg = repo
        .query::<DecItem>()
        .filter(in_range())
        .avg(DecItem::RATE)
        .await
        .unwrap();
    let want_avg = small / count;
    let got_avg = avg.unwrap();
    assert!(
        (got_avg - want_avg).abs() < dec("0.000001"),
        "{got_avg} vs {want_avg}"
    );
    assert_eq!(
        repo.query::<DecItem>().min(DecItem::RATE).await.unwrap(),
        Some(dec("-79228162514264337593543950335"))
    );
    assert_eq!(
        repo.query::<DecItem>().max(DecItem::RATE).await.unwrap(),
        Some(dec("79228162514264337593543950335"))
    );
    assert_eq!(
        repo.query::<DecItem>()
            .filter(DecItem::RATE.lt(dec("0")))
            .max(DecItem::RATE)
            .await
            .unwrap(),
        Some(dec("-0.0000000000000000000000000001"))
    );
    // The small ones: `-1.5 + 1.5 + 1.500` shares nothing with a float.
    let tenths = repo
        .query::<DecItem>()
        .filter(DecItem::RATE.ge(dec("-2")).and(DecItem::RATE.le(dec("2"))))
        .sum(DecItem::RATE)
        .await
        .unwrap();
    assert_eq!(
        tenths,
        Some(
            all.iter()
                .map(|(_, d)| *d)
                .filter(|d| *d >= dec("-2") && *d <= dec("2"))
                .sum()
        )
    );
    // A bulk write and a bulk destroy compare exactly.
    let n = repo
        .query::<DecItem>()
        .filter(DecItem::RATE.eq(dec("1.5")))
        .update_all(Changeset::new().put(DecItem::PRICE, dec("7")))
        .await
        .unwrap();
    assert_eq!(n, 2);
    let gone = repo
        .query::<DecItem>()
        .filter(DecItem::RATE.lt(dec("-5")))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(gone, 3);
}

/// PostgreSQL: the edges of `numeric` against a 96-bit `Decimal`. A sum past the range is an
/// error that names the value, never a panic in the driver. An average and a stored value with
/// a fraction longer than 28 places round to fit. A negative zero is stored as zero. `repo` is
/// empty.
pub async fn exercise_pg_edges(repo: &Repo) {
    let max = "79228162514264337593543950335";
    for n in ["big1", "big2"] {
        repo.create::<DecItem>(&params(&[("name", n), ("price", "1"), ("rate", max)]))
            .await
            .unwrap();
    }
    let err = repo
        .query::<DecItem>()
        .sum(DecItem::RATE)
        .await
        .expect_err("a sum past the Decimal range is an error");
    assert!(
        err.to_string().contains("158456325028528675187087900670"),
        "{err}"
    );
    // The pool is still usable after the refused decode. An average sums first, so it is the
    // same error on both backends (SQLite sums in chunks and refuses a total past the range).
    let err = repo
        .query::<DecItem>()
        .avg(DecItem::RATE)
        .await
        .expect_err("an average whose sum passes the Decimal range is an error");
    assert!(err.to_string().contains("outside the range"), "{err}");
    assert_eq!(
        repo.query::<DecItem>().count().await.unwrap(),
        2,
        "the pool still works"
    );
    repo.query::<DecItem>().purge_all().await.unwrap();

    for (n, p) in [("x", "1"), ("y", "1"), ("z", "2")] {
        make(repo, n, p).await;
    }
    let avg = repo.query::<DecItem>().avg(DecItem::PRICE).await.unwrap();
    // The exact sum divided by the count in `Decimal`, as on SQLite (not the own scale of `AVG`).
    assert_eq!(avg, Some(dec("1.3333333333333333333333333333")));
    // A row that another tool wrote with more places than a `Decimal` holds reads rounded.
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(
        "UPDATE dec_items SET rate = 0.1234567890123456789012345678901234 WHERE name = 'x'",
    )
    .exec(&mut conn)
    .await
    .unwrap();
    drop(conn);
    let x = repo
        .query::<DecItem>()
        .filter(DecItem::NAME.eq("x"))
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(x.rate, Some(dec("0.1234567890123456789012345679")));
    exercise_negative_zero(repo).await;
    // The driver reads a zero back without its scale: `0.00` is `0` (any other value keeps
    // its scale, see `exercise_writes`). SQLite keeps `0.00`. The resources chapter says so.
    let zero = repo
        .create_with::<DecItem>(
            Changeset::new()
                .put(DecItem::NAME, "zero")
                .put(DecItem::PRICE, dec("0.00")),
        )
        .await
        .unwrap();
    let zero = repo.fetch::<DecItem>(zero.id).await.unwrap().unwrap();
    assert_eq!(zero.price.to_string(), "0");
}

/// A negative zero reads back as zero on both backends: `numeric` has no sign on zero, and
/// SQLite parses its text back the same way.
pub async fn exercise_negative_zero(repo: &Repo) {
    let nz = repo
        .create_with::<DecItem>(
            Changeset::new()
                .put(DecItem::NAME, "nz")
                .put(DecItem::PRICE, dec("-0.00")),
        )
        .await
        .unwrap();
    let nz = repo.fetch::<DecItem>(nz.id).await.unwrap().unwrap();
    assert!(nz.price.is_zero(), "{}", nz.price);
    assert!(!nz.price.is_sign_negative(), "{}", nz.price);
}
