//! Tracing setup, tuned per [`Environment`].
//!
//! Call [`init`] once at startup. It's idempotent-friendly: a second call is a
//! no-op rather than a panic, which keeps tests that each boot an app from
//! fighting over the global subscriber.
//!
//! Beyond formatting logs to stderr, [`init`] installs an in-memory **ring
//! buffer** ([`recent_logs`]) that keeps the last few hundred events. It's what
//! powers the introspection surfaces and the `onrush-introspect` MCP `get_logs`
//! tool — an agent (or a human) can pull the most recent log lines without
//! scraping stdout.

use crate::Environment;
use std::collections::VecDeque;
use std::sync::{Mutex, Once, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static INIT: Once = Once::new();

/// How many recent events the in-memory buffer retains.
const LOG_BUFFER_CAP: usize = 500;

/// One captured log event, kept in the in-memory ring buffer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogRecord {
    /// Milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
    /// Level name (`ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`).
    pub level: String,
    /// The event's target (usually the emitting module path).
    pub target: String,
    /// The event's `message` field, if any.
    pub message: String,
    /// Any remaining structured fields, rendered as `key=value` pairs.
    pub fields: String,
}

fn buffer() -> &'static Mutex<VecDeque<LogRecord>> {
    static BUF: OnceLock<Mutex<VecDeque<LogRecord>>> = OnceLock::new();
    BUF.get_or_init(|| Mutex::new(VecDeque::with_capacity(LOG_BUFFER_CAP)))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The most recent log events, oldest first, capped at `limit`.
///
/// `min_level` filters by severity when set (e.g. `Some("WARN")` returns only
/// `WARN` and `ERROR`). The buffer is bounded, so this never returns more than
/// a few hundred records regardless of `limit`.
pub fn recent_logs(limit: usize, min_level: Option<&str>) -> Vec<LogRecord> {
    let guard = match buffer().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(), // a poisoned lock still has valid data to read
    };
    let threshold = min_level.map(level_rank);
    let mut newest_first: Vec<LogRecord> = guard
        .iter()
        .rev()
        .filter(|r| threshold.is_none_or(|t| level_rank(&r.level) <= t))
        .take(limit)
        .cloned()
        .collect();
    newest_first.reverse(); // back to oldest-first
    newest_first
}

/// Lower rank == more severe, so a `min_level` threshold keeps `rank <= threshold`.
fn level_rank(level: &str) -> u8 {
    match level.to_ascii_uppercase().as_str() {
        "ERROR" => 0,
        "WARN" => 1,
        "INFO" => 2,
        "DEBUG" => 3,
        _ => 4, // TRACE / unknown
    }
}

/// Whether `RUSH_LOG_FORMAT`'s value opts into structured JSON logs — split from
/// [`init`] (which reads the real environment) so the parsing rule is unit-testable
/// without mutating a process-global env var, which would race under parallel tests.
fn parses_as_json_format(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case("json"))
}

/// Install a global tracing subscriber appropriate for `env`.
///
/// - Development uses a compact, human-friendly format at `debug` level.
/// - Test stays quiet (`warn`, for every crate, the ORM included) unless `RUST_LOG` says otherwise.
/// - Production emits a terse, parseable line format at `info`.
///
/// Honors `RUST_LOG` when set, overriding the per-environment default. Also
/// installs the in-memory [`recent_logs`] buffer.
///
/// Set `RUSH_LOG_FORMAT=json` for structured (one-JSON-object-per-line) logs
/// instead of the human-friendly text format — the shape a log aggregator
/// (Loki, CloudWatch, Datadog, …) wants, versus what a `cargo run` terminal
/// wants. Text stays the default either way: JSON is opt-in, not
/// environment-inferred, since a developer running `cargo run` in production
/// mode locally (to reproduce a bug) still wants a readable terminal.
/// The filter that applies when `RUST_LOG` is not set. The `onrush` target is a prefix, so it
/// covers every `onrush_*` crate and the `onrush::*` event targets. Other crates log at `info`,
/// except in tests: there every crate is quiet (`warn`), so the boot of an app prints no
/// "building database schema" lines of the ORM, and warnings and errors still show.
fn default_directives(env: Environment) -> String {
    match env {
        Environment::Development => "onrush=debug,info".to_string(),
        Environment::Test => "warn".to_string(),
        Environment::Production => "onrush=info,info".to_string(),
    }
}

pub fn init(env: Environment) {
    INIT.call_once(|| {
        use tracing_subscriber::prelude::*;
        use tracing_subscriber::{EnvFilter, Registry, fmt};

        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(default_directives(env)));

        let json_logs = parses_as_json_format(std::env::var("RUSH_LOG_FORMAT").ok().as_deref());

        // Layer the ring-buffer capture under the shared `EnvFilter`, so the buffer
        // holds exactly what the logs show, regardless of which format layer joins it
        // below.
        let base = Registry::default().with(filter).with(BufferLayer);

        // The plain-text and JSON format layers are different concrete types
        // (`.json()` changes `fmt::Layer`'s formatter parameter), so each branch
        // builds and finishes its own subscriber rather than trying to unify them
        // into one boxed layer.
        if json_logs {
            // Logs go to **stderr** (as the module docs promise): stdout belongs to
            // the app's own output — in particular the machine-readable CLI dumps
            // (`cargo run -- routes --json`) must stay pipeable, with no log lines
            // mixed in.
            let fmt_layer = fmt::layer()
                .with_target(env.is_dev())
                .with_writer(std::io::stderr)
                .json();
            let base = base.with(fmt_layer);

            // With the `otel` feature *and* an OTLP endpoint configured, add a
            // span-export layer so `tracing` spans flow to an OpenTelemetry collector.
            #[cfg(feature = "otel")]
            {
                if let Some(tracer) = otel::build_tracer() {
                    let _ = base
                        .with(tracing_opentelemetry::layer().with_tracer(tracer))
                        .try_init();
                    return;
                }
            }

            // Ignore the error if a subscriber is already set (e.g. in a test harness).
            let _ = base.try_init();
        } else {
            let fmt_layer = fmt::layer()
                .with_target(env.is_dev())
                .with_writer(std::io::stderr);
            let base = base.with(fmt_layer);

            #[cfg(feature = "otel")]
            {
                if let Some(tracer) = otel::build_tracer() {
                    let _ = base
                        .with(tracing_opentelemetry::layer().with_tracer(tracer))
                        .try_init();
                    return;
                }
            }

            let _ = base.try_init();
        }
    });
}

/// Flush and shut down the OpenTelemetry exporter (if the `otel` feature is on and an
/// exporter was started). Call once on graceful shutdown so buffered spans aren't lost;
/// a no-op otherwise.
pub fn shutdown_otel() {
    #[cfg(feature = "otel")]
    otel::shutdown();
}

/// OpenTelemetry (OTLP) span export, behind the `otel` feature. Inert unless
/// `OTEL_EXPORTER_OTLP_ENDPOINT` is set; honors `OTEL_SERVICE_NAME` (default `"rush"`).
#[cfg(feature = "otel")]
mod otel {
    use opentelemetry::trace::TracerProvider as _;
    use std::sync::{Mutex, OnceLock};

    /// Kept so we can flush on shutdown.
    static PROVIDER: OnceLock<Mutex<Option<opentelemetry_sdk::trace::SdkTracerProvider>>> =
        OnceLock::new();

    /// Build a tracer wired to an OTLP exporter, or `None` if no endpoint is configured.
    pub(super) fn build_tracer() -> Option<opentelemetry_sdk::trace::Tracer> {
        // Opt-in even when compiled in: no endpoint configured → no exporter.
        if std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_err() {
            return None;
        }

        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .build()
            .map_err(|e| eprintln!("rush: OTLP exporter setup failed: {e}"))
            .ok()?;

        let service = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "rush".into());
        let resource = opentelemetry_sdk::Resource::builder()
            .with_service_name(service)
            .build();

        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(resource)
            .build();

        let tracer = provider.tracer("rush");
        opentelemetry::global::set_tracer_provider(provider.clone());
        opentelemetry::global::set_text_map_propagator(text_map_propagator());
        let _ = PROVIDER.set(Mutex::new(Some(provider)));
        Some(tracer)
    }

    /// The composite propagator [`build_tracer`] registers process-wide: W3C Trace Context
    /// (`traceparent`/`tracestate`) *and* W3C Baggage (`baggage`) — the spec reserves all three
    /// as unprefixed `_meta` keys
    /// (<https://modelcontextprotocol.io/specification/2026-07-28/basic/index#_meta>), and this
    /// is the one process-wide propagator both onrush-web's HTTP middleware (`observe.rs`) and
    /// onrush-mcp's `otel::request_span` read through
    /// `opentelemetry::global::get_text_map_propagator` — registering only
    /// `TraceContextPropagator` here would silently drop inbound `baggage` on both paths at
    /// once, since neither registers (or should register) a second propagator of its own.
    ///
    /// Factored out of [`build_tracer`] (rather than inlined at its one call site) so the
    /// `composite_propagator_carries_both_trace_context_and_baggage` test below can call the
    /// *actual* registration this crate ships, not a hand-copied lookalike that would keep
    /// passing after someone dropped the baggage half from `build_tracer` alone.
    pub(super) fn text_map_propagator() -> opentelemetry::propagation::TextMapCompositePropagator {
        opentelemetry::propagation::TextMapCompositePropagator::new(vec![
            Box::new(opentelemetry_sdk::propagation::TraceContextPropagator::new()),
            Box::new(opentelemetry_sdk::propagation::BaggagePropagator::new()),
        ])
    }

    /// Flush and drop the provider so pending spans are exported before exit.
    pub(super) fn shutdown() {
        if let Some(slot) = PROVIDER.get()
            && let Some(provider) = slot.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            let _ = provider.shutdown();
        }
    }
}

/// A `tracing` layer that appends each event to the in-memory ring buffer.
struct BufferLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for BufferLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);

        let meta = event.metadata();
        let record = LogRecord {
            timestamp_ms: now_ms(),
            level: meta.level().to_string(),
            target: meta.target().to_string(),
            message: visitor.message,
            fields: visitor.fields.join(" "),
        };

        // Recover from a poisoned lock (like `recent_logs`) so a panic elsewhere can't
        // permanently stop log capture.
        let mut buf = buffer().lock().unwrap_or_else(|p| p.into_inner());
        if buf.len() >= LOG_BUFFER_CAP {
            buf.pop_front();
        }
        buf.push_back(record);
    }
}

/// Pulls the `message` field out of an event and renders the rest as `k=v`.
#[derive(Default)]
struct FieldVisitor {
    message: String,
    fields: Vec<String>,
}

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push(format!("{}={:?}", field.name(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{}={:?}", field.name(), value));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_default_filter_covers_the_onrush_crates() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;

        struct Count(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Count {
            fn on_event(
                &self,
                _: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let seen = Arc::new(AtomicUsize::new(0));
        let filter = tracing_subscriber::EnvFilter::new(super::default_directives(
            crate::Environment::Development,
        ));
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(Count(seen.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "onrush_web::router", "shown in development");
            tracing::debug!(target: "onrush::admin::audit", "shown in development");
            tracing::debug!(target: "toasty::driver", "hidden: other crates log at info");
        });
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    use super::*;

    /// R10-s1: a test boot prints no `info` lines of any crate (the ORM logs "building
    /// database schema" at `info`), but a warning or an error of any crate still shows.
    #[test]
    fn the_test_filter_is_quiet_for_every_crate_but_keeps_warnings() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;

        struct Count(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Count {
            fn on_event(
                &self,
                _: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let seen = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                super::default_directives(crate::Environment::Test),
            ))
            .with(Count(seen.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "toasty::db::builder", "building database schema");
            tracing::info!(target: "onrush_web::router", "hidden in tests");
            tracing::warn!(target: "toasty::driver", "shown");
            tracing::error!(target: "onrush_web::router", "shown");
        });
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn json_log_format_opts_in_case_insensitively() {
        assert!(!parses_as_json_format(None));
        assert!(!parses_as_json_format(Some("")));
        assert!(!parses_as_json_format(Some("text")));
        assert!(!parses_as_json_format(Some("pretty")));
        assert!(parses_as_json_format(Some("json")));
        assert!(parses_as_json_format(Some("JSON")));
        assert!(parses_as_json_format(Some("Json")));
    }

    #[test]
    fn ring_buffer_retains_recent_and_filters_by_level() {
        // Push directly (init() installs a global subscriber we don't want in a unit test).
        for i in 0..(LOG_BUFFER_CAP + 10) {
            let mut buf = buffer().lock().unwrap();
            if buf.len() >= LOG_BUFFER_CAP {
                buf.pop_front();
            }
            let level = if i % 2 == 0 { "INFO" } else { "ERROR" };
            buf.push_back(LogRecord {
                timestamp_ms: i as u64,
                level: level.into(),
                target: "test".into(),
                message: format!("event {i}"),
                fields: String::new(),
            });
        }

        // Capped at LOG_BUFFER_CAP.
        let all = recent_logs(usize::MAX, None);
        assert_eq!(all.len(), LOG_BUFFER_CAP);
        // Oldest first, newest last.
        assert!(all.first().unwrap().timestamp_ms < all.last().unwrap().timestamp_ms);

        // Level filter: WARN threshold keeps only ERROR/WARN (here, ERROR).
        let errs = recent_logs(usize::MAX, Some("WARN"));
        assert!(errs.iter().all(|r| r.level == "ERROR"));
        assert!(!errs.is_empty());

        // limit truncates to the newest N.
        let last3 = recent_logs(3, None);
        assert_eq!(last3.len(), 3);
        assert_eq!(last3.last().unwrap().message, all.last().unwrap().message);
    }

    /// Calls the *real* [`otel::text_map_propagator`] — the exact composite [`otel::build_tracer`]
    /// registers process-wide — rather than a hand-copied lookalike, so this genuinely fails if
    /// someone drops the `BaggagePropagator` half from that function: `TraceContextPropagator`
    /// alone extracts `traceparent` but silently drops `baggage`. Exercised locally (never
    /// touching `opentelemetry::global`'s process-wide slot, which `init`/`build_tracer`
    /// themselves can only safely be called once per process) so this test has no race with any
    /// other test in the suite.
    #[cfg(feature = "otel")]
    #[test]
    fn composite_propagator_carries_both_trace_context_and_baggage() {
        use opentelemetry::baggage::BaggageExt;
        use opentelemetry::propagation::{Extractor, TextMapPropagator};
        use opentelemetry::trace::TraceContextExt;
        use std::collections::HashMap;

        struct MapExtractor(HashMap<&'static str, &'static str>);
        impl Extractor for MapExtractor {
            fn get(&self, key: &str) -> Option<&str> {
                self.0.get(key).copied()
            }
            fn keys(&self) -> Vec<&str> {
                self.0.keys().copied().collect()
            }
        }

        let propagator = super::otel::text_map_propagator();

        let carrier = MapExtractor(HashMap::from([
            (
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            ),
            ("baggage", "user_id=alice"),
        ]));
        let ctx = propagator.extract(&carrier);

        // The trace-context half worked (same trace id as the W3C example carried in).
        assert_eq!(
            ctx.span().span_context().trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        // The baggage half worked too — the entry the `TraceContextPropagator`-only
        // registration this replaces would have silently dropped.
        assert_eq!(
            ctx.baggage().get("user_id").map(ToString::to_string),
            Some("alice".to_string())
        );
    }
}
