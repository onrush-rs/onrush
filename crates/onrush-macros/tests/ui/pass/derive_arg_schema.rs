//! `#[derive(ArgSchema)]` builds the right object schema — properties, `type`s, `required` —
//! reusing `#[mcp_tool]`'s own required/optional rule, and nesting works because a field whose
//! type also derives `ArgSchema` just resolves through the trait like any other field type.
//!
//! Also exercises every `#[serde(...)]` attribute this derive understands: `rename` (the
//! wire name, not the Rust identifier, becomes the schema key), `default` (field- and
//! container-level, both drop the field from `required`), `skip` (invisible to the schema, like
//! it's invisible to serde), and `flatten` (the flattened type's own keys merge straight into
//! the parent instead of nesting under the field's name — see `merge_flattened`'s doc comment).
//!
//! An end-to-end `#[mcp_tool]` taking a derived struct, called over the real transport, is
//! `onrush-mcp`'s `macro_tool::tool_taking_a_derived_struct_round_trips_a_real_object` — this
//! file only needs to prove the schema shape, not run a server.
use onrush_mcp::ArgSchema;

/// Nested on purpose: proves a field whose own type derives `ArgSchema` produces a nested
/// object schema, not `{}` or an error.
#[derive(ArgSchema)]
struct Address {
    street: String,
    city: String,
    unit: Option<String>,
}

/// Flattened into `SetProductInput` below — its own required field (`priority`) and optional
/// one (`note`, via `#[serde(default)]`) should surface as if they were declared directly on
/// the parent, not nested under an `"extra"` key.
#[derive(ArgSchema)]
struct ExtraFields {
    #[serde(default)]
    note: Option<String>,
    priority: i64,
}

#[derive(ArgSchema)]
struct SetProductInput {
    name: String,
    #[serde(rename = "priceCents")]
    price_cents: i64,
    address: Address,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(skip)]
    cached_at: Option<String>,
    #[serde(flatten)]
    extra: ExtraFields,
}

/// A container-level `#[serde(default)]` makes every field optional — even one that isn't
/// itself `Option<T>` and has no field-level `default` of its own.
#[derive(ArgSchema)]
#[serde(default)]
struct Filters {
    query: String,
    limit: i64,
}

/// `deny_unknown_fields` is `"additionalProperties": false`; `alias` is additive (the schema
/// keeps the canonical name); `skip_serializing`/`skip_serializing_if` affect serialization
/// only, which a request argument never undergoes — all four are accepted, and only the first
/// touches the schema.
#[derive(ArgSchema)]
#[serde(deny_unknown_fields)]
struct Strict {
    #[serde(alias = "q")]
    query: String,
    #[serde(skip_serializing)]
    secret: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<i64>,
}

fn sorted_required(schema: &onrush_mcp::schema::Value) -> Vec<&str> {
    let mut req: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    req.sort_unstable();
    req
}

fn main() {
    let addr_schema = Address::arg_schema();
    assert_eq!(addr_schema["type"], "object");
    assert_eq!(addr_schema["properties"]["street"]["type"], "string");
    assert_eq!(addr_schema["properties"]["city"]["type"], "string");
    assert_eq!(addr_schema["properties"]["unit"]["type"], "string");
    assert_eq!(sorted_required(&addr_schema), ["city", "street"]); // unit: Option<T>, not required

    let schema = SetProductInput::arg_schema();
    assert_eq!(schema["type"], "object");

    // Plain field.
    assert_eq!(schema["properties"]["name"]["type"], "string");

    // `rename`: the wire key is `priceCents`, and the Rust name never appears.
    assert_eq!(schema["properties"]["priceCents"]["type"], "integer");
    assert!(schema["properties"].get("price_cents").is_none());

    // Nesting: `address`'s schema is the real nested object schema, not `{}`.
    assert_eq!(schema["properties"]["address"]["type"], "object");
    assert_eq!(
        schema["properties"]["address"]["properties"]["street"]["type"],
        "string"
    );

    // `default`: present in `properties` (same schema as the field's own type), absent from
    // `required`.
    assert_eq!(schema["properties"]["tags"]["type"], "array");

    // `skip`: invisible everywhere — not in `properties`, not in `required`.
    assert!(schema["properties"].get("cached_at").is_none());

    // `flatten`: `extra` is not a property in its own right...
    assert!(schema["properties"].get("extra").is_none());
    // ...its inner type's keys are, merged straight into the parent...
    assert_eq!(schema["properties"]["priority"]["type"], "integer");
    assert_eq!(schema["properties"]["note"]["type"], "string");

    // ...including which of those merged keys are required: `priority` (no default) is,
    // `note` (`#[serde(default)]` inside `ExtraFields`) is not.
    let required = sorted_required(&schema);
    assert_eq!(required, ["address", "name", "priceCents", "priority"]);

    // Container-level `#[serde(default)]`: every field optional, `query` included, even though
    // it isn't `Option<T>` and carries no field-level `default` of its own.
    let filters = Filters::arg_schema();
    assert!(filters["required"].as_array().unwrap().is_empty());
    assert_eq!(filters["properties"]["query"]["type"], "string");

    // `deny_unknown_fields` closes the object; the accepted-but-unreflected attributes leave
    // the schema exactly as it would be without them (canonical names, normal required-ness).
    let strict = Strict::arg_schema();
    assert_eq!(strict["additionalProperties"], false);
    assert_eq!(strict["properties"]["query"]["type"], "string");
    assert!(strict["properties"].get("q").is_none()); // alias never becomes a property
    assert_eq!(strict["properties"]["secret"]["type"], "string");
    assert_eq!(sorted_required(&strict), ["query", "secret"]);
}
