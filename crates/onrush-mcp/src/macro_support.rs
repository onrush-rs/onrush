//! Internal helpers the `#[mcp_tool]` macro's generated code calls.
//!
//! Not part of the public API — the paths here are an implementation detail of the macro and
//! may change. They live in `onrush-mcp` (not the proc-macro crate) so the generated code can
//! reuse the real `serde_json` / error machinery without the user's crate needing to depend on
//! `serde_json` directly.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::str::FromStr;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::protocol::ToolResult;
use crate::resource::ResourceContents;
use crate::rpc::RpcError;

/// Extract a **required** argument from the call's `arguments` object, deserializing it into
/// `T`. A missing key or a value of the wrong shape is a JSON-RPC `-32602` (invalid params).
pub fn require_arg<T: DeserializeOwned>(args: &Value, name: &str) -> Result<T, RpcError> {
    match args.get(name) {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| RpcError::invalid_params(format!("invalid argument `{name}`: {e}"))),
        None => Err(RpcError::invalid_params(format!(
            "missing required argument `{name}`"
        ))),
    }
}

/// Extract an **optional** argument: an absent key or an explicit `null` yields `None`; any
/// other value is deserialized into `Some(T)` (a wrong shape is still a `-32602`).
pub fn optional_arg<T: DeserializeOwned>(args: &Value, name: &str) -> Result<Option<T>, RpcError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|e| RpcError::invalid_params(format!("invalid argument `{name}`: {e}"))),
    }
}

/// [`require_arg`] for `#[mcp_tool]`: a bad argument is a **tool execution error** (an
/// `isError: true` result over HTTP 200), not a JSON-RPC `-32602`, so the model sees the
/// message and can correct the call. An explicit `null` counts as missing.
pub fn tool_arg<T: DeserializeOwned>(args: &Value, name: &str) -> Result<T, ToolResult> {
    match args.get(name) {
        None | Some(Value::Null) => Err(ToolResult::error(format!(
            "missing required argument `{name}`"
        ))),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| ToolResult::error(format!("invalid argument `{name}`: {e}"))),
    }
}

/// [`optional_arg`] for `#[mcp_tool]`: absent or `null` is `None`; a wrong shape is a tool
/// execution error (see [`tool_arg`]).
pub fn tool_optional_arg<T: DeserializeOwned>(
    args: &Value,
    name: &str,
) -> Result<Option<T>, ToolResult> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|e| ToolResult::error(format!("invalid argument `{name}`: {e}"))),
    }
}

/// Attach a `description` to a property's schema fragment (a `///` doc or `#[arg(description)]`).
///
/// The parameter or field being described is the closer context, so its description replaces
/// any the type's own schema carried. A non-object fragment (a
/// boolean schema from a hand-written impl) is returned unchanged.
pub fn described(mut schema: Value, description: &str) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    schema
}

/// Widen `schema` to also accept `null`: `{"anyOf": [schema, {"type": "null"}]}`. The empty
/// schema (`{}`, "anything") already admits `null` and is returned unchanged, as is a schema
/// that is already nullable. Used for `Option<T>` in an *output* schema, where `None`
/// serializes to `null`.
pub fn nullable(schema: Value) -> Value {
    if schema == json!({}) {
        return schema;
    }
    if let Some(any) = schema.get("anyOf").and_then(Value::as_array)
        && any.iter().any(|s| s == &json!({ "type": "null" }))
    {
        return schema;
    }
    json!({ "anyOf": [schema, { "type": "null" }] })
}

/// Assemble a tool's object input schema from its `(name, type-schema, required)` arguments,
/// in declared order.
pub fn object_schema(args: Vec<(&'static str, Value, bool)>) -> Value {
    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    for (name, schema, is_required) in args {
        properties.insert(name.to_string(), schema);
        if is_required {
            required.push(Value::String(name.to_string()));
        }
    }
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": Value::Array(required),
    })
}

/// Merge a `#[serde(flatten)]` field's own object schema into the parent's assembled schema —
/// `#[derive(ArgSchema)]`'s generated code calls this once per flattened field, in field order.
///
/// serde's `flatten` merges the flattened value's keys into the *same* JSON object rather than
/// nesting them under the field's name, so the schema has to do the same thing or it would
/// describe a shape (`{"extra": {...}}`) the deserializer doesn't actually require
/// (`{...}` merged straight in) — exactly the disagreement-between-schema-and-reality this
/// derive exists to rule out.
///
/// On a name collision the **parent's property wins**, because that is serde's precedence: the
/// parent's own fields consume their keys first, and the flattened child deserializes from
/// whatever is left. Merging the other way would emit a schema instructing the client to send
/// exactly the payload the deserializer rejects. A shadowed child key that the child *requires*
/// is worse than a precedence question — the child can never see that key at all, so no payload
/// deserializes; that is an authoring bug no schema can describe, and it is reported with a
/// `tracing::warn!` (once, at registration — the same report-and-keep-serving policy as
/// [`crate::schema::check_dos_bounds`]) rather than a panic.
///
/// `flattened` is expected to itself be an object schema — the shape [`object_schema`] always
/// produces, so anything built by `#[derive(ArgSchema)]` qualifies. The one property-less object
/// schema that is *not* an error is a string-keyed map (`HashMap<String, V>`, serde's catch-all
/// for "every remaining key"): it contributes no named properties by design, and its member
/// schema becomes the parent's `additionalProperties`. A hand-written
/// `impl ArgSchema` returning a non-object shape (an `anyOf`, say) cannot be merged into a flat
/// `properties`/`required` object at all, so its keys are dropped — loudly, via `tracing::warn!`,
/// because the resulting schema under-describes what the deserializer requires and the author
/// should hand-write the parent's schema too.
pub fn merge_flattened(schema: &mut Value, flattened: Value) {
    let Some(props) = flattened.get("properties").and_then(Value::as_object) else {
        if flattened.get("type") == Some(&Value::String("object".to_string())) {
            // The serde catch-all: `#[serde(flatten)] rest: HashMap<String, V>`. There are no
            // named keys to merge — the field's whole job is to absorb whatever else arrives —
            // so this is correct rather than broken, and warning about it would be noise. What
            // the member type constrains does carry over: the map's `additionalProperties` is
            // exactly the parent's "and any other key looks like this".
            if let (Some(members), Some(target)) = (
                flattened.get("additionalProperties"),
                schema.as_object_mut(),
            ) {
                target.insert("additionalProperties".to_string(), members.clone());
            }
            return;
        }
        tracing::warn!(
            "#[serde(flatten)] target's arg_schema() has no `properties` object — its keys \
             cannot be merged and are missing from the parent's schema; hand-write the parent's \
             `impl ArgSchema` instead"
        );
        return;
    };
    let flattened_required: Vec<&str> = flattened
        .get("required")
        .and_then(Value::as_array)
        .map(|req| req.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if let Some(target) = schema["properties"].as_object_mut() {
        for (key, prop) in props {
            if target.contains_key(key) {
                // Parent wins (serde's precedence). If the child *required* this key, the
                // child can never see it — the struct rejects every payload.
                if flattened_required.contains(&key.as_str()) {
                    tracing::warn!(
                        %key,
                        "#[serde(flatten)] child requires a key the parent's own field already \
                         consumes — no payload can deserialize; rename one of the fields"
                    );
                }
            } else {
                target.insert(key.clone(), prop.clone());
            }
        }
    }
    if let Some(target) = schema["required"].as_array_mut() {
        for key in flattened_required {
            // Deduped: JSON Schema 2020-12 requires `required` entries to be unique.
            if !target.iter().any(|v| v.as_str() == Some(key)) {
                target.push(Value::String(key.to_string()));
            }
        }
    }
}

/// Convert a tool function's `Result<T, Error>` into a [`ToolResult`]: `Ok` serializes to a
/// JSON result; `Err` becomes a tool error whose message respects the public/internal split
/// (see [`tool_error_text`]) so raw internals never reach the caller. A tool *execution*
/// failure is a normal result with `isError: true`, never a JSON-RPC error.
pub fn tool_result_from<T: Serialize>(result: Result<T, onrush_core::Error>) -> ToolResult {
    tool_result_named("mcp_tool", result)
}

/// [`tool_result_from`] that knows the tool's `name`, so a non-public failure is logged
/// against it.
pub fn tool_result_named<T: Serialize>(
    tool: &str,
    result: Result<T, onrush_core::Error>,
) -> ToolResult {
    match result {
        Ok(value) => match serde_json::to_value(&value) {
            Ok(json) => ToolResult::json(json),
            Err(_) => ToolResult::error(SERIALIZE_FAILED_TEXT),
        },
        Err(e) => tool_error_result(tool, &e),
    }
}

/// The text of a tool error that hides an internal error. The idempotency check reads it: the
/// error can come after a write committed (ADR 0032).
pub(crate) const INTERNAL_ERROR_TEXT: &str = "internal error";
/// The text of a tool error when the result of a finished tool failed to serialize.
pub(crate) const SERIALIZE_FAILED_TEXT: &str = "failed to serialize tool result";

/// Whether a tool error result hides a server error, so the work may have committed.
pub(crate) fn hides_server_error(result: &ToolResult) -> bool {
    result.is_error
        && result.content.iter().any(|c| match c {
            crate::protocol::Content::Text { text } => {
                text == INTERNAL_ERROR_TEXT || text == SERIALIZE_FAILED_TEXT
            }
        })
}

/// Render an [`onrush_core::Error`] for a tool result: a **public** error keeps its message; a
/// non-public (internal) one — which may carry raw driver/DB text — is reduced to a generic
/// string so detail never leaks to an MCP client. A validation failure lists the failing
/// fields (`validation failed: title can't be blank`) so the caller can fix them.
pub fn tool_error_text(e: &onrush_core::Error) -> String {
    match e {
        onrush_core::Error::Validation(errs) if !errs.is_empty() => {
            format!("validation failed: {errs}")
        }
        _ if e.is_public() => e.to_string(),
        _ => INTERNAL_ERROR_TEXT.to_string(),
    }
}

/// The full tool-error result for `e`: [`tool_error_text`] as the message, plus
/// `structuredContent: {"errors": {field: [messages]}}` for a validation failure. A
/// non-public error is logged (the client only sees "internal error", so this is the
/// operator's only record of it).
pub fn tool_error_result(tool: &str, e: &onrush_core::Error) -> ToolResult {
    if !e.is_public() {
        tracing::error!(tool, error = %e, "mcp tool failed with an internal error");
    }
    let text = tool_error_text(e);
    match e {
        onrush_core::Error::Validation(errs) if !errs.is_empty() => {
            ToolResult::error_with(text, json!({ "errors": errs }))
        }
        _ => ToolResult::error(text),
    }
}

/// Extract a URI-template variable (a captured string) and parse it into `T` — used by
/// `#[mcp_resource]` for templated URIs like `post://{id}`. A missing or unparseable variable
/// is a JSON-RPC `-32602`.
pub fn path_var<T>(vars: &BTreeMap<String, String>, name: &str) -> Result<T, RpcError>
where
    T: FromStr,
    T::Err: Display,
{
    let raw = vars
        .get(name)
        .ok_or_else(|| RpcError::invalid_params(format!("missing path variable `{name}`")))?;
    raw.parse::<T>()
        .map_err(|e| RpcError::invalid_params(format!("invalid path variable `{name}`: {e}")))
}

/// Convert a resource function's `Result<String, Error>` into [`ResourceContents`] for the
/// matched `uri`. An error becomes a JSON-RPC error with the public/internal split applied —
/// **except** [`onrush_core::Error::NotFound`], which becomes [`RpcError::not_found`] (`-32602`,
/// per the MCP spec's Resources page) rather than the generic internal-error fallback: a
/// `#[mcp_resource]` handler that does `repo.fetch(id).await?.ok_or_else(Error::not_found)?` (or
/// `fetch_or_404`) gets the spec-mandated code for free, with no special-casing needed at the
/// call site.
pub fn resource_contents_from(
    result: Result<String, onrush_core::Error>,
    uri: String,
    mime_type: Option<String>,
) -> Result<ResourceContents, RpcError> {
    match result {
        Ok(text) => Ok(ResourceContents {
            uri,
            mime_type,
            text,
        }),
        Err(e @ onrush_core::Error::NotFound(_)) => Err(RpcError::not_found(tool_error_text(&e))),
        Err(e) => Err(RpcError::new(
            crate::rpc::INTERNAL_ERROR,
            tool_error_text(&e),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_and_optional_extract_typed_values() {
        let args = json!({ "query": "hi", "limit": 5 });
        assert_eq!(require_arg::<String>(&args, "query").unwrap(), "hi");
        assert_eq!(optional_arg::<u32>(&args, "limit").unwrap(), Some(5));
        assert_eq!(optional_arg::<u32>(&args, "absent").unwrap(), None);

        // A missing required arg and a wrong-typed arg are both -32602.
        assert_eq!(
            require_arg::<String>(&args, "absent").unwrap_err().code,
            crate::rpc::INVALID_PARAMS
        );
        assert_eq!(
            require_arg::<u32>(&args, "query").unwrap_err().code,
            crate::rpc::INVALID_PARAMS
        );
    }

    #[test]
    fn object_schema_collects_properties_and_required() {
        let schema = object_schema(vec![
            ("query", json!({ "type": "string" }), true),
            ("limit", json!({ "type": "integer" }), false),
        ]);
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["query"]["type"], "string");
        assert_eq!(schema["properties"]["limit"]["type"], "integer");
        assert_eq!(schema["required"], json!(["query"]));
    }

    #[test]
    fn merge_flattened_parent_wins_and_required_stays_unique() {
        // serde's precedence: the parent's own field consumes its key first. The child's
        // colliding property must NOT overwrite the parent's, and `required` must stay unique
        // (JSON Schema 2020-12) — the original merge got both wrong, inverting the schema.
        let mut schema = object_schema(vec![("id", json!({ "type": "string" }), true)]);
        merge_flattened(
            &mut schema,
            object_schema(vec![
                ("id", json!({ "type": "integer" }), true),
                ("extra", json!({ "type": "boolean" }), true),
            ]),
        );
        assert_eq!(schema["properties"]["id"]["type"], "string");
        assert_eq!(schema["properties"]["extra"]["type"], "boolean");
        assert_eq!(schema["required"], json!(["id", "extra"]));
    }

    #[test]
    fn merge_flattened_takes_a_catch_all_maps_member_schema_as_additional_properties() {
        // `#[serde(flatten)] rest: HashMap<String, i64>` — no named keys, but every *other*
        // key the payload carries has to be an integer, and the parent's schema should say so.
        let mut schema = object_schema(vec![("id", json!({ "type": "string" }), true)]);
        merge_flattened(
            &mut schema,
            json!({ "type": "object", "additionalProperties": { "type": "integer" } }),
        );
        assert_eq!(schema["properties"]["id"]["type"], "string");
        assert_eq!(schema["required"], json!(["id"]));
        assert_eq!(schema["additionalProperties"], json!({ "type": "integer" }));

        // The untyped catch-all (`HashMap<String, Value>`) constrains nothing, so it adds
        // nothing — and in particular does not narrow the parent.
        let mut schema = object_schema(vec![("id", json!({ "type": "string" }), true)]);
        let before = schema.clone();
        merge_flattened(&mut schema, json!({ "type": "object" }));
        assert_eq!(schema, before);
    }

    #[test]
    fn merge_flattened_ignores_a_non_object_flatten_target() {
        // A hand-written `impl ArgSchema` may return a non-object shape (`anyOf`, …). Nothing
        // mergeable there — the parent's schema must survive untouched (a warn is emitted, but
        // never a panic or a mangled schema).
        let mut schema = object_schema(vec![("id", json!({ "type": "string" }), true)]);
        let before = schema.clone();
        merge_flattened(&mut schema, json!({ "anyOf": [{ "type": "string" }] }));
        assert_eq!(schema, before);
    }

    #[test]
    fn tool_result_from_serializes_ok_and_redacts_internal_err() {
        let ok = tool_result_from::<Vec<i64>>(Ok(vec![1, 2]));
        assert!(!ok.is_error);

        // A public error keeps its message; an internal one is redacted.
        let public = tool_result_from::<()>(Err(onrush_core::Error::bad_request("nope")));
        let v = serde_json::to_value(&public).unwrap();
        assert_eq!(v["isError"], true);
        assert!(
            v["content"][0]["text"].as_str().unwrap().contains("nope"),
            "public error message should be preserved: {v}"
        );

        let internal = tool_result_from::<()>(Err(onrush_core::Error::internal("secret detail")));
        let v = serde_json::to_value(&internal).unwrap();
        assert_eq!(v["isError"], true);
        assert_eq!(v["content"][0]["text"], "internal error");
    }

    #[test]
    fn resource_contents_from_maps_not_found_to_invalid_params() {
        // The spec MUST: a resource whose underlying object doesn't exist is -32602, never
        // -32603 — a client must be able to tell "not there" from "server broke".
        let missing = resource_contents_from(
            Err(onrush_core::Error::not_found("no such post `999`")),
            "post://999".to_string(),
            None,
        )
        .unwrap_err();
        assert_eq!(missing.code, crate::rpc::INVALID_PARAMS);
        assert!(missing.message.contains("no such post"));

        // A genuine internal failure still comes back as -32603, and its detail is redacted —
        // collapsing both cases onto -32602 would be just as wrong as the original bug.
        let broken = resource_contents_from(
            Err(onrush_core::Error::internal("db connection reset")),
            "post://1".to_string(),
            None,
        )
        .unwrap_err();
        assert_eq!(broken.code, crate::rpc::INTERNAL_ERROR);
        assert_eq!(broken.message, "internal error");
    }
}
