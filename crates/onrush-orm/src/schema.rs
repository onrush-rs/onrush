//! The one place an action's inputs become a JSON Schema property.
//!
//! The JSON edge (OpenAPI and `/schema`), the MCP edge (`inputSchema`) and the derived
//! forms all read an action's inputs as [`ActionInputField`]s, from
//! [`ResourceSchema::action_inputs`](crate::ResourceSchema::action_inputs), and map one to a
//! JSON Schema property with [`json_property`]. No edge reads a [`FieldSpec`] for an argument
//! by itself, so a new kind of input (or a rule such as "a secret is never shown") lands here
//! once.

use serde_json::{Map, Value, json};

use crate::input::InputFieldSpec;
use crate::resource::{Constraint, FieldSpec, FieldType};

/// Where an action input comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputSource {
    /// A writable column of the resource, named in `#[action(args(..))]`.
    Column,
    /// A field of the action's input struct (`#[derive(ActionInput)]`): a value the body
    /// reads, never written to the row.
    Input,
}

/// One input of an action, as the edges see it: the field, and whether a client may leave it
/// out or send `null`.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ActionInputField {
    /// The name, type, constraints and description.
    pub field: &'static FieldSpec,
    /// `true` when the input is optional (the column is nullable). Only a typed action has
    /// nullable inputs: the others carry the rules of their CRUD verb.
    pub nullable: bool,
    /// `true` for a `Secret` field: no edge shows or echoes its value, and the JSON Schema is
    /// `{"type": "string", "format": "password", "writeOnly": true}`.
    pub secret: bool,
    /// Where the input comes from.
    pub source: InputSource,
}

impl ActionInputField {
    /// A column input.
    pub const fn column(field: &'static FieldSpec, nullable: bool) -> Self {
        Self {
            field,
            nullable,
            secret: false,
            source: InputSource::Column,
        }
    }

    /// A field of an input struct.
    pub const fn input(spec: &'static InputFieldSpec) -> Self {
        Self {
            field: &spec.field,
            nullable: spec.nullable,
            secret: spec.secret,
            source: InputSource::Input,
        }
    }
}

/// How [`json_property`] words the format hints of a decimal and a datetime.
///
/// The OpenAPI document and the MCP tool schema have always worded them differently. A
/// dialect keeps each contract byte for byte as it was; one wording for both is a visible
/// change, so it needs its own decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JsonDialect {
    /// The OpenAPI document and `/schema` of the JSON edge.
    OpenApi,
    /// The `inputSchema` of an MCP tool.
    Mcp,
}

/// A JSON Schema property and what the field's own constraints say about requiredness.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct JsonProperty {
    /// The property schema.
    pub schema: Map<String, Value>,
    /// `true` when the field carries `required`. A caller combines this with its own rule:
    /// a typed action requires every non-nullable input, and a partial update requires none.
    pub required: bool,
}

/// The update precondition shared by OpenAPI and MCP. It is separate from the
/// constraints on writable fields because it never becomes a changeset value.
pub fn lock_version_property() -> Value {
    json!({
        "type": "integer", "minimum": 1,
        "description": "Version returned when reading the record. A stale version causes a conflict."
    })
}

/// Map a [`FieldType`] to its JSON Schema type.
pub fn json_type(ty: FieldType) -> &'static str {
    match ty {
        FieldType::Text => "string",
        FieldType::Integer => "integer",
        FieldType::Float => "number",
        FieldType::Bool => "boolean",
        // Both take the canonical *string* input (`"2026-07-04T12:00"` for a datetime,
        // `"12.34"` in major units for a decimal; epoch integers also cast), while the
        // serialized *output* carries the stored i64 (epoch seconds, minor units).
        FieldType::DateTime => "string",
        FieldType::Decimal => "string",
        // An exact decimal travels as a string, never a JSON number (see `json_format`).
        FieldType::Numeric => "string",
        // A hyphenated uuid string (see `json_format`).
        FieldType::Uuid => "string",
        // `FieldType` is `#[non_exhaustive]` for other crates only: a new scalar must pick
        // its JSON type here, so this match has no `_` arm.
    }
}

/// The JSON Schema `format` of a [`FieldType`], where it has one (`uuid` and `decimal`).
pub fn json_format(ty: FieldType) -> Option<&'static str> {
    match ty {
        FieldType::Uuid => Some("uuid"),
        FieldType::Numeric => Some("decimal"),
        _ => None,
    }
}

/// The JSON Schema property of one action input: its type, format, description, constraints
/// (`minLength`, `maxLength`, `minimum`, `maximum`, `format`, `enum`, `readOnly`; for a decimal,
/// the bounds go into the description, and OpenAPI adds `x-minimum`/`x-maximum`) and, when
/// the input is nullable, `"type": [t, "null"]` with `null` added to an `enum`.
pub fn json_property(input: &ActionInputField, dialect: JsonDialect) -> JsonProperty {
    let field = input.field;
    let mut required = false;
    let mut prop = Map::new();
    // A secret is checked first, before the type: it is a password string whatever its
    // field type says, and it never carries an example or an enum of values.
    if input.secret {
        return secret_property(input, dialect);
    }
    prop.insert("type".into(), json!(json_type(field.field_type)));
    if let Some(format) = json_format(field.field_type) {
        prop.insert("format".into(), json!(format));
    }
    // `#[rush(title = "..")]`: the JSON Schema `title` keyword (ADR 0028).
    if let Some(title) = field.title {
        prop.insert("title".into(), json!(title));
    }
    match (field.field_type, dialect) {
        (FieldType::Decimal, JsonDialect::OpenApi) => {
            prop.insert(
                "description".into(),
                json!("Amount in major units as a string, e.g. \"19.99\"; responses carry the stored integer in minor units (1999)"),
            );
        }
        (FieldType::Decimal, JsonDialect::Mcp) => {
            prop.insert("pattern".into(), json!(r"^-?\d+(\.\d{1,2})?$"));
            prop.insert(
                "description".into(),
                json!("Amount in major units as a string, e.g. \"19.99\" (at most two decimals); read results use the same shape"),
            );
        }
        (FieldType::Numeric, _) => {
            prop.insert("pattern".into(), json!(r"^-?\d+(\.\d+)?$"));
            prop.insert(
                "description".into(),
                json!("Exact decimal as a string, e.g. \"19.99\" (up to 28 decimal places; send a string, never a JSON float); responses use the same string"),
            );
        }
        (FieldType::DateTime, JsonDialect::OpenApi) => {
            prop.insert(
                "description".into(),
                json!("Date-time as \"YYYY-MM-DDTHH:MM[:SS]\" (UTC) or epoch seconds; responses carry epoch seconds"),
            );
        }
        (FieldType::DateTime, JsonDialect::Mcp) => {
            prop.insert(
                "description".into(),
                json!("ISO-8601 UTC date-time, e.g. \"2026-07-04T12:00:00Z\" (or a date, or epoch seconds); read results use the same shape"),
            );
        }
        _ => {}
    }
    merge_description(&mut prop, field.description, dialect);
    for constraint in field.constraints {
        match constraint {
            Constraint::Required => required = true,
            Constraint::MinLen(n) => {
                prop.insert("minLength".into(), json!(n));
            }
            Constraint::MaxLen(n) => {
                prop.insert("maxLength".into(), json!(n));
            }
            // A decimal is a JSON string, and `minimum` does not apply to a string: its
            // bounds go into the description. OpenAPI also carries them as the `x-minimum`
            // and `x-maximum` extensions (exact strings), for a tool that reads them. An MCP
            // schema does not, because a model API can refuse a keyword that it does not know.
            Constraint::MinNumeric(n) | Constraint::MaxNumeric(n) => {
                let (word, key) = if matches!(constraint, Constraint::MinNumeric(_)) {
                    ("at least", "x-minimum")
                } else {
                    ("at most", "x-maximum")
                };
                if dialect == JsonDialect::OpenApi {
                    prop.insert(key.into(), json!(n));
                }
                let text = prop
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let joined = format!("{text}; {word} {n}");
                prop.insert("description".into(), json!(joined));
            }
            Constraint::Min(n) => {
                prop.insert("minimum".into(), json!(n));
            }
            Constraint::Max(n) => {
                prop.insert("maximum".into(), json!(n));
            }
            Constraint::Email => {
                prop.insert("format".into(), json!("email"));
            }
            Constraint::Url => {
                prop.insert("format".into(), json!("uri"));
            }
            Constraint::OneOf(values) => {
                prop.insert("enum".into(), json!(values));
            }
            // A fixed scale narrows the pattern and the words of the description. OpenAPI also
            // carries it as the `x-scale` extension. A model API can refuse a keyword that it
            // does not know, so an MCP schema does not.
            Constraint::Scale(n) if field.field_type == FieldType::Numeric => {
                let pattern = if *n == 0 {
                    r"^-?\d+$".to_string()
                } else {
                    format!(r"^-?\d+(\.\d{{1,{n}}})?$")
                };
                prop.insert("pattern".into(), json!(pattern));
                if dialect == JsonDialect::OpenApi {
                    prop.insert("x-scale".into(), json!(n));
                }
                let text = prop
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .replace(
                        "up to 28 decimal places",
                        &format!("at most {n} decimal places"),
                    );
                prop.insert(
                    "description".into(),
                    json!(format!(
                        "{text}; responses carry exactly {n} decimal places"
                    )),
                );
            }
            // Read-only columns are not writable `fields`; marked on the output schema.
            Constraint::ReadOnly => {
                prop.insert("readOnly".into(), json!(true));
            }
            // A create that leaves the column out writes this value, so the client may omit
            // it even when `required` is set (a blank value is still refused).
            Constraint::Default(literal) => {
                prop.insert("default".into(), literal.to_json());
                required = false;
            }
            // `Textarea` is a form hint, not a validation rule; `Constraint` is
            // non-exhaustive, and a rule this schema does not know adds nothing.
            _ => {}
        }
    }
    // A `min` of zero or more leaves no use for a minus sign. The derived form input drops
    // it too (`onrush_view::Field::min`), so every edge shows the same pattern.
    let non_negative = field.constraints.iter().any(|c| match c {
        Constraint::MinNumeric(t) => crate::decimal_bound(t) >= crate::Decimal::ZERO,
        Constraint::Min(n) => *n >= 0,
        _ => false,
    });
    if non_negative
        && let Some(Value::String(pattern)) = prop.get_mut("pattern")
        && let Some(rest) = pattern.strip_prefix("^-?")
    {
        *pattern = format!("^{rest}");
    }
    if input.nullable {
        let ty = prop["type"].clone();
        prop.insert("type".into(), json!([ty, "null"]));
        // `enum` constrains every type, so a nullable input lists `null` too.
        if let Some(Value::Array(values)) = prop.get_mut("enum") {
            values.push(Value::Null);
        }
    }
    JsonProperty {
        schema: prop,
        required,
    }
}

/// Put the author's doc text on a property. When the type already carries a format hint
/// (decimal / datetime), the doc comes first and the hint follows.
fn merge_description(prop: &mut Map<String, Value>, doc: Option<&str>, dialect: JsonDialect) {
    let Some(doc) = doc else { return };
    match prop.get("description").and_then(Value::as_str) {
        Some(hint) => {
            let joined = match dialect {
                // The doc and the hint are separate sentences.
                JsonDialect::OpenApi => {
                    let sep = if doc.ends_with(['.', '!', '?', ';', ':']) {
                        " "
                    } else {
                        ". "
                    };
                    format!("{doc}{sep}{hint}")
                }
                JsonDialect::Mcp => format!("{doc} {hint}"),
            };
            prop.insert("description".into(), json!(joined));
        }
        None => {
            prop.insert("description".into(), json!(doc));
        }
    }
}

/// The property of a [`Secret`](onrush_core::Secret) input: a write-only password string with
/// its length bounds. It has no `enum`, no `example` and no `default`, so the document never
/// holds a value.
fn secret_property(input: &ActionInputField, dialect: JsonDialect) -> JsonProperty {
    let field = input.field;
    let mut required = false;
    let mut prop = Map::new();
    prop.insert("type".into(), json!("string"));
    prop.insert("format".into(), json!("password"));
    prop.insert("writeOnly".into(), json!(true));
    merge_description(&mut prop, field.description, dialect);
    for constraint in field.constraints {
        match constraint {
            Constraint::Required => required = true,
            Constraint::MinLen(n) => {
                prop.insert("minLength".into(), json!(n));
            }
            Constraint::MaxLen(n) => {
                prop.insert("maxLength".into(), json!(n));
            }
            _ => {}
        }
    }
    if input.nullable {
        prop.insert("type".into(), json!(["string", "null"]));
    }
    JsonProperty {
        schema: prop,
        required,
    }
}

/// The names of the exact-decimal fields and inputs of `schema`: its writable columns and the
/// inputs of its actions whose kind is [`FieldType::Numeric`]. An edge that reads a JSON body
/// asks [`refuse_inexact_decimal`] about each of these keys.
pub fn decimal_input_names(schema: &crate::ResourceSchema) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = schema
        .fields
        .iter()
        .filter(|f| f.field_type == FieldType::Numeric)
        .map(|f| f.name)
        .collect();
    for action in schema.actions {
        names.extend(
            schema
                .action_inputs(action)
                .map(|i| i.field)
                .filter(|f| f.field_type == FieldType::Numeric)
                .map(|f| f.name),
        );
    }
    names.sort_unstable();
    names.dedup();
    names
}

/// Refuse a JSON number that is not an integer for the decimal field `field`. A JSON float
/// has already lost its digits (`0.12345678901234567890` is stored as an `f64`), so an exact
/// decimal cannot read it back. Send the amount as a string, `"19.99"`. An integer is exact
/// and passes. `Ok` for a key that is not in `decimals`.
pub fn refuse_inexact_decimal(
    decimals: &[&str],
    field: &str,
    number: &serde_json::Number,
) -> onrush_core::Result<()> {
    if decimals.contains(&field) && !(number.is_i64() || number.is_u64()) {
        return Err(onrush_core::Error::bad_request(format!(
            "field `{field}` is an exact decimal: send it as a JSON string such as \"19.99\", \
             not a JSON number (a number has already lost its digits)"
        )));
    }
    Ok(())
}
