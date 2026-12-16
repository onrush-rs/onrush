//! The typed i64 columns (M-30): `#[rush(datetime)]` (Unix epoch seconds) and
//! `#[rush(decimal)]` (fixed-point minor units) cast their canonical form input —
//! datetime-local strings and `"12.34"` amounts — through the derived changeset,
//! report junk as **field validation errors**, and describe themselves as
//! `FieldType::DateTime`/`Decimal` to every schema consumer.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Error, FieldType, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Event {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    #[rush(required, datetime)]
    starts_at: i64,
    #[rush(datetime)]
    ends_at: Option<i64>,
    #[rush(decimal, min = 0)]
    price: i64,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Event>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn form_input_casts_to_epoch_and_cents() {
    let repo = setup().await;
    let e: Event = repo
        .create::<Event>(&params(&[
            ("name", "launch"),
            ("starts_at", "2026-07-04T12:00"), // datetime-local, UTC
            ("ends_at", "2026-07-04"),         // date-only → UTC midnight
            ("price", "19.99"),
        ]))
        .await
        .unwrap();
    assert_eq!(e.starts_at, 1_783_166_400);
    assert_eq!(e.ends_at, Some(1_783_123_200));
    assert_eq!(e.price, 1999);

    // The stored values round-trip through the formatting inverses the generated
    // edit forms pre-fill with.
    assert_eq!(
        onrush_orm::format_datetime_local(e.starts_at),
        "2026-07-04T12:00"
    );
    assert_eq!(onrush_orm::format_decimal(e.price), "19.99");
}

#[tokio::test]
async fn junk_input_is_a_field_validation_error() {
    let repo = setup().await;
    let err = repo
        .create::<Event>(&params(&[
            ("name", "launch"),
            ("starts_at", "next tuesday"),
            ("price", "1.005"),
        ]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation (form re-render), got: {err}");
    };
    assert_eq!(
        errors.get("starts_at").unwrap(),
        &["is not a valid date/time".to_string()]
    );
    assert_eq!(
        errors.get("price").unwrap(),
        &["has more than two decimal places".to_string()]
    );
}

#[tokio::test]
async fn decimal_cast_composes_with_numeric_constraints() {
    // `min = 0` sees the cast *cents* — a negative amount fails the bound.
    let repo = setup().await;
    let err = repo
        .create::<Event>(&params(&[
            ("name", "launch"),
            ("starts_at", "2026-07-04"),
            ("price", "-0.01"),
        ]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation, got: {err}");
    };
    assert!(errors.get("price").is_some());
}

#[tokio::test]
async fn blank_input_is_no_value_not_an_error() {
    let repo = setup().await;
    // Blank optional datetime → NULL; blank decimal on a non-nullable column →
    // type default on create — the shared three-valued cast contract.
    let e: Event = repo
        .create::<Event>(&params(&[
            ("name", "launch"),
            ("starts_at", "2026-07-04"),
            ("ends_at", ""),
            ("price", ""),
        ]))
        .await
        .unwrap();
    assert_eq!(e.ends_at, None);
    assert_eq!(e.price, 0);

    // On update, an *absent* field keeps its current value; a blank `price`
    // submission is "no value" for a non-nullable column (can't NULL it, mustn't
    // error). Blanking the *required* starts_at would be an error, by design —
    // explicitly blank is a change, absent is not.
    let updated: Event = repo
        .update::<Event>(e.id, &params(&[("name", "renamed"), ("price", "")]))
        .await
        .unwrap();
    assert_eq!(updated.starts_at, e.starts_at);
    assert_eq!(updated.price, 0);
}

#[tokio::test]
async fn epoch_integers_cast_verbatim_for_api_clients() {
    let repo = setup().await;
    let e: Event = repo
        .create::<Event>(&params(&[
            ("name", "launch"),
            ("starts_at", "1783166400"),
            ("price", "5"),
        ]))
        .await
        .unwrap();
    assert_eq!(e.starts_at, 1_783_166_400);
    assert_eq!(e.price, 500); // "5" is 5 major units, not 5 cents
}

#[test]
fn schema_reports_the_typed_field_kinds() {
    let schema = <Event as Resource>::resource_schema();
    let kind = |name: &str| {
        schema
            .fields
            .iter()
            .find(|f| f.name == name)
            .unwrap()
            .field_type
    };
    // The Rust type is i64, but every schema consumer (JSON APIs, MCP tools,
    // generated forms) sees the semantic kind.
    assert_eq!(kind("starts_at"), FieldType::DateTime);
    assert_eq!(kind("ends_at"), FieldType::DateTime);
    assert_eq!(kind("price"), FieldType::Decimal);
    assert_eq!(kind("name"), FieldType::Text);
}
