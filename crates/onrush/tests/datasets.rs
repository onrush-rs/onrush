//! The same query serves two viewers, a paged response and a private dashboard.
use onrush::{
    alerts::{Alerts, Metric},
    data::Selection,
    operations::Dashboard,
    prelude::*,
};
use onrush_test::TestClient;

onrush::routes! {
    get "/checks" => checks;
    get "/summary" => summary;
}

#[onrush::resource]
struct Check {
    #[rush(actor)]
    owner: i64,
    host: String,
    latency: i64,
    online: bool,
    #[rush(read_if = restricted)]
    note: String,
}

fn restricted(_: &Actor) -> bool {
    false
}

fn online() -> Selection<'static, Check> {
    Selection::new("Live <hosts>", [Check::HOST.name(), Check::LATENCY.name()])
        .filter(Check::ONLINE.eq(true))
        .order_by(Check::HOST, SortDir::Asc)
}

async fn checks(conn: Conn) -> Result<Response> {
    online()
        .page(&conn.as_actor().await, conn.input())
        .await?
        .respond(&conn)
}

async fn summary(conn: Conn) -> Result<Response> {
    let board = Dashboard::for_viewer(&conn, "My checks").await?;
    let mut data = online().load(&board.db()).await?;
    data.summary = Some("<script>bad()</script>".into());
    Ok(board.panel(data).render())
}

#[tokio::test]
async fn selection_rechecks_visibility_before_each_read() -> Result<()> {
    let repo = Repo::builder()
        .register::<Check>()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let db = repo.as_actor(Actor::user(1));
    let hidden = online().filter(Check::HOST.eq("x").or(Check::NOTE.eq("x")));
    assert!(hidden.load(&db).await.is_err());
    assert!(
        online()
            .order_by(Check::NOTE, SortDir::Asc)
            .load(&db)
            .await
            .is_err()
    );
    for (user, host, latency, up) in [
        (1, "b", 12_i64, true),
        (1, "a", 20, true),
        (1, "c", 1, true),
        (1, "offline", 91, false),
        (2, "private", 30, true),
    ] {
        repo.as_actor(Actor::user(user))
            .create_with(
                Changeset::new()
                    .put(Check::HOST, host)
                    .put(Check::LATENCY, latency)
                    .put(Check::ONLINE, up),
            )
            .await?;
    }
    let query = online();
    assert_eq!(query.load(&db).await?.rows()[0][0], "a");
    let other = query.load(&repo.as_actor(Actor::user(2))).await?;
    assert_eq!(other.csv(), b"host,latency\r\nprivate,30\r\n");
    let app = Onrush::new(Config::for_test(), repo)
        .alerts(Alerts::new("Private service").above(Metric::ErrorPercent, 5.0))?
        .startup()
        .await?;
    let state = app.state().clone();
    let client = TestClient::from_final(
        app.final_router(PolicyRouter::browser(routes(), state.clone()))
            .await?,
        state,
    );
    client.get("/summary").await.assert_status(401);
    client.log_in(1);
    let summary = client.get("/summary").await;
    summary
        .assert_ok()
        .assert_text_contains("<details>")
        .assert_text_contains("Live &lt;hosts&gt;")
        .assert_text_contains("&lt;script&gt;");
    assert!(
        !summary.text().contains("Private service") && !summary.text().contains("Recent changes")
    );
    assert_eq!(summary.header("cache-control"), Some("private, no-store"));
    // Client filters can only narrow the app query, and only on selected fields.
    for query in [
        "sort=online",
        "filter[note]=secret",
        "sort=owner",
        "page=no",
        "filter[latency][gt]=no",
    ] {
        client
            .get(&format!("/checks?{query}"))
            .await
            .assert_status(400);
    }
    let path = "/checks?sort=latency&per_page=1&filter%5Blatency%5D%5Bgt%5D=5";
    let first = client.get(path).await;
    first
        .assert_ok()
        .assert_text_contains("rel=\"next\"")
        .assert_text_contains("=5&amp;page=2");
    let second = client
        .get(&format!("{path}&page=2&format=json"))
        .await
        .json();
    assert_eq!(second["meta"]["total"], 2);
    assert_eq!(second["meta"]["page"], 2);
    assert_eq!(second["rows"][0][0], "a");
    assert_eq!(
        client.get(&format!("{path}&format=csv")).await.text(),
        "host,latency\r\nb,12\r\n"
    );
    Ok(())
}
