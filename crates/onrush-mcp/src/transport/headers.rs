//! Streamable-HTTP request-metadata header validation (2026-07-28): `MCP-Protocol-Version`,
//! `Mcp-Method`, `Mcp-Name`, and `Mcp-Param-{Name}` (SEP-2243's `x-mcp-header`).
//!
//! Every check here answers one question — does the header agree with the JSON-RPC body? — and
//! fails the same way when it doesn't: a [`HeaderMismatch`](protocol::HEADER_MISMATCH) `RpcError`
//! naming the header, the value it carried, and the body value it disagreed with.
//! [`transport::mod`](super) maps that error code to HTTP `400` for every caller, so the
//! diagnostic reaches the client whichever way it fails.
//!
//! ## Why an *absent* header is not a failure by default
//!
//! These headers are an assertion mechanism: they let a proxy or gateway see what a request
//! intends without parsing the JSON-RPC body. The value is in catching a header that *disagrees*
//! with the body — a header that isn't there asserts nothing, so there is nothing to catch.
//! Treating absence as a protocol violation turns a compatibility hint into a hard failure and
//! makes the endpoint unreachable from any client that predates (or simply doesn't implement)
//! SEP-2243, which is most of them today. For `MCP-Protocol-Version` in particular the spec's own
//! guidance is that a server receiving no header assumes a default version rather than rejecting.
//!
//! So the default [`Strictness`] is [`Strictness::WhenPresent`]: validate each header only when it
//! is actually there. A deployment fronted by a header-aware gateway — where a missing header
//! really is a bug worth catching — opts into [`Strictness::Required`] with
//! [`Mcp::require_request_metadata`](crate::builder::Mcp::require_request_metadata). Either way a
//! header that *is* present and disagrees with the body is rejected identically.
//!
//! See <https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#request-metadata>.

use axum::http::HeaderMap;
use serde_json::Value;

use crate::protocol::{self, HEADER_METHOD, HEADER_NAME, HEADER_PARAM_PREFIX};
use crate::rpc::RpcError;

/// How hard this server insists on the 2026-07-28 request-metadata headers. See the module doc
/// for why [`WhenPresent`](Self::WhenPresent) — not [`Required`](Self::Required) — is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Strictness {
    /// Validate each header only when the client sent it; an absent header asserts nothing and is
    /// accepted. The default.
    WhenPresent,
    /// Every header the spec's Standard Request Headers table calls for must be present, and a
    /// missing one is a [`HeaderMismatch`](protocol::HEADER_MISMATCH) just like a disagreeing one.
    Required,
}

impl Strictness {
    /// Whether a missing header is an error under this strictness.
    fn requires_headers(self) -> bool {
        matches!(self, Strictness::Required)
    }
}

fn header_mismatch(message: impl Into<String>) -> RpcError {
    RpcError::new(protocol::HEADER_MISMATCH, message.into())
}

/// The [`HeaderMismatch`] for a header `strictness` demanded but the client didn't send.
fn missing_header(display_name: &str) -> RpcError {
    header_mismatch(format!(
        "missing required header `{display_name}` — this server requires the Streamable HTTP \
         (2026-07-28) request metadata on every POST; see \
         https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http#standard-request-headers"
    ))
}

/// Read `lookup_name` (the lowercase wire name — header lookup is case-insensitive regardless)
/// off `headers` as UTF-8 text. `Ok(None)` means the client sent no such header: under
/// [`Strictness::WhenPresent`] that's "no assertion made" and the caller skips its comparison;
/// under [`Strictness::Required`] this returns the [`missing_header`] error instead. A header that
/// *is* present but isn't valid text is always an error, whatever the strictness — it asserts
/// something unreadable, which is not the same as asserting nothing.
fn optional_str<'a>(
    headers: &'a HeaderMap,
    lookup_name: &str,
    display_name: &str,
    strictness: Strictness,
) -> Result<Option<&'a str>, RpcError> {
    let Some(value) = headers.get(lookup_name) else {
        return if strictness.requires_headers() {
            Err(missing_header(display_name))
        } else {
            Ok(None)
        };
    };
    value
        .to_str()
        .map(Some)
        .map_err(|_| header_mismatch(format!("header `{display_name}` is not valid ASCII text")))
}

/// Validate `Mcp-Method` and, for `tools/call`/`resources/read`/`prompts/get` whose body actually
/// carries a `name`/`uri` to compare against, `Mcp-Name` — each only when the client sent it,
/// unless `strictness` is [`Strictness::Required`]. Called for every JSON-RPC *request* (never a
/// notification) other than the legacy-compat `initialize` stub.
pub(crate) fn check_method_and_name(
    headers: &HeaderMap,
    method: &str,
    params: &Value,
    strictness: Strictness,
) -> Result<(), RpcError> {
    if let Some(header_method) = optional_str(headers, HEADER_METHOD, "Mcp-Method", strictness)?
        && header_method != method
    {
        return Err(header_mismatch(format!(
            "header `Mcp-Method` is `{header_method}` but the request body's `method` is \
             `{method}`"
        )));
    }

    if matches!(method, "tools/call" | "resources/read" | "prompts/get")
        && let Some(body_name) = params
            .get("name")
            .or_else(|| params.get("uri"))
            .and_then(Value::as_str)
        && let Some(header_name) = optional_str(headers, HEADER_NAME, "Mcp-Name", strictness)?
    {
        let decoded = protocol::decode_header_value(header_name).map_err(header_mismatch)?;
        if decoded != body_name {
            return Err(header_mismatch(format!(
                "header `Mcp-Name` decodes to `{decoded}` but the request body's \
                 `name`/`uri` is `{body_name}`"
            )));
        }
    }
    Ok(())
}

/// Validate that `MCP-Protocol-Version`, when the client sent one, carries the same value as the
/// request's already-parsed `_meta.io.modelcontextprotocol/protocolVersion` (`meta_version`). An
/// absent header falls back to the body's own declaration — the spec's "assume a default version"
/// guidance, and the body is the authoritative copy anyway — unless `strictness` is
/// [`Strictness::Required`].
pub(crate) fn check_protocol_version(
    headers: &HeaderMap,
    meta_version: &str,
    strictness: Strictness,
) -> Result<(), RpcError> {
    if let Some(header_version) = optional_str(
        headers,
        protocol::HEADER_PROTOCOL_VERSION,
        "MCP-Protocol-Version",
        strictness,
    )? && header_version != meta_version
    {
        return Err(header_mismatch(format!(
            "header `MCP-Protocol-Version` is `{header_version}` but the request body's \
             `_meta.{}` is `{meta_version}`",
            protocol::META_PROTOCOL_VERSION
        )));
    }
    Ok(())
}

/// Validate every `x-mcp-header`-annotated parameter in a tool's `schema` against the matching
/// `Mcp-Param-{Name}` header on `headers`, comparing against `arguments` (the call's `arguments`
/// object). A present header must agree with the argument, and a header sent for an argument the
/// body doesn't carry is always a [`HeaderMismatch`] — it asserts a value nothing can be checked
/// against. A *missing* header for a present argument is only an error under
/// [`Strictness::Required`] (SEP-2243's client/server behavior table describes what a conforming
/// client sends; see this module's doc for why the server doesn't turn that into a hard failure by
/// default).
pub(crate) fn check_param_headers(
    headers: &HeaderMap,
    schema: &Value,
    arguments: &Value,
    strictness: Strictness,
) -> Result<(), RpcError> {
    for (path, name) in protocol::header_params(schema) {
        let header_key = format!("{HEADER_PARAM_PREFIX}{}", name.to_ascii_lowercase());
        let body_value = protocol::value_at_path(arguments, &path).filter(|v| !v.is_null());
        let dotted = path.join(".");

        match (headers.get(&header_key), body_value) {
            (None, None) => {}
            (None, Some(_)) if strictness.requires_headers() => {
                return Err(header_mismatch(format!(
                    "missing required header `Mcp-Param-{name}` for argument `{dotted}`"
                )));
            }
            (None, Some(_)) => {}
            (Some(_), None) => {
                return Err(header_mismatch(format!(
                    "header `Mcp-Param-{name}` was sent but the request body has no value for \
                     `{dotted}`"
                )));
            }
            (Some(raw), Some(value)) => {
                let raw = raw.to_str().map_err(|_| {
                    header_mismatch(format!("header `Mcp-Param-{name}` is not valid ASCII text"))
                })?;
                let decoded = protocol::decode_header_value(raw).map_err(header_mismatch)?;
                if !param_value_matches(&decoded, value) {
                    return Err(header_mismatch(format!(
                        "header `Mcp-Param-{name}` value `{decoded}` does not match the \
                         request body's value at `{dotted}`"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Whether a decoded header string matches a body value, per the Value Encoding rules'
/// numeric-aware comparison ("servers SHOULD compare the header value and the body value
/// numerically rather than as strings, e.g. `42.0` and `42` are considered equal").
fn param_value_matches(header_value: &str, body_value: &Value) -> bool {
    match body_value {
        Value::String(s) => header_value == s,
        Value::Bool(b) => header_value == if *b { "true" } else { "false" },
        Value::Number(n) => n
            .as_f64()
            .zip(header_value.parse::<f64>().ok())
            .is_some_and(|(body, header)| body == header),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(v).unwrap(),
            );
        }
        map
    }

    #[test]
    fn method_header_must_match_body_method() {
        let h = headers(&[("mcp-method", "tools/list")]);
        let err = check_method_and_name(&h, "tools/call", &json!({}), Strictness::WhenPresent)
            .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("tools/list"));
        assert!(err.message.contains("tools/call"));
    }

    #[test]
    fn missing_method_header_is_a_header_mismatch_only_when_required() {
        // A header that isn't there asserts nothing, so by default there is nothing to reject —
        // this is what made the endpoint unreachable from clients that don't implement SEP-2243.
        let h = headers(&[]);
        check_method_and_name(&h, "tools/list", &json!({}), Strictness::WhenPresent).unwrap();
        // A deployment that fronts the server with a header-aware gateway opts back in.
        let err =
            check_method_and_name(&h, "tools/list", &json!({}), Strictness::Required).unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Method"));
    }

    #[test]
    fn missing_name_header_is_a_header_mismatch_only_when_required() {
        // `Mcp-Name` follows the same rule as `Mcp-Method`, on the one method family that has a
        // body `name`/`uri` to compare it against.
        let h = headers(&[("mcp-method", "tools/call")]);
        let params = json!({ "name": "echo" });
        check_method_and_name(&h, "tools/call", &params, Strictness::WhenPresent).unwrap();
        let err =
            check_method_and_name(&h, "tools/call", &params, Strictness::Required).unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Name"));
    }

    #[test]
    fn missing_protocol_version_header_is_a_header_mismatch_only_when_required() {
        let h = headers(&[]);
        check_protocol_version(&h, protocol::PROTOCOL_VERSION[0], Strictness::WhenPresent).unwrap();
        let err = check_protocol_version(&h, protocol::PROTOCOL_VERSION[0], Strictness::Required)
            .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("MCP-Protocol-Version"));
    }

    #[test]
    fn a_present_protocol_version_header_disagreeing_with_meta_is_always_rejected() {
        // The security property the headers exist for survives the leniency: a *lying* header is
        // rejected under either strictness.
        let h = headers(&[("mcp-protocol-version", "2025-06-18")]);
        for strictness in [Strictness::WhenPresent, Strictness::Required] {
            let err =
                check_protocol_version(&h, protocol::PROTOCOL_VERSION[0], strictness).unwrap_err();
            assert_eq!(err.code, protocol::HEADER_MISMATCH);
        }
    }

    #[test]
    fn name_header_decodes_the_base64_sentinel_before_comparing() {
        let encoded = protocol::encode_header_value("caf\u{e9}"); // non-ASCII forces Base64
        let h = headers(&[("mcp-method", "tools/call"), ("mcp-name", &encoded)]);
        check_method_and_name(
            &h,
            "tools/call",
            &json!({ "name": "caf\u{e9}" }),
            Strictness::WhenPresent,
        )
        .unwrap();
    }

    #[test]
    fn param_header_matches_a_string_argument() {
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" } } });
        let h = headers(&[("mcp-param-region", "us-west1")]);
        check_param_headers(
            &h,
            &schema,
            &json!({ "region": "us-west1" }),
            Strictness::WhenPresent,
        )
        .unwrap();
    }

    #[test]
    fn param_header_mismatch_is_rejected() {
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" } } });
        let h = headers(&[("mcp-param-region", "us-east1")]);
        let err = check_param_headers(
            &h,
            &schema,
            &json!({ "region": "us-west1" }),
            Strictness::WhenPresent,
        )
        .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
    }

    #[test]
    fn param_header_required_for_a_present_argument_only_when_required() {
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" } } });
        let args = json!({ "region": "us-west1" });
        // Default: the client simply didn't make the assertion — the call proceeds.
        check_param_headers(&HeaderMap::new(), &schema, &args, Strictness::WhenPresent).unwrap();
        let err = check_param_headers(&HeaderMap::new(), &schema, &args, Strictness::Required)
            .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Param-Region"));
    }

    #[test]
    fn param_header_omitted_when_argument_is_null_or_absent() {
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" } } });
        check_param_headers(
            &HeaderMap::new(),
            &schema,
            &json!({}),
            Strictness::WhenPresent,
        )
        .unwrap();
        check_param_headers(
            &HeaderMap::new(),
            &schema,
            &json!({ "region": null }),
            Strictness::WhenPresent,
        )
        .unwrap();
    }

    #[test]
    fn param_header_present_but_argument_absent_is_rejected() {
        // The `(Some(_), None)` arm: a header sent for an argument the body simply doesn't have.
        // Not one of the spec's Custom-Headers table rows verbatim (that table only spells out
        // the client's obligation to omit the header here — "Client MUST omit the header"), but
        // treating it as a mismatch follows directly from the general Server Validation rule
        // ("servers MUST reject requests where the values specified in the headers do not match
        // the corresponding values in the request body") — there is no body value for the header
        // to match, so a header present anyway can't be validated as agreeing with anything.
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" } } });
        let h = headers(&[("mcp-param-region", "us-west1")]);
        let err =
            check_param_headers(&h, &schema, &json!({}), Strictness::WhenPresent).unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Param-Region"));
    }

    #[test]
    fn param_header_present_but_argument_null_is_rejected() {
        // Same arm, reached via an explicit `null` rather than a wholly absent key.
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" } } });
        let h = headers(&[("mcp-param-region", "us-west1")]);
        let err = check_param_headers(
            &h,
            &schema,
            &json!({ "region": null }),
            Strictness::WhenPresent,
        )
        .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Param-Region"));
    }

    #[test]
    fn param_header_numeric_comparison_ignores_float_formatting() {
        // Pins the f64-based comparison, not just string equality: the header is the integer
        // literal `"42"` but the body value is the float `42.0` — `header_value == n.to_string()`
        // would fail this (`"42" != "42.0"`), so only the numeric-aware comparison the spec's
        // Server Validation note calls for ("42.0 and 42 are considered equal") passes it.
        let schema = json!({ "type": "object", "properties": {
            "count": { "type": "integer", "x-mcp-header": "Count" } } });
        let h = headers(&[("mcp-param-count", "42")]);
        check_param_headers(
            &h,
            &schema,
            &json!({ "count": 42.0 }),
            Strictness::WhenPresent,
        )
        .unwrap();
    }

    #[test]
    fn param_header_numeric_mismatch_is_rejected() {
        let schema = json!({ "type": "object", "properties": {
            "count": { "type": "integer", "x-mcp-header": "Count" } } });
        let h = headers(&[("mcp-param-count", "41")]);
        let err = check_param_headers(
            &h,
            &schema,
            &json!({ "count": 42 }),
            Strictness::WhenPresent,
        )
        .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Param-Count"));
    }

    #[test]
    fn param_header_boolean_mismatch_is_rejected() {
        let schema = json!({ "type": "object", "properties": {
            "enabled": { "type": "boolean", "x-mcp-header": "Enabled" } } });
        let h = headers(&[("mcp-param-enabled", "false")]);
        let err = check_param_headers(
            &h,
            &schema,
            &json!({ "enabled": true }),
            Strictness::WhenPresent,
        )
        .unwrap_err();
        assert_eq!(err.code, protocol::HEADER_MISMATCH);
        assert!(err.message.contains("Mcp-Param-Enabled"));
    }

    #[test]
    fn param_header_boolean_match_succeeds() {
        let schema = json!({ "type": "object", "properties": {
            "enabled": { "type": "boolean", "x-mcp-header": "Enabled" } } });
        let h = headers(&[("mcp-param-enabled", "true")]);
        check_param_headers(
            &h,
            &schema,
            &json!({ "enabled": true }),
            Strictness::WhenPresent,
        )
        .unwrap();
    }
}
