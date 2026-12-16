//! An owner column (or an audited resource) prints a user. When the repo does not know the user
//! model, it prints the raw id, so the boot warns and names the fix. The warning comes from
//! `startup()` (the subscriber exists only after `Onrush::new`), once per process. Own binary:
//! the once-per-process flag and the log capture are process-wide.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use std::sync::{Arc, Mutex};

#[derive(Clone, toasty::Model, Resource)]
#[table = "amw_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[rush(actor)]
    owner_id: Uuid,
}

#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

async fn boot() {
    let repo = Repo::builder()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    Onrush::new(Config::for_test(), repo)
        .startup()
        .await
        .unwrap();
}

#[test]
fn the_boot_warns_once_about_an_owner_column_without_a_user_model() {
    use tracing_subscriber::util::SubscriberInitExt;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish()
        .set_default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Two boots in one process (as in a test binary): one line.
    rt.block_on(boot());
    rt.block_on(boot());
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        text.matches("does not know the user model").count(),
        1,
        "{text}"
    );
    assert!(
        text.contains("Note") && text.contains("actor_model::<User>()"),
        "{text}"
    );
}
