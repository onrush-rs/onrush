//! The typed edge policy on the JSON API (ADR 0023): every route asks the policy about its own
//! resource. A policy that allows only `Post` refuses `Comment`, and the reverse. A resource with
//! the same struct name in another module is a different resource.

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::{AnyId, Config};
use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Repo, Resource, Result, actions, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use onrush_web::authz::{Action, AuthzContext, Policy, ResourceRef, shared};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, toasty::Model, Resource)]
#[table = "jtp_posts"]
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
#[table = "jtp_comments"]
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
    #[table = "jtp_other_posts"]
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

async fn setup(allow: fn(&ResourceRef) -> bool) -> (axum::Router, [(&'static str, Uuid); 3]) {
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
            "/api/posts",
            repo.create::<Post>(&title("p")).await.unwrap().id,
        ),
        (
            "/api/comments",
            repo.create::<Comment>(&title("c")).await.unwrap().id,
        ),
        (
            "/api/other_posts",
            repo.create::<other::Post>(&title("o")).await.unwrap().id,
        ),
    ];
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = JsonApi::new()
        .resource::<Post>("/api/posts")
        .resource::<Comment>("/api/comments")
        .resource::<other::Post>("/api/other_posts")
        .into_router()
        .layer(axum::Extension(shared(Only(allow))))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            onrush_web::middleware::api_pipeline,
        ))
        .with_state(state);
    (router, rows)
}

async fn send(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> StatusCode {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&b).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let _ = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    status
}

/// Each route of each mount, with `true` when the policy let it through.
async fn passes(app: &axum::Router, rows: &[(&'static str, Uuid); 3]) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for (base, id) in rows {
        let calls: [(&str, String, Option<Value>); 7] = [
            ("GET", base.to_string(), None),
            ("GET", format!("{base}/{id}"), None),
            ("POST", base.to_string(), Some(json!({ "title": "n" }))),
            (
                "PATCH",
                format!("{base}/{id}"),
                Some(json!({ "title": "u" })),
            ),
            ("POST", format!("{base}/{id}/publish"), Some(json!({}))),
            (
                "POST",
                format!("{base}/publish"),
                Some(json!({ "ids": [id.to_string()] })),
            ),
            (
                "POST",
                format!("{base}/draft"),
                Some(json!({ "title": "d" })),
            ),
        ];
        for (method, uri, body) in calls {
            let status = send(app, method, &uri, body).await;
            assert!(
                status.is_success() || status == StatusCode::FORBIDDEN,
                "{method} {uri}: {status}"
            );
            out.push((format!("{method} {uri}"), status.is_success()));
        }
        let status = send(app, "DELETE", &format!("{base}/{id}"), None).await;
        out.push((format!("DELETE {base}/{id}"), status.is_success()));
    }
    out
}

fn only(allowed: &str, got: &[(String, bool)]) {
    for (call, passed) in got {
        let expected = call
            .split(' ')
            .nth(1)
            .unwrap()
            .starts_with(&format!("{allowed}/"))
            || call.split(' ').nth(1).unwrap() == allowed;
        assert_eq!(*passed, expected, "{call}: {got:?}");
    }
}

#[tokio::test]
async fn a_policy_for_post_refuses_comment_and_the_other_post() {
    let (app, rows) = setup(|r| r.is::<Post>()).await;
    only("/api/posts", &passes(&app, &rows).await);
}

#[tokio::test]
async fn a_policy_for_comment_refuses_post() {
    let (app, rows) = setup(|r| r.is::<Comment>()).await;
    only("/api/comments", &passes(&app, &rows).await);
}

#[tokio::test]
async fn a_policy_for_the_other_post_refuses_the_first_post() {
    let (app, rows) = setup(|r| r.is::<other::Post>()).await;
    only("/api/other_posts", &passes(&app, &rows).await);
}

#[tokio::test]
async fn a_named_reference_matches_no_resource() {
    let (app, rows) = setup(|r| r.is_named("Post")).await;
    only("none", &passes(&app, &rows).await);
}
