//! ADR 0028: `#[rush(title = "..")]` reaches the `/schema` JSON, the OpenAPI document and the MCP
//! input schemas as the JSON Schema `title`. An untitled field and resource add no `title` key.
//! `hide(..)` is presentation only: the column stays in every schema.

use onrush_json::{JsonApi, OpenApiInfo};
use onrush_orm::schema::{ActionInputField, JsonDialect, json_property};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[rush(title = "Catalog item")]
struct Item {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "SKU")]
    sku: String,
    name: String,
    #[rush(hide(index, show, form))]
    note: Option<String>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

#[test]
fn the_derive_puts_titles_in_the_schema_json() {
    let json = serde_json::to_value(Item::resource_schema()).unwrap();
    assert_eq!(json["title"], "Catalog item");
    let sku = json["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "sku")
        .unwrap();
    assert_eq!(sku["title"], "SKU");
    let name = json["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "name")
        .unwrap();
    assert!(name.get("title").is_none(), "{name}");
    // The queryable list carries it too.
    let queryable = json["queryable_fields"].as_array().unwrap();
    assert!(
        queryable
            .iter()
            .any(|f| f["name"] == "sku" && f["title"] == "SKU")
    );
    // An untitled resource adds no key.
    let plain = serde_json::to_value(Plain::resource_schema()).unwrap();
    assert!(plain.get("title").is_none(), "{plain}");
    assert!(plain["fields"][0].get("title").is_none(), "{plain}");
}

#[test]
fn openapi_components_carry_the_titles() {
    let doc = JsonApi::new()
        .resource::<Item>("/api/items")
        .resource::<Plain>("/api/plain")
        .document(OpenApiInfo::default());
    let schemas = &doc["components"]["schemas"];
    for name in ["ItemCreate", "ItemUpdate", "ItemOutput"] {
        assert_eq!(schemas[name]["title"], "Catalog item", "{name}");
        assert_eq!(schemas[name]["properties"]["sku"]["title"], "SKU", "{name}");
        assert!(schemas[name]["properties"]["name"].get("title").is_none());
    }
    // `hide` is presentation only: the column is in every schema.
    assert!(schemas["ItemCreate"]["properties"].get("note").is_some());
    assert!(schemas["ItemOutput"]["properties"].get("note").is_some());
    // Untitled: byte-identical to before.
    assert!(schemas["PlainCreate"].get("title").is_none());
    assert!(
        schemas["PlainCreate"]["properties"]["name"]
            .get("title")
            .is_none()
    );
}

#[test]
fn the_mcp_input_property_carries_the_title() {
    let schema = Item::resource_schema();
    let sku = schema.fields.iter().find(|f| f.name == "sku").unwrap();
    let prop = json_property(&ActionInputField::column(sku, false), JsonDialect::Mcp);
    assert_eq!(prop.schema["title"], "SKU");
    let name = schema.fields.iter().find(|f| f.name == "name").unwrap();
    let prop = json_property(&ActionInputField::column(name, false), JsonDialect::Mcp);
    assert!(prop.schema.get("title").is_none());
}
