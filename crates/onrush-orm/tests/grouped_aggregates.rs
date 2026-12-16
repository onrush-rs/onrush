//! `group_sum`/`group_avg`/`group_min`/`group_max` and the exact text of `Decimal` aggregates on
//! SQLite. The cases live in `common/agg_decimal_cases.rs`; `postgres.rs` runs them too.

#[path = "common/agg_decimal_cases.rs"]
mod agg_decimal_cases;

use agg_decimal_cases::Sale;
use onrush_orm::{Repo, toasty};

#[tokio::test]
async fn grouped_and_decimal_aggregates_on_sqlite() {
    let repo = Repo::builder()
        .register::<Sale>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    agg_decimal_cases::exercise(&repo).await;
}

/// A `Decimal` text that another tool wrote as `1e5` is not a plain decimal. The chunk sums would
/// read it as a wrong number, so a grouped `sum` or `avg` refuses to answer, like the scalar one.
#[tokio::test]
async fn a_grouped_sum_over_a_malformed_stored_text_is_an_error() {
    let repo = Repo::builder()
        .register::<Sale>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let shop = onrush_orm::uuid::Uuid::now_v7();
    for method in ["card", "cash"] {
        agg_decimal_cases::add(&repo, shop, 1, method, None, "1.00", Some("1"), 1, None).await;
    }
    let ok = repo
        .query::<Sale>()
        .group_sum(Sale::METHOD, Sale::PLAIN)
        .await
        .unwrap();
    assert_eq!(ok.len(), 2);
    for bad in ["1e5", "+5", " 5"] {
        {
            let mut conn = repo.db().connection().await.unwrap();
            let sql = format!("UPDATE agg_sales SET plain = '{bad}' WHERE method = 'cash'");
            toasty::sql::statement(sql.as_str())
                .exec(&mut conn)
                .await
                .unwrap();
        }
        let err = repo
            .query::<Sale>()
            .group_sum(Sale::METHOD, Sale::PLAIN)
            .await
            .expect_err(bad);
        assert!(
            err.to_string().contains("not a plain decimal"),
            "{bad}: {err}"
        );
        let err = repo
            .query::<Sale>()
            .group_avg(Sale::METHOD, Sale::PLAIN)
            .await
            .expect_err(bad);
        assert!(
            err.to_string().contains("not a plain decimal"),
            "{bad}: {err}"
        );
    }
}
