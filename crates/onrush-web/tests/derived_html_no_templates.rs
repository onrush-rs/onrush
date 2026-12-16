//! Derived pages render with the built-in templates alone when the app never configured a
//! templates directory (no `.templates(..)`), instead of a `500` at request time. Own binary:
//! the template engine is process-global and must stay unconfigured here.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dhnt_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

onrush::routes! {
    resources "/notes" => derived Note;
}

#[tokio::test]
async fn without_a_templates_dir_the_built_in_pages_render() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let n = repo
        .create_with::<Note>(Changeset::new().put(Note::TITLE, "n"))
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    for path in [
        "/notes".to_string(),
        "/notes/new".to_string(),
        format!("/notes/{}", n.id),
        format!("/notes/{}/edit", n.id),
    ] {
        client
            .get(&path)
            .await
            .assert_ok()
            .assert_text_contains("<html");
    }
    client.get("/notes").await.assert_text_contains("New note");
    client
        .get(&format!("/notes/{}", n.id))
        .await
        .assert_text_contains("Delete");
    // The whole create flow works with no templates dir too.
    client
        .post_form("/notes", &[("title", "second")])
        .await
        .assert_status(303);
    client.get("/notes").await.assert_text_contains("second");
    // An app template is still not available: only the framework's own render.
    assert!(onrush_view::templating::render_global("home.html", ()).is_err());
}
