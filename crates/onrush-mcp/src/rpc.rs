//! JSON-RPC 2.0 — the envelope MCP speaks over every transport.
//!
//! MCP is "just" JSON-RPC 2.0 with a fixed method vocabulary (`server/discover`, `tools/list`,
//! `tools/call`, …). This module owns the envelope and nothing above it: parsing an inbound
//! message and telling a **request** (has `method` + `id`) from a **notification** (has
//! `method`, no `id`) from a **response** (has `id` + `result`/`error`, no `method` — the shape a
//! pre-2026-07-28 client's sampling/elicitation answer used to arrive as; 2026-07-28 replaced
//! that flow with Multi Round-Trip Requests, so onrush never sends the server-initiated request
//! this would answer, but [`MessageKind::Response`] is kept so a message in this shape from a
//! not-yet-upgraded client is still classified correctly rather than falling through to
//! `Invalid`), the standard error codes, and building the `{ "jsonrpc": "2.0", … }` reply.
//!
//! It is deliberately free of any MCP or onrush types so the same envelope serves both the
//! transport (`transport::mod`'s single `POST` handler) and any future one.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The only JSON-RPC version MCP uses.
pub const JSONRPC_VERSION: &str = "2.0";

// Standard JSON-RPC 2.0 error codes (https://www.jsonrpc.org/specification#error_object).
/// Invalid JSON was received.
pub const PARSE_ERROR: i64 = -32700;
/// The JSON sent is not a valid Request object.
pub const INVALID_REQUEST: i64 = -32600;
/// The method does not exist / is not available.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Invalid method parameter(s).
pub const INVALID_PARAMS: i64 = -32602;
/// Internal JSON-RPC error.
pub const INTERNAL_ERROR: i64 = -32603;

/// A JSON-RPC request id: a number or a string. The spec also permits `null`, but a null id
/// is indistinguishable from "no id" for routing, so we never *emit* one and treat an inbound
/// null id as absent (i.e. a notification) at [`Inbound::kind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    /// A numeric id (the common case for SDK clients).
    Number(i64),
    /// A string id.
    String(String),
}

/// What an [`Inbound`] message actually is, once classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// `method` + `id`: expects a response.
    Request,
    /// `method`, no `id`: fire-and-forget, no response.
    Notification,
    /// `id` + (`result` | `error`), no `method`: the client answering a server-initiated
    /// request (used by sampling/elicitation).
    Response,
    /// None of the above — malformed.
    Invalid,
}

/// A parsed inbound JSON-RPC message. All fields are optional at the wire level; [`kind`]
/// classifies the message from which are present. We parse leniently (ignoring `jsonrpc`'s
/// exact value, tolerating extra keys) so a slightly-off client gets a useful error rather
/// than a hard parse failure.
///
/// [`kind`]: Inbound::kind
#[derive(Debug, Clone, Deserialize)]
pub struct Inbound {
    /// The request/response id, if any.
    #[serde(default)]
    pub id: Option<Id>,
    /// The method name, for a request or notification.
    #[serde(default)]
    pub method: Option<String>,
    /// The method params, if any.
    #[serde(default)]
    pub params: Option<Value>,
    /// The result, when this is a response to a server-initiated request.
    #[serde(default)]
    pub result: Option<Value>,
    /// The error, when this is a (failed) response to a server-initiated request.
    #[serde(default)]
    pub error: Option<Value>,
}

impl Inbound {
    /// Classify the message. A `null` id counts as no id (so `{method, id: null}` is a
    /// notification, not a request that can never be answered).
    pub fn kind(&self) -> MessageKind {
        let has_id = self.id.is_some();
        match (&self.method, has_id) {
            (Some(_), true) => MessageKind::Request,
            (Some(_), false) => MessageKind::Notification,
            (None, true) if self.result.is_some() || self.error.is_some() => MessageKind::Response,
            _ => MessageKind::Invalid,
        }
    }

    /// The params object, or an empty object when absent — the shape dispatchers expect.
    pub fn params_or_empty(&self) -> Value {
        self.params.clone().unwrap_or_else(|| json!({}))
    }
}

/// A JSON-RPC error object (protocol-level — distinct from a *tool* error, which is a normal
/// result with `isError: true`; see [`crate::protocol::ToolResult`]).
#[derive(Debug, Clone)]
pub struct RpcError {
    /// The numeric error code (one of the constants above, or a server-defined code).
    pub code: i64,
    /// A short, human-readable message.
    pub message: String,
    /// Optional structured detail.
    pub data: Option<Value>,
}

impl RpcError {
    /// A bare error with a code and message.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// `-32700`: the request body was not valid JSON.
    pub fn parse_error() -> Self {
        RpcError::new(PARSE_ERROR, "parse error")
    }

    /// `-32600`: the JSON was valid but not a valid request.
    pub fn invalid_request(msg: impl Into<String>) -> Self {
        RpcError::new(INVALID_REQUEST, msg)
    }

    /// `-32601`: no handler for `method`.
    pub fn method_not_found(method: &str) -> Self {
        RpcError::new(METHOD_NOT_FOUND, format!("method not found: {method}"))
    }

    /// `-32602`: the params were the wrong shape.
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        RpcError::new(INVALID_PARAMS, msg)
    }

    /// `-32602`: the request named a specific object — a resource URI, a record id, … — that
    /// does not exist. Same code as [`invalid_params`](Self::invalid_params) (the MCP spec
    /// folds "the params don't name anything real" into "invalid params" rather than giving it
    /// its own code — see the Resources page's Error Handling section: *"If the requested
    /// resource does not exist, servers MUST return a JSON-RPC error with code -32602 (Invalid
    /// Params)"*, moved off the old `-32002` specifically to align with plain JSON-RPC), but a
    /// distinct, self-documenting constructor so a "no such X" call site reads as a deliberate
    /// choice rather than a reach for [`internal`](Self::internal). Reserve `internal` for a
    /// genuine server failure (`-32603`) — a lookup that legitimately found nothing is not one,
    /// and collapsing the two makes them indistinguishable to the client.
    pub fn not_found(msg: impl Into<String>) -> Self {
        RpcError::new(INVALID_PARAMS, msg)
    }

    /// `-32603`: an internal error while handling an otherwise-valid request.
    pub fn internal(msg: impl Into<String>) -> Self {
        RpcError::new(INTERNAL_ERROR, msg)
    }

    /// Attach structured `data` to the error.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// The `error` member of a JSON-RPC failure response.
    pub fn to_value(&self) -> Value {
        let mut obj = json!({ "code": self.code, "message": self.message });
        if let Some(data) = &self.data {
            obj["data"] = data.clone();
        }
        obj
    }
}

/// A successful JSON-RPC response: `{ "jsonrpc": "2.0", "id": …, "result": … }`.
pub fn success(id: &Id, result: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "result": result })
}

/// A failed JSON-RPC response: `{ "jsonrpc": "2.0", "id": …, "error": { … } }`.
pub fn failure(id: &Id, error: &RpcError) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "error": error.to_value() })
}

/// A failure response whose id could not be parsed (e.g. a parse error before the id is
/// known) — the spec says to use a null id in that case.
pub fn failure_no_id(error: &RpcError) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": Value::Null, "error": error.to_value() })
}

/// A server→client **request**: the id is chosen by the server and correlated with the client's
/// eventual [`MessageKind::Response`]. Pre-2026-07-28, this was how sampling/elicitation rode a
/// live SSE stream; that stream is gone (see `transport::mod`'s module doc), so nothing in
/// onrush-mcp calls this today — kept for a future server-initiated-request feature (or a
/// transport, like stdio, where one still makes sense) rather than deleted outright, since the
/// envelope shape itself is unaffected by the streaming machinery's removal.
pub fn request(id: &Id, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "method": method, "params": params })
}

/// A server→client **notification** (no id, no response): progress, logging, list-changed. Same
/// status as [`request`] above — the machinery that used to deliver one over a live stream is
/// gone; long-lived notifications move to `subscriptions/listen` (tracked for a future batch).
pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "method": method, "params": params })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(v: Value) -> Inbound {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn classifies_request_notification_response() {
        assert_eq!(
            parse(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).kind(),
            MessageKind::Request
        );
        assert_eq!(
            parse(json!({ "jsonrpc": "2.0", "method": "notifications/message" })).kind(),
            MessageKind::Notification
        );
        // A null id is treated as no id → a notification, not an unanswerable request.
        assert_eq!(
            parse(json!({ "jsonrpc": "2.0", "id": null, "method": "ping" })).kind(),
            MessageKind::Notification
        );
        // The client answering a server-initiated sampling request.
        assert_eq!(
            parse(json!({ "jsonrpc": "2.0", "id": 7, "result": { "ok": true } })).kind(),
            MessageKind::Response
        );
        assert_eq!(
            parse(json!({ "jsonrpc": "2.0", "id": 7, "error": { "code": -1, "message": "no" } }))
                .kind(),
            MessageKind::Response
        );
        // No method and no result/error → malformed.
        assert_eq!(
            parse(json!({ "jsonrpc": "2.0", "id": 9 })).kind(),
            MessageKind::Invalid
        );
    }

    #[test]
    fn id_accepts_number_or_string() {
        assert_eq!(
            parse(json!({ "id": 3, "method": "m" })).id,
            Some(Id::Number(3))
        );
        assert_eq!(
            parse(json!({ "id": "abc", "method": "m" })).id,
            Some(Id::String("abc".into()))
        );
    }

    #[test]
    fn tolerates_extra_keys_and_missing_params() {
        let m = parse(json!({ "jsonrpc": "2.0", "id": 1, "method": "m", "extra": 5 }));
        assert_eq!(m.kind(), MessageKind::Request);
        assert_eq!(m.params_or_empty(), json!({}));
    }

    #[test]
    fn success_and_failure_shapes() {
        let id = Id::Number(1);
        assert_eq!(
            success(&id, json!({ "x": 1 })),
            json!({ "jsonrpc": "2.0", "id": 1, "result": { "x": 1 } })
        );

        let err = RpcError::invalid_params("missing `name`");
        assert_eq!(
            failure(&id, &err),
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32602, "message": "missing `name`" } })
        );

        // String ids survive into the response.
        assert_eq!(
            success(&Id::String("z".into()), json!(null))["id"],
            json!("z")
        );
    }

    #[test]
    fn error_data_is_included_only_when_present() {
        let bare = RpcError::internal("boom").to_value();
        assert!(bare.get("data").is_none());
        let with = RpcError::internal("boom")
            .with_data(json!({ "at": "x" }))
            .to_value();
        assert_eq!(with["data"], json!({ "at": "x" }));
    }

    #[test]
    fn method_not_found_names_the_method() {
        let e = RpcError::method_not_found("tools/frobnicate");
        assert_eq!(e.code, METHOD_NOT_FOUND);
        assert!(e.message.contains("tools/frobnicate"));
    }

    #[test]
    fn not_found_is_invalid_params_on_the_wire() {
        // Per spec: a missing resource is -32602, not -32603 — same code `invalid_params`
        // uses, since `not_found` is a semantic alias, not a new error class.
        let e = RpcError::not_found("no such post `999`");
        assert_eq!(e.code, INVALID_PARAMS);
        assert_ne!(e.code, INTERNAL_ERROR);
        assert_eq!(
            failure(&Id::Number(1), &e),
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32602, "message": "no such post `999`" }
            })
        );
    }

    #[test]
    fn server_initiated_request_and_notification_shapes() {
        assert_eq!(
            request(
                &Id::Number(2),
                "sampling/createMessage",
                json!({ "max": 1 })
            ),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "sampling/createMessage", "params": { "max": 1 } })
        );
        let n = notification("notifications/progress", json!({ "progress": 0.5 }));
        assert_eq!(n["method"], "notifications/progress");
        assert!(n.get("id").is_none());
    }
}
