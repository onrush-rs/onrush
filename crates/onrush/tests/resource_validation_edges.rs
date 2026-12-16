//! One resource, one rule set, every edge: the rules declared on `Booking` — a `one_of`
//! status, an `email`, the struct-level `validate` hook, and the `readonly` flag — are
//! enforced identically over HTML (a controller through `TestClient`), JSON
//! (`onrush-json`), MCP (`Mcp::resource`) and `Actions::run`, without any edge restating
//! them.

use onrush::json::JsonApi;
use onrush::mcp::Mcp;
use onrush::orm::Constraint;
use onrush::prelude::*;
use onrush::web::authz::{AllowAll, shared};
use onrush_test::TestClient;
use serde_json::{Value, json};

/// The cross-field rules. On an update `cs.get` and `validate_required` read
/// the record as it will be written (the stored value of a field the client didn't send),
/// so sending only one side can't break a rule.
fn stay_rules(mut cs: Changeset<Booking>) -> Changeset<Booking> {
    // A conditional requirement: a rejected booking needs a reason.
    if cs.get(Booking::STATUS).as_deref() == Some("rejected") {
        cs = cs.validate_required(Booking::REASON);
    }
    let (Some(nights), Some(guests)) = (cs.get(Booking::NIGHTS), cs.get(Booking::GUESTS)) else {
        return cs;
    };
    if guests > nights * 4 {
        return cs.add_error(Booking::GUESTS, "too many guests for so short a stay");
    }
    cs
}

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = stay_rules)]
struct Booking {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, email)]
    contact: String,
    #[rush(required, one_of = ["pending", "confirmed", "rejected"])]
    status: String,
    reason: Option<String>,
    nights: i64,
    guests: i64,
    #[rush(readonly)]
    paid: bool,
}

struct BookingsController;

impl Controller for BookingsController {
    fn base_path() -> &'static str {
        "/bookings"
    }

    async fn new(conn: Conn) -> Result<Response> {
        // A page that embeds the CSRF token, as any real form does.
        Ok(Html(format!(
            "<form method=\"post\"><input type=\"hidden\" name=\"_csrf_token\" value=\"{}\"></form>",
            conn.session().csrf_token()
        ))
        .into_response())
    }

    async fn create(conn: Conn) -> Result<Response> {
        let booking = conn.repo().create::<Booking>(conn.params()).await?;
        Ok(conn.redirect_flash(
            &format!("/bookings/{}", booking.id),
            Flash::Success,
            "created",
        ))
    }

    async fn update(conn: Conn) -> Result<Response> {
        let booking = conn
            .repo()
            .update::<Booking>(conn.id_for::<Booking>()?, conn.params())
            .await?;
        Ok(conn.redirect_flash(
            &format!("/bookings/{}", booking.id),
            Flash::Success,
            "updated",
        ))
    }
}

struct App {
    state: AppState,
    client: TestClient,
    json: TestClient,
    mcp: TestClient,
}

async fn app() -> App {
    let repo = Repo::builder()
        .register::<Booking>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());

    let html = Router::new()
        .resources::<BookingsController>()
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let api = JsonApi::new()
        .resource::<Booking>("/api/bookings")
        .into_router()
        .layer(Extension(shared(AllowAll)))
        .layer(from_fn_with_state(state.clone(), api_pipeline));
    let mcp = Mcp::new("validation-edges")
        .resource::<Booking>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)));

    let router = html.merge(api).merge(mcp);
    App {
        client: TestClient::new(router.clone(), state.clone()),
        json: TestClient::new(router.clone(), state.clone()),
        mcp: TestClient::new(router, state.clone()),
        state,
    }
}

async fn tool(client: &TestClient, name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush::mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let headers = onrush::mcp::standard_headers(&body);
    let mut refs: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    refs.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
    let resp = client
        .request("POST", "/mcp", &refs, body.to_string())
        .await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    resp.json()["result"].clone()
}

fn valid_form() -> Vec<(&'static str, &'static str)> {
    vec![
        ("contact", "ada@example.com"),
        ("status", "pending"),
        ("nights", "2"),
        ("guests", "3"),
    ]
}

#[tokio::test]
async fn one_of_email_and_hook_rules_are_enforced_on_html_json_and_mcp() {
    let a = app().await;

    // --- HTML -------------------------------------------------------------------------
    a.client.get("/bookings/new").await; // pick up a session + CSRF token
    for (field, bad) in [
        ("status", "bogus"),
        ("contact", "not-an-email"),
        ("guests", "99"), // 99 > 2 * 4: the struct-level hook
    ] {
        let mut form = valid_form();
        form.retain(|(k, _)| *k != field);
        form.push((field, bad));
        let resp = a.client.post_form("/bookings", &form).await;
        assert_eq!(resp.status(), 422, "html {field}={bad}: {}", resp.text());
    }
    let ok = a.client.post_form("/bookings", &valid_form()).await;
    assert_eq!(ok.status(), 303, "{}", ok.text());

    // --- JSON ---------------------------------------------------------------------------
    for (field, bad) in [
        ("status", json!("bogus")),
        ("contact", json!("not-an-email")),
        ("guests", json!(99)),
    ] {
        let mut body = json!({
            "contact": "ada@example.com", "status": "pending", "nights": 2, "guests": 3,
        });
        body[field] = bad.clone();
        let resp = a.json.post_json("/api/bookings", &body).await;
        assert_eq!(resp.status(), 422, "json {field}={bad}: {}", resp.text());
    }
    let ok = a
        .json
        .post_json(
            "/api/bookings",
            &json!({ "contact": "ada@example.com", "status": "confirmed", "nights": 2, "guests": 3 }),
        )
        .await;
    assert_eq!(ok.status(), 201, "{}", ok.text());

    // --- MCP ----------------------------------------------------------------------------
    for (field, bad) in [
        ("status", json!("bogus")),
        ("contact", json!("not-an-email")),
        ("guests", json!(99)),
    ] {
        let mut args = json!({
            "contact": "ada@example.com", "status": "pending", "nights": 2, "guests": 3,
        });
        args[field] = bad.clone();
        let r = tool(&a.mcp, "booking_create", args).await;
        assert_eq!(r["isError"], true, "mcp {field}={bad}: {r}");
    }
    let r = tool(
        &a.mcp,
        "booking_create",
        json!({ "contact": "ada@example.com", "status": "pending", "nights": 2, "guests": 3 }),
    )
    .await;
    assert_ne!(r["isError"], true, "{r}");

    // --- Actions::run (what the MCP/JSON edges call underneath) -------------------------
    let input = ActionCall::new().params(
        [
            ("contact", "ada@example.com"),
            ("status", "pending"),
            ("nights", "1"),
            ("guests", "50"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
    );
    let err = Booking::run(a.state.repo(), "create", input).await;
    assert!(
        matches!(err, Err(Error::Validation(_))),
        "Actions::run create"
    );

    // Exactly the three valid creates (HTML, JSON, MCP) reached the database.
    assert_eq!(a.state.repo().count::<Booking>().await.unwrap(), 3);
}

#[tokio::test]
async fn partial_updates_are_checked_against_the_stored_record_on_every_edge() {
    let a = app().await;
    let created = a
        .state
        .repo()
        .create::<Booking>(&params(&valid_form()))
        .await
        .unwrap();

    // HTML: only `nights` sent; the hook compares it with the stored `guests` (3).
    a.client.get("/bookings/new").await;
    let resp = a
        .client
        .submit(
            "patch",
            &format!("/bookings/{}", created.id),
            &[("nights", "3")],
        )
        .await;
    assert_eq!(resp.status(), 303, "{}", resp.text());

    // JSON PATCH-style body, and MCP update: the same partial semantics.
    let resp = a
        .json
        .request(
            "PATCH",
            &format!("/api/bookings/{}", created.id),
            &[("content-type", "application/json")],
            json!({ "nights": 4 }).to_string(),
        )
        .await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    let r = tool(
        &a.mcp,
        "booking_update",
        json!({ "id": created.id.to_string(), "nights": 5 }),
    )
    .await;
    assert_ne!(r["isError"], true, "{r}");

    // Sending *both* fields engages the rule again, on every edge.
    let resp = a
        .json
        .request(
            "PATCH",
            &format!("/api/bookings/{}", created.id),
            &[("content-type", "application/json")],
            json!({ "nights": 1, "guests": 90 }).to_string(),
        )
        .await;
    assert_eq!(resp.status(), 422, "{}", resp.text());
    let r = tool(
        &a.mcp,
        "booking_update",
        json!({ "id": created.id.to_string(), "nights": 1, "guests": 90 }),
    )
    .await;
    assert_eq!(r["isError"], true, "{r}");

    // Sending only *one* side that breaks the rule against the stored other side
    // (guests 3 > 0 nights * 4) is rejected on every edge too.
    a.client.get("/bookings/new").await;
    let resp = a
        .client
        .submit(
            "patch",
            &format!("/bookings/{}", created.id),
            &[("nights", "0")],
        )
        .await;
    assert_eq!(resp.status(), 422, "html: {}", resp.text());
    let resp = a
        .json
        .request(
            "PATCH",
            &format!("/api/bookings/{}", created.id),
            &[("content-type", "application/json")],
            json!({ "nights": 0 }).to_string(),
        )
        .await;
    assert_eq!(resp.status(), 422, "json: {}", resp.text());
    let r = tool(
        &a.mcp,
        "booking_update",
        json!({ "id": created.id.to_string(), "guests": 500 }),
    )
    .await;
    assert_eq!(r["isError"], true, "mcp: {r}");
    let kept = a
        .state
        .repo()
        .fetch_or_404::<Booking>(created.id)
        .await
        .unwrap();
    assert_eq!((kept.nights, kept.guests), (5, 3));
}

/// A hook's conditional `validate_required` judges the stored value on a partial update:
/// "status=rejected requires a reason" holds when only `status` is sent, on every edge.
#[tokio::test]
async fn a_hook_conditional_requirement_survives_partial_updates_on_every_edge() {
    let a = app().await;
    let blank = a
        .state
        .repo()
        .create::<Booking>(&params(&valid_form()))
        .await
        .unwrap();
    let url = format!("/bookings/{}", blank.id);
    let api = format!("/api/bookings/{}", blank.id);

    a.client.get("/bookings/new").await;
    let resp = a
        .client
        .submit("patch", &url, &[("status", "rejected")])
        .await;
    assert_eq!(resp.status(), 422, "html: {}", resp.text());
    let resp = a
        .json
        .request(
            "PATCH",
            &api,
            &[("content-type", "application/json")],
            json!({ "status": "rejected" }).to_string(),
        )
        .await;
    assert_eq!(resp.status(), 422, "json: {}", resp.text());
    assert!(resp.text().contains("reason"), "{}", resp.text());
    let r = tool(
        &a.mcp,
        "booking_update",
        json!({ "id": blank.id.to_string(), "status": "rejected" }),
    )
    .await;
    assert_eq!(r["isError"], true, "mcp: {r}");
    let kept = a
        .state
        .repo()
        .fetch_or_404::<Booking>(blank.id)
        .await
        .unwrap();
    assert_eq!(kept.status, "pending");

    // A stored reason satisfies the rule when only `status` is sent (the merged view)...
    let mut form = valid_form();
    form.push(("reason", "no rooms"));
    let with_reason = a
        .state
        .repo()
        .create::<Booking>(&params(&form))
        .await
        .unwrap();
    let resp = a
        .json
        .request(
            "PATCH",
            &format!("/api/bookings/{}", with_reason.id),
            &[("content-type", "application/json")],
            json!({ "status": "rejected" }).to_string(),
        )
        .await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    // ... and sending a blank reason alongside is rejected again.
    let resp = a
        .json
        .request(
            "PATCH",
            &format!("/api/bookings/{}", with_reason.id),
            &[("content-type", "application/json")],
            json!({ "status": "rejected", "reason": "  " }).to_string(),
        )
        .await;
    assert_eq!(resp.status(), 422, "{}", resp.text());
}

#[tokio::test]
async fn readonly_is_ignored_on_every_edge_but_serialized_and_put_settable() {
    let a = app().await;

    // JSON: the body names `paid`, the create ignores it, the output carries it.
    let resp = a
        .json
        .post_json(
            "/api/bookings",
            &json!({
                "contact": "ada@example.com", "status": "pending",
                "nights": 2, "guests": 3, "paid": true,
            }),
        )
        .await;
    assert_eq!(resp.status(), 201, "{}", resp.text());
    let created = resp.json();
    assert_eq!(
        created["paid"], false,
        "mass-assigned `paid` must be ignored"
    );
    let id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // MCP update naming `paid`: ignored too (and the tool's input schema omits it).
    let r = tool(
        &a.mcp,
        "booking_update",
        json!({ "id": id.to_string(), "nights": 3, "paid": true }),
    )
    .await;
    assert_ne!(r["isError"], true, "{r}");
    assert!(
        !a.state
            .repo()
            .fetch_or_404::<Booking>(id)
            .await
            .unwrap()
            .paid
    );

    // Server code sets it with `put`, and every edge then serializes it.
    a.state
        .repo()
        .update_with::<Booking>(id, Changeset::new().put(Booking::PAID, true))
        .await
        .unwrap();
    let shown = a.json.get(&format!("/api/bookings/{id}")).await;
    assert_eq!(shown.json()["paid"], true);

    // The schema marks it read-only: absent from the writable fields, `readOnly` in the
    // JSON output schema, `ReadOnly` on the queryable list.
    let schema = Booking::resource_schema();
    assert!(schema.fields.iter().all(|f| f.name != "paid"));
    assert!(
        schema
            .queryable_fields
            .iter()
            .any(|f| f.name == "paid" && f.constraints.contains(&Constraint::ReadOnly))
    );
    let status = schema.fields.iter().find(|f| f.name == "status").unwrap();
    assert!(
        status
            .constraints
            .contains(&Constraint::OneOf(&["pending", "confirmed", "rejected"]))
    );
}

#[tokio::test]
async fn the_schemas_expose_format_and_enum() {
    let a = app().await;
    // JSON `/schema` is the resource schema; the OpenAPI/component schema carries the
    // JSON-Schema spellings.
    let resp = a.json.get("/api/bookings/schema").await;
    assert_eq!(resp.status(), 200, "{}", resp.text());
    let schema = resp.json();
    let fields = schema["fields"].as_array().unwrap();
    let status = fields.iter().find(|f| f["name"] == "status").unwrap();
    assert!(
        status["constraints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["one_of"] == json!(["pending", "confirmed", "rejected"]))
    );
    let contact = fields.iter().find(|f| f["name"] == "contact").unwrap();
    assert!(
        contact["constraints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "email")
    );

    // The MCP tool input schema: `format: email` and `enum`.
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                       "params": { "_meta": onrush::mcp::request_meta() } });
    let headers = onrush::mcp::standard_headers(&body);
    let mut refs: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    refs.extend(headers.iter().map(|(k, v)| (*k, v.as_str())));
    let resp = a.mcp.request("POST", "/mcp", &refs, body.to_string()).await;
    let tools = resp.json()["result"]["tools"].clone();
    let create = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "booking_create")
        .unwrap();
    let props = &create["inputSchema"]["properties"];
    assert_eq!(props["contact"]["format"], "email");
    assert_eq!(
        props["status"]["enum"],
        json!(["pending", "confirmed", "rejected"])
    );
    assert!(
        props.get("paid").is_none(),
        "a readonly column is not an input"
    );
}

fn params(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}
