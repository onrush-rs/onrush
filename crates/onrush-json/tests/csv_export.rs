//! CSV export of the JSON list (`?format=csv`, ADR 0034): the same rows, scope and columns as the
//! JSON list, streamed, with no page cap, a hard maximum and protection against spreadsheet
//! formulas. Runs on `TEST_DATABASE_URL` or in-memory SQLite.

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use onrush_core::Config;
use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Decimal, Filter, Repo, Resource, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, shared};
use serde_json::Value;
use tower::ServiceExt;

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, toasty::Model, Resource)]
#[table = "csv_entries"]
struct Entry {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "Item name")]
    name: String,
    note: String,
    qty: i64,
    price: Decimal,
    // Presentation only: `hide` changes the HTML pages, never the file.
    #[rush(hide(index, show, form))]
    code: String,
    #[rush(private)]
    secret: Option<String>,
}

/// Actor-aware: each owner reads only their own rows.
#[derive(Clone, toasty::Model, Resource)]
#[table = "csv_mine"]
struct Mine {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[rush(actor)]
    owner_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "csv_folders"]
struct Folder {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    docs: onrush_orm::HasMany<Doc>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "csv_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(parent)]
    #[index]
    folder_id: Uuid,
    #[rush(actor)]
    writer_id: i64,
    #[belongs_to(key = folder_id, references = id)]
    folder: onrush_orm::BelongsTo<Folder>,
}

/// A read policy wider than the owner rule, and no anonymous reader.
#[derive(Clone, toasty::Model, Resource)]
#[table = "csv_boards"]
#[rush(sign_in_required)]
struct Board {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[rush(readonly)]
    shared: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[actions]
impl Board {
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Board> {
        Filter::owned_by(actor).or(Board::SHARED.eq(true))
    }
}

struct Rig {
    _guard: tokio::sync::MutexGuard<'static, ()>,
    state: AppState,
    app: axum::Router,
}

async fn rig() -> Rig {
    let guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = Repo::builder()
        .register::<Entry>()
        .register::<Mine>()
        .register::<Folder>()
        .register::<Doc>()
        .register::<Board>()
        .connect(&url)
        .await
        .unwrap_or_else(|e| panic!("could not connect to {url}: {e}"));
    let mut conn = repo.db().connection().await.unwrap();
    for table in [
        "csv_boards",
        "csv_docs",
        "csv_folders",
        "csv_mine",
        "csv_entries",
    ] {
        let _ = toasty::sql::statement(format!("DROP TABLE IF EXISTS {table} CASCADE"))
            .exec(&mut conn)
            .await;
    }
    drop(conn);
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let app = JsonApi::new()
        .resource::<Entry>("/api/entries")
        .resource::<Mine>("/api/mine")
        .resource::<Folder>("/api/folders")
        .resource::<Doc>("/api/folders/{folder_id}/docs")
        .resource::<Board>("/api/boards")
        .into_router()
        .layer(axum::Extension(shared(AllowAll)))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state.clone());
    Rig {
        _guard: guard,
        state,
        app,
    }
}

fn auth(user_id: i64) -> String {
    let s = onrush_web::session::Session::empty();
    s.put(onrush_web::session::USER_ID_KEY, user_id.to_string());
    format!(
        "{}={}",
        onrush_web::session::cookie_name(false),
        s.sign(&Config::for_test().secret_key_base)
    )
}

async fn get(
    app: &axum::Router,
    who: Option<&str>,
    accept: Option<&str>,
    uri: &str,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = who {
        req = req.header("cookie", cookie);
    }
    if let Some(accept) = accept {
        req = req.header("accept", accept);
    }
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = to_bytes(body, 64 << 20).await.unwrap_or_default();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn entry(state: &AppState, name: &str, note: &str, qty: i64, price: &str) -> Entry {
    state
        .repo()
        .create_with::<Entry>(
            Changeset::new()
                .put(Entry::NAME, name)
                .put(Entry::NOTE, note)
                .put(Entry::QTY, qty)
                .put(Entry::PRICE, price.parse::<Decimal>().unwrap())
                .put(Entry::CODE, "C-1")
                .put(Entry::SECRET, Some("hunter2".to_string())),
        )
        .await
        .unwrap()
}

fn lines(csv: &str) -> Vec<&str> {
    csv.split("\r\n").filter(|l| !l.is_empty()).collect()
}

#[tokio::test]
async fn csv_has_the_json_columns_titles_and_no_private_column() {
    let rig = rig().await;
    entry(&rig.state, "Pen", "plain", 3, "1.50").await;
    let (status, headers, body) = get(&rig.app, None, None, "/api/entries?format=csv").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"csv_entries.csv\""
    );
    let rows = lines(&body);
    // The title is the header; a column without one is humanized. `hide(..)` does not hide.
    assert_eq!(rows[0], "Id,Item name,Note,Qty,Price,Code");
    assert_eq!(rows.len(), 2, "{body}");
    assert!(rows[1].ends_with(",Pen,plain,3,1.50,C-1"), "{body}");
    assert!(
        !body.contains("hunter2") && !body.contains("secret"),
        "{body}"
    );

    // The JSON list has the same columns (plus the private one stripped).
    let (_, _, json) = get(&rig.app, None, None, "/api/entries").await;
    let json: Value = serde_json::from_str(&json).unwrap();
    let mut keys: Vec<&str> = json["items"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut csv_keys: Vec<&str> = vec!["id", "name", "note", "qty", "price", "code"];
    csv_keys.sort_unstable();
    assert_eq!(keys, csv_keys);

    // `headers=names` gives the column names.
    let (_, _, body) = get(
        &rig.app,
        None,
        None,
        "/api/entries?format=csv&headers=names",
    )
    .await;
    assert_eq!(lines(&body)[0], "id,name,note,qty,price,code");
    let (status, _, _) = get(&rig.app, None, None, "/api/entries?format=csv&headers=x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn accept_text_csv_and_format_csv_are_the_same_export() {
    let rig = rig().await;
    entry(&rig.state, "Pen", "a", 1, "1.00").await;
    let (_, _, by_query) = get(&rig.app, None, None, "/api/entries?format=csv").await;
    let (status, headers, by_accept) = get(&rig.app, None, Some("text/csv"), "/api/entries").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/csv; charset=utf-8");
    assert_eq!(by_query, by_accept);
    // The query wins over the header; an unknown format is a 400.
    let (_, headers, _) = get(&rig.app, None, Some("text/csv"), "/api/entries?format=json").await;
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    let (status, _, _) = get(&rig.app, None, None, "/api/entries?format=xml").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn filters_and_sort_of_the_json_list_apply() {
    let rig = rig().await;
    for (name, qty) in [("a", 5), ("b", 1), ("c", 9), ("d", 5)] {
        entry(&rig.state, name, "n", qty, "1.00").await;
    }
    let (status, _, body) = get(
        &rig.app,
        None,
        None,
        "/api/entries?format=csv&headers=names&filter[qty]=5&sort=-name",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<&str> = lines(&body)[1..]
        .iter()
        .map(|l| l.split(',').nth(1).unwrap())
        .collect();
    assert_eq!(names, ["d", "a"]);
    // A bad filter is the same 400 as on the JSON list.
    let (status, _, _) = get(
        &rig.app,
        None,
        None,
        "/api/entries?format=csv&filter[nope]=1",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn formulas_are_defused_and_plain_numbers_keep_their_sign() {
    let rig = rig().await;
    entry(
        &rig.state,
        "=HYPERLINK(\"http://evil\")",
        "@SUM(A1)",
        -4,
        "-12.50",
    )
    .await;
    entry(&rig.state, "-1+1", "+cmd", 0, "0.00").await;
    entry(&rig.state, "a,b", "say \"hi\"\nnow", 1, "1.00").await;
    let (_, _, body) = get(
        &rig.app,
        None,
        None,
        "/api/entries?format=csv&headers=names",
    )
    .await;
    // Every cell that starts with a formula character has a leading quote.
    assert!(
        body.contains("\"'=HYPERLINK(\"\"http://evil\"\")\""),
        "{body}"
    );
    assert!(body.contains("'@SUM(A1)"), "{body}");
    assert!(body.contains("'-1+1"), "{body}");
    assert!(body.contains("'+cmd"), "{body}");
    // A number is not a formula: the sign stays.
    assert!(body.contains(",-4,-12.50,"), "{body}");
    // RFC 4180 quoting.
    assert!(body.contains("\"a,b\""), "{body}");
    assert!(body.contains("\"say \"\"hi\"\"\nnow\""), "{body}");
}

#[tokio::test]
async fn there_is_no_page_cap_and_the_windows_join_without_a_gap() {
    let rig = rig().await;
    // More than the JSON page cap (100) and more than one window (500).
    let total: usize = 1_130;
    for i in 0..total {
        entry(&rig.state, &format!("n{i:05}"), "x", 1, "1.00").await;
    }
    let (status, _, body) = get(
        &rig.app,
        None,
        None,
        "/api/entries?format=csv&headers=names&sort=name&per_page=5",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = lines(&body);
    assert_eq!(
        rows.len(),
        total + 1,
        "header plus every row; per_page is ignored"
    );
    let names: Vec<&str> = rows[1..]
        .iter()
        .map(|l| l.split(',').nth(1).unwrap())
        .collect();
    let expected: Vec<String> = (0..total).map(|i| format!("n{i:05}")).collect();
    assert_eq!(
        names,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    // The JSON list of the same table is still capped.
    let (_, _, json) = get(&rig.app, None, None, "/api/entries?per_page=99999").await;
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["items"].as_array().unwrap().len(), 100);
}

#[tokio::test]
async fn a_larger_export_than_the_maximum_is_refused_before_it_starts() {
    let rig = rig().await;
    for i in 0..5 {
        entry(&rig.state, &format!("n{i}"), "x", 1, "1.00").await;
    }
    let session = onrush_web::session::Session::empty();
    let viewer = onrush_web::csv::ExportViewer {
        actor: Actor::System,
        impersonator: None,
        session: &session,
        policy: None,
        zone: onrush_core::time::TimeZone::utc(),
        locale: None,
    };
    let list = onrush_orm::ListQuery::parse::<Entry>(&Default::default(), 25, 100).unwrap();
    let refused = onrush_web::csv::respond_with_max::<Entry>(
        rig.state.repo().clone(),
        onrush_orm::ExportScope::Trusted,
        list,
        true,
        &viewer,
        4,
    )
    .await;
    let err = refused.expect_err("5 rows over a maximum of 4");
    assert!(err.to_string().contains("maximum is 4"), "{err}");

    // At the maximum it passes, and a stream that ends at the maximum is complete.
    let list = onrush_orm::ListQuery::parse::<Entry>(&Default::default(), 25, 100).unwrap();
    let ok = onrush_web::csv::respond_with_max::<Entry>(
        rig.state.repo().clone(),
        onrush_orm::ExportScope::Trusted,
        list,
        true,
        &viewer,
        5,
    )
    .await
    .unwrap();
    let body = to_bytes(ok.into_body(), 1 << 20).await.unwrap();
    assert_eq!(lines(&String::from_utf8_lossy(&body)).len(), 6);
}

#[tokio::test]
async fn an_actor_aware_resource_exports_only_the_rows_the_actor_reads() {
    let rig = rig().await;
    for (label, owner) in [("mine-1", 1), ("theirs", 2), ("mine-2", 1)] {
        rig.state
            .repo()
            .create_with::<Mine>(
                Changeset::new()
                    .put(Mine::LABEL, label)
                    .put(Mine::OWNER_ID, owner as i64),
            )
            .await
            .unwrap();
    }
    let (status, _, body) = get(
        &rig.app,
        Some(&auth(1)),
        None,
        "/api/mine?format=csv&headers=names&sort=label",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let labels: Vec<&str> = lines(&body)[1..]
        .iter()
        .map(|l| l.split(',').nth(1).unwrap())
        .collect();
    assert_eq!(labels, ["mine-1", "mine-2"]);
    // The JSON list says the same thing.
    let (_, _, json) = get(&rig.app, Some(&auth(1)), None, "/api/mine?sort=label").await;
    let json: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json["items"].as_array().unwrap().len(), 2);
    // Anonymous: the same refusal as the JSON list, never rows.
    let (json_status, _, _) = get(&rig.app, None, None, "/api/mine").await;
    let (csv_status, _, csv_body) = get(&rig.app, None, None, "/api/mine?format=csv").await;
    assert_eq!(csv_status, json_status);
    assert!(!csv_body.contains("mine-1"), "{csv_body}");
}

#[tokio::test]
async fn a_nested_export_is_narrowed_to_the_parent_and_a_hidden_parent_is_404() {
    let rig = rig().await;
    let mut folders = Vec::new();
    for owner in [1, 2] {
        folders.push(
            rig.state
                .repo()
                .create_with::<Folder>(
                    Changeset::new()
                        .put(Folder::NAME, "f")
                        .put(Folder::OWNER_ID, owner as i64),
                )
                .await
                .unwrap(),
        );
    }
    for (i, folder) in folders.iter().enumerate() {
        for n in 0..2 {
            rig.state
                .repo()
                .create_with::<Doc>(
                    Changeset::new()
                        .put(Doc::TITLE, format!("doc-{i}-{n}"))
                        .put(Doc::FOLDER_ID, folder.id)
                        .put(Doc::WRITER_ID, (i + 1) as i64),
                )
                .await
                .unwrap();
        }
    }
    let uri = format!(
        "/api/folders/{}/docs?format=csv&headers=names&sort=title",
        folders[0].id
    );
    let (status, _, body) = get(&rig.app, Some(&auth(1)), None, &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("doc-0-0") && body.contains("doc-0-1"),
        "{body}"
    );
    assert!(!body.contains("doc-1-"), "{body}");
    // A parent the actor cannot read: 404 before any row.
    let (status, _, body) = get(&rig.app, Some(&auth(2)), None, &uri).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[test]
fn openapi_lists_the_csv_format() {
    let doc = JsonApi::new()
        .resource::<Entry>("/api/entries")
        .document(OpenApiInfo::default());
    let list = &doc["paths"]["/api/entries"]["get"];
    let params = list["parameters"].as_array().unwrap();
    let format = params.iter().find(|p| p["name"] == "format").unwrap();
    assert_eq!(format["schema"]["enum"], serde_json::json!(["json", "csv"]));
    assert!(params.iter().any(|p| p["name"] == "headers"));
    assert!(list["responses"]["200"]["content"]["text/csv"].is_object());
}

#[tokio::test]
async fn a_read_policy_and_sign_in_required_hold_for_the_csv() {
    let rig = rig().await;
    for (label, shared, owner) in [
        ("own-private", false, 1),
        ("other-shared", true, 2),
        ("other-private", false, 2),
    ] {
        rig.state
            .repo()
            .create_with::<Board>(
                Changeset::new()
                    .put(Board::LABEL, label)
                    .put(Board::SHARED, shared)
                    .put(Board::OWNER_ID, owner as i64),
            )
            .await
            .unwrap();
    }
    let (status, _, body) = get(
        &rig.app,
        Some(&auth(1)),
        None,
        "/api/boards?format=csv&headers=names&sort=label",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let labels: Vec<&str> = lines(&body)[1..]
        .iter()
        .map(|l| l.split(',').nth(1).unwrap())
        .collect();
    assert_eq!(labels, ["other-shared", "own-private"]);
    // `sign_in_required`: anonymous gets the status of the JSON list, and no row.
    let (json_status, _, _) = get(&rig.app, None, None, "/api/boards").await;
    let (csv_status, _, csv_body) = get(&rig.app, None, None, "/api/boards?format=csv").await;
    assert_eq!(json_status, StatusCode::UNAUTHORIZED);
    assert_eq!(csv_status, json_status);
    assert!(!csv_body.contains("shared"), "{csv_body}");
}

/// The JSON API is deny-by-default: without an edge policy, a resource that is not actor-aware
/// exports nothing, as its JSON list shows nothing.
#[tokio::test]
async fn without_an_edge_policy_a_trusted_resource_exports_nothing() {
    let rig = rig().await;
    entry(&rig.state, "Widget", "n", 1, "1.00").await;
    let bare = JsonApi::new()
        .resource::<Entry>("/api/entries")
        .into_router()
        .layer(axum::middleware::from_fn_with_state(
            rig.state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(rig.state.clone());
    let (json_status, _, _) = get(&bare, Some(&auth(1)), None, "/api/entries").await;
    for uri in ["/api/entries?format=csv"] {
        let (status, _, body) = get(&bare, Some(&auth(1)), None, uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(status, json_status);
        assert!(!body.contains("Widget"), "{body}");
    }
    let (status, _, body) = get(&bare, Some(&auth(1)), Some("text/csv"), "/api/entries").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.contains("Widget"), "{body}");
}

#[tokio::test]
async fn the_list_varies_on_accept_for_json_and_csv() {
    let rig = rig().await;
    entry(&rig.state, "Pen", "plain", 3, "1.50").await;
    let (_, json, _) = get(&rig.app, None, None, "/api/entries").await;
    assert_eq!(json["vary"], "Accept");
    let (_, csv, _) = get(&rig.app, None, Some("text/csv"), "/api/entries").await;
    assert_eq!(csv["content-type"], "text/csv; charset=utf-8");
    assert_eq!(csv["vary"], "Accept");
}

#[tokio::test]
async fn an_export_that_grows_past_the_maximum_while_it_streams_ends_with_an_error() {
    let rig = rig().await;
    for i in 0..4 {
        entry(&rig.state, &format!("n{i}"), "x", 1, "1.00").await;
    }
    let session = onrush_web::session::Session::empty();
    let viewer = onrush_web::csv::ExportViewer {
        actor: Actor::System,
        impersonator: None,
        session: &session,
        policy: None,
        zone: onrush_core::time::TimeZone::utc(),
        locale: None,
    };
    let list = onrush_orm::ListQuery::parse::<Entry>(&Default::default(), 25, 100).unwrap();
    // Four rows and a maximum of four: the count passes. The next window is read only after the
    // client takes the first chunk, so a row that another writer adds before then is seen.
    let response = onrush_web::csv::respond_with_max::<Entry>(
        rig.state.repo().clone(),
        onrush_orm::ExportScope::Trusted,
        list,
        true,
        &viewer,
        4,
    )
    .await
    .unwrap();
    // Give the writer task every chance to run ahead. It must wait for the client: a body that
    // read the next window now would miss the row below and end as a complete-looking file.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    entry(&rig.state, "late", "x", 1, "1.00").await;
    // A body that stopped quietly would look like a complete file of four rows.
    assert!(
        to_bytes(response.into_body(), 1 << 20).await.is_err(),
        "the body must end with an error"
    );
}
