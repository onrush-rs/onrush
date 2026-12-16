//! `Query::delete_unless_last` — the "won't remove the last surviving sibling"
//! guarded delete that `onrush_auth::passkey::remove_unless_last_factor` used up to 0.25.
//!
//! The single-connection, non-concurrent tests below cover the contract:
//! correlation to the actual target row, the "must narrow to at most one row"
//! enforcement, `SiblingGuard::Waive`, zero-match, and soft-delete rejection.
//!
//! The concurrency tests at the bottom are the empirical part: two concurrent
//! callers racing to remove two *different* sibling rows must never both
//! succeed (the historical bug this method exists to close — see
//! `onrush_orm::aggregate::execute_delete_unless_last`'s doc for why a
//! `COUNT(*)` folded into the `DELETE`'s own `WHERE` clause is not enough on
//! PostgreSQL). Run against **file-backed** SQLite — in-memory SQLite gives
//! each pooled connection its own database and hides the race entirely — and,
//! separately, against real PostgreSQL (`postgres.rs`, gated on
//! `TEST_DATABASE_URL` + `--features postgres`, same as every other
//! Postgres-only test in this crate). The 2-way race above is generalized to
//! 3-way and 5-way below (`race_round_n_way`), on both backends — this is the
//! in-tree race harness `execute_delete_unless_last`'s doc cites for its
//! "removing the `ORDER BY` fails no test in this crate's race harness" claim.
//!
//! A "guard-bypassed" control runs the exact same concurrent harness against
//! the naive check-then-act shape this method replaces (count survivors, then
//! `destroy` if more than one) — proving the harness actually detects the bug
//! it exists to catch, not just that it stays quiet.
//!
//! `race_sqlite_insert_replay_cannot_reproduce_the_bug_but_pins_the_fix`
//! replays a different race: a removal racing a concurrent *insert* that
//! lands between the target read and the eventual `DELETE`, rather than two
//! removals racing each other — see `postgres_delete_unless_last_insert_race`
//! in `postgres.rs` for the full account (reproduced there against real
//! PostgreSQL) and `onrush_orm::aggregate::execute_delete_unless_last`'s doc
//! for the fix. Its name says plainly what it can and can't do: file-backed
//! SQLite cannot reproduce the bug at all — `BEGIN IMMEDIATE` holds the
//! single write lock for the whole transaction, so the concurrent insert
//! simply cannot commit inside the window, and the whole SQLite suite still
//! passes even with the pre-fix code the Postgres test above catches. What
//! this test does verify is that the fixed code path still runs correctly
//! under a second, independent backend and the same concurrent-insert shape
//! — a regression pin, not a bug detector.

use onrush_orm::uuid::Uuid;
use onrush_orm::{Changeset, Error, Repo, Resource, SiblingGuard, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Credential {
    #[key]
    #[auto]
    id: Uuid,
    user_id: i64,
    #[rush(required)]
    label: String,
}

/// Soft-delete twin, for the "not supported" rejection test.
#[derive(Clone, toasty::Model, Resource)]
struct SoftCredential {
    #[key]
    #[auto]
    id: Uuid,
    user_id: i64,
    #[rush(required)]
    label: String,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
}

/// A nullable-sibling-field twin, for the `NULL` sibling-value test — `user_id`
/// on [`Credential`] is not nullable, so it can never surface the "compares
/// against NULL" refusal `push_param` raises when a filter value is `Value::Null`.
#[derive(Clone, toasty::Model, Resource)]
struct NullableGroupCredential {
    #[key]
    #[auto]
    id: Uuid,
    group_id: Option<i64>,
    #[rush(required)]
    label: String,
}

async fn setup() -> Repo {
    let repo = Repo::builder()
        .register::<Credential>()
        .register::<SoftCredential>()
        .register::<NullableGroupCredential>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo
}

async fn seed(repo: &Repo, user_id: i64, label: &str) -> Uuid {
    let row: Credential = repo
        .create_with(
            Changeset::new()
                .put(Credential::USER_ID, user_id)
                .put(Credential::LABEL, label),
        )
        .await
        .unwrap();
    row.id
}

// --- Non-concurrent contract ------------------------------------------------

#[tokio::test]
async fn removes_when_a_sibling_survives() {
    let repo = setup().await;
    let a = seed(&repo, 1, "a").await;
    let _b = seed(&repo, 1, "b").await;

    let affected = repo
        .query::<Credential>()
        .filter(Credential::ID.eq(a))
        .filter(Credential::USER_ID.eq(1))
        .delete_unless_last(SiblingGuard::Require, "user_id")
        .await
        .unwrap();
    assert_eq!(affected, 1);
    assert!(repo.fetch::<Credential>(a).await.unwrap().is_none());
}

#[tokio::test]
async fn refuses_the_last_row() {
    let repo = setup().await;
    let only = seed(&repo, 1, "only").await;

    let affected = repo
        .query::<Credential>()
        .filter(Credential::ID.eq(only))
        .filter(Credential::USER_ID.eq(1))
        .delete_unless_last(SiblingGuard::Require, "user_id")
        .await
        .unwrap();
    assert_eq!(affected, 0);
    assert!(
        repo.fetch::<Credential>(only).await.unwrap().is_some(),
        "the last row must survive a refused removal"
    );
}

#[tokio::test]
async fn waive_bypasses_the_guard() {
    let repo = setup().await;
    let only = seed(&repo, 1, "only").await;

    let affected = repo
        .query::<Credential>()
        .filter(Credential::ID.eq(only))
        .filter(Credential::USER_ID.eq(1))
        .delete_unless_last(SiblingGuard::Waive, "user_id")
        .await
        .unwrap();
    assert_eq!(affected, 1, "Waive must remove even the last row");
    assert!(repo.fetch::<Credential>(only).await.unwrap().is_none());
}

#[tokio::test]
async fn zero_matched_rows_is_a_no_op() {
    let repo = setup().await;
    seed(&repo, 1, "a").await;

    let affected = repo
        .query::<Credential>()
        .filter(Credential::ID.eq(Uuid::nil()))
        .delete_unless_last(SiblingGuard::Require, "user_id")
        .await
        .unwrap();
    assert_eq!(affected, 0);
}

#[tokio::test]
async fn matching_more_than_one_row_is_refused_not_widened() {
    // The invariant this method exists to protect ("never strip a group to
    // zero") would be violated by its own bug if a multi-row match just
    // deleted everything: 3 siblings in, `filters` matching all 3, "removed"
    // would report 3 and survivors would be 0. It must refuse instead.
    let repo = setup().await;
    seed(&repo, 1, "a").await;
    seed(&repo, 1, "b").await;
    seed(&repo, 1, "c").await;

    let err = repo
        .query::<Credential>()
        .filter(Credential::USER_ID.eq(1)) // matches all three — not narrowed to one
        .delete_unless_last(SiblingGuard::Require, "user_id")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "got: {err:?}");
    assert_eq!(
        repo.count::<Credential>().await.unwrap(),
        3,
        "a rejected call must not have deleted anything"
    );
}

#[tokio::test]
async fn the_guard_is_scoped_to_the_matching_sibling_group_only() {
    // Correlation, not global counting: user 2's four rows must not rescue a
    // removal from user 1's group of one.
    let repo = setup().await;
    let solo = seed(&repo, 1, "solo").await;
    for i in 0..4 {
        seed(&repo, 2, &format!("other-{i}")).await;
    }

    let affected = repo
        .query::<Credential>()
        .filter(Credential::ID.eq(solo))
        .filter(Credential::USER_ID.eq(1))
        .delete_unless_last(SiblingGuard::Require, "user_id")
        .await
        .unwrap();
    assert_eq!(
        affected, 0,
        "user 2's rows must not count as user 1's siblings"
    );
    assert!(repo.fetch::<Credential>(solo).await.unwrap().is_some());
}

#[tokio::test]
async fn soft_delete_resources_are_rejected() {
    let repo = setup().await;
    let row: SoftCredential = repo
        .create_with(
            Changeset::new()
                .put(SoftCredential::USER_ID, 1)
                .put(SoftCredential::LABEL, "a"),
        )
        .await
        .unwrap();

    let err = repo
        .query::<SoftCredential>()
        .filter(SoftCredential::ID.eq(row.id))
        .delete_unless_last(SiblingGuard::Require, "user_id")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "got: {err:?}");
}

#[tokio::test]
async fn a_null_sibling_field_value_safe_fails_instead_of_deleting() {
    // `sibling_field`'s value is read straight off the target row (never a
    // caller-supplied bind — see `execute_delete_unless_last`'s doc), so a
    // `NULL` there reaches the sibling-lock query as `Value::Null`. Something
    // refuses to bind a NULL there (SQL comparisons against NULL — `=NULL` —
    // never match, including the row itself, which would silently make the
    // "lock every sibling" query see zero rows even for a group of two) — this
    // test is an end-to-end pin on that refusal, not a probe of which layer
    // raises it: it could be this crate's own `push_param`, or toasty's
    // raw-SQL layer refusing independently first: the two are indistinguishable
    // from here. The refusal is loud (`Err`, not a delete) either way, and the
    // row must survive it.
    let repo = setup().await;
    let row: NullableGroupCredential = repo
        .create_with(Changeset::new().put(NullableGroupCredential::LABEL, "a"))
        .await
        .unwrap();
    assert!(row.group_id.is_none());

    let err = repo
        .query::<NullableGroupCredential>()
        .filter(NullableGroupCredential::ID.eq(row.id))
        .delete_unless_last(SiblingGuard::Require, "group_id")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Internal(_)), "got: {err:?}");
    assert!(
        repo.fetch::<NullableGroupCredential>(row.id)
            .await
            .unwrap()
            .is_some(),
        "a NULL sibling-field value must refuse the removal, not delete the row"
    );
}

// --- Concurrency: file-backed SQLite ----------------------------------------
//
// In-memory SQLite gives each pooled connection its own database and hides
// the race entirely — a file-backed database is what makes two `Repo`s
// genuinely contend on the same rows.

struct FileDb {
    path: std::path::PathBuf,
}
impl FileDb {
    fn new(tag: &str) -> Self {
        let dir = onrush_test::unique_temp_dir(&format!("orm-delete-unless-last-{tag}"));
        std::fs::create_dir_all(&dir).unwrap();
        FileDb {
            path: dir.join("db.sqlite"),
        }
    }
    fn url(&self) -> String {
        format!("sqlite:{}", self.path.display())
    }
    async fn repo(&self) -> Repo {
        let repo = Repo::builder()
            .register::<Credential>()
            .connect(&self.url())
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        repo
    }
}
impl Drop for FileDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
    }
}

/// One round: a fresh two-row sibling group, two callers racing to remove a
/// *different* row each, synchronized by a barrier so both reads land before
/// either write commits in the overwhelming majority of runs. Returns the
/// number of rows left standing afterward — `1` is correct (exactly one
/// removal may win), `0` is the bug (both won), `2` would mean neither did
/// (also a bug, but not the one this harness is built to catch).
async fn race_round_guarded(file: &FileDb, user_id: i64) -> u64 {
    let repo = file.repo().await;
    let a = seed(&repo, user_id, "a").await;
    let b = seed(&repo, user_id, "b").await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for target in [a, b] {
        let repo = file.repo().await;
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            repo.query::<Credential>()
                .filter(Credential::ID.eq(target))
                .filter(Credential::USER_ID.eq(user_id))
                .delete_unless_last(SiblingGuard::Require, "user_id")
                .await
                .unwrap()
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    repo.query::<Credential>()
        .filter(Credential::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

/// The naive, pre-fix shape: count siblings, then unconditionally `destroy`
/// if more than one — two entirely separate statements, no lock, no
/// transaction. This is what `delete_unless_last` replaces; run through the
/// identical harness as the control that proves the harness is not a
/// tautology.
async fn race_round_bypassed(file: &FileDb, user_id: i64) -> u64 {
    let repo = file.repo().await;
    let a = seed(&repo, user_id, "a").await;
    let b = seed(&repo, user_id, "b").await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for target in [a, b] {
        let repo = file.repo().await;
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let siblings = repo
                .query::<Credential>()
                .filter(Credential::USER_ID.eq(user_id))
                .count()
                .await
                .unwrap();
            if siblings > 1 {
                repo.destroy::<Credential>(target).await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    repo.query::<Credential>()
        .filter(Credential::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

const ROUNDS: i64 = 25;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn race_sqlite_guarded_never_strips_the_group_to_zero() {
    let file = FileDb::new("guarded");
    let mut zeroed = 0;
    let mut not_one = 0;
    for round in 0..ROUNDS {
        let survivors = race_round_guarded(&file, round).await;
        if survivors == 0 {
            zeroed += 1;
        }
        // `zeroed == 0` alone would also pass for a guard that live-locked —
        // refused *both* racers every round (survivors == 2, neither
        // removal ever won) instead of genuinely resolving the conflict.
        // Exactly one of the two racing removals must win: assert that
        // directly rather than only the absence of the zero-survivor bug.
        if survivors != 1 {
            not_one += 1;
        }
    }
    assert_eq!(
        zeroed, 0,
        "delete_unless_last must never leave a group of two at zero survivors \
         ({zeroed}/{ROUNDS} rounds did)"
    );
    assert_eq!(
        not_one, 0,
        "exactly one of the two racing removals must win every round — got a survivor \
         count other than 1 in {not_one}/{ROUNDS} rounds (2 would mean the guard \
         live-locked and refused both racers instead of resolving the race)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn race_sqlite_bypassed_guard_control_reproduces_the_bug() {
    // Proves the harness actually detects the bug it exists to catch — not
    // just that the fixed path stays quiet. Uses a disjoint `user_id` range
    // from the guarded test above so the two can run in any order.
    let file = FileDb::new("bypassed");
    let mut zeroed = 0;
    for round in 0..ROUNDS {
        let survivors = race_round_bypassed(&file, 1_000_000 + round).await;
        if survivors == 0 {
            zeroed += 1;
        }
    }
    assert!(
        zeroed > 0,
        "the naive check-then-act shape was expected to lose rows at least \
         once in {ROUNDS} rounds — got {zeroed}/{ROUNDS}; if this ever reads \
         0, the harness itself (barrier/timing) may no longer be exercising \
         the race and needs re-checking, not the guarded path above"
    );
    eprintln!(
        "race_sqlite_bypassed_guard_control_reproduces_the_bug: {zeroed}/{ROUNDS} rounds \
         lost a sibling to zero (this is the expected, bug-reproducing outcome)"
    );
}

// --- Concurrency: N-way races, file-backed SQLite ---------------------------
//
// Generalizes `race_round_guarded` from 2 siblings/2 racers to `n`/`n`. Every
// racer's sibling-group lock ("every row sharing the same sibling-scoping
// value") covers the *entire* n-row group regardless of which row it
// individually targets, so all `n` concurrent transactions contend on the
// same lock set and serialize; each one that proceeds re-reads the
// post-commit state. That makes the outcome deterministic, not just
// "never zero": exactly one survivor every round, for any `n`. Backs the
// "2-, 3-, and 5-way … races" this crate's race harness is cited as having
// in `execute_delete_unless_last`'s doc.

/// One round: `n` siblings, `n` racers each removing a distinct one,
/// synchronized by a single `n`-party barrier. Returns the final survivor
/// count — `1` is the (deterministic) correct outcome, `0` is the bug.
async fn race_round_n_way(file: &FileDb, user_id: i64, n: usize) -> u64 {
    let repo = file.repo().await;
    let mut targets = Vec::with_capacity(n);
    for i in 0..n {
        targets.push(seed(&repo, user_id, &format!("s{i}")).await);
    }

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(n));
    let mut tasks = Vec::new();
    for target in targets {
        let repo = file.repo().await;
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            repo.query::<Credential>()
                .filter(Credential::ID.eq(target))
                .filter(Credential::USER_ID.eq(user_id))
                .delete_unless_last(SiblingGuard::Require, "user_id")
                .await
                .unwrap()
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    repo.query::<Credential>()
        .filter(Credential::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

const N_WAY_ROUNDS: i64 = 15;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn race_sqlite_three_way_never_strips_the_group_to_zero() {
    let file = FileDb::new("three-way");
    let mut zeroed = 0;
    let mut not_one = 0;
    for round in 0..N_WAY_ROUNDS {
        let survivors = race_round_n_way(&file, 2_000_000 + round, 3).await;
        if survivors == 0 {
            zeroed += 1;
        }
        if survivors != 1 {
            not_one += 1;
        }
    }
    assert_eq!(
        zeroed, 0,
        "a 3-way race must never strip a 3-row sibling group to zero survivors \
         ({zeroed}/{N_WAY_ROUNDS} rounds did)"
    );
    assert_eq!(
        not_one, 0,
        "a 3-way race over a 3-row group must deterministically converge on exactly \
         one survivor — got a count other than 1 in {not_one}/{N_WAY_ROUNDS} rounds"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn race_sqlite_five_way_never_strips_the_group_to_zero() {
    let file = FileDb::new("five-way");
    let mut zeroed = 0;
    let mut not_one = 0;
    for round in 0..N_WAY_ROUNDS {
        let survivors = race_round_n_way(&file, 3_000_000 + round, 5).await;
        if survivors == 0 {
            zeroed += 1;
        }
        if survivors != 1 {
            not_one += 1;
        }
    }
    assert_eq!(
        zeroed, 0,
        "a 5-way race must never strip a 5-row sibling group to zero survivors \
         ({zeroed}/{N_WAY_ROUNDS} rounds did)"
    );
    assert_eq!(
        not_one, 0,
        "a 5-way race over a 5-row group must deterministically converge on exactly \
         one survivor — got a count other than 1 in {not_one}/{N_WAY_ROUNDS} rounds"
    );
}

// --- Concurrency: insert-race, file-backed SQLite ---------------------------

/// One round: a fresh one-row group (`label = "target"`), one task removing
/// it by `(user_id, label)` — not by id — racing a second task inserting a
/// second row sharing both. See the module doc and
/// `postgres_delete_unless_last_insert_race` for the full account. Returns
/// the final row count: `0` would be the bug (both rows gone), `1` the fix
/// working under the race window, `2` no meaningful overlap this round.
async fn insert_race_round(file: &FileDb, user_id: i64) -> u64 {
    let repo = file.repo().await;
    let _target = seed(&repo, user_id, "target").await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

    let remover = {
        let repo = file.repo().await;
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            repo.query::<Credential>()
                .filter(Credential::USER_ID.eq(user_id))
                .filter(Credential::LABEL.eq("target"))
                .delete_unless_last(SiblingGuard::Require, "user_id")
                .await
        })
    };
    let inserter = {
        let repo = file.repo().await;
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            seed(&repo, user_id, "target").await
        })
    };

    let _ = remover.await.unwrap();
    let _ = inserter.await.unwrap();

    repo.query::<Credential>()
        .filter(Credential::USER_ID.eq(user_id))
        .count()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn race_sqlite_insert_replay_cannot_reproduce_the_bug_but_pins_the_fix() {
    let file = FileDb::new("insert-race");
    let mut zeroed = 0;
    for round in 0..ROUNDS {
        let survivors = insert_race_round(&file, round).await;
        if survivors == 0 {
            zeroed += 1;
        }
    }
    assert_eq!(
        zeroed, 0,
        "a concurrent INSERT must never widen delete_unless_last's DELETE beyond the row \
         it identified ({zeroed}/{ROUNDS} rounds did)"
    );
}
