//! `conn.form_for` on a resource with declared `#[policy]`s and a typed action: the edit page
//! reads the record through the read policy (a hidden row is a 404), a readable row the update
//! policy refuses is a 403 on the edit page and on the `PATCH`, and a typed action's
//! `args(..)` field keeps its form kind and its `ResourceSchema::action_inputs` entry.
//!
//! Own integration binary: `templating::configure_dir` writes process-global `OnceLock`s.

use std::sync::OnceLock;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "ffp_docs"]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(textarea)]
    body: String,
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

    /// Rewrite the body; the argument is a `#[rush(textarea)]` column.
    #[action(args(Doc::BODY))]
    fn rewrite(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

fn templates() {
    static DIR: OnceLock<()> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = onrush_test::ScratchDir::new("form-for-policies").remove_at_exit();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("form.html"), "FORM {{ form }}").unwrap();
        onrush_view::templating::configure_dir(&dir);
    });
}

struct DocsController;

impl Controller for DocsController {
    fn base_path() -> &'static str {
        "/docs"
    }

    /// A page every reader gets, with a form (so the CSRF token a `PATCH` needs is in it).
    async fn show(conn: Conn) -> Result<Response> {
        let record: Doc = conn.record().await?;
        let form = conn.form_for_record(&format!("/docs/{}", record.id), &record);
        Ok(conn.render("form.html", context! { form => form }))
    }

    async fn edit(conn: Conn) -> Result<Response> {
        let record: Doc = conn.record_updatable().await?;
        let form = conn.form_for_record(&format!("/docs/{}", record.id), &record);
        Ok(conn.render("form.html", context! { form => form }))
    }

    async fn update(conn: Conn) -> Result<Response> {
        let id = conn.id_for::<Doc>()?;
        match conn.as_actor().await.update::<Doc>(id, conn.input()).await {
            Ok(_) => Ok(conn.redirect("/")),
            Err(Error::Validation(errors)) => {
                let form = conn
                    .form_for::<Doc>(&format!("/docs/{id}"))
                    .method("patch")
                    .errors(&errors);
                Ok(conn.render_invalid("form.html", context! { form => form }))
            }
            Err(other) => Err(other),
        }
    }
}

async fn setup() -> (TestClient, Repo, Uuid, Uuid) {
    templates();
    let repo = Repo::builder()
        .register::<Doc>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut ids = Vec::new();
    for (title, published) in [("private", false), ("public", true)] {
        let doc = repo
            .create_with::<Doc>(
                Changeset::new()
                    .put(Doc::TITLE, title)
                    .put(Doc::BODY, "text")
                    .put(Doc::PUBLISHED, published)
                    .put(Doc::OWNER_ID, 1_i64),
            )
            .await
            .unwrap();
        ids.push(doc.id);
    }
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = Router::new()
        .resources::<DocsController>()
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo, ids[0], ids[1])
}

#[tokio::test]
async fn the_owner_edits_through_the_derived_form() {
    let (client, repo, private, _) = setup().await;
    client.log_in(1_i64);
    let page = client.get(&format!("/docs/{private}/edit")).await;
    page.assert_ok();
    let html = page.text();
    assert!(
        html.contains(r#"<textarea id="field_body" name="body">text</textarea>"#),
        "{html}"
    );
    assert!(!html.contains(r#"name="owner_id""#), "{html}");
    assert!(!html.contains(r#"name="published""#), "{html}");
    client
        .submit(
            "patch",
            &format!("/docs/{private}"),
            &[("title", "renamed")],
        )
        .await
        .assert_status(303);
    let doc = repo.fetch::<Doc>(private).await.unwrap().unwrap();
    assert_eq!(doc.title, "renamed");
}

#[tokio::test]
async fn a_row_the_read_policy_hides_has_no_edit_page() {
    let (client, _repo, private, public) = setup().await;
    client.log_in(2_i64);
    client
        .get(&format!("/docs/{private}/edit"))
        .await
        .assert_status(404);
    // A page user 2 can read carries the CSRF token the PATCH needs.
    client.get(&format!("/docs/{public}")).await.assert_ok();
    client
        .submit("patch", &format!("/docs/{private}"), &[("title", "x")])
        .await
        .assert_status(404);
}

/// The read policy lets user 2 see a published doc, but the update policy refuses it: the edit
/// page (`conn.record_updatable`) is a 403 up front instead of a form whose save is refused,
/// and the `PATCH` itself, the real guard, is a 403 too with nothing written.
#[tokio::test]
async fn a_readable_row_the_update_policy_refuses_is_403_on_edit_and_on_patch() {
    let (client, repo, _, public) = setup().await;
    client.log_in(2_i64);
    // The CSRF token the PATCH needs comes from a page user 2 may read (the show page).
    client.get(&format!("/docs/{public}")).await.assert_ok();
    client
        .get(&format!("/docs/{public}/edit"))
        .await
        .assert_status(403);
    client
        .submit(
            "patch",
            &format!("/docs/{public}"),
            &[("title", "hijacked")],
        )
        .await
        .assert_status(403);
    let doc = repo.fetch::<Doc>(public).await.unwrap().unwrap();
    assert_eq!(doc.title, "public");
}

#[tokio::test]
async fn a_typed_action_argument_keeps_its_schema_entry_and_form_kind() {
    let schema = Doc::resource_schema();
    let action = schema
        .actions
        .iter()
        .find(|a| a.name == "rewrite")
        .expect("the typed action is in the schema");
    let args: Vec<_> = schema.action_inputs(action).map(|i| i.field.name).collect();
    assert_eq!(args, ["body"]);
    let body = schema.fields.iter().find(|f| f.name == "body").unwrap();
    assert!(body.constraints.contains(&onrush_orm::Constraint::Textarea));
}
