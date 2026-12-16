//! `#[rush(read_if = path::fn)]` (ADR 0042) on the JSON edge: a column that the viewer may not
//! read is absent from every row, from the CSV file, from `filter[..]` and `sort`, and from what
//! the viewer writes. The schema documents mark it. `System` and the trusted repo see it.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{Claims, Config};
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::audit::AuditActor;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Repo, Resource, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "ri_staff"]
struct Staff {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(readonly)]
    role: String,
}

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

fn signed_in(actor: &Actor) -> bool {
    actor.is_authenticated()
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ri_products"]
#[rush(audited)]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    /// What the supplier told us.
    #[rush(read_if = managers)]
    supplier_note: String,
    #[rush(read_if = signed_in)]
    stock: i64,
}

/// A parent that every viewer reads.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ri_shelves"]
struct Shelf {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    slots: onrush_orm::HasMany<Slot>,
}

#[onrush_orm::actions]
impl Shelf {
    #[policy(read)]
    fn everyone(_actor: &Actor) -> onrush_orm::Filter<Shelf> {
        onrush_orm::Filter::always()
    }
}

/// A nested child with a column for managers.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ri_slots"]
struct Slot {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(read_if = managers)]
    code: String,
    #[rush(parent)]
    #[index]
    shelf_id: Uuid,
    #[belongs_to(key = shelf_id, references = id)]
    shelf: onrush_orm::BelongsTo<Shelf>,
}

#[onrush_orm::actions]
impl Product {
    /// Mark the name.
    #[action(many)]
    fn touch(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(Product::NAME, format!("{}!", self.name)))
    }

    /// Make a product.
    #[action]
    fn make() -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Product::NAME, "Made")
            .put(Product::SUPPLIER_NOTE, "secret")
            .put(Product::STOCK, 3))
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Staff>()
        .register::<Product>()
        .register::<Shelf>()
        .register::<Slot>()
        .audit_trail()
        .claims_from::<Staff>(|staff| Claims::roles(staff.role.split_whitespace()))
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

fn mount() -> JsonApi {
    JsonApi::new()
        .resource::<Product>("/api/products")
        .resource::<Slot>("/api/shelves/{shelf_id}/slots")
}

fn app(state: AppState) -> axum::Router {
    mount()
        .into_router()
        .layer(axum::Extension(shared(AllowAll)))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state)
}

/// A cookie and a CSRF token for a signed-in staff member with `role`.
async fn staff(state: &AppState, role: &str) -> (String, String) {
    let row = state
        .repo()
        .create_with::<Staff>(
            Changeset::new()
                .put(Staff::NAME, "x")
                .put(Staff::ROLE, role),
        )
        .await
        .unwrap();
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, row.id.to_string());
    let token = s.csrf_token();
    (
        format!(
            "{}={}",
            onrush_web::session::cookie_name(false),
            s.sign(&Config::for_test().secret_key_base)
        ),
        token,
    )
}

async fn send(
    app: &axum::Router,
    who: Option<&(String, String)>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("cookie", &who.0).header("X-CSRF-Token", &who.1);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

async fn seed(state: &AppState) -> Product {
    state
        .repo()
        .create_with::<Product>(
            Changeset::new()
                .put(Product::NAME, "Tea")
                .put(Product::SUPPLIER_NOTE, "pays late")
                .put(Product::STOCK, 12),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_hidden_column_is_absent_from_every_row_not_null() {
    let st = state().await;
    let app = app(st.clone());
    let row = seed(&st).await;
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);

    for (who, note, stock) in [
        (None, false, false),
        (Some(&till), false, true),
        (Some(&boss), true, true),
    ] {
        let (code, body) = send(&app, who, "GET", "/api/products", None).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let item = &json(&body)["items"][0];
        assert_eq!(item["name"], "Tea", "{body}");
        assert_eq!(item.get("supplier_note").is_some(), note, "{body}");
        assert_eq!(item.get("stock").is_some(), stock, "{body}");
        assert!(!body.contains("null"), "absent, never null: {body}");
        let (code, body) = send(&app, who, "GET", &format!("/api/products/{}", row.id), None).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let item = json(&body);
        assert_eq!(item.get("supplier_note").is_some(), note, "{body}");
        assert_eq!(item.get("stock").is_some(), stock, "{body}");
    }
    // The values are the stored ones for the viewer who may read them.
    let (_, body) = send(&app, Some(&boss), "GET", "/api/products", None).await;
    assert_eq!(json(&body)["items"][0]["supplier_note"], "pays late");
    assert_eq!(json(&body)["items"][0]["stock"], 12);
}

#[tokio::test]
async fn the_rows_of_an_action_have_no_key_for_a_hidden_column() {
    let st = state().await;
    let app = app(st.clone());
    let row = seed(&st).await;
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);
    for (who, note) in [(&till, false), (&boss, true)] {
        // A member action: the `show` row.
        let (code, body) = send(
            &app,
            Some(who),
            "POST",
            &format!("/api/products/{}/touch", row.id),
            Some(json!({})),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(json(&body).get("supplier_note").is_some(), note, "{body}");
        assert_eq!(body.contains("pays late"), note, "{body}");
        // The bulk form: every row.
        let (code, body) = send(
            &app,
            Some(who),
            "POST",
            "/api/products/touch",
            Some(json!({"ids": [row.id.to_string()]})),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(
            json(&body)["items"][0].get("supplier_note").is_some(),
            note,
            "{body}"
        );
        assert_eq!(body.contains("pays late"), note, "{body}");
        // A collection action: the created row.
        let (code, body) = send(
            &app,
            Some(who),
            "POST",
            "/api/products/make",
            Some(json!({})),
        )
        .await;
        assert_eq!(code, StatusCode::CREATED, "{body}");
        assert_eq!(json(&body).get("supplier_note").is_some(), note, "{body}");
        assert_eq!(body.contains("secret"), note, "{body}");
    }
}

#[tokio::test]
async fn a_hidden_column_cannot_be_probed_by_filter_or_sort() {
    let st = state().await;
    let app = app(st.clone());
    seed(&st).await;
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);

    for uri in [
        "/api/products?filter[supplier_note]=pays%20late",
        "/api/products?filter[supplier_note][contains]=late",
        "/api/products?filter[supplier_note][ne]=x",
        "/api/products?filter[supplier_note][in]=pays%20late",
        "/api/products?sort=supplier_note",
        "/api/products?sort=-supplier_note",
    ] {
        let (code, body) = send(&app, Some(&till), "GET", uri, None).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{uri}: {body}");
        // The same answer as a column that does not exist, and the list of known fields
        // leaves the hidden one out.
        assert!(body.contains("not a sortable/filterable field"), "{body}");
        assert!(!body.contains("pays late"), "{body}");
        let known = body.split("known fields:").nth(1).unwrap_or_default();
        assert!(!known.contains("supplier_note"), "{body}");
        let (code, _) = send(&app, Some(&boss), "GET", uri, None).await;
        assert_eq!(code, StatusCode::OK, "{uri}");
    }
    // Anonymous: `stock` is hidden too.
    let (code, _) = send(&app, None, "GET", "/api/products?filter[stock][gt]=1", None).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) = send(
        &app,
        Some(&till),
        "GET",
        "/api/products?filter[stock][gt]=1",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
}

#[tokio::test]
async fn csv_has_no_column_for_a_hidden_column() {
    let st = state().await;
    let app = app(st.clone());
    seed(&st).await;
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);

    let (_, anon) = send(&app, None, "GET", "/api/products?format=csv", None).await;
    let (_, cashier) = send(&app, Some(&till), "GET", "/api/products?format=csv", None).await;
    let (_, manager) = send(&app, Some(&boss), "GET", "/api/products?format=csv", None).await;
    assert!(anon.starts_with("Id,Name\r\n"), "{anon}");
    assert!(cashier.starts_with("Id,Name,Stock\r\n"), "{cashier}");
    assert!(
        manager.starts_with("Id,Name,Supplier note,Stock\r\n"),
        "{manager}"
    );
    assert!(!anon.contains("pays late") && !cashier.contains("pays late"));
    assert!(manager.contains("pays late"));
    assert!(!anon.contains(",12") && cashier.contains(",12"));
}

#[tokio::test]
async fn a_viewer_who_cannot_read_a_column_cannot_write_it() {
    let st = state().await;
    let app = app(st.clone());
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);

    // The cashier sends the note: it is dropped, and the response shows neither column it hides.
    let (code, body) = send(
        &app,
        Some(&till),
        "POST",
        "/api/products",
        Some(json!({"name": "Jam", "supplier_note": "forged", "stock": 3})),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert!(json(&body).get("supplier_note").is_none(), "{body}");
    assert_eq!(json(&body)["stock"], 3);
    let id = json(&body)["id"].as_str().unwrap().to_string();
    let stored = st
        .repo()
        .fetch::<Product>(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.supplier_note, "", "the note was not written");

    // An update by the cashier leaves the stored note alone.
    st.repo()
        .update_with::<Product>(
            stored.id,
            Changeset::new().put(Product::SUPPLIER_NOTE, "real"),
        )
        .await
        .unwrap();
    let (code, body) = send(
        &app,
        Some(&till),
        "PATCH",
        &format!("/api/products/{id}"),
        Some(json!({"supplier_note": "forged", "stock": 4})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(json(&body).get("supplier_note").is_none(), "{body}");
    let stored = st
        .repo()
        .fetch::<Product>(stored.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.supplier_note, "real");
    assert_eq!(stored.stock, 4);

    // The manager may write it.
    let (code, body) = send(
        &app,
        Some(&boss),
        "PATCH",
        &format!("/api/products/{id}"),
        Some(json!({"supplier_note": "edited"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(json(&body)["supplier_note"], "edited");
}

#[tokio::test]
async fn the_schema_documents_mark_the_column_for_every_viewer() {
    let doc = mount().document(OpenApiInfo::default());
    let text = doc.to_string();
    let output = &doc["components"]["schemas"]["ProductOutput"]["properties"];
    assert_eq!(output["supplier_note"]["x-read-restricted"], true, "{text}");
    assert_eq!(output["stock"]["x-read-restricted"], true, "{text}");
    assert!(output["name"].get("x-read-restricted").is_none(), "{text}");
    let input = &doc["components"]["schemas"]["ProductCreate"]["properties"];
    assert_eq!(input["supplier_note"]["x-read-restricted"], true, "{text}");
    let filter = text.matches("\"x-read-restricted\":true").count();
    assert!(filter >= 6, "the filter parameters are marked too: {text}");

    let st = state().await;
    let app = app(st);
    let (code, body) = send(&app, None, "GET", "/api/products/schema", None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let schema = json(&body);
    let marked = |list: &str, name: &str| {
        schema[list]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .map(|f| f["x-read-restricted"] == true)
    };
    assert_eq!(marked("fields", "supplier_note"), Some(true), "{body}");
    assert_eq!(marked("queryable_fields", "stock"), Some(true), "{body}");
    assert_eq!(marked("fields", "name"), Some(false), "{body}");
}

#[tokio::test]
async fn the_trail_shows_no_value_of_a_hidden_column_to_a_viewer_who_cannot_read_it() {
    let st = state().await;
    let row = seed(&st).await;
    st.repo()
        .update_with::<Product>(
            row.id,
            Changeset::new().put(Product::SUPPLIER_NOTE, "later"),
        )
        .await
        .unwrap();
    // Anonymous reads neither column; a viewer with no role reads no note.
    let cashier = Actor::Anonymous;
    let trusted = st.repo().audit_log::<Product>(row.id).await.unwrap();
    assert!(
        trusted
            .iter()
            .any(|e| e.change("supplier_note").is_some_and(|c| c.after.is_some())),
        "the trusted trail has the values: {trusted:?}"
    );
    let seen = st
        .repo()
        .audit_entries()
        .resource::<Product>()
        .readable_by(cashier)
        .row(row.id)
        .all()
        .await
        .unwrap();
    assert_eq!(seen.len(), trusted.len());
    for entry in &seen {
        assert_eq!(entry.actor, AuditActor::System);
        let note = entry
            .change("supplier_note")
            .expect("the field still changed");
        assert!(
            note.redacted && note.before.is_none() && note.after.is_none(),
            "{entry:?}"
        );
        // A column that the viewer may read keeps its values.
        if let Some(name) = entry.change("name") {
            assert!(!name.redacted && name.after.is_some(), "{entry:?}");
        }
        assert!(
            entry
                .change("stock")
                .is_none_or(|c| c.redacted && c.after.is_none())
        );
    }
    // `System` reads everything through the same call.
    let all = st
        .repo()
        .audit_entries()
        .resource::<Product>()
        .readable_by(Actor::System)
        .row(row.id)
        .all()
        .await
        .unwrap();
    assert_eq!(all, trusted);
}

#[tokio::test]
async fn system_and_the_trusted_repo_see_every_column() {
    let st = state().await;
    let row = seed(&st).await;
    // The trusted repo returns the model itself.
    let model = st.repo().fetch::<Product>(row.id).await.unwrap().unwrap();
    assert_eq!(model.supplier_note, "pays late");
    let schema = Product::resource_schema();
    let value = serde_json::to_value(&model).unwrap();
    let kept = onrush_orm::project(schema, value.clone(), &Actor::System);
    assert_eq!(kept["supplier_note"], "pays late");
    assert!(
        onrush_orm::project(schema, value, &Actor::Anonymous)
            .get("supplier_note")
            .is_none()
    );
    assert!(schema.hidden_for(&Actor::System).is_empty());
    assert_eq!(
        schema.hidden_for(&Actor::Anonymous),
        ["supplier_note", "stock"]
    );
}

#[tokio::test]
async fn a_nested_mount_follows_the_read_rule_too() {
    let st = state().await;
    let app = app(st.clone());
    let shelf = st
        .repo()
        .create_with::<Shelf>(Changeset::new().put(Shelf::NAME, "A"))
        .await
        .unwrap();
    let slot = st
        .repo()
        .create_with::<Slot>(
            Changeset::new()
                .put(Slot::LABEL, "A1")
                .put(Slot::CODE, "vault")
                .put(Slot::SHELF_ID, shelf.id),
        )
        .await
        .unwrap();
    let (boss, till) = (staff(&st, "manager").await, staff(&st, "cashier").await);
    let base = format!("/api/shelves/{}/slots", shelf.id);
    for (who, code) in [(&till, false), (&boss, true)] {
        let (status, body) = send(&app, Some(who), "GET", &base, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            json(&body)["items"][0].get("code").is_some(),
            code,
            "{body}"
        );
        let (status, body) =
            send(&app, Some(who), "GET", &format!("{base}/{}", slot.id), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(json(&body).get("code").is_some(), code, "{body}");
        let (status, body) = send(&app, Some(who), "GET", &format!("{base}?sort=code"), None).await;
        assert_eq!(status.is_success(), code, "{body}");
        let (status, body) = send(
            &app,
            Some(who),
            "POST",
            &base,
            Some(json!({"label": "A2", "code": "forged"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(json(&body).get("code").is_some(), code, "{body}");
    }
    let codes: Vec<String> = st
        .repo()
        .list::<Slot>()
        .await
        .unwrap()
        .into_iter()
        .filter(|s| s.label == "A2")
        .map(|s| s.code)
        .collect();
    let mut codes = codes;
    codes.sort();
    assert_eq!(codes, ["", "forged"], "the cashier's code is dropped");
}
