//! A runner that `Onrush::service` starts delivers `deliver_later` mail through the `Mailer`
//! that the app manages. No process-global and no `.state(..)` call.
#![cfg(all(feature = "mailbox", feature = "jobs"))]

use std::time::Duration;

use onrush_core::{Config, Environment};
use onrush_jobs::JobRunner;
use onrush_mailer::{Email, EmailJob, Mailer, MemoryAdapter};
use onrush_web::Onrush;
use onrush_web::axum::Router;
use tokio::net::TcpListener;

#[tokio::test]
async fn a_served_runner_delivers_through_the_managed_mailer() {
    let dir = onrush_test::unique_temp_dir("mailer-served");
    std::fs::create_dir_all(&dir).unwrap();
    let repo = onrush_orm::Repo::builder()
        .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
        .await
        .unwrap();
    onrush_jobs::sync_schema(&repo).await.unwrap();

    let mem = MemoryAdapter::new();
    let mailer = Mailer::new(mem.clone()).with_default_from("app@x.com");
    mailer
        .deliver_later(&repo, Email::new().to("u@x.com").subject("Hi").text("x"))
        .await
        .unwrap();

    let mut config = Config::for_test();
    config.environment = Environment::Development;
    let runner = JobRunner::new(repo.clone())
        .register::<EmailJob>()
        .poll_interval(Duration::from_millis(10));
    let app = Onrush::new(config, repo.clone())
        .manage(mailer)
        .service(runner);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe = mem.clone();
    app.serve_on(listener, Router::new(), |r| r, async move {
        for _ in 0..400 {
            if probe.len() == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(mem.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}
