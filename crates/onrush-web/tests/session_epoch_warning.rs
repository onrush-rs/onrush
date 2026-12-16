//! An installed `SessionAuthVerifier` that has no revocation epoch to give (a custom one written
//! before `revocation_epoch`/`verify_epoch` existed) makes every onrush-mcp built-in OAuth token
//! fail later. That must be diagnosable: `session_revocation_epoch` warns once, naming the fix.
//!
//! Its own integration binary because the warning is once per process.

use std::sync::{Arc, Mutex};

use onrush_core::{AnyId, Config};
use onrush_orm::Repo;
use onrush_pubsub::PubSub;
use onrush_web::authz::{SessionAuthVerifier, session_revocation_epoch};
use onrush_web::session::Session;
use onrush_web::{AppState, SharedSessionAuthVerifier};

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Implements only `verify` — the pre-epoch trait.
struct Old;

#[async_trait::async_trait]
impl SessionAuthVerifier for Old {
    async fn verify(&self, _: &Repo, _: AnyId, _: &Session) -> bool {
        true
    }
}

#[tokio::test]
async fn a_verifier_without_an_epoch_warns_once_with_the_fix() {
    let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
    let state = AppState::new(&Config::for_test(), repo, PubSub::new())
        .manage(Arc::new(Old) as SharedSessionAuthVerifier);

    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let session = Session::empty();
    assert_eq!(session_revocation_epoch(&session, &state), None);
    assert_eq!(session_revocation_epoch(&session, &state), None);

    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|e| e.into_inner())).to_string();
    let needle = "returns no revocation_epoch";
    assert_eq!(logs.matches(needle).count(), 1, "{logs}");
    assert!(
        logs.contains("implement SessionAuthVerifier::revocation_epoch and verify_epoch"),
        "{logs}"
    );
}
