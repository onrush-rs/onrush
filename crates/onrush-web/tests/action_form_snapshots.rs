//! Byte-for-byte snapshots of the derived HTML forms of typed actions: the member action form
//! on the show page (prefilled from the record), its `422` re-render (the submitted values and
//! the errors), and the collection action form on the index page. The fixture takes an argument
//! of every field type.
//!
//! The files under `tests/snapshots/` pin the exact bytes, so a refactor of how an action's
//! arguments become form fields cannot change the pages without a reviewed diff. Run with
//! `UPDATE_SNAPSHOTS=1` to rewrite them after an intended change.

use std::collections::BTreeMap;

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A resource with a writable column of every type.
#[derive(Clone, toasty::Model, Resource)]
#[table = "afs_kits"]
struct Kit {
    #[key]
    #[auto]
    id: Uuid,
    /// The display title.
    #[rush(required, min_length = 2, max_length = 40)]
    title: String,
    #[rush(email)]
    contact: Option<String>,
    #[rush(url)]
    site: Option<String>,
    #[rush(one_of = ["memo", "spec"])]
    kind: String,
    #[rush(one_of = ["low", "high"])]
    level: Option<String>,
    #[rush(min = 1, max = 9)]
    qty: i64,
    ratio: f64,
    flag: bool,
    /// Price in euros
    #[rush(decimal, min = 0)]
    price: i64,
    /// When it happens.
    #[rush(datetime)]
    at: i64,
    ref_id: Option<Uuid>,
    #[rush(textarea, max_length = 200)]
    note: Option<String>,
    #[rush(readonly)]
    published: bool,
    #[rush(datetime)]
    due: Option<i64>,
}

#[onrush::actions]
impl Kit {
    /// Take every kind of argument.
    #[action(args(
        Kit::TITLE,
        Kit::CONTACT,
        Kit::SITE,
        Kit::KIND,
        Kit::LEVEL,
        Kit::QTY,
        Kit::RATIO,
        Kit::FLAG,
        Kit::PRICE,
        Kit::AT,
        Kit::REF_ID,
        Kit::NOTE,
        Kit::DUE
    ))]
    fn stamp(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// Start a kit from a title, a quantity and a price.
    #[action(args(Kit::TITLE, Kit::QTY, Kit::PRICE, Kit::LEVEL))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Kit::KIND, "memo"))
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/kits" => derived Kit { actions stamp, collection draft; };
}

/// Gives the test client a CSRF token to submit with.
async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

/// The `<form ...>...</form>` whose `action` is `url`, with the CSRF token and the record id
/// replaced by fixed text.
fn form_with_action(html: &str, url: &str, id: Uuid) -> String {
    let marker = format!(r#"action="{url}""#);
    let at = html
        .find(&marker)
        .unwrap_or_else(|| panic!("no form for {url} in:\n{html}"));
    let start = html[..at]
        .rfind("<form")
        .expect("a <form before the action");
    let end = at + html[at..].find("</form>").expect("a </form>") + "</form>".len();
    let mut form = html[start..end].replace(&id.to_string(), "{id}");
    let token = r#"name="_csrf_token" value=""#;
    let mut out = String::new();
    while let Some(i) = form.find(token) {
        let from = i + token.len();
        let len = form[from..].find('"').expect("a closing quote");
        out.push_str(&form[..from]);
        out.push_str("[token]");
        form = form[from + len..].to_string();
    }
    out + &form
}

/// Compare `text` with `tests/snapshots/{name}`; `UPDATE_SNAPSHOTS=1` rewrites the file.
fn check(name: &str, text: &str) {
    let path = format!("{}/tests/snapshots/{name}", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(format!("{}/tests/snapshots", env!("CARGO_MANIFEST_DIR"))).unwrap();
        std::fs::write(&path, text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert!(
        want == text,
        "{name} changed.\n want: {want}\n  got: {text}"
    );
}

#[tokio::test]
async fn the_action_forms_are_byte_stable() {
    let repo = Repo::builder()
        .register::<Kit>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let kit = repo
        .create::<Kit>(&BTreeMap::from([
            ("title".to_string(), "Stored".to_string()),
            ("contact".to_string(), "a@example.com".to_string()),
            ("kind".to_string(), "spec".to_string()),
            ("level".to_string(), "high".to_string()),
            ("qty".to_string(), "3".to_string()),
            ("ratio".to_string(), "0.5".to_string()),
            ("flag".to_string(), "true".to_string()),
            ("price".to_string(), "19.99".to_string()),
            ("at".to_string(), "2026-07-04T12:00".to_string()),
            ("note".to_string(), "kept <b>note</b>".to_string()),
        ]))
        .await
        .unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.get("/").await.assert_ok();

    let show_url = format!("/kits/{}", kit.id);
    let stamp_url = format!("{show_url}/stamp");
    let show = client.get(&show_url).await;
    show.assert_ok();
    check(
        "member_action_form.html",
        &form_with_action(&show.text(), &stamp_url, kit.id),
    );

    // An invalid submission re-renders the show page with the submitted values and the errors.
    let invalid = client
        .post_form(
            &stamp_url,
            &[
                ("title", "x"),
                ("contact", "not-an-email"),
                ("kind", "other"),
                ("qty", "12"),
                ("price", "abc"),
                ("note", "typed <i>again</i>"),
            ],
        )
        .await;
    invalid.assert_status(422);
    check(
        "member_action_form_invalid.html",
        &form_with_action(&invalid.text(), &stamp_url, kit.id),
    );

    let index = client.get("/kits").await;
    index.assert_ok();
    check(
        "collection_action_form.html",
        &form_with_action(&index.text(), "/kits/draft", kit.id),
    );
}
