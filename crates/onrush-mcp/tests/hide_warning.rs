//! R8-4 on the MCP edge: `hide(index, show)` is layout only, so `Mcp::resource` warns about each
//! column that no read page shows and that the tools still serve. A column that one read page
//! still shows, and a column with a `read_if` rule, do not warn.

use onrush_mcp::Mcp;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Resource, toasty};
use std::sync::{Arc, Mutex};
use tracing_subscriber::util::SubscriberInitExt;

fn managers(actor: &Actor) -> bool {
    actor.has_role("manager")
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "mcp_hw_products"]
struct Product {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(hide(index, show, form))]
    cost_cents: i64,
    #[rush(hide(index, show), read_if = managers)]
    supplier_note: Option<String>,
    #[rush(hide(index))]
    long_body: Option<String>,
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
fn an_mcp_mount_warns_about_a_column_that_no_page_shows() {
    let logs = LogBuf::default();
    let _guard = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish()
        .set_default();
    let _mcp = Mcp::new("hide-warning").resource::<Product>();
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("cost_cents") && text.contains("MCP") && text.contains("layout only"),
        "{text}"
    );
    for quiet in ["supplier_note", "long_body"] {
        assert!(!text.contains(quiet), "`{quiet}` must not warn: {text}");
    }
}
