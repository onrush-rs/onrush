//! ADR 0012: on SQLite a query that compares or sorts a `Decimal` runs in two steps (raw SQL
//! picks the keys, Toasty loads the rows). The scope of the query must hold in both steps:
//! the owner rule, a read policy, soft delete and a parent. A dropped scope here leaks the
//! rows of another user.

use std::collections::BTreeMap;
use std::str::FromStr;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Decimal, Filter, Repo, Resource, SortDir, actions, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsc_entries"]
struct Entry {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(required)]
    amount: Decimal,
    shared: bool,
    #[rush(actor)]
    owner_id: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[has_many]
    parts: onrush_orm::HasMany<Part>,
}

#[actions]
impl Entry {
    /// Owners, and everyone for shared entries.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Entry> {
        Filter::owned_by(actor).or(Entry::SHARED.eq(true))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dsc_parts"]
struct Part {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(required)]
    cost: Decimal,
    #[rush(parent)]
    #[index]
    entry_id: Uuid,
    #[belongs_to(key = entry_id, references = id)]
    entry: onrush_orm::BelongsTo<Entry>,
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn entry(repo: &Repo, owner: i64, name: &str, amount: &str) -> Entry {
    repo.as_actor(Actor::user(owner))
        .create::<Entry>(&params(&[("name", name), ("amount", amount)]))
        .await
        .unwrap()
}

fn names(rows: &[Entry]) -> Vec<&str> {
    rows.iter().map(|r| r.name.as_str()).collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Entry>()
        .register::<Part>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn a_decimal_query_keeps_the_owner_policy_and_soft_delete_scope() {
    let repo = setup().await;
    entry(&repo, 1, "one", "1").await;
    entry(&repo, 1, "five", "5.0").await;
    entry(&repo, 1, "ten", "10").await;
    let gone = entry(&repo, 1, "seven-deleted", "7").await;
    assert!(
        repo.as_actor(Actor::user(1))
            .destroy::<Entry>(gone.id)
            .await
            .unwrap()
    );
    entry(&repo, 2, "twenty-foreign", "20").await;
    entry(&repo, 2, "three-foreign", "3").await;
    let shared = entry(&repo, 2, "four-shared", "4.00").await;
    repo.update_with::<Entry>(
        shared.id,
        Entry::changeset(&params(&[])).put(Entry::SHARED, true),
    )
    .await
    .unwrap();

    let me = repo.as_actor(Actor::user(1));
    let filtered = me
        .query::<Entry>()
        .unwrap()
        .filter(Entry::AMOUNT.gt(dec("2")))
        .order_by(Entry::AMOUNT, SortDir::Desc)
        .all()
        .await
        .unwrap();
    assert_eq!(names(&filtered), ["ten", "five", "four-shared"]);

    let sorted = me
        .query::<Entry>()
        .unwrap()
        .order_by(Entry::AMOUNT, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(names(&sorted), ["one", "four-shared", "five", "ten"]);

    let count = me
        .query::<Entry>()
        .unwrap()
        .filter(Entry::AMOUNT.ge(dec("1")))
        .count()
        .await
        .unwrap();
    assert_eq!(count, 4);

    let page = me
        .query::<Entry>()
        .unwrap()
        .filter(Entry::AMOUNT.lt(dec("100")))
        .order_by(Entry::AMOUNT, SortDir::Desc)
        .paginate(1, 2)
        .await
        .unwrap();
    assert_eq!(names(&page.items), ["ten", "five"]);
    assert_eq!(page.total, 4);

    let sum = me
        .query::<Entry>()
        .unwrap()
        .sum(Entry::AMOUNT)
        .await
        .unwrap();
    assert_eq!(sum, Some(dec("20")));
    let max = me
        .query::<Entry>()
        .unwrap()
        .max(Entry::AMOUNT)
        .await
        .unwrap();
    assert_eq!(max, Some(dec("10")));

    // An anonymous actor reads only the shared row, whatever the decimal filter.
    let anon = repo
        .as_actor(Actor::Anonymous)
        .query::<Entry>()
        .unwrap()
        .filter(Entry::AMOUNT.gt(dec("0")))
        .order_by(Entry::AMOUNT, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(names(&anon), ["four-shared"]);
}

#[tokio::test]
async fn a_decimal_query_under_a_parent_reads_only_its_children() {
    let repo = setup().await;
    let mine = entry(&repo, 1, "mine", "1").await;
    let other = entry(&repo, 1, "other", "1").await;
    for (parent, name, cost) in [
        (mine.id, "a", "2.50"),
        (mine.id, "b", "10"),
        (other.id, "c", "5"),
        (other.id, "d", "100"),
    ] {
        repo.as_actor(Actor::user(1))
            .under::<Entry>(parent)
            .await
            .unwrap()
            .create::<Part>(&params(&[("name", name), ("cost", cost)]))
            .await
            .unwrap();
    }
    let under = repo
        .as_actor(Actor::user(1))
        .under::<Entry>(mine.id)
        .await
        .unwrap();
    let rows = under
        .query::<Part>()
        .unwrap()
        .filter(Part::COST.gt(dec("1")))
        .order_by(Part::COST, SortDir::Desc)
        .all()
        .await
        .unwrap();
    let got: Vec<&str> = rows.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(got, ["b", "a"]);
    let _: Uuid = mine.id;
}

/// A row that another tool wrote as `1e5` or `+5` is not a plain decimal. The exact key would
/// read it as a wrong number, so a sum refuses to answer instead of returning a wrong total.
#[tokio::test]
async fn a_sum_over_a_malformed_stored_text_is_an_error() {
    let repo = setup().await;
    let good = entry(&repo, 1, "good", "1.50").await;
    let total = repo.query::<Entry>().sum(Entry::AMOUNT).await.unwrap();
    assert_eq!(total, Some(dec("1.5")));
    for bad in ["1e5", "+5", " 5", "1.2.3", "5-", ""] {
        {
            let mut conn = repo.db().connection().await.unwrap();
            let sql = format!("UPDATE dsc_entries SET amount = '{bad}'");
            toasty::sql::statement(sql.as_str())
                .exec(&mut conn)
                .await
                .unwrap();
        }
        let err = repo
            .query::<Entry>()
            .sum(Entry::AMOUNT)
            .await
            .expect_err(bad);
        assert!(
            err.to_string().contains("not a plain decimal"),
            "{bad}: {err}"
        );
        let err = repo
            .query::<Entry>()
            .avg(Entry::AMOUNT)
            .await
            .expect_err(bad);
        assert!(
            err.to_string().contains("not a plain decimal"),
            "{bad}: {err}"
        );
    }
    let _ = good;
}
