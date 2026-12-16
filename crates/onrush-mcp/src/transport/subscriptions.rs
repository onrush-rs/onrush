//! `subscriptions/listen` (2026-07-28) — the single long-lived POST-response stream for
//! opted-in server-to-client change notifications. Replaces the removed HTTP `GET` endpoint and
//! `resources/subscribe`/`resources/unsubscribe`. See
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions>.
//!
//! A client opts in to some subset of four notification types (`toolsListChanged`,
//! `promptsListChanged`, `resourcesListChanged`, `resourceSubscriptions`); the server answers
//! with `notifications/subscriptions/acknowledged` as the *first* message on the stream, tagged
//! (like every message this stream ever sends) with
//! [`META_SUBSCRIPTION_ID`](protocol::META_SUBSCRIPTION_ID) — the JSON-RPC `id` of the
//! originating `subscriptions/listen` request.
//!
//! ## What this implementation actually delivers
//!
//! onrush's tool/resource/prompt registries are frozen at `.routes(...)` build time (the same
//! reason [`McpServer::capabilities`](crate::server::McpServer)'s `listChanged` is always
//! `false`) and nothing in this revision of onrush-mcp mutates them, or a resource's content,
//! while the process runs — there is no source of truth for any of the four notification types
//! yet. So the acknowledgment's `notifications` field is always `{}`: the spec says it "reflects
//! the subset the server agreed to honor. Notification types the server does not support are
//! omitted," and onrush cannot honestly claim to support any of them today. This matches (rather
//! than contradicts) `capabilities().{tools,resources,prompts}.listChanged` being `false` — both
//! say the same thing: nothing changes at runtime. Parsing/validating the client's requested
//! filter still happens (a malformed filter is still a `-32602`), so a future batch that adds
//! runtime registry mutation (or resource-level change hooks) only needs to start actually firing
//! events and reporting them as agreed — the wire contract established here does not change.
//!
//! **Graceful closure.** The stream also selects against this server's shutdown watch (flipped by
//! [`super::wait_for_shutdown_signal`], spawned once per [`Mcp::routes`](crate::builder::Mcp::routes)
//! call): the moment the process starts shutting down, every open `subscriptions/listen` stream
//! sends the spec's empty `resultType: "complete"` response (correlated by this request's own
//! `id`, tagged with the same subscription id, and — via [`McpServer::finish_as`] — the same
//! `serverInfo` every other result carries) and ends — "the server SHOULD respond to the original
//! `subscriptions/listen` request with an empty result before closing the stream." A client that
//! receives it knows the subscription ended cleanly; one that doesn't (an abrupt transport drop,
//! a network blip) may treat that as a reconnect trigger, per the spec's own Cancellation rules.
//! See [`super::shutdown`]'s module doc for why this listens for Ctrl-C/SIGTERM independently
//! rather than sharing `onrush_web::Onrush::serve`'s own listener.
//!
//! **Keep-alive.** Per the Streamable HTTP spec's encouragement ("for long-lived streams... servers
//! are encouraged to periodically emit an SSE comment line... as a keep-alive"), the stream sends
//! one every 20 seconds during otherwise-quiet periods — this stream, by construction, is quiet
//! for as long as the process runs, so without this every such connection would eventually be
//! dropped by an intermediary or a client idle timeout with nothing to tell the two apart.

use std::convert::Infallible;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::WatchStream;

use crate::protocol::{self, RequestMeta, ResultType};
use crate::rpc::{self, Id, RpcError};
use crate::server::McpServer;

/// How often this stream sends an SSE comment line during quiet periods — see this module's
/// "Keep-alive" doc section.
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);

/// The `notifications` opt-in filter a `subscriptions/listen` request carries. All fields are
/// optional; an absent/`false`/empty field means "not subscribed to this type." Kept for request
/// validation (a malformed filter is still rejected) even though, per this module's doc, nothing
/// in this revision is ever actually agreed to.
#[derive(Debug, Clone, Default, PartialEq)]
struct Filter {
    tools_list_changed: bool,
    prompts_list_changed: bool,
    resources_list_changed: bool,
    resource_subscriptions: Vec<String>,
}

impl Filter {
    /// Parse `params.notifications` (`None` when the client sent no filter at all — an empty,
    /// valid subscription to nothing).
    fn parse(value: Option<&Value>) -> Result<Self, RpcError> {
        let Some(value) = value else {
            return Ok(Filter::default());
        };
        let obj = value.as_object().ok_or_else(|| {
            RpcError::invalid_params(
                "`subscriptions/listen`'s `params.notifications` must be an object when present",
            )
        })?;

        let bool_field = |key: &str| -> Result<bool, RpcError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(b)) => Ok(*b),
                Some(_) => Err(RpcError::invalid_params(format!(
                    "`params.notifications.{key}` must be a boolean"
                ))),
            }
        };

        let resource_subscriptions = match obj.get("resourceSubscriptions") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_string).ok_or_else(|| {
                        RpcError::invalid_params(
                            "`params.notifications.resourceSubscriptions` must be an array of \
                             strings (resource URIs)",
                        )
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "`params.notifications.resourceSubscriptions` must be an array of strings \
                     (resource URIs)",
                ));
            }
        };

        Ok(Filter {
            tools_list_changed: bool_field("toolsListChanged")?,
            prompts_list_changed: bool_field("promptsListChanged")?,
            resources_list_changed: bool_field("resourcesListChanged")?,
            resource_subscriptions,
        })
    }
}

/// The subscription id every message on this stream tags itself with: the JSON-RPC `id` of the
/// originating `subscriptions/listen` request, unchanged (spec: "the value is the JSON-RPC ID of
/// the `subscriptions/listen` request").
fn subscription_id_value(id: &Id) -> Value {
    match id {
        Id::Number(n) => json!(n),
        Id::String(s) => json!(s),
    }
}

/// A receiver that flips to `true` when either `signal` (the per-server OS-signal watch) or the
/// app's [`Shutdown`] token fires. The token is what `Onrush::serve` flips when its drain begins,
/// so a `subscriptions/listen` stream closes gracefully under any serve entry point, including
/// ones that never see an OS signal (a custom shutdown future, a test). Spawns one tiny task per
/// stream, which ends with the first trigger or when the stream is dropped, so it must be called
/// inside a Tokio runtime (it is: from the request handler).
pub(crate) fn either_shutdown(
    signal: watch::Receiver<bool>,
    token: onrush_web::Shutdown,
) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(token.is_requested() || *signal.borrow());
    if *rx.borrow() {
        return rx;
    }
    // Only called from the async request path, so a runtime is always present.
    tokio::spawn(async move {
        let mut signal = signal;
        // `wait_for` errs when the `McpServer`'s sender is dropped. That is not a shutdown
        // request: park instead, so only the token (or the stream's own deadline) ends it.
        let signalled = async {
            if signal.wait_for(|down| *down).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = signalled => {}
            () = token.requested() => {}
            () = tx.closed() => return,
        }
        let _ = tx.send(true);
    });
    rx
}

/// Handle one `subscriptions/listen` request: validate its headers/`_meta`/filter exactly like
/// any other request (see [`super::dispatch`]'s doc), then answer with an SSE stream whose first
/// event is `notifications/subscriptions/acknowledged`, followed — once `shutdown` flips to
/// `true` — by the graceful-closure response and end of stream. `shutdown` is this call's own
/// [`watch::Receiver`], from [`McpServer::subscribe_shutdown`](crate::server::McpServer::subscribe_shutdown).
/// `server` supplies the graceful-closure response's `serverInfo` (via
/// [`McpServer::finish_as`]) — the same identity every other result in the crate carries.
pub(crate) fn listen(
    headers: &HeaderMap,
    id: &Id,
    params: &Value,
    shutdown: watch::Receiver<bool>,
    server: &McpServer,
) -> Result<Response, RpcError> {
    let strictness = server.header_strictness();
    super::headers::check_method_and_name(headers, "subscriptions/listen", params, strictness)?;
    let meta = RequestMeta::parse(params)?;
    super::headers::check_protocol_version(headers, &meta.protocol_version, strictness)?;

    // Validate the shape even though, per this module's doc, nothing is ever actually agreed to
    // yet — a malformed filter is still a client-side mistake worth a `-32602`.
    Filter::parse(params.get("notifications"))?;

    let permit = server
        .subscription_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| RpcError::internal("subscription capacity exhausted"))?;
    let subscription_id = subscription_id_value(id);
    let ack = rpc::notification(
        "notifications/subscriptions/acknowledged",
        json!({
            "_meta": { protocol::META_SUBSCRIPTION_ID: subscription_id.clone() },
            // Always empty: onrush has no live source for any of the four notification types
            // yet — see this module's doc.
            "notifications": Map::new(),
        }),
    );

    // The graceful-closure response the spec asks for when the *server* ends the subscription on
    // its own initiative: a JSON-RPC response (not a notification — it carries this request's own
    // `id`) with an otherwise-empty `resultType: "complete"` result, tagged with the same
    // subscription id as every other message on this stream. Built through `McpServer::finish_as`
    // — the same central path `server/discover` and every other result go through — so this
    // result also carries `_meta['io.modelcontextprotocol/serverInfo']` (a SHOULD) rather than
    // being the one hand-written result in the crate that skips it.
    let mut closing_result = server.finish_as(json!({}), ResultType::Complete);
    if let Value::Object(map) = &mut closing_result
        && let Some(Value::Object(meta)) = map.get_mut("_meta")
    {
        meta.insert(
            protocol::META_SUBSCRIPTION_ID.to_string(),
            subscription_id.clone(),
        );
    }
    let graceful_close = rpc::success(id, closing_result);
    let deadline = tokio_stream::wrappers::IntervalStream::new(tokio::time::interval_at(
        tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        std::time::Duration::from_secs(60),
    ))
    .map(|_| true)
    .take(1);
    let closing = WatchStream::new(shutdown)
        .merge(deadline)
        .filter(|shutting_down: &bool| *shutting_down)
        .take(1)
        .map(move |_| {
            let _keep_permit = &permit;
            Ok::<_, Infallible>(super::sse_event(&graceful_close))
        });

    let stream = tokio_stream::once(Ok::<_, Infallible>(super::sse_event(&ack))).chain(closing);
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE_INTERVAL))
        .into_response();
    // Spec recommendation for long-lived streams: disable intermediary response buffering so
    // events aren't held back by a proxy.
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_dropped_signal_sender_is_not_a_shutdown_request() {
        let state = onrush_test::app_state().build().await;
        let (tx, signal) = watch::channel(false);
        let mut rx = either_shutdown(signal, state.shutdown());
        drop(tx);
        let quiet = tokio::time::timeout(Duration::from_millis(150), rx.changed()).await;
        assert!(
            quiet.is_err(),
            "a dropped sender must not flip the receiver"
        );
        assert!(!*rx.borrow());
        // The token still ends it.
        state.request_shutdown();
        tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|d| *d))
            .await
            .expect("the token flips it")
            .unwrap();
    }

    #[tokio::test]
    async fn the_signal_alone_still_flips_it() {
        let state = onrush_test::app_state().build().await;
        let (tx, signal) = watch::channel(false);
        let mut rx = either_shutdown(signal, state.shutdown());
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|d| *d))
            .await
            .expect("the signal flips it")
            .unwrap();
    }

    fn headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("mcp-method", "subscriptions/listen".parse().unwrap());
        h.insert(
            protocol::HEADER_PROTOCOL_VERSION,
            crate::protocol::PROTOCOL_VERSION[0].parse().unwrap(),
        );
        h
    }

    fn meta_params(extra: Value) -> Value {
        let mut params = extra;
        params["_meta"] = crate::protocol::request_meta();
        params
    }

    /// A minimal [`McpServer`] fixture — only `name`/`version` (surfaced as `serverInfo`) and
    /// `shutdown` matter to `listen`; every other field is the same empty default
    /// [`Mcp::new`](crate::builder::Mcp::new) would produce.
    fn test_server() -> McpServer {
        McpServer {
            name: "listen-test-server".to_string(),
            version: "9.9.9".to_string(),
            instructions: None,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            guard: None,
            scopes: Default::default(),
            oauth: None,
            logging_enabled: false,
            require_request_metadata: false,
            modern_only: false,
            shutdown: watch::channel(false).0,
            subscription_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(128)),
            tool_timeout: None,
            call_slots: None,
            idempotency: None,
            mount: String::new(),
        }
    }

    #[tokio::test]
    async fn subscription_capacity_is_released_when_response_is_dropped() {
        let mut server = test_server();
        server.subscription_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let params = meta_params(json!({}));
        let response = listen(
            &headers(),
            &Id::Number(1),
            &params,
            never_shuts_down(),
            &server,
        )
        .unwrap();
        assert!(
            listen(
                &headers(),
                &Id::Number(2),
                &params,
                never_shuts_down(),
                &server
            )
            .is_err()
        );
        drop(response);
        assert!(
            listen(
                &headers(),
                &Id::Number(3),
                &params,
                never_shuts_down(),
                &server
            )
            .is_ok()
        );
    }

    /// A shutdown channel that never fires — the common case for the tests below that only care
    /// about the acknowledgment.
    fn never_shuts_down() -> watch::Receiver<bool> {
        watch::channel(false).1
    }

    #[test]
    fn filter_parse_defaults_every_field_when_notifications_is_absent() {
        assert_eq!(Filter::parse(None).unwrap(), Filter::default());
    }

    #[test]
    fn filter_parse_reads_every_field() {
        let value = json!({
            "toolsListChanged": true,
            "promptsListChanged": false,
            "resourcesListChanged": true,
            "resourceSubscriptions": ["file:///a", "file:///b"],
        });
        let filter = Filter::parse(Some(&value)).unwrap();
        assert!(filter.tools_list_changed);
        assert!(!filter.prompts_list_changed);
        assert!(filter.resources_list_changed);
        assert_eq!(
            filter.resource_subscriptions,
            vec!["file:///a", "file:///b"]
        );
    }

    #[test]
    fn filter_parse_rejects_a_non_boolean_flag() {
        let err = Filter::parse(Some(&json!({ "toolsListChanged": "yes" }))).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("toolsListChanged"));
    }

    #[test]
    fn filter_parse_rejects_non_string_resource_subscriptions() {
        let err = Filter::parse(Some(&json!({ "resourceSubscriptions": [1, 2] }))).unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn subscription_id_matches_the_requests_own_id() {
        assert_eq!(subscription_id_value(&Id::Number(1)), json!(1));
        assert_eq!(
            subscription_id_value(&Id::String("abc".into())),
            json!("abc")
        );
    }

    /// Read one SSE chunk off `stream`, bounded by `timeout` (`None` on a genuine transport
    /// close, panics if nothing arrives before the deadline — used both to fetch the expected
    /// acknowledgment frame and, with a short deadline, to prove nothing *else* ever follows it).
    async fn next_chunk(
        stream: &mut axum::body::BodyDataStream,
        timeout: std::time::Duration,
    ) -> Option<String> {
        match tokio::time::timeout(timeout, tokio_stream::StreamExt::next(stream)).await {
            Ok(Some(chunk)) => Some(String::from_utf8(chunk.unwrap().to_vec()).unwrap()),
            Ok(None) => None,
            Err(_) => None, // deadline elapsed with nothing new
        }
    }

    #[tokio::test]
    async fn listen_acknowledges_first_and_then_stays_open_and_silent() {
        let params = meta_params(json!({
            "notifications": { "toolsListChanged": true, "resourceSubscriptions": ["r://1"] }
        }));
        let response = listen(
            &headers(),
            &Id::Number(42),
            &params,
            never_shuts_down(),
            &test_server(),
        )
        .unwrap();
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        assert_eq!(response.headers().get("x-accel-buffering").unwrap(), "no");

        let mut stream = response.into_body().into_data_stream();
        let ack_frame = next_chunk(&mut stream, std::time::Duration::from_secs(2))
            .await
            .expect("the acknowledgment arrives within 2s");
        assert!(
            ack_frame.contains("notifications/subscriptions/acknowledged"),
            "got: {ack_frame:?}"
        );
        assert!(
            ack_frame.contains("\"io.modelcontextprotocol/subscriptionId\":42"),
            "acknowledgment must tag itself with this request's own id (42): {ack_frame:?}"
        );
        // Nothing is ever agreed to yet — see this module's doc — regardless of what the client
        // requested: the field is present but empty, not echoing the request back.
        assert!(
            ack_frame.contains("\"notifications\":{}"),
            "got: {ack_frame:?}"
        );
        assert!(
            !ack_frame.contains("toolsListChanged"),
            "onrush has no live source for this type yet, so it must never be echoed as agreed: \
             {ack_frame:?}"
        );

        // Per this module's doc: nothing else ever arrives on this stream without a shutdown
        // signal — the connection just stays open, silently (bar keep-alives, on a much longer
        // interval than this test's deadline), until the client disconnects.
        let nothing_more = next_chunk(&mut stream, std::time::Duration::from_millis(200)).await;
        assert!(
            nothing_more.is_none(),
            "expected the stream to stay silent after the acknowledgment, got: {nothing_more:?}"
        );
    }

    #[tokio::test]
    async fn listen_sends_the_graceful_closure_response_and_ends_when_the_server_shuts_down() {
        let params = meta_params(json!({}));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let response = listen(
            &headers(),
            &Id::Number(7),
            &params,
            shutdown_rx,
            &test_server(),
        )
        .unwrap();
        let mut stream = response.into_body().into_data_stream();

        let ack = next_chunk(&mut stream, std::time::Duration::from_secs(2))
            .await
            .expect("the acknowledgment arrives within 2s");
        assert!(ack.contains("notifications/subscriptions/acknowledged"));

        // Nothing yet — the stream is still open and waiting, exactly like the "stays open"
        // test above, until the server initiates shutdown.
        assert!(
            next_chunk(&mut stream, std::time::Duration::from_millis(100))
                .await
                .is_none()
        );

        shutdown_tx.send(true).unwrap();

        let closing = next_chunk(&mut stream, std::time::Duration::from_secs(2))
            .await
            .expect("the graceful-closure response arrives once shutdown is signaled");
        // A JSON-RPC *response* correlated by this request's own id (7) — not another
        // notification — carrying an otherwise-empty `resultType: "complete"` result tagged with
        // the same subscription id, per the spec's exact wire shape.
        assert!(closing.contains("\"id\":7"), "got: {closing:?}");
        assert!(
            closing.contains("\"resultType\":\"complete\""),
            "got: {closing:?}"
        );
        assert!(
            closing.contains("\"io.modelcontextprotocol/subscriptionId\":7"),
            "got: {closing:?}"
        );
        // basic/index: servers SHOULD include `io.modelcontextprotocol/serverInfo` in every
        // result's `_meta` — the graceful-closure response is a JSON-RPC result too, and must
        // not be the one place in the crate that skips it.
        assert!(
            closing.contains(
                "\"io.modelcontextprotocol/serverInfo\":{\"name\":\"listen-test-\
                               server\",\"version\":\"9.9.9\"}"
            ),
            "got: {closing:?}"
        );
        assert!(
            !closing.contains("notifications/subscriptions/acknowledged"),
            "the closing frame must not be mistaken for a second acknowledgment: {closing:?}"
        );

        // The stream ends right there — no further frames, ever.
        let after = next_chunk(&mut stream, std::time::Duration::from_millis(200)).await;
        assert!(
            after.is_none(),
            "the stream must end after the graceful-closure response, got: {after:?}"
        );
    }

    #[test]
    fn listen_rejects_a_mismatched_method_header() {
        let mut h = headers();
        h.insert("mcp-method", "tools/list".parse().unwrap());
        let params = meta_params(json!({}));
        let err = listen(
            &h,
            &Id::Number(1),
            &params,
            never_shuts_down(),
            &test_server(),
        )
        .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
    }

    #[test]
    fn listen_rejects_missing_meta() {
        let err = listen(
            &headers(),
            &Id::Number(1),
            &json!({}),
            never_shuts_down(),
            &test_server(),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn listen_still_rejects_a_malformed_filter_even_though_nothing_is_ever_agreed_to() {
        let params = meta_params(json!({ "notifications": { "toolsListChanged": "yes" } }));
        let err = listen(
            &headers(),
            &Id::Number(1),
            &params,
            never_shuts_down(),
            &test_server(),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);
    }
}
