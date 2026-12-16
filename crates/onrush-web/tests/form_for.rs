//! `conn.form_for::<R>(..)` end to end: the form a real derived resource produces, through
//! the real pipeline (CSRF, old input and errors on a 422, an edit form with `PATCH`).
//!
//! Own integration binary: `templating::configure_dir` writes process-global `OnceLock`s.

use std::sync::OnceLock;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "ff_authors"]
struct Author {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    articles: toasty::Deferred<Vec<Article>>,
}

/// A resource with every column kind, and every kind of column a form must never offer.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ff_articles"]
struct Article {
    #[key]
    #[auto]
    id: Uuid,
    /// Shown in lists. `"><script>alert(1)</script>`
    #[rush(required, min_length = 2, max_length = 20)]
    title: String,
    #[rush(textarea)]
    body: String,
    #[rush(email)]
    contact: String,
    #[rush(url)]
    site: String,
    #[rush(one_of = ["draft", "live"])]
    mode: String,
    published: bool,
    #[rush(min = 0, max = 99)]
    views: i64,
    ratio: f64,
    #[rush(decimal, min = 100)]
    price: i64,
    #[rush(datetime)]
    starts_at: i64,
    ref_code: Uuid,
    subtitle: Option<String>,
    // Never rendered, not even as `type="hidden"`:
    #[rush(private)]
    secret: String,
    #[rush(readonly)]
    locked: String,
    #[rush(skip)]
    internal: Option<String>,
    #[rush(actor)]
    editor_id: i64,
    #[rush(created_at)]
    created_at: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[rush(attachment)]
    cover: Option<String>,
    #[index]
    author_id: Uuid,
    #[belongs_to(key = author_id, references = id)]
    author: toasty::Deferred<Author>,
}

/// A child whose parent is fixed at creation: the foreign key is `readonly`, so it is
/// off the cast allowlist as well as out of the form.
#[derive(Clone, toasty::Model, Resource)]
#[table = "ff_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    text: String,
    #[rush(one_of = ["low", "high"])]
    level: Option<String>,
    #[rush(datetime)]
    due_at: Option<i64>,
    #[index]
    #[rush(readonly)]
    author_id: Uuid,
    #[belongs_to(key = author_id, references = id)]
    author: toasty::Deferred<Author>,
}

fn templates() {
    static DIR: OnceLock<()> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("form-for").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("form.html"), "FORM {{ form }}").unwrap();
        onrush_view::templating::configure_dir(&dir);
    });
}

const NEVER: &[&str] = &[
    "id",
    "secret",
    "locked",
    "internal",
    "editor_id",
    "created_at",
    "updated_at",
    "deleted_at",
    "cover",
    "author_id",
];

async fn new(conn: Conn) -> Result<Response> {
    Ok(conn.render(
        "form.html",
        context! { form => conn.form_for::<Article>("/articles") },
    ))
}

async fn create(conn: Conn) -> Result<Response> {
    let mut errors = ValidationErrors::new();
    errors.add("title", "can't be blank");
    errors.add(ValidationErrors::BASE, "please fix the form");
    Ok(conn.render_invalid(
        "form.html",
        context! { form => conn.form_for::<Article>("/articles").errors(&errors) },
    ))
}

async fn edit(conn: Conn) -> Result<Response> {
    let article = conn
        .repo()
        .fetch_or_404::<Article>(conn.id_for::<Article>()?)
        .await?;
    let form = conn.form_for_record(&format!("/articles/{}", article.id), &article);
    Ok(conn.render("form.html", context! { form => form }))
}

/// A failed update: the record's values, the submitted ones over them, and the errors.
async fn update(conn: Conn) -> Result<Response> {
    let article = conn
        .repo()
        .fetch_or_404::<Article>(conn.id_for::<Article>()?)
        .await?;
    let mut errors = ValidationErrors::new();
    errors.add("views", "is too big");
    let form = conn
        .form_for_record(&format!("/articles/{}", article.id), &article)
        .errors(&errors);
    Ok(conn.render_invalid("form.html", context! { form => form }))
}

/// A real update through the changeset: a 303 on success, the derived form on a 422.
async fn update_note(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<Note>()?;
    match conn.repo().update::<Note>(id, conn.params()).await {
        Ok(_) => Ok(conn.redirect("/")),
        Err(Error::Validation(errors)) => {
            let form = conn
                .form_for::<Note>(&format!("/notes/{id}"))
                .method("patch")
                .errors(&errors);
            Ok(conn.render_invalid("form.html", context! { form => form }))
        }
        Err(other) => Err(other),
    }
}

async fn edit_note(conn: Conn) -> Result<Response> {
    let note = conn
        .repo()
        .fetch_or_404::<Note>(conn.id_for::<Note>()?)
        .await?;
    let form = conn.form_for_record(&format!("/notes/{}", note.id), &note);
    Ok(conn.render("form.html", context! { form => form }))
}

/// A create whose form leaves the required parent out: its error must still show.
async fn create_note(conn: Conn) -> Result<Response> {
    let mut errors = ValidationErrors::new();
    errors.add("author_id", "can't be blank");
    Ok(conn.render_invalid(
        "form.html",
        context! { form => conn.form_for::<Note>("/notes").errors(&errors) },
    ))
}

async fn search(conn: Conn) -> Result<Response> {
    let form = conn.form_for::<Article>("/search").method("get");
    Ok(conn.render("form.html", context! { form => form }))
}

async fn setup() -> (TestClient, Repo) {
    templates();
    let repo = Repo::builder()
        .register::<Author>()
        .register::<Article>()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = Router::new()
        .route("/articles/new", get(new))
        .route("/articles", post(create))
        .route("/articles/{id}/edit", get(edit))
        .route("/articles/{id}", post(update))
        .route("/search", get(search))
        .route("/notes", post(create_note))
        .route("/notes/{id}", post(update_note))
        .route("/notes/{id}/edit", get(edit_note))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

#[tokio::test]
async fn every_column_kind_renders_its_input() {
    let (client, _repo) = setup().await;
    let r = client.get("/articles/new").await;
    r.assert_ok();
    let html = r.text();
    for expected in [
        r#"<input type="text" id="field_title" name="title" minlength="2" maxlength="20" required>"#,
        r#"<textarea id="field_body" name="body"></textarea>"#,
        r#"<input type="email" id="field_contact" name="contact">"#,
        r#"<input type="url" id="field_site" name="site">"#,
        r#"<select id="field_mode" name="mode"><option value=""></option><option value="draft">draft</option><option value="live">live</option></select>"#,
        r#"<input type="checkbox" id="field_published" name="published" value="true">"#,
        r#"<input type="number" id="field_views" name="views" min="0" max="99">"#,
        r#"<input type="number" id="field_ratio" name="ratio" step="any">"#,
        r#"<input type="number" id="field_price" name="price" step="0.01" min="1.00">"#,
        r#"<input type="datetime-local" id="field_starts_at" name="starts_at">"#,
        r#"<input type="text" id="field_ref_code" name="ref_code">"#,
        r#"<input type="text" id="field_subtitle" name="subtitle">"#,
        r#"<label for="field_starts_at">Starts at</label>"#,
        r#"<button type="submit">Save</button>"#,
        "_csrf_token",
    ] {
        assert!(html.contains(expected), "missing {expected}\n{html}");
    }
}

#[tokio::test]
async fn a_server_owned_column_is_never_rendered_not_even_hidden() {
    let (client, _repo) = setup().await;
    let r = client.get("/articles/new").await;
    let html = r.text();
    for name in NEVER {
        assert!(
            !html.contains(&format!("name=\"{name}\"")),
            "`{name}` leaked into the form: {html}"
        );
    }
    // The only hidden inputs are the framework's own and the checkbox's `false`.
    for part in html.split("type=\"hidden\"").skip(1) {
        let name = part
            .split("name=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(
            ["_csrf_token", "published"].contains(&name),
            "hidden `{name}`: {html}"
        );
    }
}

#[tokio::test]
async fn the_field_description_is_a_hint_and_is_escaped() {
    let (client, _repo) = setup().await;
    let r = client.get("/articles/new").await;
    let html = r.text();
    assert!(html.contains(r#"<small class="hint">"#), "{html}");
    assert!(html.contains("Shown in lists."), "{html}");
    assert!(!html.contains("<script>"), "{html}");
    assert!(html.contains("&lt;script&gt;"), "{html}");
}

#[tokio::test]
async fn a_422_keeps_the_old_input_escaped_and_shows_the_errors() {
    let (client, _repo) = setup().await;
    let r = client
        .post_form(
            "/articles",
            &[
                ("title", r#""><script>x</script>"#),
                ("published", "true"),
                ("views", "7"),
            ],
        )
        .await;
    r.assert_status(422);
    let html = r.text();
    assert!(!html.contains("<script>"), "{html}");
    assert!(html.contains("&lt;script&gt;x&lt;"), "{html}");
    assert!(html.contains(r#"value="true" checked"#), "{html}");
    assert!(html.contains(r#"value="7""#), "{html}");
    assert!(
        html.contains(r#"<ul class="field-errors">"#) && html.contains("blank"),
        "{html}"
    );
    assert!(
        html.contains(r#"<ul class="form-errors">"#) && html.contains("please fix the form"),
        "{html}"
    );
}

#[tokio::test]
async fn a_get_form_carries_no_csrf_token() {
    let (client, _repo) = setup().await;
    let r = client.get("/search").await;
    let html = r.text();
    assert!(html.contains(r#"method="get""#), "{html}");
    assert!(!html.contains("_csrf_token"), "{html}");
    assert!(!html.contains("_method"), "{html}");
}

async fn make_article(repo: &Repo) -> Article {
    let author = repo
        .create::<Author>(&[("name".to_string(), "Ann".to_string())].into())
        .await
        .unwrap();
    let params = [
        ("title", "Old title"),
        ("body", "Long body"),
        ("contact", "a@example.com"),
        ("site", "https://example.com"),
        ("mode", "live"),
        ("published", "true"),
        ("views", "3"),
        ("ratio", "1.5"),
        ("price", "12.34"),
        ("starts_at", "1970-01-02T00:00"),
        ("ref_code", "018f4c52-7a3b-7c1e-9a52-3f1d2b6c8e01"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    repo.as_actor(Actor::user(1))
        .create_with::<Article>(
            Article::changeset(&params)
                .put(Article::SECRET, "hunter2")
                .put(Article::LOCKED, "sealed")
                .put(Article::AUTHOR_ID, author.id),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn an_edit_form_holds_the_records_values_and_patches() {
    let (client, repo) = setup().await;
    let article = make_article(&repo).await;
    let r = client.get(&format!("/articles/{}/edit", article.id)).await;
    r.assert_ok();
    let html = r.text();
    assert!(html.contains(r#"name="_method" value="PATCH""#), "{html}");
    assert!(
        html.contains(&format!(r#"action="/articles/{}""#, article.id)),
        "{html}"
    );
    for expected in [
        r#"name="title" value="Old title""#,
        ">Long body</textarea>",
        r#"name="contact" value="a@example.com""#,
        r#"<option value="live" selected>live</option>"#,
        r#"value="true" checked"#,
        r#"name="views" value="3""#,
        r#"value="1.5""#,
        r#"value="12.34""#,
        r#"value="1970-01-02T00:00""#,
    ] {
        assert!(html.contains(expected), "missing {expected}\n{html}");
    }
    // The record's private and server-owned columns stay out of the page.
    for leaked in ["hunter2", "sealed"] {
        assert!(!html.contains(leaked), "{leaked} leaked: {html}");
    }
    assert!(html.contains(r#"<button type="submit">Save</button>"#));
}

#[tokio::test]
async fn submitted_values_override_the_record_on_a_failed_update() {
    let (client, repo) = setup().await;
    let article = make_article(&repo).await;
    client
        .get(&format!("/articles/{}/edit", article.id))
        .await
        .assert_ok();
    let r = client
        .post_form(
            &format!("/articles/{}", article.id),
            &[("title", "Typed over"), ("views", "500")],
        )
        .await;
    r.assert_status(422);
    let html = r.text();
    assert!(
        html.contains(r#"name="title" value="Typed over""#),
        "{html}"
    );
    assert!(!html.contains("Old title"), "{html}");
    // Not submitted: the record's value stays.
    assert!(
        html.contains(r#"name="contact" value="a@example.com""#),
        "{html}"
    );
    assert!(html.contains("is too big"), "{html}");
}

async fn make_note(repo: &Repo, due_at: i64) -> Note {
    let author = repo
        .create::<Author>(&[("name".to_string(), "Ann".to_string())].into())
        .await
        .unwrap();
    let params = [("text", "Hi"), ("level", "high")]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
    repo.create_with::<Note>(
        Note::changeset(&params)
            .put(Note::AUTHOR_ID, author.id)
            .put(Note::DUE_AT, due_at),
    )
    .await
    .unwrap()
}

/// Submit the edit page's form back unchanged, the way a browser would.
fn form_values(html: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for chunk in html.split("<input").skip(1) {
        let tag = chunk.split('>').next().unwrap();
        let get = |attr: &str| {
            tag.split(&format!(" {attr}=\""))
                .nth(1)
                .map(|v| v.split('"').next().unwrap().to_string())
        };
        if let (Some(name), Some(value)) = (get("name"), get("value"))
            && !name.starts_with('_')
        {
            out.push((name, value));
        }
    }
    for chunk in html.split("<select").skip(1) {
        let name = chunk
            .split("name=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let value = chunk
            .split("</select>")
            .next()
            .unwrap()
            .split("<option value=\"")
            .skip(1)
            .find(|o| o.contains("\" selected>"))
            .map(|o| o.split('"').next().unwrap().to_string())
            .unwrap_or_default();
        out.push((name.to_string(), value));
    }
    out
}

#[tokio::test]
async fn an_unchanged_edit_form_round_trips_a_datetime_with_seconds() {
    let (client, repo) = setup().await;
    // 2026-03-04T05:06:07Z
    let note = make_note(&repo, 1_772_600_767).await;
    let html = client
        .get(&format!("/notes/{}/edit", note.id))
        .await
        .text()
        .to_string();
    assert!(
        html.contains(r#"value="2026-03-04T05:06:07" step="1""#),
        "{html}"
    );
    let values = form_values(&html);
    let pairs: Vec<(&str, &str)> = values
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    client
        .post_form(&format!("/notes/{}", note.id), &pairs)
        .await
        .assert_status(303);
    let after = repo.fetch_or_404::<Note>(note.id).await.unwrap();
    assert_eq!(
        after.due_at,
        Some(1_772_600_767),
        "the edit form changed the time"
    );
    assert_eq!(after.level.as_deref(), Some("high"));
}

#[tokio::test]
async fn an_optional_one_of_can_be_cleared_through_the_blank_option() {
    let (client, repo) = setup().await;
    let note = make_note(&repo, 0).await;
    let html = client
        .get(&format!("/notes/{}/edit", note.id))
        .await
        .text()
        .to_string();
    assert!(
        html.contains(r#"<option value=""></option><option value="low">low</option><option value="high" selected>high</option>"#),
        "{html}"
    );
    client
        .post_form(&format!("/notes/{}", note.id), &[("level", "")])
        .await
        .assert_status(303);
    let after = repo.fetch_or_404::<Note>(note.id).await.unwrap();
    assert_eq!(after.level, None);
}

#[tokio::test]
async fn a_query_string_does_not_overwrite_the_record_on_an_edit_page() {
    let (client, repo) = setup().await;
    let note = make_note(&repo, 0).await;
    let html = client
        .get(&format!("/notes/{}/edit?text=Injected", note.id))
        .await
        .text()
        .to_string();
    assert!(html.contains(r#"name="text" value="Hi""#), "{html}");
    assert!(!html.contains("Injected"), "{html}");
}

#[tokio::test]
async fn an_error_for_a_field_the_form_leaves_out_is_shown_not_dropped() {
    let (client, _repo) = setup().await;
    client.get("/articles/new").await.assert_ok(); // a page with the CSRF token
    let r = client.post_form("/notes", &[("text", "x")]).await;
    r.assert_status(422);
    let html = r.text();
    assert!(!html.contains(r#"name="author_id""#), "{html}");
    assert!(
        html.contains(r#"<ul class="form-errors"><li>Author id can&#x27;t be blank</li></ul>"#)
            || html.contains(r#"<ul class="form-errors"><li>Author id can't be blank</li></ul>"#),
        "{html}"
    );
}

#[tokio::test]
async fn a_readonly_foreign_key_cannot_be_re_parented_by_a_submitted_value() {
    let (client, repo) = setup().await;
    let note = make_note(&repo, 0).await;
    let other = repo
        .create::<Author>(&[("name".to_string(), "Bob".to_string())].into())
        .await
        .unwrap();
    let other_id = other.id.to_string();
    client
        .get(&format!("/notes/{}/edit", note.id))
        .await
        .assert_ok();
    client
        .post_form(
            &format!("/notes/{}", note.id),
            &[("text", "Moved?"), ("author_id", other_id.as_str())],
        )
        .await
        .assert_status(303);
    let after = repo.fetch_or_404::<Note>(note.id).await.unwrap();
    assert_eq!(after.text, "Moved?");
    assert_eq!(
        after.author_id, note.author_id,
        "re-parented through the form"
    );
}
