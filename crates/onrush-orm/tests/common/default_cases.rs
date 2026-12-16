//! `#[rush(default = ..)]`: the value of a column when a create does not send it. Shared by
//! `defaults.rs` (SQLite) and the PostgreSQL lane (`postgres.rs`). ADR 0018.

#![allow(dead_code)]

use std::collections::BTreeMap;

use onrush_orm::schema::{ActionInputField, JsonDialect, json_property};
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Changeset, ColumnDefault, Constraint, Decimal, DefaultLit, Error, RawChangeset, Repo, Resource,
    Result, Value, actions, toasty,
};

fn dec(s: &str) -> Decimal {
    s.parse().unwrap()
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "def_items"]
#[rush(validate = rule)]
pub struct DefItem {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(required)]
    pub name: String,
    #[rush(default = true)]
    pub active: bool,
    #[rush(default = 5, min = 0, max = 10)]
    pub stock: i64,
    #[rush(required, default = "draft", one_of = ["draft", "live"])]
    pub status: String,
    #[rush(default = "19.9", scale = 2)]
    pub price: Decimal,
    #[rush(default = 1.5)]
    pub ratio: f64,
    #[rush(default = "n/a")]
    pub note: Option<String>,
    #[rush(readonly, default = "open")]
    pub state: String,
    #[rush(datetime, default = 86400)]
    pub due: i64,
    #[rush(default = 7)]
    pub level: Option<i64>,
}

#[actions]
impl DefItem {
    /// Draft a new item: a collection action, so it creates through the create path.
    #[action]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(DefItem::NAME, "drafted"))
    }
}

/// A live item must be well stocked. The rule reads `stock` as it will be written, so it sees
/// the default on a create that leaves it out.
fn rule(cs: Changeset<DefItem>) -> Changeset<DefItem> {
    let live = cs.get(DefItem::STATUS).is_some_and(|s| s == "live");
    let low = cs.get(DefItem::STOCK).is_some_and(|n| n < 6);
    if live && low {
        cs.add_error(DefItem::STOCK, "is too low for a live item")
    } else {
        cs
    }
}

fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn messages(err: &Error) -> Vec<String> {
    let Error::Validation(errors) = err else {
        panic!("expected a validation error, got {err:?}");
    };
    errors
        .iter()
        .flat_map(|(f, ms)| ms.iter().map(move |m| format!("{f}: {m}")))
        .collect()
}

pub fn schema_cases() {
    let defaults = DefItem::rush_defaults();
    let by =
        |name: &str| -> ColumnDefault { *defaults.iter().find(|d| d.field == name).expect(name) };
    assert_eq!(defaults.len(), 9);
    assert_eq!(by("active").literal, DefaultLit::Bool(true));
    assert_eq!(by("stock").literal, DefaultLit::Int(5));
    assert_eq!(by("status").literal, DefaultLit::Text("draft"));
    // A scaled decimal default is padded to its places.
    assert_eq!(by("price").literal, DefaultLit::Decimal("19.90"));
    assert_eq!(by("ratio").literal, DefaultLit::Number("1.5"));
    assert!(by("note").nullable && !by("active").nullable);
    assert_eq!(by("due").literal, DefaultLit::Int(86400));

    let schema = DefItem::resource_schema();
    let field = |name: &str| schema.fields.iter().find(|f| f.name == name).unwrap();
    assert!(
        field("stock")
            .constraints
            .contains(&Constraint::Default(DefaultLit::Int(5)))
    );
    // The default shows in the JSON Schema, and a `required` field that has one may be left
    // out of a create.
    let input = ActionInputField::column(field("status"), false);
    let prop = json_property(&input, JsonDialect::OpenApi);
    assert_eq!(prop.schema["default"], "draft");
    assert!(
        !prop.required,
        "a default makes `required` moot on a create"
    );
    let input = ActionInputField::column(field("price"), false);
    assert_eq!(
        json_property(&input, JsonDialect::Mcp).schema["default"],
        "19.90"
    );
    // The readonly column carries its default on the output schema too.
    let state = schema
        .queryable_fields
        .iter()
        .find(|f| f.name == "state")
        .unwrap();
    assert!(
        state
            .constraints
            .contains(&Constraint::Default(DefaultLit::Text("open")))
    );
}

pub async fn exercise(repo: &Repo) {
    // 1. A create that sends only the name fills every default, on the row and in the JSON.
    let item = repo
        .create::<DefItem>(&params(&[("name", "a")]))
        .await
        .unwrap();
    assert!(item.active);
    assert_eq!(item.stock, 5);
    assert_eq!(item.status, "draft");
    assert_eq!(item.price, dec("19.90"));
    assert_eq!(item.ratio, 1.5);
    assert_eq!(item.note.as_deref(), Some("n/a"));
    assert_eq!(item.state, "open");
    assert_eq!(item.due, 86400);
    assert_eq!(item.level, Some(7));
    let json = serde_json::to_value(&item).unwrap();
    assert_eq!(json["price"], "19.90");
    // ...and the stored row reads back the same (the database got the values).
    let stored = repo.fetch_or_404::<DefItem>(item.id).await.unwrap();
    assert_eq!(serde_json::to_value(&stored).unwrap(), json);

    // 2. A value that the request sends wins, an explicit `false` included.
    let sent = repo
        .create::<DefItem>(&params(&[
            ("name", "b"),
            ("active", "false"),
            ("stock", "3"),
            ("price", "2.5"),
            ("note", ""),
        ]))
        .await
        .unwrap();
    assert!(!sent.active);
    assert_eq!(sent.stock, 3);
    assert_eq!(sent.price, dec("2.50"));
    assert_eq!(
        sent.note, None,
        "blank on an Option clears it, the default does not return"
    );

    // 3. A blank number input reads as "not sent" on a plain column and clears an `Option`.
    let blank = repo
        .create::<DefItem>(&params(&[("name", "c"), ("stock", ""), ("level", "")]))
        .await
        .unwrap();
    assert_eq!(blank.stock, 5, "blank on a plain number is the default");
    assert_eq!(blank.level, None, "blank on an Option clears it");

    // 4. `required` keeps owning a blank value. An absent one takes the default.
    let err = repo
        .create::<DefItem>(&params(&[("name", "d"), ("status", "")]))
        .await
        .unwrap_err();
    assert!(
        messages(&err).iter().any(|m| m.starts_with("status:")),
        "{:?}",
        messages(&err)
    );

    // 5. The rules and the hook judge the filled row.
    let err = repo
        .create::<DefItem>(&params(&[("name", "e"), ("status", "live")]))
        .await
        .unwrap_err();
    assert_eq!(
        messages(&err),
        vec!["stock: is too low for a live item".to_string()],
        "the hook saw stock = 5"
    );
    repo.create::<DefItem>(&params(&[
        ("name", "f"),
        ("status", "live"),
        ("stock", "8"),
    ]))
    .await
    .unwrap();
    // A sent value is still held to the declared rules.
    let err = repo
        .create::<DefItem>(&params(&[("name", "g"), ("stock", "11")]))
        .await
        .unwrap_err();
    assert!(messages(&err).iter().any(|m| m.starts_with("stock:")));

    // 6. An update never applies a default: an omitted column keeps its stored value.
    let edited = repo
        .update::<DefItem>(sent.id, &params(&[("name", "b2")]))
        .await
        .unwrap();
    assert!(!edited.active, "the update did not reset `active`");
    assert_eq!(edited.stock, 3);
    assert_eq!(edited.price, dec("2.50"));

    // 7. The Rust paths fill them too: `create_with`, a transaction, and a server `put` wins.
    let with = repo
        .create_with(Changeset::<DefItem>::new().put(DefItem::NAME, "h"))
        .await
        .unwrap();
    assert_eq!((with.stock, with.state.as_str()), (5, "open"));
    let put = repo
        .create_with(
            Changeset::<DefItem>::new()
                .put(DefItem::NAME, "i")
                .put(DefItem::STATE, "closed")
                .put(DefItem::ACTIVE, false),
        )
        .await
        .unwrap();
    assert_eq!((put.state.as_str(), put.active), ("closed", false));
    let in_tx = repo
        .transaction(async |tx| tx.create::<DefItem>(&params(&[("name", "j")])).await)
        .await
        .unwrap();
    assert_eq!(in_tx.stock, 5);

    // 8. A client cannot set the readonly column, so it always gets the default.
    let spoof = repo
        .create::<DefItem>(&params(&[("name", "k"), ("state", "closed")]))
        .await
        .unwrap();
    assert_eq!(spoof.state, "open");

    // 9. A hand-built changeset that casts the readonly column: the guard drops the value,
    // and the column still takes its default (not the zero of its type).
    let raw = RawChangeset::new().cast(
        &params(&[("name", "l"), ("state", "closed")]),
        &["name", "state"],
    );
    let guarded = repo
        .create_with(Changeset::<DefItem>::from_raw(raw))
        .await
        .unwrap();
    assert_eq!(guarded.state, "open");

    // 10. An explicit null on an `Option` column is a value: the default does not replace it.
    let raw = RawChangeset::new()
        .put("name", "m")
        .put("note", Value::Null)
        .put("level", Value::Null);
    let nulled = repo
        .create_with(Changeset::<DefItem>::from_raw(raw))
        .await
        .unwrap();
    assert_eq!((nulled.note, nulled.level), (None, None));

    // 11. A collection action creates through the same finisher.
    let drafted = repo.run_collection(DefItem::ACTION_DRAFT).await.unwrap();
    assert_eq!(
        (drafted.stock, drafted.state.as_str(), drafted.active),
        (5, "open", true)
    );
}
