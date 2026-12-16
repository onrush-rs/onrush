//! Run with `cargo run -p blog --example purchasing`. Only the report CSV
//! goes to stdout so you can redirect it to a file. All data is synthetic.
use onrush::{
    alerts::{Alerts, Metric},
    data::{Dataset, Kind},
    mcp::{Mcp, McpCtx, mcp_tool},
    operations::Dashboard,
    prelude::*,
};
use onrush_test::{TestClient, assert_queries};
use serde_json::{Value, json};

onrush::routes! {
    get "/reports/spend" => spend;
    get "/operations" => operations;
}

#[onrush::resource(id = i64)]
struct Buyer {
    #[rush(label)]
    name: String,
    #[rush(readonly)]
    operator: bool,
}

#[onrush::resource]
#[rush(validate = price_line)]
struct Purchase {
    #[rush(actor)]
    buyer_id: i64,
    #[rush(required)]
    supplier: String,
    #[rush(required)]
    month: String,
    #[rush(required, min = 1)]
    units: i64,
    #[rush(required, min = 0)]
    unit_cents: i64,
    #[rush(readonly)]
    amount_cents: i64,
}

// Recalculate from the merged changeset on every write, including a partial edit.
fn price_line(cs: Changeset<Purchase>) -> Changeset<Purchase> {
    let (Some(qty), Some(price)) = (cs.get(Purchase::UNITS), cs.get(Purchase::UNIT_CENTS)) else {
        return cs;
    };
    match qty.checked_mul(price) {
        Some(amount) => cs.put(Purchase::AMOUNT_CENTS, amount),
        None => cs.add_error(Purchase::UNITS, "The line total is too large."),
    }
}

async fn by_supplier(db: ActorRepo<'_>, month: String) -> Result<Dataset> {
    let month: BusinessMonth = month.parse()?;
    let groups = db
        .report(Purchase::SUPPLIER)?
        .filter(Purchase::MONTH.eq(month.to_string()))?
        .order_by_total(SortDir::Desc)
        .sum(Purchase::AMOUNT_CENTS)
        .await?;
    let mut data = Dataset::new(
        format!("Purchases in {month}"),
        [
            ("Supplier", Kind::Text),
            ("Lines", Kind::Int),
            ("Cents", Kind::Int),
        ],
    )?;
    // Only this app knows that the last column adds up to a price.
    let mut cents = 0_i64;
    for group in groups {
        let lines = i64::try_from(group.count).map_err(Error::internal)?;
        cents = cents
            .checked_add(group.total.unwrap_or_default())
            .ok_or_else(|| Error::internal("purchase total overflow"))?;
        data.push([group.key.into(), lines.into(), group.total.into()])?;
    }
    data.summary = Some(format!("{cents} cents"));
    Ok(data)
}

async fn operations(conn: Conn) -> Result<Response> {
    let dashboard = Dashboard::for_role(&conn, "operator").await?;
    let march = by_supplier(dashboard.db(), "2026-03".into()).await?;
    Ok(dashboard.panel(march).render())
}

async fn spend(conn: Conn) -> Result<Response> {
    let month = conn
        .input()
        .single("month")?
        .ok_or_else(|| Error::bad_request("Missing month"))?;
    by_supplier(conn.as_actor().await, month.into())
        .await?
        .respond(&conn)
}

/// Show the caller's purchases by supplier for one month (YYYY-MM). Amounts are cents.
#[mcp_tool(read_only, read)]
async fn supplier_spend(ctx: McpCtx, month: String) -> Result<Dataset> {
    by_supplier(ctx.repo().as_actor(ctx.actor()), month).await
}

async fn agent(client: &TestClient) -> Value {
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "_meta":onrush::mcp::request_meta(),"name":"supplier_spend","arguments":{"month":"2026-03"}
    }});
    let headers = onrush::mcp::standard_headers(&body);
    let mut refs = vec![("content-type", "application/json")];
    refs.extend(headers.iter().map(|(key, value)| (*key, value.as_str())));
    client
        .request("POST", "/mcp", &refs, body.to_string())
        .await
        .json()
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .actor_model::<Buyer>()
        .claims_from::<Buyer>(|buyer| {
            if buyer.operator {
                Claims::roles(["operator"])
            } else {
                Claims::none()
            }
        })
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let app = Onrush::new(Config::for_test(), repo.clone())
        .alerts(
            Alerts::new("Purchasing")
                .above(Metric::ErrorPercent, 5.0)
                .above(Metric::MeanLatencyMs, 350.0),
        )?
        .startup()
        .await?;
    let state = app.state().clone();
    let mcp = Mcp::new("purchasing").tool(supplier_spend).routes("/mcp");
    let router = PolicyRouter::browser(routes(), state.clone())
        .merge(PolicyRouter::independently_authenticated(mcp));
    let client = TestClient::from_final(app.final_router(router).await?, state);

    let buyer = |name: &str| Changeset::new().put(Buyer::NAME, name);
    let alice = repo
        .create_with(buyer("Alice").put(Buyer::OPERATOR, true))
        .await?
        .id;
    let bob = repo.create_with(buyer("Bob")).await?.id;
    for (buyer, month, name, qty, cents) in [
        (alice, "2026-03", "North", 2_i64, 425_i64),
        (alice, "2026-03", "North", 1, 150),
        (alice, "2026-03", "South", 3, 250),
        (alice, "2026-04", "April", 1, 9000),
        (bob, "2026-03", "Other buyer", 1, 7000),
    ] {
        repo.as_actor(Actor::user(buyer))
            .create_with(
                Changeset::new()
                    .put(Purchase::MONTH, month)
                    .put(Purchase::SUPPLIER, name)
                    .put(Purchase::UNITS, qty)
                    .put(Purchase::UNIT_CENTS, cents),
            )
            .await?;
    }
    // Rank only the suppliers this buyer can see. Keep stdout a clean CSV.
    #[cfg(feature = "duckdb-linked")]
    {
        let march = by_supplier(repo.as_actor(Actor::user(alice)), "2026-03".into()).await?;
        let ranked = onrush::analytics::query(
            &march,
            "SELECT Supplier, rank() OVER (ORDER BY Cents DESC) AS position,
                    sum(Cents) OVER (ORDER BY Cents DESC, Supplier) AS running_cents
             FROM dataset ORDER BY position, Supplier",
        )
        .await?;
        assert_eq!(ranked.rows().len(), 2);
        assert_eq!(ranked.rows()[1][2], "1750");
        eprintln!("{}", serde_json::to_string_pretty(&ranked).unwrap());
    }
    let path = "/reports/spend?month=2026-03";
    client.get(path).await.assert_status(401);
    client.get("/operations").await.assert_status(401);
    assert_eq!(agent(&client).await["result"]["isError"], true);
    client.log_in(alice);
    // One query resolves the role and one groups this buyer's purchases.
    assert_queries(
        1,
        by_supplier(repo.as_actor(Actor::user(alice)), "2026-03".into()),
    )
    .await?;
    assert_queries(2, client.get(path))
        .await
        .assert_ok()
        .assert_text_contains("1750")
        .assert_text_contains("month=2026-03&amp;format=csv");
    let json = client.get(&format!("{path}&format=json")).await.json();
    assert_eq!(json["summary"], "1750 cents");
    let response = agent(&client).await;
    assert_eq!(response["result"]["structuredContent"], json, "{response}");
    let other = client.new_browser();
    other.log_in(bob);
    assert_eq!(
        agent(&other).await["result"]["structuredContent"]["summary"],
        "7000 cents"
    );
    other.get("/operations").await.assert_status(403);
    let overview = client.get("/operations").await;
    overview
        .assert_ok()
        .assert_text_contains("1750")
        .assert_text_contains("North");
    assert!(!overview.text().contains("Other buyer"));
    assert_eq!(overview.header("cache-control"), Some("private, no-store"));
    repo.update_with(alice, Changeset::new().put(Buyer::OPERATOR, false))
        .await?;
    client.get("/operations").await.assert_status(403);
    let csv = client.get(&format!("{path}&format=csv")).await;
    assert_eq!(csv.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        csv.text(),
        "Supplier,Lines,Cents\r\nNorth,2,1000\r\nSouth,1,750\r\n"
    );
    print!("{}", csv.text());
    Ok(())
}
