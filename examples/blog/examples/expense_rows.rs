//! Run with `cargo run -p blog --example expense_rows`. No sockets or saved data.
use onrush::prelude::*;
use onrush_test::TestClient;

onrush::routes! {
    get "/" => form;
    post "/add" => add;
    post "/check" => check;
}

async fn form(conn: Conn) -> Result<Response> {
    Ok(conn.render("form.html", context! { index => 0 }))
}

async fn add(conn: Conn) -> Result<Response> {
    let index = conn.input().next_row_index("costs")?;
    Ok(conn.fragment("row.html", context! { index }))
}

#[derive(FromParams)]
struct Expense {
    amount: Decimal,
}

async fn check(conn: Conn) -> Result<Response> {
    let result = conn
        .input()
        .typed_rows::<Expense>("costs")
        .and_then(|rows| {
            rows.values().try_fold(Decimal::ZERO, |sum, row| {
                sum.checked_add(row.amount)
                    .ok_or_else(|| Error::invalid("Total is too large."))
            })
        });
    match result {
        Ok(total) => Ok(conn.fragment(
            "message.html",
            context! { message => total, clear => "errors" },
        )),
        Err(Error::Validation(_)) if conn.session().wants_fragment() => Ok(conn.invalid_fragment(
            "#errors",
            "message.html",
            context! { message => conn.t("expense-error"), clear => "total" },
        )),
        Err(error) => Err(error),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo = Repo::builder().connect("sqlite::memory:").await?;
    repo.sync_schema().await?;
    let app = Onrush::new(Config::for_test(), repo)
        .templates(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/expenses"))
        .locales(
            concat!(env!("CARGO_MANIFEST_DIR"), "/examples/expense_locales"),
            "en",
        )
        .startup()
        .await?;
    let state = app.state().clone();
    let router = PolicyRouter::browser(routes(), state.clone());
    let client = TestClient::from_final(app.final_router(router).await?, state);
    client
        .get("/")
        .await
        .assert_ok()
        .assert_text_contains("Add expense");
    client
        .get("/?locale=pl")
        .await
        .assert_ok()
        .assert_text_contains("Dodaj wydatek");
    let hx = client.htmx();
    let two = [("costs[0][amount]", "2"), ("costs[5][amount]", "3")];
    let row = hx.post_form("/add", &two).await;
    row.assert_ok().assert_fragment();
    assert!(row.text().contains("costs[6][amount]"));
    let invalid = hx.post_form("/check", &[("costs[5][amount]", "bad")]).await;
    invalid.assert_status(422);
    assert_eq!(invalid.header("hx-retarget"), Some("#errors"));
    let max = Decimal::MAX.to_string();
    hx.post_form(
        "/check",
        &[
            ("costs[0][amount]", max.as_str()),
            ("costs[1][amount]", "1"),
        ],
    )
    .await
    .assert_status(422);
    let total = hx.post_form("/check", &two).await;
    total.assert_ok().assert_fragment();
    assert!(total.text().contains(">5<"));
    println!("Added row 6, checked a field error and totalled two expenses.");
    Ok(())
}
