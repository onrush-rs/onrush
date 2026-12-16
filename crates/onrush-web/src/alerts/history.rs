//! Local, single-writer SQLite history. No HTTP or database work on the request path.
use super::*;
use rusqlite::{Connection, OpenFlags, params};
use std::path::PathBuf;

type Batch = (Snapshot, Vec<Alert>);

/// A point in a configured metric's history. Unix seconds, oldest first.
/// A missing reading is a gap and a missing limit means the rule was learning.
#[derive(Debug, Serialize)]
pub struct Sample {
    pub at: u64,
    pub value: Option<f64>,
    pub threshold: Option<f64>,
    pub active_since: Option<u64>,
    pub event_id: Option<String>,
}

/// Health of this instance's history writer. Failures count since boot.
#[derive(Clone, Debug, Default, Serialize)]
pub struct HistoryStatus {
    pub last_saved_at: Option<u64>,
    pub write_failures: u64,
}

pub(super) struct Options {
    path: PathBuf,
    retention: Duration,
}

#[derive(Clone)]
pub(super) struct Store {
    db: Arc<Mutex<Connection>>,
    retention: u64,
}

impl Alerts {
    /// Keep observations across restarts in a dedicated local SQLite file.
    /// Use one file per instance, outside the public directory. The parent
    /// directory must exist. Opening or restoring a broken store stops startup.
    pub fn persist(mut self, path: impl Into<PathBuf>, retention: Duration) -> Self {
        self.persistence = Some(Options {
            path: path.into(),
            retention,
        });
        self
    }

    pub(super) async fn open_history(&mut self, at: u64) -> Result<()> {
        let Some(options) = self.persistence.take() else {
            return Ok(());
        };
        if options.path.as_os_str().is_empty()
            || options.path == std::path::Path::new(":memory:")
            || options.retention < self.interval
            || options.retention.subsec_nanos() != 0
        {
            return Err(Error::internal(
                "alert history needs a file and retention in whole seconds covering at least one interval",
            ));
        }
        let mut snapshot = self.status.snapshot();
        let settings = (self.interval, self.samples, self.min_requests);
        let (store, restored) = tokio::task::spawn_blocking(move || {
            let store = Store::open(options, &mut snapshot, at, settings)?;
            Ok::<_, Error>((store, snapshot))
        })
        .await
        .map_err(Error::internal)??;
        let mut live = self
            .status
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Other services can already be recording gauges while SQLite opens.
        for (r, saved) in live.readings.iter_mut().zip(restored.readings) {
            let pending = r.pending;
            *r = saved;
            r.pending = pending;
        }
        live.recent = restored.recent;
        live.persistence = restored.persistence;
        self.status
            .store
            .set(store)
            .map_err(|_| Error::internal("alert history already started"))
    }
}

impl AlertStatus {
    /// Read up to 1,000 most recent points at or after `since` (Unix seconds).
    /// Restrict access to operators, as for the full alert snapshot.
    pub async fn history(&self, metric: &str, since: u64, limit: usize) -> Result<Vec<Sample>> {
        if !(1..=1000).contains(&limit) || since > i64::MAX as u64 {
            return Err(Error::bad_request(
                "expected Unix seconds and a history limit of 1 to 1000",
            ));
        }
        let name = self
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .readings
            .iter()
            .map(|r| r.metric.name())
            .find(|n| *n == metric)
            .ok_or_else(|| Error::bad_request("unknown alert metric"))?;
        let store = self
            .store
            .get()
            .ok_or_else(|| Error::bad_request("alert history is not enabled"))?
            .clone();
        tokio::task::spawn_blocking(move || {
            let db = store.db.lock().unwrap_or_else(|e| e.into_inner());
            samples(
                &db,
                name,
                since.max(now().saturating_sub(store.retention)),
                limit,
            )
        })
        .await
        .map_err(Error::internal)?
        .map_err(Error::internal)
    }

    // Slow disks must never hold up notifications. Keep at most eight
    // pending ticks and make dropped or failed writes visible to operators.
    pub(super) fn writer(
        &self,
    ) -> (
        Option<mpsc::Sender<Batch>>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        if self.store.get().is_none() {
            return (None, None);
        }
        let status = self.clone();
        let (tx, mut rx) = mpsc::channel::<Batch>(8);
        let worker = tokio::spawn(async move {
            while let Some((snapshot, events)) = rx.recv().await {
                status.save_history(snapshot, events).await;
            }
        });
        (Some(tx), Some(worker))
    }

    pub(super) fn write_failed(&self) {
        let mut live = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        live.persistence
            .as_mut()
            .expect("history initialized")
            .write_failures += 1;
    }

    async fn save_history(&self, snapshot: Snapshot, events: Vec<Alert>) {
        let store = self.store.get().expect("history initialized").clone();
        let at = snapshot.sampled_at.expect("history follows a sample");
        let saved = tokio::task::spawn_blocking(move || store.save(at, snapshot, events)).await;
        match saved {
            Ok(Ok(())) => {
                let mut live = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                live.persistence
                    .as_mut()
                    .expect("history initialized")
                    .last_saved_at = Some(at);
            }
            error => {
                self.write_failed();
                tracing::error!(?error, "could not save alert history");
            }
        }
    }
}

fn samples(
    db: &Connection,
    metric: &str,
    since: u64,
    limit: usize,
) -> rusqlite::Result<Vec<Sample>> {
    let mut statement = db.prepare(
        "SELECT at, value, threshold, active_since, event_id FROM samples
         WHERE metric = ?1 AND at >= ?2 ORDER BY at DESC LIMIT ?3",
    )?;
    let mut points = statement
        .query_map(params![metric, since, limit], |row| {
            Ok(Sample {
                at: row.get(0)?,
                value: row.get(1)?,
                threshold: row.get(2)?,
                active_since: row.get(3)?,
                event_id: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    points.reverse();
    Ok(points)
}

impl Store {
    fn open(
        options: Options,
        snapshot: &mut Snapshot,
        at: u64,
        settings: (Duration, u16, u64),
    ) -> Result<Self> {
        let mut db = Connection::open_with_flags(
            &options.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(|e| Error::internal(format!("cannot open alert history: {e}")))?;
        db.busy_timeout(Duration::from_millis(250))
            .map_err(Error::internal)?;
        // An exclusive SQLite lock lives as long as this connection. A second
        // process must not train the same baseline with different samples.
        db.execute_batch("PRAGMA locking_mode=EXCLUSIVE;")
            .map_err(Error::internal)?;
        let retention = options.retention.as_secs();
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
            .map_err(Error::internal)?;
        let empty: bool = tx
            .query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get(0)
            })
            .map_err(Error::internal)?;
        if empty {
            tx.execute_batch(
                "CREATE TABLE onrush_history(service TEXT NOT NULL, version INTEGER NOT NULL);
                 CREATE TABLE rules(metric TEXT PRIMARY KEY, signature TEXT NOT NULL, since INTEGER NOT NULL);
                 CREATE TABLE samples(metric TEXT NOT NULL, at INTEGER NOT NULL, value REAL,
                    threshold REAL, active_since INTEGER, learned INTEGER NOT NULL,
                    event_id TEXT, started_at INTEGER, PRIMARY KEY(metric, at)) WITHOUT ROWID;
                 CREATE INDEX by_time ON samples(at);
                 CREATE INDEX learned_points ON samples(metric,at) WHERE learned=1;
                 CREATE INDEX transitions ON samples(metric,at) WHERE event_id IS NOT NULL;"
            ).map_err(Error::internal)?;
            tx.execute(
                "INSERT INTO onrush_history VALUES (?1,1)",
                [&snapshot.service],
            )
            .map_err(Error::internal)?;
        }
        let owner = tx.query_row(
            "SELECT service FROM onrush_history WHERE version=1",
            [],
            |r| r.get::<_, String>(0),
        );
        if owner.as_ref().ok() != Some(&snapshot.service) {
            return Err(Error::internal(
                "expected a dedicated alert history file for this service",
            ));
        }
        tx.execute(
            "DELETE FROM samples WHERE at < ?1",
            [at.saturating_sub(retention)],
        )
        .map_err(Error::internal)?;
        let last_saved_at: Option<u64> = tx
            .query_row("SELECT max(at) FROM samples", [], |r| r.get(0))
            .map_err(Error::internal)?;
        if last_saved_at.is_some_and(|last| last > at) {
            return Err(Error::internal(
                "alert history contains samples from the future",
            ));
        }
        snapshot.persistence = Some(HistoryStatus {
            last_saved_at,
            write_failures: 0,
        });
        // Only a rule present at both boots with the same settings can resume.
        let previous = tx
            .prepare("SELECT metric,signature,since FROM rules")
            .map_err(Error::internal)?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u64>(2)?,
                ))
            })
            .map_err(Error::internal)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::internal)?;
        tx.execute("DELETE FROM rules", [])
            .map_err(Error::internal)?;
        for r in &mut snapshot.readings {
            let name = r.metric.name();
            let signature = serde_json::to_string(&(
                settings,
                r.boundary,
                r.threshold,
                r.baseline.as_ref().map(|b| (b.window, b.minimum_delta)),
            ))
            .map_err(Error::internal)?;
            let since = previous
                .iter()
                .find(|(metric, key, _)| metric == name && *key == signature)
                .map_or_else(
                    || last_saved_at.map_or(at, |last| last + 1),
                    |(_, _, since)| *since,
                );
            tx.execute(
                "INSERT INTO rules VALUES (?1,?2,?3)",
                params![name, signature, since],
            )
            .map_err(Error::internal)?;
            restore(
                &tx,
                r,
                since,
                &snapshot.service,
                settings.1,
                &mut snapshot.recent,
            )
            .map_err(Error::internal)?;
        }
        snapshot
            .recent
            .make_contiguous()
            .sort_by_key(|e| std::cmp::Reverse(e.at));
        snapshot.recent.truncate(32);
        tx.commit().map_err(Error::internal)?;
        Ok(Self {
            db: Arc::new(Mutex::new(db)),
            retention,
        })
    }

    fn save(&self, at: u64, snapshot: Snapshot, events: Vec<Alert>) -> rusqlite::Result<()> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM samples WHERE at < ?1",
            [at.saturating_sub(self.retention)],
        )?;
        {
            let mut insert = tx.prepare_cached("INSERT INTO samples(metric,at,value,threshold,active_since,learned,event_id,started_at)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8)")?;
            for r in snapshot.readings {
                let event = events.iter().find(|e| e.metric == r.metric);
                insert.execute(params![
                    r.metric.name(),
                    at,
                    r.value,
                    r.threshold.is_finite().then_some(r.threshold),
                    r.active_since,
                    r.learned,
                    event.map(|e| e.id.to_string()),
                    event.map(|e| e.started_at)
                ])?;
            }
        }
        tx.commit()
    }
}

// Rebuild the median from accepted observations only. A gap across a restart
// breaks any pending streak. An open incident keeps its original start time.
fn restore(
    db: &Connection,
    r: &mut Reading,
    since: u64,
    service: &str,
    count: u16,
    recent: &mut VecDeque<Alert>,
) -> rusqlite::Result<()> {
    let name = r.metric.name();
    let points = samples(db, name, since, 31)?;
    let Some(last) = points.last() else {
        return Ok(());
    };
    r.active_since = last.active_since;
    r.history.extend(points.iter().map(|p| p.value));
    r.history.push_back(None);
    if let Some(b) = &mut r.baseline {
        let mut stmt = db.prepare("SELECT value FROM samples WHERE metric=?1 AND at>=?2 AND learned=1 ORDER BY at DESC LIMIT ?3")?;
        let accepted = stmt
            .query_map(params![name, since, b.window], |row| row.get::<_, f64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for value in accepted.into_iter().rev() {
            b.learn(value);
        }
        if b.remaining == 0 {
            r.threshold = b.limit(r.boundary);
        }
        if r.active_since.is_some() {
            r.threshold = last.threshold.ok_or(rusqlite::Error::InvalidQuery)?;
        }
    }
    let mut stmt = db.prepare(
        "SELECT at,value,threshold,active_since,event_id,started_at FROM samples
        WHERE metric=?1 AND at>=?2 AND event_id IS NOT NULL ORDER BY at DESC LIMIT 32",
    )?;
    let events = stmt.query_map(params![name, since], |row| {
        let value = row.get(1)?;
        let threshold = row.get(2)?;
        let firing = row.get::<_, Option<u64>>(3)?.is_some();
        Ok(Alert {
            id: row
                .get::<_, String>(4)?
                .parse()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            service: service.to_owned(),
            at: row.get(0)?,
            started_at: row.get(5)?,
            metric: r.metric,
            boundary: r.boundary,
            samples: count,
            value,
            threshold,
            firing,
            message: r.message(service, firing, value, threshold),
        })
    })?;
    for event in events {
        recent.push_back(event?);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
