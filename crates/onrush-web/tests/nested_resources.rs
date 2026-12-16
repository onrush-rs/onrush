//! B5: nested resources, end to end through the real pipeline.
//!
//! `routes!` declares `/posts/{post_id}/comments…` (plain child of an actor-aware parent),
//! `/pages/{page_id}/remarks…` (child of a parent hidden by a declared `#[policy(read)]`) and
//! `/topics/{topic_id}/replies…` (actor-aware child of a plain parent). The controllers are
//! written the way `rush gen resource --nested` writes them: `conn.parent()` first, children
//! through `child_query`/`child_record`, the foreign key stamped with `put`.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

// --- a plain child of an actor-aware parent ---------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "nested_posts"]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "nested_comments"]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    /// Server-stamped from the verified parent; never castable from a form.
    #[index]
    #[rush(readonly)]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

// --- a child of a parent a declared read policy hides -----------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "nested_pages"]
struct Page {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    owner_id: i64,
    #[has_many]
    remarks: toasty::Deferred<Vec<Remark>>,
}

#[onrush::actions]
impl Page {
    /// Owners see their pages, everyone sees a published one.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Page> {
        Filter::owned_by(actor).or(Page::PUBLISHED.eq(true))
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "nested_remarks"]
struct Remark {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    #[rush(readonly)]
    page_id: Uuid,
    #[belongs_to(key = page_id, references = id)]
    page: toasty::Deferred<Page>,
}

// --- an actor-aware child of a plain parent: the child's own policy still applies --------

#[derive(Clone, toasty::Model, Resource)]
#[table = "nested_topics"]
struct Topic {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    /// A soft-deleted topic hides its replies' routes like a missing one.
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[has_many]
    replies: toasty::Deferred<Vec<Reply>>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "nested_replies"]
struct Reply {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    #[rush(readonly)]
    topic_id: Uuid,
    #[rush(actor)]
    author_id: i64,
    #[belongs_to(key = topic_id, references = id)]
    topic: toasty::Deferred<Topic>,
}

onrush::routes! {
    get "/" => blank;
    resources "/posts" => PostsController {
        resources "/comments" => CommentsController;
    }
    resources "/pages" => PagesController {
        resources "/remarks" => RemarksController;
    }
    resources "/topics" => TopicsController {
        resources "/replies" => RepliesController;
    }
}

/// Gives the test client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    let form = conn.form("/").submit("Go");
    Ok(Html(form.to_string()).into_response())
}

// Parents only need to exist as routes; their own actions are not under test.
macro_rules! bare_parent {
    ($name:ident, $base:literal) => {
        struct $name;
        impl Controller for $name {
            fn base_path() -> &'static str {
                $base
            }
        }
    };
}
bare_parent!(PostsController, "/posts");
bare_parent!(PagesController, "/pages");
bare_parent!(TopicsController, "/topics");

fn list_html<T>(rows: &[T], text: impl Fn(&T) -> String) -> Response {
    Html(rows.iter().map(text).collect::<Vec<_>>().join("|")).into_response()
}

// ---- comments ----------------------------------------------------------------------------

struct CommentsController;
impl Controller for CommentsController {
    fn base_path() -> &'static str {
        "/comments"
    }

    async fn index(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        let rows = conn
            .child_query(Comment::POST_ID, &post)
            .await?
            .order_by(Comment::BODY, SortDir::Asc)
            .all()
            .await?;
        Ok(list_html(&rows, |c| format!("comment:{}", c.body)))
    }

    async fn new(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        Ok(Html(format!("new comment on {}", post.title)).into_response())
    }

    async fn create(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        let changeset = Comment::changeset(conn.input()).put(Comment::POST_ID, post.id);
        let comment = conn.repo().create_with::<Comment>(changeset).await?;
        Ok(conn.redirect(&path!(
            "/posts/{post_id}/comments/{id}",
            post_id = post.id,
            id = comment.id
        )))
    }

    async fn show(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        let comment = conn.child_record(Comment::POST_ID, &post).await?;
        Ok(Html(format!("comment {} on {}", comment.body, post.title)).into_response())
    }

    async fn edit(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        let comment = conn.child_record(Comment::POST_ID, &post).await?;
        Ok(Html(format!("edit {}", comment.body)).into_response())
    }

    async fn update(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        let comment = conn.child_record(Comment::POST_ID, &post).await?;
        conn.repo()
            .update::<Comment>(comment.id, conn.input())
            .await?;
        Ok(conn.redirect(&path!(
            "/posts/{post_id}/comments/{id}",
            post_id = post.id,
            id = comment.id
        )))
    }

    async fn destroy(conn: Conn) -> Result<Response> {
        let post: Post = conn.parent().await?;
        let comment = conn.child_record(Comment::POST_ID, &post).await?;
        conn.repo().destroy::<Comment>(comment.id).await?;
        Ok(conn.redirect(&path!("/posts/{post_id}/comments", post.id)))
    }
}

// ---- remarks (parent hidden by a read policy) ----------------------------------------------

struct RemarksController;
impl Controller for RemarksController {
    fn base_path() -> &'static str {
        "/remarks"
    }

    async fn index(conn: Conn) -> Result<Response> {
        let page: Page = conn.parent().await?;
        let rows = conn
            .child_query(Remark::PAGE_ID, &page)
            .await?
            .all()
            .await?;
        Ok(list_html(&rows, |r| format!("remark:{}", r.body)))
    }

    async fn create(conn: Conn) -> Result<Response> {
        let page: Page = conn.parent().await?;
        let changeset = Remark::changeset(conn.input()).put(Remark::PAGE_ID, page.id);
        conn.repo().create_with::<Remark>(changeset).await?;
        Ok(conn.redirect(&path!("/pages/{page_id}/remarks", page.id)))
    }

    async fn show(conn: Conn) -> Result<Response> {
        let page: Page = conn.parent().await?;
        let remark = conn.child_record(Remark::PAGE_ID, &page).await?;
        Ok(Html(format!("remark {}", remark.body)).into_response())
    }
}

// ---- replies (actor-aware child) -----------------------------------------------------------

struct RepliesController;
impl Controller for RepliesController {
    fn base_path() -> &'static str {
        "/replies"
    }

    async fn index(conn: Conn) -> Result<Response> {
        let topic: Topic = conn.parent().await?;
        let rows = conn
            .child_query(Reply::TOPIC_ID, &topic)
            .await?
            .all()
            .await?;
        Ok(list_html(&rows, |r| format!("reply:{}", r.body)))
    }

    async fn create(conn: Conn) -> Result<Response> {
        let topic: Topic = conn.parent().await?;
        let changeset = Reply::changeset(conn.input()).put(Reply::TOPIC_ID, topic.id);
        conn.as_actor()
            .await
            .create_with::<Reply>(changeset)
            .await?;
        Ok(conn.redirect(&path!("/topics/{topic_id}/replies", topic.id)))
    }

    async fn show(conn: Conn) -> Result<Response> {
        let topic: Topic = conn.parent().await?;
        let reply = conn.child_record(Reply::TOPIC_ID, &topic).await?;
        Ok(Html(format!("reply {}", reply.body)).into_response())
    }

    async fn destroy(conn: Conn) -> Result<Response> {
        let topic: Topic = conn.parent().await?;
        let reply = conn.child_record(Reply::TOPIC_ID, &topic).await?;
        conn.as_actor().await.destroy::<Reply>(reply.id).await?;
        Ok(conn.redirect(&path!("/topics/{topic_id}/replies", topic.id)))
    }
}

// ---- harness -------------------------------------------------------------------------------

struct World {
    client: TestClient,
    repo: Repo,
}

async fn world() -> World {
    let repo = Repo::builder()
        .register::<Post>()
        .register::<Comment>()
        .register::<Page>()
        .register::<Remark>()
        .register::<Topic>()
        .register::<Reply>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.get("/").await.assert_ok();
    World { client, repo }
}

fn params<const N: usize>(pairs: [(&str, &str); N]) -> std::collections::BTreeMap<String, String> {
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn post(repo: &Repo, title: &str, owner: i64) -> Post {
    repo.as_actor(Actor::user(owner))
        .create::<Post>(&params([("title", title)]))
        .await
        .unwrap()
}

async fn comment(repo: &Repo, post: &Post, body: &str) -> Comment {
    let cs = Comment::changeset(&params([("body", body)])).put(Comment::POST_ID, post.id);
    repo.create_with::<Comment>(cs).await.unwrap()
}

// ---- tests ---------------------------------------------------------------------------------

#[tokio::test]
async fn nested_index_lists_only_that_parents_children() {
    let w = world().await;
    let a = post(&w.repo, "A", 1).await;
    let b = post(&w.repo, "B", 1).await;
    comment(&w.repo, &a, "on-a-1").await;
    comment(&w.repo, &a, "on-a-2").await;
    comment(&w.repo, &b, "on-b").await;
    w.client.log_in(1i64);

    w.client
        .get(&format!("/posts/{}/comments", a.id))
        .await
        .assert_ok()
        .assert_text_contains("comment:on-a-1|comment:on-a-2");
    let on_b = w.client.get(&format!("/posts/{}/comments", b.id)).await;
    on_b.assert_ok().assert_text_contains("comment:on-b");
    assert!(!on_b.text().contains("on-a"), "{}", on_b.text());
}

#[tokio::test]
async fn nested_create_stamps_the_foreign_key_from_the_verified_parent() {
    let w = world().await;
    let a = post(&w.repo, "A", 1).await;
    let b = post(&w.repo, "B", 1).await;
    w.client.log_in(1i64);

    // The form tries to re-target the comment at B (and to smuggle a key of its own).
    let evil = b.id.to_string();
    let resp = w
        .client
        .post_form(
            &format!("/posts/{}/comments", a.id),
            &[("body", "hello"), ("post_id", &evil), ("id", &evil)],
        )
        .await;
    resp.assert_status(303);

    let on_a = w
        .repo
        .query::<Comment>()
        .filter(Comment::POST_ID.eq(a.id))
        .all()
        .await
        .unwrap();
    let on_b = w
        .repo
        .query::<Comment>()
        .filter(Comment::POST_ID.eq(b.id))
        .all()
        .await
        .unwrap();
    assert_eq!(on_a.len(), 1, "the comment belongs to the path's parent");
    assert_eq!(on_a[0].body, "hello");
    assert_ne!(on_a[0].id.to_string(), evil, "the id is the database's");
    assert!(
        on_b.is_empty(),
        "a posted post_id never re-targets the comment"
    );
    // The redirect goes through `path!` with both ids.
    resp.assert_redirect(&format!("/posts/{}/comments/{}", a.id, on_a[0].id));
}

#[tokio::test]
async fn the_foreign_key_is_not_mass_assignable() {
    // The column is off the writable surface, so the stamp is not the only guard.
    assert!(!Comment::permitted().contains(&"post_id"));
    assert!(!Reply::permitted().contains(&"topic_id"));
}

#[tokio::test]
async fn cross_parent_show_update_destroy_are_404() {
    let w = world().await;
    let a = post(&w.repo, "A", 1).await;
    let b = post(&w.repo, "B", 1).await;
    let on_b = comment(&w.repo, &b, "belongs-to-b").await;
    let own = comment(&w.repo, &a, "belongs-to-a").await;
    w.client.log_in(1i64);

    let wrong = format!("/posts/{}/comments/{}", a.id, on_b.id);
    w.client.get(&wrong).await.assert_status(404);
    w.client
        .get(&format!("{wrong}/edit"))
        .await
        .assert_status(404);
    w.client
        .submit("patch", &wrong, &[("body", "hijacked")])
        .await
        .assert_status(404);
    w.client
        .submit("delete", &wrong, &[])
        .await
        .assert_status(404);

    // Nothing changed on B's comment.
    let still = w.repo.fetch::<Comment>(on_b.id).await.unwrap().unwrap();
    assert_eq!(still.body, "belongs-to-b");
    assert_eq!(still.post_id, b.id);

    // The right pair works, so the 404s above are the check and not a broken route.
    let right = format!("/posts/{}/comments/{}", a.id, own.id);
    w.client
        .get(&right)
        .await
        .assert_ok()
        .assert_text_contains("comment belongs-to-a on A");
    w.client
        .submit("patch", &right, &[("body", "edited")])
        .await
        .assert_status(303);
    assert_eq!(
        w.repo.fetch::<Comment>(own.id).await.unwrap().unwrap().body,
        "edited"
    );
    w.client
        .submit("delete", &right, &[])
        .await
        .assert_status(303);
    assert!(w.repo.fetch::<Comment>(own.id).await.unwrap().is_none());
}

#[tokio::test]
async fn an_actor_aware_parent_the_actor_does_not_own_is_404_on_every_nested_route() {
    let w = world().await;
    let theirs = post(&w.repo, "theirs", 2).await;
    let child = comment(&w.repo, &theirs, "secret").await;
    let mine = post(&w.repo, "mine", 1).await;
    let mine_child = comment(&w.repo, &mine, "mine-c").await;
    w.client.log_in(1i64);

    let base = format!("/posts/{}/comments", theirs.id);
    let member = format!("{base}/{}", child.id);
    for (verb, path) in [
        ("get", base.clone()),
        ("get", format!("{base}/new")),
        ("get", member.clone()),
        ("get", format!("{member}/edit")),
    ] {
        assert_eq!(verb, "get");
        w.client.get(&path).await.assert_status(404);
    }
    w.client
        .post_form(&base, &[("body", "planted")])
        .await
        .assert_status(404);
    w.client
        .submit("patch", &member, &[("body", "x")])
        .await
        .assert_status(404);
    w.client
        .submit("delete", &member, &[])
        .await
        .assert_status(404);
    // Cross-parent through a *visible* parent still hits the child's parent check, and the
    // hidden parent's child is not reachable under the visible parent's URL either.
    w.client
        .get(&format!("/posts/{}/comments/{}", mine.id, child.id))
        .await
        .assert_status(404);

    // Nothing was planted, changed or deleted.
    let all = w.repo.query::<Comment>().all().await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|c| c.body == "secret"));
    // The same routes under the actor's own parent work.
    w.client
        .get(&format!("/posts/{}/comments", mine.id))
        .await
        .assert_ok()
        .assert_text_contains("comment:mine-c");
    w.client
        .get(&format!("/posts/{}/comments/{}", mine.id, mine_child.id))
        .await
        .assert_ok();
    // Anonymous: every parent is hidden.
    let anon = world().await;
    let p = post(&anon.repo, "p", 1).await;
    anon.client
        .get(&format!("/posts/{}/comments", p.id))
        .await
        .assert_status(404);
    // A malformed parent id is a 404 as well.
    w.client
        .get("/posts/banana/comments")
        .await
        .assert_status(404);
}

#[tokio::test]
async fn a_parent_hidden_by_a_read_policy_is_404_on_every_nested_route() {
    let w = world().await;
    let actor2 = w.repo.as_actor(Actor::user(2));
    let draft = actor2
        .create::<Page>(&params([("title", "draft")]))
        .await
        .unwrap();
    // Publish it through the trusted repo (`published` is readonly).
    let published = {
        let p = actor2
            .create::<Page>(&params([("title", "public")]))
            .await
            .unwrap();
        w.repo
            .update_with::<Page>(p.id, Changeset::new().put(Page::PUBLISHED, true))
            .await
            .unwrap()
    };
    let mk = |page: &Page, body: &str| {
        let cs = Remark::changeset(&params([("body", body)])).put(Remark::PAGE_ID, page.id);
        let repo = w.repo.clone();
        async move { repo.create_with::<Remark>(cs).await.unwrap() }
    };
    let hidden_remark = mk(&draft, "on-draft").await;
    let visible_remark = mk(&published, "on-public").await;
    w.client.log_in(1i64);

    // Hidden parent: index, create, show.
    let base = format!("/pages/{}/remarks", draft.id);
    w.client.get(&base).await.assert_status(404);
    w.client
        .post_form(&base, &[("body", "planted")])
        .await
        .assert_status(404);
    w.client
        .get(&format!("{base}/{}", hidden_remark.id))
        .await
        .assert_status(404);
    assert_eq!(w.repo.query::<Remark>().all().await.unwrap().len(), 2);

    // The published parent is visible to a stranger, and so are its remarks.
    w.client
        .get(&format!("/pages/{}/remarks", published.id))
        .await
        .assert_ok()
        .assert_text_contains("remark:on-public");
    w.client
        .get(&format!(
            "/pages/{}/remarks/{}",
            published.id, visible_remark.id
        ))
        .await
        .assert_ok();
    w.client
        .post_form(
            &format!("/pages/{}/remarks", published.id),
            &[("body", "hi")],
        )
        .await
        .assert_status(303);
    // The owner sees their draft.
    let owner = world().await;
    let own_draft = owner
        .repo
        .as_actor(Actor::user(1))
        .create::<Page>(&params([("title", "mine")]))
        .await
        .unwrap();
    owner.client.log_in(1i64);
    owner
        .client
        .get(&format!("/pages/{}/remarks", own_draft.id))
        .await
        .assert_ok();
}

#[tokio::test]
async fn the_childs_own_policy_still_applies() {
    let w = world().await;
    let topic = w
        .repo
        .create::<Topic>(&params([("name", "general")]))
        .await
        .unwrap();
    let other_topic = w
        .repo
        .create::<Topic>(&params([("name", "other")]))
        .await
        .unwrap();
    let reply = |who: i64, body: &str, topic: &Topic| {
        let cs = Reply::changeset(&params([("body", body)])).put(Reply::TOPIC_ID, topic.id);
        let repo = w.repo.clone();
        async move {
            repo.as_actor(Actor::user(who))
                .create_with::<Reply>(cs)
                .await
                .unwrap()
        }
    };
    let mine = reply(1, "mine", &topic).await;
    let theirs = reply(2, "theirs", &topic).await;
    let elsewhere = reply(1, "elsewhere", &other_topic).await;
    w.client.log_in(1i64);

    // The parent is public, the child list is the actor's own.
    let listing = w.client.get(&format!("/topics/{}/replies", topic.id)).await;
    listing.assert_ok().assert_text_contains("reply:mine");
    assert!(!listing.text().contains("theirs"), "{}", listing.text());
    // Someone else's reply is a 404 under the right parent, and mine under the wrong one too.
    w.client
        .get(&format!("/topics/{}/replies/{}", topic.id, theirs.id))
        .await
        .assert_status(404);
    w.client
        .get(&format!("/topics/{}/replies/{}", topic.id, mine.id))
        .await
        .assert_ok();
    w.client
        .get(&format!("/topics/{}/replies/{}", topic.id, elsewhere.id))
        .await
        .assert_status(404);
    w.client
        .submit(
            "delete",
            &format!("/topics/{}/replies/{}", topic.id, theirs.id),
            &[],
        )
        .await
        .assert_status(404);
    assert!(w.repo.fetch::<Reply>(theirs.id).await.unwrap().is_some());

    // A create stamps the actor as author and the verified topic as parent.
    let before = w.repo.query::<Reply>().count().await.unwrap();
    w.client
        .post_form(
            &format!("/topics/{}/replies", topic.id),
            &[
                ("body", "new"),
                ("topic_id", &other_topic.id.to_string()),
                ("author_id", "2"),
            ],
        )
        .await
        .assert_status(303);
    let all = w.repo.query::<Reply>().all().await.unwrap();
    assert_eq!(all.len() as u64, before + 1);
    let created = all.iter().find(|r| r.body == "new").unwrap();
    assert_eq!(created.topic_id, topic.id);
    assert_eq!(created.author_id, 1);
    // Anonymous: the scoped child read is refused (401), not an empty list.
    let anon = world().await;
    let t = anon
        .repo
        .create::<Topic>(&params([("name", "t")]))
        .await
        .unwrap();
    anon.client
        .get(&format!("/topics/{}/replies", t.id))
        .await
        .assert_status(401);
}

#[tokio::test]
async fn the_flat_forms_were_never_declared() {
    let w = world().await;
    w.client.log_in(1i64);
    for path in ["/comments", "/comments/new", "/remarks", "/replies"] {
        w.client.get(path).await.assert_status(404);
    }
}

/// GET `path` with an explicit `Accept`, so both the HTML and the JSON error renderings are
/// compared.
async fn get_as(client: &TestClient, path: &str, accept: &str) -> (u16, String) {
    let resp = client
        .request("GET", path, &[("accept", accept)], Vec::new())
        .await;
    (resp.status().as_u16(), resp.text().to_string())
}

#[tokio::test]
async fn hidden_and_missing_are_the_same_404_bytes_at_both_levels() {
    let w = world().await;
    let theirs = post(&w.repo, "theirs", 2).await;
    let theirs_child = comment(&w.repo, &theirs, "secret").await;
    let mine = post(&w.repo, "mine", 1).await;
    let topic = w
        .repo
        .create::<Topic>(&params([("name", "general")]))
        .await
        .unwrap();
    let cs = Reply::changeset(&params([("body", "theirs")])).put(Reply::TOPIC_ID, topic.id);
    let their_reply = w
        .repo
        .as_actor(Actor::user(2i64))
        .create_with::<Reply>(cs)
        .await
        .unwrap();
    w.client.log_in(1i64);
    let ghost = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);

    for accept in ["text/html", "application/json"] {
        let pairs = [
            // Parent level: a parent the actor cannot see vs one that does not exist.
            (
                format!("/posts/{}/comments", theirs.id),
                format!("/posts/{ghost}/comments"),
            ),
            (
                format!("/posts/{}/comments/{}", theirs.id, theirs_child.id),
                format!("/posts/{ghost}/comments/{}", theirs_child.id),
            ),
            // Child level, under a visible parent: another parent's child vs no child.
            (
                format!("/posts/{}/comments/{}", mine.id, theirs_child.id),
                format!("/posts/{}/comments/{ghost}", mine.id),
            ),
            // Child level: a child the child's own policy hides vs no child.
            (
                format!("/topics/{}/replies/{}", topic.id, their_reply.id),
                format!("/topics/{}/replies/{ghost}", topic.id),
            ),
        ];
        for (hidden, missing) in pairs {
            let h = get_as(&w.client, &hidden, accept).await;
            let m = get_as(&w.client, &missing, accept).await;
            assert_eq!(h.0, 404, "{accept} {hidden}: {}", h.1);
            assert_eq!(h, m, "{accept}: {hidden} vs {missing}");
        }
    }
}

#[tokio::test]
async fn a_soft_deleted_parent_is_404_on_every_nested_route() {
    let w = world().await;
    let topic = w
        .repo
        .create::<Topic>(&params([("name", "gone")]))
        .await
        .unwrap();
    let cs = Reply::changeset(&params([("body", "kept")])).put(Reply::TOPIC_ID, topic.id);
    let reply = w
        .repo
        .as_actor(Actor::user(1i64))
        .create_with::<Reply>(cs)
        .await
        .unwrap();
    w.client.log_in(1i64);
    let base = format!("/topics/{}/replies", topic.id);
    let member = format!("{base}/{}", reply.id);
    w.client.get(&member).await.assert_ok();
    assert!(w.repo.destroy::<Topic>(topic.id).await.unwrap());

    w.client.get(&base).await.assert_status(404);
    w.client.get(&member).await.assert_status(404);
    w.client
        .post_form(&base, &[("body", "planted")])
        .await
        .assert_status(404);
    w.client
        .submit("delete", &member, &[])
        .await
        .assert_status(404);
    let all = w.repo.query::<Reply>().all().await.unwrap();
    assert_eq!(all.len(), 1, "nothing planted, nothing deleted");
}

#[tokio::test]
async fn every_declared_nested_pattern_reaches_the_router() {
    let w = world().await;
    assert!(
        ROUTE_PATTERNS
            .iter()
            .any(|(_, p)| *p == "/posts/{post_id}/comments/{id}/edit"),
        "{ROUTE_PATTERNS:?}"
    );
    let state = AppState::new(&Config::for_test(), w.repo.clone(), PubSub::new());
    let router = routes()
        .layer(from_fn_with_state(state.clone(), browser_pipeline))
        .with_state(state);
    onrush_test::assert_paths_reachable(router, ROUTE_PATTERNS).await;
}
