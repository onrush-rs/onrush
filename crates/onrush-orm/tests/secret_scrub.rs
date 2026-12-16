//! The edges and the engine zero the secret values of an action call (ADR 0004, section 6).
//! A `Secret` is zeroed in the cast, but the params map that the edge built holds the text too;
//! `ActionSpec::scrub_secrets` zeroes those copies, and the engine calls it on every call it owns.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    ActionCall, ActionInput, Actions, Actor, Changeset, Repo, Resource, Result, Secret, actions,
    toasty,
};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(ActionInput)]
struct Rotate {
    #[rush(max_length = 8)]
    note: String,
    #[rush(min_length = 8)]
    token: Secret,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "scrub_keys"]
struct Key {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    label: String,
    #[rush(readonly)]
    len: i64,
}

#[actions]
impl Key {
    /// Rotate with a token.
    #[action(edges(html, json))]
    fn rotate(&self, input: &Rotate) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Key::LEN, input.token.expose().len() as i64))
    }

    /// Make a key from a token.
    #[action(edges(html, json))]
    fn mint(input: &Rotate) -> Result<Changeset<Self>> {
        Ok(Changeset::new()
            .put(Key::LABEL, input.note.clone())
            .put(Key::LEN, input.token.expose().len() as i64))
    }
}

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

impl Buf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn capture() -> (Buf, tracing::subscriber::DefaultGuard) {
    let buf = Buf::default();
    let guard = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .finish()
        .set_default();
    (buf, guard)
}

fn spec(name: &str) -> &'static onrush_orm::ActionSpec {
    Key::resource_schema()
        .actions
        .iter()
        .find(|s| s.name == name)
        .unwrap()
}

fn params(token: &str) -> BTreeMap<String, String> {
    [("note", "n"), ("token", token)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn the_helper_zeroes_secret_values_and_keeps_the_rest() {
    let mut p = params("hunter2-hunter2");
    p.insert("token[0]".into(), "second-copy".into());
    assert_eq!(spec("rotate").secret_inputs(), ["token"]);
    assert_eq!(spec("rotate").scrub_secrets(&mut p), 2);
    assert_eq!(p["token"], "");
    assert_eq!(p["token[0]"], "");
    assert_eq!(p["note"], "n", "a plain input is not a secret");
    // The keys stay, so the keys-only `Debug` of a call still says what was sent.
    assert_eq!(p.len(), 3);
}

#[test]
fn an_action_without_a_secret_input_is_untouched() {
    let mut p = params("x");
    let plain = Key::resource_schema()
        .actions
        .iter()
        .find(|s| s.name == "create")
        .unwrap();
    assert_eq!(plain.scrub_secrets(&mut p), 0);
    assert_eq!(p["token"], "x");
}

#[test]
fn a_call_scrubs_its_own_params() {
    let mut call = ActionCall::<Uuid>::new().params(params("hunter2-hunter2"));
    assert_eq!(call.scrub_secrets(spec("rotate")), 1);
    assert_eq!(call.params["token"], "");
}

#[tokio::test]
async fn the_engine_zeroes_a_call_it_owns_on_success_and_on_error() {
    let repo = Repo::builder()
        .register::<Key>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let key = repo
        .create::<Key>(&[("label".to_string(), "k".to_string())].into())
        .await
        .unwrap();
    let secret = "hunter2-hunter2";
    let (logs, _guard) = capture();

    // A member action that succeeds.
    let call = ActionCall::new().id(key.id).params(params(secret));
    Key::run_as(&repo, Actor::System, "rotate", call)
        .await
        .map_err(|e| e.to_string())
        .unwrap();
    assert!(logs.text().contains("zeroed=1"), "{}", logs.text());

    // A member action that fails the cast (the token is too short).
    let before = logs.text().matches("zeroed=1").count();
    let call = ActionCall::new().id(key.id).params(params("short"));
    assert!(
        Key::run_as(&repo, Actor::System, "rotate", call)
            .await
            .is_err()
    );
    assert_eq!(logs.text().matches("zeroed=1").count(), before + 1);

    // A collection action.
    let before = logs.text().matches("zeroed=1").count();
    let call = ActionCall::new().params(params(secret));
    Key::run_as(&repo, Actor::System, "mint", call)
        .await
        .map_err(|e| e.to_string())
        .unwrap();
    assert_eq!(logs.text().matches("zeroed=1").count(), before + 1);
    assert!(!logs.text().contains(secret), "a secret reached the log");
}
