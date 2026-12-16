//! Typed-cast semantics on the derived changeset (M-35): bad input into a
//! numeric/bool column is a **field validation error** that re-renders the form —
//! never a raw 400 from the write bridge's `FromValue` conversion — casts run even
//! when other validations already failed, and blank numeric input means "no
//! value" (type default on create, keep-current on update) instead of an error.

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Error, Repo, Resource, toasty};

/// An unconstrained numeric + bool shape — exactly the fields the derive used to
/// leave uncast (casts were only emitted alongside min/max constraints).
#[derive(Clone, toasty::Model, Resource)]
struct Metric {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    name: String,
    views: i64,
    score: f64,
    flagged: bool,
    note: Option<String>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Metric>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn non_numeric_input_is_a_field_validation_error() {
    let repo = setup().await;
    let err = repo
        .create::<Metric>(&params(&[("name", "m"), ("views", "abc")]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation (form re-render), got: {err}");
    };
    assert_eq!(
        errors.get("views").unwrap(),
        &["is not a valid integer".to_string()]
    );
}

#[tokio::test]
async fn float_and_bool_junk_are_field_errors_too() {
    let repo = setup().await;
    let err = repo
        .create::<Metric>(&params(&[
            ("name", "m"),
            ("score", "fast"),
            ("flagged", "maybe"),
        ]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation, got: {err}");
    };
    assert_eq!(
        errors.get("score").unwrap(),
        &["is not a valid number".to_string()]
    );
    assert_eq!(
        errors.get("flagged").unwrap(),
        &["is not a valid boolean".to_string()]
    );
}

#[tokio::test]
async fn casts_run_even_when_other_validations_failed() {
    // The July evaluation's inconsistency: with another validation error present,
    // the bad number used to be silently ignored — then 400 once the other error
    // was fixed. Both must be reported together, in one round-trip.
    let repo = setup().await;
    let err = repo
        .create::<Metric>(&params(&[("views", "abc")])) // name missing AND views bad
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation, got: {err}");
    };
    assert!(errors.get("name").is_some(), "required error missing");
    assert_eq!(
        errors.get("views").unwrap(),
        &["is not a valid integer".to_string()]
    );
}

#[tokio::test]
async fn blank_numeric_input_defaults_on_create() {
    let repo = setup().await;
    // An empty form input for a plain numeric column is "no value" → type default,
    // exactly like the field being absent — not a 400.
    let m: Metric = repo
        .create::<Metric>(&params(&[("name", "m"), ("views", ""), ("score", " ")]))
        .await
        .unwrap();
    assert_eq!(m.views, 0);
    assert_eq!(m.score, 0.0);
}

#[tokio::test]
async fn blank_numeric_input_keeps_current_value_on_update() {
    let repo = setup().await;
    let m: Metric = repo
        .create::<Metric>(&params(&[("name", "m"), ("views", "7")]))
        .await
        .unwrap();
    // A form that sends views="" on update must not zero the column (and can't
    // NULL a non-nullable one) — the field keeps its current value.
    let updated: Metric = repo
        .update::<Metric>(m.id, &params(&[("name", "renamed"), ("views", "")]))
        .await
        .unwrap();
    assert_eq!(updated.name, "renamed");
    assert_eq!(updated.views, 7);
}

#[tokio::test]
async fn only_blank_numeric_input_on_update_is_a_no_op() {
    let repo = setup().await;
    let m: Metric = repo
        .create::<Metric>(&params(&[("name", "m"), ("views", "7")]))
        .await
        .unwrap();
    // Every change is a skipped blank and `Metric` has no `updated_at`, so the UPDATE
    // would carry no assignments (Toasty asserts on that): return the row unchanged.
    let updated: Metric = repo
        .update::<Metric>(m.id, &params(&[("views", "")]))
        .await
        .unwrap();
    assert_eq!(updated.name, "m");
    assert_eq!(updated.views, 7);
}

#[tokio::test]
async fn good_typed_input_round_trips() {
    let repo = setup().await;
    let m: Metric = repo
        .create::<Metric>(&params(&[
            ("name", "m"),
            ("views", " 42 "),
            ("score", "4.5"),
            ("flagged", "on"),
        ]))
        .await
        .unwrap();
    assert_eq!(m.views, 42);
    assert_eq!(m.score, 4.5);
    assert!(m.flagged);
}

/// GitHub issue #26: `#[rush(min = N, max = N)]` on an `f64` field used to always
/// emit `.cast_int(name)` regardless of the field's type, so a legitimate float
/// input like `"4.5"` was rejected at the cast step (before `validate_number` ever
/// ran) with a spurious "is not a valid integer", and the real float range was
/// never checked. The derive now branches on `is_f64_type` for both the cast
/// (`cast_float`) and the validator (`validate_number_f64`) — this struct and its
/// tests pin that fix so it can't silently regress.
#[derive(Clone, toasty::Model, Resource)]
struct Rating {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, min = 0, max = 10)]
    score: f64,
}

async fn setup_rating() -> Repo {
    let repo = Repo::builder()
        .register::<Rating>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

#[tokio::test]
async fn float_field_with_min_max_accepts_in_range_float_input() {
    let repo = setup_rating().await;
    let r: Rating = repo
        .create::<Rating>(&params(&[("score", "4.5")]))
        .await
        .unwrap();
    assert_eq!(r.score, 4.5);
}

#[tokio::test]
async fn float_field_with_min_max_rejects_out_of_range_input_as_a_range_error() {
    let repo = setup_rating().await;
    let err = repo
        .create::<Rating>(&params(&[("score", "15.0")]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation, got: {err}");
    };
    // Must be the range validator's message, not the cast's "is not a valid
    // integer" — that was the exact symptom in issue #26.
    assert_eq!(
        errors.get("score").unwrap(),
        &["must be less than or equal to 10".to_string()]
    );
}
