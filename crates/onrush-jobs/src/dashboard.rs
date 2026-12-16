//! `/dev/jobs` — the operator console: queue health, recent failures,
//! outstanding work, and cancel/retry/prune actions over the real jobs table.
//! Mirrors `onrush-mailer`'s `/dev/mailbox` in shape (same dev-gating, same
//! "mount outside the browser pipeline" placement) — behind the `dashboard`
//! cargo feature (default-on).

use std::sync::OnceLock;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use onrush_core::{Error, Result};
use onrush_view::minijinja::{Environment, Value, context};
use onrush_web::response::redirect;
use onrush_web::{AppState, Params};

use crate::ops::ActiveJob;
use crate::stats::{DiscardedJob, QueueStats, Stats};

/// The default retention window the prune form pre-fills and falls back to
/// when `days` is missing or unparseable — a week of history is enough to
/// debug a recent incident without the table growing forever.
const DEFAULT_PRUNE_DAYS: u32 = 7;

/// How many rows the "recent failures" / "outstanding" tables show. The
/// dashboard is a health-at-a-glance tool, not a full job browser — see
/// [`crate::recent_discarded`]/[`crate::recent_active`] directly for more.
const ROW_LIMIT: usize = 25;

/// Mount the `/dev/jobs` pages at `path` (e.g. `"/dev/jobs"`) — the router
/// entry point, mirroring `MailboxAdapter::routes`/`IntrospectServer::routes`
/// in shape.
///
/// Four routes:
///
/// - `GET {path}` — queue health: global + per-queue [`Stats`], the most
///   recent discarded jobs (with a Retry button each), and the most recent
///   outstanding jobs (with a Cancel button each).
/// - `POST {path}/{id}/cancel` — discard a non-terminal job.
/// - `POST {path}/{id}/retry` — force a `retryable`/`discarded` job back to
///   `available` with a fresh attempt budget.
/// - `POST {path}/prune` — delete `completed`/`discarded` jobs older than a
///   `days` form field (default `DEFAULT_PRUNE_DAYS`).
///
/// **Dev-gated**: outside development every route answers `404 Not Found` —
/// the same "don't even reveal it exists" posture `/dev/mailbox` takes.
/// Mount it **outside the browser pipeline**, next to the introspection MCP
/// server and `/dev/mailbox`: the pages carry no session, so the action POSTs
/// are CSRF-exempt by construction — acceptable because they're dev-only and
/// the only thing they touch is this app's own jobs table.
///
/// ```no_run
/// # use axum::Router;
/// # use onrush_web::AppState;
/// let dev_pages: Router<AppState> = onrush_jobs::dashboard::routes("/dev/jobs");
/// ```
pub fn routes(path: &str) -> Router<AppState> {
    // `base` is what links/sub-routes are built from; mounting at the root
    // ("/") leaves it empty, which still formats into valid sub-paths.
    let base = path.trim_end_matches('/').to_string();
    let index_path = if base.is_empty() {
        "/".to_string()
    } else {
        base.clone()
    };
    let cancel_path = format!("{base}/{{id}}/cancel");
    let retry_path = format!("{base}/{{id}}/retry");
    let prune_path = format!("{base}/prune");

    onrush_web::routes::register("GET", &index_path, "jobs", "Dev jobs dashboard (dev only)");
    onrush_web::routes::register(
        "POST",
        &cancel_path,
        "jobs",
        "Dev jobs dashboard — cancel a job (dev only)",
    );
    onrush_web::routes::register(
        "POST",
        &retry_path,
        "jobs",
        "Dev jobs dashboard — retry a job (dev only)",
    );
    onrush_web::routes::register(
        "POST",
        &prune_path,
        "jobs",
        "Dev jobs dashboard — prune old completed/discarded jobs (dev only)",
    );

    let on_index = {
        let index_path = index_path.clone();
        move |_: onrush_web::dev_hosts::AllowedDevRequest, state: State<AppState>| {
            let index_path = index_path.clone();
            async move { index(state, index_path).await }
        }
    };
    let on_cancel = {
        let index_path = index_path.clone();
        move |_: onrush_web::dev_hosts::AllowedDevRequest, state: State<AppState>, id: Path<i64>| {
            let index_path = index_path.clone();
            async move { cancel_action(state, id, index_path).await }
        }
    };
    let on_retry = {
        let index_path = index_path.clone();
        move |_: onrush_web::dev_hosts::AllowedDevRequest, state: State<AppState>, id: Path<i64>| {
            let index_path = index_path.clone();
            async move { retry_action(state, id, index_path).await }
        }
    };
    let on_prune = {
        let index_path = index_path.clone();
        move |_: onrush_web::dev_hosts::AllowedDevRequest,
              state: State<AppState>,
              params: Params| {
            let index_path = index_path.clone();
            async move { prune_action(state, params, index_path).await }
        }
    };

    Router::new()
        .route(
            if base.is_empty() { "/" } else { base.as_str() },
            get(on_index),
        )
        .route(&cancel_path, post(on_cancel))
        .route(&retry_path, post(on_retry))
        .route(&prune_path, post(on_prune))
}

/// The whole feature hides behind this: outside development every route is a
/// plain `404` (not `403` — the dashboard shouldn't even reveal it exists).
fn dev_gate(state: &AppState) -> Result<()> {
    if state.is_dev() {
        Ok(())
    } else {
        Err(Error::not_found("not found"))
    }
}

/// `GET {path}` — queue health at a glance.
async fn index(State(state): State<AppState>, base: String) -> Result<Response> {
    dev_gate(&state)?;
    let repo = state.repo();
    let stats = crate::stats(repo).await?;
    let by_queue = crate::stats_by_queue(repo).await?;
    let discarded = crate::recent_discarded(repo, ROW_LIMIT).await?;
    let active = crate::recent_active(repo, ROW_LIMIT).await?;

    Ok(render_page(
        "jobs:index",
        context! {
            title => "Dev jobs",
            css => dashboard_css(),
            stats => stats_ctx(&stats),
            queues => by_queue.iter().map(queue_ctx).collect::<Vec<_>>(),
            discarded => discarded.iter().map(discarded_ctx).collect::<Vec<_>>(),
            active => active.iter().map(active_ctx).collect::<Vec<_>>(),
            default_prune_days => DEFAULT_PRUNE_DAYS,
            base => &base,
        },
    ))
}

/// `POST {path}/{id}/cancel` — discard a non-terminal job.
async fn cancel_action(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    index_path: String,
) -> Result<Response> {
    dev_gate(&state)?;
    crate::cancel(state.repo(), id, "cancelled from the /dev/jobs dashboard").await?;
    Ok(redirect(&index_path))
}

/// `POST {path}/{id}/retry` — force a job back to `available`.
async fn retry_action(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    index_path: String,
) -> Result<Response> {
    dev_gate(&state)?;
    crate::retry(state.repo(), id).await?;
    Ok(redirect(&index_path))
}

/// `POST {path}/prune` — delete old completed/discarded jobs. `days` comes
/// from the submitted form field; missing or unparseable falls back to
/// [`DEFAULT_PRUNE_DAYS`] rather than 400ing a dev convenience form.
async fn prune_action(
    State(state): State<AppState>,
    Params(params): Params,
    index_path: String,
) -> Result<Response> {
    dev_gate(&state)?;
    let days: u32 = params
        .get("days")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PRUNE_DAYS);
    crate::prune(state.repo(), Duration::from_secs(u64::from(days) * 86_400)).await?;
    Ok(redirect(&index_path))
}

// --- context builders --------------------------------------------------

fn stats_ctx(stats: &Stats) -> Value {
    context! {
        available => stats.available,
        scheduled => stats.scheduled,
        running => stats.running,
        completed => stats.completed,
        retryable => stats.retryable,
        discarded => stats.discarded,
        total => stats.total(),
        pending => stats.pending(),
    }
}

fn queue_ctx(qs: &QueueStats) -> Value {
    context! {
        queue => &qs.queue,
        stats => stats_ctx(&qs.stats),
    }
}

fn discarded_ctx(job: &DiscardedJob) -> Value {
    context! {
        id => job.id,
        name => &job.name,
        queue => &job.queue,
        attempt => job.attempt,
        error => job.error.as_deref().unwrap_or("—"),
        finished_at => job.finished_at.as_deref().unwrap_or("—"),
    }
}

fn active_ctx(job: &ActiveJob) -> Value {
    context! {
        id => job.id,
        name => &job.name,
        queue => &job.queue,
        state => &job.state,
        attempt => job.attempt,
        scheduled_at => &job.scheduled_at,
        error => job.error.as_deref().unwrap_or("—"),
    }
}

// --- rendering -----------------------------------------------------------

/// Render a dashboard template with `ctx` to an HTML [`Response`]. A render
/// failure degrades to a minimal page rather than panicking in a handler.
fn render_page(name: &str, ctx: Value) -> Response {
    let html = onrush_view::templating::render_to_string(dashboard_env(), name, ctx)
        .unwrap_or_else(|e| {
            tracing::error!("dev jobs dashboard template failed to render: {e}");
            "<!DOCTYPE html><title>Dev jobs</title><h1>Render error</h1>".to_string()
        });
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response()
}

fn dashboard_css() -> String {
    format!("{}\n{}", onrush_view::layout::DEFAULT_CSS, DASHBOARD_CSS)
}

fn dashboard_env() -> &'static Environment<'static> {
    static ENV: OnceLock<Environment<'static>> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut env = onrush_view::templating::base_environment();
        env.add_template("jobs:base", DASHBOARD_BASE)
            .expect("jobs dashboard base template compiles");
        env.add_template("jobs:index", DASHBOARD_INDEX)
            .expect("jobs dashboard index template compiles");
        env
    })
}

const DASHBOARD_BASE: &str = r#"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <title>{{ title }}</title>
    <style>{{ css | safe }}</style>
  </head>
  <body><main class="container">{% block content %}{% endblock %}</main></body>
</html>
"#;

const DASHBOARD_INDEX: &str = r#"{% extends "jobs:base" %}
{% block content %}
<h1>Dev jobs</h1>

<h2>Queue health</h2>
<table class="jobs-stats">
  <thead><tr><th>Available</th><th>Scheduled</th><th>Running</th><th>Retryable</th><th>Completed</th><th>Discarded</th><th>Total</th></tr></thead>
  <tbody><tr>
    <td>{{ stats.available }}</td><td>{{ stats.scheduled }}</td><td>{{ stats.running }}</td>
    <td>{{ stats.retryable }}</td><td>{{ stats.completed }}</td><td>{{ stats.discarded }}</td>
    <td>{{ stats.total }}</td>
  </tr></tbody>
</table>

{% if queues %}
<h2>By queue</h2>
<table>
  <thead><tr><th>Queue</th><th>Available</th><th>Scheduled</th><th>Running</th><th>Retryable</th><th>Completed</th><th>Discarded</th></tr></thead>
  <tbody>
  {% for q in queues %}<tr>
    <td>{{ q.queue }}</td><td>{{ q.stats.available }}</td><td>{{ q.stats.scheduled }}</td>
    <td>{{ q.stats.running }}</td><td>{{ q.stats.retryable }}</td><td>{{ q.stats.completed }}</td>
    <td>{{ q.stats.discarded }}</td>
  </tr>{% endfor %}
  </tbody>
</table>
{% endif %}

<h2>Outstanding ({{ active | length }})</h2>
{% if active %}
<table>
  <thead><tr><th>Id</th><th>Name</th><th>Queue</th><th>State</th><th>Attempt</th><th>Scheduled</th><th>Last error</th><th></th></tr></thead>
  <tbody>
  {% for j in active %}<tr>
    <td>{{ j.id }}</td><td>{{ j.name }}</td><td>{{ j.queue }}</td><td>{{ j.state }}</td>
    <td>{{ j.attempt }}</td><td>{{ j.scheduled_at }}</td><td>{{ j.error }}</td>
    <td><form action="{{ base }}/{{ j.id }}/cancel" method="post"><button type="submit">Cancel</button></form></td>
  </tr>{% endfor %}
  </tbody>
</table>
{% else %}
<p>Nothing outstanding.</p>
{% endif %}

<h2>Recently discarded ({{ discarded | length }})</h2>
{% if discarded %}
<table>
  <thead><tr><th>Id</th><th>Name</th><th>Queue</th><th>Attempt</th><th>Error</th><th>Finished</th><th></th></tr></thead>
  <tbody>
  {% for j in discarded %}<tr>
    <td>{{ j.id }}</td><td>{{ j.name }}</td><td>{{ j.queue }}</td><td>{{ j.attempt }}</td>
    <td>{{ j.error }}</td><td>{{ j.finished_at }}</td>
    <td><form action="{{ base }}/{{ j.id }}/retry" method="post"><button type="submit">Retry</button></form></td>
  </tr>{% endfor %}
  </tbody>
</table>
{% else %}
<p>Nothing discarded.</p>
{% endif %}

<h2>Prune</h2>
<form action="{{ base }}/prune" method="post" class="jobs-prune">
  <label>Delete completed/discarded jobs older than
    <input type="number" name="days" min="0" value="{{ default_prune_days }}"> days
  </label>
  <button type="submit">Prune</button>
</form>
{% endblock %}
"#;

const DASHBOARD_CSS: &str = "\
.jobs-stats td, .jobs-stats th { text-align: center; }\n\
.jobs-prune label { display: flex; align-items: center; gap: 0.5rem; }\n\
.jobs-prune input[type=number] { width: 5rem; }\n";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Job, JobContext, JobRunner, enqueue, testing};
    use onrush_core::{Config, Environment};
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;
    use onrush_test::TestClient;

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    struct Noop;
    impl Job for Noop {
        const NAME: &'static str = "dashboard_test_noop";
        async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    struct AlwaysFails;
    impl Job for AlwaysFails {
        const NAME: &'static str = "dashboard_test_always_fails";
        const MAX_ATTEMPTS: u32 = 1;
        async fn perform(self, _ctx: &JobContext) -> onrush_core::Result<()> {
            Err(onrush_core::Error::internal("boom"))
        }
    }

    async fn client(environment: Environment) -> (TestClient, Repo) {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        crate::sync_schema(&repo).await.unwrap();
        let mut config = Config::for_test();
        config.environment = environment;
        let state = AppState::new(&config, repo.clone(), PubSub::new());
        let router = routes("/dev/jobs").with_state(state.clone());
        (TestClient::new(router, state), repo)
    }

    #[tokio::test]
    async fn requests_without_developer_provenance_are_rejected() {
        let (client, _) = client(Environment::Development).await;
        client
            .request(
                "GET",
                "/dev/jobs",
                &[("host", "attacker.invalid")],
                Vec::new(),
            )
            .await
            .assert_status(403);
        client
            .request(
                "POST",
                "/dev/jobs/prune",
                &[("host", "localhost")],
                Vec::new(),
            )
            .await
            .assert_status(403);
        client
            .request(
                "POST",
                "/dev/jobs/prune",
                &[("host", "localhost"), ("origin", "http://attacker.invalid")],
                Vec::new(),
            )
            .await
            .assert_status(403);
    }

    #[tokio::test]
    async fn index_shows_stats_active_and_discarded_jobs() {
        let (client, repo) = client(Environment::Development).await;
        let runner = JobRunner::new(repo.clone()).register::<AlwaysFails>();
        enqueue(&repo, AlwaysFails).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap(); // discards (MAX_ATTEMPTS=1)

        let resp = client
            .request("GET", "/dev/jobs", &[("host", "localhost")], Vec::new())
            .await;
        resp.assert_ok();
        let body = resp.text();
        assert!(body.contains("dashboard_test_always_fails"), "{body}");
        assert!(body.contains("Retry"), "{body}");
    }

    #[tokio::test]
    async fn outside_development_every_route_is_404_not_403() {
        let (client, _repo) = client(Environment::Test).await;
        client
            .request("GET", "/dev/jobs", &[("host", "localhost")], Vec::new())
            .await
            .assert_status(404);
        // No CSRF token exists outside the browser pipeline (same as the dev
        // mailbox's clear action) — `request()` sends a bare POST.
        client
            .request("POST", "/dev/jobs/1/cancel", &[], Vec::new())
            .await
            .assert_status(404);
        client
            .request("POST", "/dev/jobs/1/retry", &[], Vec::new())
            .await
            .assert_status(404);
        client
            .request("POST", "/dev/jobs/prune", &[], Vec::new())
            .await
            .assert_status(404);
    }

    #[tokio::test]
    async fn cancel_action_discards_and_redirects_to_the_index() {
        let (client, repo) = client(Environment::Development).await;
        let id = enqueue(&repo, Noop).await.unwrap();

        let resp = client
            .request(
                "POST",
                &format!("/dev/jobs/{}/cancel", id.0),
                &[("host", "localhost"), ("origin", "http://localhost")],
                Vec::new(),
            )
            .await;
        resp.assert_status(303);

        let stats = crate::stats(&repo).await.unwrap();
        assert_eq!(stats.discarded, 1);
        assert_eq!(stats.available, 0);
    }

    #[tokio::test]
    async fn retry_action_moves_a_discarded_job_back_to_available() {
        let (client, repo) = client(Environment::Development).await;
        let runner = JobRunner::new(repo.clone()).register::<AlwaysFails>();
        let id = enqueue(&repo, AlwaysFails).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap();
        assert_eq!(crate::stats(&repo).await.unwrap().discarded, 1);

        let resp = client
            .request(
                "POST",
                &format!("/dev/jobs/{}/retry", id.0),
                &[("host", "localhost"), ("origin", "http://localhost")],
                Vec::new(),
            )
            .await;
        resp.assert_status(303);

        let stats = crate::stats(&repo).await.unwrap();
        assert_eq!(stats.available, 1);
        assert_eq!(stats.discarded, 0);
    }

    #[tokio::test]
    async fn prune_action_removes_old_completed_jobs() {
        let (client, repo) = client(Environment::Development).await;
        let runner = JobRunner::new(repo.clone()).register::<Noop>();
        let id = enqueue(&repo, Noop).await.unwrap();
        testing::drain(&repo, &runner).await.unwrap();
        // Backdate so the 1-day window submitted below actually catches it.
        crate::db::execute(
            &repo,
            "UPDATE onrush_jobs SET finished_at = ?1 WHERE id = ?2",
            &[
                crate::db::Bind::Text(crate::db::ts(
                    jiff::Timestamp::now() - jiff::SignedDuration::from_hours(30 * 24),
                )),
                crate::db::Bind::I64(id.0),
            ],
        )
        .await
        .unwrap();

        let resp = client
            .request(
                "POST",
                "/dev/jobs/prune",
                &[
                    ("content-type", "application/x-www-form-urlencoded"),
                    ("host", "localhost"),
                    ("origin", "http://localhost"),
                ],
                "days=1".to_string(),
            )
            .await;
        resp.assert_status(303);

        assert_eq!(crate::stats(&repo).await.unwrap().completed, 0);
    }
}
