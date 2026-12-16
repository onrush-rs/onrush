//! The "connect it to an app" story, exercised end-to-end: a handler holds a
//! [`Mailer`] (carried as an axum `Extension`, exactly how you'd wire it in a rush
//! app), sends a message in response to a request, and the test asserts — via the
//! in-memory adapter — that the mail went out. Swapping `MemoryAdapter` for a real
//! transport (sendmail, SMTP, a provider) changes nothing about the handler.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Extension, Router};
use onrush_mailer::{Email, Mailer, MemoryAdapter};
use tower::ServiceExt; // for `oneshot`

/// A stand-in "sign up" handler: it doesn't care which transport is configured,
/// only that it holds a `Mailer`.
async fn signup(Extension(mailer): Extension<Mailer>) -> StatusCode {
    let welcome = Email::new()
        .to("new-user@example.com")
        .subject("Welcome to the app")
        .text("Glad you're here.")
        .html("<p>Glad you're here.</p>");

    match mailer.deliver(welcome).await {
        Ok(()) => StatusCode::CREATED,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[tokio::test]
async fn handler_sends_through_an_extension_mailer() {
    // In a test we point the mailer at an in-memory adapter and keep a handle.
    let mailbox = MemoryAdapter::new();
    let mailer = Mailer::new(mailbox.clone()).with_default_from(("App", "no-reply@example.com"));

    let app = Router::new()
        .route("/signup", post(signup))
        .layer(Extension(mailer));

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/signup")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    // The default `from` was applied and the message was actually delivered.
    assert_eq!(mailbox.len(), 1);
    let sent = mailbox.last().unwrap();
    assert_eq!(sent.subject, "Welcome to the app");
    assert_eq!(sent.from.as_ref().unwrap().address, "no-reply@example.com");
    assert_eq!(sent.to[0].address, "new-user@example.com");
    assert!(sent.html_body.is_some());
}
