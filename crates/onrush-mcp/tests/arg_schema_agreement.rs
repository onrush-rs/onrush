//! Does `#[derive(ArgSchema)]`'s schema agree with what serde actually deserializes?
//!
//! Every test here is a round-trip of the same property: derive the schema, then push payloads
//! the schema calls valid and invalid through `serde_json::from_value`, and check the two
//! judgements agree. The `.stderr` fixtures in `onrush-macros` pin the *messages*; these pin
//! the *property* — a schema that tells a client to send a payload the deserializer rejects
//! (or vice versa) is the exact failure issue #172 shipped, and no message test catches it.
//!
//! A few tests exercise serde alone, with no derive in sight: they pin the serde behaviour a
//! rejection or a warning is built on (e.g. `Option<T>` + `flatten`'s silent data loss), so
//! that a serde upgrade that changes the behaviour fails a test here instead of quietly
//! outdating an error message.

// The structs here exist to be deserialized (or to fail to be), not to be read afterwards.
#![allow(dead_code)]

use onrush_mcp::ArgSchema;
use onrush_mcp::schema::Value;
use serde::Deserialize;
use serde_json::json;

fn required(schema: &Value) -> Vec<&str> {
    let mut req: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    req.sort_unstable();
    req
}

fn props(schema: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

// ---------------------------------------------------------------- rename ----

#[derive(Deserialize, ArgSchema, Debug)]
struct Renamed {
    #[serde(rename = "priceCents")]
    price_cents: i64,
}

#[test]
fn rename_agrees() {
    let s = Renamed::arg_schema();
    assert_eq!(props(&s), ["priceCents"]);
    assert_eq!(required(&s), ["priceCents"]);
    // Schema says valid — serde agrees:
    serde_json::from_value::<Renamed>(json!({"priceCents": 5})).unwrap();
    // Schema says invalid (the Rust name is not a wire name) — serde agrees:
    assert!(serde_json::from_value::<Renamed>(json!({"price_cents": 5})).is_err());
}

// --------------------------------------------------------------- default ----

#[derive(Deserialize, ArgSchema, Debug)]
struct FieldDefault {
    name: String,
    #[serde(default)]
    tags: Vec<String>,
}

#[test]
fn field_default_agrees() {
    let s = FieldDefault::arg_schema();
    assert_eq!(required(&s), ["name"]);
    serde_json::from_value::<FieldDefault>(json!({"name": "a"})).unwrap();
    assert!(serde_json::from_value::<FieldDefault>(json!({"tags": []})).is_err());
}

#[derive(Deserialize, ArgSchema, Debug, Default)]
#[serde(default)]
struct ContainerDefault {
    query: String,
    limit: i64,
}

#[test]
fn container_default_agrees() {
    let s = ContainerDefault::arg_schema();
    assert!(required(&s).is_empty());
    serde_json::from_value::<ContainerDefault>(json!({})).unwrap();
    serde_json::from_value::<ContainerDefault>(json!({"query": "x"})).unwrap();
}

fn five() -> i64 {
    5
}

#[derive(Deserialize, ArgSchema, Debug)]
struct DefaultPath {
    #[serde(default = "five")]
    limit: i64,
}

#[test]
fn default_path_agrees() {
    let s = DefaultPath::arg_schema();
    assert!(required(&s).is_empty());
    let parsed = serde_json::from_value::<DefaultPath>(json!({})).unwrap();
    assert_eq!(parsed.limit, 5);
}

// ------------------------------------------------------------------ skip ----

/// Deliberately does NOT implement `ArgSchema` — proves a skipped field's type need not.
#[derive(Debug, Default)]
struct NotSchemaable {
    _x: u8,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct WithSkip {
    name: String,
    #[serde(skip)]
    cached: NotSchemaable,
}

#[test]
fn skip_agrees() {
    let s = WithSkip::arg_schema();
    assert_eq!(props(&s), ["name"]);
    assert_eq!(required(&s), ["name"]);
    serde_json::from_value::<WithSkip>(json!({"name": "a"})).unwrap();
    // serde ignores the skipped key entirely (no deny_unknown_fields), and the schema —
    // without `additionalProperties: false` — permits it too:
    serde_json::from_value::<WithSkip>(json!({"name": "a", "cached": 1})).unwrap();
}

// --------------------------------------------------- deny_unknown_fields ----

#[derive(Deserialize, ArgSchema, Debug)]
#[serde(deny_unknown_fields)]
struct Strict {
    a: i64,
}

#[test]
fn deny_unknown_fields_agrees() {
    let s = Strict::arg_schema();
    assert_eq!(s["additionalProperties"], false);
    serde_json::from_value::<Strict>(json!({"a": 1})).unwrap();
    // Schema says invalid (closed object) — serde agrees:
    assert!(serde_json::from_value::<Strict>(json!({"a": 1, "b": 2})).is_err());
}

// --------------------------------------------- alias / skip_serializing -----

#[derive(Deserialize, ArgSchema, Debug)]
struct Aliased {
    #[serde(alias = "q")]
    query: String,
    #[serde(skip_serializing)]
    token: String,
}

#[test]
fn alias_and_skip_serializing_agree() {
    let s = Aliased::arg_schema();
    // The schema advertises only the canonical name — an honest subset of what serde accepts
    // (`alias` is purely additive), and `skip_serializing` is serialization-only, so `token`
    // deserializes like any other required field.
    assert_eq!(props(&s), ["query", "token"]);
    assert_eq!(required(&s), ["query", "token"]);
    serde_json::from_value::<Aliased>(json!({"query": "x", "token": "t"})).unwrap();
    // The alias also deserializes — more than the schema promises, never less:
    serde_json::from_value::<Aliased>(json!({"q": "x", "token": "t"})).unwrap();
}

// --------------------------------------------------------------- flatten ----

#[derive(Deserialize, ArgSchema, Debug)]
struct Extra {
    priority: i64,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct Parent {
    name: String,
    #[serde(flatten)]
    extra: Extra,
}

#[test]
fn flatten_agrees() {
    let s = Parent::arg_schema();
    assert_eq!(props(&s), ["name", "note", "priority"]);
    assert_eq!(required(&s), ["name", "priority"]);
    // Schema-valid payload deserializes:
    serde_json::from_value::<Parent>(json!({"name": "a", "priority": 1})).unwrap();
    // Schema-invalid (missing required `priority`) fails:
    assert!(serde_json::from_value::<Parent>(json!({"name": "a"})).is_err());
    // The nested form — what a non-merging schema would have described — must fail:
    assert!(
        serde_json::from_value::<Parent>(json!({"name": "a", "extra": {"priority": 1}})).is_err()
    );
}

#[derive(Deserialize, ArgSchema, Debug)]
struct Inner2 {
    deep: bool,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct Mid {
    mid_field: i64,
    #[serde(flatten)]
    inner: Inner2,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct Outer {
    top: String,
    #[serde(flatten)]
    mid: Mid,
}

#[test]
fn nested_flatten_agrees() {
    // Two levels of flatten collapse into one flat key set, exactly as serde reads it.
    let s = Outer::arg_schema();
    assert_eq!(props(&s), ["deep", "mid_field", "top"]);
    assert_eq!(required(&s), ["deep", "mid_field", "top"]);
    serde_json::from_value::<Outer>(json!({"top": "a", "mid_field": 1, "deep": true})).unwrap();
    assert!(serde_json::from_value::<Outer>(json!({"top": "a", "mid_field": 1})).is_err());
}

#[derive(Deserialize, ArgSchema, Debug, Default)]
#[serde(default)]
struct DefaultedChild {
    a: i64,
    b: String,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct ParentOfDefaulted {
    name: String,
    #[serde(flatten)]
    child: DefaultedChild,
}

#[test]
fn flatten_of_container_defaulted_child_agrees() {
    // The child's container-level default makes its keys optional; the merge carries that
    // (empty child `required`) into the parent.
    let s = ParentOfDefaulted::arg_schema();
    assert_eq!(props(&s), ["a", "b", "name"]);
    assert_eq!(required(&s), ["name"]);
    serde_json::from_value::<ParentOfDefaulted>(json!({"name": "a"})).unwrap();
}

#[derive(Deserialize, ArgSchema, Debug, Default)]
struct FlatChild {
    priority: i64,
}

#[derive(Deserialize, ArgSchema, Debug, Default)]
#[serde(default)]
struct ParentDefaultedWithFlatten {
    name: String,
    #[serde(flatten)]
    extra: FlatChild,
}

#[test]
fn container_default_does_not_reach_through_flatten() {
    // The parent's container default covers its own fields (`name`), not the flattened child's:
    // serde still deserializes the child from the leftover keys and still requires `priority`.
    let s = ParentDefaultedWithFlatten::arg_schema();
    assert_eq!(required(&s), ["priority"]);
    serde_json::from_value::<ParentDefaultedWithFlatten>(json!({"priority": 3})).unwrap();
    assert!(serde_json::from_value::<ParentDefaultedWithFlatten>(json!({})).is_err());
}

#[derive(Deserialize, ArgSchema, Debug)]
struct BareOptChild {
    req: i64,
    opt: Option<String>,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct BareOptParent {
    name: String,
    #[serde(flatten)]
    child: BareOptChild,
}

#[test]
fn bare_option_inside_flattened_child_agrees() {
    // An `Option<T>` field *inside* the flattened type is fine — it is the flatten field
    // itself being `Option` that is rejected. The child's `opt` stays out of `required`.
    let s = BareOptParent::arg_schema();
    assert_eq!(required(&s), ["name", "req"]);
    serde_json::from_value::<BareOptParent>(json!({"name": "n", "req": 1})).unwrap();
}

// ------------------------------------------------- flatten: name collision --

// serde's precedence on a key collision: the parent's own field consumes the key first, and
// the flattened child deserializes from what is left. `merge_flattened` mirrors that — the
// parent's property wins — because the pre-fix behaviour (child overwrites parent) emitted a
// schema that was *inverted*: it told the client to send the one payload serde rejects.

#[derive(Deserialize, ArgSchema, Debug)]
struct ChildSoftCollide {
    #[serde(default)]
    id: i64,
    extra: bool,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct ParentSoftCollide {
    id: String,
    #[serde(flatten)]
    child: ChildSoftCollide,
}

#[test]
fn flatten_collision_with_defaulted_child_field_agrees() {
    let s = ParentSoftCollide::arg_schema();
    // Parent wins: `id` is the parent's string, and `required` lists it once (JSON Schema
    // 2020-12 requires unique entries — the pre-fix merge emitted `["id", "id"]`).
    assert_eq!(s["properties"]["id"]["type"], "string");
    assert_eq!(required(&s), ["extra", "id"]);
    // Schema says a string `id` is valid — serde agrees (the child's `id` falls back to its
    // default, since the parent consumed the key):
    let parsed =
        serde_json::from_value::<ParentSoftCollide>(json!({"id": "abc", "extra": true})).unwrap();
    assert_eq!(parsed.child.id, 0);
    // Schema says an integer `id` is invalid — serde agrees:
    assert!(serde_json::from_value::<ParentSoftCollide>(json!({"id": 7, "extra": true})).is_err());
}

#[derive(Deserialize, ArgSchema, Debug)]
struct ChildHardCollide {
    id: i64,
    extra: bool,
}

#[derive(Deserialize, ArgSchema, Debug)]
struct ParentHardCollide {
    id: String,
    #[serde(flatten)]
    child: ChildHardCollide,
}

#[test]
fn flatten_collision_on_a_required_child_field_is_undeserializable() {
    // When the shadowed child field has NO default, the struct is an authoring bug serde
    // itself cannot satisfy: the parent always consumes `id`, so the child never sees it and
    // *every* payload fails. No schema can describe "accepts nothing" in `properties`, so the
    // merge keeps the parent's honest shape and `merge_flattened` reports the dead key with a
    // `tracing::warn!` at registration.
    let s = ParentHardCollide::arg_schema();
    assert_eq!(s["properties"]["id"]["type"], "string");
    assert_eq!(required(&s), ["extra", "id"]);
    // Both collision payloads fail — the string `id` for the child's sake, the integer for
    // the parent's:
    assert!(
        serde_json::from_value::<ParentHardCollide>(json!({"id": "abc", "extra": true})).is_err()
    );
    assert!(serde_json::from_value::<ParentHardCollide>(json!({"id": 7, "extra": true})).is_err());
}

// ------------------------------------- Option<T> + flatten (serde only) -----

// These two structs derive only `Deserialize` — the derive rejects `Option<T>` + `flatten`,
// and this test pins the serde behaviour that rejection is built on: all-or-nothing with
// silent data loss. If a serde upgrade changes this, the rejection (and its message) needs
// revisiting.

#[derive(Deserialize, Debug)]
struct OptFlatChild {
    a: i64,
    b: i64,
}

#[derive(Deserialize, Debug)]
struct OptFlatParent {
    name: String,
    #[serde(flatten)]
    child: Option<OptFlatChild>,
}

#[test]
fn serde_option_flatten_is_all_or_nothing_with_data_loss() {
    // Absent entirely: fine, `None`.
    let r = serde_json::from_value::<OptFlatParent>(json!({"name": "n"})).unwrap();
    assert!(r.child.is_none());
    // Fully present: fine, `Some`.
    let r = serde_json::from_value::<OptFlatParent>(json!({"name": "n", "a": 1, "b": 2})).unwrap();
    assert!(r.child.is_some());
    // Partially present: `None` — and `a`'s value is silently DROPPED, not an error. This is
    // the payload an honest merge would have had to advertise as acceptable, which is why the
    // combination is a compile error instead.
    let r = serde_json::from_value::<OptFlatParent>(json!({"name": "n", "a": 1})).unwrap();
    assert!(r.child.is_none());
}

// -------------------------------------------------------- null vs absent ----

#[derive(Deserialize, ArgSchema, Debug)]
struct NullOpt {
    a: Option<String>,
}

#[test]
fn explicit_null_for_an_option_field() {
    // serde accepts an explicit `null` for `Option<T>` even though the schema types the
    // property as `string` — serde being *more* permissive than the schema is the benign
    // direction (the schema stays an honest subset), unlike the inverted cases above.
    let r = serde_json::from_value::<NullOpt>(json!({"a": null})).unwrap();
    assert!(r.a.is_none());
    // `#[serde(default)]` covers a *missing* key, not an explicit `null` — schema and serde
    // agree a null `tags` is invalid:
    assert!(serde_json::from_value::<FieldDefault>(json!({"name": "a", "tags": null})).is_err());
}

// ------------------------------------------------- free-form object maps -----

#[derive(Deserialize, ArgSchema, Debug)]
struct WithMaps {
    payload: serde_json::Map<String, Value>,
    counts: std::collections::HashMap<String, i64>,
}

#[test]
fn map_fields_agree_that_only_an_object_deserializes() {
    let s = WithMaps::arg_schema();
    assert_eq!(s["properties"]["payload"], json!({ "type": "object" }));
    assert_eq!(
        s["properties"]["counts"],
        json!({ "type": "object", "additionalProperties": { "type": "integer" } })
    );

    // Schema says object — serde agrees, for any members:
    serde_json::from_value::<WithMaps>(json!({
        "payload": { "any": ["thing", 1, null] },
        "counts": { "a": 1 },
    }))
    .unwrap();

    // Schema says a non-object is invalid — serde agrees. This is the whole point of #178:
    // under the old `serde_json::Value` spelling the schema was `{}`, which called this
    // payload *valid* while serde rejected it — the #172 failure, one escape hatch later.
    assert!(
        serde_json::from_value::<WithMaps>(json!({ "payload": "{}", "counts": {} })).is_err(),
        "a JSON string is not an object"
    );
    // And `additionalProperties` is not decoration: serde enforces the member type too.
    assert!(
        serde_json::from_value::<WithMaps>(json!({ "payload": {}, "counts": { "a": "1" } }))
            .is_err(),
        "a string member does not deserialize into HashMap<String, i64>"
    );
}

#[derive(Deserialize, ArgSchema, Debug)]
struct CatchAll {
    id: String,
    #[serde(flatten)]
    rest: std::collections::HashMap<String, Value>,
}

#[test]
fn a_flattened_catch_all_map_agrees_with_serdes_own_catch_all() {
    let s = CatchAll::arg_schema();
    // The map contributes no named properties — it has none to contribute — and does not
    // narrow the parent, because a member of any shape deserializes into it.
    assert_eq!(props(&s), ["id"]);
    assert_eq!(required(&s), ["id"]);
    assert_eq!(s.get("additionalProperties"), None);

    let r = serde_json::from_value::<CatchAll>(json!({"id": "a", "extra": 1, "more": [2]}))
        .expect("serde routes the unnamed keys into the flattened map");
    assert_eq!(r.rest.len(), 2);
    // Schema says `id` is required — serde agrees (it is not absorbed by the catch-all).
    assert!(serde_json::from_value::<CatchAll>(json!({"extra": 1})).is_err());
}

// ------------------------------------------- flatten + skip_serializing -----

#[derive(serde::Serialize, Deserialize, ArgSchema, Debug)]
struct HiddenGroup {
    secret: u32,
}

#[derive(serde::Serialize, Deserialize, ArgSchema, Debug)]
struct WithHiddenGroup {
    id: u32,
    #[serde(flatten, skip_serializing)]
    hidden: HiddenGroup,
}

#[test]
fn a_skip_serializing_flatten_group_is_left_out_of_the_output_schema_only() {
    // Deserializing reads the group, so the input schema advertises it...
    let input = WithHiddenGroup::arg_schema();
    assert_eq!(props(&input), ["id", "secret"]);
    serde_json::from_value::<WithHiddenGroup>(json!({"id": 1, "secret": 2})).unwrap();
    // ...but serializing never writes it, and the output schema says exactly that.
    let output = WithHiddenGroup::output_schema();
    assert_eq!(props(&output), ["id"]);
    assert_eq!(required(&output), ["id"]);
    let v = serde_json::to_value(WithHiddenGroup {
        id: 1,
        hidden: HiddenGroup { secret: 2 },
    })
    .unwrap();
    assert_eq!(v, json!({"id": 1}));
}
