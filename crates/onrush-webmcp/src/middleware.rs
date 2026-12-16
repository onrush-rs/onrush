//! [`webmcp_headers`] — the two response headers that make the imperative WebMCP API present in
//! the document at all.
//!
//! **Deliberately not folded into `onrush_web`'s app-wide `harden`/`security_headers`.** Those
//! two apply to every onrush app unconditionally; `Origin-Agent-Cluster: ?1` is not that kind of
//! header. It asks the browser to place this origin in its own agent cluster — a real behavior
//! change (it affects process/agent-cluster allocation, and in principle can affect
//! cross-document communication assumptions for an app that was relying on same-site,
//! different-origin-agent-cluster interaction) — and a framework has no business making that
//! call for an app that never asked for WebMCP. So this middleware is a separate, opt-in
//! `axum::middleware::from_fn` an app mounts itself.
//!
//! **Mount it on the app's top-level `Router`, covering every route — not narrowly scoped to
//! only the page(s) that embed [`crate::registry::WebMcpRegistry::script`]'s output.** Origin
//! isolation is decided once per origin per browsing-context group, by whichever response the
//! browser loads *first* from that origin; a page reached after an earlier same-origin
//! navigation that didn't carry `Origin-Agent-Cluster: ?1` is not origin-isolated regardless of
//! what that page's own response sends, so `document.modelContext` silently stays `undefined`
//! there. The failure only shows up depending on navigation order (a fresh tab straight to the
//! WebMCP page works; the same page reached by clicking through from the site's home page
//! doesn't), which is exactly the shape of bug this crate's whole premise is to catch at build
//! time instead of in the field — except this one only a mount-site choice can catch, not
//! validation. See `docs/src/webmcp.md`'s example, which layers app-wide for this reason.
//!
//! Both headers matter for a specific, spec-mandated reason:
//!
//! - **`Origin-Agent-Cluster: ?1`** — without it, `document.modelContext` (and
//!   `navigator.modelContext`, during the origin trial) is simply *absent* from the document,
//!   per the spec's requirement that the API only exists in origin-isolated documents. This
//!   isn't defense-in-depth the way the other headers below are; it's a functional prerequisite
//!   for the feature existing at all.
//! - **`Permissions-Policy: tools=(self)`** — the spec's Permissions Policy feature name for
//!   WebMCP is `"tools"`, default-allowlisted to `["self"]` already, so this header is often a
//!   no-op in practice; it's set anyway so the policy is explicit rather than relying on a
//!   default an embedding `<iframe>` (or a future browser default change) could silently
//!   override.

use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;

/// Set `Origin-Agent-Cluster: ?1` and `Permissions-Policy: tools=(self)` on every response,
/// mount this **in addition to** `onrush_web`'s `security_headers`/`harden`, not instead of
/// them — see the module doc for why WebMCP's own headers stay separate.
///
/// Both headers follow the same "don't clobber a handler's own value" convention
/// `onrush_web::middleware::security_headers` uses, but not identically:
///
/// - `Origin-Agent-Cluster` uses a plain `.entry().or_insert()`, exactly like
///   `security_headers`' three headers — there is only ever one reasonable value for it, so a
///   handler that already set one (to opt out with `?0`, say) keeps it untouched.
/// - `Permissions-Policy` cannot use the same one-shot `.entry().or_insert()`: the header can
///   carry *independent directives* — as a comma-separated list within one value, or as
///   multiple header instances with the same name (HTTP treats the two as equivalent; browsers
///   concatenate repeated `Permissions-Policy` headers) — and other middleware or a handler may
///   already have set one for an unrelated feature (`camera=()`, say). A plain `or_insert` would
///   then skip adding `tools=(self)` entirely just because *some* `Permissions-Policy` value
///   already existed — silently defeating this middleware's one job. So the check happens at
///   the *directive* level instead, scanning **every** existing value (`get_all`, not `get`,
///   which would only see the first) for a `tools=` directive: if none has one, this
///   middleware's own directive is `append`ed as one more header instance, which preserves every
///   value already there untouched — unlike building a merged string and `insert`ing it back,
///   which would delete every value but the merged one; if a `tools=` directive is already
///   present anywhere, nothing is added at all — a handler that set its own `tools=` value keeps
///   it, matching the spirit of `security_headers`' per-header convention, just applied at the
///   granularity that's actually meaningful for this header.
pub async fn webmcp_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();

    headers
        .entry(HeaderName::from_static("origin-agent-cluster"))
        .or_insert(HeaderValue::from_static("?1"));

    // Not in `axum::http::header`'s predefined constants (unlike `X-Content-Type-Options` /
    // `X-Frame-Options` / `Referrer-Policy`, which `security_headers` uses directly) — neither
    // `Permissions-Policy` nor `Origin-Agent-Cluster` are among the small set of standard header
    // names the `http` crate hands out as `HeaderName` constants, so both are built the same way
    // here via `HeaderName::from_static`.
    let permissions_policy = HeaderName::from_static("permissions-policy");
    // `headers.get()` returns only the FIRST value for a header name that appears more than
    // once — a response can carry several `Permissions-Policy` values when different layers
    // each `append()`ed their own (browsers concatenate repeated `Permissions-Policy` headers,
    // so that's a legitimate way to set one). Reading only the first would miss a `tools=`
    // directive living in a second or third value and duplicate/conflict with it; `insert()`ing
    // a merged string back would then delete every value but the merged one, silently dropping
    // whatever independent directives those other values carried. `get_all` + `append` (never
    // `insert`) is what actually preserves "every directive already there", the guarantee this
    // module doc already claims.
    let has_tools_directive = headers
        .get_all(&permissions_policy)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|existing_str| {
            existing_str
                .split(',')
                .any(|directive| directive.trim_start().starts_with("tools="))
        });
    if !has_tools_directive {
        headers.append(permissions_policy, HeaderValue::from_static("tools=(self)"));
    }

    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tower::ServiceExt;

    async fn ok() -> &'static str {
        "ok"
    }

    #[tokio::test]
    async fn sets_origin_agent_cluster_and_permissions_policy_from_scratch() {
        let app = Router::new()
            .route("/", get(ok))
            .layer(axum::middleware::from_fn(webmcp_headers));
        let resp = app
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("origin-agent-cluster").unwrap(), "?1");
        assert_eq!(
            resp.headers().get("permissions-policy").unwrap(),
            "tools=(self)"
        );
    }

    #[tokio::test]
    async fn preserves_a_handlers_own_origin_agent_cluster_value() {
        async fn opts_out() -> Response {
            let mut resp = "ok".into_response();
            resp.headers_mut().insert(
                HeaderName::from_static("origin-agent-cluster"),
                HeaderValue::from_static("?0"),
            );
            resp
        }

        let app = Router::new()
            .route("/", get(opts_out))
            .layer(axum::middleware::from_fn(webmcp_headers));
        let resp = app
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("origin-agent-cluster").unwrap(), "?0");
    }

    #[tokio::test]
    async fn appends_tools_directive_to_an_existing_unrelated_permissions_policy() {
        async fn sets_camera_policy() -> Response {
            let mut resp = "ok".into_response();
            resp.headers_mut().insert(
                HeaderName::from_static("permissions-policy"),
                HeaderValue::from_static("camera=()"),
            );
            resp
        }

        let app = Router::new()
            .route("/", get(sets_camera_policy))
            .layer(axum::middleware::from_fn(webmcp_headers));
        let resp = app
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        // `append` (not `insert`) is what the middleware now uses to add its own directive, so
        // the two live as separate header instances — read with `get_all`, not `get`, which
        // would silently see only the first.
        let values: Vec<&str> = resp
            .headers()
            .get_all("permissions-policy")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert!(
            values.iter().any(|v| v.contains("camera=()")),
            "lost the existing directive: {values:?}"
        );
        assert!(
            values.iter().any(|v| v.contains("tools=(self)")),
            "never added ours: {values:?}"
        );
    }

    #[tokio::test]
    async fn preserves_every_value_when_permissions_policy_was_set_as_multiple_header_instances() {
        // Regression test: `headers.get()` returns only the FIRST of several same-named header
        // values. The old implementation read only that first value to decide whether a
        // `tools=` directive already existed, then `insert`ed a merged string back — which
        // deletes every value but the merged one, silently dropping any directive that lived in
        // a second or third instance (e.g. `geolocation=()` here).
        async fn sets_two_policy_headers() -> Response {
            let mut resp = "ok".into_response();
            resp.headers_mut().append(
                HeaderName::from_static("permissions-policy"),
                HeaderValue::from_static("camera=()"),
            );
            resp.headers_mut().append(
                HeaderName::from_static("permissions-policy"),
                HeaderValue::from_static("geolocation=()"),
            );
            resp
        }

        let app = Router::new()
            .route("/", get(sets_two_policy_headers))
            .layer(axum::middleware::from_fn(webmcp_headers));
        let resp = app
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let values: Vec<&str> = resp
            .headers()
            .get_all("permissions-policy")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert!(values.iter().any(|v| v.contains("camera=()")), "{values:?}");
        assert!(
            values.iter().any(|v| v.contains("geolocation=()")),
            "{values:?}"
        );
        assert!(
            values.iter().any(|v| v.contains("tools=(self)")),
            "{values:?}"
        );
    }

    #[tokio::test]
    async fn leaves_an_explicit_tools_directive_from_a_handler_untouched() {
        async fn sets_own_tools_policy() -> Response {
            let mut resp = "ok".into_response();
            resp.headers_mut().insert(
                HeaderName::from_static("permissions-policy"),
                HeaderValue::from_static("tools=(\"https://other.example\")"),
            );
            resp
        }

        let app = Router::new()
            .route("/", get(sets_own_tools_policy))
            .layer(axum::middleware::from_fn(webmcp_headers));
        let resp = app
            .oneshot(HttpRequest::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get("permissions-policy").unwrap(),
            "tools=(\"https://other.example\")"
        );
    }
}
