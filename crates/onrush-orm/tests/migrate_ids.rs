//! U3: the i64 -> uuid SQLite migrator (`migrate_ids::to_uuid`, `check`, `IdMap`).
//!
//! The old database is built with raw DDL in the exact shape toasty wrote for `#[auto]`
//! i64 models (`"id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT`, `BIGINT` foreign keys),
//! because the migrator reads a file from before the move to uuid. The models below are the NEW, uuid-keyed
//! registry.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use onrush_orm::migrate_ids::{self, Destination, IdMap, Options, Orphans};
use onrush_orm::uuid::Uuid;
use onrush_orm::{Actor, Error, Repo, Resource, SortDir, Value, toasty};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

// ───────────────────────────── the new models ─────────────────────────────

#[derive(Clone, toasty::Model, Resource)]
struct User {
    #[key]
    #[auto]
    id: Uuid,
    #[unique]
    email: String,
    display: String,
}

/// Undeclared `user_id` (the generated auth tables' shape).
#[derive(Clone, toasty::Model, Resource)]
struct Passkey {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    label: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct RecoveryCode {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    code: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct ApiToken {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(private)]
    user_id: Uuid,
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(actor)]
    owner_id: Uuid,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[rush(created_at)]
    created_at: i64,
    attachment: String,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
    #[unique]
    ext: Uuid,
    parent_id: Option<Uuid>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    comment_id: Uuid,
    text: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Reaction {
    #[key]
    #[auto]
    id: Uuid,
    note_id: Uuid,
    emoji: String,
}

#[derive(Clone, toasty::Model, Resource)]
struct Tag {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

/// A join model: two references.
#[derive(Clone, toasty::Model, Resource)]
struct PostTag {
    #[key]
    #[auto]
    id: Uuid,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
    #[index]
    tag_id: Uuid,
    #[belongs_to(key = tag_id, references = id)]
    tag: toasty::Deferred<Tag>,
}

/// No `#[rush(created_at)]`: an app-stamped `created_secs` (`time_column`).
#[derive(Clone, toasty::Model, Resource)]
struct Event {
    #[key]
    #[auto]
    id: Uuid,
    created_secs: i64,
    label: String,
}

/// `post_id` uses 0 for "none" (next to a genuine orphan); `pin_key` embeds an id in text;
/// `far_id` points into another database.
#[derive(Clone, toasty::Model, Resource)]
struct Pin {
    #[key]
    #[auto]
    id: Uuid,
    post_id: Option<Uuid>,
    pin_key: String,
    far_id: Option<Uuid>,
}

/// Rows are not copied.
#[derive(Clone, toasty::Model, Resource)]
struct Bucket {
    #[key]
    #[auto]
    id: Uuid,
    bucket_key: String,
}

// ───────────────────────────── the old database ─────────────────────────────

const SEED: [u8; 32] = [7; 32];
const MINTED_SECS: u64 = 1_700_000_000;
const BIG: i64 = 3_000_000_000;

fn minted_at() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(MINTED_SECS)
}

fn int_table(name: &str, columns: &str) -> String {
    format!(
        "CREATE TABLE \"{name}\" (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, {columns})"
    )
}

fn old_ddl() -> Vec<String> {
    vec![
        int_table("users", "\"email\" TEXT NOT NULL, \"display\" TEXT NOT NULL"),
        "CREATE UNIQUE INDEX \"index_users_by_email\" ON \"users\" (\"email\")".into(),
        int_table("passkeys", "\"user_id\" BIGINT NOT NULL, \"label\" TEXT NOT NULL"),
        int_table("recovery_codes", "\"user_id\" BIGINT NOT NULL, \"code\" TEXT NOT NULL"),
        int_table("api_tokens", "\"user_id\" BIGINT NOT NULL, \"name\" TEXT NOT NULL"),
        int_table(
            "posts",
            "\"title\" TEXT NOT NULL, \"owner_id\" BIGINT NOT NULL, \"deleted_at\" BIGINT, \
             \"created_at\" BIGINT NOT NULL, \"attachment\" TEXT NOT NULL",
        ),
        int_table(
            "comments",
            "\"body\" TEXT NOT NULL, \"post_id\" BIGINT NOT NULL, \"ext\" BLOB NOT NULL, \"parent_id\" BIGINT",
        ),
        "CREATE INDEX \"index_comments_by_post_id\" ON \"comments\" (\"post_id\")".into(),
        "CREATE UNIQUE INDEX \"index_comments_by_ext\" ON \"comments\" (\"ext\")".into(),
        int_table("notes", "\"comment_id\" BIGINT NOT NULL, \"text\" TEXT NOT NULL"),
        int_table("reactions", "\"note_id\" BIGINT NOT NULL, \"emoji\" TEXT NOT NULL"),
        int_table("tags", "\"name\" TEXT NOT NULL"),
        int_table("post_tags", "\"post_id\" BIGINT NOT NULL, \"tag_id\" BIGINT NOT NULL"),
        "CREATE INDEX \"index_post_tags_by_post_id\" ON \"post_tags\" (\"post_id\")".into(),
        "CREATE INDEX \"index_post_tags_by_tag_id\" ON \"post_tags\" (\"tag_id\")".into(),
        int_table("events", "\"created_secs\" BIGINT NOT NULL, \"label\" TEXT NOT NULL"),
        int_table(
            "pins",
            "\"post_id\" BIGINT, \"pin_key\" TEXT NOT NULL, \"far_id\" BIGINT",
        ),
        int_table("buckets", "\"bucket_key\" TEXT NOT NULL"),
        // Non-model tables.
        "CREATE TABLE onrush_jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, \
         queue TEXT NOT NULL, args TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'available', \
         lease BIGINT NOT NULL DEFAULT 0, attempt BIGINT NOT NULL DEFAULT 0, \
         max_attempts BIGINT NOT NULL DEFAULT 5, unique_key TEXT, error TEXT, \
         inserted_at TEXT NOT NULL, scheduled_at TEXT NOT NULL, attempted_at TEXT, finished_at TEXT)"
            .into(),
        "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, applied_at INTEGER NOT NULL)".into(),
        "CREATE TABLE _litestream_seq (id INTEGER PRIMARY KEY, seq INTEGER)".into(),
        "CREATE TABLE _litestream_lock (id INTEGER)".into(),
    ]
}

fn old_data(live_job_args: &str) -> String {
    let blob = |n: u8| format!("x'{}'", format!("{n:02x}").repeat(16));
    let mut sql = String::new();
    sql.push_str(&format!(
        "INSERT INTO users (id, email, display) VALUES (1, 'alice@x', 'Alice'), (2, 'bob@x', 'Bob'), ({BIG}, 'carol@x', 'Carol');
         INSERT INTO passkeys (user_id, label) VALUES (1, 'laptop'), ({BIG}, 'phone');
         INSERT INTO recovery_codes (user_id, code) VALUES (2, 'abcd-efgh');
         INSERT INTO api_tokens (user_id, name) VALUES (1, 'ci');
         INSERT INTO posts (id, title, owner_id, deleted_at, created_at, attachment) VALUES
            (1, 'p1', 1, NULL, 1600000500, 'posts/1/cover/abc.bin'),
            (2, 'p2', 2, NULL, 1600000100, 'posts/2/cover/def.bin'),
            (3, 'p3', {BIG}, NULL, 1600000100, ''),
            (4, 'p4', 1, 1600001000, 1600000700, '');
         INSERT INTO comments (id, body, post_id, ext, parent_id) VALUES
            (1, 'c1', 1, {}, NULL),
            (2, 'c2', 1, {}, 1),
            (3, 'c3', 2, {}, 999),
            (4, 'c4 orphan', 777, {}, NULL),
            (5, 'c5 child of the orphan', 4, {}, 4);
         INSERT INTO notes (id, comment_id, text) VALUES (1, 4, 'on the orphan'), (2, 1, 'fine');
         INSERT INTO reactions (id, note_id, emoji) VALUES (1, 1, 'x'), (2, 2, 'y');
         INSERT INTO tags (id, name) VALUES (1, 'rust'), (2, 'web');
         INSERT INTO post_tags (post_id, tag_id) VALUES (1, 1), (1, 2), (2, 1);
         INSERT INTO events (id, created_secs, label) VALUES (1, 1650000000, 'e1'), (2, 1640000000, 'e2'), (3, 0, 'e3');
         INSERT INTO pins (id, post_id, pin_key, far_id) VALUES
            (1, 0, 'post:1:pinned', 5),
            (2, 2, 'post:2:pinned', NULL),
            (3, 999, 'post:3:pinned', NULL);
         INSERT INTO buckets (bucket_key) VALUES ('a'), ('b');
         INSERT INTO onrush_jobs (name, queue, args, state, inserted_at, scheduled_at) VALUES
            ('done', 'default', '{{\"post_id\":1}}', 'completed', 't', 't'),
            ('live', 'default', '{live_job_args}', 'available', 't', 't');
         INSERT INTO schema_migrations (version, applied_at) VALUES ('1', 1);
         INSERT INTO _litestream_seq (id, seq) VALUES (1, 9);
         INSERT INTO _litestream_lock (id) VALUES (1);",
        blob(1),
        blob(2),
        blob(3),
        blob(4),
        blob(5),
    ));
    sql
}

/// The scratch directory of one test, removed when the test ends (also when it fails).
struct Dirs {
    root: PathBuf,
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Dirs {
    fn new(tag: &str) -> Self {
        let root = onrush_test::unique_temp_dir(&format!("migrate-ids-{tag}"));
        std::fs::create_dir_all(&root).unwrap();
        Self { root }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
    /// The old i64 database.
    fn old(&self, live_job_args: &str) -> PathBuf {
        let path = self.path("old.db");
        let conn = Connection::open(&path).unwrap();
        for ddl in old_ddl() {
            conn.execute(&ddl, []).unwrap();
        }
        conn.execute_batch(&old_data(live_job_args)).unwrap();
        path
    }
    /// A second, already migrated file whose map holds `shipments` 5.
    fn other(&self) -> (PathBuf, Uuid) {
        let path = self.path("other.db");
        let id = Uuid::now_v7();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE onrush_id_map (table_name TEXT NOT NULL, old_id INTEGER NOT NULL, \
             new_id BLOB NOT NULL, PRIMARY KEY (table_name, old_id), UNIQUE (new_id))",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO onrush_id_map VALUES ('shipments', 5, ?1)",
            [id.as_bytes().as_slice()],
        )
        .unwrap();
        (path, id)
    }
}

fn sha(path: &Path) -> String {
    Sha256::digest(std::fs::read(path).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Every file in the directory with its hash.
fn snapshot_dir(dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                sha(&p),
            )
        })
        .collect()
}

/// Every file and directory below `dir` (recursively) with its hash.
fn snapshot_tree(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                out.insert(rel, "<dir>".into());
                walk(root, &p, out);
            } else {
                out.insert(rel, sha(&p));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// A run that succeeds on the fixture, with every declaration the plan lists.
fn base(other: &Path) -> Options {
    base_with(other, true)
}

/// [`base`], optionally without `skip_table("schema_migrations")`.
fn base_with(other: &Path, skip_ledger: bool) -> Options {
    base_custom(other, skip_ledger, Some(Orphans::DropRow), false)
}

/// [`base_with`], with `comment_post` the policy named for `comments.post_id` (`None`: none is
/// named, so the default applies) and `selective_hook` a `Pin` hook that rewrites only the
/// rows that point into the other database.
fn base_custom(
    other: &Path,
    skip_ledger: bool,
    comment_post: Option<Orphans>,
    selective_hook: bool,
) -> Options {
    let far = IdMap::open(other).unwrap();
    let options = Options::new()
        .seed(SEED, minted_at())
        .user_model::<User>()
        .reference::<Passkey, User>("user_id")
        .reference::<RecoveryCode, User>("user_id")
        .reference::<ApiToken, User>("user_id")
        .reference::<Comment, Comment>("parent_id")
        .reference::<Note, Comment>("comment_id")
        .reference::<Reaction, Note>("note_id")
        .reference::<Pin, Post>("post_id")
        .zero_is_null::<Pin>("post_id")
        .orphans::<Comment>("parent_id", Orphans::SetNull)
        .orphans::<Note>("comment_id", Orphans::DropRow)
        .orphans::<Reaction>("note_id", Orphans::DropRow)
        .orphans::<Pin>("post_id", Orphans::SetNull)
        .time_column::<Event>("created_secs")
        .rewrite::<Pin>(&["pin_key", "far_id"], move |row, maps| {
            let key = row.text("pin_key")?.unwrap();
            if selective_hook && row.int("far_id")?.is_none() {
                // Returned as it was: not a change.
                return Ok(vec![Value::Text(key), Value::Null]);
            }
            let n: i64 = key
                .strip_prefix("post:")
                .and_then(|r| r.strip_suffix(":pinned"))
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| Error::internal(format!("unparseable key {key}")))?;
            let post = maps
                .new_id("posts", n)
                .ok_or_else(|| Error::internal(format!("no post {n}")))?;
            let far_id = match row.int("far_id")? {
                Some(n) => Value::Uuid(
                    far.new_id("shipments", n)
                        .ok_or_else(|| Error::internal("no shipment"))?,
                ),
                None => Value::Null,
            };
            Ok(vec![Value::Text(format!("post:{post}:pinned")), far_id])
        })
        .drop_rows::<Bucket>()
        .copy_table("onrush_jobs")
        .skip_table("_litestream_seq")
        .skip_table("_litestream_lock")
        .stamp("app_version", "1.2.3");
    let options = match comment_post {
        Some(policy) => options.orphans::<Comment>("post_id", policy),
        None => options,
    };
    if skip_ledger {
        options.skip_table("schema_migrations")
    } else {
        options
    }
}

async fn run(dirs: &Dirs, options: Options) -> onrush_orm::Result<migrate_ids::Report> {
    migrate_ids::to_uuid(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        options,
    )
    .await
}

async fn refusal(dirs: &Dirs, options: Options) -> String {
    let err = run(dirs, options)
        .await
        .expect_err("the run must be refused");
    let msg = err.to_string();
    // A refusal leaves no work file and no new database.
    assert!(
        !dirs.path("new.db").exists(),
        "refused, yet new.db exists: {msg}"
    );
    for leftover in ["new.db.onrush-migrating", "new.db.onrush-snapshot"] {
        assert!(
            !dirs.path(leftover).exists(),
            "{leftover} left behind: {msg}"
        );
    }
    msg
}

async fn open_new(path: &Path) -> Repo {
    let repo = Repo::builder()
        .register_all()
        .connect(&format!("sqlite:{}", path.display()))
        .await
        .unwrap();
    repo.check_schema().await.unwrap();
    repo
}

fn ms_of(id: Uuid) -> u64 {
    id.as_bytes()[..6]
        .iter()
        .fold(0u64, |a, b| (a << 8) | u64::from(*b))
}

fn id_of(conn: &Connection, table: &str, old: i64) -> Uuid {
    let bytes: Vec<u8> = conn
        .query_row(
            "SELECT new_id FROM onrush_id_map WHERE table_name = ?1 AND old_id = ?2",
            rusqlite::params![table, old],
            |r| r.get(0),
        )
        .unwrap();
    Uuid::from_slice(&bytes).unwrap()
}

// ───────────────────────────── Create ─────────────────────────────

#[tokio::test]
async fn create_migrates_the_whole_graph() {
    let dirs = Dirs::new("create");
    let old = dirs.old("{}");
    let (other, far_id) = dirs.other();
    let old_hash = sha(&old);

    let report = run(&dirs, base(&other)).await.unwrap();
    let text = report.to_string();
    assert!(text.contains("posts: 4 rows"), "{text}");

    // The old file is untouched.
    assert_eq!(sha(&old), old_hash);
    // Only the new file remains beside it.
    assert!(!dirs.path("new.db.onrush-migrating").exists());
    assert!(!dirs.path("new.db.onrush-snapshot").exists());
    assert!(!dirs.path("new.db-wal").exists());
    assert!(!dirs.path("new.db-shm").exists());

    // The app boots on it: connect plus check_schema.
    let repo = open_new(&dirs.path("new.db")).await;

    // Uuid order equals old-id order, in every table.
    let posts = repo
        .query::<Post>()
        .order_by(Post::ID, SortDir::Asc)
        .with_trashed()
        .all()
        .await
        .unwrap();
    assert_eq!(
        posts.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
        ["p1", "p2", "p3", "p4"]
    );
    // The `#[rush(created_at)]` column supplies the timestamps, raised to never go back.
    assert_eq!(ms_of(posts[0].id), 1_600_000_500_000);
    assert_eq!(ms_of(posts[1].id), 1_600_000_500_000);
    assert_eq!(ms_of(posts[2].id), 1_600_000_500_000);
    assert_eq!(ms_of(posts[3].id), 1_600_000_700_000);
    // Soft-deleted rows keep `deleted_at` and stay restorable.
    assert_eq!(posts[3].deleted_at, Some(1_600_001_000));
    // The attachment key is copied verbatim.
    assert_eq!(posts[0].attachment, "posts/1/cover/abc.bin");

    // `time_column` supplies the uuids of a model with no `#[rush(created_at)]`.
    let events = repo
        .query::<Event>()
        .order_by(Event::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        events.iter().map(|e| e.label.as_str()).collect::<Vec<_>>(),
        ["e1", "e2", "e3"]
    );
    assert!(events.iter().all(|e| ms_of(e.id) == 1_650_000_000_000));

    // A model with neither mints from the run's start.
    let tags = repo
        .query::<Tag>()
        .order_by(Tag::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert!(tags.iter().all(|t| ms_of(t.id) == MINTED_SECS * 1000));
    assert_eq!(tags.len(), 2);

    // Every reference follows the map; the 3_000_000_000 id survives.
    let users = repo
        .query::<User>()
        .order_by(User::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        users.iter().map(|u| u.display.as_str()).collect::<Vec<_>>(),
        ["Alice", "Bob", "Carol"]
    );
    let carol = users[2].id;
    let pk = repo
        .query::<Passkey>()
        .order_by(Passkey::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(pk[0].user_id, users[0].id);
    assert_eq!(pk[1].user_id, carol);
    assert_eq!(
        repo.list::<RecoveryCode>().await.unwrap()[0].user_id,
        users[1].id
    );
    assert_eq!(
        repo.list::<ApiToken>().await.unwrap()[0].user_id,
        users[0].id
    );

    // Includes and the actor scope return the old graph.
    let with_comments = repo
        .query::<Post>()
        .preload(Post::COMMENTS)
        .order_by(Post::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(with_comments[0].comments.get().len(), 2);
    assert_eq!(with_comments[1].comments.get().len(), 1);
    // Relation filters follow the rewritten foreign keys: p2 holds c3, p3 holds nothing.
    let with_c3 = repo
        .query::<Post>()
        .filter(Post::COMMENTS.any(Comment::BODY.eq("c3".to_string())))
        .all()
        .await
        .unwrap();
    assert_eq!(
        with_c3.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
        ["p2"]
    );
    let childless = repo
        .query::<Post>()
        .filter(Post::COMMENTS.none(Comment::BODY.like("%".to_string())))
        .with_trashed()
        .all()
        .await
        .unwrap();
    assert_eq!(
        childless
            .iter()
            .map(|p| p.title.as_str())
            .collect::<Vec<_>>(),
        ["p3"]
    );
    let mine = repo
        .as_actor(Actor::user(users[0].id))
        .list::<Post>()
        .await
        .unwrap();
    assert_eq!(
        mine.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
        ["p1"]
    );
    let carols = repo
        .as_actor(Actor::user(carol))
        .list::<Post>()
        .await
        .unwrap();
    assert_eq!(carols.len(), 1);
    assert_eq!(carols[0].title, "p3");

    // Orphans: c4 (post 777) is dropped, and so is everything under it; c3's parent 999 and
    // c5's now-missing parent are nulled.
    let comments = repo
        .query::<Comment>()
        .order_by(Comment::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        comments.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
        ["c1", "c2", "c3", "c5 child of the orphan"]
    );
    assert_eq!(comments[1].parent_id, Some(comments[0].id));
    assert_eq!(comments[2].parent_id, None);
    assert_eq!(comments[3].parent_id, None);
    // The BLOB uuid column is copied verbatim.
    assert_eq!(comments[0].ext.as_bytes(), &[1u8; 16]);
    let notes = repo.list::<Note>().await.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].comment_id, comments[0].id);
    let reactions = repo.list::<Reaction>().await.unwrap();
    assert_eq!(
        reactions.len(),
        1,
        "the grandchild of a dropped row is dropped too"
    );

    // The join model.
    let pt = repo.list::<PostTag>().await.unwrap();
    assert_eq!(pt.len(), 3);
    assert!(pt.iter().all(|r| posts.iter().any(|p| p.id == r.post_id)));

    // Zero sentinel -> NULL, the genuine orphan next to it is nulled by its policy, the
    // embedded text key names the new uuid, and the cross-file column holds the uuid read
    // through `IdMap::open`.
    let pins = repo
        .query::<Pin>()
        .order_by(Pin::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(pins[0].post_id, None);
    assert_eq!(pins[1].post_id, Some(posts[1].id));
    assert_eq!(pins[2].post_id, None);
    assert_eq!(pins[0].pin_key, format!("post:{}:pinned", posts[0].id));
    assert_eq!(pins[1].pin_key, format!("post:{}:pinned", posts[1].id));
    assert_eq!(pins[0].far_id, Some(far_id));
    assert_eq!(pins[1].far_id, None);

    // The drop_rows table exists and is empty.
    assert_eq!(repo.count::<Bucket>().await.unwrap(), 0);

    // The id map and the stamp.
    let conn = Connection::open(dirs.path("new.db")).unwrap();
    assert_eq!(id_of(&conn, "users", BIG), carol);
    assert_eq!(id_of(&conn, "posts", 1), posts[0].id);
    let dup: i64 = conn
        .query_row(
            "SELECT count(*) - count(DISTINCT new_id) FROM onrush_id_map",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dup, 0);
    let in_map: i64 = conn
        .query_row(
            "SELECT count(*) FROM onrush_id_map WHERE table_name = 'comments'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_map, 4);
    let stamp: BTreeMap<String, String> = conn
        .prepare("SELECT key, value FROM onrush_id_migration")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(stamp["migrated_at"], MINTED_SECS.to_string());
    assert_eq!(stamp["source_sha256"], old_hash);
    assert_eq!(stamp["app_version"], "1.2.3");
    assert!(!stamp["onrush_version"].is_empty());

    // Non-model tables: onrush_jobs copied with its i64 ids, the rest skipped.
    let jobs: i64 = conn
        .query_row("SELECT count(*) FROM onrush_jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(jobs, 2);
    for skipped in ["schema_migrations", "_litestream_seq", "_litestream_lock"] {
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = ?1",
                [skipped],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "{skipped} must not be copied");
    }

    // The report names what happened.
    assert_eq!(
        report
            .orphans_dropped
            .iter()
            .filter(|o| o.table == "comments")
            .count(),
        1
    );
    assert_eq!(
        report.orphans_nulled.len(),
        3,
        "{:?}",
        report.orphans_nulled
    );
    assert_eq!(report.dropped_tables, ["buckets"]);
    assert_eq!(report.copied_tables, [("onrush_jobs".to_string(), 2)]);
    let pin_ref = report
        .references
        .iter()
        .find(|r| r.table == "pins" && r.column == "post_id")
        .unwrap();
    assert_eq!((pin_ref.zeros, pin_ref.orphans), (1, 1));
    assert!(report.verification.len() >= 4);

    // IdMap::open reads the migrated file's map back.
    let map = IdMap::open(&dirs.path("new.db")).unwrap();
    assert_eq!(map.new_id("users", BIG), Some(carol));
    assert_eq!(map.new_id("users", 424_242), None);
    assert!(!map.is_empty());
}

#[tokio::test]
async fn a_migrated_file_can_be_migrated_again_only_from_its_own_old_form() {
    let dirs = Dirs::new("twice");
    dirs.old("{}");
    let (other, _) = dirs.other();
    run(&dirs, base(&other)).await.unwrap();
    // The result is "already migrated": it is no valid source.
    let again = migrate_ids::to_uuid(
        Repo::builder().register_all(),
        &dirs.path("new.db"),
        &dirs.path("again.db"),
        base(&other),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        again.contains("migrated already") || again.contains("onrush_id_map"),
        "{again}"
    );
}

// ───────────────────────────── determinism ─────────────────────────────

#[tokio::test]
async fn seeded_runs_mint_identical_ids_and_unseeded_runs_differ() {
    async fn ids(tag: &str, seeded: bool) -> Vec<(String, i64, Vec<u8>)> {
        let dirs = Dirs::new(tag);
        dirs.old("{}");
        let (other, _) = dirs.other();
        let mut options = base(&other);
        if !seeded {
            // Same options, no seed: the clock and the OS RNG.
            options = Options::new()
                .user_model::<User>()
                .reference::<Passkey, User>("user_id")
                .reference::<RecoveryCode, User>("user_id")
                .reference::<ApiToken, User>("user_id")
                .reference::<Comment, Comment>("parent_id")
                .reference::<Note, Comment>("comment_id")
                .reference::<Reaction, Note>("note_id")
                .reference::<Pin, Post>("post_id")
                .zero_is_null::<Pin>("post_id")
                .on_orphan(Orphans::SetNull)
                .orphans::<Comment>("post_id", Orphans::DropRow)
                .orphans::<Note>("comment_id", Orphans::DropRow)
                .orphans::<Reaction>("note_id", Orphans::DropRow)
                .rewrite::<Pin>(&["pin_key", "far_id"], |row, _| {
                    Ok(vec![
                        Value::Text(row.text("pin_key")?.unwrap()),
                        Value::Null,
                    ])
                })
                .drop_rows::<Bucket>()
                .copy_table("onrush_jobs")
                .skip_table("schema_migrations")
                .skip_table("_litestream_seq")
                .skip_table("_litestream_lock");
        }
        run(&dirs, options).await.unwrap();
        let conn = Connection::open(dirs.path("new.db")).unwrap();
        conn.prepare(
            "SELECT table_name, old_id, new_id FROM onrush_id_map ORDER BY table_name, old_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
    assert_eq!(ids("seed-a", true).await, ids("seed-b", true).await);
    assert_ne!(ids("free-a", false).await, ids("free-b", false).await);
}

// ───────────────────────────── check writes nothing ─────────────────────────────

#[tokio::test]
async fn check_creates_no_file_and_reports_the_plan() {
    let dirs = Dirs::new("check");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let before = snapshot_dir(&dirs.root);
    let report = migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        base(&other),
    )
    .await
    .unwrap();
    assert!(report.dry_run);
    assert_eq!(snapshot_dir(&dirs.root), before, "check must write nothing");
    // The orphan and zero counts are there so the policies can be chosen before the real run.
    let pin = report
        .references
        .iter()
        .find(|r| r.table == "pins" && r.column == "post_id")
        .unwrap();
    assert_eq!((pin.zeros, pin.orphans), (1, 1));
    let comment = report
        .references
        .iter()
        .find(|r| r.table == "comments" && r.column == "post_id")
        .unwrap();
    assert_eq!(comment.orphans, 1);
}

// ───────────────────────────── Prepared ─────────────────────────────

/// Build a "prepared" destination the way an app's own migrations would: the registry's tables
/// (toasty's DDL) with a DEFAULT clause on one column and a ledger that records the baseline.
async fn prepared(dirs: &Dirs) -> PathBuf {
    let scratch = dirs.path("scratch.db");
    let repo = Repo::builder()
        .register_all()
        .connect(&format!("sqlite:{}", scratch.display()))
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    drop(repo);
    let ddl: Vec<String> = {
        let conn = Connection::open(&scratch).unwrap();
        conn.prepare(
            "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'",
        )
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let path = dirs.path("new.db");
    let conn = Connection::open(&path).unwrap();
    for stmt in ddl {
        let stmt = stmt.replace(
            "\"label\" TEXT NOT NULL",
            "\"label\" TEXT NOT NULL DEFAULT 'none'",
        );
        conn.execute(&stmt, []).unwrap();
    }
    conn.execute_batch(
        "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, applied_at INTEGER NOT NULL);
         INSERT INTO schema_migrations VALUES ('20261023000000_uuid_baseline', 1790000000);",
    )
    .unwrap();
    drop(conn);
    std::fs::remove_file(&scratch).ok();
    for ext in ["-wal", "-shm"] {
        std::fs::remove_file(format!("{}{ext}", scratch.display())).ok();
    }
    path
}

fn prepared_options(other: &Path) -> Options {
    base(other).destination(Destination::Prepared)
}

#[tokio::test]
async fn prepared_destination_keeps_its_defaults_and_its_ledger() {
    let dirs = Dirs::new("prepared");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    // `copy_table` for the ledger would be refused; the destination's own stays, the old is skipped.
    let report = run(&dirs, prepared_options(&other)).await.unwrap();
    assert_eq!(report.destination, Destination::Prepared);

    let conn = Connection::open(&new).unwrap();
    // The ledger rows are unchanged.
    let ledger: Vec<String> = conn
        .prepare("SELECT version FROM schema_migrations")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ledger, ["20261023000000_uuid_baseline"]);
    // A raw INSERT that names only the non-default columns succeeds: the DEFAULT survived.
    let user = id_of(&conn, "users", 1);
    conn.execute(
        "INSERT INTO passkeys (id, user_id) VALUES (?1, ?2)",
        rusqlite::params![
            Uuid::now_v7().as_bytes().as_slice(),
            user.as_bytes().as_slice()
        ],
    )
    .unwrap();
    let label: String = conn
        .query_row(
            "SELECT label FROM passkeys ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(label, "none");
    drop(conn);

    assert!(!dirs.path("new.db-wal").exists() && !dirs.path("new.db-shm").exists());
    let repo = open_new(&new).await;
    assert_eq!(
        repo.count::<Post>().await.unwrap(),
        3,
        "soft-deleted p4 is hidden from the default read"
    );
}

#[tokio::test]
async fn a_failed_prepared_run_leaves_the_prepared_file_byte_identical() {
    let dirs = Dirs::new("prepared-fail");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    let before = sha(&new);
    let options = prepared_options(&other).rewrite::<Event>(&["label"], |row, _| {
        Err(Error::internal(format!("boom at {}", row.old_id())))
    });
    let err = run(&dirs, options).await.unwrap_err().to_string();
    assert!(
        err.contains("events") && err.contains("old id 1") && err.contains("boom"),
        "{err}"
    );
    assert_eq!(sha(&new), before);
    assert!(!dirs.path("new.db.onrush-migrating").exists());
    assert!(!dirs.path("new.db.onrush-snapshot").exists());
}

/// Delete the snapshot and work files (and their sidecars) of `new.db`, as a second run's
/// cleanup would.
fn remove_side_files(dir: PathBuf) {
    for base in ["new.db.onrush-migrating", "new.db.onrush-snapshot"] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(dir.join(format!("{base}{suffix}")));
        }
    }
}

#[tokio::test]
async fn a_work_file_removed_mid_run_is_never_installed_as_an_empty_database() {
    // Create: nothing may appear at new.db.
    let dirs = Dirs::new("vanish-create");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let dir = dirs.path("");
    let options = base(&other).rewrite::<Event>(&["label"], move |row, _| {
        remove_side_files(dir.clone());
        Ok(vec![Value::Text(row.text("label")?.unwrap())])
    });
    let err = run(&dirs, options).await;
    assert!(err.is_err(), "reported success for a vanished work file");
    assert!(!dirs.path("new.db").exists());
    assert!(!dirs.path("new.db.onrush-lock").exists());

    // Prepared: the app's file stays byte-identical.
    let dirs = Dirs::new("vanish-prepared");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    let before = sha(&new);
    let dir = dirs.path("");
    let options = prepared_options(&other).rewrite::<Event>(&["label"], move |row, _| {
        remove_side_files(dir.clone());
        Ok(vec![Value::Text(row.text("label")?.unwrap())])
    });
    assert!(run(&dirs, options).await.is_err());
    assert_eq!(sha(&new), before);
    assert!(!dirs.path("new.db.onrush-lock").exists());
}

#[tokio::test]
async fn a_second_run_is_refused_and_touches_nothing_of_the_first() {
    let dirs = Dirs::new("second-run");
    dirs.old("{}");
    let (other, _) = dirs.other();
    // Another run holds the claim and has its side files in place.
    std::fs::write(dirs.path("new.db.onrush-lock"), b"").unwrap();
    std::fs::write(dirs.path("new.db.onrush-snapshot"), b"theirs").unwrap();
    std::fs::write(dirs.path("new.db.onrush-migrating"), b"theirs").unwrap();
    let err = run(&dirs, base(&other)).await.unwrap_err().to_string();
    assert!(
        err.contains("onrush-lock") && err.contains("another"),
        "{err}"
    );
    for f in ["onrush-lock", "onrush-snapshot", "onrush-migrating"] {
        assert!(
            dirs.path(&format!("new.db.{f}")).exists(),
            "{f} was deleted by a refused run"
        );
    }
    assert!(!dirs.path("new.db").exists());
    // `check` refuses the same way and writes nothing.
    assert!(
        migrate_ids::check(
            Repo::builder().register_all(),
            &dirs.path("old.db"),
            &dirs.path("new.db"),
            base(&other)
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn prepared_refusals() {
    // A missing file.
    let dirs = Dirs::new("prep-missing");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let err = run(&dirs, prepared_options(&other))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Prepared") && err.contains("exist"), "{err}");

    // A model table holding rows.
    let dirs = Dirs::new("prep-rows");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    Connection::open(&new)
        .unwrap()
        .execute(
            "INSERT INTO tags (id, name) VALUES (x'00112233445566778899aabbccddeeff', 'x')",
            [],
        )
        .unwrap();
    let err = run(&dirs, prepared_options(&other))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("tags") && err.contains("must be empty"),
        "{err}"
    );

    // A schema that does not match the registry.
    let dirs = Dirs::new("prep-schema");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    Connection::open(&new)
        .unwrap()
        .execute("ALTER TABLE tags ADD COLUMN extra TEXT", [])
        .unwrap();
    let err = run(&dirs, prepared_options(&other))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("tags") && err.contains("extra"), "{err}");

    // A -wal beside it.
    let dirs = Dirs::new("prep-wal");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    std::fs::write(format!("{}-wal", new.display()), b"").unwrap();
    let err = run(&dirs, prepared_options(&other))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("-wal"), "{err}");

    // A copy_table onto its ledger (no skip_table for it, so nothing else is wrong).
    let dirs = Dirs::new("prep-ledger");
    dirs.old("{}");
    let (other, _) = dirs.other();
    prepared(&dirs).await;
    let options = base_with(&other, false)
        .destination(Destination::Prepared)
        .copy_table("schema_migrations");
    let err = run(&dirs, options).await.unwrap_err().to_string();
    assert!(
        err.contains("copy_table(\"schema_migrations\")") && err.contains("already has that table"),
        "{err}"
    );
    assert!(
        !err.contains("both copy_table and skip_table"),
        "only the ledger refusal may fire: {err}"
    );
    // The same options with skip_table pass.
    run(&dirs, prepared_options(&other)).await.unwrap();

    // `check` compares the prepared file read-only and writes nothing.
    let dirs = Dirs::new("prep-check");
    dirs.old("{}");
    let (other, _) = dirs.other();
    prepared(&dirs).await;
    let before = snapshot_dir(&dirs.root);
    migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        prepared_options(&other),
    )
    .await
    .unwrap();
    assert_eq!(snapshot_dir(&dirs.root), before);
}

// ───────────────────────────── refusals ─────────────────────────────

#[tokio::test]
async fn file_level_refusals() {
    // The target exists (Create).
    let dirs = Dirs::new("ref-exists");
    dirs.old("{}");
    let (other, _) = dirs.other();
    std::fs::write(dirs.path("new.db"), b"keep me").unwrap();
    let err = run(&dirs, base(&other)).await.unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(std::fs::read(dirs.path("new.db")).unwrap(), b"keep me");

    // The target is the source.
    let dirs = Dirs::new("ref-same");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let before = sha(&old);
    let err = migrate_ids::to_uuid(Repo::builder().register_all(), &old, &old, base(&other))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("`new_db` is `old_db`"), "{err}");
    assert_eq!(sha(&old), before);

    // A leftover work file.
    let dirs = Dirs::new("ref-leftover");
    dirs.old("{}");
    let (other, _) = dirs.other();
    std::fs::write(dirs.path("new.db.onrush-migrating"), b"crash").unwrap();
    let err = run(&dirs, base(&other)).await.unwrap_err().to_string();
    assert!(
        err.contains("onrush-migrating") && err.contains("delete"),
        "{err}"
    );
    assert!(!dirs.path("new.db").exists());
}

#[tokio::test]
async fn declaration_refusals() {
    // An unmapped INTEGER -> uuid column, an unlisted non-model table (the Litestream table
    // with its skip_table left out) and a missing user_model, all named at once.
    let dirs = Dirs::new("ref-decl");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let bare = Options::new()
        .seed(SEED, minted_at())
        .on_orphan(Orphans::SetNull)
        .copy_table("onrush_jobs")
        .skip_table("schema_migrations")
        .skip_table("_litestream_lock");
    let _ = &other;
    let err = refusal(&dirs, bare).await;
    assert!(
        err.contains("passkeys.user_id") && err.contains("reference::<Passkey, T>"),
        "{err}"
    );
    assert!(
        err.contains("posts.owner_id") && err.contains("user_model"),
        "{err}"
    );
    assert!(
        err.contains("_litestream_seq") && err.contains("skip_table"),
        "{err}"
    );
    assert!(
        err.contains("pins.pin_key") || err.contains("pins.post_id"),
        "{err}"
    );

    // A column that is both reference and rewrite.
    let dirs = Dirs::new("ref-both");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let options = base(&other).rewrite::<Passkey>(&["user_id"], |_, _| Ok(vec![Value::Null]));
    let err = refusal(&dirs, options).await;
    assert!(
        err.contains("passkeys.user_id") && err.contains("both"),
        "{err}"
    );

    // Live jobs with args.
    let dirs = Dirs::new("ref-jobs");
    dirs.old("{\"post_id\":1}");
    let (other, _) = dirs.other();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("live job") && err.contains("copy_live_jobs"),
        "{err}"
    );
    // ...and pass with the opt-in.
    run(&dirs, base(&other).copy_live_jobs()).await.unwrap();

    // zero_is_null on a NOT NULL column; SetNull on a NOT NULL column.
    let dirs = Dirs::new("ref-notnull");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let err = refusal(&dirs, base(&other).zero_is_null::<Passkey>("user_id")).await;
    assert!(
        err.contains("zero_is_null") && err.contains("NOT NULL"),
        "{err}"
    );
    let err = refusal(
        &dirs,
        base(&other).orphans::<Passkey>("user_id", Orphans::SetNull),
    )
    .await;
    assert!(
        err.contains("SetNull") && err.contains("passkeys.user_id"),
        "{err}"
    );

    // A reference into a drop_rows table: `passkeys.user_id` is a real INTEGER -> uuid column,
    // so the only thing wrong with this declaration is the target.
    let into_dropped = Options::new()
        .seed(SEED, minted_at())
        .drop_rows::<Bucket>()
        .reference::<Passkey, Bucket>("user_id");
    let err = refusal(&dirs, into_dropped).await;
    assert!(
        err.contains(
            "`passkeys.user_id` references `buckets`, whose rows are not copied (drop_rows)"
        ),
        "{err}"
    );
    assert!(
        !err.contains("`passkeys.user_id` is declared with `reference` but is not an INTEGER"),
        "the drop_rows refusal must be the only complaint about that column: {err}"
    );
    let err = refusal(&dirs, base(&other).drop_rows::<Post>()).await;
    assert!(err.contains("drop_rows") && err.contains("posts"), "{err}");

    // A `reference` contradicting a belongs_to / actor column, or itself.
    let err = refusal(&dirs, base(&other).reference::<PostTag, User>("post_id")).await;
    assert!(
        err.contains("post_tags.post_id") && err.contains("reference"),
        "{err}"
    );
    let err = refusal(&dirs, base(&other).reference::<Post, Tag>("owner_id")).await;
    assert!(err.contains("posts.owner_id"), "{err}");
    let err = refusal(
        &dirs,
        base(&other).reference::<RecoveryCode, Post>("user_id"),
    )
    .await;
    assert!(
        err.contains("recovery_codes.user_id") && err.contains("twice"),
        "{err}"
    );
    // Restating the same target is harmless.
    let dirs2 = Dirs::new("ref-restated");
    dirs2.old("{}");
    let (other2, _) = dirs2.other();
    run(&dirs2, base(&other2).reference::<PostTag, Post>("post_id"))
        .await
        .unwrap();

    // A stamp key that is reserved.
    let err = refusal(&dirs, base(&other).stamp("migrated_at", "x")).await;
    assert!(err.contains("reserved"), "{err}");
}

#[tokio::test]
async fn orphans_are_refused_by_default_per_column() {
    let dirs = Dirs::new("ref-orphan");
    dirs.old("{}");
    let (other, _) = dirs.other();
    // Default Refuse everywhere: the orphan comment, with its count and old ids.
    let options = base(&other).orphans::<Comment>("post_id", Orphans::Refuse);
    let err = refusal(&dirs, options).await;
    assert!(
        err.contains("comments.post_id") && err.contains("1 orphan") && err.contains("[4]"),
        "{err}"
    );

    // A genuine orphan in a zero_is_null column (999) follows its column's policy.
    let options = base(&other).orphans::<Pin>("post_id", Orphans::Refuse);
    let err = refusal(&dirs, options).await;
    assert!(err.contains("pins.post_id") && err.contains("[3]"), "{err}");

    // A per-column SetNull leaves another column's Refuse in force.
    let options = base(&other)
        .on_orphan(Orphans::SetNull)
        .orphans::<Comment>("post_id", Orphans::Refuse);
    let err = refusal(&dirs, options).await;
    assert!(err.contains("comments.post_id"), "{err}");
    assert!(
        !err.contains("pins.post_id"),
        "the other column's orphans were nulled, not refused: {err}"
    );
}

#[tokio::test]
async fn hook_failures_name_the_table_and_the_old_id() {
    let dirs = Dirs::new("ref-hook");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let err = refusal(
        &dirs,
        base(&other).rewrite::<Event>(&["label"], |row, _| {
            if row.old_id() == 2 {
                Err(Error::internal("cannot rewrite this one"))
            } else {
                Ok(vec![Value::Text("x".into())])
            }
        }),
    )
    .await;
    assert!(
        err.contains("events")
            && err.contains("old id 2")
            && err.contains("cannot rewrite this one"),
        "{err}"
    );

    // A value of the wrong type for its column never reaches the file.
    let err = refusal(
        &dirs,
        base(&other).rewrite::<Event>(&["label"], |_, _| Ok(vec![Value::Int(7)])),
    )
    .await;
    assert!(
        err.contains("events.label") && err.contains("old id 1") && err.contains("text"),
        "{err}"
    );
}

#[tokio::test]
async fn an_old_database_that_is_already_migrated_or_unreadable_is_refused() {
    let dirs = Dirs::new("ref-already");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch("CREATE TABLE onrush_id_map (table_name TEXT, old_id INTEGER, new_id BLOB)")
        .unwrap();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("onrush_id_map") && err.contains("already"),
        "{err}"
    );

    // IdMap::open refuses a file without a map.
    assert!(IdMap::open(&old).is_ok(), "this one has a (empty) map");
    let plain = dirs.path("plain.db");
    Connection::open(&plain)
        .unwrap()
        .execute_batch("CREATE TABLE t (a)")
        .unwrap();
    let err = IdMap::open(&plain).unwrap_err().to_string();
    assert!(err.contains("no `onrush_id_map`"), "{err}");
}

// ───────────────────────────── more cases ─────────────────────────────

#[tokio::test]
async fn the_old_file_and_its_wal_are_never_written() {
    let dirs = Dirs::new("wal");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    // WAL mode with a committed row that only the -wal holds (the connection stays open).
    let holder = Connection::open(&old).unwrap();
    holder
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
        .unwrap();
    holder
        .execute_batch("PRAGMA wal_autocheckpoint = 0")
        .unwrap();
    holder
        .execute("INSERT INTO tags (id, name) VALUES (3, 'wal-only')", [])
        .unwrap();
    let wal = dirs.path("old.db-wal");
    assert!(wal.exists());
    let (main_before, wal_before) = (sha(&old), sha(&wal));

    run(&dirs, base(&other)).await.unwrap();

    assert_eq!(sha(&old), main_before);
    assert_eq!(sha(&wal), wal_before);
    let repo = open_new(&dirs.path("new.db")).await;
    let tags = repo
        .query::<Tag>()
        .order_by(Tag::ID, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(
        tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["rust", "web", "wal-only"]
    );
    drop(holder);
}

#[tokio::test]
async fn columns_are_only_converted_never_added_or_dropped() {
    let dirs = Dirs::new("cols");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "ALTER TABLE tags ADD COLUMN colour TEXT; ALTER TABLE events DROP COLUMN label;",
        )
        .unwrap();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("tags.colour") && err.contains("never dropped"),
        "{err}"
    );
    assert!(
        err.contains("events.label") && err.contains("never added"),
        "{err}"
    );
}

#[tokio::test]
async fn a_cycle_is_minted_whole_and_dropped_together() {
    // A valid cycle (every member of a self-reference cycle is minted before any row is copied).
    let dirs = Dirs::new("cycle");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let conn = Connection::open(&old).unwrap();
    conn.execute_batch(
        "INSERT INTO comments (id, body, post_id, ext, parent_id) VALUES
           (10, 'a', 1, x'aa000000000000000000000000000000', 11),
           (11, 'b', 1, x'bb000000000000000000000000000000', 10);",
    )
    .unwrap();
    drop(conn);
    run(&dirs, base(&other)).await.unwrap();
    let new = Connection::open(dirs.path("new.db")).unwrap();
    let (a, b) = (id_of(&new, "comments", 10), id_of(&new, "comments", 11));
    let parent_of = |id: Uuid| -> Vec<u8> {
        new.query_row(
            "SELECT parent_id FROM comments WHERE id = ?1",
            [id.as_bytes().as_slice()],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(parent_of(a), b.as_bytes());
    assert_eq!(parent_of(b), a.as_bytes());

    // The same cycle where one member is an orphan under DropRow: both go, by iteration.
    let dirs = Dirs::new("cycle-drop");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "INSERT INTO comments (id, body, post_id, ext, parent_id) VALUES
               (10, 'a', 555, x'aa000000000000000000000000000000', 11),
               (11, 'b', 1, x'bb000000000000000000000000000000', 10);",
        )
        .unwrap();
    let report = run(
        &dirs,
        base(&other).orphans::<Comment>("parent_id", Orphans::DropRow),
    )
    .await
    .unwrap();
    let new = Connection::open(dirs.path("new.db")).unwrap();
    let left: i64 = new
        .query_row("SELECT count(*) FROM onrush_id_map WHERE table_name = 'comments' AND old_id IN (10, 11)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
    assert!(
        report
            .orphans_dropped
            .iter()
            .any(|o| o.old_id == 11 && o.column == "parent_id")
    );
}

#[tokio::test]
async fn the_time_column_takes_precedence_over_created_at() {
    let dirs = Dirs::new("time");
    dirs.old("{}");
    let (other, _) = dirs.other();
    // Post has `#[rush(created_at)]`; naming another column overrides it.
    run(&dirs, base(&other).time_column::<Post>("deleted_at"))
        .await
        .unwrap();
    let repo = open_new(&dirs.path("new.db")).await;
    let posts = repo
        .query::<Post>()
        .order_by(Post::ID, SortDir::Asc)
        .with_trashed()
        .all()
        .await
        .unwrap();
    // deleted_at is NULL for p1..p3 (the run's start); p4's 1_600_001_000 is raised to never go back.
    for p in &posts {
        assert_eq!(ms_of(p.id), MINTED_SECS * 1000);
    }
    assert!(posts.windows(2).all(|w| w[0].id < w[1].id));
}

#[tokio::test]
async fn a_time_column_must_be_an_integer() {
    let dirs = Dirs::new("time-text");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let err = refusal(&dirs, base(&other).time_column::<Tag>("name")).await;
    assert!(
        err.contains("tags.name") && err.contains("INTEGER"),
        "{err}"
    );
}

// ───────────────────────────── verification refuses a bad copy ─────────────────────────────

/// Run a Create migration whose work file is corrupted by `sql` after the copy and before the
/// verification (`Options::__before_verify_sql`; triggers cannot do it, they never fire during
/// the copy). Returns the refusal; no new database and no work file may remain.
async fn corrupted(tag: &str, sql: &str) -> String {
    let dirs = Dirs::new(tag);
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let before = sha(&old);
    let err = run(&dirs, base(&other).__before_verify_sql(sql))
        .await
        .expect_err("a corrupted copy must be refused");
    assert_eq!(sha(&old), before, "the old file must stay untouched");
    assert!(!dirs.path("new.db").exists(), "refused, yet new.db exists");
    for leftover in ["new.db.onrush-migrating", "new.db.onrush-snapshot"] {
        assert!(!dirs.path(leftover).exists(), "{leftover} left behind");
    }
    err.to_string()
}

/// The content check (`EXCEPT` both ways) is what makes every copied value a tested fact: each
/// way a copy can go wrong, here one value changed after the copy, is refused by it.
#[tokio::test]
async fn the_content_check_refuses_every_kind_of_corrupted_copy() {
    let ref_to = |table: &str, old: i64| {
        format!(
            "(SELECT new_id FROM onrush_id_map WHERE table_name = '{table}' AND old_id = {old})"
        )
    };
    let cases: Vec<(&str, &str, String)> = vec![
        (
            "verbatim text",
            "tags",
            "UPDATE tags SET name = 'WEB' WHERE name = 'web'".into(),
        ),
        (
            "a reference swapped to another valid parent",
            "post_tags",
            format!("UPDATE post_tags SET tag_id = {}", ref_to("tags", 2)),
        ),
        (
            "NULL to a value",
            "posts",
            "UPDATE posts SET deleted_at = 5 WHERE title = 'p1'".into(),
        ),
        (
            "a value to NULL",
            "posts",
            "UPDATE posts SET deleted_at = NULL WHERE title = 'p4'".into(),
        ),
        (
            "TEXT to BLOB",
            "posts",
            "UPDATE posts SET attachment = CAST(attachment AS BLOB) WHERE title = 'p1'".into(),
        ),
        (
            "one BLOB byte",
            "comments",
            "UPDATE comments SET ext = x'01010101010101010101010101010102' WHERE body = 'c1'"
                .into(),
        ),
        (
            "an integer off by one",
            "events",
            "UPDATE events SET created_secs = created_secs + 1 WHERE label = 'e2'".into(),
        ),
        (
            // `created_secs` is an INTEGER column: it stores the fraction as a REAL.
            "an integer turned into a real",
            "events",
            "UPDATE events SET created_secs = 1640000000.5 WHERE label = 'e2'".into(),
        ),
        (
            "a self-reference set to NULL",
            "comments",
            "UPDATE comments SET parent_id = NULL WHERE body = 'c2'".into(),
        ),
        (
            "the actor owner swapped",
            "posts",
            format!(
                "UPDATE posts SET owner_id = {} WHERE title = 'p2'",
                ref_to("users", 1)
            ),
        ),
        (
            "a zero-sentinel row given a parent",
            "pins",
            format!(
                "UPDATE pins SET post_id = {} WHERE post_id IS NULL AND pin_key LIKE 'post:%'",
                ref_to("posts", 1)
            ),
        ),
        (
            "a key holding another table's uuid for the same old id",
            "events",
            format!(
                "UPDATE events SET id = {} WHERE label = 'e1'",
                ref_to("users", 1)
            ),
        ),
        (
            // Only the rows that referenced tag 2 are touched, and they now hold post 2's uuid:
            // old id 2 either way, so only the parent table of the map-back tells them apart.
            "a reference holding another table's uuid for the same old id",
            "post_tags",
            format!(
                "UPDATE post_tags SET tag_id = {} WHERE tag_id = {}",
                ref_to("posts", 2),
                ref_to("tags", 2)
            ),
        ),
        (
            "a row deleted",
            "tags",
            "DELETE FROM tags WHERE name = 'web'".into(),
        ),
    ];
    for (i, (what, table, sql)) in cases.iter().enumerate() {
        let msg = corrupted(&format!("corrupt-{i}"), sql).await;
        assert!(
            msg.contains(&format!("`{table}`: content check failed")),
            "{what}: expected the content check of `{table}` to refuse, got: {msg}"
        );
    }
}

#[tokio::test]
async fn the_row_count_check_refuses_a_copy_with_missing_or_extra_rows() {
    let msg = corrupted("count-missing", "DELETE FROM tags WHERE name = 'web'").await;
    assert!(msg.contains("`tags`: 1 row(s) copied, expected 2"), "{msg}");
    let msg = corrupted(
        "count-extra",
        "INSERT INTO tags (id, name) VALUES (x'ffffffffffffffffffffffffffffff01', 'extra')",
    )
    .await;
    assert!(msg.contains("`tags`: 3 row(s) copied, expected 2"), "{msg}");
}

#[tokio::test]
async fn the_reference_check_refuses_a_reference_with_no_parent() {
    let msg = corrupted(
        "dangling",
        "UPDATE post_tags SET tag_id = x'ffffffffffffffffffffffffffffff02'",
    )
    .await;
    assert!(
        msg.contains("`post_tags.tag_id`: 3 reference(s) with no `tags` row"),
        "{msg}"
    );
}

// ───────────────────────────── a real app's WAL-mode files ─────────────────────────────

fn set_wal(path: &Path) {
    let conn = Connection::open(path).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    // Closing the last connection checkpoints and removes the side files.
    drop(conn);
    assert!(!Path::new(&format!("{}-wal", path.display())).exists());
    assert!(!Path::new(&format!("{}-shm", path.display())).exists());
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `Repo::connect` always enables WAL, so a real app's closed database is WAL-mode without a
/// `-wal` or `-shm`. Reading it, even read-only, must not create them beside it.
#[tokio::test]
async fn a_closed_wal_mode_database_gains_no_side_files() {
    let dirs = Dirs::new("wal-closed");
    let old = dirs.old("{}");
    let (other, far_id) = dirs.other();
    set_wal(&old);
    set_wal(&other);
    let before = snapshot_dir(&dirs.root);
    assert_eq!(file_names(&dirs.root), ["old.db", "other.db"]);

    // `base` reads `other` through `IdMap::open`.
    let options = base(&other);
    assert_eq!(file_names(&dirs.root), ["old.db", "other.db"]);
    assert_eq!(
        IdMap::open(&other).unwrap().new_id("shipments", 5),
        Some(far_id)
    );
    assert_eq!(file_names(&dirs.root), ["old.db", "other.db"]);

    migrate_ids::check(
        Repo::builder().register_all(),
        &old,
        &dirs.path("new.db"),
        options,
    )
    .await
    .unwrap();
    assert_eq!(
        snapshot_dir(&dirs.root),
        before,
        "check must leave a WAL-mode database exactly as it was, side files included"
    );

    run(&dirs, base(&other)).await.unwrap();
    assert_eq!(
        file_names(&dirs.root),
        ["new.db", "old.db", "other.db"],
        "only the new database appears"
    );
    let after = snapshot_dir(&dirs.root);
    assert_eq!(after["old.db"], before["old.db"]);
    assert_eq!(after["other.db"], before["other.db"]);

    // A migrated file in WAL mode reads back through `IdMap::open` without side files.
    let new = dirs.path("new.db");
    set_wal(&new);
    let names = file_names(&dirs.root);
    let map = IdMap::open(&new).unwrap();
    assert!(!map.is_empty());
    assert_eq!(file_names(&dirs.root), names);
}

/// A WAL-mode database whose `-wal` still holds frames is read through the `-wal` (the other
/// test holds the same case with a connection open); an empty `-wal` is not an obstacle.
#[tokio::test]
async fn a_wal_with_frames_is_still_read() {
    let dirs = Dirs::new("wal-frames");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let holder = Connection::open(&old).unwrap();
    holder
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
        .unwrap();
    holder
        .execute_batch("PRAGMA wal_autocheckpoint = 0")
        .unwrap();
    holder
        .execute("UPDATE tags SET name = 'rust-wal' WHERE id = 1", [])
        .unwrap();
    run(&dirs, base(&other)).await.unwrap();
    let repo = open_new(&dirs.path("new.db")).await;
    let names: Vec<String> = repo
        .query::<Tag>()
        .order_by(Tag::ID, SortDir::Asc)
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, ["rust-wal", "web"]);
    drop(holder);
}

/// SQLite keeps `-wal`/`-shm` beside a symlink's target, so a symlinked old database with
/// committed frames in its `-wal` must still be read through them (not `immutable=1`).
#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_old_database_with_wal_frames_is_read_through_them() {
    let dirs = Dirs::new("wal-symlink");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let holder = Connection::open(&old).unwrap();
    holder
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
        .unwrap();
    holder
        .execute_batch("PRAGMA wal_autocheckpoint = 0")
        .unwrap();
    holder
        .execute("INSERT INTO tags (id, name) VALUES (3, 'wal-only')", [])
        .unwrap();
    let linkdir = dirs.path("linkdir");
    std::fs::create_dir_all(&linkdir).unwrap();
    let link = linkdir.join("app.db");
    std::os::unix::fs::symlink(&old, &link).unwrap();
    let new = linkdir.join("new.db");
    migrate_ids::to_uuid(Repo::builder().register_all(), &link, &new, base(&other))
        .await
        .unwrap();
    let repo = open_new(&new).await;
    let n = repo.query::<Tag>().all().await.unwrap().len();
    assert_eq!(n, 3, "the WAL-only row must be migrated");
    drop(holder);
}

// ───────────────────────── a prepared file built by real migrations ─────────────────────────

/// The destination is built the way the plan describes: `migrations::diff`, a hand-added
/// `DEFAULT`, `migrations::write_migration` and `migrations::migrate` (so the file is the app's
/// own WAL-mode database with a real ledger). After the run the ledger rows are unchanged,
/// `migrations::migrate` applies nothing and `diff` finds nothing to do.
#[tokio::test]
async fn a_prepared_run_leaves_the_real_migrations_ledger_as_it_was() {
    use onrush_orm::migrations;
    let dirs = Dirs::new("prepared-real");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let mig = dirs.path("migrations");
    std::fs::create_dir_all(&mig).unwrap();
    let new = dirs.path("new.db");
    {
        let repo = Repo::builder()
            .register_all()
            .connect(&format!("sqlite:{}", new.display()))
            .await
            .unwrap();
        let plan = migrations::diff(&repo).await.unwrap();
        let file = migrations::write_migration(&mig, "uuid_baseline", &plan).unwrap();
        let sql = std::fs::read_to_string(&file).unwrap();
        assert!(sql.contains("\"label\" TEXT NOT NULL"));
        std::fs::write(
            &file,
            sql.replace(
                "\"label\" TEXT NOT NULL",
                "\"label\" TEXT NOT NULL DEFAULT 'none'",
            ),
        )
        .unwrap();
        let applied = migrations::migrate(&repo, &mig).await.unwrap();
        assert_eq!(applied.applied.len(), 1);
        drop(repo);
    }
    // The pool closes asynchronously; wait for it to remove the side files.
    for _ in 0..100 {
        if !dirs.path("new.db-wal").exists() && !dirs.path("new.db-shm").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for ext in ["-wal", "-shm"] {
        std::fs::remove_file(format!("{}{ext}", new.display())).ok();
    }
    let ledger = |path: &Path| -> Vec<(String, String)> {
        Connection::open(path)
            .unwrap()
            .prepare("SELECT version, applied_at FROM schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let ledger_before = ledger(&new);
    assert_eq!(ledger_before.len(), 1);

    run(&dirs, prepared_options(&other)).await.unwrap();

    assert_eq!(ledger(&new), ledger_before, "the ledger rows are unchanged");
    let repo = open_new(&new).await;
    let report = migrations::migrate(&repo, &mig).await.unwrap();
    assert!(
        report.applied.is_empty(),
        "migrate on the result applies nothing: {:?}",
        report.applied
    );
    assert_eq!(report.previously_applied, 1);
    assert!(
        migrations::diff(&repo).await.unwrap().is_empty(),
        "the migrated file matches the models exactly"
    );
    assert_eq!(ledger(&new), ledger_before);
    // The hand-added DEFAULT survived the copy.
    let conn = Connection::open(&new).unwrap();
    let user = id_of(&conn, "users", 1);
    conn.execute(
        "INSERT INTO passkeys (id, user_id) VALUES (?1, ?2)",
        rusqlite::params![
            Uuid::now_v7().as_bytes().as_slice(),
            user.as_bytes().as_slice()
        ],
    )
    .unwrap();
    let label: String = conn
        .query_row(
            "SELECT label FROM passkeys ORDER BY rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(label, "none");
}

// ───────────────────── triggers never fire; copied tables are verified ─────────────────────

fn rebuild(conn: &Connection, table: &str, ddl: &str) {
    conn.execute_batch(&format!(
        "CREATE TABLE __tmp AS SELECT * FROM \"{table}\"; DROP TABLE \"{table}\"; {ddl}; \
         INSERT INTO \"{table}\" SELECT * FROM __tmp; DROP TABLE __tmp;"
    ))
    .unwrap();
}

/// Every `(type, name, tbl_name, sql)` of the file's schema, SQLite's own objects left out.
fn master(path: &Path) -> Vec<(String, String, String, Option<String>)> {
    Connection::open(path)
        .unwrap()
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master \
             WHERE substr(name, 1, 7) <> 'sqlite_' ORDER BY type, name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

const JOB_INSERT: &str = "INSERT INTO onrush_jobs (name, queue, args, inserted_at, scheduled_at) \
                          VALUES ('n', 'q', '{}', 't', 't')";

/// The old file with an `audit` table that a trigger on the copied `onrush_jobs` writes to.
fn old_with_audit(dirs: &Dirs) -> PathBuf {
    let old = dirs.old("{}");
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "CREATE TABLE audit (msg TEXT); INSERT INTO audit VALUES ('original');
             CREATE INDEX audit_msg ON audit (msg);
             CREATE TRIGGER jobs_audit AFTER INSERT ON onrush_jobs BEGIN \
               INSERT INTO audit VALUES ('job ' || NEW.id); END;",
        )
        .unwrap();
    old
}

#[tokio::test]
async fn a_copied_tables_trigger_does_not_fire_during_the_copy() {
    let dirs = Dirs::new("copy-trigger");
    let old = old_with_audit(&dirs);
    let (other, _) = dirs.other();
    let report = run(&dirs, base(&other).copy_table("audit")).await.unwrap();
    assert!(report.copied_tables.contains(&("audit".to_owned(), 1)));
    assert!(
        report
            .copied_tables
            .contains(&("onrush_jobs".to_owned(), 2))
    );

    let new = dirs.path("new.db");
    let conn = Connection::open(&new).unwrap();
    let audit = |c: &Connection| -> i64 {
        c.query_row("SELECT count(*) FROM audit", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        audit(&conn),
        1,
        "the copy is verbatim: the trigger did not fire"
    );
    // The table, its index and its trigger are the old ones, byte for byte.
    let of_audit = |path: &Path| -> Vec<_> {
        master(path)
            .into_iter()
            .filter(|(_, name, tbl, _)| tbl == "audit" || name == "jobs_audit")
            .collect()
    };
    assert_eq!(of_audit(&new).len(), 3);
    assert_eq!(of_audit(&new), of_audit(&old));
    // ...and the trigger is live afterwards.
    conn.execute(JOB_INSERT, []).unwrap();
    assert_eq!(audit(&conn), 2);
}

#[tokio::test]
async fn copied_tables_are_verified_against_the_snapshot() {
    let cases: [(&str, &str); 5] = [
        (
            "UPDATE onrush_jobs SET name = 'x' WHERE id = 1",
            "copied table `onrush_jobs`: content check failed",
        ),
        (
            "UPDATE audit SET msg = 'changed'",
            "copied table `audit`: content check failed",
        ),
        (
            "INSERT INTO onrush_jobs (name, queue, args, inserted_at, scheduled_at) \
             VALUES ('n', 'q', '{}', 't', 't')",
            "copied table `onrush_jobs`: 3 row(s), expected 2",
        ),
        (
            "DELETE FROM audit",
            "copied table `audit`: 0 row(s), expected 1",
        ),
        (
            "DROP INDEX audit_msg",
            "copied table `audit`: its table, index or trigger definitions differ",
        ),
    ];
    for (i, (sql, want)) in cases.iter().enumerate() {
        let dirs = Dirs::new(&format!("copy-verify-{i}"));
        old_with_audit(&dirs);
        let (other, _) = dirs.other();
        let err = refusal(
            &dirs,
            base(&other).copy_table("audit").__before_verify_sql(*sql),
        )
        .await;
        assert!(err.contains(want), "{sql}: {err}");
    }
}

/// A prepared file with an `audit` table (one row) and a trigger on `tags` that writes to it
/// and to the ledger.
fn add_audit_trigger(new: &Path) {
    Connection::open(new)
        .unwrap()
        .execute_batch(
            "CREATE TABLE audit (msg TEXT); INSERT INTO audit VALUES ('mine');
             CREATE TRIGGER a AFTER INSERT ON tags BEGIN INSERT INTO audit VALUES (NEW.name); \
             UPDATE schema_migrations SET applied_at = 0; END;",
        )
        .unwrap();
}

#[tokio::test]
async fn a_prepared_triggers_do_not_fire_and_come_back_byte_identical() {
    let dirs = Dirs::new("prep-trigger");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    add_audit_trigger(&new);
    let before = master(&new);
    run(&dirs, prepared_options(&other)).await.unwrap();

    // Every object of the prepared file, the trigger included, is there with the same SQL.
    let after = master(&new);
    for object in &before {
        assert!(after.contains(object), "{object:?} changed or vanished");
    }
    let added: Vec<&str> = after
        .iter()
        .filter(|o| !before.contains(o))
        .map(|(_, name, _, _)| name.as_str())
        .collect();
    assert!(
        added
            .iter()
            .all(|n| n.starts_with("onrush_id_") || *n == "onrush_jobs"),
        "only the migrator's tables and the copied one are added: {added:?}"
    );

    let conn = Connection::open(&new).unwrap();
    let audit: i64 = conn
        .query_row("SELECT count(*) FROM audit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(audit, 1, "the app's own table is untouched");
    let applied: i64 = conn
        .query_row("SELECT applied_at FROM schema_migrations", [], |r| r.get(0))
        .unwrap();
    assert_eq!(applied, 1_790_000_000, "the ledger is untouched");

    // The trigger is live again afterwards.
    conn.execute(
        "INSERT INTO tags (id, name) VALUES (x'00112233445566778899aabbccddeeff', 'late')",
        [],
    )
    .unwrap();
    let (audit, applied): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM audit), (SELECT applied_at FROM schema_migrations)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((audit, applied), (2, 0));
}

#[tokio::test]
async fn the_prepared_file_is_verified_to_be_unchanged_but_for_the_rows() {
    let cases: [(&str, &str); 6] = [
        (
            "UPDATE schema_migrations SET applied_at = 0",
            "table of the prepared file `schema_migrations`: content check failed",
        ),
        (
            "DELETE FROM schema_migrations",
            "table of the prepared file `schema_migrations`: 0 row(s), expected 1",
        ),
        (
            "UPDATE audit SET msg = 'theirs'",
            "table of the prepared file `audit`: content check failed",
        ),
        (
            "DROP TRIGGER a",
            "object(s) (table, index, view or trigger) of the prepared file are missing or differ",
        ),
        (
            "CREATE TABLE sneaky (x)",
            "were added to the migrated file besides the migrator's own tables",
        ),
        (
            "CREATE INDEX sneaky_idx ON tags (name)",
            "were added to the migrated file besides the migrator's own tables",
        ),
    ];
    for (i, (sql, want)) in cases.iter().enumerate() {
        let dirs = Dirs::new(&format!("prep-verify-{i}"));
        dirs.old("{}");
        let (other, _) = dirs.other();
        let new = prepared(&dirs).await;
        add_audit_trigger(&new);
        let before = sha(&new);
        let err = run(&dirs, prepared_options(&other).__before_verify_sql(*sql))
            .await
            .expect_err(sql)
            .to_string();
        assert!(err.contains(want), "{sql}: {err}");
        assert_eq!(
            sha(&new),
            before,
            "{sql}: the prepared file must stay untouched"
        );
        assert!(!dirs.path("new.db.onrush-migrating").exists());
    }
}

/// A declared `NOCASE` collation must not hide a changed value from the content check.
#[tokio::test]
async fn a_nocase_column_cannot_hide_a_changed_value() {
    let dirs = Dirs::new("nocase");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    rebuild(
        &Connection::open(&old).unwrap(),
        "tags",
        "CREATE TABLE \"tags\" (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
         \"name\" TEXT NOT NULL COLLATE NOCASE)",
    );
    let new = prepared(&dirs).await;
    {
        let conn = Connection::open(&new).unwrap();
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'tags'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let nocase = ddl.replace(
            "\"name\" TEXT NOT NULL",
            "\"name\" TEXT NOT NULL COLLATE NOCASE",
        );
        assert_ne!(ddl, nocase, "{ddl}");
        conn.execute_batch(&format!("DROP TABLE tags; {nocase};"))
            .unwrap();
    }
    // Unchanged, the run passes.
    run(&dirs, prepared_options(&other)).await.unwrap();
    // Changed only in case, it is refused.
    let dirs = Dirs::new("nocase-changed");
    let old = dirs.old("{}");
    rebuild(
        &Connection::open(&old).unwrap(),
        "tags",
        "CREATE TABLE \"tags\" (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \
         \"name\" TEXT NOT NULL COLLATE NOCASE)",
    );
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    {
        let conn = Connection::open(&new).unwrap();
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'tags'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let nocase = ddl.replace(
            "\"name\" TEXT NOT NULL",
            "\"name\" TEXT NOT NULL COLLATE NOCASE",
        );
        conn.execute_batch(&format!("DROP TABLE tags; {nocase};"))
            .unwrap();
    }
    let err = run(
        &dirs,
        prepared_options(&other)
            .__before_verify_sql("UPDATE tags SET name = 'WEB' WHERE name = 'web'"),
    )
    .await
    .expect_err("a change of case must be seen")
    .to_string();
    assert!(err.contains("`tags`: content check failed"), "{err}");
}

#[tokio::test]
async fn check_refuses_what_a_drop_row_cascade_makes_unresolvable() {
    let dirs = Dirs::new("check-cascade");
    dirs.old("{}");
    let (other, _) = dirs.other();
    // Comment 4 is an orphan that `Comment.post_id` drops; note 1 references it under Refuse.
    let options = || base(&other).orphans::<Note>("comment_id", Orphans::Refuse);
    let before = snapshot_dir(&dirs.root);
    let checked = migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        options(),
    )
    .await
    .expect_err("check must refuse what to_uuid refuses")
    .to_string();
    assert!(
        checked.contains("`notes.comment_id` (policy Refuse)")
            && checked.contains("dropped as orphans"),
        "{checked}"
    );
    assert_eq!(snapshot_dir(&dirs.root), before, "check writes nothing");
    let built = refusal(&dirs, options()).await;
    assert!(
        built.contains("`notes.comment_id` (policy Refuse)"),
        "{built}"
    );
    // The declared policy passes both.
    migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        base(&other),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_old_file_that_fails_integrity_or_foreign_key_check_is_refused() {
    // A foreign-key violation (foreign keys are off while the app writes).
    let dirs = Dirs::new("old-fk");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             CREATE TABLE fk_parent (id INTEGER PRIMARY KEY);
             CREATE TABLE fk_child (id INTEGER PRIMARY KEY, p INTEGER REFERENCES fk_parent (id));
             INSERT INTO fk_child VALUES (1, 42);",
        )
        .unwrap();
    let options = || base(&other).skip_table("fk_parent").skip_table("fk_child");
    let err = refusal(&dirs, options()).await;
    assert!(
        err.contains("the old database") && err.contains("foreign_key_check"),
        "{err}"
    );
    let err = migrate_ids::check(
        Repo::builder().register_all(),
        &old,
        &dirs.path("new.db"),
        options(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("foreign_key_check"), "{err}");

    // An index that does not match its table.
    let dirs = Dirs::new("old-integrity");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    {
        let conn = Connection::open(&old).unwrap();
        conn.execute_batch(
            "CREATE TABLE aux (a); CREATE INDEX aux_i ON aux (a); INSERT INTO aux VALUES (1), (2);
             PRAGMA writable_schema = ON;
             UPDATE sqlite_master SET sql = 'CREATE INDEX aux_i ON aux (a + 1)' WHERE name = 'aux_i';",
        )
        .unwrap();
    }
    let err = refusal(&dirs, base(&other).skip_table("aux")).await;
    assert!(
        err.contains("the old database") && err.contains("integrity_check"),
        "{err}"
    );
}

#[tokio::test]
async fn the_autoincrement_high_water_mark_of_a_copied_table_is_restored() {
    let dirs = Dirs::new("sequence");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    // Job 50 existed and is gone: the counter stands at 50, the highest row at 2.
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "INSERT INTO onrush_jobs (id, name, queue, args, inserted_at, scheduled_at) \
             VALUES (50, 'gone', 'q', '{}', 't', 't'); DELETE FROM onrush_jobs WHERE id = 50;",
        )
        .unwrap();
    run(&dirs, base(&other)).await.unwrap();
    let conn = Connection::open(dirs.path("new.db")).unwrap();
    let seq: i64 = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'onrush_jobs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(seq, 50);
    conn.execute(JOB_INSERT, []).unwrap();
    let id: i64 = conn
        .query_row("SELECT max(id) FROM onrush_jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(id, 51, "ids of removed jobs are never reused");
}

#[tokio::test]
async fn a_prepared_run_checks_the_schema_before_any_row_is_written() {
    let dirs = Dirs::new("prep-check-schema");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    // The columns match, the registry's index is gone: only `check_schema()` sees it.
    Connection::open(&new)
        .unwrap()
        .execute_batch("DROP INDEX index_comments_by_post_id")
        .unwrap();
    let before = sha(&new);
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let calls = hook_calls.clone();
    let options = prepared_options(&other).rewrite::<Event>(&["label"], move |row, _| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![Value::Text(row.text("label")?.unwrap())])
    });
    let err = run(&dirs, options).await.unwrap_err().to_string();
    assert!(err.contains("index_comments_by_post_id"), "{err}");
    assert_eq!(
        hook_calls.load(Ordering::SeqCst),
        0,
        "the schema check came after rows were being written"
    );
    assert_eq!(sha(&new), before);
    assert!(!dirs.path("new.db.onrush-migrating").exists());
}

#[tokio::test]
async fn a_prepared_file_that_already_has_a_map_is_refused() {
    let dirs = Dirs::new("prep-has-map");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    Connection::open(&new)
        .unwrap()
        .execute_batch("CREATE TABLE onrush_id_map (table_name TEXT, old_id INTEGER, new_id BLOB)")
        .unwrap();
    let before = sha(&new);
    let err = run(&dirs, prepared_options(&other))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("the prepared file already has `onrush_id_map`"),
        "{err}"
    );
    assert_eq!(sha(&new), before);
}

#[tokio::test]
async fn the_copy_reads_the_snapshot_not_the_live_old_file() {
    let dirs = Dirs::new("snapshot");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let before = sha(&old);
    // Raises a CHECK error unless the attached `old` database is the snapshot file.
    let options = base(&other).__before_verify_sql(
        "CREATE TEMP TABLE snapshot_probe (ok INTEGER CHECK (ok = 1));
         INSERT INTO snapshot_probe SELECT count(*) FROM pragma_database_list \
           WHERE name = 'old' AND file LIKE '%.onrush-snapshot';
         DROP TABLE snapshot_probe;",
    );
    run(&dirs, options).await.unwrap();
    assert_eq!(sha(&old), before);
}

// ───────────────────────── installing the result ─────────────────────────

#[tokio::test]
async fn create_never_overwrites_a_file_that_appears_after_the_preflight() {
    let dirs = Dirs::new("install-race");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let target = dirs.path("new.db");
    let options = base(&other).rewrite::<Event>(&["label"], move |row, _| {
        // Another process puts a file there while the migration is running.
        std::fs::write(&target, b"late arrival").unwrap();
        Ok(vec![Value::Text(row.text("label")?.unwrap())])
    });
    let err = run(&dirs, options).await.unwrap_err().to_string();
    assert!(err.contains("never overwrites"), "{err}");
    assert_eq!(std::fs::read(dirs.path("new.db")).unwrap(), b"late arrival");
    assert_eq!(file_names(&dirs.root), ["new.db", "old.db", "other.db"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_prepared_run_keeps_the_prepared_files_permissions_owner_and_group() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let dirs = Dirs::new("prep-owner");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o640)).unwrap();
    // As root the owner can be changed; otherwise only the permissions are checked.
    let chowned = std::os::unix::fs::chown(&new, Some(4242), Some(4343)).is_ok();
    run(&dirs, prepared_options(&other)).await.unwrap();
    let meta = std::fs::metadata(&new).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o640);
    if chowned {
        assert_eq!((meta.uid(), meta.gid()), (4242, 4343));
    }
}

// ───────────────────────── the old file's side files ─────────────────────────

type FState = Option<(String, std::time::SystemTime, u64)>;

fn fstate(p: &Path) -> FState {
    std::fs::metadata(p)
        .ok()
        .map(|m| (sha(p), m.modified().unwrap(), m.len()))
}

/// The main file and its side files with their hashes, mtimes and sizes.
fn side_state(base: &Path) -> Vec<(String, FState)> {
    ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|s| {
            let p = PathBuf::from(format!("{}{s}", base.display()));
            ((*s).to_string(), fstate(&p))
        })
        .collect()
}

/// A crashed app leaves a `-wal` with frames and no `-shm`. SQLite itself creates the `-shm` to
/// read it; the main file and the `-wal` are not written, and the frames are part of the copy.
#[tokio::test]
async fn a_crashed_wal_without_shm_is_read_and_left_unwritten() {
    let src = Dirs::new("crash-src");
    let src_old = src.old("{}");
    let holder = Connection::open(&src_old).unwrap();
    holder
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
        .unwrap();
    holder
        .execute_batch("PRAGMA wal_autocheckpoint = 0")
        .unwrap();
    holder
        .execute("INSERT INTO tags (id, name) VALUES (3, 'wal-only')", [])
        .unwrap();
    let dirs = Dirs::new("crash");
    std::fs::copy(&src_old, dirs.path("old.db")).unwrap();
    std::fs::copy(
        format!("{}-wal", src_old.display()),
        dirs.path("old.db-wal"),
    )
    .unwrap();
    drop(holder);
    let (other, _) = dirs.other();
    let old = dirs.path("old.db");
    assert!(!dirs.path("old.db-shm").exists());
    let before = side_state(&old);
    std::thread::sleep(Duration::from_millis(30));
    run(&dirs, base(&other)).await.unwrap();
    let after = side_state(&old);
    assert_eq!(before[0], after[0], "the main file must not change");
    assert_eq!(before[1], after[1], "the -wal must not change");
    let repo = open_new(&dirs.path("new.db")).await;
    assert_eq!(
        repo.count::<Tag>().await.unwrap(),
        3,
        "the WAL-only row is in"
    );
}

/// A closed rollback-mode old file is untouched, side files included.
#[tokio::test]
async fn a_rollback_mode_old_file_is_untouched() {
    let dirs = Dirs::new("rollback");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let before = side_state(&old);
    std::thread::sleep(Duration::from_millis(30));
    migrate_ids::check(
        Repo::builder().register_all(),
        &old,
        &dirs.path("new.db"),
        base(&other),
    )
    .await
    .unwrap();
    run(&dirs, base(&other)).await.unwrap();
    assert_eq!(before, side_state(&old));
}

/// A `-wal`, `-shm` or `-journal` left by an earlier file at `new_db`'s path would be replayed
/// onto the verified file on the app's first open, so every one is refused in both modes, and
/// the stray file is left as it was.
#[tokio::test]
async fn side_files_of_an_earlier_file_at_the_target_are_refused() {
    for suffix in ["-wal", "-shm", "-journal"] {
        // Create: new.db is gone, its side file is not.
        let dirs = Dirs::new(&format!("stray-create{suffix}"));
        dirs.old("{}");
        let (other, _) = dirs.other();
        let stray = dirs.path(&format!("new.db{suffix}"));
        std::fs::write(&stray, b"foreign").unwrap();
        let msg = refusal(&dirs, base(&other)).await;
        assert!(msg.contains(suffix), "{msg}");
        assert_eq!(std::fs::read(&stray).unwrap(), b"foreign");

        // Prepared: a hot journal beside the prepared file.
        let dirs = Dirs::new(&format!("stray-prep{suffix}"));
        dirs.old("{}");
        let (other, _) = dirs.other();
        let new = prepared(&dirs).await;
        let before = sha(&new);
        let stray = dirs.path(&format!("new.db{suffix}"));
        std::fs::write(&stray, b"foreign").unwrap();
        let msg = run(&dirs, prepared_options(&other))
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains(suffix), "{msg}");
        assert_eq!(sha(&new), before);
        assert_eq!(std::fs::read(&stray).unwrap(), b"foreign");
    }
}

/// A leftover journal of the work or snapshot file is a crashed run's, like the files it
/// belongs to.
#[tokio::test]
async fn a_leftover_work_or_snapshot_journal_is_refused() {
    for name in [
        "new.db.onrush-migrating-journal",
        "new.db.onrush-snapshot-journal",
    ] {
        let dirs = Dirs::new(&format!("stray{name}"));
        dirs.old("{}");
        let (other, _) = dirs.other();
        std::fs::write(dirs.path(name), b"x").unwrap();
        let err = run(&dirs, base(&other)).await.unwrap_err().to_string();
        assert!(err.contains("left over"), "{err}");
        assert!(!dirs.path("new.db").exists());
    }
}

// ───────────────────── U3-1 follow-up: URL paths, rowids, defaults, mutants ─────────────────────

/// A `?`, `#` or `%` in `new_db`'s path would reach toasty's URL parser as syntax: `?` ends the
/// path, `%XX` is decoded. Every such path is refused before anything is written, whichever
/// file it would have opened, `old.db` included.
#[tokio::test]
async fn new_db_paths_that_a_url_would_misread_are_refused_and_write_nothing() {
    // (directory name below the root, whether the directory exists beforehand)
    let cases: [(&str, bool); 8] = [
        ("old.db?x", true),
        ("old.db?x", false),
        ("q?x", true),
        ("a#b", true),
        ("a%20b", true),
        ("a%2Fb", false),
        ("pct%", true),
        ("old.db?", true),
    ];
    for (i, (dir_name, exists)) in cases.iter().enumerate() {
        let dirs = Dirs::new(&format!("urlpath-{i}"));
        let old = dirs.old("{}");
        let (other, _) = dirs.other();
        if *exists {
            std::fs::create_dir_all(dirs.path(dir_name)).unwrap();
        }
        let new = dirs.path(dir_name).join("new.db");
        let tree = snapshot_tree(&dirs.root);
        let old_before = sha(&old);
        for check in [true, false] {
            let result = if check {
                migrate_ids::check(Repo::builder().register_all(), &old, &new, base(&other))
                    .await
                    .map(|_| ())
            } else {
                migrate_ids::to_uuid(Repo::builder().register_all(), &old, &new, base(&other))
                    .await
                    .map(|_| ())
            };
            let msg = result.expect_err(dir_name).to_string();
            assert!(
                msg.contains("`sqlite:` URL") || msg.contains("is special"),
                "{dir_name}: {msg}"
            );
            assert_eq!(sha(&old), old_before, "{dir_name}: old.db changed");
            assert_eq!(
                snapshot_tree(&dirs.root),
                tree,
                "{dir_name}: a file appeared, changed or vanished"
            );
        }
        assert!(!dirs.path("old.db-wal").exists() && !dirs.path("old.db-shm").exists());
        assert!(!dirs.path("old.db-journal").exists());
        assert!(!dirs.path("q").exists());
    }
}

/// Defence in depth: whatever the path check lets through, the URL is parsed with toasty's own
/// parser and must name exactly the work file.
#[tokio::test]
async fn a_percent_encoded_new_db_directory_is_refused_even_when_it_names_a_real_dir() {
    // A real directory literally called `a%20b` next to a real one called `a b`.
    let dirs = Dirs::new("urlpath-real");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    std::fs::create_dir_all(dirs.path("a b")).unwrap();
    std::fs::create_dir_all(dirs.path("a%20b")).unwrap();
    let tree = snapshot_tree(&dirs.root);
    let err = migrate_ids::to_uuid(
        Repo::builder().register_all(),
        &old,
        &dirs.path("a%20b").join("new.db"),
        base(&other),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains('%'), "{err}");
    assert_eq!(snapshot_tree(&dirs.root), tree);
}

/// Row ids survive in a copied table that has no `INTEGER PRIMARY KEY` (a plain `SELECT *`
/// renumbers them), with and without an index; a `WITHOUT ROWID` table round-trips by its key.
#[tokio::test]
async fn copied_tables_keep_their_rowids_and_without_rowid_tables_round_trip() {
    let dirs = Dirs::new("rowids");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "CREATE TABLE audit (msg TEXT);
             INSERT INTO audit (rowid, msg) VALUES (1, 'a'), (5, 'e'), (9, 'i');
             CREATE TABLE audit_idx (msg TEXT);
             CREATE INDEX audit_idx_by_msg ON audit_idx (msg);
             INSERT INTO audit_idx (rowid, msg) VALUES (3, 'c'), (40, 'x');
             CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT) WITHOUT ROWID;
             INSERT INTO kv VALUES ('a', '1'), ('b', '2');",
        )
        .unwrap();
    let options = base(&other)
        .copy_table("audit")
        .copy_table("audit_idx")
        .copy_table("kv");
    run(&dirs, options).await.unwrap();
    let conn = Connection::open(dirs.path("new.db")).unwrap();
    let rows = |sql: &str| -> Vec<(i64, String)> {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        rows("SELECT rowid, msg FROM audit ORDER BY rowid"),
        [(1, "a".into()), (5, "e".into()), (9, "i".into())]
    );
    assert_eq!(
        rows("SELECT rowid, msg FROM audit_idx ORDER BY rowid"),
        [(3, "c".into()), (40, "x".into())]
    );
    let kv: Vec<(String, String)> = conn
        .prepare("SELECT k, v FROM kv ORDER BY k")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(kv, [("a".into(), "1".into()), ("b".into(), "2".into())]);
    let sql: String = conn
        .query_row("SELECT sql FROM sqlite_master WHERE name = 'kv'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(sql.contains("WITHOUT ROWID"), "{sql}");
}

/// The content check compares the row id: a copy that renumbers is refused.
#[tokio::test]
async fn a_renumbered_rowid_in_a_copied_table_is_refused() {
    let dirs = Dirs::new("rowid-renumbered");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "CREATE TABLE audit (msg TEXT);
             INSERT INTO audit (rowid, msg) VALUES (1, 'a'), (5, 'e');",
        )
        .unwrap();
    let err = run(
        &dirs,
        base(&other)
            .copy_table("audit")
            .__before_verify_sql("UPDATE audit SET rowid = 2 WHERE rowid = 5"),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("copied table `audit`: content check failed"),
        "{err}"
    );
}

/// A virtual table (and its shadow tables) is refused by name in `copy_table`, by `check` too;
/// skipping it and its shadow tables lets the run through.
#[tokio::test]
async fn a_virtual_table_cannot_be_copied_only_skipped() {
    let dirs = Dirs::new("fts");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "CREATE VIRTUAL TABLE docs USING fts5(body);
             INSERT INTO docs (body) VALUES ('hello world');",
        )
        .unwrap();
    let shadows = [
        "docs_data",
        "docs_idx",
        "docs_content",
        "docs_docsize",
        "docs_config",
    ];
    let want = "virtual table `docs` (fts5) cannot be copied; skip it and its shadow tables with \
                skip_table and rebuild it after the move";
    let all_skipped = |o: Options| {
        shadows
            .iter()
            .fold(o.skip_table("docs"), |o, s| o.skip_table(s))
    };

    let copy_virtual = shadows
        .iter()
        .fold(base(&other).copy_table("docs"), |o, s| o.skip_table(s));
    let err = refusal(&dirs, copy_virtual.clone()).await;
    assert!(err.contains(want), "{err}");
    let err = migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        copy_virtual,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains(want), "{err}");

    // A shadow table named in copy_table is refused too.
    let copy_shadow = base(&other)
        .skip_table("docs")
        .copy_table("docs_data")
        .skip_table("docs_idx")
        .skip_table("docs_content")
        .skip_table("docs_docsize")
        .skip_table("docs_config");
    let err = refusal(&dirs, copy_shadow).await;
    assert!(
        err.contains("`docs_data` is a shadow table of the virtual table `docs` (fts5)"),
        "{err}"
    );

    // Listed in neither: the same story, with skip_table as the way out.
    let err = refusal(&dirs, base(&other)).await;
    assert!(err.contains("cannot be copied; skip it"), "{err}");

    run(&dirs, all_skipped(base(&other))).await.unwrap();
    let conn = Connection::open(dirs.path("new.db")).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'docs%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0, "the skipped index is rebuilt by the app, not copied");
}

/// No policy named anywhere: an orphan is refused, by `check` and by `to_uuid`.
#[tokio::test]
async fn an_orphan_with_no_policy_is_refused_by_default() {
    let dirs = Dirs::new("orphan-default");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let options = || base_custom(&other, true, None, false);
    let err = migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        options(),
    )
    .await
    .expect_err("check must refuse an orphan with no policy")
    .to_string();
    assert!(
        err.contains("comments.post_id") && err.contains("[4]"),
        "{err}"
    );
    assert!(!dirs.path("new.db").exists());
    let err = refusal(&dirs, options()).await;
    assert!(
        err.contains("comments.post_id") && err.contains("[4]"),
        "{err}"
    );
}

/// `typeof` is part of the model-table content check: an integer that became a real compares
/// equal as a number, so only the storage class tells.
#[tokio::test]
async fn a_changed_storage_class_alone_is_refused_in_a_model_table() {
    let dirs = Dirs::new("typeof-only");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    // The old column has no affinity and holds an integer; the prepared one is REAL, so the
    // copy stores 5.0.
    rebuild(
        &Connection::open(&old).unwrap(),
        "tags",
        "CREATE TABLE \"tags\" (\"id\" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT, \"name\")",
    );
    Connection::open(&old)
        .unwrap()
        .execute_batch(
            "UPDATE tags SET name = 5 WHERE id = 1; UPDATE tags SET name = 6 WHERE id = 2;",
        )
        .unwrap();
    let new = prepared(&dirs).await;
    {
        let conn = Connection::open(&new).unwrap();
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'tags'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let real = ddl.replace("\"name\" TEXT NOT NULL", "\"name\" REAL NOT NULL");
        assert_ne!(ddl, real, "{ddl}");
        conn.execute_batch(&format!("DROP TABLE tags; {real};"))
            .unwrap();
    }
    let err = run(&dirs, prepared_options(&other))
        .await
        .expect_err("5 became 5.0: a different storage class")
        .to_string();
    assert!(err.contains("`tags`: content check failed"), "{err}");
}

/// A side file that appears beside `new_db` while the migration runs is refused at install.
#[tokio::test]
async fn a_side_file_that_appears_during_the_run_is_refused_at_install() {
    for suffix in ["-wal", "-journal"] {
        let dirs = Dirs::new(&format!("late-side{suffix}"));
        dirs.old("{}");
        let (other, _) = dirs.other();
        let stray = dirs.path(&format!("new.db{suffix}"));
        let writer = stray.clone();
        let options = base(&other).rewrite::<Event>(&["label"], move |row, _| {
            std::fs::write(&writer, b"late arrival").unwrap();
            Ok(vec![Value::Text(row.text("label")?.unwrap())])
        });
        let err = run(&dirs, options).await.unwrap_err().to_string();
        assert!(err.contains("sits beside"), "{err}");
        assert!(!dirs.path("new.db").exists());
        assert_eq!(std::fs::read(&stray).unwrap(), b"late arrival");
    }
}

/// `Report::hook_changed` counts the rows the hook changed, not the rows it saw.
#[tokio::test]
async fn hook_changed_counts_only_the_rows_the_hook_changed() {
    let dirs = Dirs::new("hook-changed");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let report = run(
        &dirs,
        base_custom(&other, true, Some(Orphans::DropRow), true),
    )
    .await
    .unwrap();
    let pins = report.tables.iter().find(|t| t.name == "pins").unwrap();
    // Three pins; the selective hook changes the one with a `far_id` (pin 1) and hands the other
    // two back as they were.
    assert_eq!(pins.rows, 3);
    assert_eq!(pins.hook_changed, Some(1));
}

/// The migrator's tables and the stamp are checked, not just written.
#[tokio::test]
async fn a_corrupted_stamp_or_an_extra_object_is_refused() {
    let cases = [
        (
            "UPDATE onrush_id_migration SET value = 'tampered' WHERE key = 'app_version'",
            "onrush_id_migration holds",
        ),
        (
            "INSERT INTO onrush_id_migration (key, value) VALUES ('extra', 'x')",
            "onrush_id_migration holds",
        ),
        ("CREATE TABLE sneaky (x)", "beyond the registry's tables"),
    ];
    for (i, (sql, want)) in cases.iter().enumerate() {
        let msg = corrupted(&format!("stamp-{i}"), sql).await;
        assert!(msg.contains(want), "{sql}: {msg}");
    }
}

/// A prepared WAL-mode file stays WAL-mode, with no side files left behind.
#[tokio::test]
async fn a_prepared_wal_file_stays_wal_and_a_rollback_one_stays_rollback() {
    for wal in [true, false] {
        let dirs = Dirs::new(&format!("prep-journal-{wal}"));
        dirs.old("{}");
        let (other, _) = dirs.other();
        let new = prepared(&dirs).await;
        if wal {
            set_wal(&new);
        }
        run(&dirs, prepared_options(&other)).await.unwrap();
        let mode: String = Connection::open(&new)
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode == "wal", wal, "journal_mode is {mode}");
        assert!(!dirs.path("new.db-wal").exists() && !dirs.path("new.db-shm").exists());
    }
}

// ───────────────────────── review notes (U3-1 follow-up) ─────────────────────────

/// The new file holds password hashes and TOTP secrets: it gets the old file's permissions, and
/// the snapshot and work files are owner-only while they exist.
#[cfg(unix)]
#[tokio::test]
async fn create_gives_the_new_file_the_old_files_permissions() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Mutex;
    for mode in [0o600, 0o640] {
        let dirs = Dirs::new(&format!("create-mode-{mode:o}"));
        let old = dirs.old("{}");
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(mode)).unwrap();
        let (other, _) = dirs.other();
        let seen: Arc<Mutex<Vec<u32>>> = Arc::default();
        let (work, snapshot) = (
            dirs.path("new.db.onrush-migrating"),
            dirs.path("new.db.onrush-snapshot"),
        );
        let probe = seen.clone();
        let options = base(&other).rewrite::<Event>(&["label"], move |row, _| {
            for p in [&work, &snapshot] {
                let m = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
                probe.lock().unwrap().push(m);
            }
            Ok(vec![Value::Text(row.text("label")?.unwrap())])
        });
        run(&dirs, options).await.unwrap();
        let got = std::fs::metadata(dirs.path("new.db"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(got, mode, "new.db must have the old file's mode");
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|m| *m == 0o600),
            "work and snapshot files are 0600 while they exist: {seen:?}"
        );
    }
}

#[tokio::test]
async fn a_content_refusal_names_the_offending_rows_and_the_column() {
    let msg = corrupted(
        "detail-col",
        "UPDATE tags SET name = 'WEB' WHERE name = 'web'",
    )
    .await;
    assert!(
        msg.contains(
            "`tags`: content check failed, an old row has no identical new row (1): old id 2 \
             differs in column `name`"
        ),
        "{msg}"
    );
    assert!(!msg.contains("WEB"), "values must never be printed: {msg}");
    let msg = corrupted("detail-gone", "DELETE FROM tags WHERE name = 'web'").await;
    assert!(
        msg.contains("old id 2 has no row with that key on the other side"),
        "{msg}"
    );
    // A copied table is keyed by its rowid.
    let msg = corrupted(
        "detail-rowid",
        "UPDATE onrush_jobs SET queue = 'zzz' WHERE name = 'live'",
    )
    .await;
    assert!(
        msg.contains("copied table `onrush_jobs`: content check failed")
            && msg.contains("rowid 2 differs in column `queue`"),
        "{msg}"
    );
    assert!(!msg.contains("zzz"), "{msg}");
}

#[tokio::test]
async fn text_that_is_not_utf8_is_never_handed_to_a_hook_lossily() {
    let dirs = Dirs::new("bad-utf8");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch("UPDATE pins SET pin_key = CAST(x'80ff' AS TEXT) WHERE id = 2")
        .unwrap();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("`pins.pin_key`")
            && err.contains("not valid UTF-8")
            && err.contains("old id 2"),
        "{err}"
    );
}

/// A hook that hands back the uuid it was given is not a change.
#[tokio::test]
async fn hook_changed_does_not_count_an_unchanged_uuid_blob() {
    let dirs = Dirs::new("hook-uuid");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let options = base(&other).rewrite::<Comment>(&["ext"], |row, _| {
        let Some(migrate_ids::Cell::Blob(b)) = row.cell("ext") else {
            return Err(Error::internal("ext is not a blob"));
        };
        let id = Uuid::from_slice(b).map_err(|e| Error::internal(e.to_string()))?;
        Ok(vec![Value::Uuid(id)])
    });
    let report = run(&dirs, options).await.unwrap();
    let comments = report.tables.iter().find(|t| t.name == "comments").unwrap();
    assert_eq!(comments.hook_changed, Some(0));
}

#[tokio::test]
async fn a_view_in_the_old_file_must_be_named_with_skip_table() {
    let dirs = Dirs::new("views");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch("CREATE VIEW v_recent AS SELECT id, title FROM posts")
        .unwrap();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("the view `v_recent`")
            && err.contains("recreate it after the move")
            && err.contains("skip_table(\"v_recent\")"),
        "{err}"
    );
    let err = refusal(&dirs, base(&other).copy_table("v_recent")).await;
    assert!(err.contains("`v_recent` is a view, not a table"), "{err}");
    let report = run(&dirs, base(&other).skip_table("v_recent"))
        .await
        .unwrap();
    assert!(report.skipped_tables.contains(&"v_recent".to_owned()));
    let conn = Connection::open(dirs.path("new.db")).unwrap();
    let views: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'view'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(views, 0);
}

#[tokio::test]
async fn skip_table_of_an_absent_table_is_a_noop_but_copy_table_is_refused() {
    let dirs = Dirs::new("absent");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let err = refusal(&dirs, base(&other).copy_table("never_existed")).await;
    assert!(
        err.contains("copy_table(\"never_existed\"): the old database has no such table"),
        "{err}"
    );
    let report = run(&dirs, base(&other).skip_table("never_existed"))
        .await
        .unwrap();
    assert_eq!(report.skipped_absent, ["never_existed"]);
    assert!(!report.skipped_tables.contains(&"never_existed".to_owned()));
    assert!(
        report
            .to_string()
            .contains("skipped (absent): never_existed"),
        "{report}"
    );
}

#[tokio::test]
async fn a_time_column_of_milliseconds_is_refused() {
    let dirs = Dirs::new("time-ms");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch("UPDATE events SET created_secs = 1650000000000 WHERE id = 1")
        .unwrap();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("`events.created_secs`") && err.contains("milliseconds"),
        "{err}"
    );
    let checked = migrate_ids::check(
        Repo::builder().register_all(),
        &dirs.path("old.db"),
        &dirs.path("new.db"),
        base(&other),
    )
    .await
    .expect_err("check refuses it too")
    .to_string();
    assert!(checked.contains("milliseconds"), "{checked}");
}

#[tokio::test]
async fn a_seed_time_in_the_future_is_refused() {
    let dirs = Dirs::new("seed-future");
    dirs.old("{}");
    let (other, _) = dirs.other();
    let tomorrow = SystemTime::now() + Duration::from_secs(86_400);
    let err = refusal(&dirs, base(&other).seed(SEED, tomorrow)).await;
    assert!(err.contains("`minted_at` is in the future"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_prepared_file_is_refused() {
    let dirs = Dirs::new("prep-symlink");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    let new = prepared(&dirs).await;
    let real = dirs.path("real.db");
    std::fs::rename(&new, &real).unwrap();
    std::os::unix::fs::symlink(&real, &new).unwrap();
    let (before_real, before_old) = (sha(&real), sha(&old));
    let err = run(&dirs, prepared_options(&other))
        .await
        .expect_err("a symlinked new_db is refused")
        .to_string();
    assert!(err.contains("is a symbolic link"), "{err}");
    assert_eq!(sha(&real), before_real);
    assert_eq!(sha(&old), before_old);
    assert!(
        std::fs::symlink_metadata(&new)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// The post-copy storage check: a uuid column must hold a 16-byte BLOB, whatever the content
/// check says (a verbatim copy of a TEXT value is "identical").
#[tokio::test]
async fn a_text_value_in_a_uuid_column_is_refused_after_the_copy() {
    let dirs = Dirs::new("uuid-text");
    let old = dirs.old("{}");
    let (other, _) = dirs.other();
    Connection::open(&old)
        .unwrap()
        .execute_batch("UPDATE comments SET ext = '0123456789abcdef' WHERE id = 1")
        .unwrap();
    let err = refusal(&dirs, base(&other)).await;
    assert!(
        err.contains("`comments.ext`: 1 value(s) are not a 16-byte blob"),
        "{err}"
    );
}
