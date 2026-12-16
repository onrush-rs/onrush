//! The first-party [SendGrid](https://sendgrid.com) HTTP adapter, behind the
//! `sendgrid` feature.
//!
//! Like [`ResendAdapter`](crate::ResendAdapter) and
//! [`PostmarkAdapter`](crate::PostmarkAdapter), [`SendGridAdapter`] sends over plain
//! HTTPS instead of SMTP — a deployment-friendly alternative on platforms that block
//! outbound port 587. SendGrid's wire format is its own third shape (a
//! `personalizations` array wrapping recipients, a `content` array of typed body
//! parts, and `{email, name}` address objects instead of either Resend's plain
//! strings or Postmark's comma-joined ones), so it earns its own module rather than
//! reusing either — but it plugs into the same [`MailerAdapter`] seam.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use onrush_core::{Context, Error, Result};

use crate::email::{Attachment, Disposition, Email, Mailbox};
use crate::mailer::MailerAdapter;

/// SendGrid's default API base — no trailing slash.
const DEFAULT_BASE_URL: &str = "https://api.sendgrid.com";

/// Matches [`ResendAdapter`](crate::ResendAdapter)'s default — see its module docs
/// for the reasoning (mirrors `onrush-auth`'s OAuth client timeout).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Configures a [`SendGridAdapter`]. Start from [`SendGridAdapter::builder`].
#[derive(Clone)]
pub struct SendGridBuilder {
    api_key: String,
    base_url: String,
    timeout: Duration,
}

impl fmt::Debug for SendGridBuilder {
    /// Deliberately hand-written so the API key never lands in a log line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendGridBuilder")
            .field("api_key", &"***")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl SendGridBuilder {
    /// Override the API base URL. Mainly for tests — the default
    /// (`https://api.sendgrid.com`) is right for real SendGrid.
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Override the HTTP request timeout (default 20s).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Build the adapter's `reqwest` client. Built once and cloned per delivery, like
    /// [`ResendAdapter`](crate::ResendAdapter)'s — see its docs for why.
    pub fn build(self) -> Result<SendGridAdapter> {
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|e| {
                Error::internal(format!("could not build the SendGrid HTTP client: {e}"))
            })?;
        Ok(SendGridAdapter {
            api_key: self.api_key,
            base_url: self.base_url,
            client,
        })
    }
}

/// Delivers mail via [SendGrid](https://sendgrid.com)'s HTTP API (`POST /v3/mail/send`).
///
/// ```no_run
/// # use onrush_mailer::{Email, Mailer, SendGridAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let sendgrid = SendGridAdapter::builder("SG.xxx...").build()?;
/// let mailer = Mailer::new(sendgrid).with_default_from(("My App", "no-reply@example.com"));
/// mailer
///     .deliver(Email::new().to("user@example.com").subject("Hi").text("Hello!"))
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// # Provider-specific behaviour
///
/// SendGrid's `POST /v3/mail/send` shapes things differently from
/// [`SmtpAdapter`](crate::SmtpAdapter), [`ResendAdapter`](crate::ResendAdapter), and
/// [`PostmarkAdapter`](crate::PostmarkAdapter):
///
/// - **`to` is required**, same caveat as Resend/Postmark: an [`Email`] with
///   recipients only in `cc`/`bcc` passes [`Mailer`](crate::Mailer) validation but
///   SendGrid rejects it — give it at least one `to` recipient.
/// - **Recipients and senders are `{email, name}` objects**, nested one level inside
///   a single-element `personalizations` array — SendGrid's API supports batching
///   several personalizations per request, but this adapter only ever sends one
///   [`Email`] per call, so it always sends exactly one.
/// - **Body parts are a typed array**, `content: [{type, value}, ...]`, not flat
///   `html`/`text` fields — `text/plain` first, then `text/html`, matching the order
///   SendGrid's own docs use.
/// - **Custom `headers` are a flat JSON object**, like Resend's (not Postmark's
///   array-of-pairs) — so, like Resend, a duplicate custom header name collapses to
///   its last value.
/// - **Auth is a bearer token**, identical to Resend.
///
/// Cloning is cheap (the inner `reqwest::Client` is internally `Arc`'d), so a
/// `SendGridAdapter` behaves like the other adapters when held in a
/// [`Mailer`](crate::Mailer).
#[derive(Clone)]
pub struct SendGridAdapter {
    api_key: String,
    base_url: String,
    client: reqwest::Client,
}

impl SendGridAdapter {
    /// Start configuring an adapter with the given API key. Chain
    /// [`base_url`](SendGridBuilder::base_url) / [`timeout`](SendGridBuilder::timeout),
    /// then [`build`](SendGridBuilder::build).
    pub fn builder(api_key: impl Into<String>) -> SendGridBuilder {
        SendGridBuilder {
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Shorthand for `SendGridAdapter::builder(api_key).build()` — the defaults are
    /// right for the common case.
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        SendGridAdapter::builder(api_key).build()
    }
}

#[async_trait]
impl MailerAdapter for SendGridAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        email.validate()?;
        let body = build_request(email)?;
        let resp = self
            .client
            .post(format!("{}/v3/mail/send", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("sendgrid: send failed")?;

        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(Error::internal(format!(
            "sendgrid: provider rejected the message ({status}): {text}"
        )))
    }

    fn name(&self) -> &'static str {
        "sendgrid"
    }
}

#[derive(Debug, Serialize)]
struct SendGridAddress {
    email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct SendGridPersonalization {
    to: Vec<SendGridAddress>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cc: Vec<SendGridAddress>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bcc: Vec<SendGridAddress>,
}

#[derive(Debug, Serialize)]
struct SendGridContent {
    #[serde(rename = "type")]
    content_type: String,
    value: String,
}

#[derive(Debug, Serialize)]
struct SendGridAttachment {
    content: String,
    filename: String,
    #[serde(rename = "type")]
    content_type: String,
    disposition: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct SendGridRequest {
    personalizations: Vec<SendGridPersonalization>,
    from: SendGridAddress,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<SendGridAddress>,
    subject: String,
    content: Vec<SendGridContent>,
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    headers: std::collections::HashMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<SendGridAttachment>,
}

/// Map [`Email`]'s public fields onto SendGrid's `POST /v3/mail/send` JSON body.
/// `Mailer::deliver` has already validated `email` has a sender and at least one
/// recipient before an adapter is called, but `deliver` can also be reached directly
/// (bypassing `Mailer`), so this still checks `from` defensively rather than
/// assuming it.
fn build_request(email: &Email) -> Result<SendGridRequest> {
    let from = email
        .from
        .as_ref()
        .ok_or_else(|| Error::internal("sendgrid: email has no sender"))?;

    let mut content = Vec::new();
    if let Some(text) = &email.text_body {
        content.push(SendGridContent {
            content_type: "text/plain".to_string(),
            value: text.clone(),
        });
    }
    if let Some(html) = &email.html_body {
        content.push(SendGridContent {
            content_type: "text/html".to_string(),
            value: html.clone(),
        });
    }

    Ok(SendGridRequest {
        personalizations: vec![SendGridPersonalization {
            to: addresses(&email.to),
            cc: addresses(&email.cc),
            bcc: addresses(&email.bcc),
        }],
        from: address(from),
        reply_to: email.reply_to.as_ref().map(address),
        subject: email.subject.clone(),
        content,
        headers: email.sanitized_headers().into_iter().collect(),
        attachments: email.attachments.iter().map(sendgrid_attachment).collect(),
    })
}

fn address(mailbox: &Mailbox) -> SendGridAddress {
    SendGridAddress {
        email: mailbox.address.clone(),
        name: mailbox.name.clone(),
    }
}

fn addresses(mailboxes: &[Mailbox]) -> Vec<SendGridAddress> {
    mailboxes.iter().map(address).collect()
}

fn sendgrid_attachment(att: &Attachment) -> SendGridAttachment {
    use base64::Engine as _;
    SendGridAttachment {
        content: base64::engine::general_purpose::STANDARD.encode(&att.content),
        filename: att.filename.clone(),
        content_type: att.content_type.clone(),
        disposition: match att.disposition {
            Disposition::Inline => "inline",
            Disposition::Attachment => "attachment",
        },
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
        let adapter = SendGridAdapter::builder("SG.test").build().unwrap();
        assert_eq!(adapter.name(), "sendgrid");
        assert_eq!(adapter.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn debug_redacts_the_api_key() {
        let dbg = format!("{:?}", SendGridAdapter::builder("SG.super_secret"));
        assert!(!dbg.contains("SG.super_secret"), "api key leaked: {dbg}");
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
    /// this workspace) standing in for `POST https://api.sendgrid.com/v3/mail/send`,
    /// returning `status` with `response_body` and capturing the request's headers +
    /// JSON body.
    async fn spawn_fake_sendgrid(status: StatusCode, response_body: Value) -> (String, Captured) {
        let captured: Captured = Arc::new(Mutex::new(None));

        async fn handler(
            State((status, response_body, captured)): State<(StatusCode, Value, Captured)>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            *captured.lock().unwrap() = Some((headers, body));
            (status, Json(response_body))
        }

        let router = Router::new()
            .route("/v3/mail/send", post(handler))
            .with_state((status, response_body, captured.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{addr}"), captured)
    }

    #[tokio::test]
    async fn deliver_posts_the_expected_json_with_a_bearer_token() {
        let (base_url, captured) = spawn_fake_sendgrid(StatusCode::ACCEPTED, Value::Null).await;
        let adapter = SendGridAdapter::builder("SG.test_key")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from(("My App", "no-reply@example.com"))
            .to("user@example.com")
            .cc("cc@example.com")
            .reply_to("support@example.com")
            .subject("Hi")
            .text("hello")
            .html("<p>hello</p>")
            .header("X-Custom", "kept");

        adapter.deliver(&email).await.unwrap();

        let (headers, body) = captured.lock().unwrap().take().unwrap();
        assert_eq!(headers.get("authorization").unwrap(), "Bearer SG.test_key");
        assert_eq!(body["from"]["email"], "no-reply@example.com");
        assert_eq!(body["from"]["name"], "My App");
        assert_eq!(
            body["personalizations"][0]["to"],
            serde_json::json!([{"email": "user@example.com"}])
        );
        assert_eq!(
            body["personalizations"][0]["cc"],
            serde_json::json!([{"email": "cc@example.com"}])
        );
        assert_eq!(body["reply_to"]["email"], "support@example.com");
        assert_eq!(body["subject"], "Hi");
        assert_eq!(body["content"][0]["type"], "text/plain");
        assert_eq!(body["content"][0]["value"], "hello");
        assert_eq!(body["content"][1]["type"], "text/html");
        assert_eq!(body["content"][1]["value"], "<p>hello</p>");
        assert_eq!(body["headers"]["X-Custom"], "kept");
    }

    #[tokio::test]
    async fn deliver_maps_a_non_2xx_response_to_an_error_with_the_provider_message() {
        let (base_url, _captured) = spawn_fake_sendgrid(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"errors": [{"message": "The from email does not contain a valid address.", "field": "from", "help": null}]}),
        )
        .await;
        let adapter = SendGridAdapter::builder("SG.test_key")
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
            format!("{err}").contains("The from email does not contain a valid address."),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_surfaces_a_connection_error() {
        // Port 2 on loopback refuses immediately (no hang), exercising the error path
        // and our message mapping without needing a real server.
        let adapter = SendGridAdapter::builder("SG.test_key")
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
            format!("{err}").contains("sendgrid: send failed"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_includes_base64_attachments() {
        let (base_url, captured) = spawn_fake_sendgrid(StatusCode::ACCEPTED, Value::Null).await;
        let adapter = SendGridAdapter::builder("SG.test_key")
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
        assert_eq!(attachments[0]["disposition"], "attachment");
        assert!(attachments[0]["content_id"].is_null());
        assert_eq!(attachments[1]["filename"], "logo");
        assert_eq!(attachments[1]["disposition"], "inline");
        assert_eq!(attachments[1]["content_id"], "logo");
    }

    #[tokio::test]
    async fn deliver_omits_cc_bcc_reply_to_and_headers_when_absent() {
        let (base_url, captured) = spawn_fake_sendgrid(StatusCode::ACCEPTED, Value::Null).await;
        let adapter = SendGridAdapter::builder("SG.test_key")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");

        adapter.deliver(&email).await.unwrap();

        let (_headers, body) = captured.lock().unwrap().take().unwrap();
        assert!(body["personalizations"][0].get("cc").is_none());
        assert!(body["personalizations"][0].get("bcc").is_none());
        assert!(body.get("reply_to").is_none());
        assert!(body.get("headers").is_none());
        // Text-only email: no text/html entry in `content`.
        assert_eq!(body["content"].as_array().unwrap().len(), 1);
    }
}
