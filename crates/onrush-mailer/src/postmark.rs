//! The first-party [Postmark](https://postmarkapp.com) HTTP adapter, behind the
//! `postmark` feature.
//!
//! Like [`ResendAdapter`](crate::ResendAdapter), [`PostmarkAdapter`] sends over plain
//! HTTPS instead of SMTP — a deployment-friendly alternative on platforms that block
//! outbound port 587. Postmark's wire format differs enough from Resend's (a
//! server-token header instead of a bearer token, comma-joined recipient strings
//! instead of arrays, an array-of-pairs header shape) that it earns its own module
//! rather than a shared one, but it plugs into the same [`MailerAdapter`] seam.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use onrush_core::{Context, Error, Result};

use crate::email::{Attachment, Disposition, Email, Mailbox};
use crate::mailer::MailerAdapter;

/// Postmark's default API base — no trailing slash.
const DEFAULT_BASE_URL: &str = "https://api.postmarkapp.com";

/// Matches [`ResendAdapter`](crate::ResendAdapter)'s default — see its module docs
/// for the reasoning (mirrors `onrush-auth`'s OAuth client timeout).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Configures a [`PostmarkAdapter`]. Start from [`PostmarkAdapter::builder`].
#[derive(Clone)]
pub struct PostmarkBuilder {
    server_token: String,
    base_url: String,
    timeout: Duration,
}

impl fmt::Debug for PostmarkBuilder {
    /// Deliberately hand-written so the server token never lands in a log line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostmarkBuilder")
            .field("server_token", &"***")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl PostmarkBuilder {
    /// Override the API base URL. Mainly for tests — the default
    /// (`https://api.postmarkapp.com`) is right for real Postmark.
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
    pub fn build(self) -> Result<PostmarkAdapter> {
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|e| {
                Error::internal(format!("could not build the Postmark HTTP client: {e}"))
            })?;
        Ok(PostmarkAdapter {
            server_token: self.server_token,
            base_url: self.base_url,
            client,
        })
    }
}

/// Delivers mail via [Postmark](https://postmarkapp.com)'s HTTP API (`POST /email`).
///
/// ```no_run
/// # use onrush_mailer::{Email, Mailer, PostmarkAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let postmark = PostmarkAdapter::builder("server-token...").build()?;
/// let mailer = Mailer::new(postmark).with_default_from(("My App", "no-reply@example.com"));
/// mailer
///     .deliver(Email::new().to("user@example.com").subject("Hi").text("Hello!"))
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// # Provider-specific behaviour
///
/// Postmark's `POST /email` shapes things differently from both
/// [`SmtpAdapter`](crate::SmtpAdapter) and [`ResendAdapter`](crate::ResendAdapter):
///
/// - **`To` is required**, same caveat as Resend: an [`Email`] with recipients only in
///   `cc`/`bcc` passes [`Mailer`](crate::Mailer) validation but Postmark rejects it —
///   give it at least one `to` recipient.
/// - **Recipients are comma-joined strings, not JSON arrays** (`"a@x.com, b@x.com"`),
///   and **custom headers are an array of `{Name, Value}` pairs**, not a flat object —
///   so, unlike Resend, a duplicate custom header name is *not* collapsed to its last
///   value; Postmark receives (and may reject or keep) both.
/// - **Auth is a server token header** (`X-Postmark-Server-Token`), not a bearer token.
/// - **Inline attachments need a `cid:` prefix** on `ContentID` to render inline —
///   [`Email::attach_inline`](crate::Email::attach_inline)'s bare id is prefixed
///   automatically, so callers don't need to know this.
///
/// Cloning is cheap (the inner `reqwest::Client` is internally `Arc`'d), so a
/// `PostmarkAdapter` behaves like the other adapters when held in a
/// [`Mailer`](crate::Mailer).
#[derive(Clone)]
pub struct PostmarkAdapter {
    server_token: String,
    base_url: String,
    client: reqwest::Client,
}

impl PostmarkAdapter {
    /// Start configuring an adapter with the given server token. Chain
    /// [`base_url`](PostmarkBuilder::base_url) / [`timeout`](PostmarkBuilder::timeout),
    /// then [`build`](PostmarkBuilder::build).
    pub fn builder(server_token: impl Into<String>) -> PostmarkBuilder {
        PostmarkBuilder {
            server_token: server_token.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Shorthand for `PostmarkAdapter::builder(server_token).build()` — the defaults
    /// are right for the common case.
    pub fn new(server_token: impl Into<String>) -> Result<Self> {
        PostmarkAdapter::builder(server_token).build()
    }
}

#[async_trait]
impl MailerAdapter for PostmarkAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        email.validate()?;
        let body = build_request(email)?;
        let resp = self
            .client
            .post(format!("{}/email", self.base_url))
            .header("X-Postmark-Server-Token", &self.server_token)
            .json(&body)
            .send()
            .await
            .context("postmark: send failed")?;

        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(Error::internal(format!(
            "postmark: provider rejected the message ({status}): {text}"
        )))
    }

    fn name(&self) -> &'static str {
        "postmark"
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct PostmarkHeader {
    name: String,
    value: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct PostmarkAttachment {
    name: String,
    content: String,
    content_type: String,
    // Postmark's own field name capitalizes "ID" fully — `#[serde(rename_all =
    // "PascalCase")]` alone would produce "ContentId", not Postmark's "ContentID".
    #[serde(rename = "ContentID", skip_serializing_if = "Option::is_none")]
    content_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct PostmarkRequest {
    from: String,
    to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bcc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    html_body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_body: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    headers: Vec<PostmarkHeader>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<PostmarkAttachment>,
}

/// Map [`Email`]'s public fields onto Postmark's `POST /email` JSON body. `Mailer::deliver`
/// has already validated `email` has a sender and at least one recipient before an
/// adapter is called, but `deliver` can also be reached directly (bypassing `Mailer`), so
/// this still checks `from` defensively rather than assuming it.
fn build_request(email: &Email) -> Result<PostmarkRequest> {
    let from = email
        .from
        .as_ref()
        .ok_or_else(|| Error::internal("postmark: email has no sender"))?
        .to_string();

    Ok(PostmarkRequest {
        from,
        to: join_mailboxes(&email.to).unwrap_or_default(),
        cc: join_mailboxes(&email.cc),
        bcc: join_mailboxes(&email.bcc),
        reply_to: email.reply_to.as_ref().map(Mailbox::to_string),
        subject: email.subject.clone(),
        html_body: email.html_body.clone(),
        text_body: email.text_body.clone(),
        headers: email
            .sanitized_headers()
            .into_iter()
            .map(|(name, value)| PostmarkHeader {
                name: name.clone(),
                value: value.clone(),
            })
            .collect(),
        attachments: email.attachments.iter().map(postmark_attachment).collect(),
    })
}

/// Postmark wants a single comma-joined string (`"a@x.com, b@x.com"`), not a JSON
/// array — `None` when `list` is empty, so the field is skipped entirely rather than
/// serialized as an empty string.
fn join_mailboxes(list: &[Mailbox]) -> Option<String> {
    if list.is_empty() {
        return None;
    }
    Some(
        list.iter()
            .map(Mailbox::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn postmark_attachment(att: &Attachment) -> PostmarkAttachment {
    use base64::Engine as _;
    PostmarkAttachment {
        name: att.filename.clone(),
        content: base64::engine::general_purpose::STANDARD.encode(&att.content),
        content_type: att.content_type.clone(),
        // Postmark only renders an attachment inline when ContentID carries the
        // `cid:` prefix — bare "logo" (Resend's shape) silently downloads instead.
        content_id: match att.disposition {
            Disposition::Inline => att.content_id.as_deref().map(|id| format!("cid:{id}")),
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
        let adapter = PostmarkAdapter::builder("token").build().unwrap();
        assert_eq!(adapter.name(), "postmark");
        assert_eq!(adapter.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn debug_redacts_the_server_token() {
        let dbg = format!("{:?}", PostmarkAdapter::builder("pm-super-secret"));
        assert!(!dbg.contains("pm-super-secret"), "token leaked: {dbg}");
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
    /// this workspace) standing in for `POST https://api.postmarkapp.com/email`,
    /// returning `status` with `response_body` and capturing the request's headers +
    /// JSON body.
    async fn spawn_fake_postmark(status: StatusCode, response_body: Value) -> (String, Captured) {
        let captured: Captured = Arc::new(Mutex::new(None));

        async fn handler(
            State((status, response_body, captured)): State<(StatusCode, Value, Captured)>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> impl IntoResponse {
            *captured.lock().unwrap() = Some((headers, body));
            (status, Json(response_body))
        }

        let router = Router::new().route("/email", post(handler)).with_state((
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
    async fn deliver_posts_the_expected_json_with_a_server_token_header() {
        let (base_url, captured) =
            spawn_fake_postmark(StatusCode::OK, serde_json::json!({"ErrorCode": 0})).await;
        let adapter = PostmarkAdapter::builder("pm-test-token")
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
        assert_eq!(
            headers.get("x-postmark-server-token").unwrap(),
            "pm-test-token"
        );
        assert_eq!(body["From"], "My App <no-reply@example.com>");
        // Comma-joined string, not an array — Postmark's own recipient shape.
        assert_eq!(body["To"], "user@example.com");
        assert_eq!(body["Cc"], "cc@example.com");
        // Postmark's field is "ReplyTo" — pinned here so a serde rename regression
        // (e.g. "Reply_to"/"ReplyTo" drift) can't slip through.
        assert_eq!(body["ReplyTo"], "support@example.com");
        assert_eq!(body["Subject"], "Hi");
        assert_eq!(body["TextBody"], "hello");
        assert_eq!(body["HtmlBody"], "<p>hello</p>");
        assert_eq!(body["Headers"][0]["Name"], "X-Custom");
        assert_eq!(body["Headers"][0]["Value"], "kept");
    }

    #[tokio::test]
    async fn deliver_maps_a_non_2xx_response_to_an_error_with_the_provider_message() {
        let (base_url, _captured) = spawn_fake_postmark(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({"ErrorCode": 300, "Message": "Invalid 'From' address"}),
        )
        .await;
        let adapter = PostmarkAdapter::builder("pm-test-token")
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
            format!("{err}").contains("Invalid 'From' address"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_surfaces_a_connection_error() {
        // Port 2 on loopback refuses immediately (no hang), exercising the error path
        // and our message mapping without needing a real server.
        let adapter = PostmarkAdapter::builder("pm-test-token")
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
            format!("{err}").contains("postmark: send failed"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_includes_base64_attachments_with_cid_prefixed_inline_ids() {
        let (base_url, captured) =
            spawn_fake_postmark(StatusCode::OK, serde_json::json!({"ErrorCode": 0})).await;
        let adapter = PostmarkAdapter::builder("pm-test-token")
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
        let attachments = body["Attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0]["Name"], "notes.txt");
        // "hello attachment" base64 = aGVsbG8gYXR0YWNobWVudA==
        assert_eq!(attachments[0]["Content"], "aGVsbG8gYXR0YWNobWVudA==");
        assert!(attachments[0]["ContentID"].is_null());
        assert_eq!(attachments[1]["Name"], "logo");
        // The bare id is prefixed with `cid:` — Postmark's own inline-rendering rule.
        assert_eq!(attachments[1]["ContentID"], "cid:logo");
    }

    #[tokio::test]
    async fn multiple_recipients_are_comma_joined_not_an_array() {
        let (base_url, captured) =
            spawn_fake_postmark(StatusCode::OK, serde_json::json!({"ErrorCode": 0})).await;
        let adapter = PostmarkAdapter::builder("pm-test-token")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("a@example.com")
            .to("b@example.com")
            .subject("Hi")
            .text("hello");

        adapter.deliver(&email).await.unwrap();

        let (_headers, body) = captured.lock().unwrap().take().unwrap();
        assert_eq!(body["To"], "a@example.com, b@example.com");
    }

    #[tokio::test]
    async fn deliver_omits_cc_and_bcc_when_absent() {
        let (base_url, captured) =
            spawn_fake_postmark(StatusCode::OK, serde_json::json!({"ErrorCode": 0})).await;
        let adapter = PostmarkAdapter::builder("pm-test-token")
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
        assert!(body.get("Cc").is_none());
        assert!(body.get("Bcc").is_none());
    }
}
