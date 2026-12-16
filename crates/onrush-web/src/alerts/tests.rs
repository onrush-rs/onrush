use super::*;

fn reading(t: Instant, seconds: u64, cpu: f64, mib: f64) -> Option<Process> {
    Some(Process {
        time: t + Duration::from_secs(seconds),
        cpu_seconds: cpu,
        mib,
    })
}

#[test]
fn spike_is_ignored_and_a_missing_sample_cannot_resolve_an_alert() {
    let rules = Alerts::new("stock")
        .above(Metric::CpuPercent, 80.0)
        .above(Metric::ResidentMib, 120.0)
        .above(Metric::GrowthMibPerMinute, 10.0)
        .consecutive(2);
    let t = Instant::now();
    let mut previous = reading(t, 0, 0.0, 100.0);
    let mut tick = |n, cpu, mib| {
        let next = reading(t, n * 60, cpu, mib);
        let events = rules.sample(n, next, previous);
        previous = next;
        events
    };
    assert!(tick(1, 60.0, 130.0).is_empty());
    assert!(tick(2, 62.0, 100.0).is_empty());
    assert!(tick(3, 122.0, 130.0).is_empty());
    let events = tick(4, 182.0, 160.0);
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e.firing && e.started_at == 4));
    assert!(tick(5, 242.0, 190.0).is_empty());
    assert!(rules.sample(6, None, None).is_empty());
    assert!(tick(7, 243.0, 95.0).is_empty());
    let resolved = tick(8, 244.0, 90.0);
    assert_eq!(resolved.len(), 3);
    assert!(
        resolved
            .iter()
            .all(|e| !e.firing && e.started_at == 4 && e.at == 8)
    );
}

#[test]
fn request_rules_ignore_quiet_intervals_and_bound_history() {
    let rules = Alerts::new("purchases")
        .above(Metric::ErrorPercent, 20.0)
        .above(Metric::MeanLatencyMs, 100.0)
        .min_requests(2)
        .consecutive(1);
    rules.status.request(true, Duration::from_secs(2));
    assert!(rules.sample(1, None, None).is_empty());
    for i in 2..42 {
        for _ in 0..2 {
            rules.status.request(
                i % 2 == 0,
                Duration::from_millis(if i % 2 == 0 { 150 } else { 10 }),
            );
        }
        let events = rules.sample(i, None, None);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].firing, i % 2 == 0);
    }
    let snapshot = rules.status.snapshot();
    assert_eq!(snapshot.recent.len(), 32);
    assert_eq!(snapshot.recent[0].at, 41);
    assert_eq!(snapshot.requests, 2);
}

#[test]
fn invalid_rules_are_refused() {
    assert!(Alerts::new("x").validate().is_err());
    assert!(
        Alerts::new("x")
            .above(Metric::MeanLatencyMs, f64::NAN)
            .validate()
            .is_err()
    );
    assert!(
        Alerts::new("x")
            .above(Metric::ErrorPercent, 1.0)
            .consecutive(0)
            .validate()
            .is_err()
    );
    assert!(
        Alerts::new("x")
            .above(Metric::ErrorPercent, 5.0)
            .above(Metric::ErrorPercent, 10.0)
            .validate()
            .is_err()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reads_this_process() {
    let p = Process::read().unwrap();
    assert!(p.mib > 0.0 && p.cpu_seconds >= 0.0);
}

#[cfg(feature = "alert-webhook")]
#[tokio::test]
async fn webhook_retries_with_same_id_and_keeps_secrets_out_of_status() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    let (tx, mut rx) = mpsc::channel(3);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/alerts", listener.local_addr().unwrap());
    assert!(
        Alerts::new("x")
            .webhook("http://example.org", None)
            .is_err()
    );
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let router = Router::new().route(
        "/alerts",
        post(
            move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                let tx = tx.clone();
                let first = first.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer private-test-value");
                    tx.send(body).await.unwrap();
                    if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            },
        ),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut rules = Alerts::new("stock")
        .above(Metric::ErrorPercent, 5.0)
        .min_requests(1)
        .consecutive(1)
        .webhook(
            &url,
            Some(onrush_core::Secret::new("private-test-value".into())),
        )
        .unwrap();
    let (send, receive) = mpsc::channel(2);
    for failure in [true, false] {
        rules.status.request(failure, Duration::ZERO);
        send.send(rules.sample(99, None, None).remove(0))
            .await
            .unwrap();
    }
    drop(send);
    deliver(rules.notify.take().unwrap(), rules.status.clone(), receive).await;
    let first = rx.try_recv().unwrap();
    assert_eq!(rx.try_recv().unwrap(), first);
    assert_eq!(first["firing"], true);
    assert_eq!(rx.try_recv().unwrap()["firing"], false);
    assert_eq!(rules.status.snapshot().failed_deliveries, 0);
    assert!(
        !serde_json::to_string(&rules.status.snapshot())
            .unwrap()
            .contains("private-test-value")
    );
    server.abort();
}

#[test]
fn gauge_needs_fresh_observations_and_uses_the_last_one() -> Result<()> {
    let rules = Alerts::new("stock")
        .below(Metric::Gauge("stock_units"), 5.0)
        .consecutive(2);
    rules.validate()?;
    assert!(rules.status.record("typo", 1.0).is_err());
    assert!(rules.status.record("stock_units", f64::NAN).is_err());
    rules.status.record("stock_units", 3.0)?;
    assert!(rules.sample(1, None, None).is_empty());
    assert!(rules.sample(2, None, None).is_empty());
    for i in [3, 4] {
        rules.status.record("stock_units", 50.0)?;
        rules.status.record("stock_units", 2.0)?;
        assert_eq!(rules.sample(i, None, None).len(), usize::from(i == 4));
    }
    assert!(rules.sample(5, None, None).is_empty());
    let snapshot = rules.status.snapshot();
    assert_eq!(snapshot.readings[0].active_since, Some(4));
    assert_eq!(
        serde_json::to_value(&snapshot).unwrap()["recent"][0]["metric"],
        "stock_units"
    );
    Ok(())
}

#[tokio::test]
async fn service_fires_recovers_and_stops_with_the_app() -> Result<()> {
    use axum::{Router, http::StatusCode, routing::get};
    let (tx, mut rx) = mpsc::channel(4);
    let monitor = Alerts::new("stock")
        .above(Metric::ErrorPercent, 20.0)
        .interval(Duration::from_secs(1))
        .min_requests(1)
        .consecutive(1)
        .notify(move |event| {
            let tx = tx.clone();
            async move {
                tx.send(event).await.unwrap();
                Ok(())
            }
        });
    let app = Onrush::stateless(onrush_core::Config::for_test())
        .await?
        .alerts(monitor)?
        .start_services();
    let state = app.state().clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (stop, done) = tokio::sync::oneshot::channel::<()>();
    let router = Router::new()
        .route(
            "/failure",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        )
        .route("/ok", get(|| async { "ok" }));
    let server = tokio::spawn(async move {
        app.serve_on(listener, router, |r| r, async move {
            let _ = done.await;
        })
        .await
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (path, firing) in [("/failure", true), ("/ok", false)] {
        let response = client.get(format!("{origin}{path}")).send().await.unwrap();
        assert_eq!(response.status().is_server_error(), firing);
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.firing, firing);
        assert!(state.prometheus().contains(&format!(
            "onrush_alert_active{{metric=\"error_percent\"}} {}",
            u8::from(firing)
        )));
    }
    stop.send(()).unwrap();
    server.await.unwrap()?;
    assert!(rx.recv().await.is_none());
    Ok(())
}

#[test]
fn anomaly_excludes_spikes_and_requires_sustained_recovery() {
    let rules = Alerts::new("store")
        .anomaly(Metric::Gauge("backlog"), Boundary::Above, 5, 5.0)
        .consecutive(2);
    rules.validate().unwrap();
    let tick = |n, value| {
        rules.status.record("backlog", value).unwrap();
        rules.sample(n, None, None)
    };
    for n in 1..5 {
        assert!(tick(n, 10.0).is_empty());
    }
    rules.sample(5, None, None);
    let status = serde_json::to_value(rules.status.snapshot()).unwrap();
    assert_eq!(status["readings"][0]["baseline"]["remaining"], 1);
    assert!(status["readings"][0].get("threshold").is_none());
    assert!(tick(6, 10.0).is_empty());
    assert!(tick(7, 1000.0).is_empty());
    assert!(tick(8, 15.0).is_empty());
    assert!(tick(9, 16.0).is_empty());
    let event = tick(10, 17.0).remove(0);
    assert!(event.firing);
    assert_eq!(event.threshold, 15.0);
    for n in 11..51 {
        assert!(tick(n, 1000.0).is_empty());
    }
    assert!(tick(51, 11.0).is_empty());
    rules.sample(52, None, None);
    assert!(tick(53, 11.0).is_empty());
    let clear = tick(54, 10.0).remove(0);
    assert!(!clear.firing);
    assert_eq!(clear.started_at, 10);
    let r = &rules.status.snapshot().readings[0];
    assert_eq!(r.history.len(), 32);
    assert_eq!(r.history[29], None);
    assert_eq!(r.baseline.as_ref().unwrap().values.len(), 5);
}

#[test]
fn a_drop_uses_the_previous_windows_spread_and_refuses_bad_settings() {
    let rule = |window, delta| {
        Alerts::new("sales")
            .anomaly(Metric::Gauge("units"), Boundary::Below, window, delta)
            .consecutive(1)
    };
    for (window, delta) in [(4, 1.0), (121, 1.0), (5, 0.0), (5, f64::INFINITY)] {
        assert!(rule(window, delta).validate().is_err());
    }
    let rules = rule(5, 1.0);
    for (i, n) in [10.0, 12.0, 11.0, 9.0, 8.0, 5.0].into_iter().enumerate() {
        rules.status.record("units", n).unwrap();
        let events = rules.sample(i as u64, None, None);
        if i < 5 {
            assert!(events.is_empty());
        } else {
            assert!((events[0].threshold - 5.5522).abs() < 0.0001);
        }
    }
}
