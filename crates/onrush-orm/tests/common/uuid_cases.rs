//! The K2 uuid-column cases, shared by the SQLite test (`uuid_columns.rs`) and the
//! PostgreSQL lane (`postgres.rs`), so both backends run exactly the same assertions.
//!
//! `UuidThing` and `AliasedUuid` are `Uuid`-keyed (U1b): the key is incidental, the subject
//! is the uuid appearing as an ordinary unique column and as a nullable reference column.
//! The one assertion that depends on an integer key (summing the key while filtering on a
//! uuid column) lives in `i64_subject_cases.rs`.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Changeset, Error, FieldRef, FieldType, ListQuery, Repo, Resource, SiblingGuard, SortDir, Value,
    toasty,
};

/// An alias hides the `Uuid` spelling from the derive; the required-ness and the cast
/// must follow the type, not the spelling.
pub type ExtId = Uuid;

#[derive(Clone, toasty::Model, Resource)]
#[table = "uuid_aliased"]
pub struct AliasedUuid {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    pub ext: ExtId,
    pub maybe: Option<ExtId>,
}

/// Aliased `Uuid`: junk is the keyed validation error, an absent one is refused (never
/// `Uuid::nil()`), and an absent aliased `Option<Uuid>` still defaults to NULL.
/// `repo` must have `AliasedUuid` registered and its table created empty.
pub async fn exercise_alias(repo: &Repo) {
    let u = id(9);
    let err = repo
        .create::<AliasedUuid>(&params(&[("name", "x"), ("ext", "junk")]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation, got: {err}");
    };
    assert_eq!(
        errors.get("ext").unwrap(),
        &["is not a valid uuid".to_string()]
    );
    let err = repo
        .create::<AliasedUuid>(&params(&[("name", "x")]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::BadRequest(_)),
        "absent aliased Uuid must be refused, got: {err}"
    );
    let ok: AliasedUuid = repo
        .create(&params(&[("name", "x"), ("ext", &u.to_string())]))
        .await
        .unwrap();
    assert_eq!((ok.ext, ok.maybe), (u, None));
    let all = repo.query::<AliasedUuid>().all().await.unwrap();
    assert_eq!(all.len(), 1, "nothing but the valid row was written");
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "uuid_things"]
pub struct UuidThing {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[unique]
    pub external_id: Uuid,
    pub parent_ref: Option<Uuid>,
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn id(n: u128) -> Uuid {
    // Fixed, ordered ids (`gt` needs a stable order): version-7-shaped, time field = n.
    Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0000 | n)
}

/// Run every case against `repo`, which must have `UuidThing` registered and its
/// table created empty.
pub async fn exercise(repo: &Repo) {
    let (a, b, c) = (id(1), id(2), id(3));

    // create (canonical, uppercase-simple and absent-nullable forms) and fetch
    let one: UuidThing = repo
        .create(&params(&[
            ("name", "one"),
            ("external_id", &a.to_string()),
            ("parent_ref", &b.to_string()),
        ]))
        .await
        .expect("creates with canonical uuids");
    assert_eq!(one.external_id, a);
    assert_eq!(one.parent_ref, Some(b));
    let two: UuidThing = repo
        .create(&params(&[
            ("name", "two"),
            ("external_id", &b.simple().to_string().to_uppercase()),
            ("parent_ref", ""),
        ]))
        .await
        .expect("creates with a lenient uuid form and a blank nullable");
    assert_eq!(two.external_id, b);
    assert_eq!(two.parent_ref, None);
    let three: UuidThing = repo
        .create(&params(&[
            ("name", "three"),
            ("external_id", &c.to_string()),
        ]))
        .await
        .unwrap();
    assert_eq!(three.parent_ref, None);

    let fetched = repo.fetch_or_404::<UuidThing>(one.id).await.unwrap();
    assert_eq!((fetched.external_id, fetched.parent_ref), (a, Some(b)));

    // find_by on the unique uuid column, in canonical and lenient form; junk matches nothing
    let found = repo
        .find_by_column::<UuidThing>("external_id", &b.to_string())
        .await
        .unwrap()
        .expect("find_by finds the row");
    assert_eq!(found.id, two.id);
    let lenient = repo
        .find_by_column::<UuidThing>("external_id", &c.simple().to_string())
        .await
        .unwrap();
    assert_eq!(lenient.map(|r| r.id), Some(three.id));
    assert!(
        repo.find_by_column::<UuidThing>("external_id", "not-a-uuid")
            .await
            .unwrap()
            .is_none()
    );

    // update: a uuid column is writable, junk is a keyed validation error
    let updated = repo
        .update::<UuidThing>(three.id, &params(&[("parent_ref", &a.to_string())]))
        .await
        .unwrap();
    assert_eq!(updated.parent_ref, Some(a));

    // typed filters
    let eq = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.eq(a))
        .all()
        .await
        .unwrap();
    assert_eq!(eq.iter().map(|r| r.id).collect::<Vec<_>>(), vec![one.id]);
    let in_ = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.is_in([a, c]))
        .order_by(UuidThing::EXTERNAL_ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        in_.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![one.id, three.id]
    );
    let gt = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.gt(a))
        .order_by(UuidThing::EXTERNAL_ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        gt.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![two.id, three.id]
    );
    let nullable = repo
        .query::<UuidThing>()
        .filter(UuidThing::PARENT_REF.eq(b))
        .all()
        .await
        .unwrap();
    assert_eq!(nullable.len(), 1);
    let nulls = repo
        .query::<UuidThing>()
        .filter(UuidThing::PARENT_REF.is_null())
        .all()
        .await
        .unwrap();
    assert_eq!(nulls.len(), 1);

    // `filter[external_id]=` through ListQuery
    let lq =
        ListQuery::parse::<UuidThing>(&params(&[("filter[external_id]", &b.to_string())]), 20, 100)
            .unwrap();
    assert_eq!(
        lq.filters.len(),
        1,
        "one validated equality filter on the uuid column"
    );
    let listed = lq.apply(repo.query::<UuidThing>()).all().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, two.id);
    let bad = ListQuery::parse::<UuidThing>(&params(&[("filter[external_id]", "nope")]), 20, 100)
        .unwrap_err();
    assert!(
        bad.to_string().contains("is not a valid uuid"),
        "got: {bad}"
    );

    // The display form is the canonical hyphenated string; the schema says uuid
    assert_eq!(Value::Uuid(a).to_display_string(), a.to_string());
    let schema = UuidThing::resource_schema();
    let ty = |name: &str| {
        schema
            .queryable_fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.field_type)
    };
    assert_eq!(ty("external_id"), Some(FieldType::Uuid));
    assert_eq!(ty("parent_ref"), Some(FieldType::Uuid));
    assert_eq!(
        serde_json::to_value(FieldType::Uuid).unwrap(),
        serde_json::json!("uuid")
    );

    // junk is a keyed 422-style validation error, never a 400 from the bridge
    let err = repo
        .create::<UuidThing>(&params(&[("name", "x"), ("external_id", "junk")]))
        .await
        .unwrap_err();
    let Error::Validation(errors) = err else {
        panic!("expected Validation, got: {err}");
    };
    assert_eq!(
        errors.get("external_id").unwrap(),
        &["is not a valid uuid".to_string()]
    );

    // an absent required Uuid is an error, never Uuid::nil()
    let err = repo
        .create::<UuidThing>(&params(&[("name", "no id")]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::BadRequest(_)),
        "absent Uuid must be refused, got: {err}"
    );
    assert!(
        repo.find_by_column::<UuidThing>("external_id", &Uuid::nil().to_string())
            .await
            .unwrap()
            .is_none(),
        "no nil row was written"
    );

    // Raw SQL (aggregates, bulk writes) over a uuid column: bound and decoded by the
    // column's storage (K4), never through the driver's uuid mapping. State here: rows
    // one (ext a, parent b, name "one"), two (ext b, parent NULL), three (ext c, parent a).
    let groups = repo
        .query::<UuidThing>()
        .group_count(UuidThing::PARENT_REF)
        .await
        .unwrap();
    assert_eq!(groups, vec![(Some(a), 1), (Some(b), 1), (None, 1)]);
    let err = repo
        .query::<UuidThing>()
        .group_count(FieldRef::<UuidThing, i64>::new("external_id"))
        .await;
    assert!(err.is_err(), "a mistyped uuid group key is still refused");
    let n = repo
        .query::<UuidThing>()
        .filter(UuidThing::PARENT_REF.eq(b))
        .group_count(UuidThing::NAME)
        .await
        .unwrap();
    assert_eq!(n, vec![("one".to_string(), 1)]);
    assert_eq!(
        repo.query::<UuidThing>()
            .filter(UuidThing::EXTERNAL_ID.is_in([a, b]))
            .min(UuidThing::NAME)
            .await
            .unwrap()
            .as_deref(),
        Some("one")
    );

    // update_all: a uuid into a uuid column; a bulk write filtered by a uuid
    let touched = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.eq(b))
        .update_all(Changeset::new().put(UuidThing::PARENT_REF, c))
        .await
        .unwrap();
    assert_eq!(touched, 1);
    assert_eq!(
        repo.fetch_or_404::<UuidThing>(two.id)
            .await
            .unwrap()
            .parent_ref,
        Some(c)
    );
    let touched = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.eq(a))
        .update_all(Changeset::new().put(UuidThing::NAME, "renamed"))
        .await
        .unwrap();
    assert_eq!(touched, 1);
    // text into a uuid column stays rejected (SQLite would store the text silently)
    let err = repo
        .query::<UuidThing>()
        .update_all(Changeset::new().put(FieldRef::<UuidThing, String>::new("parent_ref"), "x"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not match"), "got: {err}");
    // ...and so is a text or integer filter value against a uuid column
    let err = repo
        .query::<UuidThing>()
        .filter(FieldRef::<UuidThing, String>::new("external_id").eq("x"))
        .destroy_all()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not match"), "got: {err}");

    // delete_unless_last with a Uuid sibling: the three rows have three different parents,
    // so first make them share one.
    repo.query::<UuidThing>()
        .filter(UuidThing::ID.gt(Uuid::nil()))
        .update_all(Changeset::new().put(UuidThing::PARENT_REF, a))
        .await
        .unwrap();
    let removed = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.eq(c))
        .delete_unless_last(SiblingGuard::Require, "parent_ref")
        .await
        .unwrap();
    assert_eq!(removed, 1, "two siblings remain, so one may go");
    let removed = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.eq(b))
        .delete_unless_last(SiblingGuard::Require, "parent_ref")
        .await
        .unwrap();
    assert_eq!(removed, 1, "one sibling remains");
    let removed = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.eq(a))
        .delete_unless_last(SiblingGuard::Require, "parent_ref")
        .await
        .unwrap();
    assert_eq!(removed, 0, "the last sibling stays");
    assert_eq!(repo.query::<UuidThing>().count().await.unwrap(), 1);

    // destroy_all filtered by a uuid, with an IN list
    let gone = repo
        .query::<UuidThing>()
        .filter(UuidThing::EXTERNAL_ID.is_in([a, b, c]))
        .destroy_all()
        .await
        .unwrap();
    assert_eq!(gone, 1);
    assert_eq!(repo.query::<UuidThing>().count().await.unwrap(), 0);
}
