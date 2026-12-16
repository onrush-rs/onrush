//! Run with `cargo run -p blog --example alert_history --features alert-history`.
//! Two short runs share one disposable SQLite file. Nothing leaves loopback.
use onrush::{
    alerts::{AlertStatus, Alerts, Metric},
    prelude::*,
};
use std::{path::Path, time::Duration};

async fn run(path: &Path, units: f64) -> Result<()> {
    let rules = Alerts::new("store")
        .below(Metric::Gauge("stock_units"), 10.0)
        .interval(Duration::from_secs(1))
        .consecutive(1)
        .persist(path, Duration::from_secs(3600));

    let app = Onrush::stateless(Config::for_test())
        .await?
        .alerts(rules)?
        .start_services();
    let state = app.state().clone();
    let status = state.get::<AlertStatus>().unwrap();
    status.record("stock_units", units)?;

    // The test server runs the sampler. Stop it after the first fresh reading.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(Error::internal)?;
    let shutdown = status.clone();
    app.serve_on(listener, Router::new(), |router| router, async move {
        while shutdown.snapshot().sampled_at.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;

    let points = status.history("stock_units", 0, 10).await?;
    println!("{}", onrush::serde_json::to_string_pretty(&points).unwrap());
    let latest = status.snapshot().recent[0].clone();
    assert_eq!(latest.firing, units < 10.0);
    if !latest.firing {
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].active_since, Some(latest.started_at));
        assert_eq!(points[1].active_since, None);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let file = onrush_test::ScratchDir::file("stock", "sqlite");
    run(file.path(), 5.0).await?;
    run(file.path(), 15.0).await
}
