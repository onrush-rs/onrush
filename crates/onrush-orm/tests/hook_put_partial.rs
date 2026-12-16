//! The field rules run again after the validation hook. These cases check that the
//! re-check keeps partial updates, blank numerics and typed values (`Decimal`, `url`,
//! `email`, `one_of`) as they were, and reports each error once.

use std::collections::BTreeMap;
use std::str::FromStr;

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Decimal, Error, Repo, Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
#[rush(validate = hook)]
pub struct AdvHooked {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 10)]
    pub title: String,
    #[rush(required, email)]
    pub contact: String,
    #[rush(required, one_of = ["a", "b"])]
    pub kind: String,
    #[rush(min = 0)]
    pub count: i64,
    #[rush(min = 0.01, max = "9.99")]
    pub price: Option<Decimal>,
    #[rush(url)]
    pub site: Option<String>,
    #[rush(datetime)]
    pub at: Option<i64>,
    pub mode: Option<String>,
}

fn hook(cs: Changeset<AdvHooked>) -> Changeset<AdvHooked> {
    // Re-put whatever arrived (normalisation hook) and call validate_required explicitly.
    let cs = match cs.change(AdvHooked::TITLE) {
        Some(t) => cs.put(AdvHooked::TITLE, t.trim().to_string()),
        None => cs,
    };
    let cs = match cs.change(AdvHooked::PRICE) {
        Some(p) => cs.put(AdvHooked::PRICE, p),
        None => cs,
    };
    let cs = match cs.change(AdvHooked::SITE) {
        Some(s) => cs.put(AdvHooked::SITE, s),
        None => cs,
    };
    let cs = cs.validate_required((AdvHooked::TITLE, AdvHooked::CONTACT, AdvHooked::KIND));
    match cs.get(AdvHooked::MODE).as_deref() {
        Some("null_site") => cs.put(AdvHooked::SITE, None::<String>),
        Some("bad_kind") => cs.put(AdvHooked::KIND, "z".to_string()),
        Some("bad_mail") => cs.put(AdvHooked::CONTACT, "nope".to_string()),
        _ => cs,
    }
}

#[onrush_orm::actions]
impl AdvHooked {
    /// Rename.
    #[action(args(AdvHooked::TITLE))]
    fn rename(&self) -> onrush_orm::Result<Changeset<Self>> {
        Ok(Changeset::new())
    }
}

#[derive(Clone, toasty::Model, Resource)]
pub struct AdvPlain {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required, max_length = 10)]
    pub title: String,
    #[rush(required, email)]
    pub contact: String,
    #[rush(min = 0)]
    pub count: i64,
}

fn p(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

async fn repo() -> Repo {
    let repo = Repo::builder()
        .register::<AdvHooked>()
        .register::<AdvPlain>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

fn full() -> Vec<(&'static str, &'static str)> {
    vec![
        ("title", "hello"),
        ("contact", "a@b.co"),
        ("kind", "a"),
        ("count", "4"),
        ("price", "1.50"),
        ("site", "https://x.io"),
        ("at", "2024-01-02T03:04"),
    ]
}

#[tokio::test]
async fn partial_updates_keep_unsent_required_fields() {
    let repo = repo().await;
    let row = repo.create::<AdvHooked>(&p(&full())).await.unwrap();
    for (k, v) in [
        ("title", " new "),
        ("count", "9"),
        ("price", "2.00"),
        ("site", "http://y.io"),
        ("kind", "b"),
        ("mode", "x"),
    ] {
        let upd = repo.update::<AdvHooked>(row.id, &p(&[(k, v)])).await;
        assert!(upd.is_ok(), "update {k}: {upd:?}");
    }
    let r = repo.fetch_or_404::<AdvHooked>(row.id).await.unwrap();
    assert_eq!(r.title, "new");
    assert_eq!(r.contact, "a@b.co");

    let plain = repo
        .create::<AdvPlain>(&p(&[("title", "t"), ("contact", "a@b.co"), ("count", "1")]))
        .await
        .unwrap();
    repo.update::<AdvPlain>(plain.id, &p(&[("count", "2")]))
        .await
        .unwrap();
}

#[tokio::test]
async fn blank_numeric_keeps_current_and_null_option_is_fine() {
    let repo = repo().await;
    let row = repo.create::<AdvHooked>(&p(&full())).await.unwrap();
    let upd = repo
        .update::<AdvHooked>(row.id, &p(&[("count", ""), ("price", "")]))
        .await;
    let upd = upd.expect("blank numerics");
    assert_eq!(upd.count, 4);
    let upd = repo
        .update::<AdvHooked>(row.id, &p(&[("mode", "null_site"), ("site", "")]))
        .await
        .expect("null site");
    assert_eq!(upd.site, None);
}

#[tokio::test]
async fn typed_rules_hold_after_hook() {
    let repo = repo().await;
    let row = repo.create::<AdvHooked>(&p(&full())).await.unwrap();
    // Decimal above max, re-put by the hook.
    match repo
        .update::<AdvHooked>(row.id, &p(&[("price", "10.00")]))
        .await
    {
        Err(Error::Validation(e)) => assert_eq!(e.get("price").unwrap().len(), 1, "{e:?}"),
        o => panic!("{o:?}"),
    }
    // URL re-put by the hook.
    match repo
        .update::<AdvHooked>(row.id, &p(&[("site", "ftp://x")]))
        .await
    {
        Err(Error::Validation(e)) => assert_eq!(e.get("site").unwrap().len(), 1, "{e:?}"),
        o => panic!("{o:?}"),
    }
    // Too-long title re-put (trimmed but still long).
    match repo
        .update::<AdvHooked>(row.id, &p(&[("title", "  abcdefghijklmnop  ")]))
        .await
    {
        Err(Error::Validation(e)) => assert_eq!(e.get("title").unwrap().len(), 1, "{e:?}"),
        o => panic!("{o:?}"),
    }
    for (mode, field) in [("bad_kind", "kind"), ("bad_mail", "contact")] {
        match repo
            .update::<AdvHooked>(row.id, &p(&[("mode", mode)]))
            .await
        {
            Err(Error::Validation(e)) => assert!(e.get(field).is_some(), "{e:?}"),
            o => panic!("{mode}: {o:?}"),
        }
    }
    // Datetime + Decimal valid typed values pass the re-check.
    let ok = repo
        .update::<AdvHooked>(row.id, &p(&[("at", "2025-01-01T00:00"), ("price", "9.99")]))
        .await
        .unwrap();
    assert_eq!(ok.price, Some(Decimal::from_str("9.99").unwrap()));
}

#[tokio::test]
async fn blank_required_update_still_fails_once() {
    let repo = repo().await;
    let row = repo.create::<AdvHooked>(&p(&full())).await.unwrap();
    match repo.update::<AdvHooked>(row.id, &p(&[("title", "")])).await {
        Err(Error::Validation(e)) => {
            assert!(e.get("title").is_some(), "{e:?}");
            assert_eq!(e.get("title").unwrap().len(), 1, "{e:?}");
        }
        o => panic!("{o:?}"),
    }
    // Create with all invalid: each field error is reported once.
    match repo
        .create::<AdvHooked>(&p(&[
            ("title", "abcdefghijklmnop"),
            ("contact", "x"),
            ("kind", "q"),
            ("count", "-1"),
            ("price", "0"),
        ]))
        .await
    {
        Err(Error::Validation(e)) => {
            for f in ["title", "contact", "kind", "count", "price"] {
                assert_eq!(e.get(f).map(|v| v.len()), Some(1), "{f}: {e:?}");
            }
        }
        o => panic!("{o:?}"),
    }
}

#[tokio::test]
async fn action_with_args_partial() {
    let repo = repo().await;
    let row = repo.create::<AdvHooked>(&p(&full())).await.unwrap();
    let r = repo
        .run_with_args(AdvHooked::ACTION_RENAME, row.id, &p(&[("title", " zed ")]))
        .await
        .unwrap();
    assert_eq!(r.title, "zed");
    assert!(
        repo.run_with_args(
            AdvHooked::ACTION_RENAME,
            row.id,
            &p(&[("title", "abcdefghijklmnop")])
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn transaction_update_with() {
    let repo = repo().await;
    let row = repo.create::<AdvHooked>(&p(&full())).await.unwrap();
    let id = row.id;
    let res = repo
        .transaction(async move |tx| {
            tx.update_with::<AdvHooked>(
                id,
                Changeset::new().put(AdvHooked::MODE, Some("bad_kind".to_string())),
            )
            .await
        })
        .await;
    assert!(matches!(res, Err(Error::Validation(_))), "{res:?}");
}
