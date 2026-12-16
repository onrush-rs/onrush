//! The typed edge policy on the derived HTML pages (ADR 0023): each derived action asks the
//! policy about its own resource. A policy that allows only `Post` refuses `Comment`, and the
//! reverse. A resource with the same struct name in another module is a different resource.

use std::sync::{Arc, Mutex};

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;
use onrush_web::authz::{Action, AuthzContext, Policy, ResourceRef, shared};

#[derive(Clone, toasty::Model, Resource)]
#[table = "tp_posts"]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
}

#[onrush::actions]
impl Post {
    /// Publish one post.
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
#[table = "tp_comments"]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    status: String,
}

#[onrush::actions]
impl Comment {
    /// Publish one comment.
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
    use onrush::prelude::*;
    use onrush_orm::uuid::Uuid;

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "tp_other_posts"]
    pub struct Post {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub title: String,
        #[rush(readonly)]
        pub status: String,
    }

    #[onrush::actions]
    impl Post {
        /// Publish one post.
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

onrush::routes! {
    get "/" => blank;
    resources "/posts" => derived Post { actions many publish, collection draft; };
    resources "/comments" => derived Comment { actions many publish, collection draft; };
    resources "/other_posts" => derived other::Post { actions many publish, collection draft; };
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

/// Allows only the resources that `allow` accepts, and records what it was asked.
struct Only(fn(&ResourceRef) -> bool, Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl Policy for Only {
    async fn authorize(
        &self,
        _ctx: &AuthzContext<'_>,
        resource: ResourceRef,
        action: Action,
        _id: Option<AnyId>,
    ) -> Result<()> {
        self.1
            .lock()
            .unwrap()
            .push(format!("{resource}:{action:?}"));
        if (self.0)(&resource) {
            Ok(())
        } else {
            Err(Error::forbidden("not this resource"))
        }
    }
}

struct Rows {
    post: Uuid,
    comment: Uuid,
    other: Uuid,
}

fn title(value: &str) -> std::collections::BTreeMap<String, String> {
    std::collections::BTreeMap::from([("title".to_string(), value.to_string())])
}

async fn setup(allow: fn(&ResourceRef) -> bool) -> (TestClient, Repo, Rows) {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .register::<other::Post>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let rows = Rows {
        post: repo.create::<Post>(&title("p")).await.unwrap().id,
        comment: repo.create::<Comment>(&title("c")).await.unwrap().id,
        other: repo.create::<other::Post>(&title("o")).await.unwrap().id,
    };
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let policy = shared(Only(allow, Arc::new(Mutex::new(Vec::new()))));
    let router = routes()
        .layer(Extension(policy))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    // Prime the session cookie and the CSRF token.
    client.get("/").await.assert_ok();
    (client, repo, rows)
}

/// Run each derived action of the three mounts and return the status of each.
async fn statuses(client: &TestClient, rows: &Rows) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    for (base, id) in [
        ("/posts", rows.post),
        ("/comments", rows.comment),
        ("/other_posts", rows.other),
    ] {
        let member = client.post_form(&format!("{base}/{id}/publish"), &[]).await;
        out.push((format!("{base}/{{id}}/publish"), member.status().as_u16()));
        let id = id.to_string();
        let many = client
            .post_form(&format!("{base}/publish"), &[("ids[]", id.as_str())])
            .await;
        out.push((format!("{base}/publish"), many.status().as_u16()));
        let collection = client
            .post_form(&format!("{base}/draft"), &[("title", "new")])
            .await;
        out.push((format!("{base}/draft"), collection.status().as_u16()));
    }
    out
}

fn expect(allowed: &str) -> Vec<(String, u16)> {
    let mut out = Vec::new();
    for base in ["/posts", "/comments", "/other_posts"] {
        let ok = base == allowed;
        out.push((format!("{base}/{{id}}/publish"), if ok { 303 } else { 403 }));
        out.push((format!("{base}/publish"), if ok { 303 } else { 403 }));
        out.push((format!("{base}/draft"), if ok { 303 } else { 403 }));
    }
    out
}

#[tokio::test]
async fn a_policy_for_post_refuses_comment_and_the_other_post() {
    let (client, repo, rows) = setup(|r| r.is::<Post>()).await;
    assert_eq!(statuses(&client, &rows).await, expect("/posts"));
    let post = repo.fetch::<Post>(rows.post).await.unwrap().unwrap();
    assert_eq!(post.status, "published");
    let comment = repo.fetch::<Comment>(rows.comment).await.unwrap().unwrap();
    assert_eq!(comment.status, "");
    let other = repo
        .fetch::<other::Post>(rows.other)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.status, "");
    assert_eq!(repo.count::<other::Post>().await.unwrap(), 1);
}

#[tokio::test]
async fn a_policy_for_comment_refuses_post() {
    let (client, _repo, rows) = setup(|r| r.is::<Comment>()).await;
    assert_eq!(statuses(&client, &rows).await, expect("/comments"));
}

#[tokio::test]
async fn a_policy_for_the_other_post_refuses_the_first_post() {
    let (client, _repo, rows) = setup(|r| r.is::<other::Post>()).await;
    assert_eq!(statuses(&client, &rows).await, expect("/other_posts"));
}

#[tokio::test]
async fn a_named_reference_matches_no_derived_resource() {
    // A policy written against the name, through `is_named`, never matches a typed resource.
    let (client, _repo, rows) = setup(|r| r.is_named("Post")).await;
    assert_eq!(statuses(&client, &rows).await, expect("none"));
}

#[tokio::test]
async fn the_index_buttons_follow_the_typed_policy() {
    let (client, _repo, _rows) = setup(|r| r.is::<Post>()).await;
    let posts = client.get("/posts").await;
    posts
        .assert_ok()
        .assert_text_contains(r#"action="/posts/draft""#)
        .assert_text_contains(r#"formaction="/posts/publish""#);
    for base in ["/comments", "/other_posts"] {
        let page = client.get(base).await;
        let text = page.assert_ok().text();
        assert!(
            !text.contains(&format!(r#"action="{base}/draft""#)),
            "{text}"
        );
        assert!(
            !text.contains(&format!(r#"formaction="{base}/publish""#)),
            "{text}"
        );
    }
}
