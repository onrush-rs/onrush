//! `configure_dir` is first-call-wins by design (see its doc comment), so calling it
//! again with the same dir is normal re-entry and must stay silent. But a second call
//! with a DIFFERENT dir throws that dir away without a trace, which is exactly the
//! late/duplicate-registration mistake `configure_env` already warns about — this pins
//! the matching warning for `configure_dir`.
//!
//! Own integration binary: `configure_dir` writes the process-global `TEMPLATES_DIR`
//! `OnceLock` (first call wins), so this can't share a process with the other
//! `configure_dir`-exercising binaries (`configured_engine.rs`, `templates_dir.rs`,
//! `check_missing_dir.rs`).
//!
//! No `tracing-subscriber` dev-dependency needed: `tracing::subscriber::with_default`
//! plus a hand-rolled `Subscriber` that records event messages is enough to observe
//! whether `tracing::warn!` fired, and with what text.

use std::sync::{Arc, Mutex};

use onrush_view::templating::configure_dir;

/// One captured `tracing` event: its level and rendered `message` field.
struct Captured {
    level: tracing::Level,
    message: String,
}

/// A `Subscriber` that records every event's level and message instead of printing
/// anything — just enough to assert `configure_dir`'s warning fired (or didn't).
#[derive(Clone, Default)]
struct RecordingSubscriber {
    events: Arc<Mutex<Vec<Captured>>>,
}

impl tracing::Subscriber for RecordingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct MessageVisitor(String);
        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.events.lock().unwrap().push(Captured {
            level: *event.metadata().level(),
            message: visitor.0,
        });
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[test]
fn warns_on_a_second_different_dir_and_stays_silent_on_a_repeat() {
    let recorder = RecordingSubscriber::default();

    let first = onrush_test::ScratchDir::create("tmpl-cfgwarn-a").unwrap();
    let second = onrush_test::ScratchDir::create("tmpl-cfgwarn-b").unwrap();

    tracing::subscriber::with_default(recorder.clone(), || {
        configure_dir(&first); // first call: wins, nothing to warn about
        configure_dir(&first); // same dir again: harmless re-entry, must stay silent
        configure_dir(&second); // a different dir: silently dropped without this warning
    });

    let events = recorder.events.lock().unwrap();
    let warnings: Vec<&Captured> = events
        .iter()
        .filter(|e| e.level == tracing::Level::WARN)
        .collect();
    assert_eq!(
        warnings.len(),
        1,
        "exactly one warning expected (same-dir re-entry must stay silent), got: {:?}",
        events.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    let msg = &warnings[0].message;
    assert!(
        msg.contains("configure_dir"),
        "must name the function, got: {msg}"
    );
    assert!(
        msg.contains(&second.display().to_string()),
        "must name the dropped (second) dir, got: {msg}"
    );
    assert!(
        msg.contains(&first.display().to_string()),
        "must name the already-configured (first, winning) dir, got: {msg}"
    );

    // The winning dir is still the FIRST one — the warning documents the mistake, it
    // doesn't change first-call-wins behavior.
    assert_eq!(
        onrush_view::templating::templates_dir(),
        Some(first.to_path_buf())
    );
}
