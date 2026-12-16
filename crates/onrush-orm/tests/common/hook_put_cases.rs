//! A value that the `#[rush(validate)]` hook `put`s is held to the declared per-field
//! rules. Shared by the SQLite test (`hook_put_rules.rs`) and the PostgreSQL lane
//! (`postgres.rs`).

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, toasty};

/// A widget whose hook normalises `qty` and, on request, rewrites a field.
#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = normalize)]
pub struct HpWidget {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, min = 0)]
    pub qty: i64,
    #[rush(max_length = 5)]
    pub label: Option<String>,
    /// Picks what the hook does (a test switch).
    pub mode: Option<String>,
}

fn normalize(cs: Changeset<HpWidget>) -> Changeset<HpWidget> {
    // A typical "normalise the input" hook: write back the value it received.
    let cs = match cs.change(HpWidget::QTY) {
        Some(q) => cs.put(HpWidget::QTY, q),
        None => cs,
    };
    match cs.get(HpWidget::MODE).as_deref() {
        Some("bad_qty") => cs.put(HpWidget::QTY, -9),
        Some("bad_label") => cs.put(HpWidget::LABEL, Some("far too long".to_string())),
        Some("fix_qty") => cs.put(HpWidget::QTY, 3),
        _ => cs,
    }
}

#[onrush_orm::actions]
impl HpWidget {
    /// Sets a negative quantity.
    #[action]
    fn drain(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(HpWidget::QTY, -3))
    }

    /// Sets a valid quantity.
    #[action]
    fn refill(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new().put(HpWidget::QTY, 7))
    }
}

pub const TABLES: [&str; 1] = ["hp_widgets"];

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn assert_field_error<T: std::fmt::Debug>(result: onrush_orm::Result<T>, field: &str) {
    match result {
        Err(Error::Validation(e)) => assert!(e.get(field).is_some(), "no error on {field}: {e:?}"),
        other => panic!("expected a validation error on {field}, got {other:?}"),
    }
}

async fn widget(repo: &Repo, qty: &str) -> HpWidget {
    repo.create::<HpWidget>(&params(&[("qty", qty)]))
        .await
        .unwrap()
}

/// The reported bug: the hook re-puts the field and the rule error was lost.
pub async fn case_create_refuses_a_re_put_invalid_value(repo: &Repo) {
    assert_field_error(
        repo.create::<HpWidget>(&params(&[("qty", "-5")])).await,
        "qty",
    );
    assert_eq!(repo.count::<HpWidget>().await.unwrap(), 0);
    // A valid value passes through the same hook.
    assert_eq!(widget(repo, "5").await.qty, 5);
}

pub async fn case_update_refuses_a_re_put_invalid_value(repo: &Repo) {
    let w = widget(repo, "5").await;
    assert_field_error(
        repo.update::<HpWidget>(w.id, &params(&[("qty", "-5")]))
            .await,
        "qty",
    );
    assert_eq!(repo.fetch_or_404::<HpWidget>(w.id).await.unwrap().qty, 5);
    let ok = repo
        .update::<HpWidget>(w.id, &params(&[("qty", "6")]))
        .await
        .unwrap();
    assert_eq!(ok.qty, 6);
}

/// A hook that replaces a bad client value with a good one still succeeds.
pub async fn case_a_hook_that_fixes_the_value_succeeds(repo: &Repo) {
    let row = repo
        .create::<HpWidget>(&params(&[("qty", "-5"), ("mode", "fix_qty")]))
        .await
        .unwrap();
    assert_eq!(row.qty, 3);
    let upd = repo
        .update::<HpWidget>(row.id, &params(&[("qty", "-1"), ("mode", "fix_qty")]))
        .await
        .unwrap();
    assert_eq!(upd.qty, 3);
}

/// A hook that puts an invalid value on a field the client did not send is refused.
pub async fn case_a_hook_put_on_an_unsent_field_is_refused(repo: &Repo) {
    assert_field_error(
        repo.create::<HpWidget>(&params(&[("qty", "1"), ("mode", "bad_label")]))
            .await,
        "label",
    );
    let w = widget(repo, "5").await;
    assert_field_error(
        repo.update::<HpWidget>(w.id, &params(&[("mode", "bad_qty")]))
            .await,
        "qty",
    );
    assert_field_error(
        repo.update::<HpWidget>(w.id, &params(&[("mode", "bad_label")]))
            .await,
        "label",
    );
    let after = repo.fetch_or_404::<HpWidget>(w.id).await.unwrap();
    assert_eq!((after.qty, after.label), (5, None));
}

/// The hook adds its own error: it is not reported twice.
pub async fn case_no_double_report(repo: &Repo) {
    match repo.create::<HpWidget>(&params(&[("qty", "-5")])).await {
        Err(Error::Validation(e)) => assert_eq!(e.get("qty").unwrap().len(), 1, "{e:?}"),
        other => panic!("{other:?}"),
    }
}

/// An action's changeset goes through the hook too.
pub async fn case_an_action_value_is_held_to_the_rules(repo: &Repo) {
    let w = widget(repo, "5").await;
    assert_field_error(repo.run(HpWidget::ACTION_DRAIN, w.id).await, "qty");
    assert_eq!(repo.fetch_or_404::<HpWidget>(w.id).await.unwrap().qty, 5);
    assert_eq!(
        repo.run(HpWidget::ACTION_REFILL, w.id).await.unwrap().qty,
        7
    );
}

/// `update_all_skipping_hook` is unchanged: no hook, the field rules still apply.
pub async fn case_update_all_skipping_hook_is_unchanged(repo: &Repo) {
    let w = widget(repo, "5").await;
    let n = repo
        .query::<HpWidget>()
        .filter(HpWidget::ID.eq(w.id))
        .update_all_skipping_hook(Changeset::new().put(HpWidget::MODE, Some("bad_qty".to_string())))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(repo.fetch_or_404::<HpWidget>(w.id).await.unwrap().qty, 5);
    let refused = repo
        .query::<HpWidget>()
        .filter(HpWidget::ID.eq(w.id))
        .update_all_skipping_hook(Changeset::new().put(HpWidget::QTY, -1))
        .await;
    assert_field_error(refused, "qty");
}

pub async fn exercise(repo: &Repo) {
    case_create_refuses_a_re_put_invalid_value(repo).await;
    case_update_refuses_a_re_put_invalid_value(repo).await;
    case_a_hook_that_fixes_the_value_succeeds(repo).await;
    case_a_hook_put_on_an_unsent_field_is_refused(repo).await;
    case_no_double_report(repo).await;
    case_an_action_value_is_held_to_the_rules(repo).await;
    case_update_all_skipping_hook_is_unchanged(repo).await;
}
