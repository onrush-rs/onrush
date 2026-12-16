//! Opt-in process and request alerts. Install with [`Onrush::alerts`] before
//! cloning the app state. The sampler and notification worker stop with the app.
use crate::{AppState, Onrush};
use onrush_core::{Error, Result, service::service_fn};
use serde::Serialize;
use std::{
    collections::VecDeque,
    fmt::Write,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

#[cfg(feature = "alert-history")]
mod history;
#[cfg(feature = "alert-history")]
pub use history::{HistoryStatus, Sample};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// CPU is per core (two busy cores can reach 200%). Memory is resident memory.
/// HTTP observations cover completed requests in the current interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    CpuPercent,
    ResidentMib,
    GrowthMibPerMinute,
    ErrorPercent,
    MeanLatencyMs,
    /// An app-defined gauge. Choose a fixed, non-sensitive name at startup.
    #[serde(untagged)]
    Gauge(&'static str),
}

/// Which side of the threshold is a problem. Equality is healthy.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Boundary {
    Above,
    Below,
}

impl Metric {
    /// Stable name used by MCP, Prometheus and historical queries.
    pub fn name(self) -> &'static str {
        match self {
            Self::CpuPercent => "cpu_percent",
            Self::ResidentMib => "resident_mib",
            Self::GrowthMibPerMinute => "growth_mib_per_minute",
            Self::ErrorPercent => "error_percent",
            Self::MeanLatencyMs => "mean_latency_ms",
            Self::Gauge(name) => name,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CpuPercent => "CPU (%)",
            Self::ResidentMib => "Resident memory (MiB)",
            Self::GrowthMibPerMinute => "Memory growth (MiB/min)",
            Self::ErrorPercent => "HTTP 5xx (%)",
            Self::MeanLatencyMs => "Mean latency (ms)",
            Self::Gauge(name) => name,
        }
    }

    fn process(self) -> bool {
        matches!(
            self,
            Self::CpuPercent | Self::ResidentMib | Self::GrowthMibPerMinute
        )
    }
}

/// A rolling reference for one metric. A single extreme reading has little
/// effect on the median or the median absolute deviation (MAD).
#[derive(Clone, Debug, Serialize)]
pub struct Baseline {
    pub window: usize,
    pub minimum_delta: f64,
    pub remaining: usize,
    pub median: Option<f64>,
    #[serde(skip)]
    values: VecDeque<f64>,
}

impl Baseline {
    fn learn(&mut self, value: f64) {
        if self.values.len() == self.window {
            self.values.pop_front();
        }
        self.values.push_back(value);
        self.remaining = self.window - self.values.len();
    }

    fn limit(&mut self, boundary: Boundary) -> f64 {
        fn median(values: &mut [f64]) -> f64 {
            values.sort_unstable_by(f64::total_cmp);
            let mid = values.len() / 2;
            values[mid].midpoint(values[(values.len() - 1) / 2])
        }
        let mut values: Vec<_> = self.values.iter().copied().collect();
        let center = median(&mut values);
        self.median = Some(center);
        for v in &mut values {
            *v = (*v - center).abs();
        }
        // Three robust standard deviations, with a floor in the metric's units.
        let margin = (3.0 * 1.4826 * median(&mut values)).max(self.minimum_delta);
        match boundary {
            Boundary::Above => (center + margin).min(f64::MAX),
            Boundary::Below => (center - margin).max(f64::MIN),
        }
    }
}

/// A rule and its last observation. Missing samples break a streak but never
/// clear an active alert. A recovery needs as many samples as the initial alert.
#[derive(Clone, Debug, Serialize)]
pub struct Reading {
    pub metric: Metric,
    pub boundary: Boundary,
    /// The limit used for the last sample. Absent on the wire during warmup.
    #[serde(skip_serializing_if = "is_warming")]
    pub threshold: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
    /// Last 32 intervals, oldest first. Missing samples keep their place.
    pub history: VecDeque<Option<f64>>,
    pub value: Option<f64>,
    pub active_since: Option<u64>,
    #[serde(skip)]
    streak: u16,
    #[serde(skip)]
    pending: Option<f64>,
    // Persist only the samples actually used to learn a baseline.
    #[serde(skip)]
    learned: bool,
}

fn is_warming(limit: &f64) -> bool {
    limit.is_nan()
}

impl Reading {
    fn message(&self, service: &str, firing: bool, value: f64, limit: f64) -> String {
        let label = self.metric.label();
        if firing {
            let side = match self.boundary {
                Boundary::Above => "above",
                Boundary::Below => "below",
            };
            format!("{service} — {label} is {value:.2}, {side} the limit of {limit}.")
        } else {
            format!("{service} — {label} is back within limits at {value:.2}.")
        }
    }
}

/// A transition. Times are Unix seconds. Retries reuse the same event ID.
#[derive(Clone, Debug, Serialize)]
pub struct Alert {
    pub id: uuid::Uuid,
    pub service: String,
    pub metric: Metric,
    pub boundary: Boundary,
    pub value: f64,
    pub threshold: f64,
    pub firing: bool,
    pub started_at: u64,
    pub at: u64,
    pub samples: u16,
    /// Plain text for a notification. Use the other fields for automation.
    pub message: String,
}

/// Current readings and up to 32 transitions, newest first. No request bodies,
/// URLs, query parameters, account identifiers or notification credentials.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    pub service: String,
    pub sampled_at: Option<u64>,
    pub requests: u64,
    pub readings: Vec<Reading>,
    pub recent: VecDeque<Alert>,
    pub failed_deliveries: u64,
    #[cfg(feature = "alert-history")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistence: Option<HistoryStatus>,
}

#[derive(Default)]
struct Traffic {
    requests: u64,
    errors: u64,
    elapsed: Duration,
}

/// Obtain with `state.get::<AlertStatus>()` in a trusted operator handler.
#[derive(Clone, Default)]
pub struct AlertStatus {
    snapshot: Arc<Mutex<Snapshot>>,
    traffic: Arc<Mutex<Traffic>>,
    #[cfg(feature = "alert-history")]
    store: Arc<std::sync::OnceLock<history::Store>>,
}

impl AlertStatus {
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Submit a gauge from app code. Only the last value per interval counts.
    /// No sample means unknown. A stale value never fires or clears an alert.
    pub fn record(&self, name: &str, value: f64) -> Result<()> {
        if !value.is_finite() {
            return Err(Error::internal("expected a finite gauge value"));
        }
        let mut s = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let Some(r) = s
            .readings
            .iter_mut()
            .find(|r| matches!(r.metric, Metric::Gauge(n) if n == name))
        else {
            return Err(Error::internal("unregistered alert gauge"));
        };
        r.pending = Some(value);
        Ok(())
    }

    pub(crate) fn request(&self, error: bool, elapsed: Duration) {
        let mut t = self.traffic.lock().unwrap_or_else(|e| e.into_inner());
        t.requests += 1;
        t.errors += u64::from(error);
        t.elapsed += elapsed;
    }

    fn failed(&self, event: &Alert) {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failed_deliveries += 1;
        tracing::error!(event_id=%event.id, metric=?event.metric, "alert notification failed");
    }
}

/// By default sample every 10 seconds, wait for three consecutive observations
/// and require ten requests per interval for HTTP rules. No rules run until added.
pub struct Alerts {
    status: AlertStatus,
    interval: Duration,
    samples: u16,
    min_requests: u64,
    notify: Option<crate::Notifier<Alert>>,
    #[cfg(feature = "alert-history")]
    persistence: Option<history::Options>,
}

impl Alerts {
    pub fn new(service: &str) -> Self {
        let status = AlertStatus::default();
        status.snapshot.lock().unwrap().service = service.to_owned();
        Self {
            status,
            interval: Duration::from_secs(10),
            samples: 3,
            min_requests: 10,
            notify: None,
            #[cfg(feature = "alert-history")]
            persistence: None,
        }
    }

    /// Fire when the observed value is strictly greater than this limit.
    pub fn above(self, metric: Metric, threshold: f64) -> Self {
        self.rule(metric, Boundary::Above, threshold, None)
    }

    /// Fire when a value falls strictly below the threshold.
    pub fn below(self, metric: Metric, threshold: f64) -> Self {
        self.rule(metric, Boundary::Below, threshold, None)
    }

    /// Compare against the preceding 5–120 accepted observations. The limit
    /// moves by at least the positive minimum delta from the rolling median.
    /// Outliers and missing samples never teach the baseline a new normal.
    pub fn anomaly(
        self,
        metric: Metric,
        boundary: Boundary,
        window: usize,
        minimum_delta: f64,
    ) -> Self {
        self.rule(
            metric,
            boundary,
            f64::NAN,
            Some(Baseline {
                window,
                minimum_delta,
                remaining: window,
                median: None,
                values: VecDeque::new(),
            }),
        )
    }

    fn rule(
        self,
        metric: Metric,
        boundary: Boundary,
        threshold: f64,
        baseline: Option<Baseline>,
    ) -> Self {
        self.status.snapshot.lock().unwrap().readings.push(Reading {
            metric,
            boundary,
            threshold,
            baseline,
            history: VecDeque::new(),
            value: None,
            active_since: None,
            streak: 0,
            pending: None,
            learned: false,
        });
        self
    }

    /// Time between samples, at least one second.
    pub fn interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// How many consecutive samples confirm a change of state.
    pub fn consecutive(mut self, samples: u16) -> Self {
        self.samples = samples;
        self
    }

    /// Suppress HTTP decisions in intervals with too little traffic.
    pub fn min_requests(mut self, count: u64) -> Self {
        self.min_requests = count;
        self
    }

    /// Set the destination. The worker retries a failure twice. Deduplicate by
    /// event ID. The callback runs off the request path and may enqueue a job.
    pub fn notify<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(Alert) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.notify = Some(crate::Notifier::new(f));
        self
    }

    /// Send JSON to a fixed HTTPS endpoint. Plain HTTP is allowed on loopback
    /// for tests. This replaces any previous notification callback.
    #[cfg(feature = "alert-webhook")]
    pub fn webhook(self, endpoint: &str, bearer: Option<onrush_core::Secret>) -> Result<Self> {
        let mut rules = self;
        rules.notify = Some(crate::Notifier::webhook(endpoint, bearer)?);
        Ok(rules)
    }

    fn validate(&self) -> Result<()> {
        let s = self.status.snapshot();
        if s.service.trim().is_empty()
            || s.service.len() > 128
            || s.service.chars().any(char::is_control)
            || s.readings.is_empty()
            || self.samples == 0
            || self.min_requests == 0
            || !(Duration::from_secs(1)..=Duration::from_secs(86400)).contains(&self.interval)
        {
            return Err(Error::internal(
                "alerts need a service name, rules, positive sample and request counts, and a 1s to 24h interval",
            ));
        }
        if s.readings.len() > 64 {
            return Err(Error::internal("at most 64 alert rules"));
        }
        for (i, r) in s.readings.iter().enumerate() {
            if let Metric::Gauge(name) = r.metric
                && (name.is_empty()
                    || name.len() > 64
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                    || matches!(
                        name,
                        "cpu_percent"
                            | "resident_mib"
                            | "growth_mib_per_minute"
                            | "error_percent"
                            | "mean_latency_ms"
                    ))
            {
                return Err(Error::internal("invalid or reserved gauge name"));
            }
            if s.readings[..i].iter().any(|a| a.metric == r.metric) {
                return Err(Error::internal("duplicate alert metric"));
            }
            if let Some(b) = &r.baseline {
                if !(5..=120).contains(&b.window)
                    || !b.minimum_delta.is_finite()
                    || b.minimum_delta <= 0.0
                {
                    return Err(Error::internal(
                        "anomaly rules need a window of 5 to 120 and a positive minimum delta",
                    ));
                }
                continue;
            }
            if !r.threshold.is_finite()
                || (!matches!(r.metric, Metric::Gauge(_) | Metric::GrowthMibPerMinute)
                    && r.threshold < 0.0)
                || (r.metric == Metric::ErrorPercent
                    && (r.threshold > 100.0
                        || (matches!(r.boundary, Boundary::Above) && r.threshold == 100.0)))
            {
                return Err(Error::internal("invalid alert threshold"));
            }
        }
        if s.readings.iter().any(|r| r.metric.process()) && Process::read().is_none() {
            return Err(Error::internal(
                "process alerts require a readable Linux /proc/self/stat",
            ));
        }
        Ok(())
    }

    fn sample(&self, at: u64, process: Option<Process>, previous: Option<Process>) -> Vec<Alert> {
        let traffic = std::mem::take(
            &mut *self
                .status
                .traffic
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let mut s = self
            .status
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        s.sampled_at = Some(at);
        s.requests = traffic.requests;
        let service = s.service.clone();
        let mut events = Vec::new();
        for r in &mut s.readings {
            r.learned = false;
            r.value = match r.metric {
                Metric::ResidentMib => process.map(|p| p.mib),
                Metric::CpuPercent => rate(previous, process, |p| p.cpu_seconds).map(|v| v * 100.0),
                Metric::GrowthMibPerMinute => rate(previous, process, |p| p.mib).map(|v| v * 60.0),
                Metric::Gauge(_) => r.pending.take(),
                _ if traffic.requests < self.min_requests => None,
                Metric::ErrorPercent => {
                    Some(100.0 * traffic.errors as f64 / traffic.requests as f64)
                }
                Metric::MeanLatencyMs => {
                    Some(1000.0 * traffic.elapsed.as_secs_f64() / traffic.requests as f64)
                }
            };
            if r.history.len() == 32 {
                r.history.pop_front();
            }
            r.history.push_back(r.value);
            let Some(value) = r.value else {
                r.streak = 0;
                continue;
            };
            // While an incident is active, keep its original limit even if
            // some of the training samples expired while the app was offline.
            if let Some(b) = &mut r.baseline
                && r.active_since.is_none()
            {
                if b.remaining > 0 {
                    r.threshold = f64::NAN;
                    b.learn(value);
                    r.learned = true;
                    if b.remaining == 0 {
                        r.threshold = b.limit(r.boundary);
                    }
                    continue;
                }
                r.threshold = b.limit(r.boundary);
            }
            let firing = match r.boundary {
                Boundary::Above => value > r.threshold,
                Boundary::Below => value < r.threshold,
            };
            if !firing
                && r.active_since.is_none()
                && let Some(b) = &mut r.baseline
            {
                b.learn(value);
                r.learned = true;
            }
            if firing == r.active_since.is_some() {
                r.streak = 0;
                continue;
            }
            r.streak += 1;
            if r.streak == self.samples {
                r.streak = 0;
                let started_at = r.active_since.unwrap_or(at);
                r.active_since = firing.then_some(at);
                events.push(Alert {
                    message: r.message(&service, firing, value, r.threshold),
                    id: uuid::Uuid::new_v4(),
                    service: service.clone(),
                    metric: r.metric,
                    boundary: r.boundary,
                    threshold: r.threshold,
                    value,
                    firing,
                    started_at,
                    at,
                    samples: self.samples,
                });
            }
        }
        for event in &events {
            s.recent.push_front(event.clone());
            s.recent.truncate(32);
        }
        events
    }
}

#[derive(Clone, Copy)]
struct Process {
    time: Instant,
    cpu_seconds: f64,
    mib: f64,
}

impl Process {
    #[cfg(target_os = "linux")]
    fn read() -> Option<Self> {
        // Field 2 is a parenthesized name which can itself contain spaces and ')'.
        let stat = std::fs::read("/proc/self/stat").ok()?;
        let end = stat.iter().rposition(|b| *b == b')')?;
        let mut fields = std::str::from_utf8(&stat[end + 1..])
            .ok()?
            .split_whitespace();
        let user: u64 = fields.nth(11)?.parse().ok()?; // utime, field 14
        let kernel: u64 = fields.next()?.parse().ok()?; // stime, field 15
        let pages: u64 = fields.nth(8)?.parse().ok()?; // rss, field 24
        Some(Self {
            time: Instant::now(),
            cpu_seconds: (user + kernel) as f64 / rustix::param::clock_ticks_per_second() as f64,
            mib: pages as f64 * rustix::param::page_size() as f64 / 1048576.0,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn read() -> Option<Self> {
        None
    }
}

fn rate(previous: Option<Process>, current: Option<Process>, f: fn(Process) -> f64) -> Option<f64> {
    let (a, b) = (previous?, current?);
    let secs = b.time.duration_since(a.time).as_secs_f64();
    (secs > 0.0).then(|| (f(b) - f(a)) / secs)
}

async fn deliver(
    notify: crate::Notifier<Alert>,
    status: AlertStatus,
    mut queue: mpsc::Receiver<Alert>,
) {
    while let Some(event) = queue.recv().await {
        if notify.send(event.clone()).await.is_err() {
            status.failed(&event);
        }
    }
}

impl Onrush {
    /// Start a monitor with the app. Register once, before cloning the state.
    pub fn alerts(self, mut rules: Alerts) -> Result<Self> {
        rules.validate()?;
        if self.state().get::<AlertStatus>().is_some() {
            return Err(Error::internal("alerts already configured"));
        }
        let status = rules.status.clone();
        let process_rules = status
            .snapshot()
            .readings
            .iter()
            .any(|r| r.metric.process());
        Ok(self
            .manage(status.clone())
            .service(service_fn("alerts", move || async move {
                #[cfg(feature = "alert-history")]
                rules.open_history(now()).await?;
                #[cfg(feature = "alert-history")]
                let (history, writer) = status.writer();
                let (tx, rx) = mpsc::channel(32);
                let worker = rules
                    .notify
                    .take()
                    .map(|notify| tokio::spawn(deliver(notify, status, rx)));
                let has_destination = worker.is_some();
                let sampler = tokio::spawn(async move {
                    let read = || if process_rules { Process::read() } else { None };
                    let mut previous = read();
                    loop {
                        tokio::time::sleep(rules.interval).await;
                        let current = read();
                        let at = now();
                        if process_rules && current.is_none() && previous.is_some() {
                            tracing::warn!("process readings unavailable");
                        }
                        let events = rules.sample(at, current, previous);
                        #[cfg(feature = "alert-history")]
                        if let Some(history) = &history
                            && history.try_send((rules.status.snapshot(),events.clone())).is_err()
                        {
                            rules.status.write_failed();
                            tracing::error!("alert history writer unavailable or full");
                        }
                        for event in events {
                            if event.firing {
                                tracing::warn!(event_id=%event.id, metric=?event.metric, value=event.value, threshold=event.threshold, "{}",event.message);
                            } else {
                                tracing::info!(event_id=%event.id, metric=?event.metric, value=event.value, threshold=event.threshold, "{}",event.message);
                            }
                            if has_destination && let Err(err) = tx.try_send(event) {
                                rules.status.failed(&err.into_inner());
                            }
                        }
                        previous = current;
                    }
                });
                Ok(move |deadline| async move {
                    sampler.abort();
                    let _ = sampler.await;
                    let drain = |worker: Option<tokio::task::JoinHandle<()>>| async move {
                        if let Some(mut worker) = worker
                            && tokio::time::timeout(deadline, &mut worker).await.is_err()
                        {
                            worker.abort();
                        }
                    };
                    #[cfg(feature = "alert-history")]
                    tokio::join!(drain(worker), drain(writer));
                    #[cfg(not(feature = "alert-history"))]
                    drain(worker).await;
                })
            })))
    }
}

impl AppState {
    /// Process-wide request metrics plus this app's configured alert readings.
    pub fn prometheus(&self) -> String {
        let mut text = crate::metrics::render_prometheus();
        if let Some(status) = self.get::<AlertStatus>() {
            let s = status.snapshot();
            let _ = writeln!(
                text,
                "onrush_alert_delivery_failures_total {}",
                s.failed_deliveries
            );
            #[cfg(feature = "alert-history")]
            if let Some(history) = s.persistence {
                let _ = writeln!(
                    text,
                    "onrush_alert_history_write_failures_total {}",
                    history.write_failures
                );
                if let Some(at) = history.last_saved_at {
                    let _ = writeln!(text, "onrush_alert_history_timestamp_seconds {at}");
                }
            }
            if let Some(at) = s.sampled_at {
                let _ = writeln!(text, "onrush_alert_sample_timestamp_seconds {at}");
            }
            for r in s.readings {
                let key = serde_json::to_string(r.metric.name()).unwrap();
                let _ = writeln!(
                    text,
                    "onrush_alert_active{{metric={key}}} {}",
                    u8::from(r.active_since.is_some())
                );
                if r.threshold.is_finite() {
                    let _ = writeln!(
                        text,
                        "onrush_alert_threshold{{metric={key}}} {}",
                        r.threshold
                    );
                }
                if let Some(value) = r.value {
                    let _ = writeln!(text, "onrush_alert_value{{metric={key}}} {value}");
                }
            }
        }
        text
    }
}

#[cfg(test)]
mod tests;
