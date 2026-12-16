//! C1: derived HTML, end to end through the real pipeline.
//!
//! `routes!` mounts `derived` resources: a plain trusted one (`Note`), an actor-aware one
//! (`Memo`), one with declared policies (`Doc`), one whose template the app overrides
//! (`Gizmo`), and one whose `show` page is overridden through `with` (`Widget`). The tests drive
//! them with `TestClient` the way a browser would, through `browser_pipeline`.
//!
//! Own integration binary: `templating::configure_dir` writes process-global `OnceLock`s.
//!
//! No `i64`-key case here: `uuid_keys.rs` covers the key path. The engine reads the key through `Resource::Id`
//! (`Display` + `FromStr`), the path `uuid_keys.rs` already covers for `Conn::record`.

use std::sync::OnceLock;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

// ---- a plain, trusted resource ---------------------------------------------------------------

/// A note.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, max_length = 20)]
    title: String,
    #[rush(textarea)]
    body: String,
    #[rush(readonly)]
    published: bool,
    #[rush(private)]
    token: Option<String>,
}

#[onrush::actions]
impl Note {
    /// Publish the note.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::PUBLISHED, true))
    }

    /// Rename the note.
    #[action(args(Note::TITLE))]
    fn retitle(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Declared, but never listed in `routes!`.
    #[action]
    fn archive(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Note::PUBLISHED, false))
    }
}

// ---- an actor-aware resource -----------------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_memos"]
struct Memo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    pinned: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Memo {
    /// Pin the memo.
    #[action]
    fn pin(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Memo::PINNED, true))
    }
}

// ---- declared policies -----------------------------------------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Doc {
    /// Owners see their own docs, everyone sees a published one.
    #[policy(read)]
    fn visible(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor).or(Doc::PUBLISHED.eq(true))
    }

    /// Only the owner edits.
    #[policy(update)]
    fn editable(actor: &Actor) -> Filter<Doc> {
        Filter::owned_by(actor)
    }

    /// Only the owner locks: a record rule, not a filter.
    #[policy(action = lock)]
    fn may_lock(actor: &Actor, doc: &Doc) -> Access {
        if actor.user_any_id() == Some(doc.owner_id.into()) {
            Access::allow()
        } else {
            Access::deny()
        }
    }

    /// Lock the doc.
    #[action]
    fn lock(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Doc::TITLE, "locked"))
    }
}

// ---- an app-overridden template and an overridden page ---------------------------------------

#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_gizmos"]
#[rush(validate = gizmo_rules)]
struct Gizmo {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

/// A form-wide (`_base`) error, so the show page's `errors` has something to carry.
fn gizmo_rules(cs: Changeset<Gizmo>) -> Changeset<Gizmo> {
    if cs.get(Gizmo::NAME).as_deref() == Some("forbidden") {
        cs.add_base_error("that name is reserved")
    } else {
        cs
    }
}

#[onrush::actions]
impl Gizmo {
    /// Rename the gizmo.
    #[action(args(Gizmo::NAME))]
    fn polish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Not for HTML.
    #[action(edges(json))]
    fn export(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Rust only: no edge, so no HTML button either.
    #[action(edges(none))]
    fn recalibrate(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_widgets"]
struct Widget {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
}

struct WidgetPages;

impl ResourcePages<Widget> for WidgetPages {
    async fn show(conn: Conn) -> Result<Response> {
        let widget: Widget = conn.record().await?;
        Ok(Html(format!("custom show of {}", widget.name)).into_response())
    }
}

/// Stamped with a creation time, so the index orders it newest first.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_entries"]
struct Entry {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(created_at)]
    created_at: i64,
}

// ---- controls follow what the actor can do ----------------------------------------------------

/// Everyone reads and updates; only the owner destroys or closes.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: i64,
}

#[onrush::actions]
impl Ticket {
    #[policy(read)]
    fn everyone_reads(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(update)]
    fn everyone_updates(_actor: &Actor) -> Filter<Ticket> {
        Filter::always()
    }

    #[policy(destroy)]
    fn owner_destroys(actor: &Actor) -> Filter<Ticket> {
        Filter::owned_by(actor)
    }

    #[policy(action = close)]
    fn owner_closes(actor: &Actor) -> Filter<Ticket> {
        Filter::owned_by(actor)
    }

    /// Close the ticket.
    #[action]
    fn close(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::TITLE, "closed"))
    }

    /// Reopen the ticket (no rule of its own: the update rule applies).
    #[action]
    fn reopen(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Ticket::TITLE, "open"))
    }
}

/// Lifecycle columns under names no heuristic would guess.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_stamps"]
struct Stamp {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(created_at)]
    born: i64,
    #[rush(updated_at)]
    touched: i64,
    #[rush(soft_delete)]
    gone: Option<i64>,
    #[rush(datetime)]
    due: Option<i64>,
    #[rush(decimal)]
    price: i64,
    /// An ordinary integer: shown as a number, never as a time.
    #[rush(readonly)]
    created_at: i64,
}

onrush::routes! {
    get "/" => blank;
    resources "/tickets" => derived Ticket { actions close, reopen; };
    resources "/stamps" => derived Stamp;
    resources "/audits" => derived Ticket { actions close; };
    get "/button" => button;
    get "/clock" => clock;
    resources "/entries" => derived Entry;
    resources "/notes" => derived Note { actions publish, retitle; };
    resources "/memos" => derived Memo { actions pin; };
    resources "/docs" => derived Doc { actions lock; };
    resources "/gizmos" => derived Gizmo { actions polish; };
    resources "/widgets" => derived Widget with WidgetPages;
    // A mount with a further slash and a `-`: the template prefix is `shop_gizmo_parts`.
    resources "/shop/gizmo-parts" => derived Gizmo;
}

/// `Conn::action_button` with a markup label, next to one with a `javascript:` url.
async fn button(conn: Conn) -> Result<Response> {
    Ok(Html(format!(
        "{}{}",
        conn.action_button("/notes/1/publish", "<b>Publish</b>"),
        conn.action_button("javascript:alert(1)", "x")
    ))
    .into_response())
}

/// An app template that prints an instant with the `local_time` and `local_date` filters, as a
/// page and as a fragment.
async fn clock(conn: Conn) -> Result<Response> {
    let ctx = context! { t => 1_783_204_200_i64 }; // 2026-07-04 22:30 UTC
    Ok(if conn.input().get("fragment").is_some() {
        conn.fragment("clock.html", ctx)
    } else {
        conn.render("clock.html", ctx)
    })
}

/// Gives the test client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

fn templates() {
    static DIR: OnceLock<()> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("derived-html").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        // Each override prints the context its page is documented to receive.
        for (name, body) in [
            (
                "gizmos_index.html",
                "APP INDEX {{ title }}|{{ resource.name }}|{{ resource.singular }}|{{ resource.plural }}|{{ resource.base_path }}|{{ resource.table }}|{{ records | length }}|{{ columns | length }}|{{ new_url }}|{{ page.number }}|{{ page.per_page }}|{{ page.total }}|{{ page.total_pages }}|{{ page.has_prev }}|{{ page.has_next }}|{{ page.prev_url }}|{{ page.next_url }}|{{ records[0].name }}|{{ columns[0].name }}={{ columns[0].label }}|{{ table }}",
            ),
            (
                "gizmos_show.html",
                "APP SHOW {{ title }}|{{ resource.name }}|{{ record.name }}|{{ fields | length }}|{{ fields[1].name }}:{{ fields[1].label }}={{ fields[1].value }}|{{ details }}|{{ edit_url }}|{{ index_url }}|{{ actions | length }}|{{ errors | join(';') }}|{% for a in actions %}{{ a.name }}/{{ a.label }}/{{ a.description }}/{{ a.url }}/{{ a.form }}{% endfor %}|{{ delete_form }}",
            ),
            (
                "gizmos_form.html",
                "APP FORM {{ title }}|{{ resource.name }}|{{ is_new }}|{{ record.name | default('none') }}|{{ index_url }}|{{ form }}",
            ),
        ] {
            std::fs::write(
                dir.join(name),
                format!(r#"{{% extends "onrush:layout" %}}{{% block content %}}{body}{{% endblock %}}"#),
            )
            .unwrap();
        }
        for (name, body) in [
            ("audits_index.html", "ICAN create={{ can.create }}"),
            (
                "audits_show.html",
                "SCAN edit={{ can.edit }} destroy={{ can.destroy }} {% for a in actions %}{{ a.name }}={{ a.allowed }};{% endfor %}",
            ),
        ] {
            std::fs::write(
                dir.join(name),
                format!(r#"{{% extends "onrush:layout" %}}{{% block content %}}{body}{{% endblock %}}"#),
            )
            .unwrap();
        }
        std::fs::write(
            dir.join("clock.html"),
            "CLOCK {{ t | local_time }}|{{ t | local_date }}|{{ t | local_time('UTC') }}",
        )
        .unwrap();
        std::fs::write(
            dir.join("shop_gizmo_parts_index.html"),
            "PARTS {{ resource.table }}|{{ resource.plural }}|{{ resource.base_path }}|{{ new_url }}",
        )
        .unwrap();
        onrush_view::templating::configure_dir(&dir);
    });
}

async fn setup() -> (TestClient, Repo) {
    setup_in(Config::for_test()).await
}

async fn setup_in(config: Config) -> (TestClient, Repo) {
    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .register::<Memo>()
        .register::<Doc>()
        .register::<Gizmo>()
        .register::<Widget>()
        .register::<Entry>()
        .register::<Ticket>()
        .register::<Stamp>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&config, repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn note(repo: &Repo, title: &str) -> Note {
    repo.create_with::<Note>(
        Changeset::new()
            .put(Note::TITLE, title)
            .put(Note::BODY, "body text")
            .put(Note::TOKEN, "s3cret-token"),
    )
    .await
    .unwrap()
}

async fn memo(repo: &Repo, title: &str, owner: i64) -> Memo {
    repo.create_with::<Memo>(
        Changeset::new()
            .put(Memo::TITLE, title)
            .put(Memo::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

async fn doc(repo: &Repo, title: &str, owner: i64, published: bool) -> Doc {
    repo.create_with::<Doc>(
        Changeset::new()
            .put(Doc::TITLE, title)
            .put(Doc::PUBLISHED, published)
            .put(Doc::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

fn id_from(path: &str) -> Uuid {
    path.rsplit('/').next().unwrap().parse().unwrap()
}

// ---- the round trip ----------------------------------------------------------------------------

#[tokio::test]
async fn the_full_crud_round_trip_on_a_uuid_key() {
    let (client, repo) = setup().await;

    let index = client.get("/notes").await;
    index.assert_ok().assert_text_contains("No notes yet");
    index.assert_text_contains(r#"<a href="/notes/new">New note</a>"#);

    let new = client.get("/notes/new").await;
    new.assert_ok().assert_text_contains("<h1>New note</h1>");
    new.assert_text_contains(r#"name="title""#);
    new.assert_text_contains(r#"name="_csrf_token""#);
    new.assert_text_contains("<textarea");
    // Server-managed and private columns are not offered.
    assert!(!new.text().contains(r#"name="published""#));
    assert!(!new.text().contains(r#"name="token""#));

    let created = client
        .post_form("/notes", &[("title", "Hello"), ("body", "First post")])
        .await;
    created.assert_status(303);
    let show_path = created.redirect_target().unwrap().to_string();
    assert!(show_path.starts_with("/notes/"), "{show_path}");
    let id = id_from(&show_path);

    let shown = client.get(&show_path).await;
    shown.assert_ok().assert_text_contains("Note created.");
    shown.assert_text_contains("<dt>Title</dt><dd>Hello</dd>");
    shown.assert_text_contains("<dd>First post</dd>");
    shown.assert_text_contains(&format!(r#"href="/notes/{id}/edit""#));

    let index = client.get("/notes").await;
    index.assert_ok();
    index.assert_text_contains(&format!(r#"<td><a href="/notes/{id}">Hello</a></td>"#));
    index.assert_text_contains(r#"<th scope="col">Title</th>"#);

    let edit = client.get(&format!("/notes/{id}/edit")).await;
    edit.assert_ok().assert_text_contains("<h1>Edit note</h1>");
    edit.assert_text_contains(r#"name="title" value="Hello""#);
    edit.assert_text_contains(r#"name="_method" value="PATCH""#);

    client
        .submit("patch", &show_path, &[("title", "Renamed")])
        .await
        .assert_redirect(&show_path);
    client
        .get(&show_path)
        .await
        .assert_text_contains("Note updated.")
        .assert_text_contains("<dd>Renamed</dd>");
    assert_eq!(
        repo.fetch::<Note>(id).await.unwrap().unwrap().title,
        "Renamed"
    );

    client
        .submit("delete", &show_path, &[])
        .await
        .assert_redirect("/notes");
    client
        .get("/notes")
        .await
        .assert_text_contains("Note deleted.");
    client.get(&show_path).await.assert_status(404);
    // Destroying what is gone is a 404, not a second success.
    client
        .submit("delete", &show_path, &[])
        .await
        .assert_status(404);
}

#[tokio::test]
async fn a_bare_post_to_a_member_is_405_and_a_stranger_id_is_404() {
    let (client, repo) = setup().await;
    let n = note(&repo, "n").await;
    client.get("/").await.assert_ok();
    client
        .post_form(&format!("/notes/{}", n.id), &[("title", "x")])
        .await
        .assert_status(405);
    client.get("/notes/not-a-uuid").await.assert_status(404);
    client
        .get(&format!("/notes/{}", Uuid::new_v4()))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn an_invalid_create_is_a_422_that_keeps_the_input_and_shows_the_error() {
    let (client, repo) = setup().await;
    let resp = client
        .post_form("/notes", &[("title", ""), ("body", "kept body <b>x</b>")])
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("can't be blank")
        .assert_text_contains("<h1>New note</h1>");
    resp.assert_text_contains("kept body &lt;b&gt;x&lt;/b&gt;");
    assert_eq!(repo.count::<Note>().await.unwrap(), 0);

    // Too long: the error is the field's, and the other input survives.
    let long = "x".repeat(21);
    let resp = client
        .post_form("/notes", &[("title", &long), ("body", "still here")])
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("still here");
    resp.assert_text_contains(&long);
}

#[tokio::test]
async fn an_invalid_update_is_a_422_that_keeps_the_input() {
    let (client, repo) = setup().await;
    let n = note(&repo, "Old").await;
    let path = format!("/notes/{}", n.id);
    client.get("/").await.assert_ok();
    let resp = client
        .submit("patch", &path, &[("title", ""), ("body", "typed body")])
        .await;
    resp.assert_status(422);
    resp.assert_text_contains("<h1>Edit note</h1>")
        .assert_text_contains("typed body")
        .assert_text_contains("can't be blank");
    assert_eq!(
        repo.fetch::<Note>(n.id).await.unwrap().unwrap().title,
        "Old"
    );
}

#[tokio::test]
async fn index_paginates_with_previous_and_next_links() {
    let (client, repo) = setup().await;
    for i in 0..27 {
        note(&repo, &format!("note {i:02}")).await;
    }
    let first = client.get("/notes").await;
    first.assert_ok().assert_text_contains("Page 1 of 2");
    first.assert_text_contains(r#"href="/notes?page=2""#);
    assert!(!first.text().contains(r#"rel="prev""#));
    let second = client.get("/notes?page=2").await;
    second.assert_ok().assert_text_contains("Page 2 of 2");
    second.assert_text_contains(r#"href="/notes?page=1""#);
    assert!(!second.text().contains(r#"rel="next""#));
    assert_eq!(
        second.text().matches("<tr><td>").count(),
        2,
        "27 records at 25 per page leave 2 on page 2"
    );
    // Past the last page (and a page number too large for an offset) lands on the last page.
    client
        .get("/notes?page=5")
        .await
        .assert_redirect("/notes?page=2");
    client
        .get("/notes?page=9223372036854775807")
        .await
        .assert_redirect("/notes?page=2");
    // Garbage falls back to page 1.
    client
        .get("/notes?page=abc")
        .await
        .assert_ok()
        .assert_text_contains("Page 1 of 2");
}

#[tokio::test]
async fn an_empty_index_past_page_one_redirects_to_page_one() {
    let (client, _repo) = setup().await;
    client
        .get("/notes?page=3")
        .await
        .assert_redirect("/notes?page=1");
}

// ---- escaping and private columns --------------------------------------------------------------

#[tokio::test]
async fn markup_in_a_title_is_escaped_on_index_and_show_and_private_columns_never_render() {
    let (client, repo) = setup().await;
    let n = note(&repo, "<script>a</script>").await;
    for path in ["/notes".to_string(), format!("/notes/{}", n.id)] {
        let page = client.get(&path).await;
        page.assert_ok();
        let html = page.text();
        assert!(!html.contains("<script>a"), "{path}: {html}");
        assert!(html.contains("&lt;script&gt;a&lt;/script&gt;"), "{path}");
        assert!(
            !html.contains("s3cret-token"),
            "{path}: a private value rendered"
        );
        assert!(
            !html.contains(">Token<"),
            "{path}: a private column rendered"
        );
    }
    let edit = client.get(&format!("/notes/{}/edit", n.id)).await;
    assert!(!edit.text().contains("s3cret-token"));
}

// ---- CSRF ------------------------------------------------------------------------------------

#[tokio::test]
async fn a_post_without_a_csrf_token_is_refused() {
    let (client, repo) = setup().await;
    let n = note(&repo, "n").await;
    // A session exists (the cookie jar has one), but no token is submitted.
    client.get("/").await.assert_ok();
    for (path, body) in [
        ("/notes".to_string(), "title=x".to_string()),
        (format!("/notes/{}", n.id), "_method=DELETE".to_string()),
        (format!("/notes/{}/publish", n.id), String::new()),
    ] {
        client
            .request(
                "POST",
                &path,
                &[("content-type", "application/x-www-form-urlencoded")],
                body,
            )
            .await
            .assert_status(403);
    }
    assert_eq!(repo.count::<Note>().await.unwrap(), 1);
    assert!(repo.fetch::<Note>(n.id).await.unwrap().is_some());
    assert!(!repo.fetch::<Note>(n.id).await.unwrap().unwrap().published);
}

// ---- typed actions -----------------------------------------------------------------------------

#[tokio::test]
async fn a_listed_action_runs_and_redirects_to_show_with_a_flash() {
    let (client, repo) = setup().await;
    let n = note(&repo, "Draft").await;
    let show = format!("/notes/{}", n.id);

    let page = client.get(&show).await;
    page.assert_ok()
        .assert_text_contains(&format!(r#"action="{show}/publish""#))
        .assert_text_contains(r#"<button type="submit">Publish</button>"#)
        .assert_text_contains(&format!(r#"action="{show}/retitle""#));
    // The action's `///` doc is shown as its description.
    page.assert_text_contains("<p>Publish the note.</p>");
    // `retitle` declares `title` as its argument: the form has that input, prefilled.
    page.assert_text_contains(r#"name="title" value="Draft""#);

    client
        .post_form(&format!("{show}/publish"), &[])
        .await
        .assert_redirect(&show);
    assert!(repo.fetch::<Note>(n.id).await.unwrap().unwrap().published);
    client
        .get(&show)
        .await
        .assert_text_contains("Done: publish.");

    // An argument comes from the form body; undeclared fields are ignored.
    client
        .post_form(
            &format!("{show}/retitle"),
            &[("title", "Final"), ("published", "false")],
        )
        .await
        .assert_redirect(&show);
    let n = repo.fetch::<Note>(n.id).await.unwrap().unwrap();
    assert_eq!(n.title, "Final");
    assert!(n.published, "`published` is not a `retitle` argument");
}

#[tokio::test]
async fn invalid_action_arguments_re_render_show_as_a_422() {
    let (client, repo) = setup().await;
    let n = note(&repo, "Draft").await;
    let show = format!("/notes/{}", n.id);
    client.get(&show).await.assert_ok();
    let resp = client
        .post_form(&format!("{show}/retitle"), &[("title", "")])
        .await;
    resp.assert_status(422)
        .assert_text_contains("can't be blank");
    resp.assert_text_contains("<dt>Title</dt><dd>Draft</dd>");
    assert_eq!(
        repo.fetch::<Note>(n.id).await.unwrap().unwrap().title,
        "Draft"
    );
}

#[tokio::test]
async fn an_action_not_listed_in_routes_is_not_routed() {
    let (client, repo) = setup().await;
    let n = note(&repo, "n").await;
    client.get("/").await.assert_ok();
    let resp = client
        .post_form(&format!("/notes/{}/archive", n.id), &[])
        .await;
    assert!(
        matches!(resp.status().as_u16(), 404 | 405),
        "an unlisted action must not be routed, got {}",
        resp.status()
    );
    // …and its form is not on the show page.
    assert!(
        !client
            .get(&format!("/notes/{}", n.id))
            .await
            .text()
            .contains("archive")
    );
    // The listed ones are in the route table `rush routes` reads.
    assert!(
        ROUTE_PATTERNS.contains(&("POST", "/notes/{id}/publish")),
        "{ROUTE_PATTERNS:?}"
    );
    assert!(!ROUTE_PATTERNS.contains(&("POST", "/notes/{id}/archive")));
    // `rush routes` (the registry) sees the derived routes, tagged with their source.
    let routes = onrush_web::routes::all();
    for (method, path) in [
        ("GET,POST", "/notes"),
        ("GET,PUT,PATCH,DELETE", "/notes/{id}"),
        ("POST", "/notes/{id}/publish"),
    ] {
        assert!(
            routes
                .iter()
                .any(|r| r.method == method && r.path == path && r.source == "derived"),
            "{method} {path} missing from the registry"
        );
    }
    assert!(!routes.iter().any(|r| r.path == "/notes/{id}/archive"));
    assert_eq!(
        path!("/notes/{id}/publish", n.id).as_str(),
        format!("/notes/{}/publish", n.id)
    );
}

/// A trusted (not actor-aware) resource with an installed edge `Policy` asks it about
/// `Action::Custom(name)`; the decision is the policy's.
#[tokio::test]
async fn an_installed_edge_policy_gates_a_trusted_resources_actions() {
    use onrush_web::authz::{AuthzContext, Policy};

    struct NoPublish;
    #[async_trait::async_trait]
    impl Policy for NoPublish {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            _resource: onrush_web::authz::ResourceRef,
            action: onrush_web::authz::Action,
            _id: Option<AnyId>,
        ) -> Result<()> {
            match action {
                onrush_web::authz::Action::Custom("publish") => {
                    Err(Error::forbidden("publishing is closed"))
                }
                _ => Ok(()),
            }
        }
    }

    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes()
        .layer(Extension(shared_policy(NoPublish)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let n = note(&repo, "n").await;
    let show = format!("/notes/{}", n.id);
    client.get(&show).await.assert_ok();
    client
        .post_form(&format!("{show}/publish"), &[])
        .await
        .assert_status(403);
    assert!(!repo.fetch::<Note>(n.id).await.unwrap().unwrap().published);
    // The other action is allowed by the same policy.
    client
        .post_form(&format!("{show}/retitle"), &[("title", "ok")])
        .await
        .assert_redirect(&show);
}

fn shared_policy<P: onrush_web::authz::Policy>(p: P) -> SharedPolicy {
    onrush_web::authz::shared(p)
}

// ---- actor-aware resources ---------------------------------------------------------------------

#[tokio::test]
async fn an_actor_aware_resource_lists_only_the_owners_rows_and_create_stamps_the_owner() {
    let (client, repo) = setup().await;
    memo(&repo, "mine", 1).await;
    memo(&repo, "theirs", 2).await;

    client.log_in(1_i64);
    let index = client.get("/memos").await;
    index.assert_ok().assert_text_contains("mine");
    assert!(!index.text().contains("theirs"), "{}", index.text());

    // The form does not offer the owner column; the server stamps it.
    let new = client.get("/memos/new").await;
    assert!(!new.text().contains("owner_id"));
    let created = client
        .post_form("/memos", &[("title", "fresh"), ("owner_id", "2")])
        .await;
    created.assert_status(303);
    let id = id_from(created.redirect_target().unwrap());
    let stored = repo.fetch::<Memo>(id).await.unwrap().unwrap();
    assert_eq!(stored.owner_id, 1, "a submitted owner is never trusted");
}

#[tokio::test]
async fn another_owners_row_is_a_404_on_show_edit_update_destroy_and_action() {
    let (client, repo) = setup().await;
    let theirs = memo(&repo, "theirs", 2).await;
    let base = format!("/memos/{}", theirs.id);
    client.log_in(1_i64);
    client.get("/memos").await.assert_ok();

    client.get(&base).await.assert_status(404);
    client.get(&format!("{base}/edit")).await.assert_status(404);
    client
        .submit("patch", &base, &[("title", "stolen")])
        .await
        .assert_status(404);
    client.submit("delete", &base, &[]).await.assert_status(404);
    client
        .post_form(&format!("{base}/pin"), &[])
        .await
        .assert_status(404);

    let stored = repo.fetch::<Memo>(theirs.id).await.unwrap().unwrap();
    assert_eq!(stored.title, "theirs");
    assert!(!stored.pinned);

    // An anonymous visitor gets nothing either.
    let (anon, repo) = setup().await;
    let row = memo(&repo, "x", 1).await;
    anon.get(&format!("/memos/{}", row.id))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn the_owner_edits_deletes_and_runs_actions_on_their_own_row() {
    let (client, repo) = setup().await;
    let mine = memo(&repo, "mine", 1).await;
    let base = format!("/memos/{}", mine.id);
    client.log_in(1_i64);
    client.get(&base).await.assert_ok();
    client.get(&format!("{base}/edit")).await.assert_ok();
    client
        .post_form(&format!("{base}/pin"), &[])
        .await
        .assert_redirect(&base);
    assert!(repo.fetch::<Memo>(mine.id).await.unwrap().unwrap().pinned);
    client
        .submit("patch", &base, &[("title", "renamed")])
        .await
        .assert_redirect(&base);
    client
        .submit("delete", &base, &[])
        .await
        .assert_redirect("/memos");
    assert!(repo.fetch::<Memo>(mine.id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_readable_row_the_update_policy_refuses_is_403_on_edit_and_update() {
    let (client, repo) = setup().await;
    let public = doc(&repo, "public", 1, true).await;
    let private = doc(&repo, "private", 1, false).await;
    client.log_in(2_i64);

    let base = format!("/docs/{}", public.id);
    client.get(&base).await.assert_ok();
    client.get(&format!("{base}/edit")).await.assert_status(403);
    client
        .submit("patch", &base, &[("title", "hijacked")])
        .await
        .assert_status(403);
    assert_eq!(
        repo.fetch::<Doc>(public.id).await.unwrap().unwrap().title,
        "public"
    );

    // A row the read policy hides is a 404, not a 403.
    let hidden = format!("/docs/{}", private.id);
    client.get(&hidden).await.assert_status(404);
    client
        .get(&format!("{hidden}/edit"))
        .await
        .assert_status(404);
}

#[tokio::test]
async fn an_access_policy_refusal_on_an_action_is_403_and_the_owner_is_allowed() {
    let (client, repo) = setup().await;
    let public = doc(&repo, "public", 1, true).await;
    let base = format!("/docs/{}", public.id);

    client.log_in(2_i64);
    client.get(&base).await.assert_ok();
    client
        .post_form(&format!("{base}/lock"), &[])
        .await
        .assert_status(403);
    assert_eq!(
        repo.fetch::<Doc>(public.id).await.unwrap().unwrap().title,
        "public"
    );

    client.log_in(1_i64);
    client.get(&base).await.assert_ok();
    client
        .post_form(&format!("{base}/lock"), &[])
        .await
        .assert_redirect(&base);
    assert_eq!(
        repo.fetch::<Doc>(public.id).await.unwrap().unwrap().title,
        "locked"
    );
}

// ---- overrides ---------------------------------------------------------------------------------

#[tokio::test]
async fn an_app_template_named_for_the_table_wins_and_receives_the_documented_context() {
    let (client, repo) = setup().await;
    let g = repo
        .create_with::<Gizmo>(Changeset::new().put(Gizmo::NAME, "cog"))
        .await
        .unwrap();

    let index = client.get("/gizmos").await;
    index.assert_ok();
    // `page.prev_url` and `page.next_url` are `none` here: a `none` prints nothing.
    index.assert_text_contains("APP INDEX Gizmos|Gizmo|Gizmo|Gizmos|/gizmos|gizmos|1|2|/gizmos/new|1|25|1|1|false|false|||cog|id=Id|<table");
    index.assert_text_contains("cog");
    assert!(
        !index.text().contains("No gizmos yet"),
        "the built-in page rendered too"
    );

    let show = client.get(&format!("/gizmos/{}", g.id)).await;
    show.assert_ok();
    show.assert_text_contains("APP SHOW Gizmo|Gizmo|cog|2|name:Name=cog|<dl");
    // `actions`: one entry per listed action (`export` is not listed, and not for HTML).
    show.assert_text_contains(&format!(
        "|/gizmos/{id}/edit|/gizmos|1||polish/Polish/Rename the gizmo./\
         /gizmos/{id}/polish/<form action=\"/gizmos/{id}/polish\"",
        id = g.id
    ));
    assert!(!show.text().contains("export"), "{}", show.text());
    assert!(!show.text().contains("recalibrate"), "{}", show.text());

    // `errors` carries an invalid action's form-wide messages; field messages stay by their
    // inputs in that action's form.
    let refused = client
        .post_form(
            &format!("/gizmos/{}/polish", g.id),
            &[("name", "forbidden")],
        )
        .await;
    refused.assert_status(422);
    refused.assert_text_contains("|1|that name is reserved|polish/");
    let blank = client
        .post_form(&format!("/gizmos/{}/polish", g.id), &[("name", "")])
        .await;
    blank.assert_status(422);
    blank.assert_text_contains("|1||polish/");
    blank.assert_text_contains("can't be blank");

    let new = client.get("/gizmos/new").await;
    new.assert_ok();
    new.assert_text_contains("APP FORM New gizmo|Gizmo|true|none|/gizmos|<form");
    let edit = client.get(&format!("/gizmos/{}/edit", g.id)).await;
    edit.assert_ok();
    edit.assert_text_contains("APP FORM Edit gizmo|Gizmo|false|cog|/gizmos|<form");

    // The re-rendered invalid form is the same template.
    client
        .post_form("/gizmos", &[("name", "")])
        .await
        .assert_status(422)
        .assert_text_contains("APP FORM New gizmo");
}

#[tokio::test]
async fn with_overrides_one_page_and_the_rest_stay_default() {
    let (client, repo) = setup().await;
    let w = repo
        .create_with::<Widget>(Changeset::new().put(Widget::NAME, "sprocket"))
        .await
        .unwrap();
    client
        .get(&format!("/widgets/{}", w.id))
        .await
        .assert_ok()
        .assert_text_contains("custom show of sprocket");
    client
        .get("/widgets")
        .await
        .assert_ok()
        .assert_text_contains("sprocket")
        .assert_text_contains("<table");
    client
        .get(&format!("/widgets/{}/edit", w.id))
        .await
        .assert_ok()
        .assert_text_contains(r#"name="name" value="sprocket""#);
    client
        .post_form("/widgets", &[("name", "gear")])
        .await
        .assert_status(303);
    assert_eq!(repo.count::<Widget>().await.unwrap(), 2);
}

// ---- the building blocks -----------------------------------------------------------------------

#[test]
fn the_view_helpers_escape_every_value() {
    let notes = vec![Note {
        id: Uuid::new_v4(),
        title: "<b>t</b>".into(),
        body: "a\"b".into(),
        published: true,
        token: Some("hidden".into()),
    }];
    let table = onrush_web::crud::record_table::<Note>("/notes", &notes).to_string();
    assert!(table.contains("&lt;b&gt;t&lt;/b&gt;"), "{table}");
    assert!(!table.contains("<b>"), "{table}");
    assert!(table.contains("<td>Yes</td>"), "{table}");
    assert!(!table.contains("hidden"));
    let details = onrush_web::crud::record_details(&notes[0]).to_string();
    assert!(
        details.contains("<dt>Published</dt><dd>Yes</dd>"),
        "{details}"
    );
    assert!(!details.contains("hidden"));
}

#[tokio::test]
async fn index_lists_newest_first_when_the_resource_has_a_created_at_column() {
    let (client, repo) = setup().await;
    repo.create::<Entry>(&[("label".to_string(), "older".to_string())].into())
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    repo.create::<Entry>(&[("label".to_string(), "newer".to_string())].into())
        .await
        .unwrap();
    let html = client.get("/entries").await.text().to_string();
    let (newer, older) = (html.find("newer").unwrap(), html.find("older").unwrap());
    assert!(newer < older, "newest first: {html}");
}

#[test]
fn a_long_cell_is_cut_in_the_table_and_whole_in_the_details() {
    let note = Note {
        id: Uuid::new_v4(),
        title: "t".into(),
        body: "y".repeat(100),
        published: false,
        token: None,
    };
    let table = onrush_web::crud::record_table::<Note>("/notes", std::slice::from_ref(&note));
    assert!(table.contains(&format!("{}…", "y".repeat(79))), "{table}");
    assert!(!table.contains(&"y".repeat(80)));
    let details = onrush_web::crud::record_details(&note);
    assert!(details.contains(&"y".repeat(100)));
}

#[test]
#[should_panic(expected = "is not projected to the HTML edge")]
fn hand_wiring_an_action_without_the_html_edge_panics_at_router_build() {
    let _ = axum::Router::<AppState>::new()
        .derived_resources::<Gizmo, DefaultPages>("/gizmos", &[Gizmo::ACTION_EXPORT]);
}

#[test]
#[should_panic(expected = "is not projected to the HTML edge")]
fn hand_wiring_an_edges_none_action_panics_at_router_build() {
    let _ = axum::Router::<AppState>::new()
        .derived_resources::<Gizmo, DefaultPages>("/gizmos", &[Gizmo::ACTION_RECALIBRATE]);
}

#[tokio::test]
async fn a_readable_row_the_destroy_rule_refuses_is_403_and_stays() {
    let (client, repo) = setup().await;
    let public = doc(&repo, "public", 1, true).await;
    let base = format!("/docs/{}", public.id);
    client.log_in(2_i64);
    client.get(&base).await.assert_ok();
    client.submit("delete", &base, &[]).await.assert_status(403);
    assert!(repo.fetch::<Doc>(public.id).await.unwrap().is_some());
}

#[tokio::test]
async fn a_nested_mount_path_becomes_an_underscored_template_prefix() {
    let (client, _repo) = setup().await;
    client
        .get("/shop/gizmo-parts")
        .await
        .assert_ok()
        .assert_text_contains(
            "PARTS shop_gizmo_parts|Gizmo parts|/shop/gizmo-parts|/shop/gizmo-parts/new",
        );
}

#[tokio::test]
async fn action_button_is_a_csrf_post_with_an_escaped_label_and_a_filtered_url() {
    let (client, _repo) = setup().await;
    let page = client.get("/button").await;
    page.assert_ok()
        .assert_text_contains(r#"<form action="/notes/1/publish" method="post">"#)
        .assert_text_contains(r#"name="_csrf_token""#)
        .assert_text_contains("<button type=\"submit\">&lt;b&gt;Publish&lt;/b&gt;</button>");
    assert!(!page.text().contains("javascript:"), "{}", page.text());
}

// ---- item: no templates dir is covered by `derived_html_no_templates.rs` ------------------------

// ---- item: lifecycle columns -------------------------------------------------------------------

/// 2026-12-03 14:05:07 UTC.
const STAMP_EPOCH: i64 = 1_796_306_707;

fn stamp() -> Stamp {
    Stamp {
        id: Uuid::new_v4(),
        label: "l".into(),
        born: STAMP_EPOCH,
        touched: STAMP_EPOCH + 60,
        gone: Some(STAMP_EPOCH),
        due: Some(STAMP_EPOCH + 120),
        price: 1234,
        created_at: STAMP_EPOCH,
    }
}

#[test]
fn lifecycle_columns_render_as_utc_times_and_the_soft_delete_marker_is_hidden() {
    let s = stamp();
    let table = onrush_web::crud::record_table::<Stamp>("/stamps", std::slice::from_ref(&s));
    let details = onrush_web::crud::record_details(&s);
    for html in [table.to_string(), details.to_string()] {
        assert!(
            html.contains(r#"<time datetime="2026-12-03T14:05:07Z">2026-12-03 14:05 UTC</time>"#),
            "created_at: {html}"
        );
        assert!(
            html.contains(r#"<time datetime="2026-12-03T14:06:07Z">2026-12-03 14:06 UTC</time>"#),
            "updated_at: {html}"
        );
        // The soft-delete marker is bookkeeping: neither its label nor its value is shown.
        assert!(!html.contains("Gone"), "{html}");
        // A `#[rush(datetime)]` column gets the same element.
        assert!(
            html.contains(r#"<time datetime="2026-12-03T14:07:07Z">2026-12-03 14:07 UTC</time>"#),
            "datetime: {html}"
        );
        // A `#[rush(decimal)]` column reads as an amount, not minor units.
        assert!(
            html.contains("<td>12.34</td>") || html.contains("<dd>12.34</dd>"),
            "{html}"
        );
        // A plain integer that merely looks like a timestamp is still a number.
        assert!(html.contains(&STAMP_EPOCH.to_string()), "{html}");
        assert_eq!(html.matches("<time ").count(), 3, "{html}");
    }
    // An unset date-time is an empty cell, not a `<time>` of nothing (or of 1970).
    let unset = Stamp {
        due: None,
        ..stamp()
    };
    let details = onrush_web::crud::record_details(&unset).to_string();
    assert_eq!(details.matches("<time ").count(), 2, "{details}");
    assert!(details.contains("<dt>Due</dt><dd></dd>"), "{details}");
}

#[tokio::test]
async fn the_pages_show_lifecycle_times_not_epoch_seconds_or_the_soft_delete_marker() {
    let (client, repo) = setup().await;
    let s = repo
        .create_with::<Stamp>(Changeset::new().put(Stamp::LABEL, "x"))
        .await
        .unwrap();
    for path in ["/stamps".to_string(), format!("/stamps/{}", s.id)] {
        let page = client.get(&path).await;
        page.assert_ok().assert_text_contains("<time datetime=");
        assert!(page.text().contains(" UTC</time>"), "{}", page.text());
        assert!(!page.text().contains(&s.born.to_string()), "{path}");
        assert!(!page.text().contains("Gone"), "{path}");
    }
}

// ---- the app time zone --------------------------------------------------------------------------

#[test]
fn lifecycle_columns_render_in_the_zone_and_keep_the_utc_instant_in_the_attribute() {
    let warsaw = onrush_core::time::TimeZone::parse("Europe/Warsaw").unwrap();
    let s = stamp();
    let table =
        onrush_web::crud::record_table_in::<Stamp>("/stamps", std::slice::from_ref(&s), &warsaw);
    let details = onrush_web::crud::record_details_in(&s, &warsaw);
    for html in [table.to_string(), details.to_string()] {
        // 14:05 UTC is 15:05 in Warsaw in December (CET) ...
        assert!(
            html.contains(r#"<time datetime="2026-12-03T14:05:07Z">2026-12-03 15:05 CET</time>"#),
            "{html}"
        );
        assert!(!html.contains(" UTC</time>"), "{html}");
    }
    // ... and 16:05 in July (CEST): the abbreviation follows the instant, not the config.
    let summer = Stamp {
        created_at: 1_783_166_400,
        born: 1_783_166_400,
        ..stamp()
    };
    let html = onrush_web::crud::record_details_in(&summer, &warsaw).to_string();
    assert!(
        html.contains(r#"<time datetime="2026-07-04T12:00:00Z">2026-07-04 14:00 CEST</time>"#),
        "{html}"
    );
}

#[tokio::test]
async fn the_derived_pages_follow_the_app_time_zone() {
    let config = Config::for_test().with_time_zone("Europe/Warsaw").unwrap();
    let (client, repo) = setup_in(config).await;
    let s = repo
        .create_with::<Stamp>(Changeset::new().put(Stamp::LABEL, "x"))
        .await
        .unwrap();
    for path in ["/stamps".to_string(), format!("/stamps/{}", s.id)] {
        let page = client.get(&path).await;
        page.assert_ok();
        // Real clock: the abbreviation is CET or CEST, never UTC.
        let text = page.text();
        assert!(
            text.contains(" CET</time>") || text.contains(" CEST</time>"),
            "{path}: {text}"
        );
        assert!(!text.contains(" UTC</time>"), "{path}: {text}");
    }
}

/// 2026-10-25 02:30 in Warsaw happens twice: 00:30 UTC (CEST) and 01:30 UTC (CET).
const FOLD_CEST: i64 = 1_792_888_200;
const FOLD_CET: i64 = 1_792_891_800;

async fn warsaw() -> (TestClient, Repo) {
    setup_in(Config::for_test().with_time_zone("Europe/Warsaw").unwrap()).await
}

#[tokio::test]
async fn the_local_time_filters_read_the_app_zone_in_a_page_and_a_fragment() {
    let (client, _) = warsaw().await;
    for path in ["/clock", "/clock?fragment=1"] {
        client
            .get(path)
            .await
            .assert_ok()
            .assert_text_contains("CLOCK 2026-07-05 00:30 CEST|2026-07-05|2026-07-04 22:30 UTC");
    }
    // The default zone is UTC.
    let (client, _) = setup().await;
    client
        .get("/clock")
        .await
        .assert_ok()
        .assert_text_contains("CLOCK 2026-07-04 22:30 UTC|2026-07-04|");
}

#[tokio::test]
async fn the_form_reads_and_shows_a_date_time_in_the_app_zone() {
    let (client, repo) = warsaw().await;
    // July: 14:00 in Warsaw (CEST) is 12:00 UTC.
    client
        .post_form("/stamps", &[("label", "a"), ("due", "2026-07-04T14:00")])
        .await
        .assert_status(303);
    let s = repo.list::<Stamp>().await.unwrap().pop().unwrap();
    assert_eq!(s.due, Some(1_783_166_400));
    let edit = client.get(&format!("/stamps/{}/edit", s.id)).await;
    edit.assert_ok()
        .assert_text_contains(r#"name="due" value="2026-07-04T14:00""#);

    // A plain number is an instant already: it passes unchanged.
    client
        .post_form("/stamps", &[("label", "b"), ("due", "1783166400")])
        .await
        .assert_status(303);
    let dues: Vec<_> = repo
        .list::<Stamp>()
        .await
        .unwrap()
        .iter()
        .map(|s| s.due)
        .collect();
    assert_eq!(dues, vec![Some(1_783_166_400); 2]);
}

#[tokio::test]
async fn a_skipped_local_time_is_a_field_error_and_a_repeated_one_takes_the_earlier_instant() {
    let (client, repo) = warsaw().await;
    // 02:30 on 2026-03-29 never happens in Warsaw: the clocks go from 02:00 to 03:00.
    let resp = client
        .post_form("/stamps", &[("label", "gap"), ("due", "2026-03-29T02:30")])
        .await;
    resp.assert_status(422)
        .assert_text_contains("does not exist in Europe/Warsaw")
        .assert_text_contains(r#"value="2026-03-29T02:30""#);
    assert_eq!(repo.count::<Stamp>().await.unwrap(), 0);

    // 02:30 on 2026-10-25 happens twice: a new value takes the earlier (CEST) instant.
    client
        .post_form("/stamps", &[("label", "fold"), ("due", "2026-10-25T02:30")])
        .await
        .assert_status(303);
    let s = repo.list::<Stamp>().await.unwrap().pop().unwrap();
    assert_eq!(s.due, Some(FOLD_CEST));

    // An update to a skipped time is refused too, and the row keeps its value.
    let path = format!("/stamps/{}", s.id);
    client
        .submit(
            "patch",
            &path,
            &[("label", "fold"), ("due", "2026-03-29T02:30")],
        )
        .await
        .assert_status(422)
        .assert_text_contains("does not exist in Europe/Warsaw");
    assert_eq!(
        repo.fetch::<Stamp>(s.id).await.unwrap().unwrap().due,
        Some(FOLD_CEST)
    );
}

#[tokio::test]
async fn edit_then_save_unchanged_keeps_every_instant_across_a_clock_change() {
    let (client, repo) = warsaw().await;
    // The last minute before the spring gap, the first instant after it, both instants of the
    // autumn fold, and a winter and a summer time.
    for epoch in [
        1_774_749_540, // 2026-03-29 01:59 CET
        1_774_749_600, // 2026-03-29 03:00 CEST
        FOLD_CEST,
        FOLD_CET,
        1_796_306_707, // 2026-12-03 15:05:07 CET (seconds)
        1_783_166_400, // 2026-07-04 14:00 CEST
    ] {
        let s = repo
            .create_with::<Stamp>(
                Changeset::new()
                    .put(Stamp::LABEL, "x")
                    .put(Stamp::DUE, Some(epoch)),
            )
            .await
            .unwrap();
        let path = format!("/stamps/{}", s.id);
        let edit = client.get(&format!("{path}/edit")).await;
        edit.assert_ok();
        let html = edit.text();
        let start = html.find(r#"name="due" value=""#).expect("a due input") + 18;
        let shown = &html[start..start + html[start..].find('"').unwrap()];
        client
            .submit("patch", &path, &[("label", "y"), ("due", shown)])
            .await
            .assert_status(303);
        assert_eq!(
            repo.fetch::<Stamp>(s.id).await.unwrap().unwrap().due,
            Some(epoch),
            "{shown} moved the stored instant"
        );
    }
}

// ---- item: controls the actor cannot use are not offered ---------------------------------------

async fn ticket(repo: &Repo, title: &str, owner: i64) -> Ticket {
    repo.create_with::<Ticket>(
        Changeset::new()
            .put(Ticket::TITLE, title)
            .put(Ticket::OWNER_ID, owner),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn the_owner_is_offered_edit_delete_and_every_action() {
    let (client, repo) = setup().await;
    let mine = memo(&repo, "mine", 1).await;
    let base = format!("/memos/{}", mine.id);
    client.log_in(1_i64);
    client
        .get("/memos")
        .await
        .assert_text_contains(r#"<a href="/memos/new">New memo</a>"#);
    let page = client.get(&base).await;
    page.assert_ok()
        .assert_text_contains(&format!(r#"<a href="{base}/edit">Edit</a>"#))
        .assert_text_contains("Delete</button>")
        .assert_text_contains(&format!(r#"action="{base}/pin""#));
}

#[tokio::test]
async fn a_row_the_actor_can_read_but_not_update_has_no_edit_delete_or_action_controls() {
    let (client, repo) = setup().await;
    let public = doc(&repo, "public", 1, true).await;
    let base = format!("/docs/{}", public.id);
    client.log_in(2_i64);
    let page = client.get(&base).await;
    page.assert_ok().assert_text_contains("Back to docs");
    let html = page.text();
    assert!(!html.contains(">Edit</a>"), "{html}");
    assert!(!html.contains("Delete</button>"), "{html}");
    assert!(!html.contains("<h2>Lock</h2>"), "{html}");
    // Hiding is cosmetic: the routes still refuse.
    client.get(&format!("{base}/edit")).await.assert_status(403);
    client.submit("delete", &base, &[]).await.assert_status(403);
    client
        .post_form(&format!("{base}/lock"), &[])
        .await
        .assert_status(403);

    // The owner of the same row sees all three.
    client.log_in(1_i64);
    client
        .get(&base)
        .await
        .assert_text_contains(">Edit</a>")
        .assert_text_contains("Delete</button>")
        .assert_text_contains("<h2>Lock</h2>");
}

#[tokio::test]
async fn a_destroy_policy_that_refuses_hides_delete_while_edit_stays() {
    let (client, repo) = setup().await;
    let t = ticket(&repo, "t", 1).await;
    let base = format!("/tickets/{}", t.id);
    client.log_in(2_i64);
    let page = client.get(&base).await;
    page.assert_ok()
        .assert_text_contains(&format!(r#"<a href="{base}/edit">Edit</a>"#));
    assert!(!page.text().contains("Delete</button>"), "{}", page.text());
    client.submit("delete", &base, &[]).await.assert_status(403);

    client.log_in(1_i64);
    client
        .get(&base)
        .await
        .assert_text_contains("Delete</button>");
}

#[tokio::test]
async fn an_action_policy_that_refuses_hides_that_button_and_an_unruled_action_follows_update() {
    let (client, repo) = setup().await;
    let t = ticket(&repo, "t", 1).await;
    let base = format!("/tickets/{}", t.id);
    client.log_in(2_i64);
    let page = client.get(&base).await;
    let html = page.text();
    assert!(!html.contains("<h2>Close</h2>"), "{html}");
    // `reopen` has no rule of its own, so the (permissive) update rule decides.
    assert!(html.contains("<h2>Reopen</h2>"), "{html}");
    client
        .post_form(&format!("{base}/close"), &[])
        .await
        .assert_status(403);

    client.log_in(1_i64);
    client
        .get(&base)
        .await
        .assert_text_contains("<h2>Close</h2>");
}

#[tokio::test]
async fn an_anonymous_visitor_is_not_offered_new_on_an_actor_aware_resource() {
    let (client, repo) = setup().await;
    let t = ticket(&repo, "t", 1).await;
    // Anonymous reads (the policy says everyone) but cannot create.
    let index = client.get("/tickets").await;
    index.assert_ok();
    assert!(!index.text().contains("New ticket"), "{}", index.text());
    client
        .post_form("/tickets", &[("title", "x")])
        .await
        .assert_status(401);
    let show = client.get(&format!("/tickets/{}", t.id)).await;
    assert!(!show.text().contains("Delete</button>"), "{}", show.text());
    client.log_in(2_i64);
    client
        .get("/tickets")
        .await
        .assert_text_contains(r#"<a href="/tickets/new">New ticket</a>"#);
}

#[tokio::test]
async fn a_trusted_resource_shows_every_control() {
    let (client, repo) = setup().await;
    let n = note(&repo, "n").await;
    let base = format!("/notes/{}", n.id);
    client
        .get(&base)
        .await
        .assert_text_contains(&format!(r#"<a href="{base}/edit">Edit</a>"#))
        .assert_text_contains("Delete</button>")
        .assert_text_contains("<h2>Publish</h2>");
}

/// An installed edge policy is asked about each action, as the action route asks it; a denied
/// one is not offered, an allowed one is, and Edit/Delete (not policy-gated) stay.
#[tokio::test]
async fn an_edge_policy_denying_an_action_hides_its_button_on_a_trusted_resource() {
    use onrush_web::authz::{AuthzContext, Policy};

    struct NoPublish;
    #[async_trait::async_trait]
    impl Policy for NoPublish {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            _resource: onrush_web::authz::ResourceRef,
            action: onrush_web::authz::Action,
            _id: Option<AnyId>,
        ) -> Result<()> {
            match action {
                onrush_web::authz::Action::Custom("publish") => {
                    Err(Error::forbidden("publishing is closed"))
                }
                _ => Ok(()),
            }
        }
    }

    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes()
        .layer(Extension(shared_policy(NoPublish)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let n = note(&repo, "n").await;
    let base = format!("/notes/{}", n.id);
    let page = client.get(&base).await;
    page.assert_ok()
        .assert_text_contains("<h2>Retitle</h2>")
        .assert_text_contains(">Edit</a>")
        .assert_text_contains("Delete</button>");
    assert!(!page.text().contains("<h2>Publish</h2>"), "{}", page.text());
}

/// `can` and the per-action `allowed` are part of the documented context an app template reads.
#[tokio::test]
async fn templates_read_can_and_per_action_allowed() {
    let (client, repo) = setup().await;
    let t = ticket(&repo, "t", 1).await;
    client.log_in(2_i64);
    client
        .get("/audits")
        .await
        .assert_ok()
        .assert_text_contains("ICAN create=true");
    client
        .get(&format!("/audits/{}", t.id))
        .await
        .assert_ok()
        .assert_text_contains("SCAN edit=true destroy=false close=false;");
    client.log_in(1_i64);
    client
        .get(&format!("/audits/{}", t.id))
        .await
        .assert_text_contains("SCAN edit=true destroy=true close=true;");
}

// ---- item: the actor is resolved once per page render -----------------------------------------

/// Counts how many times the session's actor is resolved (a revocation-checked read per call).
struct CountingVerifier(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl onrush_web::SessionAuthVerifier for CountingVerifier {
    async fn verify(&self, _repo: &Repo, _user_id: AnyId, _session: &Session) -> bool {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    }
}

#[tokio::test]
async fn a_show_page_with_several_controls_resolves_the_actor_once_for_them_all() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    templates();
    let repo = Repo::builder()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let verifier: onrush_web::SharedSessionAuthVerifier =
        std::sync::Arc::new(CountingVerifier(count.clone()));
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new()).manage(verifier);
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let mine = ticket(&repo, "mine", 1).await;
    client.log_in(1_i64);
    count.store(0, Ordering::SeqCst);
    // Edit, Delete, New and two actions: five controls to decide.
    let page = client.get(&format!("/tickets/{}", mine.id)).await;
    page.assert_ok()
        .assert_text_contains("Delete</button>")
        .assert_text_contains("/close\"")
        .assert_text_contains("/reopen\"");
    // One resolve reads the record (`conn.record`), one decides every control of the page.
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "actor resolutions per show page"
    );
}

/// The edge policy on the show page is asked with the request's real actor, also on a resource
/// that is not actor-aware (where nothing else on the page needs the actor): a policy that
/// admits one user shows that user the action and hides it from everyone else.
#[tokio::test]
async fn the_show_page_asks_the_edge_policy_with_the_signed_in_actor() {
    use onrush_web::authz::{AuthzContext, Policy};

    struct OnlySeven;
    #[async_trait::async_trait]
    impl Policy for OnlySeven {
        async fn authorize(
            &self,
            ctx: &AuthzContext<'_>,
            _resource: onrush_web::authz::ResourceRef,
            action: onrush_web::authz::Action,
            _id: Option<AnyId>,
        ) -> Result<()> {
            match action {
                onrush_web::authz::Action::Custom("publish")
                    if ctx.actor.user_any_id() != Some(AnyId::from(7_i64)) =>
                {
                    Err(Error::forbidden("only user 7 publishes"))
                }
                _ => Ok(()),
            }
        }
    }

    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes()
        .layer(Extension(shared_policy(OnlySeven)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    let n = note(&repo, "n").await;
    let base = format!("/notes/{}", n.id);
    let page = client.get(&base).await;
    page.assert_ok().assert_text_contains("<h2>Retitle</h2>");
    assert!(!page.text().contains("<h2>Publish</h2>"), "{}", page.text());
    client.log_in(8_i64);
    let page = client.get(&base).await;
    assert!(!page.text().contains("<h2>Publish</h2>"), "{}", page.text());
    client.log_in(7_i64);
    client
        .get(&base)
        .await
        .assert_ok()
        .assert_text_contains("<h2>Publish</h2>");
}

/// The index page decides only `can.create`, which an edge policy has no say in: a trusted
/// resource's index does not resolve the actor at all, even with a policy installed.
#[tokio::test]
async fn a_trusted_index_does_not_resolve_the_actor_even_with_a_policy() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    templates();
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let verifier: onrush_web::SharedSessionAuthVerifier =
        std::sync::Arc::new(CountingVerifier(count.clone()));
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new()).manage(verifier);
    let router = routes()
        .layer(Extension(shared_policy(onrush_web::authz::AllowAll)))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    note(&repo, "n").await;
    client.log_in(1_i64);
    count.store(0, Ordering::SeqCst);
    client
        .get("/notes")
        .await
        .assert_ok()
        .assert_text_contains("/notes/new");
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "actor resolutions per index"
    );
}
