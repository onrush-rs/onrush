//! [`ArgSchema`] — the JSON Schema a tool/prompt argument type advertises.
//!
//! The `#[mcp_tool]` macro builds a tool's `inputSchema` by asking each parameter type for
//! its schema fragment through this trait, then assembling them into an object schema
//! (`object_schema` in [`crate::macro_support`]). It's deliberately small — primitives,
//! `Vec`, `Option`, the string-keyed maps, and a raw `Value` escape hatch — matching how the
//! rest of onrush
//! hand-builds JSON Schema from field constraints rather than pulling in a schema-derive
//! dependency. Nullability is expressed by the *macro* (a non-`Option` parameter is
//! `required`), so `Option<T>` just forwards to `T`'s schema here.
//!
//! Implement it for a custom argument type to use that type as a `#[mcp_tool]` parameter — the
//! trait's `-> Value` return is unconstrained, so any JSON Schema 2020-12 keyword (`anyOf`,
//! `$ref`, `pattern`, …) is fair game; see [`check_dos_bounds`] for the one thing onrush asks of
//! it regardless. For a struct with named fields, `#[derive(ArgSchema)]`
//! (`onrush_macros::derive_arg_schema`) writes the impl for you, reusing `#[mcp_tool]`'s own
//! required/optional rule field-by-field — hand-writing one is the fallback for anything a
//! struct can't express (an enum, a non-object shape, …).

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, json};

/// Re-exported so `#[derive(ArgSchema)]`'s generated `impl` can name its return type as
/// `onrush_mcp::schema::Value` without requiring every deriving crate to add `serde_json` as a
/// direct dependency just to spell it out — the same reasoning `crate::macro_support`'s doc
/// comment gives for keeping *its* JSON machinery here rather than in the proc-macro crate.
pub use serde_json::Value;

/// A type that can describe itself as a JSON Schema fragment for an MCP tool argument.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be an MCP tool argument — it has no JSON Schema fragment",
    note = "argument types must implement `ArgSchema`: `String`, `bool`, the integer and float \
            primitives, `Vec<T>`, `Option<T>`, the string-keyed maps \
            (`serde_json::Map<String, Value>`, `HashMap<String, V>`, `BTreeMap<String, V>`), \
            and raw `serde_json::Value` are built in; a \
            struct with named fields gets one from `#[derive(ArgSchema)]`; anything else, \
            `impl ArgSchema for YourType` (return its schema from `arg_schema()`) and make it \
            `serde::Deserialize` so the value can be extracted"
)]
pub trait ArgSchema {
    /// The JSON Schema (draft 2020-12) fragment for this type, e.g. `{ "type": "string" }`.
    fn arg_schema() -> Value;

    /// The JSON Schema for this type as a tool's *result* (`outputSchema`), used by
    /// `#[mcp_tool(output_schema)]`. Defaults to [`arg_schema`](Self::arg_schema); override it
    /// when the type serializes differently from how it deserializes. A `None` serializes to
    /// `null`, a `skip_serializing_if` field is absent: the derive, `Vec`, `Option` and the
    /// maps all describe the *serialized* shape here, so a result always conforms to it.
    fn output_schema() -> Value {
        <Self as ArgSchema>::arg_schema()
    }
}

/// Implement [`ArgSchema`] for a primitive that maps to a single JSON Schema `type`.
macro_rules! primitive_schema {
    ($($t:ty => $json_type:literal),* $(,)?) => {
        $(
            impl ArgSchema for $t {
                fn arg_schema() -> Value {
                    json!({ "type": $json_type })
                }
            }
        )*
    };
}

primitive_schema! {
    String => "string",
    bool => "boolean",
    i8 => "integer", i16 => "integer", i32 => "integer", i64 => "integer", isize => "integer",
    u8 => "integer", u16 => "integer", u32 => "integer", u64 => "integer", usize => "integer",
    f32 => "number", f64 => "number",
}

/// A [`Uuid`](onrush_core::uuid::Uuid) argument is a string with the `uuid` format; it
/// deserializes from any form `Uuid::from_str` accepts, so a `#[mcp_tool] fn get(id: Uuid)`
/// tool or a `#[mcp_resource]` template variable can take a uuid-keyed record's id.
///
/// A `{id}-{slug}` URI template cuts a hyphenated uuid short at its first hyphen, so
/// give a uuid its own path segment (`post://{id}`), or put it last.
impl ArgSchema for onrush_core::uuid::Uuid {
    fn arg_schema() -> Value {
        json!({ "type": "string", "format": "uuid" })
    }
}

/// A list maps to a JSON `array` whose items carry the element type's schema.
impl<T: ArgSchema> ArgSchema for Vec<T> {
    fn arg_schema() -> Value {
        json!({ "type": "array", "items": <T as ArgSchema>::arg_schema() })
    }

    fn output_schema() -> Value {
        json!({ "type": "array", "items": <T as ArgSchema>::output_schema() })
    }
}

/// `Option<T>` has the same shape as `T`; whether the argument is *required* is decided by
/// the macro (a non-`Option` parameter is required), not here.
impl<T: ArgSchema> ArgSchema for Option<T> {
    fn arg_schema() -> Value {
        <T as ArgSchema>::arg_schema()
    }

    /// As a result, `None` serializes to `null`, so the schema admits it
    /// (see [`nullable`](crate::macro_support::nullable)).
    fn output_schema() -> Value {
        crate::macro_support::nullable(<T as ArgSchema>::output_schema())
    }
}

/// A JSON *object* with unconstrained members — `{"type": "object"}`.
///
/// This is the spelling for a genuinely free-form object argument (a webhook payload, a filter
/// document, an opaque settings map): `serde_json::Map<String, Value>` deserializes from any
/// JSON object and nothing else, and its schema says exactly that. Reach for it instead of a
/// bare [`Value`], whose `{}` leaves a client no `"type"` to read and so invites the
/// serialize-the-argument-as-a-string failure of issue #172 (see the [`Value`] impl below).
///
/// No `additionalProperties` is emitted: absent, it defaults to `true` in JSON Schema, which is
/// what "any members" means — spelling it out would only add a keyword some older validators
/// read differently.
impl ArgSchema for Map<String, Value> {
    fn arg_schema() -> Value {
        json!({ "type": "object" })
    }
}

/// A string-keyed map is a JSON object whose *members* all share the value type's schema.
///
/// JSON object keys are always strings, so only `String` keys can round-trip; a map keyed by
/// anything else has no JSON object encoding and deliberately gets no impl. `additionalProperties`
/// carries the value schema — for `HashMap<String, Value>` that is [`Value`]'s `{}`, i.e. "any
/// member value", so it is left off entirely rather than emitted as a no-op keyword.
///
/// `S` is generic so a map with a non-default hasher still qualifies.
impl<V: ArgSchema, S> ArgSchema for HashMap<String, V, S> {
    fn arg_schema() -> Value {
        map_schema(<V as ArgSchema>::arg_schema())
    }

    fn output_schema() -> Value {
        map_schema(<V as ArgSchema>::output_schema())
    }
}

/// The ordered twin of the [`HashMap`] impl — same JSON object shape; the ordering is a Rust-side
/// property with nothing to say in a schema.
impl<V: ArgSchema> ArgSchema for BTreeMap<String, V> {
    fn arg_schema() -> Value {
        map_schema(<V as ArgSchema>::arg_schema())
    }

    fn output_schema() -> Value {
        map_schema(<V as ArgSchema>::output_schema())
    }
}

/// `{"type": "object"}` plus an `additionalProperties` describing the members — omitted when the
/// value schema is the empty one, since "any value" is already `additionalProperties`' default.
fn map_schema(value_schema: Value) -> Value {
    if value_schema == json!({}) {
        json!({ "type": "object" })
    } else {
        json!({ "type": "object", "additionalProperties": value_schema })
    }
}

/// A raw JSON value accepts anything (the empty schema).
///
/// Honest, and nearly always the wrong choice for an object argument (issue #172): `{}` gives a
/// client no signal that a *structured* value is wanted, so it may serialize the argument as a
/// string — which then fails the server's own `from_value` on every call, not just sometimes.
/// `#[derive(ArgSchema)]` on the real parameter type is almost always what was meant instead;
/// for an argument that really is a free-form *object*, [`Map<String, Value>`] says so
/// (`{"type": "object"}`) while accepting just as much.
///
/// A *compile-time* warning on a bare `Value` parameter is not possible on stable Rust
/// (`proc_macro::Diagnostic::span_warning` needs nightly, and the `#[deprecated]`-marker
/// workaround would force every legitimate `Value` parameter — a webhook payload, an opaque
/// passthrough blob — to carry a permanent `#[allow]`). So the warning fires at *registration*
/// instead: [`ToolDef::from_handler`](crate::tool::ToolDef::from_handler) emits a
/// `tracing::warn!` at boot for any parameter whose schema is `{}`, naming the tool and the
/// parameter, silenceable by log filter when the empty schema is intentional.
impl ArgSchema for Value {
    fn arg_schema() -> Value {
        json!({})
    }
}

/// The maximum nesting depth [`check_dos_bounds`] allows through a schema's composition/nesting
/// keywords before rejecting it.
const MAX_SCHEMA_DEPTH: usize = 64;

/// The maximum total number of subschema nodes [`check_dos_bounds`] allows across a whole
/// schema before rejecting it.
const MAX_SCHEMA_NODES: usize = 2_000;

/// The keys under which a schema *object* nests one nested schema *value* each.
///
/// `items` is deliberately **not** listed here — draft-07-compatible schemas may give it either
/// a single subschema *or* an array of subschemas (the tuple-validation form), so it gets its
/// own dual-shape handling in [`walk`] instead of going through this single-shape loop.
const NESTED_SCHEMA_KEYS: &[&str] = &[
    "additionalProperties",
    "additionalItems",
    "unevaluatedItems",
    "unevaluatedProperties",
    "contains",
    "propertyNames",
    "contentSchema",
    "not",
    "if",
    "then",
    "else",
];

/// The keys under which a schema object nests a `{name: subschema}` map.
const NESTED_SCHEMA_MAPS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

/// The keys under which a schema object nests a `[subschema, ...]` array — JSON Schema 2020-12's
/// composition keywords.
const NESTED_SCHEMA_ARRAYS: &[&str] = &["anyOf", "oneOf", "allOf", "prefixItems"];

/// SEP-2106's denial-of-service guard for a JSON Schema fragment (`inputSchema`/`outputSchema`/
/// an elicitation `requestedSchema`): bounds on nesting depth and total subschema count, applied
/// across every composition and nesting keyword JSON Schema 2020-12 defines. Loosening
/// `inputSchema`/`outputSchema` to allow *any* 2020-12 keyword (SEP-2106) means a schema may now
/// legally contain `anyOf`/`oneOf`/`allOf`/`if`-`then`-`else`/`$defs` — "expressive schemas
/// \[that\] can be expensive to validate," per the spec's own words, which recommends exactly
/// these two bounds ("a maximum schema depth, a cap on the total number of subschemas") "to
/// prevent a malicious schema from acting as a Denial-of-Service vector against the validator."
/// See <https://modelcontextprotocol.io/specification/2026-07-28/basic/index#composition-keyword-resource-use>.
///
/// `root` labels every reported path with where the schema actually lives on the wire — pass
/// `"inputSchema"`, `"outputSchema"`, or `"requestedSchema"` at each call site rather than
/// guessing here, since this one function backs all three.
///
/// Returns `Err` naming which bound was exceeded and where (a `/`-joined JSON Pointer-ish path
/// rooted at `root`) the moment either bound is crossed — never partially walks a schema past
/// that point, so a pathological schema can't cost more than `MAX_SCHEMA_NODES` node visits
/// regardless of how much larger it claims to be.
///
/// **This never follows `$ref`.** onrush has no JSON Schema *validator* that resolves `$ref` at
/// all — schemas are wire-format descriptions, never evaluated against instance data — so the
/// spec's companion `$ref` rule ("MUST NOT automatically dereference … a network URI") is
/// satisfied by construction rather than by a check here: there is no dereferencing code path to
/// guard.
pub fn check_dos_bounds(schema: &Value, root: &str) -> Result<(), String> {
    let mut nodes = 0usize;
    walk(schema, 0, root, &mut nodes)
}

fn walk(node: &Value, depth: usize, path: &str, nodes: &mut usize) -> Result<(), String> {
    *nodes += 1;
    if *nodes > MAX_SCHEMA_NODES {
        return Err(format!(
            "schema has more than {MAX_SCHEMA_NODES} subschema nodes (hit the limit at \
             `{path}`) — likely a runaway composition (`anyOf`/`oneOf`/`allOf`/`$defs`) rather \
             than a real input shape; simplify it (SEP-2106 denial-of-service bound: \
             https://modelcontextprotocol.io/specification/2026-07-28/basic/index#composition-keyword-resource-use)"
        ));
    }
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "schema nests more than {MAX_SCHEMA_DEPTH} levels deep at `{path}` — simplify it \
             (SEP-2106 denial-of-service bound: \
             https://modelcontextprotocol.io/specification/2026-07-28/basic/index#composition-keyword-resource-use)"
        ));
    }
    let Some(obj) = node.as_object() else {
        return Ok(());
    };
    // `items` is dual-shaped: JSON Schema 2020-12 proper takes a single subschema, but the
    // draft-07-compatible tuple form takes an array of per-position subschemas — either shape
    // must be walked, or the array form escapes both the depth and node-count bounds entirely
    // (`as_object()` on a `Value::Array` fails, so a plain `NESTED_SCHEMA_KEYS` entry would
    // silently stop descending).
    match obj.get("items") {
        Some(Value::Array(items)) => {
            for (i, sub) in items.iter().enumerate() {
                walk(sub, depth + 1, &format!("{path}/items/{i}"), nodes)?;
            }
        }
        Some(sub) => walk(sub, depth + 1, &format!("{path}/items"), nodes)?,
        None => {}
    }
    for key in NESTED_SCHEMA_KEYS {
        if let Some(sub) = obj.get(*key) {
            walk(sub, depth + 1, &format!("{path}/{key}"), nodes)?;
        }
    }
    for key in NESTED_SCHEMA_MAPS {
        if let Some(Value::Object(map)) = obj.get(*key) {
            for (name, sub) in map {
                walk(sub, depth + 1, &format!("{path}/{key}/{name}"), nodes)?;
            }
        }
    }
    for key in NESTED_SCHEMA_ARRAYS {
        if let Some(Value::Array(items)) = obj.get(*key) {
            for (i, sub) in items.iter().enumerate() {
                walk(sub, depth + 1, &format!("{path}/{key}/{i}"), nodes)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitives_map_to_json_types() {
        assert_eq!(String::arg_schema(), json!({ "type": "string" }));
        assert_eq!(i64::arg_schema(), json!({ "type": "integer" }));
        assert_eq!(u32::arg_schema(), json!({ "type": "integer" }));
        assert_eq!(f64::arg_schema(), json!({ "type": "number" }));
        assert_eq!(bool::arg_schema(), json!({ "type": "boolean" }));
    }

    #[test]
    fn vec_is_an_array_of_the_element_schema() {
        assert_eq!(
            Vec::<String>::arg_schema(),
            json!({ "type": "array", "items": { "type": "string" } })
        );
    }

    #[test]
    fn option_forwards_to_inner() {
        assert_eq!(Option::<i64>::arg_schema(), i64::arg_schema());
    }

    #[test]
    fn a_json_map_says_object_where_a_bare_value_says_nothing() {
        // The #178 distinction: both accept any JSON object, but only one *tells* a client so.
        assert_eq!(
            <Map<String, Value>>::arg_schema(),
            json!({ "type": "object" })
        );
        assert_eq!(Value::arg_schema(), json!({}));
    }

    #[test]
    fn a_typed_map_carries_its_value_schema_as_additional_properties() {
        assert_eq!(
            <HashMap<String, i64>>::arg_schema(),
            json!({ "type": "object", "additionalProperties": { "type": "integer" } })
        );
        assert_eq!(
            <BTreeMap<String, Vec<String>>>::arg_schema(),
            json!({
                "type": "object",
                "additionalProperties": { "type": "array", "items": { "type": "string" } },
            })
        );
        // A map of raw values carries no `additionalProperties`: absent already means "any",
        // so emitting `{}` there would be a keyword that says nothing.
        assert_eq!(
            <HashMap<String, Value>>::arg_schema(),
            json!({ "type": "object" })
        );
    }

    #[test]
    fn dos_bounds_accept_an_ordinary_object_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "maxLength": 140 },
                "tags": { "type": "array", "items": { "type": "string" } },
            },
            "required": ["title"],
        });
        assert!(check_dos_bounds(&schema, "inputSchema").is_ok());
    }

    #[test]
    fn dos_bounds_accept_any_2020_12_composition_keyword_within_the_bound() {
        // SEP-2106's loosening explicitly legalizes anyOf/oneOf/allOf/$defs/if-then-else —
        // reject the shape entirely would be *tightening*, not loosening.
        let schema = json!({
            "anyOf": [
                { "type": "string" },
                { "type": "integer" },
            ],
            "if": { "type": "string" },
            "then": { "minLength": 1 },
            "$defs": { "id": { "type": "integer", "minimum": 1 } },
        });
        assert!(check_dos_bounds(&schema, "inputSchema").is_ok());
    }

    #[test]
    fn dos_bounds_reject_a_schema_nested_past_the_depth_limit() {
        // 100 levels of `{"type": "object", "properties": {"p": <inner>}}` — well past
        // MAX_SCHEMA_DEPTH.
        let mut schema = json!({ "type": "string" });
        for _ in 0..100 {
            schema = json!({ "type": "object", "properties": { "p": schema } });
        }
        let err = check_dos_bounds(&schema, "inputSchema").unwrap_err();
        assert!(err.contains("levels deep"), "unexpected message: {err}");
    }

    #[test]
    fn dos_bounds_reject_a_schema_with_too_many_subschema_nodes() {
        // A flat, shallow `anyOf` with thousands of branches: bounded depth, unbounded width —
        // exactly the "cap on the total number of subschemas" case the node-count bound (not
        // the depth bound) exists for.
        let branches: Vec<Value> = (0..3_000).map(|i| json!({ "const": i })).collect();
        let schema = json!({ "anyOf": branches });
        let err = check_dos_bounds(&schema, "inputSchema").unwrap_err();
        assert!(err.contains("subschema nodes"), "unexpected message: {err}");
    }

    #[test]
    fn dos_bounds_error_names_the_path_to_the_offending_node() {
        let schema = json!({ "properties": { "danger": { "properties": {} } } });
        // Not actually over any bound — just confirms the path-building doesn't panic on a
        // deeper-than-one schema and produces a legible pointer on failure paths generally, by
        // constructing one that IS over the node bound at a known nested location.
        let mut nested = json!({ "type": "string" });
        for _ in 0..100 {
            nested = json!({ "properties": { "p": nested } });
        }
        let schema_with_path = json!({ "properties": { "outer": nested } });
        let err = check_dos_bounds(&schema_with_path, "inputSchema").unwrap_err();
        assert!(
            err.contains("inputSchema/properties/outer"),
            "unexpected message: {err}"
        );
        // The trivially-shallow schema above never errors at all.
        assert!(check_dos_bounds(&schema, "inputSchema").is_ok());
    }

    #[test]
    fn dos_bounds_reject_pathological_nesting_under_dependent_schemas() {
        // `dependentSchemas` is a `{name: subschema}` map (JSON Schema 2020-12) — a schema
        // nested arbitrarily deep under it must still trip the depth bound, not escape it by
        // sitting under a keyword the walk doesn't know about.
        let mut schema = json!({ "type": "string" });
        for _ in 0..100 {
            schema = json!({ "dependentSchemas": { "p": schema } });
        }
        let err = check_dos_bounds(&schema, "inputSchema").unwrap_err();
        assert!(err.contains("levels deep"), "unexpected message: {err}");
    }

    #[test]
    fn dos_bounds_reject_pathological_nesting_under_content_schema() {
        // `contentSchema` is a single nested subschema (JSON Schema 2020-12's "content"
        // vocabulary) — same requirement as `dependentSchemas` above, for the single-subschema
        // shape instead of the map shape.
        let mut schema = json!({ "type": "string" });
        for _ in 0..100 {
            schema = json!({ "contentSchema": schema });
        }
        let err = check_dos_bounds(&schema, "inputSchema").unwrap_err();
        assert!(err.contains("levels deep"), "unexpected message: {err}");
    }

    #[test]
    fn dos_bounds_reject_pathological_nesting_under_the_array_form_of_items() {
        // The draft-07-compatible tuple form of `items` (`"items": [schema, schema, ...]`) —
        // distinct from the ordinary single-subschema `items` already covered by
        // `dos_bounds_reject_a_schema_nested_past_the_depth_limit`'s `properties` case. Nests
        // one element deep per level so the walk must actually descend into array positions,
        // not just count the array itself as a single leaf node.
        let mut schema = json!({ "type": "string" });
        for _ in 0..100 {
            schema = json!({ "items": [schema] });
        }
        let err = check_dos_bounds(&schema, "inputSchema").unwrap_err();
        assert!(err.contains("levels deep"), "unexpected message: {err}");
    }

    #[test]
    fn dos_bounds_still_accept_the_ordinary_single_schema_form_of_items() {
        // The common, non-tuple `items` shape (a single subschema) must keep working after
        // `items` moved out of the generic `NESTED_SCHEMA_KEYS` loop into its own dual-shape
        // handling.
        let schema = json!({ "type": "array", "items": { "type": "string", "maxLength": 10 } });
        assert!(check_dos_bounds(&schema, "inputSchema").is_ok());
    }
}
