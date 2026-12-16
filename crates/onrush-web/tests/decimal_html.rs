//! An exact `Decimal` column on the derived HTML pages: a text input with `inputmode="decimal"`
//! (never a number input, so the browser cannot round the digits), the typed string reaches the
//! server unchanged, the pages show and pre-fill the stored scale, and a bad value re-renders the
//! form with a field error and the typed text. Runs on SQLite; the column semantics are covered
//! by the ORM suite on both backends.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A priced item.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dh_priced"]
struct Priced {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    /// What it costs.
    #[rush(required, min = 0.01, max = "99999.99")]
    price: Decimal,
    rate: Option<Decimal>,
}

onrush::routes! {
    resources "/priced" => derived Priced;
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Priced>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

#[tokio::test]
async fn the_form_is_a_decimal_text_input_and_the_pages_keep_the_scale() {
    let (client, repo) = setup().await;
    let new = client.get("/priced/new").await;
    new.assert_ok();
    let html = new.text();
    assert!(
        html.contains(r#"name="price""#) && html.contains(r#"inputmode="decimal""#),
        "{html}"
    );
    assert!(html.contains("pattern="), "{html}");
    // `price` has `min = 0.01`, so its pattern has no minus sign. `rate` has no bound.
    let pattern_of = |name: &str| {
        let at = html.find(&format!(r#"name="{name}""#)).expect(name);
        let tag = &html[at..at + html[at..].find('>').unwrap()];
        let from = tag.find("pattern=\"").expect("pattern") + 9;
        tag[from..from + tag[from..].find('"').unwrap()].to_string()
    };
    assert!(!pattern_of("price").starts_with("-?"), "{html}");
    assert!(pattern_of("rate").starts_with("-?"), "{html}");
    assert!(
        !html.contains(r#"type="number""#),
        "never a number input: {html}"
    );
    assert!(
        html.contains("What it costs."),
        "the doc comment is the hint: {html}"
    );

    client
        .post_form(
            "/priced",
            &[("name", "mug"), ("price", "19.90"), ("rate", "0.0725")],
        )
        .await
        .assert_status(303);
    let row = repo.list::<Priced>().await.unwrap().remove(0);
    assert_eq!(row.price.to_string(), "19.90");
    assert_eq!(row.rate.unwrap().to_string(), "0.0725");

    // The index and show pages print the stored text; the edit form pre-fills it.
    client
        .get("/priced")
        .await
        .assert_ok()
        .assert_text_contains("19.90");
    client
        .get(&format!("/priced/{}", row.id))
        .await
        .assert_ok()
        .assert_text_contains("0.0725");
    let edit = client.get(&format!("/priced/{}/edit", row.id)).await;
    edit.assert_ok();
    assert!(edit.text().contains(r#"value="19.90""#), "{}", edit.text());
    assert!(edit.text().contains(r#"value="0.0725""#), "{}", edit.text());
}

#[tokio::test]
async fn a_bad_decimal_re_renders_the_form_with_the_typed_text() {
    let (client, repo) = setup().await;
    let resp = client
        .post_form("/priced", &[("name", "mug"), ("price", "12,5")])
        .await;
    resp.assert_status(422);
    let html = resp.text();
    assert!(html.contains("is not a valid decimal number"), "{html}");
    assert!(
        html.contains(r#"value="12,5""#),
        "typed text is kept: {html}"
    );
    let resp = client
        .post_form("/priced", &[("name", "mug"), ("price", "-1")])
        .await;
    resp.assert_status(422);
    assert!(
        resp.text()
            .contains("must be greater than or equal to 0.01"),
        "{}",
        resp.text()
    );
    // A fractional bound is exact: one place below it fails, a 28-place sliver too.
    for (price, message) in [
        ("0.009", "must be greater than or equal to 0.01"),
        (
            "0.0099999999999999999999999999",
            "must be greater than or equal to 0.01",
        ),
        ("99999.991", "must be less than or equal to 99999.99"),
    ] {
        let resp = client
            .post_form("/priced", &[("name", "mug"), ("price", price)])
            .await;
        resp.assert_status(422);
        assert!(resp.text().contains(message), "{price}: {}", resp.text());
        assert!(
            resp.text().contains(&format!(r#"value="{price}""#)),
            "typed text is kept: {}",
            resp.text()
        );
    }
    assert!(repo.list::<Priced>().await.unwrap().is_empty());
    client
        .post_form("/priced", &[("name", "mug"), ("price", "0.01")])
        .await
        .assert_status(303);
}

/// A text input has no `min`/`max` (the browser ignores them there), so the page carries no
/// such attribute for a `Decimal` bound: only the server enforces it.
#[tokio::test]
async fn a_decimal_bound_adds_no_html_range_attribute() {
    let (client, _repo) = setup().await;
    let page = client.get("/priced/new").await;
    let html = page.text();
    let price = html
        .split("<input")
        .find(|i| i.contains(r#"name="price""#))
        .unwrap();
    assert!(
        !price.contains(" min=") && !price.contains(" max="),
        "{price}"
    );
}
