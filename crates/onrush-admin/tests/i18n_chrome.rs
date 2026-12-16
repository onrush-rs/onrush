//! ADR 0036: the derived pages, the admin pages and the default flash texts speak the language of
//! the visitor once the app installs the locale resolver of `onrush-i18n`, and print English
//! with no change when it does not.
//!
//! The Polish catalogue is `tests/locales/pl/main.ftl`. It translates only some messages: the
//! others keep their English default.

use axum::Router;
use onrush::prelude::*;
use onrush_admin::AdminResources;
use onrush_core::Environment;
use onrush_i18n::{I18n, error_pages_locale, langid};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A line of an order.
#[derive(Clone, toasty::Model, Resource)]
#[table = "i18n_items"]
#[rush(title = "Line item")]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "SKU")]
    sku: String,
    #[rush(readonly)]
    published: bool,
}

#[onrush::actions]
impl Item {
    /// Publish the item.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Item::PUBLISHED, true))
    }
}

onrush::routes! {
    resources "/items" => derived Item { actions publish; };
}

async fn client(i18n: bool) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Item>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let mut app = Onrush::new(config, repo.clone());
    if i18n {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/locales");
        // The default `use_isolating`: a `{"{name}"}` placeholder is a string literal, so
        // Fluent puts no bidi marks around it.
        let catalogue = I18n::builder(dir, langid!("en-US"))
            .build()
            .unwrap()
            .shared();
        app = app.error_pages(
            onrush::web::error_pages::from_fn(|_, _| None).locale(error_pages_locale(catalogue)),
        );
    }
    let app = app.startup().await.unwrap();
    let state = app.state().clone();
    let raw = routes().merge(Router::new().admin_resource::<Item>("/admin/items"));
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    let router = router.layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.headers_mut()
                .entry(axum::http::header::HOST)
                .or_insert(axum::http::HeaderValue::from_static("localhost"));
            next.run(req).await
        },
    ));
    (TestClient::from_final(router, state), repo)
}

async fn get_in(client: &TestClient, path: &str, language: &str) -> onrush_test::TestResponse {
    client
        .request("GET", path, &[("accept-language", language)], "")
        .await
}

async fn item(repo: &Repo) -> Item {
    repo.create_with::<Item>(Changeset::new().put(Item::SKU, "A-1"))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_derived_page_follows_accept_language() {
    let (client, repo) = client(true).await;
    let empty = get_in(&client, "/items", "pl-PL,pl;q=0.9,en;q=0.5").await;
    empty.assert_ok();
    empty.assert_text_contains(r#"<html lang="pl""#);
    empty.assert_text_contains("Pobierz CSV");
    // The struct title and the plural come from the catalogue.
    empty.assert_text_contains("Nowa pozycja");
    empty.assert_text_contains("Brak: pozycje.");
    assert!(!empty.text().contains("Download CSV"), "{}", empty.text());

    let row = item(&repo).await;
    let index = get_in(&client, "/items", "pl").await;
    // A column title and a boolean come from the catalogue; a text that the catalogue lacks
    // (the pagination label) keeps its English default.
    index.assert_text_contains("<th scope=\"col\">Kod</th>");
    index.assert_text_contains("<td>Nie</td>");
    let show = get_in(&client, &format!("/items/{}", row.id), "pl").await;
    show.assert_text_contains("Edytuj");
    show.assert_text_contains("Opublikuj");
    show.assert_text_contains("Back to pozycje");
}

#[tokio::test]
async fn the_existing_resolver_signals_still_work() {
    let (client, _) = client(true).await;
    // `?locale=` wins over the header.
    let by_query = get_in(&client, "/items?locale=pl", "en").await;
    by_query.assert_text_contains("Pobierz CSV");
    let english = get_in(&client, "/items", "en").await;
    english.assert_text_contains("Download CSV");
    english.assert_text_contains(r#"<html lang="en-US""#);
}

#[tokio::test]
async fn the_flash_texts_are_translated() {
    let (client, repo) = client(true).await;
    let created = client
        .post_form("/items?locale=pl", &[("sku", "B-2")])
        .await;
    created.assert_status(303);
    let page = client.follow_redirect(&created).await;
    page.assert_text_contains("Pozycja zapisano.");

    let row = item(&repo).await;
    let run = client
        .post_form(&format!("/items/{}/publish?locale=pl", row.id), &[])
        .await;
    run.assert_status(303);
    // The action takes its name from the catalogue, in lower case.
    client
        .follow_redirect(&run)
        .await
        .assert_text_contains("Gotowe: opublikuj.");
}

#[tokio::test]
async fn an_admin_page_is_translated() {
    let (client, repo) = client(true).await;
    item(&repo).await;
    client.log_in(1);
    let page = get_in(&client, "/admin/items", "pl").await;
    page.assert_ok();
    page.assert_text_contains("Przełącz");
    page.assert_text_contains("Działasz jako");
    page.assert_text_contains("Pobierz CSV");
    page.assert_text_contains("Kod");
    // A message that the catalogue lacks keeps its English default.
    page.assert_text_contains("Reset to myself");
    // A signed-in operator who acts as Anonymous sees the acting actor named in Polish.
    client
        .post_form(
            "/admin/items/_actor",
            &[("mode", "anonymous"), ("return", "/admin/items")],
        )
        .await
        .assert_status(303);
    let page = get_in(&client, "/admin/items", "pl").await;
    page.assert_text_contains("Działasz jako <strong>Anonim</strong>");
    // The anonymous actor is named in Polish.
    let anonymous = client.new_browser();
    let page = get_in(&anonymous, "/admin/items", "pl").await;
    page.assert_text_contains("Anonim");
}

#[tokio::test]
async fn with_no_resolver_the_pages_print_english() {
    let (client, repo) = client(false).await;
    let row = item(&repo).await;
    let index = get_in(&client, "/items", "pl").await;
    index.assert_text_contains(r#"<html lang="en""#);
    index.assert_text_contains("Download CSV");
    index.assert_text_contains("New line item");
    index.assert_text_contains("<th scope=\"col\">SKU</th>");
    index.assert_text_contains("<td>No</td>");
    let run = client
        .post_form(&format!("/items/{}/publish?locale=pl", row.id), &[])
        .await;
    client
        .follow_redirect(&run)
        .await
        .assert_text_contains("Done: publish.");
}

/// No Fluent bidi isolation mark reaches a page: the placeholders are string literals.
#[tokio::test]
async fn no_bidi_isolation_marks_leak() {
    let (client, repo) = client(true).await;
    let row = item(&repo).await;
    for path in [
        "/items".to_string(),
        format!("/items/{}", row.id),
        "/items/new".into(),
    ] {
        let page = get_in(&client, &path, "pl").await;
        page.assert_ok();
        assert!(
            !page.text().contains(['\u{2068}', '\u{2069}']),
            "{path}: {}",
            page.text()
        );
    }
    let page = get_in(&client, "/items", "pl").await;
    page.assert_text_contains("Nowa pozycja");
}

/// The `locale` cookie picks the language, also when the browser sends it in a second `cookie`
/// header beside the session cookie (HTTP/2 splits cookies this way).
#[tokio::test]
async fn the_locale_cookie_picks_the_language() {
    let (client, _) = client(true).await;
    // A first request: the jar now holds the session cookie, which the client sends first.
    client.get("/items").await.assert_ok();
    let page = client
        .request("GET", "/items", &[("cookie", "locale=pl")], "")
        .await;
    page.assert_ok();
    page.assert_text_contains("Pobierz CSV");
    page.assert_text_contains(r#"<html lang="pl""#);
    // The cookie wins over `Accept-Language`.
    let page = client
        .request(
            "GET",
            "/items",
            &[("cookie", "locale=pl"), ("accept-language", "en")],
            "",
        )
        .await;
    page.assert_text_contains("Pobierz CSV");
}

/// A catalogue text is text: markup in it prints escaped, in a template, a table, a form and a
/// flash.
#[tokio::test]
async fn catalogue_texts_are_escaped() {
    let (client, repo) = client(true).await;
    let row = item(&repo).await;
    let index = get_in(&client, "/items", "de").await;
    index.assert_ok();
    let body = index.text();
    for raw in ["<script>csv()", "<u>Kode</u>"] {
        assert!(!body.contains(raw), "{raw} unescaped: {body}");
    }
    index.assert_text_contains("&lt;script&gt;csv()");
    index.assert_text_contains("&lt;u&gt;Kode&lt;/u&gt;");

    let show = get_in(&client, &format!("/items/{}", row.id), "de").await;
    assert!(
        !show.text().contains("<em>Publizieren</em>"),
        "{}",
        show.text()
    );
    show.assert_text_contains("&lt;em&gt;Publizieren&lt;/em&gt;");

    let form = get_in(&client, "/items/new", "de").await;
    assert!(!form.text().contains("<b>Sichern</b>"), "{}", form.text());
    form.assert_text_contains("&lt;b&gt;Sichern&lt;/b&gt;");

    let created = client
        .post_form("/items?locale=de", &[("sku", "<i>x</i>")])
        .await;
    created.assert_status(303);
    let page = client.follow_redirect(&created).await;
    assert!(!page.text().contains("<img src=x"), "{}", page.text());
    page.assert_text_contains("&lt;img src=x onerror=created()&gt;");
}
