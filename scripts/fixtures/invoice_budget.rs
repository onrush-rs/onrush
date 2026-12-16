//! Run inside the generated app. Keep setup outside the measured requests.
use invoice_bench::forms::invoice::{Invoice, InvoiceLine};
use onrush::prelude::*;
use onrush_test::{TestClient, count_queries};

#[tokio::test]
async fn invoice_workflow() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let app = Onrush::new(Config::for_test(), repo.clone())
        .templates("templates")
        .startup()
        .await?;
    let state = app.state().clone();
    let router = PolicyRouter::browser(invoice_bench::routes(), state.clone());
    let client = TestClient::from_final(app.final_router(router).await?, state);
    let user = Uuid::from_u128(1);
    client.log_in(user);
    client.get("/invoices/new").await.assert_status(200);
    let form = [
        ("_intent", "save"),
        ("title", "Trip"),
        ("lines[0][category]", "Travel"),
        ("lines[0][item]", "Train"),
        ("lines[0][qty]", "2"),
        ("lines[1][category]", "Office"),
        ("lines[1][item]", "Pens"),
        ("lines[1][qty]", "4"),
    ];
    let (response, create) = count_queries(client.post_form("/invoices", &form)).await;
    response.assert_status(303);
    let db = repo.as_actor(Actor::user(user));
    let invoice = db.list::<Invoice>().await?.remove(0);
    let (page, edit) = count_queries(client.get(&format!("/invoices/{}/edit", invoice.id))).await;
    page.assert_status(200)
        .assert_text_contains("Trip")
        .assert_text_contains("Pens");
    // Make a single page much smaller than the set being ranked.
    for n in 0..24 {
        db.create_with(Changeset::new().put(Invoice::TITLE, format!("Draft {n}")))
            .await?;
    }
    let (rows, rank) = count_queries(
        db.order_by_sum(Invoice::LINES, InvoiceLine::QTY, SortDir::Desc)
            .limit(5)
            .all(),
    )
    .await;
    let rows = rows?;
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].id, invoice.id);
    assert!(create > 0 && edit > 0 && rank > 0, "missing query spans");
    println!("invoice_queries create={create} edit={edit} rank={rank}");
    Ok(())
}
