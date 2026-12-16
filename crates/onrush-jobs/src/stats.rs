//! [`stats`] — counts by state, the one-call health view of the jobs table —
//! plus the per-queue breakdown ([`stats_by_queue`]) and the recent-failures
//! read ([`recent_discarded`]) that `onrush-introspect`'s `jobs_stats` tool is
//! built on.

use std::collections::BTreeMap;

use serde::Serialize;

use onrush_core::{Error, Result};
use onrush_orm::Repo;
use onrush_orm::toasty::stmt::Type;

use crate::db::{self, Bind};
use crate::job::JobState;
use crate::schema::backend;
use crate::sql;

/// Counts of jobs by state. The zero-value (`Stats::default()`) is an empty
/// table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Stats {
    /// Ready to be claimed.
    pub available: u64,
    /// Waiting for their `scheduled_at`.
    pub scheduled: u64,
    /// Currently executing (or awaiting the reaper).
    pub running: u64,
    /// Finished successfully.
    pub completed: u64,
    /// Failed, waiting out a retry backoff.
    pub retryable: u64,
    /// Failed permanently, error recorded.
    pub discarded: u64,
}

impl Stats {
    /// Every row in the table.
    pub fn total(&self) -> u64 {
        self.available
            + self.scheduled
            + self.running
            + self.completed
            + self.retryable
            + self.discarded
    }

    /// Jobs that still have work coming: available + scheduled + retryable.
    pub fn pending(&self) -> u64 {
        self.available + self.scheduled + self.retryable
    }

    /// Record one `(state, count)` pair from a GROUP BY row; unknown states
    /// (from a newer schema) are surfaced in logs rather than silently dropped.
    fn record(&mut self, state: &str, count: u64) {
        match JobState::parse(state) {
            Some(JobState::Available) => self.available = count,
            Some(JobState::Scheduled) => self.scheduled = count,
            Some(JobState::Running) => self.running = count,
            Some(JobState::Completed) => self.completed = count,
            Some(JobState::Retryable) => self.retryable = count,
            Some(JobState::Discarded) => self.discarded = count,
            None => tracing::warn!(state = %state, count, "unknown job state in stats"),
        }
    }
}

/// Count jobs by state.
///
/// ```no_run
/// # async fn demo(repo: &onrush_orm::Repo) -> onrush_core::Result<()> {
/// let stats = onrush_jobs::stats(repo).await?;
/// tracing::info!(pending = stats.pending(), discarded = stats.discarded, "queue health");
/// # Ok(())
/// # }
/// ```
pub async fn stats(repo: &Repo) -> Result<Stats> {
    let rows = db::query(repo, &sql::stats(), &[], vec![Type::String, Type::I64]).await?;
    let mut stats = Stats::default();
    for row in rows {
        let mut fields = db::record_fields(row).into_iter();
        let Some(state) = fields.next() else { continue };
        let Some(count) = fields.next() else { continue };
        let state = db::field_string(state, "state")?;
        let count = db::field_i64(count, "count")?.max(0) as u64;
        stats.record(&state, count);
    }
    Ok(stats)
}

/// Counts by state for one queue, as returned by [`stats_by_queue`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueStats {
    /// The queue name.
    pub queue: String,
    /// The counts, same shape as the global [`Stats`].
    #[serde(flatten)]
    pub stats: Stats,
}

/// Count jobs by state, broken down per queue (queues sorted by name; only
/// queues that have at least one row appear).
pub async fn stats_by_queue(repo: &Repo) -> Result<Vec<QueueStats>> {
    let rows = db::query(
        repo,
        &sql::stats_by_queue(),
        &[],
        vec![Type::String, Type::String, Type::I64],
    )
    .await?;
    let mut queues: BTreeMap<String, Stats> = BTreeMap::new();
    for row in rows {
        let mut fields = db::record_fields(row).into_iter();
        let (Some(queue), Some(state), Some(count)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let queue = db::field_string(queue, "queue")?;
        let state = db::field_string(state, "state")?;
        let count = db::field_i64(count, "count")?.max(0) as u64;
        queues.entry(queue).or_default().record(&state, count);
    }
    Ok(queues
        .into_iter()
        .map(|(queue, stats)| QueueStats { queue, stats })
        .collect())
}

/// One discarded job row, as returned by [`recent_discarded`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscardedJob {
    /// The row id.
    pub id: i64,
    /// The job's [`NAME`](crate::Job::NAME).
    pub name: String,
    /// The queue it ran on.
    pub queue: String,
    /// How many attempts were spent before discarding.
    pub attempt: u32,
    /// The last recorded error (always set by the discard paths; `None` only
    /// for rows forced into `discarded` by hand).
    pub error: Option<String>,
    /// When it was discarded (RFC 3339 UTC).
    pub finished_at: Option<String>,
}

/// The most recently discarded jobs with their recorded errors, newest first,
/// at most `limit` (clamped to 1000) — the "what has been failing?" read that
/// pairs with [`stats`]'s discarded count.
pub async fn recent_discarded(repo: &Repo, limit: usize) -> Result<Vec<DiscardedJob>> {
    let be = backend(repo)?;
    let rows = db::query(
        repo,
        &sql::recent_discarded(be),
        &[Bind::I64(limit.min(1000) as i64)],
        vec![
            Type::I64,    // id
            Type::String, // name
            Type::String, // queue
            Type::I64,    // attempt
            Type::String, // error (nullable)
            Type::String, // finished_at (nullable)
        ],
    )
    .await?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let mut fields = row_fields(row, 6)?;
        let mut next = || fields.next().expect("length checked above");
        jobs.push(DiscardedJob {
            id: db::field_i64(next(), "id")?,
            name: db::field_string(next(), "name")?,
            queue: db::field_string(next(), "queue")?,
            attempt: db::field_i64(next(), "attempt")?.max(0) as u32,
            error: db::field_string_opt(next(), "error")?,
            finished_at: db::field_string_opt(next(), "finished_at")?,
        });
    }
    Ok(jobs)
}

/// Split a row and check its width up front, so the per-column reads can't
/// run past the end.
fn row_fields(
    row: onrush_orm::toasty::stmt::Value,
    expected: usize,
) -> Result<std::vec::IntoIter<onrush_orm::toasty::stmt::Value>> {
    let fields = db::record_fields(row);
    if fields.len() != expected {
        return Err(Error::internal(format!(
            "jobs row had {} columns, expected {expected}",
            fields.len()
        )));
    }
    Ok(fields.into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_add_up() {
        let stats = Stats {
            available: 1,
            scheduled: 2,
            running: 3,
            completed: 4,
            retryable: 5,
            discarded: 6,
        };
        assert_eq!(stats.total(), 21);
        assert_eq!(stats.pending(), 8); // available + scheduled + retryable
        assert_eq!(Stats::default().total(), 0);
    }

    #[test]
    fn queue_stats_serialize_flat_for_the_introspection_tool() {
        let qs = QueueStats {
            queue: "mailers".into(),
            stats: Stats {
                available: 2,
                ..Stats::default()
            },
        };
        let json = serde_json::to_value(&qs).unwrap();
        assert_eq!(json["queue"], "mailers");
        assert_eq!(json["available"], 2, "stats fields are flattened: {json}");
    }
}
