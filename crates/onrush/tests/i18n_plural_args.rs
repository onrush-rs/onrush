//! A numeric argument selects the plural form of an app message: `conn.t_with` and a
//! `MessageKey` (`Error::invalid_key`, shown as the flash of a refused derived action) give the
//! catalogue a Fluent number, not a string. Polish has the forms one, few, many and other.
#![cfg(feature = "i18n-error-pages")]

use onrush::prelude::*;
use onrush_i18n::{I18n, error_pages_locale, langid};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// A row that carries the count of the message.
#[derive(Clone, toasty::Model, Resource)]
#[table = "plural_counters"]
struct Counter {
    #[key]
    #[auto]
    id: Uuid,
    n: String,
}

#[onrush::actions]
impl Counter {
    /// Always refused, with the count in a translatable base error.
    #[action]
    fn snooze(&self) -> Result<Changeset<Self>> {
        Err(Error::invalid_key(
            MessageKey::new("snoozes", "{ $n } snoozes").arg("n", &self.n),
        ))
    }
}

async fn say(conn: Conn) -> Result<Response> {
    let n: String = conn.route_param("n")?;
    Ok(Html(format!("<p>{}</p>", conn.t_with("snoozes", &[("n", &n)]))).into_response())
}

onrush::routes! {
    get "/say/{n}" => say;
    resources "/counters" => derived Counter { actions snooze; };
}

async fn client() -> TestClient {
    let repo = Repo::builder()
        .register::<Counter>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/plural_locales");
    let catalogue = I18n::builder(dir, langid!("en-US"))
        .build()
        .unwrap()
        .shared();
    let app = Onrush::new(Config::for_test(), repo)
        .error_pages(
            onrush::web::error_pages::from_fn(|_, _| None).locale(error_pages_locale(catalogue)),
        )
        .startup()
        .await
        .unwrap();
    let state = app.state().clone();
    let router = app
        .final_router(PolicyRouter::browser(routes(), state.clone()))
        .await
        .unwrap();
    TestClient::from_final(router, state)
}

const POLISH: [(&str, &str); 7] = [
    ("1", "1 drzemka"),
    ("2", "2 drzemki"),
    ("5", "5 drzemek"),
    ("22", "22 drzemki"),
    ("12", "12 drzemek"),
    ("0", "0 drzemek"),
    ("1.5", "1.5 drzemki (ułamek)"),
];

#[tokio::test]
async fn conn_t_with_selects_the_plural_form_by_number() {
    let client = client().await;
    for (n, want) in POLISH {
        let page = client.get(&format!("/say/{n}?locale=pl")).await;
        page.assert_ok();
        assert_eq!(page.visible_text(), want, "n = {n}");
    }
    let en = client.get("/say/1?locale=en-US").await;
    assert_eq!(en.visible_text(), "1 snooze");
    let en = client.get("/say/3?locale=en-US").await;
    assert_eq!(en.visible_text(), "3 snoozes");
    // Text that is not a plain number stays text: the default form.
    let id = client.get("/say/007?locale=pl").await;
    assert_eq!(id.visible_text(), "007 drzemki (ułamek)");
}

#[tokio::test]
async fn a_message_key_selects_the_plural_form_by_number() {
    let client = client().await;
    for (n, want) in POLISH {
        let row = client
            .state()
            .repo()
            .create_with::<Counter>(Changeset::new().put(Counter::N, n.to_string()))
            .await
            .unwrap();
        client
            .get(&format!("/counters/{}?locale=pl", row.id))
            .await
            .assert_ok();
        let refused = client
            .post_form(&format!("/counters/{}/snooze?locale=pl", row.id), &[])
            .await;
        let page = if refused.status().is_redirection() {
            let to = refused.redirect_target().unwrap().to_string();
            let sep = if to.contains('?') { '&' } else { '?' };
            client.get(&format!("{to}{sep}locale=pl")).await
        } else {
            refused
        };
        let text = page.visible_text();
        assert!(text.contains(want), "n = {n}: {text}");
    }
}
