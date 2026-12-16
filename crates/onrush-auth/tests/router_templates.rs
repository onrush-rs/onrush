//! ADR 0003, slice 3: an app template named `auth/{name}.html` wins over the built-in page.
//!
//! The template engine is process-wide, so this test has its own binary. The app has a template
//! for the login page only: every other page stays the built-in one.

mod router_app;
use router_app::harness;

#[tokio::test]
async fn an_app_template_wins_over_the_built_in_page() {
    let dir = onrush_test::unique_temp_dir("router-templates");
    std::fs::create_dir_all(dir.join("auth")).unwrap();
    std::fs::write(
        dir.join("auth/login.html"),
        r#"{% extends "onrush:layout" %}
{% block content %}<h1 class="mine">{{ title }} (app page)</h1>{{ form }}{% endblock %}
"#,
    )
    .unwrap();
    onrush_view::templating::configure_dir(&dir);

    let h = harness().await;
    let client = h.client();
    // The app page, with the form (CSRF token and fields) that the router built.
    let login = client.get("/login").await;
    login
        .assert_ok()
        .assert_text_contains("class=\"mine\"")
        .assert_text_contains("(app page)")
        .assert_text_contains("name=\"_csrf_token\"")
        .assert_text_contains("name=\"password\"");
    // The pages without an app template stay built in.
    client
        .get("/register")
        .await
        .assert_ok()
        .assert_text_contains("Create account");
    // A failed login renders through the app page too, with the one generic message.
    client
        .post_form(
            "/login",
            &[
                ("email", "nobody@example.com"),
                ("password", "whatever it is"),
            ],
        )
        .await
        .assert_ok()
        .assert_text_contains("(app page)")
        .assert_text_contains("Invalid email or password.");
    let _ = std::fs::remove_dir_all(dir);
}
