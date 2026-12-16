//! `Mcp::resource_without` (ADR 0023): a mount leaves out the tools of the listed operations.
//! The typed edge policy also sees a `ResourceRef` and the token scopes.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use onrush_core::{Action, AnyId, Config, Result as CoreResult};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{AllowAll, AuthzContext, Policy, ResourceRef, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(readonly)]
    paid: bool,
}

#[actions]
impl Order {
    /// Open an order.
    #[action]
    fn open() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::LABEL, "open"))
    }

    /// Pay an order.
    #[action]
    fn pay(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Order::PAID, true))
    }
}

#[derive(Clone, toasty::Model, Resource)]
struct Tab {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(readonly)]
    closed: bool,
}

#[actions]
impl Tab {
    /// Close a tab.
    #[action(many)]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Tab::CLOSED, true))
    }
}

async fn state() -> AppState {
    let repo = Repo::builder()
        .register::<Order>()
        .register::<Tab>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    AppState::new(&Config::for_test(), repo, PubSub::new())
}

async fn rpc(app: &Router, body: Value) -> Value {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    for (name, value) in onrush_mcp::standard_headers(&body) {
        req = req.header(name, value);
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    if resp.status() != StatusCode::OK {
        return json!({ "isError": true });
    }
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["result"].clone()
}

async fn call(app: &Router, name: &str, args: Value) -> Value {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    rpc(
        app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params }),
    )
    .await
}

async fn tool_names(app: &Router) -> Vec<String> {
    let mut params = json!({});
    params["_meta"] = onrush_mcp::request_meta();
    let listed = rpc(
        app,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params }),
    )
    .await;
    let mut names: Vec<String> = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_mount_without_create_and_destroy_has_no_such_tools() {
    let state = state().await;
    let app = Mcp::new("pos")
        .resource_without::<Order>([Action::Create, Action::Destroy])
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());
    assert_eq!(
        tool_names(&app).await,
        [
            "order_list",
            "order_open",
            "order_pay",
            "order_show",
            "order_update"
        ]
    );
    let refused = call(&app, "order_create", json!({ "label": "x" })).await;
    assert!(
        refused["isError"] == true || refused.is_null(),
        "order_create must not run: {refused}"
    );
    assert_eq!(state.repo().count::<Order>().await.unwrap(), 0);
}

#[tokio::test]
async fn a_typed_action_is_left_out_by_name() {
    let app = Mcp::new("pos")
        .resource_without::<Order>([Action::Custom("pay")])
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state().await);
    let names = tool_names(&app).await;
    assert!(names.contains(&"order_open".to_string()), "{names:?}");
    assert!(!names.contains(&"order_pay".to_string()), "{names:?}");
}

#[tokio::test]
async fn a_left_out_action_cannot_be_called_by_name() {
    let state = state().await;
    let order = state
        .repo()
        .create_with::<Order>(Changeset::new().put(Order::LABEL, "o"))
        .await
        .unwrap();
    let app = Mcp::new("pos")
        .resource_without::<Order>([Action::Custom("pay"), Action::Update])
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());
    for (tool, args) in [
        ("order_pay", json!({ "id": order.id.to_string() })),
        (
            "order_update",
            json!({ "id": order.id.to_string(), "label": "changed" }),
        ),
    ] {
        let refused = call(&app, tool, args).await;
        assert!(
            refused["isError"] == true || refused.is_null(),
            "{tool} must not run: {refused}"
        );
    }
    let stored = state
        .repo()
        .fetch::<Order>(order.id)
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.paid);
    assert_eq!(stored.label, "o");
}

#[tokio::test]
async fn the_many_twin_goes_with_its_action() {
    let state = state().await;
    let tab = state
        .repo()
        .create_with::<Tab>(Changeset::new().put(Tab::CLOSED, false))
        .await
        .unwrap();
    let app = Mcp::new("pos")
        .resource_without::<Tab>([Action::Custom("close")])
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state.clone());
    let names = tool_names(&app).await;
    assert!(names.contains(&"tab_list".to_string()), "{names:?}");
    assert!(
        !names.iter().any(|n| n.starts_with("tab_close")),
        "{names:?}"
    );
    let refused = call(
        &app,
        "tab_close_many",
        json!({ "ids": [tab.id.to_string()] }),
    )
    .await;
    assert!(refused["isError"] == true || refused.is_null(), "{refused}");
    assert!(
        !state
            .repo()
            .fetch::<Tab>(tab.id)
            .await
            .unwrap()
            .unwrap()
            .closed
    );
    // The full mount has both tools.
    let full = Mcp::new("pos")
        .resource::<Tab>()
        .routes("/mcp")
        .layer(Extension(shared(AllowAll)))
        .with_state(state);
    let names = tool_names(&full).await;
    assert!(names.contains(&"tab_close".to_string()), "{names:?}");
    assert!(names.contains(&"tab_close_many".to_string()), "{names:?}");
}

#[test]
#[should_panic(expected = "the resource has no typed action `create`")]
fn a_built_in_name_as_a_typed_action_is_refused() {
    // `Custom("create")` names no typed action: the built-in tool is `Action::Create`.
    let _ = Mcp::new("pos").resource_without::<Order>([Action::Custom("create")]);
}

#[test]
#[should_panic(expected = "the resource has no typed action `payy`")]
fn a_misspelled_typed_action_is_a_startup_panic() {
    let _ = Mcp::new("pos").resource_without::<Order>([Action::Custom("payy")]);
}

/// The typed policy matches by type, and an unmatched resource is the policy's own decision.
struct OnlyOrders;

#[async_trait::async_trait]
impl Policy for OnlyOrders {
    async fn authorize(
        &self,
        ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> CoreResult<()> {
        assert_eq!(resource.name(), "Order");
        assert!(resource.schema().is_some());
        assert!(ctx.scopes.is_empty() && !ctx.has_scope("x"));
        if resource.is::<Order>() {
            Ok(())
        } else {
            Err(onrush_core::Error::forbidden("no"))
        }
    }
}

#[tokio::test]
async fn a_policy_matches_the_resource_by_type() {
    let state = state().await;
    let app = Mcp::new("pos")
        .resource::<Order>()
        .routes("/mcp")
        .layer(Extension(shared(OnlyOrders)))
        .with_state(state.clone());
    let listed = call(&app, "order_list", json!({})).await;
    assert_ne!(listed["isError"], true, "{listed}");
}

#[test]
fn a_resource_ref_compares_by_resource() {
    assert!(ResourceRef::of::<Order>().is::<Order>());
    assert_eq!(ResourceRef::of::<Order>(), ResourceRef::of::<Order>());
    // A named reference is never the typed resource, also with the same name.
    assert_ne!(ResourceRef::of::<Order>(), ResourceRef::named("Order"));
    assert!(!ResourceRef::named("Order").is::<Order>());
    assert!(!ResourceRef::of::<Order>().is_named("Order"));
    assert!(ResourceRef::named("Order").is_named("Order"));
    assert_eq!(ResourceRef::named("Reports"), ResourceRef::named("Reports"));
    assert_ne!(ResourceRef::named("Reports"), ResourceRef::of::<Order>());
    assert_eq!(format!("{}", ResourceRef::of::<Order>()), "Order");
    assert_eq!(
        format!("{:?}", ResourceRef::of::<Order>()),
        "ResourceRef(Order)"
    );
    assert_eq!(
        format!("{:?}", ResourceRef::named("Order")),
        "ResourceRef::named(\"Order\")"
    );
}
