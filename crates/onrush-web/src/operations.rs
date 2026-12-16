//! Viewer dashboards and role-gated operations. Mount your own browser route.
//! The operator role grants access to service health. Use `Dashboard::db`
//! to build each panel for that viewer before attaching it.
use crate::{
    Conn,
    alerts::{AlertStatus, Boundary, Reading},
    data::Dataset,
};
use axum::{
    http::{HeaderValue, header},
    response::Response,
};
use onrush_core::{Actor, Error, Result};
use onrush_orm::ActorRepo;
use std::fmt::Write;

/// One authorized request. No dashboard route is mounted automatically.
pub struct Dashboard<'a> {
    conn: &'a Conn,
    actor: Actor,
    alerts: Option<&'a AlertStatus>,
    title: String,
    panels: Vec<Dataset>,
}

impl<'a> Dashboard<'a> {
    /// A signed-in viewer can see their own panels. Service readings are
    /// available only through `for_role`, even when alerts are installed.
    pub async fn for_viewer(conn: &'a Conn, title: impl Into<String>) -> Result<Self> {
        let actor = conn.actor().await;
        if actor.user_any_id().is_none() {
            return Err(Error::unauthorized("sign in to view the dashboard"));
        }
        Ok(Self {
            conn,
            actor,
            alerts: None,
            title: title.into(),
            panels: Vec::new(),
        })
    }

    /// Check the role before reading service status or querying app data.
    /// Use a role chosen by the app, never a request parameter.
    pub async fn for_role(conn: &'a Conn, role: &'static str) -> Result<Self> {
        let mut dashboard = Self::for_viewer(conn, "").await?;
        if role.trim().is_empty() || !dashboard.actor.has_role(role) {
            return Err(Error::forbidden("operator access required"));
        }
        dashboard.alerts = Some(
            conn.state()
                .get::<AlertStatus>()
                .ok_or_else(|| Error::internal("install alerts before rendering operations"))?,
        );
        Ok(dashboard)
    }

    /// Build panels for the same viewer who passed the role check.
    pub fn db(&self) -> ActorRepo<'a> {
        self.conn.repo().as_actor(self.actor)
    }

    /// Attach an already authorized dataset. The summary is optional.
    #[must_use]
    pub fn panel(mut self, panel: Dataset) -> Self {
        self.panels.push(panel);
        self
    }

    /// Show active incidents first, with trends and expandable panel tables.
    pub fn render(self) -> Response {
        let panels = self.panels.iter().map(Dataset::details).collect::<Vec<_>>();
        let health = self.alerts.map(|a| self.health(a));
        let title = match &health {
            Some((service, _)) => format!("{service} · Operations"),
            None => self.title.clone(),
        };
        let mut response = self.conn.render(
            "onrush:operations.html",
            minijinja::context! {
                title, service => health.as_ref().map_or(self.title.as_str(), |(name,_)| name),
                health => health.as_ref().map(|(_,value)| value), panels,
            },
        );
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        response
    }

    fn health(&self, alerts: &AlertStatus) -> (String, minijinja::Value) {
        let mut s = alerts.snapshot();
        s.readings.sort_by_key(|r| r.active_since.is_none());
        let active = s
            .readings
            .iter()
            .filter(|r| r.active_since.is_some())
            .count();
        let zone = self.conn.time_zone();
        let time = |t: u64| zone.format(t as i64);
        let readings = s
            .readings
            .iter()
            .map(|r| {
                let rule = if r.threshold.is_finite() {
                    let side = match r.boundary {
                        Boundary::Above => "Above",
                        Boundary::Below => "Below",
                    };
                    let source = if r.baseline.is_some() {
                        " · rolling"
                    } else {
                        ""
                    };
                    format!("{side} {}{source}", number(r.threshold))
                } else {
                    format!(
                        "Learning · {} samples left",
                        r.baseline.as_ref().unwrap().remaining
                    )
                };
                let (path, range) = sparkline(r);
                minijinja::context! {
                    label => r.metric.label(), rule, value => r.value.map(number),
                    since => r.active_since.map(time), path, range,
                }
            })
            .collect::<Vec<_>>();
        let events = s.recent.iter().map(|e| minijinja::context! {
            label => e.metric.label(), time => time(e.at), firing => e.firing, value => number(e.value),
        }).collect::<Vec<_>>();
        #[cfg(feature = "alert-history")]
        let history_failures = s.persistence.map_or(0, |h| h.write_failures);
        #[cfg(not(feature = "alert-history"))]
        let history_failures = 0;
        (
            s.service,
            minijinja::context! {
                sampled => s.sampled_at.map(time), requests => s.requests, failed => s.failed_deliveries,
                active, readings, events, history_failures,
            },
        )
    }
}

fn number(n: f64) -> String {
    if n.fract() == 0.0 {
        n.to_string()
    } else if n.abs() < 0.01 {
        format!("{n:.2e}")
    } else {
        format!("{n:.2}")
    }
}

// A missing observation lifts the pen. A lone point remains visible.
fn sparkline(r: &Reading) -> (String, String) {
    let (mut low, mut high) = (f64::MAX, f64::MIN);
    for &v in r.history.iter().flatten() {
        low = low.min(v);
        high = high.max(v);
    }
    let mut path = String::new();
    let mut connected = false;
    for (i, sample) in r.history.iter().enumerate() {
        if let Some(v) = sample {
            let x = 126 - 4 * (r.history.len() - 1 - i);
            let y = if high * 0.5 == low * 0.5 {
                16.0
            } else {
                30.0 - 28.0 * ((v * 0.5 - low * 0.5) / (high * 0.5 - low * 0.5))
            };
            let command = if connected { 'L' } else { 'M' };
            write!(path, "{command}{x} {y:.1}h0.1").unwrap();
        }
        connected = sample.is_some();
    }
    let range = if path.is_empty() {
        "No recorded values".to_owned()
    } else {
        format!(
            "Last {} intervals, low {}, high {}",
            r.history.len(),
            number(low),
            number(high)
        )
    };
    (path, range)
}
