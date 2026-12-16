//! A tiny in-process metrics registry, rendered in the Prometheus text format.
//!
//! rush deliberately avoids a heavyweight metrics dependency: the request
//! [`observe`](crate::observe) middleware records into a global registry of a
//! request counter and a per-route latency histogram, and [`render_prometheus`] turns
//! it into the standard exposition format served at `/metrics`. [`snapshot`] gives
//! the same numbers as structured data for the `onrush-introspect` MCP server.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Cumulative latency-histogram bucket bounds, in seconds (Prometheus convention).
const BUCKETS_S: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// The route label for a request that didn't match any registered route — a 404 off
/// the fallback handler, or a scanner probing nonexistent paths. A single fixed
/// bucket, never the raw URL, mirroring [`middleware::pipeline_coverage_guard`]'s
/// identical `"(fallback)"` convention for the same reason: an axum `MatchedPath` is
/// only present for a route the app actually registered (a finite, boot-time-fixed
/// set), so this is the one case that needs an explicit fallback rather than growing
/// the registry per distinct raw path.
///
/// [`middleware::pipeline_coverage_guard`]: crate::middleware::pipeline_coverage_guard
const UNMATCHED_ROUTE: &str = "(unmatched)";

/// One route's cumulative latency histogram.
#[derive(Default, Clone)]
struct RouteHistogram {
    /// Cumulative counts: `buckets[i]` = observations with latency <= `BUCKETS_S[i]`.
    buckets: [u64; 11],
    sum_s: f64,
    count: u64,
}

impl RouteHistogram {
    fn record(&mut self, secs: f64) {
        self.count += 1;
        self.sum_s += secs;
        for (i, bound) in BUCKETS_S.iter().enumerate() {
            if secs <= *bound {
                self.buckets[i] += 1;
            }
        }
    }

    fn avg_ms(&self) -> f64 {
        if self.count > 0 {
            (self.sum_s / self.count as f64) * 1000.0
        } else {
            0.0
        }
    }
}

struct Metrics {
    start: Instant,
    /// `(method, status) -> count`.
    requests: BTreeMap<(String, u16), u64>,
    /// Latency histograms keyed by route — axum's `MatchedPath` pattern (e.g.
    /// `/posts/{id}`), never the raw URL. That keeps this map's size bounded by the
    /// app's own (finite) route table regardless of how many distinct URLs a client
    /// probes; see [`UNMATCHED_ROUTE`] for the one case with no matched route.
    routes: BTreeMap<String, RouteHistogram>,
}

impl Metrics {
    fn new() -> Self {
        Metrics {
            start: Instant::now(),
            requests: BTreeMap::new(),
            routes: BTreeMap::new(),
        }
    }
}

fn registry() -> &'static Mutex<Metrics> {
    static REG: OnceLock<Mutex<Metrics>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Metrics::new()))
}

fn lock() -> std::sync::MutexGuard<'static, Metrics> {
    registry().lock().unwrap_or_else(|p| p.into_inner())
}

/// The HTTP methods a well-behaved client actually sends — everything else (HTTP
/// permits arbitrary extension tokens, and axum's router will happily 404/405 one)
/// collapses into one shared `"OTHER"` label instead of minting its own permanent
/// registry entry: unbounded label cardinality (a robustness-review finding) from an
/// attacker sending random method tokens (`AAAA /`, `AAAB /`, …) — each one, left
/// unbounded, grows `requests` by one entry forever, since nothing ever prunes it.
const KNOWN_METHODS: [&str; 9] = [
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "CONNECT", "TRACE",
];

/// Fold an arbitrary method token down to a bounded label: a known method passes
/// through unchanged, anything else becomes `"OTHER"`.
fn normalize_method(method: &str) -> &str {
    if KNOWN_METHODS.contains(&method) {
        method
    } else {
        "OTHER"
    }
}

/// Record one completed request: bumps the `(method, status)` counter and `route`'s
/// latency histogram. `route` is the matched route pattern (e.g. `Some("/posts/{id}")`
/// from axum's `MatchedPath`); pass `None` when nothing matched (the fallback
/// handler answered) — it's recorded under the shared `UNMATCHED_ROUTE` bucket.
pub fn record_request(method: &str, route: Option<&str>, status: u16, latency: Duration) {
    let method = normalize_method(method);
    let route = route.unwrap_or(UNMATCHED_ROUTE);
    let secs = latency.as_secs_f64();
    let mut m = lock();
    *m.requests.entry((method.to_string(), status)).or_insert(0) += 1;
    m.routes.entry(route.to_string()).or_default().record(secs);
}

/// Seconds since the registry (process) started.
pub fn uptime_seconds() -> u64 {
    lock().start.elapsed().as_secs()
}

/// Render the current metrics in the Prometheus text exposition format.
pub fn render_prometheus() -> String {
    // Copy the (small) state under the lock, then format after releasing it — so a
    // `/metrics` scrape doesn't hold the mutex against `record_request` on the hot path.
    let (uptime, requests, routes) = {
        let m = lock();
        (
            m.start.elapsed().as_secs(),
            m.requests.clone(),
            m.routes.clone(),
        )
    };

    let mut out = String::new();

    out.push_str("# HELP rush_uptime_seconds Process uptime in seconds.\n");
    out.push_str("# TYPE rush_uptime_seconds gauge\n");
    out.push_str(&format!("rush_uptime_seconds {uptime}\n"));

    out.push_str("# HELP http_requests_total Total HTTP requests handled.\n");
    out.push_str("# TYPE http_requests_total counter\n");
    for ((method, status), n) in &requests {
        out.push_str(&format!(
            "http_requests_total{{method=\"{method}\",status=\"{status}\"}} {n}\n"
        ));
    }

    // One histogram series per route (bounded — see `Metrics::routes`'s doc), all
    // sharing the `http_request_duration_seconds` metric name with a `route` label,
    // the same shape `http_requests_total` already uses for `method`/`status`.
    out.push_str("# HELP http_request_duration_seconds HTTP request latency, per route.\n");
    out.push_str("# TYPE http_request_duration_seconds histogram\n");
    for (route, hist) in &routes {
        for (i, bound) in BUCKETS_S.iter().enumerate() {
            out.push_str(&format!(
                "http_request_duration_seconds_bucket{{route=\"{route}\",le=\"{bound}\"}} {}\n",
                hist.buckets[i]
            ));
        }
        out.push_str(&format!(
            "http_request_duration_seconds_bucket{{route=\"{route}\",le=\"+Inf\"}} {}\n",
            hist.count
        ));
        out.push_str(&format!(
            "http_request_duration_seconds_sum{{route=\"{route}\"}} {}\n",
            hist.sum_s
        ));
        out.push_str(&format!(
            "http_request_duration_seconds_count{{route=\"{route}\"}} {}\n",
            hist.count
        ));
    }

    out
}

/// A structured snapshot of the registry, for the introspection MCP `get_metrics` tool.
pub fn snapshot() -> serde_json::Value {
    let m = lock();
    let by_status: serde_json::Map<String, serde_json::Value> = m
        .requests
        .iter()
        .map(|((method, status), count)| (format!("{method} {status}"), serde_json::json!(count)))
        .collect();

    let total_count: u64 = m.routes.values().map(|h| h.count).sum();
    let total_sum_s: f64 = m.routes.values().map(|h| h.sum_s).sum();
    let overall_avg_ms = if total_count > 0 {
        (total_sum_s / total_count as f64) * 1000.0
    } else {
        0.0
    };
    let by_route: serde_json::Map<String, serde_json::Value> = m
        .routes
        .iter()
        .map(|(route, hist)| {
            (
                route.clone(),
                serde_json::json!({
                    "count": hist.count,
                    "sum_seconds": hist.sum_s,
                    "avg_ms": hist.avg_ms(),
                }),
            )
        })
        .collect();

    serde_json::json!({
        "uptime_seconds": m.start.elapsed().as_secs(),
        "http_requests_total": total_count,
        "http_requests_by_method_status": by_status,
        "latency": {
            "count": total_count,
            "sum_seconds": total_sum_s,
            "avg_ms": overall_avg_ms,
        },
        "latency_by_route": by_route,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_method_bounds_arbitrary_tokens_to_one_label() {
        for m in KNOWN_METHODS {
            assert_eq!(normalize_method(m), m);
        }
        // Arbitrary extension tokens (HTTP allows them) all collapse to the same
        // label, no matter how many distinct garbage tokens a client sends — that's
        // the whole point: unbounded attacker input must not mint unbounded registry
        // entries.
        assert_eq!(normalize_method("AAAA"), "OTHER");
        assert_eq!(normalize_method("AAAB"), "OTHER");
        assert_eq!(normalize_method("get"), "OTHER"); // case-sensitive: not a known token
        assert_eq!(normalize_method(""), "OTHER");
    }

    #[test]
    fn garbage_methods_are_recorded_under_the_shared_other_label_not_their_own() {
        record_request(
            "AAAA-CARDINALITY-PROBE-1",
            Some("/probe"),
            404,
            Duration::from_millis(1),
        );
        record_request(
            "AAAA-CARDINALITY-PROBE-2",
            Some("/probe"),
            404,
            Duration::from_millis(1),
        );
        let text = render_prometheus();
        // Neither garbage token ever appears as its own label...
        assert!(!text.contains("AAAA-CARDINALITY-PROBE"));
        // ...both landed in the shared bounded bucket instead.
        assert!(text.contains("http_requests_total{method=\"OTHER\",status=\"404\"} "));
    }

    #[test]
    fn unmatched_routes_are_recorded_under_the_shared_bucket_not_the_raw_url() {
        // No `MatchedPath` at all — e.g. a scanner probing nonexistent paths — must
        // collapse into `UNMATCHED_ROUTE`, never mint a new label per distinct URL.
        record_request("GET", None, 404, Duration::from_millis(1));
        record_request("GET", None, 404, Duration::from_millis(1));
        let text = render_prometheus();
        assert!(text.contains(&format!(
            "http_request_duration_seconds_count{{route=\"{UNMATCHED_ROUTE}\"}} "
        )));
    }

    #[test]
    fn records_and_renders_prometheus() {
        record_request("GET", Some("/posts"), 200, Duration::from_millis(3));
        record_request("GET", Some("/posts"), 200, Duration::from_millis(40));
        record_request(
            "POST",
            Some("/posts/{id}"),
            201,
            Duration::from_millis(1200),
        );

        let text = render_prometheus();
        assert!(text.contains("http_requests_total{method=\"GET\",status=\"200\"} "));
        assert!(
            text.contains("http_request_duration_seconds_bucket{route=\"/posts\",le=\"+Inf\"}")
        );
        assert!(
            text.contains(
                "http_request_duration_seconds_bucket{route=\"/posts/{id}\",le=\"+Inf\"}"
            )
        );
        assert!(text.contains("rush_uptime_seconds "));
        // Cumulative buckets: the 3ms request lands in the smallest (0.005) bucket.
        assert!(
            text.contains("http_request_duration_seconds_bucket{route=\"/posts\",le=\"0.005\"} ")
        );

        let snap = snapshot();
        assert!(snap["http_requests_total"].as_u64().unwrap() >= 3);
        assert!(snap["latency"]["avg_ms"].as_f64().unwrap() > 0.0);
        assert!(
            snap["latency_by_route"]["/posts"]["count"]
                .as_u64()
                .unwrap()
                >= 2
        );
    }
}
