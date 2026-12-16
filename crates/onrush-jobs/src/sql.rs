//! Every SQL statement the crate runs, rendered per dialect.
//!
//! The two backends differ in exactly two ways:
//!
//! - **Placeholders** — SQLite numbers them `?1, ?2, …`; Postgres `$1, $2, …`.
//! - **The claim lock** — Postgres adds `FOR UPDATE SKIP LOCKED` to the claim
//!   subquery so concurrent workers skip rows another transaction holds; SQLite
//!   needs nothing extra because a single `UPDATE … RETURNING` statement is
//!   already atomic under its one-writer model.
//!
//! Keeping the strings in one place makes the dialect differences unit-testable
//! without a live server (the Postgres strings are asserted below, mirroring how
//! `onrush-orm`'s migrations tests treat Postgres SQL).

use crate::schema::{Backend, TABLE};

/// The `n`-th bind placeholder (1-based) on `backend`.
fn ph(backend: Backend, n: usize) -> String {
    match backend {
        Backend::Sqlite => format!("?{n}"),
        Backend::Postgres => format!("${n}"),
    }
}

/// The states that make a keyed job "pending" for uniqueness purposes — kept in
/// sync with the partial unique index in [`crate::schema`].
const PENDING_STATES: &str = "'available', 'scheduled', 'retryable', 'running'";

/// Insert a new job. Binds, in order: `name, queue, args, state, max_attempts,
/// unique_key, inserted_at, scheduled_at`. Returns the new `id`.
pub(crate) fn insert(backend: Backend) -> String {
    format!(
        "INSERT INTO {TABLE} \
         (name, queue, args, state, attempt, max_attempts, unique_key, inserted_at, scheduled_at) \
         VALUES ({}, {}, {}, {}, 0, {}, {}, {}, {}) \
         RETURNING id",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
        ph(backend, 4),
        ph(backend, 5),
        ph(backend, 6),
        ph(backend, 7),
        ph(backend, 8),
    )
}

/// Atomically claim the oldest available job on a queue, for one of `names`
/// (the job types this runner has handlers for — anything else is left alone
/// for another runner). Binds, in order: `attempted_at, queue, name…`. Returns
/// `id, name, queue, args, attempt, max_attempts, lease, inserted_at` or no rows.
///
/// One statement does select-and-mark together:
///
/// - **SQLite**: a single `UPDATE … RETURNING` is atomic (one writer at a
///   time), and the re-check `AND state = 'available'` in the outer `WHERE`
///   keeps the claim correct even if the subquery raced another writer.
/// - **Postgres**: the subquery takes a row lock with `FOR UPDATE SKIP LOCKED`,
///   so parallel claimers each get a *different* row instead of waiting.
pub(crate) fn claim(backend: Backend, names: usize) -> String {
    assert!(
        names > 0,
        "a runner with no registered jobs has nothing to claim"
    );
    let name_placeholders = (0..names)
        .map(|i| ph(backend, 3 + i))
        .collect::<Vec<_>>()
        .join(", ");
    let lock = match backend {
        Backend::Sqlite => "",
        Backend::Postgres => " FOR UPDATE SKIP LOCKED",
    };
    format!(
        "UPDATE {TABLE} \
         SET state = 'running', attempt = attempt + 1, lease = lease + 1, attempted_at = {} \
         WHERE id = (\
         SELECT id FROM {TABLE} \
         WHERE state = 'available' AND queue = {} AND name IN ({name_placeholders}) \
         ORDER BY scheduled_at, id \
         LIMIT 1{lock}) \
         AND state = 'available' \
         RETURNING id, name, queue, args, attempt, max_attempts, lease, inserted_at",
        ph(backend, 1),
        ph(backend, 2),
    )
}

/// Insert one periodic tick **only if no row in any state carries its unique
/// key yet** — the tick's job row (completed/discarded included) is the
/// durable ledger that says "this tick already fired", so a runner that
/// restarts after the tick's job finished does not fire it again (the partial
/// unique index alone frees a key once its job completes). Concurrent inserts
/// that race past the `NOT EXISTS` are still caught by the partial unique
/// index while both rows are pending.
///
/// The ticks of one job only move **forward**: the insert is also skipped when
/// the job already has a tick row with a **later** key (`periodic:<name>:<ts>`,
/// the fixed-width timestamp sorts as text). A changed schedule or zone (the
/// upgrade to cron in the app zone, a new `RUSH_TIME_ZONE`, an edited
/// expression) would otherwise fire its most recent past occurrence on boot,
/// although the old schedule already ran after it.
///
/// Binds, in order: `name, queue, args, max_attempts, unique_key, inserted_at,
/// scheduled_at` (the name placeholder is referenced twice, the key placeholder
/// three times). Returns the new `id`, or no rows when skipped.
pub(crate) fn insert_periodic(backend: Backend) -> String {
    format!(
        "INSERT INTO {TABLE} \
         (name, queue, args, state, attempt, max_attempts, unique_key, inserted_at, scheduled_at) \
         SELECT {}, {}, {}, 'available', 0, {}, {}, {}, {} \
         WHERE NOT EXISTS (SELECT 1 FROM {TABLE} WHERE unique_key = {key} \
         OR (name = {name} AND unique_key > {key} \
         AND substr(unique_key, 1, length('periodic:' || {name} || ':')) \
         = 'periodic:' || {name} || ':')) \
         RETURNING id",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
        ph(backend, 4),
        ph(backend, 5),
        ph(backend, 6),
        ph(backend, 7),
        key = ph(backend, 5),
        name = ph(backend, 1),
    )
}

/// Promote due `scheduled`/`retryable` jobs to `available`. Bind: `now`.
pub(crate) fn promote(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'available' \
         WHERE state IN ('scheduled', 'retryable') AND scheduled_at <= {}",
        ph(backend, 1),
    )
}

/// Promote **every** `scheduled`/`retryable` job regardless of time — the test
/// harness's drain uses this so future-scheduled work and pending retries run
/// inline immediately.
pub(crate) fn promote_all() -> String {
    format!("UPDATE {TABLE} SET state = 'available' WHERE state IN ('scheduled', 'retryable')")
}

/// Mark a running job completed. Binds: `finished_at, id, lease`.
pub(crate) fn complete(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'completed', finished_at = {}, error = NULL \
         WHERE id = {} AND state = 'running' AND lease = {}",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
    )
}

/// Park a failed job for retry after its backoff. Binds: `scheduled_at, error, id, lease`.
pub(crate) fn retry(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'retryable', scheduled_at = {}, error = {} \
         WHERE id = {} AND state = 'running' AND lease = {}",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
        ph(backend, 4),
    )
}

/// Discard a running job (attempts exhausted, or a permanent failure such as
/// undeserializable args). Binds: `finished_at, error, id, lease`.
pub(crate) fn discard(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'discarded', finished_at = {}, error = {} \
         WHERE id = {} AND state = 'running' AND lease = {}",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
        ph(backend, 4),
    )
}

/// Reaper, pass 1: a job stuck `running` past the visibility timeout whose
/// attempts are exhausted is discarded with an explanatory error.
/// Binds: `finished_at, error, cutoff`.
pub(crate) fn reap_discard(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'discarded', finished_at = {}, error = {} \
         WHERE state = 'running' AND attempted_at <= {} AND attempt >= max_attempts",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
    )
}

/// Reaper, pass 2: a stuck job with attempts left is released back to
/// `available` for another worker (its claim already counted an attempt).
/// Bind: `cutoff`.
pub(crate) fn reap_release(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'available' \
         WHERE state = 'running' AND attempted_at <= {} AND attempt < max_attempts",
        ph(backend, 1),
    )
}

/// Counts by state, for [`crate::stats`]. Identical on both backends.
pub(crate) fn stats() -> String {
    format!("SELECT state, COUNT(*) FROM {TABLE} GROUP BY state")
}

/// Counts by (queue, state), for [`crate::stats_by_queue`]. Identical on both
/// backends.
pub(crate) fn stats_by_queue() -> String {
    format!("SELECT queue, state, COUNT(*) FROM {TABLE} GROUP BY queue, state ORDER BY queue")
}

/// The most recently discarded jobs with their recorded errors, newest first.
/// `finished_at` is always set on the discard paths, but `COALESCE` keeps rows
/// forced into `discarded` by hand (tests, surgery) sorting last on both
/// backends (Postgres would otherwise put NULLs first under `DESC`).
/// Bind: `limit`.
pub(crate) fn recent_discarded(backend: Backend) -> String {
    format!(
        "SELECT id, name, queue, attempt, error, finished_at FROM {TABLE} \
         WHERE state = 'discarded' \
         ORDER BY COALESCE(finished_at, '') DESC, id DESC \
         LIMIT {}",
        ph(backend, 1),
    )
}

/// Non-terminal jobs (the operator's "what's outstanding" view), newest first.
/// Bind: `limit`.
pub(crate) fn recent_active(backend: Backend) -> String {
    format!(
        "SELECT id, name, queue, state, attempt, scheduled_at, error FROM {TABLE} \
         WHERE state IN ('available', 'scheduled', 'retryable', 'running') \
         ORDER BY id DESC \
         LIMIT {}",
        ph(backend, 1),
    )
}

/// Operator cancel: discard a job regardless of state, as long as it hasn't
/// already reached a terminal one — `completed`/`discarded` stay untouched (no
/// "cancelling" what's already over). Unlike [`discard`], not restricted to
/// `running` (an operator cancels a job that hasn't even started yet just as
/// often as one mid-flight). Binds: `finished_at, error, id, lease`.
pub(crate) fn cancel(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'discarded', finished_at = {}, error = {} \
         WHERE id = {} AND state IN ('available', 'scheduled', 'retryable', 'running')",
        ph(backend, 1),
        ph(backend, 2),
        ph(backend, 3),
    )
}

/// Operator manual retry: force a `retryable`/`discarded` job back to
/// `available` immediately — skips the backoff a `retryable` job would
/// otherwise wait out, and gives a `discarded` job (attempts exhausted) a
/// fresh attempt budget, on the Oban precedent that a human retry after fixing
/// the underlying cause shouldn't inherit the old failure count. Refuses a job
/// that's `available`/`scheduled`/`running`/`completed` (nothing to retry).
/// Binds: `scheduled_at, id`.
pub(crate) fn manual_retry(backend: Backend) -> String {
    format!(
        "UPDATE {TABLE} SET state = 'available', scheduled_at = {}, attempt = 0, \
         error = NULL, attempted_at = NULL \
         WHERE id = {} AND state IN ('retryable', 'discarded')",
        ph(backend, 1),
        ph(backend, 2),
    )
}

/// Prune terminal jobs (`completed`/`discarded`) finished before `cutoff` —
/// the retention policy the jobs table otherwise lacks entirely (unbounded
/// growth is a real robustness gap: nothing else in this crate ever deletes a
/// row). Bind: `cutoff`.
pub(crate) fn prune(backend: Backend) -> String {
    format!(
        "DELETE FROM {TABLE} \
         WHERE state IN ('completed', 'discarded') AND finished_at <= {}",
        ph(backend, 1),
    )
}

/// The id of a pending job carrying a unique key, if any. Bind: `unique_key`.
pub(crate) fn pending_id_by_key(backend: Backend) -> String {
    format!(
        "SELECT id FROM {TABLE} \
         WHERE unique_key = {} AND state IN ({PENDING_STATES}) \
         ORDER BY id LIMIT 1",
        ph(backend, 1),
    )
}

/// The args of every not-yet-run job of one type, oldest first — the test
/// harness's `assert_enqueued` reads these. Bind: `name`.
pub(crate) fn pending_args_by_name(backend: Backend) -> String {
    format!(
        "SELECT args FROM {TABLE} \
         WHERE name = {} AND state IN ('available', 'scheduled', 'retryable') \
         ORDER BY id",
        ph(backend, 1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_claim_is_a_single_atomic_update_returning() {
        let sql = claim(Backend::Sqlite, 2);
        assert_eq!(
            sql,
            "UPDATE onrush_jobs \
             SET state = 'running', attempt = attempt + 1, lease = lease + 1, attempted_at = ?1 \
             WHERE id = (\
             SELECT id FROM onrush_jobs \
             WHERE state = 'available' AND queue = ?2 AND name IN (?3, ?4) \
             ORDER BY scheduled_at, id \
             LIMIT 1) \
             AND state = 'available' \
             RETURNING id, name, queue, args, attempt, max_attempts, lease, inserted_at"
        );
        assert!(!sql.contains("FOR UPDATE"), "no row locks on sqlite");
    }

    #[test]
    fn postgres_claim_locks_with_skip_locked() {
        let sql = claim(Backend::Postgres, 1);
        assert_eq!(
            sql,
            "UPDATE onrush_jobs \
             SET state = 'running', attempt = attempt + 1, lease = lease + 1, attempted_at = $1 \
             WHERE id = (\
             SELECT id FROM onrush_jobs \
             WHERE state = 'available' AND queue = $2 AND name IN ($3) \
             ORDER BY scheduled_at, id \
             LIMIT 1 FOR UPDATE SKIP LOCKED) \
             AND state = 'available' \
             RETURNING id, name, queue, args, attempt, max_attempts, lease, inserted_at"
        );
    }

    #[test]
    fn placeholders_match_each_dialect() {
        // SQLite numbers question marks; Postgres uses dollar numbers.
        for sql in [
            insert(Backend::Sqlite),
            promote(Backend::Sqlite),
            complete(Backend::Sqlite),
            retry(Backend::Sqlite),
            discard(Backend::Sqlite),
            reap_discard(Backend::Sqlite),
            reap_release(Backend::Sqlite),
            pending_id_by_key(Backend::Sqlite),
            pending_args_by_name(Backend::Sqlite),
            insert_periodic(Backend::Sqlite),
            recent_discarded(Backend::Sqlite),
            recent_active(Backend::Sqlite),
            cancel(Backend::Sqlite),
            manual_retry(Backend::Sqlite),
            prune(Backend::Sqlite),
        ] {
            assert!(sql.contains("?1"), "sqlite placeholders in: {sql}");
            assert!(!sql.contains('$'), "no dollars on sqlite: {sql}");
        }
        for sql in [
            insert(Backend::Postgres),
            promote(Backend::Postgres),
            complete(Backend::Postgres),
            retry(Backend::Postgres),
            discard(Backend::Postgres),
            reap_discard(Backend::Postgres),
            reap_release(Backend::Postgres),
            pending_id_by_key(Backend::Postgres),
            pending_args_by_name(Backend::Postgres),
            insert_periodic(Backend::Postgres),
            recent_discarded(Backend::Postgres),
            recent_active(Backend::Postgres),
            cancel(Backend::Postgres),
            manual_retry(Backend::Postgres),
            prune(Backend::Postgres),
        ] {
            assert!(sql.contains("$1"), "postgres placeholders in: {sql}");
            assert!(!sql.contains('?'), "no question marks on postgres: {sql}");
        }
    }

    #[test]
    fn insert_returns_the_new_id_on_both_backends() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let sql = insert(backend);
            assert!(sql.ends_with("RETURNING id"), "{sql}");
            // attempt starts at the literal 0; eight bound columns.
            assert!(sql.contains("VALUES ("));
            assert!(sql.contains(", 0, "), "attempt literal in: {sql}");
        }
    }

    #[test]
    fn reaper_splits_discard_and_release_on_the_attempt_budget() {
        let discard = reap_discard(Backend::Sqlite);
        let release = reap_release(Backend::Sqlite);
        assert!(discard.contains("attempt >= max_attempts"));
        assert!(release.contains("attempt < max_attempts"));
        for sql in [&discard, &release] {
            assert!(sql.contains("state = 'running'"));
            assert!(sql.contains("attempted_at <="));
        }
    }

    #[test]
    fn promote_is_time_gated_but_drain_promote_is_not() {
        let timed = promote(Backend::Sqlite);
        assert!(timed.contains("scheduled_at <= ?1"));
        let all = promote_all();
        assert!(!all.contains("scheduled_at"));
        assert!(all.contains("('scheduled', 'retryable')"));
    }

    #[test]
    #[should_panic(expected = "nothing to claim")]
    fn claim_requires_at_least_one_name() {
        let _ = claim(Backend::Sqlite, 0);
    }

    #[test]
    fn periodic_insert_is_conditional_on_the_key_in_any_state() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let sql = insert_periodic(backend);
            assert!(sql.contains("WHERE NOT EXISTS"), "{sql}");
            assert!(
                !sql.contains("state IN"),
                "the periodic guard must cover ANY state (completed rows are \
                 the fired-ticks ledger), not just pending: {sql}"
            );
            assert!(sql.ends_with("RETURNING id"), "{sql}");
        }
        // The unique-key placeholder appears three times: the inserted value, the
        // probe of the same key, and the probe of a later key of the same job.
        assert_eq!(insert_periodic(Backend::Sqlite).matches("?5").count(), 3);
        assert_eq!(insert_periodic(Backend::Postgres).matches("$5").count(), 3);
        for backend in [Backend::Sqlite, Backend::Postgres] {
            assert!(
                insert_periodic(backend).contains("unique_key > "),
                "ticks of one job only move forward"
            );
        }
    }

    #[test]
    fn recent_discarded_sorts_newest_first_with_nulls_last_on_both_backends() {
        for backend in [Backend::Sqlite, Backend::Postgres] {
            let sql = recent_discarded(backend);
            assert!(sql.contains("state = 'discarded'"), "{sql}");
            assert!(
                sql.contains("ORDER BY COALESCE(finished_at, '') DESC, id DESC"),
                "{sql}"
            );
            assert!(sql.contains("LIMIT"), "{sql}");
        }
    }
}
