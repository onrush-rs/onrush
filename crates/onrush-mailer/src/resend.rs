//! The first-party [Resend](https://resend.com) HTTP adapter, behind the `resend`
//! feature.
//!
//! Most PaaS platforms block outbound port 587, which makes [`SmtpAdapter`](crate::SmtpAdapter)
//! a deployment problem rather than a preference — an HTTP-based provider adapter sends
//! over plain HTTPS instead. [`ResendAdapter`] plugs into the same [`MailerAdapter`] seam
//! as every other transport, so swapping it in is a one-line change at the call site that
//! builds the `Mailer`.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use onrush_core::{Context, Error, Result};

use crate::email::{Attachment, Disposition, Email, Mailbox};
use crate::mailer::MailerAdapter;

/// Resend's default API base — no trailing slash.
const DEFAULT_BASE_URL: &str = "https://api.resend.com";

/// Matches the timeout the OAuth client of `onrush-auth` uses
/// for outbound provider calls: long enough for a slow provider, short enough that a
/// hung request doesn't tie up a request/job handler indefinitely.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Configures a [`ResendAdapter`]. Start from [`ResendAdapter::builder`].
#[derive(Clone)]
pub struct ResendBuilder {
    api_key: String,
    base_url: String,
    timeout: Duration,
}

impl fmt::Debug for ResendBuilder {
    /// Deliberately hand-written so the API key never lands in a log line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResendBuilder")
            .field("api_key", &"***")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl ResendBuilder {
    /// Override the API base URL. Mainly for tests and Resend-compatible self-hosted
    /// proxies — the default (`https://api.resend.com`) is right for real Resend.
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Override the HTTP request timeout (default 20s).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Build the adapter's `reqwest` client. Built once and cloned per delivery — a
    /// `reqwest::Client` is a cheap, internally reference-counted connection pool, and
    /// jobs/handlers may call `deliver` many times over the process's lifetime.
    pub fn build(self) -> Result<ResendAdapter> {
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|e| Error::internal(format!("could not build the Resend HTTP client: {e}")))?;
        Ok(ResendAdapter {
            api_key: self.api_key,
            base_url: self.base_url,
            client,
        })
    }
}

/// Delivers mail via [Resend](https://resend.com)'s HTTP API (`POST /emails`).
///
/// ```no_run
/// # use onrush_mailer::{Email, Mailer, ResendAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let resend = ResendAdapter::builder("re_123...").build()?;
/// let mailer = Mailer::new(resend).with_default_from(("My App", "no-reply@example.com"));
/// mailer
///     .deliver(Email::new().to("user@example.com").subject("Hi").text("Hello!"))
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// # Provider-specific behaviour
///
/// Resend's `POST /emails` shapes a couple of things differently from the
/// [`SmtpAdapter`](crate::SmtpAdapter):
///
/// - **`to` is required.** Resend rejects a request whose `to` array is empty, even
///   when `cc`/`bcc` carry recipients. An [`Email`] with recipients *only* in `cc` or
///   `bcc` passes [`Mailer`](crate::Mailer) validation but will be rejected by Resend —
///   give it at least one `to` recipient.
/// - **Custom `headers` are a JSON object.** Managed and invalid names are
///   dropped and values have header controls removed, just like RFC 5322 output.
///   Duplicate names collapse to their last value.
///
/// Cloning is cheap (the inner `reqwest::Client` is internally `Arc`'d), so a
/// `ResendAdapter` behaves like the other adapters when held in a [`Mailer`](crate::Mailer).
#[derive(Clone)]
pub struct ResendAdapter {
    api_key: String,
    base_url: String,
    client: reqwest::Client,
}

impl ResendAdapter {
    /// Start configuring an adapter with the given API key. Chain
    /// [`base_url`](ResendBuilder::base_url) / [`timeout`](ResendBuilder::timeout), then
    /// [`build`](ResendBuilder::build).
    pub fn builder(api_key: impl Into<String>) -> ResendBuilder {
        ResendBuilder {
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Shorthand for `ResendAdapter::builder(api_key).build()` — the defaults are right
    /// for the common case.
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        ResendAdapter::builder(api_key).build()
    }
}

#[async_trait]
impl MailerAdapter for ResendAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        email.validate()?;
        let body = build_request(email)?;
        let resp = self
            .client
            .post(format!("{}/emails", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("resend: send failed")?;

        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(Error::internal(format!(
            "resend: provider rejected the message ({status}): {text}"
        )))
    }

    fn name(&self) -> &'static str {
        "resend"
    }
}

#[derive(Debug, Serialize)]
struct ResendAttachment {
    filename: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResendRequest {
    from: String,
    to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cc: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bcc: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    headers: HashMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<ResendAttachment>,
}

/// Map [`Email`]'s public fields onto Resend's `POST /emails` JSON body. `Mailer::deliver`
/// has already validated `email` has a sender and at least one recipient before an
/// adapter is called, but `deliver` can also be reached directly (bypassing `Mailer`), so
/// this still checks `from` defensively rather than assuming it.
fn build_request(email: &Email) -> Result<ResendRequest> {
    let from = email
        .from
        .as_ref()
        .ok_or_else(|| Error::internal("resend: email has no sender"))?
        .to_string();

    Ok(ResendRequest {
        from,
        to: mailboxes(&email.to),
        cc: mailboxes(&email.cc),
        bcc: mailboxes(&email.bcc),
        reply_to: email.reply_to.as_ref().map(Mailbox::to_string),
        subject: email.subject.clone(),
        html: email.html_body.clone(),
        text: email.text_body.clone(),
        headers: email.sanitized_headers().into_iter().collect(),
        attachments: email.attachments.iter().map(resend_attachment).collect(),
    })
}

fn mailboxes(mailboxes: &[Mailbox]) -> Vec<String> {
    mailboxes.iter().map(Mailbox::to_string).collect()
}

fn resend_attachment(att: &Attachment) -> ResendAttachment {
    use base64::Engine as _;
    ResendAttachment {
        filename: att.filename.clone(),
        content: base64::engine::general_purpose::STANDARD.encode(&att.content),
        content_type: Some(att.content_type.clone()),
        content_id: match att.disposition {
            Disposition::Inline => att.content_id.clone(),
            Disposition::Attachment => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn builder_constructs_with_defaults() {
        let adapter = ResendAdapter::builder("re_test").build().unwrap();
        assert_eq!(adapter.name(), "resend");
        assert_eq!(adapter.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn debug_redacts_the_api_key() {
        let dbg = format!("{:?}", ResendAdapter::builder("re_super_secret"));
        assert!(!dbg.contains("re_super_secret"), "api key leaked: {dbg}");
        assert!(dbg.contains("***"));
    }

    #[test]
    fn missing_from_is_rejected_before_the_request() {
        let email = Email::new().to("user@example.com").subject("Hi").text("hi");
        let err = build_request(&email).unwrap_err();
        assert!(format!("{err}").contains("no sender"), "got: {err}");
    }

    type Captured = Arc<Mutex<Option<(HeaderMap, Value)>>>;

    /// A tiny real HTTP server (a bound TCP socket, not a mock crate — none exists in
    /// this workspace) standing in for `POST https://api.resend.com/emails`, returning
    /// `status` with `response_body` and capturing the request's headers + JSON body.
    async fn spawn_fake_resend(status: StatusCode, response_body: Value) -> (String, Captured) {
        let captured: Captured = Arc::new(Mutex::new(None));

        async fn handler(
            State((status, response_body, captured)): State<(StatusCode, Value, Captured)>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            *captured.lock().unwrap() = Some((headers, body));
            (status, Json(response_body))
        }

        let router = Router::new().route("/emails", post(handler)).with_state((
            status,
            response_body,
            captured.clone(),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{addr}"), captured)
    }

    #[tokio::test]
    async fn deliver_posts_the_expected_json_with_a_bearer_token() {
        let (base_url, captured) =
            spawn_fake_resend(StatusCode::OK, serde_json::json!({"id": "abc123"})).await;
        let adapter = ResendAdapter::builder("re_test_key")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from(("My App", "no-reply@example.com"))
            .to("user@example.com")
            .cc("cc@example.com")
            .subject("Hi")
            .text("hello")
            .html("<p>hello</p>")
            .header("X-Custom", "kept");

        adapter.deliver(&email).await.unwrap();

        let (headers, body) = captured.lock().unwrap().take().unwrap();
        assert_eq!(headers.get("authorization").unwrap(), "Bearer re_test_key");
        assert_eq!(body["from"], "My App <no-reply@example.com>");
        assert_eq!(body["to"], serde_json::json!(["user@example.com"]));
        assert_eq!(body["cc"], serde_json::json!(["cc@example.com"]));
        assert_eq!(body["subject"], "Hi");
        assert_eq!(body["text"], "hello");
        assert_eq!(body["html"], "<p>hello</p>");
        assert_eq!(body["headers"]["X-Custom"], "kept");
    }

    #[tokio::test]
    async fn deliver_maps_a_non_2xx_response_to_an_error_with_the_provider_message() {
        let (base_url, _captured) = spawn_fake_resend(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"message": "invalid `from` field"}),
        )
        .await;
        let adapter = ResendAdapter::builder("re_test_key")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");

        let err = adapter.deliver(&email).await.unwrap_err();
        assert!(
            format!("{err}").contains("invalid `from` field"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_surfaces_a_connection_error() {
        // Port 2 on loopback refuses immediately (no hang), exercising the error path
        // and our message mapping without needing a real server.
        let adapter = ResendAdapter::builder("re_test_key")
            .base_url("http://127.0.0.1:2")
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");

        let err = adapter.deliver(&email).await.unwrap_err();
        assert!(
            format!("{err}").contains("resend: send failed"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_includes_base64_attachments() {
        let (base_url, captured) =
            spawn_fake_resend(StatusCode::OK, serde_json::json!({"id": "abc123"})).await;
        let adapter = ResendAdapter::builder("re_test_key")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("see attached")
            .attach("notes.txt", "text/plain", b"hello attachment".to_vec())
            .attach_inline("logo", "image/png", vec![1, 2, 3]);

        adapter.deliver(&email).await.unwrap();

        let (_headers, body) = captured.lock().unwrap().take().unwrap();
        let attachments = body["attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0]["filename"], "notes.txt");
        // "hello attachment" base64 = aGVsbG8gYXR0YWNobWVudA==
        assert_eq!(attachments[0]["content"], "aGVsbG8gYXR0YWNobWVudA==");
        assert!(attachments[0]["content_id"].is_null());
        assert_eq!(attachments[1]["filename"], "logo");
        assert_eq!(attachments[1]["content_id"], "logo");
    }
}
