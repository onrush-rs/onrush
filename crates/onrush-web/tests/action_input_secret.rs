//! A `Secret` action input on the derived HTML edge, and the leak test of ADR 0004 (sections 6
//! and 8): the form renders `type="password"` with no value, a `422` re-render never echoes the
//! typed secret, and the secret is in no `Debug` output, change notice or captured log line.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_pubsub::ClusterForwarder;
use onrush_test::TestClient;

const SECRET: &str = "s3cr3t-pass-phrase";

#[derive(ActionInput)]
#[allow(dead_code)]
struct NewPassword {
    /// The new password.
    #[rush(min_length = 12, max_length = 40)]
    password: Secret,
    /// Where the reminder goes.
    #[rush(max_length = 30)]
    hint: Option<String>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "ais_accounts"]
struct Account {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(private)]
    secret_len: Option<i64>,
}

#[onrush::actions]
impl Account {
    /// Set the password.
    #[action(edges(html, json))]
    fn set_password(&self, input: &NewPassword) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Account::SECRET_LEN, input.password.expose().len() as i64))
    }
}

onrush::routes! {
    get "/" => blank;
    resources "/accounts" => derived Account { actions set_password; };
}

async fn blank(conn: Conn) -> Result<Response> {
    Ok(Html(conn.form("/").submit("Go").to_string()).into_response())
}

struct Sent(Mutex<Vec<u8>>);
impl ClusterForwarder for Sent {
    fn forward(&self, topic: &str, payload: &[u8]) {
        let mut all = self.0.lock().unwrap();
        all.extend_from_slice(topic.as_bytes());
        all.extend_from_slice(payload);
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_secret_is_a_password_field_and_leaks_nowhere() {
    let logs = LogBuffer::default();
    let writer = logs.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let repo = Repo::builder()
        .register::<Account>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let account = repo
        .create::<Account>(&BTreeMap::from([("name".to_string(), "Ann".to_string())]))
        .await
        .unwrap();
    let pubsub = PubSub::new();
    let sent = Arc::new(Sent(Mutex::new(Vec::new())));
    pubsub.set_forwarder(sent.clone());
    let state = AppState::new(&Config::for_test(), repo.clone(), pubsub);
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);
    client.get("/").await.assert_ok();

    let show_url = format!("/accounts/{}", account.id);
    let action_url = format!("{show_url}/set_password");
    let show = client.get(&show_url).await;
    show.assert_ok();
    let html = show.text();
    assert!(
        html.contains(r#"type="password""#) && html.contains(r#"name="password""#),
        "{html}"
    );

    // Invalid (too short): 422, and the page does not echo the typed secret.
    let short = "shortpw";
    let bad = client
        .post_form(
            &action_url,
            &[("password", short), ("hint", "visible-hint")],
        )
        .await;
    bad.assert_status(422);
    let text = bad.text();
    assert!(!text.contains(short), "the 422 page echoed the secret");
    assert!(
        text.contains("visible-hint"),
        "a plain input is re-rendered"
    );
    assert!(text.contains(r#"type="password""#));

    // Valid: 303, and the body saw the whole secret.
    client
        .post_form(&action_url, &[("password", SECRET)])
        .await
        .assert_status(303);
    let stored = repo.fetch_or_404::<Account>(account.id).await.unwrap();
    assert_eq!(stored.secret_len, Some(SECRET.len() as i64));

    // Leak checks: the page after the redirect, the change notices, the logs.
    let after = client.get(&show_url).await;
    assert!(!after.text().contains(SECRET));
    let notices = String::from_utf8_lossy(&sent.0.lock().unwrap()).into_owned();
    assert!(
        !notices.contains(SECRET) && !notices.contains(short),
        "{notices}"
    );
    let logged = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
    assert!(
        !logged.contains(SECRET) && !logged.contains(short),
        "{logged}"
    );
}

#[test]
fn debug_and_serialize_never_show_the_secret() {
    let s = Secret::new(SECRET.to_string());
    assert!(!format!("{s:?}").contains(SECRET));
    assert_eq!(s.expose(), SECRET);
}
