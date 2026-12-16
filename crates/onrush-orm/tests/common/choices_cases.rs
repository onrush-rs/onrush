//! The rows of a reference `<select>` (ADR 0011). Shared by the SQLite test (`choices.rs`) and
//! the PostgreSQL lane (`postgres.rs`), so both backends run the same assertions.

#![allow(dead_code)]

use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Actor, CHOICES_MAX, Changeset, ChoiceSet, LABELS_MAX, Repo, Resource, choice_source, toasty,
};

#[derive(Clone, toasty::Model, Resource)]
pub struct ChTag {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(label)]
    pub name: Option<String>,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct ChBare {
    #[key]
    #[auto]
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct ChShelf {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(label)]
    pub name: String,
    #[rush(actor)]
    pub owner_id: i64,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct ChIntNote {
    #[key]
    #[auto]
    pub id: i64,
    #[rush(label)]
    pub title: String,
}

#[derive(Clone, toasty::Model, Resource)]
pub struct ChBin {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(label)]
    pub name: String,
    #[has_many]
    pub slots: onrush_orm::HasMany<ChSlot>,
}

/// Parent-scoped: read only under its parent, so it never offers a select.
#[derive(Clone, toasty::Model, Resource)]
pub struct ChSlot {
    #[key]
    #[auto]
    pub id: Uuid,
    #[rush(label)]
    pub name: String,
    #[rush(parent)]
    #[index]
    pub bin_id: Uuid,
    #[belongs_to(key = bin_id, references = id)]
    pub ch_bin: onrush_orm::BelongsTo<ChBin>,
}

fn sku_label(s: &ChSku) -> String {
    format!("{} — {} ({} in stock)", s.code, s.name, s.stock)
}

/// A target that names its rows by a function, with a flag that a picker filter can read.
#[derive(Clone, toasty::Model, Resource)]
#[rush(label_with = sku_label)]
pub struct ChSku {
    #[key]
    #[auto]
    pub id: Uuid,
    pub code: String,
    pub name: String,
    pub stock: i64,
    pub active: bool,
}

pub const TABLES: [&str; 7] = [
    "ch_skus",
    "ch_tags",
    "ch_bares",
    "ch_shelves",
    "ch_int_notes",
    "ch_bins",
    "ch_slots",
];

pub async fn sqlite_repo() -> Repo {
    let repo = Repo::builder()
        .register::<ChTag>()
        .register::<ChBare>()
        .register::<ChShelf>()
        .register::<ChIntNote>()
        .register::<ChBin>()
        .register::<ChSlot>()
        .register::<ChSku>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn load(repo: &Repo, name: &str, actor: Actor) -> ChoiceSet {
    let source = choice_source(name).unwrap_or_else(|| panic!("no choice source for {name}"));
    (source.load)(repo, actor).await.unwrap()
}

fn rows(set: ChoiceSet) -> Vec<(String, String)> {
    match set {
        ChoiceSet::Rows(rows) => rows.into_iter().map(|c| (c.value, c.label)).collect(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// A trusted target: every row, sorted by label (case-insensitive); a missing label is the key.
pub async fn case_trusted_rows_sorted_by_label(repo: &Repo) {
    let beta = repo
        .create_with::<ChTag>(Changeset::new().put(ChTag::NAME, "Beta"))
        .await
        .unwrap();
    let alpha = repo
        .create_with::<ChTag>(Changeset::new().put(ChTag::NAME, "alpha"))
        .await
        .unwrap();
    let nameless = repo
        .create_with::<ChTag>(Changeset::new().put(ChTag::NAME, "  "))
        .await
        .unwrap();
    let got = rows(load(repo, "ChTag", Actor::Anonymous).await);
    let labels: Vec<&str> = got.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(labels.len(), 3, "{got:?}");
    // A blank label is the key.
    let key = nameless.id.to_string();
    assert!(labels.contains(&key.as_str()), "{got:?}");
    let alpha_at = got
        .iter()
        .position(|(v, _)| *v == alpha.id.to_string())
        .unwrap();
    let beta_at = got
        .iter()
        .position(|(v, _)| *v == beta.id.to_string())
        .unwrap();
    assert!(alpha_at < beta_at, "case-insensitive order: {got:?}");
}

/// No `#[rush(label)]`: no select. An unknown name has no source.
pub async fn case_no_label_no_select(repo: &Repo) {
    repo.create_with::<ChBare>(Changeset::new().put(ChBare::NAME, "x"))
        .await
        .unwrap();
    assert_eq!(load(repo, "ChBare", Actor::System).await, ChoiceSet::None);
    assert!(choice_source("NoSuchResource").is_none());
}

/// An actor-aware target is read through the actor's scope: own rows only, nothing for an
/// anonymous actor, everything for `System`.
pub async fn case_actor_scope(repo: &Repo) {
    for (name, owner) in [("mine", 1_i64), ("theirs", 2)] {
        repo.create_with::<ChShelf>(
            Changeset::new()
                .put(ChShelf::NAME, name)
                .put(ChShelf::OWNER_ID, owner),
        )
        .await
        .unwrap();
    }
    let mine = rows(load(repo, "ChShelf", Actor::user(1)).await);
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].1, "mine");
    assert_eq!(
        load(repo, "ChShelf", Actor::Anonymous).await,
        ChoiceSet::None
    );
    assert_eq!(rows(load(repo, "ChShelf", Actor::System).await).len(), 2);

    // A picker filter (`#[rush(choices = ..)]`) is ANDed with the scope: a filter that matches
    // every row still offers the actor only its own, and one that matches only a foreign row
    // offers nothing (ADR 0028).
    let source = choice_source("ChShelf").unwrap();
    let every =
        onrush_orm::choices::erase_filter(ChShelf::NAME.eq("mine").or(ChShelf::NAME.eq("theirs")));
    let got = rows(
        (source.load_where)(repo, Actor::user(1), Some(every))
            .await
            .unwrap(),
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1, "mine");
    let foreign = onrush_orm::choices::erase_filter(ChShelf::NAME.eq("theirs"));
    let got = rows(
        (source.load_where)(repo, Actor::user(1), Some(foreign))
            .await
            .unwrap(),
    );
    assert!(got.is_empty(), "{got:?}");
}

/// An `i64` key is the value.
pub async fn case_int_key(repo: &Repo) {
    let n = repo
        .create_with::<ChIntNote>(Changeset::new().put(ChIntNote::TITLE, "one"))
        .await
        .unwrap();
    let got = rows(load(repo, "ChIntNote", Actor::Anonymous).await);
    assert_eq!(got, vec![(n.id.to_string(), "one".to_string())]);
}

/// A parent-scoped target is read only under its parent: no select.
pub async fn case_parent_scoped_is_none(repo: &Repo) {
    let bin = repo
        .create_with::<ChBin>(Changeset::new().put(ChBin::NAME, "b"))
        .await
        .unwrap();
    repo.create_with::<ChSlot>(
        Changeset::new()
            .put(ChSlot::NAME, "s")
            .put(ChSlot::BIN_ID, bin.id),
    )
    .await
    .unwrap();
    assert_eq!(load(repo, "ChSlot", Actor::System).await, ChoiceSet::None);
    // Its parent is a plain target.
    assert_eq!(rows(load(repo, "ChBin", Actor::Anonymous).await).len(), 1);
}

/// `CHOICES_MAX` rows are offered; one more is not cut to size, it is no select.
pub async fn case_the_cap_is_not_a_cut(repo: &Repo) {
    // `ChIntNote` has one row from `case_int_key` when run in sequence: count what is there.
    let have = repo.count::<ChIntNote>().await.unwrap() as usize;
    for i in have..CHOICES_MAX {
        repo.create_with::<ChIntNote>(Changeset::new().put(ChIntNote::TITLE, format!("n{i}")))
            .await
            .unwrap();
    }
    assert_eq!(
        rows(load(repo, "ChIntNote", Actor::System).await).len(),
        CHOICES_MAX
    );
    repo.create_with::<ChIntNote>(Changeset::new().put(ChIntNote::TITLE, "one too many"))
        .await
        .unwrap();
    assert_eq!(
        load(repo, "ChIntNote", Actor::System).await,
        ChoiceSet::None
    );
}

async fn labels(repo: &Repo, name: &str, actor: Actor, keys: &[String]) -> ChoiceSet {
    let source = choice_source(name).unwrap_or_else(|| panic!("no choice source for {name}"));
    (source.labels)(repo, actor, keys).await.unwrap()
}

/// The labels of a show or index page (ADR 0017): one `key IN (..)` read, as the actor. A
/// hidden, missing or malformed key has no entry; a parent-scoped target is not resolved.
pub async fn case_labels_by_key(repo: &Repo) {
    let mut keys = Vec::new();
    let mut ids = Vec::new();
    for (name, owner) in [("mine", 1_i64), ("theirs", 2)] {
        let s = repo
            .create_with::<ChShelf>(
                Changeset::new()
                    .put(ChShelf::NAME, name)
                    .put(ChShelf::OWNER_ID, owner),
            )
            .await
            .unwrap();
        keys.push(s.id.to_string());
        ids.push(s.id);
    }
    keys.push(Uuid::new_v4().to_string());
    keys.push("not-a-key".to_string());
    let mine = rows(labels(repo, "ChShelf", Actor::user(1), &keys).await);
    assert_eq!(mine, vec![(ids[0].to_string(), "mine".to_string())]);
    assert!(rows(labels(repo, "ChShelf", Actor::Anonymous, &keys).await).is_empty());
    // An actor whose id kind does not match the owner column reads none.
    let other_kind = Actor::user(Uuid::new_v4());
    assert!(rows(labels(repo, "ChShelf", other_kind, &keys).await).is_empty());
    let mut all = rows(labels(repo, "ChShelf", Actor::System, &keys).await);
    all.sort();
    assert_eq!(all.len(), 2, "{all:?}");

    // An `i64` key, and a trusted target: the label, or the key when the label is blank.
    let n = repo
        .create_with::<ChIntNote>(Changeset::new().put(ChIntNote::TITLE, "one"))
        .await
        .unwrap();
    assert_eq!(
        rows(labels(repo, "ChIntNote", Actor::Anonymous, &[n.id.to_string()]).await),
        vec![(n.id.to_string(), "one".to_string())]
    );
    let blank = repo
        .create_with::<ChTag>(Changeset::new().put(ChTag::NAME, " "))
        .await
        .unwrap();
    assert_eq!(
        rows(labels(repo, "ChTag", Actor::Anonymous, &[blank.id.to_string()]).await),
        vec![(blank.id.to_string(), blank.id.to_string())]
    );

    // No label, or a parent-scoped target: not resolved.
    assert_eq!(
        labels(repo, "ChBare", Actor::System, &keys).await,
        ChoiceSet::None
    );
    assert_eq!(
        labels(repo, "ChSlot", Actor::System, &keys).await,
        ChoiceSet::None
    );
    // No key: an empty read, and still "resolved".
    assert!(rows(labels(repo, "ChTag", Actor::System, &[]).await).is_empty());
    // More than `LABELS_MAX` keys: the read stops at the cap, the rest read as hidden.
    let many: Vec<String> = std::iter::repeat_n(n.id.to_string(), LABELS_MAX + 5).collect();
    assert_eq!(
        rows(labels(repo, "ChIntNote", Actor::System, &many).await).len(),
        1
    );
}

/// `label_with` is the text of an option and of a by-key label, and it makes a target with no
/// label column offer a select. A blank result falls back to the key. A picker filter narrows
/// the rows, before the cap.
pub async fn case_label_with_and_filter(repo: &Repo) {
    let make = |code: &'static str, name: &'static str, stock: i64, active: bool| {
        repo.create_with::<ChSku>(
            Changeset::new()
                .put(ChSku::CODE, code)
                .put(ChSku::NAME, name)
                .put(ChSku::STOCK, stock)
                .put(ChSku::ACTIVE, active),
        )
    };
    let live = make("AB-1", "Widget", 12, true).await.unwrap();
    let retired = make("ZZ-9", "Relic", 0, false).await.unwrap();

    // A function names the rows, with no `#[rush(label)]` column.
    assert!((choice_source("ChSku").unwrap().has_label)());
    assert_eq!(ChSku::label_field(), None);
    let all = rows(load(repo, "ChSku", Actor::System).await);
    assert_eq!(
        all,
        vec![
            (
                live.id.to_string(),
                "AB-1 — Widget (12 in stock)".to_string()
            ),
            (
                retired.id.to_string(),
                "ZZ-9 — Relic (0 in stock)".to_string()
            ),
        ]
    );

    // The by-key loader (the text of a link) uses the same function.
    let keys = vec![live.id.to_string()];
    assert_eq!(
        rows(labels(repo, "ChSku", Actor::System, &keys).await),
        vec![(
            live.id.to_string(),
            "AB-1 — Widget (12 in stock)".to_string()
        )]
    );

    // A row filter keeps the active rows only.
    let source = choice_source("ChSku").unwrap();
    let only_active = onrush_orm::choices::erase_filter(ChSku::ACTIVE.eq(true));
    let got = rows(
        (source.load_where)(repo, Actor::System, Some(only_active))
            .await
            .unwrap(),
    );
    assert_eq!(
        got,
        vec![(
            live.id.to_string(),
            "AB-1 — Widget (12 in stock)".to_string()
        )]
    );
    // `None` is the unfiltered list.
    let none = rows(
        (source.load_where)(repo, Actor::System, None)
            .await
            .unwrap(),
    );
    assert_eq!(none.len(), 2);
}

pub async fn exercise(repo: &Repo) {
    case_label_with_and_filter(repo).await;
    case_trusted_rows_sorted_by_label(repo).await;
    case_no_label_no_select(repo).await;
    case_actor_scope(repo).await;
    case_int_key(repo).await;
    case_parent_scoped_is_none(repo).await;
    case_the_cap_is_not_a_cut(repo).await;
    // Last: it adds rows that the counting cases above do not expect.
    case_labels_by_key(repo).await;
}
