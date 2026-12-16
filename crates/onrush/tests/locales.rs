//! Exercise the public one-line setup with real pages, fragments, flashes and extractors.
#![cfg(feature = "locales")]
use onrush::prelude::*;
use onrush_test::{ScratchDir, TestClient};

async fn one_value(conn: Conn) -> Result<Response> {
    conn.input().single("day")?;
    Ok(conn.redirect("/"))
}
async fn home(conn: Conn) -> Response {
    conn.flash(Flash::Success, t!("saved", "Saved { $n }", n = 3));
    conn.render("home.html", context! {})
}
async fn part(conn: Conn) -> Response {
    conn.fragment("_home.html", context! {})
}
async fn translated(t: onrush::i18n::Translator) -> String {
    t.t("title")
}

async fn build_client(dir: &std::path::Path, catalogs: &std::path::Path) -> TestClient {
    let app = Onrush::stateless(Config::for_test())
        .await
        .unwrap()
        .templates(dir)
        .locales(catalogs, "pl")
        .startup()
        .await
        .unwrap();
    let state = app.state().clone();
    let routes = Router::new()
        .route("/", get(home))
        .route("/single", get(one_value))
        .route("/part", get(part))
        .route("/locale", post(onrush::i18n::switch_locale))
        .route("/translated", get(translated));
    TestClient::from_final(
        app.final_router(PolicyRouter::browser(routes, state.clone()))
            .await
            .unwrap(),
        state,
    )
}

#[tokio::test]
async fn one_locale_drives_all_request_paths() {
    use std::fs;
    let dir = ScratchDir::create("locales").unwrap();
    let catalogs = dir.join("locales");
    for (lang, text) in [
        (
            "pl",
            "title = Raport\nonrush-form-single = Podaj tylko jedną wartość.\nsaved = Zapisano { $n }\n",
        ),
        ("en", "title = Report\nsaved = Saved { $n }\n"),
    ] {
        fs::create_dir_all(catalogs.join(lang)).unwrap();
        fs::write(catalogs.join(lang).join("main.ftl"), text).unwrap();
    }
    fs::write(dir.join("home.html"),r#"{% extends "onrush:layout" %}{% block content %}{% include "_home.html" %}{% endblock %}"#).unwrap();
    fs::write(dir.join("_home.html"),r#"{{ locale }} {{ t("title","unused") }} {{ t("saved", n=4) }} {{ t("missing","Hi { $name }",name="<Ada>") }} {{ "1.25"|decimal(2) }}"#).unwrap();
    fs::create_dir(dir.join("errors")).unwrap();
    fs::write(dir.join("errors/404.html"), r#"{{ t("title") }}"#).unwrap();
    let client = build_client(dir.path(), &catalogs).await;
    let repeated = client.get("/single?day=1&day=2").await;
    repeated.assert_status(422);
    repeated.assert_text_contains("Podaj tylko jedną wartość.");
    let response = client.get("/").await;
    response.assert_ok();
    let text = response.plain_text();
    for phrase in [
        "lang=\"pl\"",
        "pl Raport Zapisano 4 Hi &lt;Ada&gt; 1,25",
        "Zapisano 3",
    ] {
        assert!(text.contains(phrase), "{text}");
    }
    let hx = client.htmx();
    hx.get("/?locale=en")
        .await
        .assert_fragment()
        .assert_text_contains("en Report Saved 4");
    hx.get("/part?locale=en")
        .await
        .assert_fragment()
        .assert_text_contains("en Report Saved 4");
    client
        .request("GET", "/translated", &[("Accept-Language", "en")], "")
        .await
        .assert_text_contains("Report");
    client
        .request("GET", "/part?locale=pl", &[("Accept-Language", "en")], "")
        .await
        .assert_text_contains("pl Raport");
    client
        .get("/missing?locale=en")
        .await
        .assert_text_contains("Report");

    client
        .post_form("/locale", &[("language", "xx")])
        .await
        .assert_status(400);
    client
        .post_form(
            "/locale",
            &[("language", "en"), ("return_to", "//external")],
        )
        .await
        .assert_status(400);
    client
        .post_form("/locale", &[("language", "en")])
        .await
        .assert_status(303);
    client.get("/part").await.assert_text_contains("en Report");
    client
        .get("/part?locale=pl")
        .await
        .assert_text_contains("pl Raport");
    hx.get("/part").await.assert_text_contains("en Report");
    let switched = hx
        .post_form("/locale", &[("language", "pl"), ("return_to", "/part")])
        .await;
    assert_eq!(switched.header("hx-redirect"), Some("/part"));
    client.get("/part").await.assert_text_contains("pl Raport");

    // Starting another app must not replace the first app's translations.
    fs::write(
        catalogs.join("pl/main.ftl"),
        "title = Inny\nsaved = Inny { $n }\n",
    )
    .unwrap();
    let other = build_client(dir.path(), &catalogs).await;
    other.get("/part").await.assert_text_contains("pl Inny");
    client.get("/part").await.assert_text_contains("pl Raport");
    assert!(
        Onrush::stateless(Config::for_test())
            .await
            .unwrap()
            .locales(&catalogs, "fr")
            .startup()
            .await
            .is_err()
    );
}
