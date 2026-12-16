//! R8-4: `hide` is layout only, so a JSON mount warns about each column that no read page shows
//! (`hide(index, show)`) and that the API still serves. `private`, `read_if`, a column that one
//! read page still shows, and `hide(form)` alone do not warn.

use onrush_json::JsonApi;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Resource, toasty};
use std::sync::{Arc, Mutex};

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[derive(Clone, toasty::Model, Resource)]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    // Layout only: the API still serves it.
    #[rush(hide(index, show, form))]
    cost_cents: i64,
    // A read rule guards it.
    #[rush(hide(index, show), read_if = managers)]
    supplier_note: Option<String>,
    // Never serialized.
    #[rush(private)]
    margin: Option<i64>,
    // A form-only hide leaks nothing the page showed.
    #[rush(hide(form))]
    internal_code: Option<String>,
    // A long text off the table: the show page prints it, so it is layout.
    #[rush(hide(index))]
    long_body: Option<String>,
    // The same for the show page.
    #[rush(hide(show, form))]
    sort_key: Option<String>,
}

#[test]
fn the_schema_lists_the_columns_that_hide_does_not_protect() {
    assert_eq!(
        Product::resource_schema().hidden_but_served(),
        ["cost_cents"]
    );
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
fn a_json_mount_warns_about_a_layout_only_column() {
    use tracing_subscriber::util::SubscriberInitExt;
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish()
        .set_default();
    let _api = JsonApi::new().resource::<Product>("/api/products");
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("cost_cents") && text.contains("layout only") && text.contains("read_if"),
        "{text}"
    );
    for quiet in [
        "supplier_note",
        "margin",
        "internal_code",
        "long_body",
        "sort_key",
    ] {
        assert!(!text.contains(quiet), "`{quiet}` must not warn: {text}");
    }
}
