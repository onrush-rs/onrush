//! Byte-for-byte snapshot of the MCP edge's `tools/list`: every CRUD tool and typed-action tool
//! of a resource whose actions take an argument of every field type (member, collection and
//! `many` actions; required and nullable arguments).
//!
//! The file under `tests/snapshots/` pins the exact bytes, so a refactor of how an action's
//! arguments become JSON Schema cannot change the contract without a reviewed diff. Run with
//! `UPDATE_SNAPSHOTS=1` to rewrite it after an intended change.

use axum::body::{Body, to_bytes};
use axum::http::Request;
use onrush_core::Config;
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::json;
use tower::ServiceExt;

/// A resource with a writable column of every type.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_snap_kitchens"]
struct Kitchen {
    #[key]
    #[auto]
    id: Uuid,
    /// The display title.
    #[rush(required, min_length = 2, max_length = 40)]
    title: String,
    #[rush(email)]
    contact: Option<String>,
    #[rush(url)]
    site: Option<String>,
    #[rush(one_of = ["memo", "spec"])]
    kind: String,
    #[rush(one_of = ["low", "high"])]
    level: Option<String>,
    #[rush(min = 1, max = 9)]
    qty: i64,
    ratio: f64,
    flag: bool,
    /// Price in euros
    #[rush(decimal, min = 0)]
    price: i64,
    /// When it happens.
    #[rush(datetime)]
    at: i64,
    ref_id: Uuid,
    #[rush(textarea, max_length = 200)]
    note: Option<String>,
    #[rush(readonly)]
    published: bool,
    #[rush(datetime)]
    due: Option<i64>,
}

#[actions]
impl Kitchen {
    /// Take every kind of argument.
    #[action(args(
        Kitchen::TITLE,
        Kitchen::CONTACT,
        Kitchen::SITE,
        Kitchen::KIND,
        Kitchen::LEVEL,
        Kitchen::QTY,
        Kitchen::RATIO,
        Kitchen::FLAG,
        Kitchen::PRICE,
        Kitchen::AT,
        Kitchen::REF_ID,
        Kitchen::NOTE,
        Kitchen::DUE
    ))]
    fn stamp(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Never on an edge.
    #[action(edges(none), args(Kitchen::TITLE, Kitchen::QTY))]
    fn hidden(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Only on the MCP edge.
    #[action(edges(mcp), args(Kitchen::LEVEL))]
    fn tag(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Publish without arguments.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Kitchen::PUBLISHED, true))
    }

    /// Start a kitchen from a title and a quantity.
    #[action(args(Kitchen::TITLE, Kitchen::QTY, Kitchen::PRICE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Re-kind many kitchens at once.
    #[action(many, args(Kitchen::KIND, Kitchen::DUE))]
    fn rekind(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

/// A resource with no typed action: its `/schema` is the schema exactly as it serializes.
#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_snap_plains"]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    name: String,
}

/// Compare `bytes` with `tests/snapshots/{name}`; `UPDATE_SNAPSHOTS=1` rewrites the file.
fn check(name: &str, bytes: &[u8]) {
    let path = format!("{}/tests/snapshots/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert!(
        want == bytes,
        "{name} changed.\n want: {}\n  got: {}",
        String::from_utf8_lossy(&want),
        String::from_utf8_lossy(bytes)
    );
}

#[tokio::test]
async fn tools_list_is_byte_stable() {
    let repo = Repo::builder()
        .register::<Kitchen>()
        .register::<Plain>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let app = Mcp::new("snapshots")
        .resource::<Kitchen>()
        .resource::<Plain>()
        .routes("/mcp")
        .with_state(state);

    let mut body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    body["params"]["_meta"] = onrush_mcp::request_meta();
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let resp = app
        .oneshot(
            req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    check("tools_list.json", &bytes);
}
