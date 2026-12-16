//! A2/A6: the `Conn` helpers — `actor`, `as_actor`, `record`, `input`/`input_or`/`route_param`,
//! `flash`, `render_invalid`, `form` — through the real pipeline.
//!
//! Own integration binary: `templating::configure_dir` writes process-global `OnceLock`s.

use std::sync::OnceLock;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// An actor-aware resource (uuid key; `record` binds whichever `R::Id` the resource
/// declares).
#[derive(Clone, toasty::Model, Resource)]
#[table = "conn_helpers_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

/// A plain resource with the default `Uuid` key: `record` is a trusted read.
#[derive(Clone, toasty::Model, Resource)]
#[table = "conn_helpers_tags"]
struct Tag {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

fn templates() {
    static DIR: OnceLock<()> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("conn-helpers").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("page.html"),
            r#"{% extends "onrush:layout" %}{% block content %}PAGE {{ msg }}{% endblock %}"#,
        )
        .unwrap();
        std::fs::write(dir.join("form.html"), "FORM {{ form }}").unwrap();
        std::fs::write(
            dir.join("abs.html"),
            r#"A {{ form }} B {{ form_open(own ~ "/notes") }}{{ form_close() }} C {{ form_open("https://evil.example/x") }}{{ form_close() }}"#,
        )
        .unwrap();
        onrush_view::templating::configure_dir(&dir);
    });
}

async fn note(conn: Conn) -> Result<Response> {
    let note: Note = conn.record().await?;
    Ok(Html(format!("note {} {}", note.id, note.title)).into_response())
}

async fn tag(conn: Conn) -> Result<Response> {
    let tag: Tag = conn.record().await?;
    Ok(Html(format!("tag {}", tag.name)).into_response())
}

/// `/notes/{note_id}/tags/{id}`: actor-aware parent via `record_at`, plain child via `record`.
async fn note_tag(conn: Conn) -> Result<Response> {
    let note: Note = conn.record_at("note_id").await?;
    let tag: Tag = conn.record().await?;
    Ok(Html(format!("note={} tag={}", note.title, tag.name)).into_response())
}

/// `/tags/{tag_id}/notes/{id}`: plain parent via `record_at`, actor-aware child via `record`.
async fn tag_note(conn: Conn) -> Result<Response> {
    let tag: Tag = conn.record_at("tag_id").await?;
    let note: Note = conn.record().await?;
    Ok(Html(format!("tag={} note={}", tag.name, note.title)).into_response())
}

/// `route_param` with a misspelled segment: the message (not shown to clients, but logged
/// and carried by the `Error`) names the route's own segments.
async fn typo_route_param(conn: Conn) -> Result<Response> {
    match conn.route_param::<i64>("idd") {
        Err(e) => Ok(Html(format!("{}|{e}", e.status_code())).into_response()),
        Ok(n) => Ok(Html(format!("parsed {n}")).into_response()),
    }
}

/// A segment name the route does not have.
async fn bad_segment(conn: Conn) -> Result<Response> {
    let tag: Tag = conn.record_at("nope").await?;
    Ok(Html(tag.name).into_response())
}

async fn who(conn: Conn) -> Result<Response> {
    Ok(Html(format!("{:?}", conn.actor().await)).into_response())
}

async fn mine(conn: Conn) -> Result<Response> {
    let n = conn.as_actor().await.list::<Note>().await?.len();
    Ok(Html(format!("{n}")).into_response())
}

async fn paged(conn: Conn) -> Result<Response> {
    let page: u32 = conn.input_or("page", 1);
    let q = conn.input().get("q").unwrap_or("-").to_string();
    let owner: i64 = conn.route_param("owner")?;
    Ok(Html(format!("page={page} q={q} owner={owner}")).into_response())
}

async fn create(conn: Conn) -> Result<Response> {
    if conn.input().get("title").unwrap_or("").is_empty() {
        let form = conn
            .form("/notes")
            .field(Field::text("title"))
            .submit("Save");
        return Ok(conn.render_invalid("form.html", context! { form => form }));
    }
    Ok(conn.flash(Flash::Success, "Created!").redirect("/done"))
}

/// The blank form: gives the client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    let form = conn
        .form("/notes")
        .field(Field::text("title"))
        .submit("Save");
    Ok(conn.render("form.html", context! { form => form }))
}

/// Absolute actions: one on the app's own origin (`RUSH_HOST`), one on another site.
async fn absolute(conn: Conn) -> Result<Response> {
    let own = conn.state().host().to_string();
    let form = conn.form(&format!("{own}/notes")).submit("Save");
    Ok(conn.render("abs.html", context! { form => form, own => own }))
}

async fn done(conn: Conn) -> Result<Response> {
    Ok(conn.render("page.html", context! { msg => "ok" }))
}

async fn login(conn: Conn) -> Result<Response> {
    // Resolve once *before* the session changes, so a memoized actor would be stale after.
    let before = conn.actor().await;
    conn.session().put_user_id(7i64);
    Ok(Html(format!("before={before:?} after={:?}", conn.actor().await)).into_response())
}

async fn setup() -> (TestClient, Repo) {
    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Tag>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = Router::new()
        .route("/notes/{id}", get(note))
        .route("/tags/{id}", get(tag))
        .route("/notes/{note_id}/tags/{id}", get(note_tag).post(note_tag))
        .route("/tags/{tag_id}/notes/{id}", get(tag_note))
        .route("/bad/{id}", get(bad_segment))
        .route("/typo/{id}", get(typo_route_param))
        .route("/who", get(who))
        .route("/mine", get(mine))
        .route("/paged/{owner}", get(paged))
        .route("/notes", get(blank).post(create))
        .route("/done", get(done))
        .route("/abs", get(absolute))
        .route("/login", post(login))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn make_note(repo: &Repo, title: &str, owner: i64) -> Note {
    let p = [("title".to_string(), title.to_string())].into();
    repo.as_actor(Actor::user(owner))
        .create::<Note>(&p)
        .await
        .unwrap()
}

#[tokio::test]
async fn record_is_scoped_for_actor_aware_resources() {
    let (client, repo) = setup().await;
    let mine = make_note(&repo, "mine", 1).await;
    let theirs = make_note(&repo, "theirs", 2).await;

    // Anonymous: both hidden.
    client
        .get(&format!("/notes/{}", mine.id.hyphenated()))
        .await
        .assert_status(404);

    client.log_in(1i64);
    client
        .get(&format!("/notes/{}", mine.id.hyphenated()))
        .await
        .assert_ok()
        .assert_text_contains("note")
        .assert_text_contains("mine");
    // Someone else's row is a 404, not a 403: its existence is not confirmed.
    client
        .get(&format!("/notes/{}", theirs.id.hyphenated()))
        .await
        .assert_status(404);
    // A malformed id and a miss are 404 too.
    client.get("/notes/banana").await.assert_status(404);
    client.get("/notes/9999").await.assert_status(404);
}

#[tokio::test]
async fn record_is_a_trusted_read_for_plain_resources_with_uuid_keys() {
    let (client, repo) = setup().await;
    let p = [("name".to_string(), "rust".to_string())].into();
    let t = repo.create::<Tag>(&p).await.unwrap();
    // No login needed: `Tag` is not actor-aware.
    client
        .get(&format!("/tags/{}", t.id.hyphenated()))
        .await
        .assert_ok()
        .assert_text_contains("tag rust");
    client
        .get(&format!("/tags/{}", Uuid::nil()))
        .await
        .assert_status(404);
    client.get("/tags/7").await.assert_status(404);
}

#[tokio::test]
async fn actor_and_as_actor_follow_the_session() {
    let (client, repo) = setup().await;
    make_note(&repo, "a", 1).await;
    make_note(&repo, "b", 1).await;
    make_note(&repo, "c", 2).await;

    client.get("/who").await.assert_text_contains("Anonymous");
    // An anonymous actor is refused by the scoped repo outright.
    client.get("/mine").await.assert_status(401);
    client.log_in(1i64);
    client.get("/who").await.assert_text_contains("User");
    client.get("/mine").await.assert_text_contains("2");
}

#[tokio::test]
async fn actor_is_not_memoized_across_log_in() {
    let (client, _repo) = setup().await;
    client.get("/notes").await.assert_ok();
    // `login` resolves the actor after `log_in` within the same request.
    client
        .post_form("/login", &[])
        .await
        .assert_text_contains("before=Anonymous")
        .assert_text_contains("after=User");
}

#[tokio::test]
async fn input_or_falls_back_on_garbage_and_route_param_404s() {
    let (client, _repo) = setup().await;
    client
        .get("/paged/5?page=3&q=x")
        .await
        .assert_text_contains("page=3 q=x owner=5");
    // Absent, blank and unparseable all fall back to the default (no 400).
    client
        .get("/paged/5")
        .await
        .assert_text_contains("page=1 q=- owner=5");
    client
        .get("/paged/5?page=")
        .await
        .assert_text_contains("page=1");
    client
        .get("/paged/5?page=abc")
        .await
        .assert_ok()
        .assert_text_contains("page=1");
    client
        .get("/paged/5?page=-2")
        .await
        .assert_text_contains("page=1");
    // A route segment that does not parse is a 404.
    client.get("/paged/five").await.assert_status(404);
}

#[tokio::test]
async fn route_param_guards_against_a_typo() {
    let (client, _repo) = setup().await;
    // A segment the route does not declare is a 500 naming the declared ones, and a query
    // field of that name is never consulted.
    let r = client.get("/typo/7?idd=9").await;
    r.assert_ok()
        .assert_text_contains("500|")
        .assert_text_contains(r#"no `{idd}` segment"#)
        .assert_text_contains(r#"["id"]"#);
    assert!(!r.text().contains("parsed"), "{}", r.text());
    // An unparseable value is a 404; a declared, parseable one reads fine.
    client.get("/paged/five").await.assert_status(404);
    client.get("/paged/5").await.assert_text_contains("owner=5");
}

#[tokio::test]
async fn render_invalid_is_422_and_form_carries_csrf() {
    let (client, _repo) = setup().await;
    let r = client.post_form("/notes", &[("title", "")]).await;
    r.assert_status(422)
        .assert_text_contains("<form")
        // Printed without `| safe`: the markup is not escaped.
        .assert_text_contains(r#"name="title""#)
        .assert_text_contains("_csrf");
}

#[tokio::test]
async fn flash_survives_the_redirect() {
    let (client, _repo) = setup().await;
    let r = client.post_form("/notes", &[("title", "hi")]).await;
    r.assert_status(303).assert_redirect("/done");
    client
        .follow_redirect(&r)
        .await
        .assert_ok()
        .assert_text_contains("Created!");
    // Shown exactly once.
    let again = client.get("/done").await;
    assert!(!again.text().contains("Created!"));
}

// --- validator additions ---------------------------------------------------------------

/// Actor-aware with a soft-delete marker: `record` must hide trashed rows too.
#[derive(Clone, toasty::Model, Resource)]
#[table = "conn_helpers_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    owner_id: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

/// A plain resource that **eagerly** loads an actor-aware child: a trusted read of it
/// would carry every owner's coins.
#[derive(Clone, toasty::Model, Resource)]
#[table = "conn_helpers_purses"]
struct Purse {
    #[key]
    #[auto]
    id: Uuid,
    label: String,
    #[has_many]
    coins: Vec<Coin>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "conn_helpers_coins"]
struct Coin {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    owner_id: i64,
    #[index]
    purse_id: Uuid,
    #[belongs_to(key = purse_id, references = id)]
    purse: toasty::Deferred<Purse>,
}

/// Rejects every session: what `SessionRevocationVerifier` answers for a revoked cookie.
struct RevokeAll;

#[async_trait::async_trait]
impl onrush_web::SessionAuthVerifier for RevokeAll {
    async fn verify(&self, _repo: &Repo, _user_id: AnyId, _session: &Session) -> bool {
        false
    }
}

async fn memo(conn: Conn) -> Result<Response> {
    let memo: Memo = conn.record().await?;
    Ok(Html(format!("memo {}", memo.body)).into_response())
}

async fn purse(conn: Conn) -> Result<Response> {
    let purse: Purse = conn.record().await?;
    let coins: Vec<String> = purse.coins.iter().map(|c| c.body.clone()).collect();
    Ok(Html(format!("purse {}", coins.join(","))).into_response())
}

async fn setup_with(revoke: bool) -> (TestClient, Repo) {
    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Memo>()
        .register::<Purse>()
        .register::<Coin>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    if revoke {
        let verifier: onrush_web::SharedSessionAuthVerifier = std::sync::Arc::new(RevokeAll);
        state = state.manage(verifier);
    }
    let router = Router::new()
        .route("/notes/{id}", get(note))
        .route("/memos/{id}", get(memo))
        .route("/purses/{id}", get(purse))
        .route("/who", get(who))
        .route("/sort", get(sort))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn sort(conn: Conn) -> Result<Response> {
    let by: String = conn.input_or("by", "title".to_string());
    let page: usize = conn.input_or("page", 1);
    Ok(Html(format!("by=[{by}] page={page}")).into_response())
}

#[tokio::test]
async fn input_or_trims_and_treats_blank_as_absent_for_strings_too() {
    let (client, _repo) = setup_with(false).await;
    // Surrounding whitespace is trimmed before parsing.
    client
        .get("/sort?page=%203%20")
        .await
        .assert_text_contains("by=[title] page=3");
    // A blank (or all-space) string is absent, not `""`: the default wins.
    client
        .get("/sort?by=")
        .await
        .assert_text_contains("by=[title]");
    client
        .get("/sort?by=%20%20")
        .await
        .assert_text_contains("by=[title]");
    client
        .get("/sort?by=%20date%20")
        .await
        .assert_text_contains("by=[date]");
    // Overflow and a negative number for an unsigned type fall back too.
    client
        .get("/sort?page=99999999999999999999999")
        .await
        .assert_text_contains("page=1");
}

#[tokio::test]
async fn actor_and_record_honour_session_revocation() {
    let (client, repo) = setup_with(true).await;
    let mine = make_note(&repo, "mine", 1).await;
    client.log_in(1i64);
    // The cookie still names user 1, but the verifier rejects it: anonymous.
    client.get("/who").await.assert_text_contains("Anonymous");
    client
        .get(&format!("/notes/{}", mine.id.hyphenated()))
        .await
        .assert_status(404);

    // Same cookie, no verifier: the owner reads it (the contrast).
    let (client, repo) = setup_with(false).await;
    let mine = make_note(&repo, "mine", 1).await;
    client.log_in(1i64);
    client
        .get(&format!("/notes/{}", mine.id.hyphenated()))
        .await
        .assert_ok();
}

#[tokio::test]
async fn record_hides_soft_deleted_rows_from_their_owner() {
    let (client, repo) = setup_with(false).await;
    let p = [("body".to_string(), "kept".to_string())].into();
    let m = repo
        .as_actor(Actor::user(1))
        .create::<Memo>(&p)
        .await
        .unwrap();
    client.log_in(1i64);
    let url = format!("/memos/{}", m.id.hyphenated());
    client
        .get(&url)
        .await
        .assert_ok()
        .assert_text_contains("memo kept");
    assert!(repo.destroy::<Memo>(m.id).await.unwrap());
    client.get(&url).await.assert_status(404);
}

#[tokio::test]
async fn record_refuses_a_plain_resource_that_eagerly_loads_actor_aware_rows() {
    let (client, repo) = setup_with(false).await;
    let purse = repo
        .create::<Purse>(&[("label".to_string(), "p".to_string())].into())
        .await
        .unwrap();
    for (body, owner) in [("mine", 1), ("theirs", 2)] {
        let cs = Coin::changeset(&[("body".to_string(), body.to_string())].into())
            .put(Coin::PURSE_ID, purse.id);
        repo.as_actor(Actor::user(owner))
            .create_with::<Coin>(cs)
            .await
            .unwrap();
    }
    client.log_in(1i64);
    let r = client
        .get(&format!("/purses/{}", purse.id.hyphenated()))
        .await;
    assert!(
        !r.text().contains("theirs"),
        "record leaked another owner's eager rows: {}",
        r.text()
    );
    r.assert_status(500);
}

#[tokio::test]
async fn record_at_reads_a_named_segment_with_record_semantics_at_both_levels() {
    let (client, repo) = setup().await;
    let mine = make_note(&repo, "mine", 1).await;
    let theirs = make_note(&repo, "theirs", 2).await;
    let p = [("name".to_string(), "rust".to_string())].into();
    let tag = repo.create::<Tag>(&p).await.unwrap();
    let (m, t, o) = (
        mine.id.hyphenated(),
        tag.id.hyphenated(),
        theirs.id.hyphenated(),
    );

    // Actor-aware parent (record_at) + plain child (record).
    // Anonymous: the parent is hidden, so the whole request is a 404.
    client
        .get(&format!("/notes/{m}/tags/{t}"))
        .await
        .assert_status(404);
    client.log_in(1i64);
    client
        .get(&format!("/notes/{m}/tags/{t}"))
        .await
        .assert_ok()
        .assert_text_contains("note=mine tag=rust");
    // Someone else's parent: 404, never 403.
    client
        .get(&format!("/notes/{o}/tags/{t}"))
        .await
        .assert_status(404);
    // Missing or malformed ids at either level: 404.
    client
        .get(&format!("/notes/{m}/tags/{}", Uuid::nil()))
        .await
        .assert_status(404);
    client
        .get(&format!("/notes/banana/tags/{t}"))
        .await
        .assert_status(404);

    // Plain parent (record_at) + actor-aware child (record): the child is scoped.
    client
        .get(&format!("/tags/{t}/notes/{m}"))
        .await
        .assert_ok()
        .assert_text_contains("tag=rust note=mine");
    client
        .get(&format!("/tags/{t}/notes/{o}"))
        .await
        .assert_status(404);
    client
        .get(&format!("/tags/{}/notes/{m}", Uuid::nil()))
        .await
        .assert_status(404);

    // A segment the route does not name is a programmer error: a 500 naming the route's
    // segments, never a 404 that looks like a missing row (and never the record).
    let r = client.get(&format!("/bad/{t}")).await;
    r.assert_status(500);
    assert!(!r.text().contains("rust"), "{}", r.text());
}

#[tokio::test]
async fn record_at_reads_the_route_never_a_query_or_form_field_of_the_same_name() {
    let (client, repo) = setup().await;
    let mine = make_note(&repo, "mine", 1).await;
    let theirs = make_note(&repo, "theirs", 2).await;
    let p = [("name".to_string(), "rust".to_string())].into();
    let tag = repo.create::<Tag>(&p).await.unwrap();
    let (m, t, o) = (
        mine.id.hyphenated(),
        tag.id.hyphenated(),
        theirs.id.hyphenated(),
    );
    client.log_in(1i64);

    // The path names someone else's note; a query `note_id`/`id` naming mine must not win.
    client
        .get(&format!("/notes/{o}/tags/{t}?note_id={m}&id={t}"))
        .await
        .assert_status(404);
    // And the reverse: the path names mine, a query naming theirs changes nothing.
    client
        .get(&format!("/notes/{m}/tags/{t}?note_id={o}"))
        .await
        .assert_ok()
        .assert_text_contains("note=mine tag=rust");
    // A form body is the same map as the query string: also never read.
    client.get("/notes").await.assert_ok();
    client
        .post_form(
            &format!("/notes/{o}/tags/{t}"),
            &[
                ("note_id", m.to_string().as_str()),
                ("id", t.to_string().as_str()),
            ],
        )
        .await
        .assert_status(404);
    // The same POST does reach the handler: with the path naming mine it loads mine.
    client
        .post_form(
            &format!("/notes/{m}/tags/{t}"),
            &[("note_id", o.to_string().as_str())],
        )
        .await
        .assert_ok()
        .assert_text_contains("note=mine tag=rust");
}

/// An absolute action on the app's own origin keeps the CSRF token (`conn.form` and
/// `form_open` both know `RUSH_HOST`); one on another origin does not.
#[tokio::test]
async fn an_absolute_action_on_the_apps_own_origin_keeps_the_csrf_token() {
    let (client, _repo) = setup().await;
    let resp = client.get("/abs").await;
    let body = resp.assert_ok().text().to_string();
    let (a, rest) = body.split_once(" B ").expect(&body);
    let (b, c) = rest.split_once(" C ").expect(&body);
    assert!(a.contains("_csrf_token"), "conn.form dropped it: {a}");
    assert!(b.contains("_csrf_token"), "form_open dropped it: {b}");
    assert!(!c.contains("_csrf_token"), "form_open leaked it: {c}");
}
