//! K7: the text a session, a revocation topic and a bearer/session verifier carry for a
//! user id. **i64 bytes are frozen** (the golden tests pin what v0.17 wrote), and a uuid
//! user is carried only in its canonical lowercase hyphenated form: every other spelling
//! is Anonymous, so one user never gets two identities or two topic names.

use onrush_core::Actor;
use onrush_web::AppState;
use onrush_web::Session;
use onrush_web::authz::{actor_from_session_unchecked, credential_revoked_topic, session_revoked};
use onrush_web::session::USER_ID_KEY;
use uuid::Uuid;

const UUID: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";

fn session_with(value: &str) -> Session {
    let s = Session::empty();
    s.put(USER_ID_KEY, value);
    s
}

async fn state() -> AppState {
    let config = onrush_core::Config::for_test();
    let repo = onrush_orm::Repo::builder()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    AppState::new(&config, repo, onrush_pubsub::PubSub::new())
}

// --- i64 bytes are frozen ------------------------------------------------------------------

#[test]
fn golden_i64_revocation_topic() {
    assert_eq!(credential_revoked_topic(42), "rush:credential_revoked:42");
    assert_eq!(credential_revoked_topic(-1), "rush:credential_revoked:-1");
}

#[test]
fn golden_cookie_written_by_v0_17_resolves_to_the_same_actor() {
    // v0.17's `log_in(42)` did `session.put("_rush_user_id", "42")` and signed the session.
    assert_eq!(USER_ID_KEY, "_rush_user_id");
    let secret = onrush_core::Config::for_test().secret_key_base;
    let cookie = session_with("42").sign(&secret);
    let read_back = Session::verify(&cookie, &secret);
    assert_eq!(read_back.get("_rush_user_id").as_deref(), Some("42"));
    assert_eq!(actor_from_session_unchecked(&read_back), Actor::user(42));
}

// --- K8: the typed accessors ---------------------------------------------------------------

#[test]
fn current_user_id_as_reads_the_kind_asked_for_and_nothing_else() {
    let id: Uuid = UUID.parse().unwrap();
    let int = session_with("42");
    assert_eq!(int.current_user_id_as::<i64>(), Some(42));
    assert_eq!(
        int.current_user_id_as::<Uuid>(),
        None,
        "an integer is no uuid user"
    );
    assert!(int.is_logged_in());

    let uuid = session_with(UUID);
    assert_eq!(uuid.current_user_id_as::<Uuid>(), Some(id));
    assert_eq!(
        uuid.current_user_id_as::<i64>(),
        None,
        "a uuid is no i64 user"
    );
    assert!(uuid.is_logged_in());

    // Anonymous, or text that is no canonical id, is nobody of any kind.
    for anon in [
        Session::empty(),
        session_with(&UUID.to_uppercase()),
        session_with("x"),
    ] {
        assert_eq!(anon.current_user_id_as::<i64>(), None);
        assert_eq!(anon.current_user_id_as::<Uuid>(), None);
        assert!(!anon.is_logged_in());
    }
}

// --- uuid sessions ---------------------------------------------------------------------------

#[test]
fn a_canonical_uuid_session_is_a_uuid_user() {
    let id: Uuid = UUID.parse().unwrap();
    assert_eq!(
        actor_from_session_unchecked(&session_with(UUID)),
        Actor::user(id)
    );
}

#[test]
fn every_other_uuid_spelling_and_garbage_is_anonymous() {
    let simple = UUID.replace('-', "");
    let braced = format!("{{{UUID}}}");
    let urn = format!("urn:uuid:{UUID}");
    let upper = UUID.to_uppercase();
    for bad in [
        simple.as_str(),
        braced.as_str(),
        urn.as_str(),
        upper.as_str(),
        "",
        "not-a-user",
        "42abc",
        " 42",
        "1.5",
    ] {
        assert_eq!(
            actor_from_session_unchecked(&session_with(bad)),
            Actor::Anonymous,
            "{bad:?} must not name a user"
        );
    }
}

#[tokio::test]
async fn a_valid_uuid_session_is_not_revoked_without_a_verifier() {
    let state = state().await;
    assert!(!session_revoked(&session_with(UUID), &state).await);
    assert!(!session_revoked(&session_with("42"), &state).await);
}
