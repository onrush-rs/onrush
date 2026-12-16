//! Inbound [OpenTelemetry](https://opentelemetry.io/) trace-context propagation for one MCP
//! request, behind the opt-in `otel` feature.
//!
//! The spec reserves three unprefixed `_meta` keys — `traceparent`, `tracestate`, `baggage` —
//! as "an exception to the prefix requirement," specifically so MCP can carry
//! [W3C Trace Context](https://www.w3.org/TR/trace-context/) end to end. See
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/index#_meta>.
//!
//! **This rides the exact same propagation path onrush-web's `observe` middleware already
//! uses (`crates/onrush-web/src/observe.rs`), not a second one.** Both call
//! [`opentelemetry::global::get_text_map_propagator`] — the one process-wide propagator
//! `onrush_core::logging::init` registers when the `otel` feature is on — and both feed it an
//! [`Extractor`](opentelemetry::propagation::Extractor) reading from wherever *their* transport
//! carries the context: HTTP headers there, `params._meta` here (MCP has no headers an
//! arbitrary JSON-RPC transport can rely on — Streamable HTTP's own request-metadata headers
//! mirror the body for routing, not trace context). Registering a second, MCP-specific
//! propagator instance would silently diverge the moment onrush-web's ever changes (e.g. to
//! add W3C Baggage) — reusing the global one means MCP inherits that automatically.
//!
//! `request_span` builds one [`tracing::Span`] per dispatched request either way (feature on or
//! off): the span itself is unconditional (it's how `tracing::instrument`-style correlation
//! works for any onrush server), only the *otel-parenting* step is behind the feature.

use serde_json::Value;

/// Build this request's tracing span, parented to any inbound W3C trace context found in
/// `params._meta` when the `otel` feature is enabled. Always returns a real span — with the
/// feature off, it's exactly the plain `tracing::info_span!` any `tracing` subscriber can print/
/// filter on, with no otel dependency involved at all.
///
/// Called once per dispatched request, after `_meta` is known to at least parse as an object
/// (i.e. after [`RequestMeta::parse`](crate::protocol::RequestMeta::parse) has already
/// succeeded) — so this never re-validates `_meta`, it only best-effort reads three additional,
/// optional keys out of it.
#[cfg_attr(not(feature = "otel"), allow(unused_variables))]
pub(crate) fn request_span(method: &str, params: &Value) -> tracing::Span {
    let span = tracing::info_span!("mcp_request", method = %method);
    #[cfg(feature = "otel")]
    {
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        if let Some(meta) = params.get("_meta").and_then(Value::as_object) {
            let parent = opentelemetry::global::get_text_map_propagator(|propagator| {
                propagator.extract(&MetaExtractor(meta))
            });
            // `set_parent` is `#[must_use]` in tracing-opentelemetry 0.33; propagation is
            // best-effort (an absent/invalid inbound context is a normal, unparented span, not
            // an error), so the result is intentionally discarded — same as `observe.rs`.
            let _ = span.set_parent(parent);
        }
    }
    span
}

/// Reads the W3C Trace Context / Baggage keys (`traceparent`, `tracestate`, `baggage`) directly
/// off a request's `_meta` object, so the global propagator can rebuild the parent span context
/// — the `_meta`-based sibling of `observe.rs`'s `HeaderExtractor`. Every other `_meta` key
/// (`io.modelcontextprotocol/*`, `progressToken`, …) is simply invisible to a `TraceContext`/
/// `Baggage` propagator, which only ever looks up these three names.
#[cfg(feature = "otel")]
struct MetaExtractor<'a>(&'a serde_json::Map<String, Value>);

#[cfg(feature = "otel")]
impl opentelemetry::propagation::Extractor for MetaExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

#[cfg(all(test, feature = "otel"))]
mod otel_tests {
    use super::*;
    use opentelemetry::trace::TraceContextExt;
    use serde_json::json;
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    /// Every test here needs a real `tracing_opentelemetry` layer registered as the active
    /// subscriber, backed by a no-exporter `SdkTracerProvider` (spans are built and immediately
    /// dropped — nothing is ever exported over the network) — **not** just any subscriber.
    /// `Span::set_parent`/`.context()` are documented as a silent no-op
    /// (`SetParentError::LayerNotFound`) without this exact layer downcast-findable in the
    /// subscriber stack, which is exactly what would let a test asserting only
    /// `!span.is_disabled()` keep passing even after deleting `request_span`'s entire
    /// propagation block — see the two trace-id assertions below for the check that actually
    /// closes that gap.
    fn with_an_otel_subscriber<R>(f: impl FnOnce() -> R) -> R {
        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
        let tracer = opentelemetry::trace::TracerProvider::tracer(&provider, "onrush-mcp-test");
        let _guard = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(tracer))
            .set_default();
        f()
    }

    /// The W3C spec's own canonical example `traceparent`
    /// (<https://www.w3.org/TR/trace-context/#examples-of-http-traceparent-headers>): trace id
    /// `0af7651916cd43dd8448eb211c80319c`, parent (span) id `b7ad6b7169203331`, sampled.
    const EXAMPLE_TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    const EXAMPLE_TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";

    /// The real mutation-proof assertion: a `tools/call` whose `_meta.traceparent` names the
    /// W3C example trace ends up in a span whose OpenTelemetry trace id **is that same id** —
    /// not just "some span got built." Deleting the `#[cfg(feature = "otel")]` extraction block
    /// in `request_span` fails this immediately (the span reverts to a fresh, unparented trace
    /// id of its own).
    #[test]
    fn request_span_actually_joins_the_inbound_trace() {
        with_an_otel_subscriber(|| {
            let params = json!({ "_meta": { "traceparent": EXAMPLE_TRACEPARENT } });
            let span = request_span("tools/call", &params);
            let trace_id = span.context().span().span_context().trace_id().to_string();
            assert_eq!(trace_id, EXAMPLE_TRACE_ID);
        });
    }

    /// No `traceparent` at all (the common case — most callers aren't in a distributed trace):
    /// the span still gets a (freshly minted, not the example) trace id — no otel error, and
    /// critically *not* the example trace id, proving the previous test isn't accidentally
    /// passing regardless of input.
    #[test]
    fn request_span_mints_its_own_trace_when_meta_carries_no_trace_context() {
        with_an_otel_subscriber(|| {
            let params = json!({ "_meta": {} });
            let span = request_span("tools/list", &params);
            let trace_id = span.context().span().span_context().trace_id().to_string();
            assert_ne!(trace_id, EXAMPLE_TRACE_ID);
        });
    }

    /// A malformed `traceparent` (not W3C-shaped at all) is exactly the "invalid inbound
    /// context" case the propagator is documented to ignore — best-effort, never a panic, and
    /// the span mints its own trace id rather than adopting anything from the garbage input.
    #[test]
    fn request_span_tolerates_a_malformed_traceparent() {
        with_an_otel_subscriber(|| {
            let params = json!({ "_meta": { "traceparent": "not-a-real-traceparent" } });
            let span = request_span("resources/read", &params);
            let trace_id = span.context().span().span_context().trace_id().to_string();
            assert_ne!(trace_id, EXAMPLE_TRACE_ID);
        });
    }
}

/// Every test below needs an active `tracing` subscriber — with none installed process-wide (the
/// default under `cargo test`), *every* span reports [`tracing::Span::is_disabled`] regardless of
/// what `request_span` does. `tracing_subscriber::fmt().set_default()` installs one for the scope
/// of the returned guard.
#[cfg(all(test, not(feature = "otel")))]
fn with_a_subscriber<R>(f: impl FnOnce() -> R) -> R {
    use tracing_subscriber::util::SubscriberInitExt;
    let _guard = tracing_subscriber::fmt().with_test_writer().set_default();
    f()
}

#[cfg(all(test, not(feature = "otel")))]
mod plain_tests {
    use super::*;
    use serde_json::json;

    /// Without the `otel` feature, `request_span` still returns a real, usable span — the
    /// feature only gates the otel-parenting step, never whether a span exists at all.
    #[test]
    fn request_span_works_without_the_otel_feature() {
        with_a_subscriber(|| {
            let params = json!({ "_meta": { "traceparent": "00-x-y-01" } });
            let span = request_span("prompts/get", &params);
            assert!(!span.is_disabled());
        });
    }
}
