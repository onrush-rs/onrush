//! `Idempotency-Key` on the JSON API (ADR 0032): a retried write runs once.
//!
//! The tests run on SQLite. With `TEST_DATABASE_URL` set to a `postgres://` server (and
//! `--features postgres`), `test_config` gives each test a fresh PostgreSQL database, so the
//! same tests run there.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use onrush::json::{IdempotencyConfig, JsonApi};
use onrush::prelude::*;
use onrush::web::authz::{AllowAll, shared};
use onrush::web::idempotency;
use onrush_test::{TestClient, TestResponse, test_config};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// A sale at the till. The owner is the cashier who rang it up.
#[onrush::resource]
struct Sale {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    item: String,
    #[rush(readonly)]
    bumps: i64,
    #[rush(actor)]
    cashier_id: i64,
}

#[onrush::actions]
impl Sale {
    /// Count one more run of this action.
    #[action(many)]
    fn bump(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Sale::BUMPS, self.bumps + 1))
    }

    /// Start a sale with an item.
    #[action(args(Sale::ITEM))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Sale::BUMPS, 0))
    }
}

/// What the slow route does, so a test can hold a request in flight.
#[derive(Default)]
struct Slow {
    entered: Notify,
    release: Notify,
    runs: AtomicUsize,
    /// The next call answers with this status, when it is not 0 (and clears itself).
    fail_once: std::sync::atomic::AtomicU16,
    /// The next call panics (and clears itself).
    panic_once: std::sync::atomic::AtomicBool,
}

/// A signed-in browser and the CSRF token of its session.
struct Till {
    client: TestClient,
    csrf: String,
}

struct Fixture {
    client: TestClient,
    state: AppState,
    slow: Arc<Slow>,
    // The config holds the database guard on PostgreSQL.
    _config: Config,
}

async fn fixture(config: IdempotencyConfig) -> Fixture {
    let cfg = test_config().await;
    let repo = Repo::builder()
        .register::<Sale>()
        .connect(&cfg.database_url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush::json::idempotency_sync_schema(&repo).await.unwrap();
    let state = AppState::new(&cfg, repo, PubSub::new());
    let slow = Arc::new(Slow::default());
    let slow_route = {
        let slow = slow.clone();
        Router::<AppState>::new()
            .route(
                "/api/slow",
                post(move || {
                    let slow = slow.clone();
                    async move {
                        slow.runs.fetch_add(1, Ordering::SeqCst);
                        let fail = slow.fail_once.swap(0, Ordering::SeqCst);
                        if fail != 0 {
                            let status = StatusCode::from_u16(fail).unwrap();
                            return (status, "boom").into_response();
                        }
                        if slow.panic_once.swap(false, Ordering::SeqCst) {
                            panic!("the handler failed after its write");
                        }
                        slow.entered.notify_one();
                        slow.release.notified().await;
                        (StatusCode::CREATED, Json(json!({"slow": true}))).into_response()
                    }
                }),
            )
            .layer({
                let config = Arc::new(config.clone());
                from_fn(move |req, next| idempotency::layer(config.clone(), req, next))
            })
    };
    let api = JsonApi::new()
        .resource::<Sale>("/api/sales")
        .idempotency(config)
        .openapi("/api/openapi.json")
        .into_router()
        .merge(slow_route)
        .layer(Extension(shared(AllowAll)))
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    Fixture {
        client: TestClient::new(api, state.clone()),
        state,
        slow,
        _config: cfg,
    }
}

impl Fixture {
    /// A browser signed in as cashier `id`.
    async fn cashier(&self, id: i64) -> Till {
        let client = self.client.new_browser();
        let mut csrf = String::new();
        client.prime_session(|session| {
            session.put_user_id(id);
            csrf = session.csrf_token();
        });
        Till { client, csrf }
    }

    async fn sales(&self) -> usize {
        self.state.repo().count::<Sale>().await.unwrap() as usize
    }
}

/// Send a JSON write with an optional `Idempotency-Key`.
async fn send(
    till: &Till,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Value,
) -> TestResponse {
    let mut headers = vec![
        ("content-type", "application/json"),
        ("x-csrf-token", till.csrf.as_str()),
    ];
    if let Some(key) = key {
        headers.push(("idempotency-key", key));
    }
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    till.client.request(method, path, &headers, body).await
}

/// Await a retry that must not run the slow handler. A second run would wait forever for a
/// release, so a hang is a failure here, not a stuck test.
async fn within<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .expect("the retry ran the write again (the slow handler blocked)")
}

fn replayed(resp: &TestResponse) -> bool {
    resp.header("idempotent-replayed") == Some("true")
}

#[tokio::test]
async fn a_retry_replays_the_response_and_writes_once() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    let first = send(
        &till,
        "POST",
        "/api/sales",
        Some("k-1"),
        json!({"item": "tea"}),
    )
    .await;
    first.assert_status(201);
    assert!(!replayed(&first));
    let second = send(
        &till,
        "POST",
        "/api/sales",
        Some("k-1"),
        json!({"item": "tea"}),
    )
    .await;
    second.assert_status(201);
    assert!(replayed(&second));
    // The same record, the same body: the retry did not sell again.
    assert_eq!(second.json(), first.json());
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn without_a_key_each_request_runs() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    for _ in 0..2 {
        send(&till, "POST", "/api/sales", None, json!({"item": "tea"}))
            .await
            .assert_status(201);
    }
    assert_eq!(f.sales().await, 2);
}

#[tokio::test]
async fn the_same_key_with_another_body_is_422() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    send(
        &till,
        "POST",
        "/api/sales",
        Some("k-2"),
        json!({"item": "tea"}),
    )
    .await
    .assert_status(201);
    let clash = send(
        &till,
        "POST",
        "/api/sales",
        Some("k-2"),
        json!({"item": "coffee"}),
    )
    .await;
    clash.assert_status(422);
    assert_eq!(clash.json()["code"], "idempotency_key_reused");
    assert!(!replayed(&clash));
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn a_retry_while_the_first_request_runs_is_409() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    let racer = f.cashier(1).await;

    let first = {
        let till = till;
        tokio::spawn(async move { send(&till, "POST", "/api/slow", Some("k-3"), json!({})).await })
    };
    f.slow.entered.notified().await;
    let retry = send(&racer, "POST", "/api/slow", Some("k-3"), json!({})).await;
    retry.assert_status(409);
    assert_eq!(retry.json()["code"], "idempotency_key_in_flight");
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);

    f.slow.release.notify_one();
    first.await.unwrap().assert_status(201);
    // Once the first request is done, the retry replays it.
    let after = send(&racer, "POST", "/api/slow", Some("k-3"), json!({})).await;
    after.assert_status(201);
    assert!(replayed(&after));
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_client_that_hangs_up_does_not_cancel_the_write() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    let retry = f.cashier(1).await;

    // The client gives up while the handler runs.
    let hung_up = tokio::time::timeout(
        Duration::from_millis(100),
        send(&till, "POST", "/api/slow", Some("k-4"), json!({})),
    )
    .await;
    assert!(hung_up.is_err(), "the slow handler must still be running");
    // The write finishes on its own, and its response is stored.
    f.slow.release.notify_one();
    let mut answer = None;
    for _ in 0..50 {
        let resp = send(&retry, "POST", "/api/slow", Some("k-4"), json!({})).await;
        if resp.status() != 409 {
            answer = Some(resp);
            break;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let answer = answer.expect("the first request never finished");
    answer.assert_status(201);
    assert!(replayed(&answer));
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_expired_key_runs_again() {
    let f = fixture(IdempotencyConfig::default().ttl(Duration::ZERO)).await;
    let till = f.cashier(1).await;
    for _ in 0..2 {
        let resp = send(
            &till,
            "POST",
            "/api/sales",
            Some("k-5"),
            json!({"item": "tea"}),
        )
        .await;
        resp.assert_status(201);
        assert!(!replayed(&resp));
    }
    assert_eq!(f.sales().await, 2);
}

#[tokio::test]
async fn another_cashier_with_the_same_key_does_not_replay() {
    let f = fixture(IdempotencyConfig::default()).await;
    let one = f.cashier(1).await;
    let two = f.cashier(2).await;
    let a = send(
        &one,
        "POST",
        "/api/sales",
        Some("shared"),
        json!({"item": "tea"}),
    )
    .await;
    let b = send(
        &two,
        "POST",
        "/api/sales",
        Some("shared"),
        json!({"item": "tea"}),
    )
    .await;
    a.assert_status(201);
    b.assert_status(201);
    assert!(!replayed(&b));
    assert_ne!(a.json()["id"], b.json()["id"]);
    assert_eq!(b.json()["cashier_id"], 2);
    assert_eq!(f.sales().await, 2);
}

#[tokio::test]
async fn the_same_key_on_another_path_is_a_different_request() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    let made = send(
        &till,
        "POST",
        "/api/sales",
        Some("k-6"),
        json!({"item": "tea"}),
    )
    .await;
    let id = made.json()["id"].as_str().unwrap().to_string();
    // The same key and body bytes, but another path: it runs (here: a 404 for a ghost id).
    let other = send(
        &till,
        "POST",
        &format!("/api/sales/{id}/bump"),
        Some("k-6"),
        json!({"item": "tea"}),
    )
    .await;
    other.assert_status(200);
    assert!(!replayed(&other));
}

#[tokio::test]
async fn updates_deletes_and_actions_replay() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    let made = send(&till, "POST", "/api/sales", None, json!({"item": "tea"})).await;
    let id = made.json()["id"].as_str().unwrap().to_string();

    // A member action runs once.
    for n in 0..2 {
        let r = send(
            &till,
            "POST",
            &format!("/api/sales/{id}/bump"),
            Some("a-1"),
            Value::Null,
        )
        .await;
        r.assert_status(200);
        assert_eq!(replayed(&r), n == 1);
        assert_eq!(r.json()["bumps"], 1);
    }
    // The many form runs once.
    for n in 0..2 {
        let r = send(
            &till,
            "POST",
            "/api/sales/bump",
            Some("a-2"),
            json!({"ids": [id]}),
        )
        .await;
        r.assert_status(200);
        assert_eq!(replayed(&r), n == 1);
    }
    let shown = till.client.get(&format!("/api/sales/{id}")).await;
    assert_eq!(shown.json()["bumps"], 2);

    // A collection action creates one row, and the replay keeps its Location.
    let first = send(
        &till,
        "POST",
        "/api/sales/draft",
        Some("a-3"),
        json!({"item": "milk"}),
    )
    .await;
    first.assert_status(201);
    let second = send(
        &till,
        "POST",
        "/api/sales/draft",
        Some("a-3"),
        json!({"item": "milk"}),
    )
    .await;
    second.assert_status(201);
    assert!(replayed(&second));
    assert_eq!(second.header("location"), first.header("location"));
    assert!(first.header("location").is_some());
    assert_eq!(f.sales().await, 2);

    // An update replays.
    for n in 0..2 {
        let r = send(
            &till,
            "PATCH",
            &format!("/api/sales/{id}"),
            Some("a-4"),
            json!({"item": "mint"}),
        )
        .await;
        r.assert_status(200);
        assert_eq!(replayed(&r), n == 1);
    }

    // A delete replays its 204. Without the key, the second delete is a 404.
    let first = send(
        &till,
        "DELETE",
        &format!("/api/sales/{id}"),
        Some("a-5"),
        Value::Null,
    )
    .await;
    first.assert_status(204);
    let second = send(
        &till,
        "DELETE",
        &format!("/api/sales/{id}"),
        Some("a-5"),
        Value::Null,
    )
    .await;
    second.assert_status(204);
    assert!(replayed(&second));
    send(
        &till,
        "DELETE",
        &format!("/api/sales/{id}"),
        None,
        Value::Null,
    )
    .await
    .assert_status(404);
}

#[tokio::test]
async fn a_4xx_response_is_stored_and_a_5xx_is_not() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    // A validation error is a stored answer.
    let bad = json!({"item": "x".repeat(40)});
    let first = send(&till, "POST", "/api/sales", Some("e-1"), bad.clone()).await;
    first.assert_status(422);
    let second = send(&till, "POST", "/api/sales", Some("e-1"), bad).await;
    second.assert_status(422);
    assert!(replayed(&second));
    assert_eq!(second.json(), first.json());

    // A 503 (the database was busy, the write rolled back) releases the key: the retry
    // runs again.
    f.slow.fail_once.store(503, Ordering::SeqCst);
    send(&till, "POST", "/api/slow", Some("e-2"), json!({}))
        .await
        .assert_status(503);
    f.slow.release.notify_one();
    let retry = send(&till, "POST", "/api/slow", Some("e-2"), json!({})).await;
    retry.assert_status(201);
    assert!(!replayed(&retry));
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_500_keeps_the_key_and_the_retry_does_not_run_again() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    // A 500 can come after the write committed. The key is kept as "unknown".
    f.slow.fail_once.store(500, Ordering::SeqCst);
    send(&till, "POST", "/api/slow", Some("u-1"), json!({}))
        .await
        .assert_status(500);
    let retry = within(send(&till, "POST", "/api/slow", Some("u-1"), json!({}))).await;
    retry.assert_status(409);
    assert_eq!(retry.json()["code"], "idempotency_key_outcome_unknown");
    assert!(retry.header("retry-after").is_none());
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_panic_keeps_the_key_and_the_retry_does_not_run_again() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    f.slow.panic_once.store(true, Ordering::SeqCst);
    send(&till, "POST", "/api/slow", Some("u-2"), json!({}))
        .await
        .assert_status(500);
    let retry = within(send(&till, "POST", "/api/slow", Some("u-2"), json!({}))).await;
    retry.assert_status(409);
    assert_eq!(retry.json()["code"], "idempotency_key_outcome_unknown");
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_response_too_large_to_keep_replays_a_marker_and_writes_once() {
    let f = fixture(IdempotencyConfig::default().max_response_bytes(8)).await;
    let till = f.cashier(1).await;
    let first = send(
        &till,
        "POST",
        "/api/sales",
        Some("big"),
        json!({"item": "tea"}),
    )
    .await;
    first.assert_status(201);
    // The first answer is whole.
    assert_eq!(first.json()["item"], "tea");
    assert!(!replayed(&first));
    let retry = send(
        &till,
        "POST",
        "/api/sales",
        Some("big"),
        json!({"item": "tea"}),
    )
    .await;
    retry.assert_status(201);
    assert!(replayed(&retry));
    assert_eq!(retry.header(idempotency::OMITTED_HEADER), Some("too-large"));
    assert_eq!(retry.text(), "");
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn a_stalled_first_request_turns_into_outcome_unknown() {
    let f = fixture(IdempotencyConfig::default().in_flight_timeout(Duration::ZERO)).await;
    let till = f.cashier(1).await;
    let racer = f.cashier(1).await;
    let first =
        tokio::spawn(async move { send(&till, "POST", "/api/slow", Some("s-1"), json!({})).await });
    f.slow.entered.notified().await;
    let retry = within(send(&racer, "POST", "/api/slow", Some("s-1"), json!({}))).await;
    retry.assert_status(409);
    assert_eq!(retry.json()["code"], "idempotency_key_outcome_unknown");
    f.slow.release.notify_one();
    first.await.unwrap().assert_status(201);
    // The first request still stores its response, and a retry replays it.
    let after = send(&racer, "POST", "/api/slow", Some("s-1"), json!({})).await;
    assert!(replayed(&after));
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_short_ttl_does_not_free_a_key_that_is_in_flight() {
    let f = fixture(IdempotencyConfig::default().ttl(Duration::ZERO)).await;
    let till = f.cashier(1).await;
    let racer = f.cashier(1).await;
    let first =
        tokio::spawn(async move { send(&till, "POST", "/api/slow", Some("t-1"), json!({})).await });
    f.slow.entered.notified().await;
    let retry = within(send(&racer, "POST", "/api/slow", Some("t-1"), json!({}))).await;
    retry.assert_status(409);
    assert_eq!(retry.json()["code"], "idempotency_key_in_flight");
    f.slow.release.notify_one();
    first.await.unwrap().assert_status(201);
    assert_eq!(f.slow.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_anonymous_caller_gets_no_idempotency() {
    let f = fixture(IdempotencyConfig::default()).await;
    // No session: the header is ignored. The resource is actor-aware, so the create is 401.
    let anon = f.client.new_browser();
    for _ in 0..2 {
        let r = anon
            .request(
                "POST",
                "/api/sales",
                &[
                    ("content-type", "application/json"),
                    ("idempotency-key", "z"),
                ],
                json!({"item": "tea"}).to_string(),
            )
            .await;
        r.assert_status(401);
        assert!(!replayed(&r));
    }
}

#[tokio::test]
async fn a_bad_or_missing_key_is_a_400() {
    let f = fixture(IdempotencyConfig::default()).await;
    let till = f.cashier(1).await;
    let long = "k".repeat(256);
    for bad in ["", "has space", long.as_str()] {
        let r = send(
            &till,
            "POST",
            "/api/sales",
            Some(bad),
            json!({"item": "tea"}),
        )
        .await;
        r.assert_status(400);
        assert_eq!(r.json()["code"], "idempotency_key_invalid");
    }
    assert_eq!(f.sales().await, 0);

    let strict = fixture(IdempotencyConfig::default().required(true)).await;
    let till = strict.cashier(1).await;
    let r = send(&till, "POST", "/api/sales", None, json!({"item": "tea"})).await;
    r.assert_status(400);
    assert_eq!(r.json()["code"], "idempotency_key_missing");
    // A read needs no key.
    till.client.get("/api/sales").await.assert_ok();
}

#[tokio::test]
async fn the_openapi_document_describes_the_header() {
    let f = fixture(IdempotencyConfig::default()).await;
    let doc = f.client.get("/api/openapi.json").await.json();
    let param = &doc["components"]["parameters"]["IdempotencyKey"];
    assert_eq!(param["name"], "Idempotency-Key");
    assert_eq!(param["in"], "header");
    let create = &doc["paths"]["/api/sales"]["post"];
    assert!(
        create["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["$ref"] == "#/components/parameters/IdempotencyKey")
    );
    assert!(create["responses"]["201"]["headers"]["Idempotent-Replayed"].is_object());
    assert!(create["responses"]["409"].is_object());
    assert!(create["responses"]["422"].is_object());
    let in_flight = doc["components"]["responses"]["IdempotencyInFlight"]["description"]
        .as_str()
        .unwrap();
    assert!(
        in_flight.contains("idempotency_key_outcome_unknown"),
        "{in_flight}"
    );
    // A read has no key.
    let list = &doc["paths"]["/api/sales"]["get"];
    assert!(
        !list["parameters"]
            .as_array()
            .map(|p| p
                .iter()
                .any(|p| p["$ref"] == "#/components/parameters/IdempotencyKey"))
            .unwrap_or(false)
    );
}

// --- MCP --------------------------------------------------------------------------------

use onrush::mcp::{Mcp, McpCtx, OAuth};

/// Ring up a sale for the caller, then fail with an internal error: a server error that
/// comes after a committed write.
#[onrush::mcp::mcp_tool]
async fn ring_then_fail(ctx: McpCtx, item: String) -> Result<String> {
    let params = std::collections::BTreeMap::from([("item".to_string(), item)]);
    ctx.repo()
        .as_actor(ctx.actor())
        .create::<Sale>(&params)
        .await?;
    Err(Error::internal("the receipt printer is on fire"))
}

/// Ring up a sale for the caller, then hang until the tool timeout ends the call.
#[onrush::mcp::mcp_tool]
async fn ring_then_hang(ctx: McpCtx, item: String) -> Result<String> {
    let params = std::collections::BTreeMap::from([("item".to_string(), item)]);
    ctx.repo()
        .as_actor(ctx.actor())
        .create::<Sale>(&params)
        .await?;
    std::future::pending::<()>().await;
    Ok("never".into())
}

struct McpFixture {
    client: TestClient,
    state: AppState,
    _config: Config,
}

async fn mcp_fixture(config: IdempotencyConfig) -> McpFixture {
    mcp_fixture_with(config, |mcp| mcp).await
}

async fn mcp_fixture_with(config: IdempotencyConfig, extra: impl FnOnce(Mcp) -> Mcp) -> McpFixture {
    let cfg = test_config().await;
    let repo = Repo::builder()
        .register::<Sale>()
        .connect(&cfg.database_url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush::mcp::idempotency_sync_schema(&repo).await.unwrap();
    let state = AppState::new(&cfg, repo, PubSub::new());
    #[allow(deprecated)] // the dynamic registration opt-in the test helper uses
    let oauth = OAuth::builtin()
        .require_scope("mcp:read")
        .scope("mcp:write")
        .allow_dynamic_registration();
    let router = extra(Mcp::new("idem").resource::<Sale>())
        .oauth(oauth)
        .idempotency(config)
        .routes("/mcp");
    McpFixture {
        client: TestClient::new(router, state.clone()),
        state,
        _config: cfg,
    }
}

impl McpFixture {
    async fn token(&self, user: i64) -> String {
        self.client
            .mcp_token(user, &["mcp:read", "mcp:write"])
            .await
    }

    /// A `tools/call` with an optional `_meta` idempotency key.
    async fn call(&self, token: &str, tool: &str, args: Value, key: Option<&str>) -> Value {
        let mut meta = onrush::mcp::request_meta();
        if let Some(key) = key {
            meta["idempotency-key"] = json!(key);
        }
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args, "_meta": meta},
        });
        let mut headers: Vec<(String, String)> = vec![
            ("content-type".into(), "application/json".into()),
            (
                "accept".into(),
                "application/json, text/event-stream".into(),
            ),
            ("authorization".into(), format!("Bearer {token}")),
        ];
        for (name, value) in onrush::mcp::standard_headers(&body) {
            headers.push((name.to_string(), value));
        }
        let refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let resp = self
            .client
            .request("POST", "/mcp", &refs, body.to_string())
            .await;
        // A JSON-RPC error (a bad key) is a 400, a tool result is a 200.
        assert!(
            matches!(resp.status().as_u16(), 200 | 400),
            "{}",
            resp.text()
        );
        resp.json()
    }

    async fn sales(&self) -> usize {
        self.state.repo().count::<Sale>().await.unwrap() as usize
    }
}

fn replayed_result(body: &Value) -> bool {
    body["result"]["_meta"]["idempotent-replayed"] == json!(true)
}

#[tokio::test]
async fn an_mcp_retry_replays_the_result() {
    let f = mcp_fixture(IdempotencyConfig::default()).await;
    let token = f.token(7).await;
    let first = f
        .call(&token, "sale_create", json!({"item": "tea"}), Some("m-1"))
        .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");
    assert!(!replayed_result(&first));
    let second = f
        .call(&token, "sale_create", json!({"item": "tea"}), Some("m-1"))
        .await;
    assert!(replayed_result(&second), "{second}");
    assert_eq!(
        second["result"]["structuredContent"],
        first["result"]["structuredContent"]
    );
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn an_mcp_call_without_a_key_runs_every_time() {
    let f = mcp_fixture(IdempotencyConfig::default()).await;
    let token = f.token(7).await;
    for _ in 0..2 {
        f.call(&token, "sale_create", json!({"item": "tea"}), None)
            .await;
    }
    assert_eq!(f.sales().await, 2);
}

#[tokio::test]
async fn an_mcp_key_with_other_arguments_is_an_error() {
    let f = mcp_fixture(IdempotencyConfig::default()).await;
    let token = f.token(7).await;
    f.call(&token, "sale_create", json!({"item": "tea"}), Some("m-2"))
        .await;
    let clash = f
        .call(&token, "sale_create", json!({"item": "milk"}), Some("m-2"))
        .await;
    assert_eq!(clash["result"]["isError"], json!(true));
    assert!(
        clash.to_string().contains("idempotency_key_reused"),
        "{clash}"
    );
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn an_mcp_key_belongs_to_the_caller() {
    let f = mcp_fixture(IdempotencyConfig::default()).await;
    let (one, two) = (f.token(7).await, f.token(8).await);
    f.call(&one, "sale_create", json!({"item": "tea"}), Some("shared"))
        .await;
    let other = f
        .call(&two, "sale_create", json!({"item": "tea"}), Some("shared"))
        .await;
    assert!(!replayed_result(&other));
    assert_eq!(f.sales().await, 2);
}

#[tokio::test]
async fn an_mcp_error_result_is_not_stored_and_a_read_ignores_the_key() {
    let f = mcp_fixture(IdempotencyConfig::default()).await;
    let token = f.token(7).await;
    // A validation failure releases the key, so the next call with it can succeed.
    let bad = f
        .call(
            &token,
            "sale_create",
            json!({"item": "x".repeat(40)}),
            Some("m-3"),
        )
        .await;
    assert_eq!(bad["result"]["isError"], json!(true));
    let good = f
        .call(&token, "sale_create", json!({"item": "tea"}), Some("m-3"))
        .await;
    assert_eq!(good["result"]["isError"], json!(false), "{good}");
    assert!(!replayed_result(&good));
    // A read is never replayed.
    for _ in 0..2 {
        let list = f.call(&token, "sale_list", json!({}), Some("m-4")).await;
        assert!(!replayed_result(&list));
    }
}

#[tokio::test]
async fn an_mcp_internal_error_keeps_the_key_and_does_not_run_again() {
    let f = mcp_fixture_with(IdempotencyConfig::default(), |mcp| mcp.tool(ring_then_fail)).await;
    let token = f.token(7).await;
    let first = f
        .call(
            &token,
            "ring_then_fail",
            json!({"item": "tea"}),
            Some("m-9"),
        )
        .await;
    assert_eq!(first["result"]["isError"], json!(true), "{first}");
    assert_eq!(f.sales().await, 1);
    // The write committed before the error. The retry must not sell again.
    let retry = f
        .call(
            &token,
            "ring_then_fail",
            json!({"item": "tea"}),
            Some("m-9"),
        )
        .await;
    assert!(
        retry
            .to_string()
            .contains("idempotency_key_outcome_unknown"),
        "{retry}"
    );
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn an_mcp_timeout_keeps_the_key_and_does_not_run_again() {
    let f = mcp_fixture_with(IdempotencyConfig::default(), |mcp| {
        mcp.tool(ring_then_hang)
            .tool_timeout(Duration::from_millis(50))
    })
    .await;
    let token = f.token(7).await;
    let first = f
        .call(
            &token,
            "ring_then_hang",
            json!({"item": "tea"}),
            Some("m-7"),
        )
        .await;
    assert_eq!(first["result"]["isError"], json!(true), "{first}");
    assert_eq!(f.sales().await, 1);
    let retry = f
        .call(
            &token,
            "ring_then_hang",
            json!({"item": "tea"}),
            Some("m-7"),
        )
        .await;
    assert!(
        retry
            .to_string()
            .contains("idempotency_key_outcome_unknown"),
        "{retry}"
    );
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn an_mcp_result_too_large_to_keep_replays_a_marker() {
    let f = mcp_fixture(IdempotencyConfig::default().max_response_bytes(8)).await;
    let token = f.token(7).await;
    let first = f
        .call(&token, "sale_create", json!({"item": "tea"}), Some("m-8"))
        .await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");
    let retry = f
        .call(&token, "sale_create", json!({"item": "tea"}), Some("m-8"))
        .await;
    assert!(replayed_result(&retry), "{retry}");
    assert_eq!(
        retry["result"]["_meta"][onrush::mcp::META_IDEMPOTENT_RESPONSE_OMITTED],
        "too-large",
        "{retry}"
    );
    assert_eq!(retry["result"]["isError"], json!(false));
    assert_eq!(f.sales().await, 1);
}

#[tokio::test]
async fn an_mcp_key_must_be_a_valid_string() {
    let f = mcp_fixture(IdempotencyConfig::default()).await;
    let token = f.token(7).await;
    let bad = f
        .call(
            &token,
            "sale_create",
            json!({"item": "tea"}),
            Some("has space"),
        )
        .await;
    assert!(bad["error"].is_object(), "{bad}");
    assert_eq!(f.sales().await, 0);
}

#[tokio::test]
async fn parallel_claims_of_one_key_have_one_winner() {
    use idempotency::{Claim, Scope};
    let cfg = test_config().await;
    let repo = Repo::builder()
        .register::<Sale>()
        .connect(&cfg.database_url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    idempotency::sync_schema(&repo).await.unwrap();
    let scope = Scope::new(&Actor::user(1_i64), "race", "POST", "/api/sales").unwrap();
    let config = IdempotencyConfig::default().ttl(Duration::from_secs(60));
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let (repo, scope, config) = (repo.clone(), scope.clone(), config.clone());
        tasks.push(tokio::spawn(async move {
            idempotency::claim(&repo, &scope, "same", &config)
                .await
                .unwrap()
        }));
    }
    let mut won = 0;
    let mut waiting = 0;
    for task in tasks {
        match task.await.unwrap() {
            Claim::Claimed => won += 1,
            Claim::InFlight => waiting += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!((won, waiting), (1, 11));
    // Settling the claim turns the waiters into replays.
    let stored = idempotency::StoredResponse {
        status: 201,
        headers: vec![("content-type".into(), "application/json".into())],
        body: "{}".into(),
    };
    idempotency::complete(&repo, &scope, &stored).await.unwrap();
    assert_eq!(
        idempotency::claim(&repo, &scope, "same", &config)
            .await
            .unwrap(),
        Claim::Replay(stored)
    );
    assert_eq!(
        idempotency::claim(&repo, &scope, "other", &config)
            .await
            .unwrap(),
        Claim::Mismatch
    );
}

/// A `tools/call` of `sale_create` on the mount `path`, as the signed-in browser `client`.
async fn session_call(client: &TestClient, path: &str, item: &str, key: &str) -> Value {
    let mut meta = onrush::mcp::request_meta();
    meta["idempotency-key"] = json!(key);
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "sale_create", "arguments": {"item": item}, "_meta": meta},
    });
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "application/json".into()),
        (
            "accept".into(),
            "application/json, text/event-stream".into(),
        ),
    ];
    for (name, value) in onrush::mcp::standard_headers(&body) {
        headers.push((name.to_string(), value));
    }
    let refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    client
        .request("POST", path, &refs, body.to_string())
        .await
        .json()
}

#[tokio::test]
async fn two_mcp_mounts_with_one_tool_name_do_not_share_idempotency_keys() {
    let cfg = test_config().await;
    let repo = Repo::builder()
        .register::<Sale>()
        .connect(&cfg.database_url)
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush::mcp::idempotency_sync_schema(&repo).await.unwrap();
    let state = AppState::new(&cfg, repo, PubSub::new());
    let mount = |path: &str| {
        Mcp::new("idem")
            .resource::<Sale>()
            .idempotency(IdempotencyConfig::default())
            .routes(path)
    };
    let router = mount("/mcp-a").merge(mount("/mcp-b"));
    let client = TestClient::new(router, state.clone());
    client.log_in(7_i64);

    let first = session_call(&client, "/mcp-a", "tea", "k-1").await;
    assert_eq!(first["result"]["isError"], json!(false), "{first}");
    // The same key, tool and arguments on the other mount is a new call, not a replay of
    // the first one.
    let other = session_call(&client, "/mcp-b", "tea", "k-1").await;
    assert_eq!(other["result"]["isError"], json!(false), "{other}");
    assert!(!replayed_result(&other), "{other}");
    assert_eq!(state.repo().count::<Sale>().await.unwrap(), 2);
    // On its own mount a retry still replays.
    let again = session_call(&client, "/mcp-a", "tea", "k-1").await;
    assert!(replayed_result(&again), "{again}");
    assert_eq!(state.repo().count::<Sale>().await.unwrap(), 2);
    // And a key reused with other arguments is refused on that mount only.
    let clash = session_call(&client, "/mcp-b", "milk", "k-1").await;
    assert!(
        clash.to_string().contains("idempotency_key_reused"),
        "{clash}"
    );
}
