//! A typed action with an HTML edge that the `routes!` line does not list has no route (`405`).
//! The mount warns at boot and names the line to add. Own binary: the log capture is
//! process-wide for the test thread.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use std::sync::{Arc, Mutex};

#[derive(Clone, toasty::Model, Resource)]
#[table = "uaw_posts"]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
}

#[onrush::actions]
impl Post {
    /// Publish a draft.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    /// Start a draft.
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::TITLE, "Draft"))
    }

    /// Run by code and JSON only.
    #[action(edges(json))]
    fn archive(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::TITLE, "Archived"))
    }

    /// Feature several posts at once.
    #[action(many)]
    fn feature(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    /// Listed in `routes!`.
    #[action]
    fn unpublish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, false))
    }
}

onrush::routes! {
    resources "/posts" => derived Post { actions unpublish; };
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

#[test]
fn a_derived_mount_warns_about_an_html_action_that_it_does_not_list() {
    use tracing_subscriber::util::SubscriberInitExt;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish()
        .set_default();
    let _router = routes();
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("add `actions publish;`"), "{text}");
    assert!(text.contains("add `actions collection draft;`"), "{text}");
    assert!(text.contains("add `actions many feature;`"), "{text}");
    assert!(text.contains("405"), "{text}");
    // Narrowed away from HTML, and listed: no warning.
    assert!(!text.contains("`archive`"), "{text}");
    assert!(!text.contains("`unpublish`"), "{text}");
}
