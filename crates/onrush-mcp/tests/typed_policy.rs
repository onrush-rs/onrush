//! The typed edge policy on the MCP edge (ADR 0023): every generated tool asks the policy about
//! its own resource. A policy that allows only `Post` refuses `Comment`, and the reverse. A
//! resource with the same struct name in another module, on another endpoint, is a different
//! resource.

use std::collections::BTreeMap;

use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, ResourceRef, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "mtp_posts"]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
}

#[actions]
impl Post {
    /// Publish a post.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::STATUS, "published"))
    }

    /// Start a draft.
    #[action(args(Post::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::STATUS, "draft"))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mtp_comments"]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
}

#[actions]
impl Comment {
    /// Publish a comment.
    #[action(many)]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Comment::STATUS, "published"))
    }

    /// Start a draft.
    #[action(args(Comment::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Comment::STATUS, "draft"))
    }
}

/// A second `Post`: the same struct name and schema name, another type.
mod other {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Changeset, Resource, Result, actions, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "mtp_other_posts"]
    pub struct Post {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        #[rush(readonly)]
        pub status: String,
    }

    #[actions]
    impl Post {
        /// Publish a post.
        #[action(many)]
        fn publish(&self) -> Result<Changeset<Self>> {
            Ok(Changeset::new().put(Post::STATUS, "published"))
        }

        /// Start a draft.
        #[action(args(Post::TITLE))]
        fn draft() -> Result<Changeset<Self>> {
            Ok(Changeset::new().put(Post::STATUS, "draft"))
        }
    }
}

/// Allows only the resources that the function accepts.
struct Only(fn(&ResourceRef) -> bool);

#[async_trait::async_trait]
impl Policy for Only {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        _action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        if (self.0)(&resource) {
            Ok(())
        } else {
            Err(onrush_core::Error::forbidden("not this resource"))
        }
    }
}

fn title(value: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("title".to_string(), value.to_string())])
}

/// The two endpoints, and for each tool prefix its endpoint and its row.
async fn setup(
    allow: fn(&ResourceRef) -> bool,
) -> (Router, [(&'static str, &'static str, Uuid); 3]) {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .register::<other::Post>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let rows = [
        (
            "/mcp",
            "post",
            repo.create::<Post>(&title("p")).await.unwrap().id,
        ),
        (
            "/mcp",
            "comment",
            repo.create::<Comment>(&title("c")).await.unwrap().id,
        ),
        (
            "/mcp2",
            "post",
            repo.create::<other::Post>(&title("o")).await.unwrap().id,
        ),
    ];
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let app = Mcp::new("one")
        .resource::<Post>()
        .resource::<Comment>()
        .routes("/mcp")
        .merge(Mcp::new("two").resource::<other::Post>().routes("/mcp2"))
        .layer(Extension(shared(Only(allow))))
        .with_state(state);
    (app, rows)
}

/// The tool result, or `None` when the JSON-RPC call itself failed.
async fn call(app: &Router, endpoint: &str, name: &str, args: Value) -> Option<Value> {
    let mut params = json!({ "name": name, "arguments": args });
    params["_meta"] = onrush_mcp::request_meta();
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
    let mut req = Request::builder()
        .method("POST")
        .uri(endpoint)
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
        return None;
    }
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    Some(v["result"].clone())
}

/// Each tool of each resource, with `true` when it ran (no tool error).
async fn passes(
    app: &Router,
    rows: &[(&'static str, &'static str, Uuid); 3],
) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for (endpoint, prefix, id) in rows {
        let id = id.to_string();
        let calls = [
            ("list", json!({})),
            ("show", json!({ "id": id })),
            ("create", json!({ "title": "n" })),
            ("update", json!({ "id": id, "title": "u" })),
            ("publish", json!({ "id": id })),
            ("publish_many", json!({ "ids": [id] })),
            ("draft", json!({ "title": "d" })),
            ("destroy", json!({ "id": id })),
        ];
        for (tool, args) in calls {
            let name = format!("{prefix}_{tool}");
            let result = call(app, endpoint, &name, args)
                .await
                .unwrap_or_else(|| panic!("{endpoint} {name}: the call failed"));
            let passed = result["isError"] != true;
            if !passed {
                let text = result.to_string();
                assert!(
                    text.contains("not this resource"),
                    "{endpoint} {name}: {text}"
                );
            }
            out.push((format!("{endpoint} {name}"), passed));
        }
    }
    out
}

fn only(allowed: &str, got: &[(String, bool)]) {
    for (call, passed) in got {
        assert_eq!(*passed, call.starts_with(allowed), "{call}: {got:?}");
    }
}

#[tokio::test]
async fn a_policy_for_post_refuses_comment_and_the_other_post() {
    let (app, rows) = setup(|r| r.is::<Post>()).await;
    only("/mcp post_", &passes(&app, &rows).await);
}

#[tokio::test]
async fn a_policy_for_comment_refuses_post() {
    let (app, rows) = setup(|r| r.is::<Comment>()).await;
    only("/mcp comment_", &passes(&app, &rows).await);
}

#[tokio::test]
async fn a_policy_for_the_other_post_refuses_the_first_post() {
    let (app, rows) = setup(|r| r.is::<other::Post>()).await;
    only("/mcp2 post_", &passes(&app, &rows).await);
}

#[tokio::test]
async fn a_named_reference_matches_no_resource() {
    let (app, rows) = setup(|r| r.is_named("Post")).await;
    only("nothing", &passes(&app, &rows).await);
}
