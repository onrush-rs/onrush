//! A bulk delete against the reference: the same rows removed one at a time with
//! `Repo::destroy`/`Repo::purge`, which Toasty's engine cascades. Each case builds one dataset
//! twice, runs the bulk delete on one copy and the single deletes on the other, and compares
//! every table of the fixture, row by row. Shared by the SQLite test (`bulk_cascade.rs`) and
//! the PostgreSQL lane (`postgres.rs`).
//!
//! The two copies have different generated keys, so a row is compared by its `tag`: each key
//! (and each foreign key that holds one) is replaced by the tag of the row it names.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};

use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Changeset, Filter, Repo, Resource, SiblingGuard, toasty};

const ALICE: i64 = 1;
const BOB: i64 = 2;

/// The root of most cases: children through `id` (required, nullable, two paths) and through
/// a unique `code` that is not the key.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcBoard {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[unique]
    pub code: String,
    #[rush(actor)]
    pub owner_id: i64,
    #[has_many]
    pub cards: onrush_orm::HasMany<BcCard>,
    #[has_many]
    pub stickers: onrush_orm::HasMany<BcSticker>,
    #[has_many]
    pub links: onrush_orm::HasMany<BcLink>,
    #[has_many(pair = board)]
    pub pins: onrush_orm::HasMany<BcPin>,
    #[has_many]
    pub comments: onrush_orm::HasMany<BcComment>,
}

/// A thread under a board: a required board key, and a nullable key to the comment it replies
/// to (a tree below a parent, as comments under a post).
#[derive(Clone, toasty::Model, Resource)]
pub struct BcComment {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_board_id: Uuid,
    #[index]
    pub reply_to_id: Option<Uuid>,
    #[belongs_to(key = bc_board_id, references = id)]
    pub bc_board: onrush_orm::BelongsTo<BcBoard>,
    #[belongs_to(key = reply_to_id, references = id)]
    pub reply_to: onrush_orm::BelongsTo<Option<BcComment>>,
    #[has_many(pair = reply_to)]
    pub replies: onrush_orm::HasMany<BcComment>,
}

/// A required, soft-deletable child of `BcBoard`, with children of its own.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcCard {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_board_id: Uuid,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[belongs_to(key = bc_board_id, references = id)]
    pub bc_board: onrush_orm::BelongsTo<BcBoard>,
    #[has_many]
    pub items: onrush_orm::HasMany<BcItem>,
    #[has_many]
    pub notes: onrush_orm::HasMany<BcNote>,
    #[has_many]
    pub links: onrush_orm::HasMany<BcLink>,
}

/// A required grandchild of `BcBoard`.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcItem {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_card_id: Uuid,
    #[belongs_to(key = bc_card_id, references = id)]
    pub bc_card: onrush_orm::BelongsTo<BcCard>,
}

/// A nullable grandchild of `BcBoard`: detached when its card goes.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcNote {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_card_id: Option<Uuid>,
    #[belongs_to(key = bc_card_id, references = id)]
    pub bc_card: onrush_orm::BelongsTo<Option<BcCard>>,
}

/// A nullable child of `BcBoard`: detached.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcSticker {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_board_id: Option<Uuid>,
    #[belongs_to(key = bc_board_id, references = id)]
    pub bc_board: onrush_orm::BelongsTo<Option<BcBoard>>,
}

/// Reached by two paths: deleted through its board, detached through its card.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcLink {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_board_id: Uuid,
    #[index]
    pub bc_card_id: Option<Uuid>,
    #[belongs_to(key = bc_board_id, references = id)]
    pub bc_board: onrush_orm::BelongsTo<BcBoard>,
    #[belongs_to(key = bc_card_id, references = id)]
    pub bc_card: onrush_orm::BelongsTo<Option<BcCard>>,
}

/// A child that references its board by `code`, not by key.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcPin {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub board_code: String,
    #[belongs_to(key = board_code, references = code)]
    pub board: onrush_orm::BelongsTo<BcBoard>,
}

/// An account with a required `has_one`: deleting the badge deletes the account and its logins.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcAccount {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[has_one]
    pub badge: onrush_orm::HasOne<BcBadge>,
    #[has_many]
    pub logins: onrush_orm::HasMany<BcLogin>,
}

/// The required `has_one` child of `BcAccount`.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcBadge {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[unique]
    pub bc_account_id: Uuid,
    #[belongs_to(key = bc_account_id, references = id)]
    pub bc_account: onrush_orm::BelongsTo<BcAccount>,
}

/// A plain child of `BcAccount`.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcLogin {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_account_id: Uuid,
    #[belongs_to(key = bc_account_id, references = id)]
    pub bc_account: onrush_orm::BelongsTo<BcAccount>,
}

/// A tree with a nullable parent key.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcTopic {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Option<Uuid>,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<Option<BcTopic>>,
    #[has_many(pair = up)]
    pub subs: onrush_orm::HasMany<BcTopic>,
}

/// A soft-deletable parent of soft-deletable children.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcFolder {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[has_many]
    pub files: onrush_orm::HasMany<BcFile>,
}

/// A soft-deletable child of `BcFolder`.
#[derive(Clone, toasty::Model, Resource)]
pub struct BcFile {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub bc_folder_id: Uuid,
    #[rush(soft_delete)]
    pub deleted_at: Option<i64>,
    #[belongs_to(key = bc_folder_id, references = id)]
    pub bc_folder: onrush_orm::BelongsTo<BcFolder>,
}

/// A chain of ten models, `BcD0` to `BcD9`: a cascade nine hops deep. The engine follows it to
/// the end.
#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_0"]
pub struct BcD0 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD1>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_1"]
pub struct BcD1 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD0>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD2>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_2"]
pub struct BcD2 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD1>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD3>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_3"]
pub struct BcD3 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD2>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD4>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_4"]
pub struct BcD4 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD3>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD5>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_5"]
pub struct BcD5 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD4>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD6>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_6"]
pub struct BcD6 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD5>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD7>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_7"]
pub struct BcD7 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD6>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD8>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_8"]
pub struct BcD8 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD7>,
    #[has_many(pair = up)]
    pub downs: onrush_orm::HasMany<BcD9>,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "bc_deep_9"]
pub struct BcD9 {
    #[key]
    #[auto]
    pub id: Uuid,
    pub tag: String,
    #[index]
    pub up_id: Uuid,
    #[belongs_to(key = up_id, references = id)]
    pub up: onrush_orm::BelongsTo<BcD8>,
}

pub const TABLES: [&str; 24] = [
    "bc_boards",
    "bc_comments",
    "bc_cards",
    "bc_items",
    "bc_notes",
    "bc_stickers",
    "bc_links",
    "bc_pins",
    "bc_accounts",
    "bc_badges",
    "bc_logins",
    "bc_topics",
    "bc_folders",
    "bc_files",
    "bc_deep_0",
    "bc_deep_1",
    "bc_deep_2",
    "bc_deep_3",
    "bc_deep_4",
    "bc_deep_5",
    "bc_deep_6",
    "bc_deep_7",
    "bc_deep_8",
    "bc_deep_9",
];

pub fn register(builder: onrush_orm::RepoBuilder) -> onrush_orm::RepoBuilder {
    builder
        .register::<BcBoard>()
        .register::<BcComment>()
        .register::<BcCard>()
        .register::<BcItem>()
        .register::<BcNote>()
        .register::<BcSticker>()
        .register::<BcLink>()
        .register::<BcPin>()
        .register::<BcAccount>()
        .register::<BcBadge>()
        .register::<BcLogin>()
        .register::<BcTopic>()
        .register::<BcFolder>()
        .register::<BcFile>()
        .register::<BcD0>()
        .register::<BcD1>()
        .register::<BcD2>()
        .register::<BcD3>()
        .register::<BcD4>()
        .register::<BcD5>()
        .register::<BcD6>()
        .register::<BcD7>()
        .register::<BcD8>()
        .register::<BcD9>()
}

pub async fn sqlite_repo() -> Repo {
    let repo = register(Repo::builder())
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

/// Remove every row of the fixture (raw SQL: no cascade, no notice). The tables hold foreign
/// keys, so a table that a child still references waits for a later pass.
pub async fn clear(repo: &Repo) {
    let mut conn = repo.db().connection().await.unwrap();
    let mut left: Vec<&str> = TABLES.to_vec();
    for _ in 0..TABLES.len() {
        let mut waiting = Vec::new();
        for table in left {
            if toasty::sql::statement(format!("DELETE FROM {table}"))
                .exec(&mut conn)
                .await
                .is_err()
            {
                waiting.push(table);
            }
        }
        left = waiting;
        if left.is_empty() {
            return;
        }
    }
    panic!("could not clear {left:?}");
}

// --- the dataset --------------------------------------------------------------------

async fn board(repo: &Repo, tag: &str, owner: i64) -> Uuid {
    repo.as_actor(Actor::user(owner))
        .create_with::<BcBoard>(
            Changeset::new()
                .put(BcBoard::TAG, tag)
                .put(BcBoard::CODE, format!("code-{tag}")),
        )
        .await
        .unwrap()
        .id
}

async fn card(repo: &Repo, tag: &str, board: Uuid) -> Uuid {
    repo.create_with::<BcCard>(
        Changeset::new()
            .put(BcCard::TAG, tag)
            .put(BcCard::BC_BOARD_ID, board),
    )
    .await
    .unwrap()
    .id
}

/// Every shape at once. Boards `b1`..`b4` (Alice owns `b1`, `b2`, `b4`; Bob owns `b3`), each
/// with cards, items, notes, stickers, links and pins; a link and a note that cross boards;
/// accounts with badges and logins; two trees; folders with files, some in the trash.
pub async fn build(repo: &Repo) {
    clear(repo).await;
    let mut boards = HashMap::new();
    for (tag, owner) in [("b1", ALICE), ("b2", ALICE), ("b3", BOB), ("b4", ALICE)] {
        boards.insert(tag, board(repo, tag, owner).await);
    }
    let mut cards = HashMap::new();
    for (tag, b) in [
        ("c1a", "b1"),
        ("c1b", "b1"),
        ("c2a", "b2"),
        ("c3a", "b3"),
        ("c4a", "b4"),
    ] {
        cards.insert(tag, card(repo, tag, boards[b]).await);
    }
    // A card in the trash is still a child of its board.
    assert!(repo.destroy::<BcCard>(cards["c1b"]).await.unwrap());
    for (tag, c) in [
        ("i1", "c1a"),
        ("i2", "c1a"),
        ("i3", "c1b"),
        ("i4", "c2a"),
        ("i5", "c3a"),
        ("i6", "c4a"),
    ] {
        repo.create_with::<BcItem>(
            Changeset::new()
                .put(BcItem::TAG, tag)
                .put(BcItem::BC_CARD_ID, cards[c]),
        )
        .await
        .unwrap();
    }
    for (tag, c) in [("n1", Some("c1a")), ("n2", Some("c3a")), ("n3", None)] {
        let mut cs = Changeset::new().put(BcNote::TAG, tag);
        if let Some(c) = c {
            cs = cs.put(BcNote::BC_CARD_ID, cards[c]);
        }
        repo.create_with::<BcNote>(cs).await.unwrap();
    }
    for (tag, b) in [("s1", "b1"), ("s2", "b2"), ("s3", "b3")] {
        repo.create_with::<BcSticker>(
            Changeset::new()
                .put(BcSticker::TAG, tag)
                .put(BcSticker::BC_BOARD_ID, boards[b]),
        )
        .await
        .unwrap();
    }
    // `l2` belongs to b3 but points at a card of b1; `l3` belongs to b1 and points at b3's card.
    for (tag, b, c) in [
        ("l1", "b1", Some("c1a")),
        ("l2", "b3", Some("c1a")),
        ("l3", "b1", Some("c3a")),
        ("l4", "b2", None),
        ("l5", "b4", Some("c2a")),
    ] {
        let mut cs = Changeset::new()
            .put(BcLink::TAG, tag)
            .put(BcLink::BC_BOARD_ID, boards[b]);
        if let Some(c) = c {
            cs = cs.put(BcLink::BC_CARD_ID, cards[c]);
        }
        repo.create_with::<BcLink>(cs).await.unwrap();
    }
    for (tag, b) in [("p1", "b1"), ("p2", "b2"), ("p3", "b3"), ("p4", "b1")] {
        repo.create_with::<BcPin>(
            Changeset::new()
                .put(BcPin::TAG, tag)
                .put(BcPin::BOARD_CODE, format!("code-{b}")),
        )
        .await
        .unwrap();
    }

    // Threads: k1 > (k2 > k3), k4 on b1; k5 on b2 replies to k2 (another board); k6 > k7 on b3.
    let mut comments: HashMap<&str, Uuid> = HashMap::new();
    for (tag, b, reply_to) in [
        ("k1", "b1", None),
        ("k2", "b1", Some("k1")),
        ("k3", "b1", Some("k2")),
        ("k4", "b1", None),
        ("k5", "b2", Some("k2")),
        ("k6", "b3", None),
        ("k7", "b3", Some("k6")),
    ] {
        let mut cs = Changeset::new()
            .put(BcComment::TAG, tag)
            .put(BcComment::BC_BOARD_ID, boards[b]);
        if let Some(r) = reply_to {
            cs = cs.put(BcComment::REPLY_TO_ID, comments[r]);
        }
        comments.insert(tag, repo.create_with::<BcComment>(cs).await.unwrap().id);
    }

    for n in 1..=3 {
        // The derive's `create` cannot insert a required `has_one` parent alone.
        let mut conn = repo.db().connection().await.unwrap();
        let account = BcAccount::create()
            .tag(format!("a{n}"))
            .badge(BcBadge::create().tag(format!("g{n}")))
            .exec(&mut conn)
            .await
            .unwrap();
        drop(conn);
        for k in 0..2 {
            repo.create_with::<BcLogin>(
                Changeset::new()
                    .put(BcLogin::TAG, format!("lg{n}{k}"))
                    .put(BcLogin::BC_ACCOUNT_ID, account.id),
            )
            .await
            .unwrap();
        }
    }

    // Two trees: r1 > (t1 > (t11, t12), t2), r2 > t3.
    let mut topics = HashMap::new();
    for (tag, up) in [
        ("r1", None),
        ("r2", None),
        ("t1", Some("r1")),
        ("t2", Some("r1")),
        ("t3", Some("r2")),
        ("t11", Some("t1")),
        ("t12", Some("t1")),
    ] {
        let mut cs = Changeset::new().put(BcTopic::TAG, tag);
        if let Some(up) = up {
            cs = cs.put(BcTopic::UP_ID, topics[up]);
        }
        topics.insert(tag, repo.create_with::<BcTopic>(cs).await.unwrap().id);
    }

    let mut folders = HashMap::new();
    for tag in ["f1", "f2", "f3"] {
        let id = repo
            .create_with::<BcFolder>(Changeset::new().put(BcFolder::TAG, tag))
            .await
            .unwrap()
            .id;
        folders.insert(tag, id);
    }
    for (tag, f, trashed) in [
        ("x1", "f1", false),
        ("x2", "f1", true),
        ("x3", "f2", false),
        ("x4", "f3", false),
    ] {
        let id = repo
            .create_with::<BcFile>(
                Changeset::new()
                    .put(BcFile::TAG, tag)
                    .put(BcFile::BC_FOLDER_ID, folders[f]),
            )
            .await
            .unwrap()
            .id;
        if trashed {
            assert!(repo.destroy::<BcFile>(id).await.unwrap());
        }
    }
    // Two chains through `BcD0`..`BcD9`: `d0` and `e0`.
    for head in ["d", "e"] {
        let mut up = repo
            .create_with::<BcD0>(Changeset::new().put(BcD0::TAG, format!("{head}0")))
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD1>(
                Changeset::new()
                    .put(BcD1::TAG, format!("{head}1"))
                    .put(BcD1::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD2>(
                Changeset::new()
                    .put(BcD2::TAG, format!("{head}2"))
                    .put(BcD2::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD3>(
                Changeset::new()
                    .put(BcD3::TAG, format!("{head}3"))
                    .put(BcD3::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD4>(
                Changeset::new()
                    .put(BcD4::TAG, format!("{head}4"))
                    .put(BcD4::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD5>(
                Changeset::new()
                    .put(BcD5::TAG, format!("{head}5"))
                    .put(BcD5::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD6>(
                Changeset::new()
                    .put(BcD6::TAG, format!("{head}6"))
                    .put(BcD6::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD7>(
                Changeset::new()
                    .put(BcD7::TAG, format!("{head}7"))
                    .put(BcD7::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD8>(
                Changeset::new()
                    .put(BcD8::TAG, format!("{head}8"))
                    .put(BcD8::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        up = repo
            .create_with::<BcD9>(
                Changeset::new()
                    .put(BcD9::TAG, format!("{head}9"))
                    .put(BcD9::UP_ID, up),
            )
            .await
            .unwrap()
            .id;
        let _ = up;
    }
    // f2 is in the trash; its file is not.
    assert!(repo.destroy::<BcFolder>(folders["f2"]).await.unwrap());
}

// --- the comparison ---------------------------------------------------------------

async fn rows<M: Resource + serde::Serialize>(repo: &Repo) -> Vec<serde_json::Value> {
    repo.query::<M>()
        .with_trashed()
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|row| serde_json::to_value(&row).unwrap())
        .collect()
}

/// Every row of every table, keys replaced by tags and timestamps by a marker, sorted.
pub async fn snapshot(repo: &Repo) -> BTreeMap<&'static str, Vec<String>> {
    let tables: Vec<(&'static str, Vec<serde_json::Value>)> = vec![
        ("bc_boards", rows::<BcBoard>(repo).await),
        ("bc_comments", rows::<BcComment>(repo).await),
        ("bc_cards", rows::<BcCard>(repo).await),
        ("bc_items", rows::<BcItem>(repo).await),
        ("bc_notes", rows::<BcNote>(repo).await),
        ("bc_stickers", rows::<BcSticker>(repo).await),
        ("bc_links", rows::<BcLink>(repo).await),
        ("bc_pins", rows::<BcPin>(repo).await),
        ("bc_accounts", rows::<BcAccount>(repo).await),
        ("bc_badges", rows::<BcBadge>(repo).await),
        ("bc_logins", rows::<BcLogin>(repo).await),
        ("bc_topics", rows::<BcTopic>(repo).await),
        ("bc_folders", rows::<BcFolder>(repo).await),
        ("bc_files", rows::<BcFile>(repo).await),
        ("bc_deep_0", rows::<BcD0>(repo).await),
        ("bc_deep_1", rows::<BcD1>(repo).await),
        ("bc_deep_2", rows::<BcD2>(repo).await),
        ("bc_deep_3", rows::<BcD3>(repo).await),
        ("bc_deep_4", rows::<BcD4>(repo).await),
        ("bc_deep_5", rows::<BcD5>(repo).await),
        ("bc_deep_6", rows::<BcD6>(repo).await),
        ("bc_deep_7", rows::<BcD7>(repo).await),
        ("bc_deep_8", rows::<BcD8>(repo).await),
        ("bc_deep_9", rows::<BcD9>(repo).await),
    ];
    let mut tags = HashMap::new();
    for (_, rows) in &tables {
        for row in rows {
            let id = row["id"].as_str().expect("a uuid key").to_string();
            let tag = row["tag"].as_str().expect("a tag").to_string();
            tags.insert(id, tag);
        }
    }
    let mut out = BTreeMap::new();
    for (table, rows) in tables {
        let mut rendered: Vec<String> = rows
            .into_iter()
            .map(|row| {
                let serde_json::Value::Object(map) = row else {
                    panic!("a row is an object")
                };
                let fields: Vec<String> = map
                    .into_iter()
                    .map(|(k, v)| {
                        let v = match v {
                            serde_json::Value::String(s) => match tags.get(&s) {
                                Some(tag) => format!("@{tag}"),
                                // A key that names a row no longer there.
                                None if Uuid::parse_str(&s).is_ok() => "@<gone>".to_string(),
                                None => s,
                            },
                            serde_json::Value::Number(_) if k == "deleted_at" => {
                                "<trashed>".to_string()
                            }
                            other => other.to_string(),
                        };
                        format!("{k}={v}")
                    })
                    .collect();
                fields.join(" ")
            })
            .collect();
        rendered.sort();
        out.insert(table, rendered);
    }
    out
}

/// One delete, run both ways.
pub struct Case {
    pub name: &'static str,
    /// The dataset; [`build`] for most cases.
    pub build: for<'a> fn(&'a Repo) -> futures_like::Boxed<'a, ()>,
    /// The bulk delete; returns the rows it reports.
    pub bulk: for<'a> fn(&'a Repo) -> futures_like::Boxed<'a, u64>,
    /// The same rows, one `destroy`/`purge` at a time; returns how many reported `true`.
    pub single: for<'a> fn(&'a Repo) -> futures_like::Boxed<'a, u64>,
}

impl Case {
    fn with_build(mut self, build: for<'a> fn(&'a Repo) -> futures_like::Boxed<'a, ()>) -> Self {
        self.build = build;
        self
    }
}

/// More rows than a notice names: 1003 tree roots, each with one child.
async fn build_wide(repo: &Repo) {
    clear(repo).await;
    for n in 0..1003 {
        let root = repo
            .create_with::<BcTopic>(Changeset::new().put(BcTopic::TAG, format!("w{n}")))
            .await
            .unwrap()
            .id;
        repo.create_with::<BcTopic>(
            Changeset::new()
                .put(BcTopic::TAG, format!("w{n}c"))
                .put(BcTopic::UP_ID, root),
        )
        .await
        .unwrap();
    }
}

pub mod futures_like {
    pub type Boxed<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
}

/// Run every case: build, bulk, snapshot; build, single deletes, snapshot; compare. Returns
/// the names of the cases that were run.
pub async fn differential(repo: &Repo) -> Vec<&'static str> {
    let mut ran = Vec::new();
    for case in cases() {
        (case.build)(repo).await;
        let before = snapshot(repo).await;
        let bulk_rows = (case.bulk)(repo).await;
        let bulk = snapshot(repo).await;
        (case.build)(repo).await;
        assert_eq!(
            snapshot(repo).await,
            before,
            "{}: the same dataset",
            case.name
        );
        let single_rows = (case.single)(repo).await;
        let single = snapshot(repo).await;
        assert_ne!(before, single, "{}: the case removes something", case.name);
        for table in single.keys() {
            assert_eq!(
                bulk[table], single[table],
                "{}: table {table} differs (bulk left, single right)",
                case.name
            );
        }
        assert_eq!(bulk_rows, single_rows, "{}: the row count", case.name);
        ran.push(case.name);
    }
    clear(repo).await;
    ran
}

async fn ids_of<M: Resource<Id = Uuid> + serde::Serialize>(
    repo: &Repo,
    filter: Filter<M>,
    trashed: bool,
) -> Vec<Uuid> {
    let mut q = repo.query::<M>().filter(filter);
    if trashed {
        q = q.with_trashed();
    }
    q.all()
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            let value = serde_json::to_value(&row).unwrap();
            Uuid::parse_str(value["id"].as_str().unwrap()).unwrap()
        })
        .collect()
}

/// `delete_unless_last` of the one row `filter` matches, against its single `destroy`.
macro_rules! unless_last {
    ($name:literal, $model:ty, $filter:expr, $guard:expr, $sibling:literal) => {
        Case {
            name: $name,
            build: |repo| Box::pin(build(repo)),
            bulk: |repo| {
                Box::pin(async move {
                    repo.query::<$model>()
                        .filter($filter)
                        .delete_unless_last($guard, $sibling)
                        .await
                        .unwrap()
                })
            },
            single: |repo| {
                Box::pin(async move {
                    let ids = ids_of::<$model>(repo, $filter, false).await;
                    assert_eq!(ids.len(), 1, "one row");
                    u64::from(repo.destroy::<$model>(ids[0]).await.unwrap())
                })
            },
        }
    };
}

macro_rules! case {
    ($name:literal, $model:ty, $filter:expr, $verb:ident, $one:ident, $trashed:expr) => {
        Case {
            name: $name,
            build: |repo| Box::pin(build(repo)),
            bulk: |repo| {
                Box::pin(async move {
                    let mut q = repo.query::<$model>().filter($filter);
                    if $trashed {
                        q = q.with_trashed();
                    }
                    q.$verb().await.unwrap()
                })
            },
            single: |repo| {
                Box::pin(async move {
                    let mut n = 0;
                    for id in ids_of::<$model>(repo, $filter, $trashed).await {
                        if repo.$one::<$model>(id).await.unwrap() {
                            n += 1;
                        }
                    }
                    n
                })
            },
        }
    };
}

fn tags<const N: usize>(list: [&str; N]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

pub fn cases() -> Vec<Case> {
    vec![
        case!(
            "boards b1 b2: every level, detach, two paths, a non-key reference",
            BcBoard,
            BcBoard::TAG.is_in(tags(["b1", "b2"])),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "comments: a reply and its own parent",
            BcComment,
            BcComment::TAG.is_in(tags(["k2", "k5"])),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "every board",
            BcBoard,
            BcBoard::TAG.ne("none"),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "boards chosen by a relation predicate on the children the cascade removes",
            BcBoard,
            BcBoard::CARDS.any(BcCard::TAG.like("c1%")),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "soft destroy_all of cards: no cascade",
            BcCard,
            BcCard::TAG.is_in(tags(["c1a", "c3a"])),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "purge_all of cards, the trashed one too",
            BcCard,
            BcCard::TAG.is_in(tags(["c1a", "c1b", "c3a"])),
            purge_all,
            purge,
            true
        ),
        case!(
            "badges: up a required has_one to the account, down to its logins",
            BcBadge,
            BcBadge::TAG.is_in(tags(["g1", "g2"])),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "accounts: the has_one badge and the logins",
            BcAccount,
            BcAccount::TAG.is_in(tags(["a1", "a3"])),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "tree roots",
            BcTopic,
            BcTopic::UP_ID.is_null(),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "a tree node and its own child",
            BcTopic,
            BcTopic::TAG.is_in(tags(["t1", "t11"])),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "every topic",
            BcTopic,
            BcTopic::TAG.ne("none"),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "purge_all of folders: files go for good, trashed ones too",
            BcFolder,
            BcFolder::TAG.is_in(tags(["f1", "f2"])),
            purge_all,
            purge,
            true
        ),
        case!(
            "a chain nine hops deep",
            BcD0,
            BcD0::TAG.eq("d0"),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "soft destroy_all of folders: no cascade",
            BcFolder,
            BcFolder::TAG.ne("none"),
            destroy_all,
            destroy,
            false
        ),
        case!(
            "past the notice caps: 1003 roots, 1003 detached children",
            BcTopic,
            BcTopic::UP_ID.is_null(),
            destroy_all,
            destroy,
            false
        )
        .with_build(|repo| Box::pin(build_wide(repo))),
        unless_last!(
            "delete_unless_last of a board that has siblings",
            BcBoard,
            BcBoard::TAG.eq("b1"),
            SiblingGuard::Require,
            "owner_id"
        ),
        unless_last!(
            "delete_unless_last of a badge: up to the account",
            BcBadge,
            BcBadge::TAG.eq("g2"),
            SiblingGuard::Waive,
            "bc_account_id"
        ),
        unless_last!(
            "delete_unless_last down a deep chain",
            BcD1,
            BcD1::TAG.eq("e1"),
            SiblingGuard::Waive,
            "up_id"
        ),
        Case {
            name: "an owner-scoped bulk destroy: Alice's boards only",
            build: |repo| Box::pin(build(repo)),
            bulk: |repo| {
                Box::pin(async move {
                    repo.as_actor(Actor::user(ALICE))
                        .query::<BcBoard>()
                        .unwrap()
                        .filter(BcBoard::TAG.is_in(tags(["b2", "b3", "b4"])))
                        .destroy_all()
                        .await
                        .unwrap()
                })
            },
            single: |repo| {
                Box::pin(async move {
                    let alice = repo.as_actor(Actor::user(ALICE));
                    let ids: Vec<Uuid> = alice
                        .query::<BcBoard>()
                        .unwrap()
                        .filter(BcBoard::TAG.is_in(tags(["b2", "b3", "b4"])))
                        .all()
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|b| b.id)
                        .collect();
                    let mut n = 0;
                    for id in ids {
                        if alice.destroy::<BcBoard>(id).await.unwrap() {
                            n += 1;
                        }
                    }
                    n
                })
            },
        },
    ]
}

/// PostgreSQL, `READ COMMITTED`: another transaction moves a board to Bob while Alice's bulk
/// destroy of her boards runs. The bulk delete must not remove a row that its scope no longer
/// matches when it deletes it, and so neither the board nor its children. A plain `DELETE …
/// WHERE owner_id = …` re-checks the row it waited for; the captured rows must be locked so
/// that the capture re-checks it too.
pub async fn case_a_row_moved_out_of_scope_during_a_bulk_cascade_stays(repo: &Repo) {
    build(repo).await;
    let b1 = repo
        .query::<BcBoard>()
        .filter(BcBoard::TAG.eq("b1"))
        .first()
        .await
        .unwrap()
        .unwrap()
        .id;
    let items_of_b1 = || async {
        repo.query::<BcItem>()
            .filter(BcItem::TAG.is_in(tags(["i1", "i2", "i3"])))
            .count()
            .await
            .unwrap()
    };
    assert_eq!(items_of_b1().await, 3);
    // The other transaction holds the row lock of b1, with Bob as the new owner.
    let mut conn = repo.db().connection().await.unwrap();
    let mut other = toasty::Executor::transaction(&mut conn).await.unwrap();
    toasty::sql::statement(format!(
        "UPDATE bc_boards SET owner_id = {BOB} WHERE id = '{b1}'"
    ))
    .exec(&mut other)
    .await
    .unwrap();
    let bulk = {
        let repo = repo.clone();
        tokio::spawn(async move {
            repo.as_actor(Actor::user(ALICE))
                .query::<BcBoard>()
                .unwrap()
                .filter(BcBoard::TAG.is_in(tags(["b1", "b2"])))
                .destroy_all()
                .await
        })
    };
    // Let the bulk delete reach the row lock, then commit the move.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    other.commit().await.unwrap();
    drop(conn);
    let n = bulk.await.unwrap().unwrap();
    assert_eq!(n, 1, "b2 only: b1 is Bob's when the delete reaches it");
    let row = repo.fetch::<BcBoard>(b1).await.unwrap().expect("b1 stays");
    assert_eq!(row.owner_id, BOB);
    assert_eq!(items_of_b1().await, 3, "and so do its children");
    clear(repo).await;
}
