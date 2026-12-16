//! Exact `Decimal` columns on SQLite. The cases live in `common/decimal_cases.rs` so the
//! PostgreSQL lane (`postgres.rs`) runs the same write assertions.

#[path = "common/decimal_cases.rs"]
mod decimal_cases;

use decimal_cases::DecItem;
use onrush_orm::Repo;

#[tokio::test]
async fn decimal_columns_on_sqlite() {
    decimal_cases::schema_cases();
    let repo = Repo::builder()
        .register::<DecItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.check_schema().await.expect("catalog probe passes");
    decimal_cases::exercise_writes(&repo).await;
    decimal_cases::exercise_plain_reads(&repo).await;
    decimal_cases::exercise_negative_zero(&repo).await;
    repo.query::<DecItem>().purge_all().await.unwrap();
    decimal_cases::exercise_queries(&repo).await;
    repo.query::<DecItem>().purge_all().await.unwrap();
    decimal_cases::exercise_query_edges(&repo).await;
}

mod hidden {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Decimal, Resource, toasty};

    /// `Decimal` columns that the schema does not list: `private` and `skip`.
    #[derive(Clone, toasty::Model, Resource)]
    #[table = "dec_hidden"]
    pub struct DecHidden {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
        #[rush(private)]
        pub cost: Option<Decimal>,
        #[rush(skip)]
        pub margin: Option<Decimal>,
    }

    /// A composite `#[unique]` over a `Decimal`.
    #[derive(Clone, toasty::Model, Resource)]
    #[table = "dec_unique"]
    #[unique(name, price)]
    pub struct DecUnique {
        #[key]
        #[auto]
        pub id: Uuid,
        pub name: String,
        pub price: Decimal,
    }
}

/// A filter or a sort on a `private` or `skip` decimal runs too: app code can name those
/// columns, and the exact SQL path resolves them by model, not by schema listing.
#[tokio::test]
async fn a_hidden_decimal_column_compares_exactly() {
    use hidden::DecHidden;
    use onrush_orm::{Changeset, SortDir};
    let repo = Repo::builder()
        .register::<DecHidden>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for (name, cost) in [("a", "1.50"), ("b", "10"), ("c", "2.5")] {
        repo.create_with::<DecHidden>(
            Changeset::new()
                .put(DecHidden::NAME, name)
                .put(DecHidden::COST, decimal_cases::dec(cost)),
        )
        .await
        .unwrap();
    }
    let q = || repo.query::<DecHidden>();
    let names = |rows: Vec<DecHidden>| rows.into_iter().map(|r| r.name).collect::<Vec<_>>();
    assert_eq!(
        names(
            q().filter(DecHidden::COST.eq(decimal_cases::dec("1.5")))
                .all()
                .await
                .unwrap()
        ),
        ["a"]
    );
    assert_eq!(
        names(
            q().order_by(DecHidden::COST, SortDir::Desc)
                .all()
                .await
                .unwrap()
        ),
        ["b", "c", "a"]
    );
    // `margin` is `skip`: nothing sets it, so a comparison matches no row and `IS NULL` all.
    assert_eq!(
        q().filter(DecHidden::MARGIN.gt(decimal_cases::dec("1")))
            .count()
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        q().filter(DecHidden::MARGIN.is_null())
            .count()
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        q().sum(DecHidden::COST).await.unwrap(),
        Some(decimal_cases::dec("14"))
    );
}

/// SQLite would compare a `#[unique]` decimal as text (`1.5` beside `1.50`), so the boot
/// refuses it and names the column.
#[tokio::test]
async fn a_unique_decimal_is_refused_at_boot_on_sqlite() {
    let err = Repo::builder()
        .register::<hidden::DecUnique>()
        .connect("sqlite::memory:")
        .await
        .err()
        .expect("a unique decimal must not boot on SQLite");
    let text = err.to_string();
    assert!(
        text.contains("`dec_unique.price`")
            && text.contains("#[unique]")
            && text.contains("SQLite"),
        "{text}"
    );
}

/// The client list parser (JSON `GET`, the MCP list tool) filters and sorts a decimal on SQLite.
#[tokio::test]
async fn a_client_list_on_a_decimal_runs_on_sqlite() {
    use onrush_orm::ListQuery;
    let repo = Repo::builder()
        .register::<DecItem>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    for (name, price) in [("a", "1.50"), ("b", "10"), ("c", "2.5")] {
        repo.create_with::<DecItem>(
            onrush_orm::Changeset::new()
                .put(DecItem::NAME, name)
                .put(DecItem::PRICE, decimal_cases::dec(price)),
        )
        .await
        .unwrap();
    }
    let list = |pairs: &[(&str, &str)]| {
        let params = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ListQuery::parse::<DecItem>(&params, 10, 100).unwrap()
    };
    let names = |page: onrush_orm::query::Page<DecItem>| {
        page.items.into_iter().map(|r| r.name).collect::<Vec<_>>()
    };
    let by_price_desc = list(&[("sort", "-price")]);
    let page = by_price_desc
        .apply(repo.query::<DecItem>())
        .paginate(1, 10)
        .await
        .unwrap();
    assert_eq!(names(page), ["b", "c", "a"]);
    let exact = list(&[("filter[price]", "1.5")]);
    let page = exact
        .apply(repo.query::<DecItem>())
        .paginate(1, 10)
        .await
        .unwrap();
    assert_eq!(names(page), ["a"]);
}
