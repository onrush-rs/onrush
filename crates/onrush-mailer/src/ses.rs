//! The first-party AWS SES (Simple Email Service) HTTP adapter, behind the `ses`
//! feature.
//!
//! Like [`ResendAdapter`](crate::ResendAdapter), [`PostmarkAdapter`](crate::PostmarkAdapter),
//! and [`SendGridAdapter`](crate::SendGridAdapter), [`SesAdapter`] sends over plain
//! HTTPS instead of SMTP. It's the odd one out among the four: SES's `SendEmail`
//! v2 API doesn't take a bearer/server token — it needs every request signed with
//! [AWS Signature Version 4](https://docs.aws.amazon.com/general/latest/gr/signature-version-4.html),
//! a materially larger auth surface than the other three adapters share (see
//! [`crate::sigv4`], hand-rolled on this crate's existing `hmac`/`sha2` deps and
//! verified against AWS's own published test vectors).
//!
//! Rather than mapping [`Email`]'s fields onto SES's `Content.Simple` JSON shape
//! (which has no attachment support), this adapter always sends
//! [`Email::to_rfc822`] as SES's `Content.Raw` — the same rendering
//! [`SmtpAdapter`](crate::SmtpAdapter) already sends over SMTP, already handling
//! multipart bodies and attachments, so there's no second body-mapping
//! implementation to keep in sync with `to_rfc822`'s own MIME rendering. An
//! explicit `Destination` still travels alongside the raw message — `Bcc` doesn't
//! appear in the raw headers (by design, so a copy of the message never *shows*
//! the blind recipients — see [`Email::to_rfc822`]'s docs), so SES needs the
//! `Destination.BccAddresses` list to actually deliver to them.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use serde::Serialize;

use onrush_core::{Context, Error, Result};

use crate::email::{Email, Mailbox};
use crate::mailer::MailerAdapter;
use crate::sigv4;

/// Matches [`ResendAdapter`](crate::ResendAdapter)'s default — see its module docs
/// for the reasoning (mirrors `onrush-auth`'s OAuth client timeout).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// SigV4's service name for SES.
const SERVICE: &str = "ses";

/// Configures a [`SesAdapter`]. Start from [`SesAdapter::builder`].
#[derive(Clone)]
pub struct SesBuilder {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
    region: String,
    base_url: Option<String>,
    timeout: Duration,
}

impl fmt::Debug for SesBuilder {
    /// Deliberately hand-written so the secret key (and any session token) never
    /// lands in a log line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SesBuilder")
            .field("access_key", &self.access_key)
            .field("secret_key", &"***")
            .field("session_token", &self.session_token.as_ref().map(|_| "***"))
            .field("region", &self.region)
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl SesBuilder {
    /// A temporary-credentials session token (from AWS STS `AssumeRole` or an
    /// instance/task role), sent as `X-Amz-Security-Token` and folded into the
    /// signature. Long-lived IAM user credentials (the common case) don't need
    /// this.
    ///
    /// Captured once, at [`build`](SesBuilder::build) time — never refreshed.
    /// Temporary credentials typically expire hourly; rebuild the adapter with a
    /// fresh token each time you rotate one in, rather than holding it for the
    /// process's lifetime the way a long-lived-credential adapter can be.
    pub fn session_token(mut self, session_token: impl Into<String>) -> Self {
        self.session_token = Some(session_token.into());
        self
    }

    /// Override the API base URL — mainly for tests. The default is derived from
    /// `region` (`https://email.{region}.amazonaws.com`), which is right for real
    /// SES; this is only for pointing at a fake server.
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Override the HTTP request timeout (default 20s).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Build the adapter's `reqwest` client. Built once and cloned per delivery,
    /// like [`ResendAdapter`](crate::ResendAdapter)'s — see its docs for why.
    pub fn build(self) -> Result<SesAdapter> {
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|e| Error::internal(format!("could not build the SES HTTP client: {e}")))?;
        let base_url = self
            .base_url
            .unwrap_or_else(|| format!("https://email.{}.amazonaws.com", self.region));
        Ok(SesAdapter {
            access_key: self.access_key,
            secret_key: self.secret_key,
            session_token: self.session_token,
            region: self.region,
            base_url,
            client,
        })
    }
}

/// Delivers mail via [AWS SES](https://aws.amazon.com/ses/)'s HTTP API
/// (`POST /v2/email/outbound-emails`), signing every request with AWS Signature
/// Version 4.
///
/// ```no_run
/// # use onrush_mailer::{Email, Mailer, SesAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let ses = SesAdapter::builder("AKIA...", "secret...", "us-east-1").build()?;
/// let mailer = Mailer::new(ses).with_default_from(("My App", "no-reply@example.com"));
/// mailer
///     .deliver(Email::new().to("user@example.com").subject("Hi").text("Hello!"))
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// # Provider-specific behaviour
///
/// - **`to`/`cc`/`bcc` are all required, not just `to`** — unlike Resend/Postmark/
///   SendGrid, an [`Email`] validates fine with recipients only in `cc`/`bcc`, and
///   SES accepts it too (its `Destination` doesn't require `ToAddresses`).
/// - **The message is sent as SES's `Content.Raw`**, the exact bytes
///   [`Email::to_rfc822`] renders — so anything `to_rfc822` supports (attachments,
///   inline images, multipart alternative) SES sends unchanged; there's no
///   separate, attachment-blind JSON body mapping to fall out of sync with it.
/// - **Auth is AWS Signature Version 4**, not a bearer/server token — every
///   request carries a computed `Authorization` header, `X-Amz-Date`, and (with
///   temporary credentials) `X-Amz-Security-Token`; see `crate::sigv4`.
/// - **The base URL is region-scoped** (`https://email.{region}.amazonaws.com`) —
///   sending mail through the wrong region's endpoint is a common SES gotcha
///   (verified identities and sending limits are per-region), so double check
///   `region` matches where the sending identity was verified.
///
/// Cloning is cheap (the inner `reqwest::Client` is internally `Arc`'d), so a
/// `SesAdapter` behaves like the other adapters when held in a
/// [`Mailer`](crate::Mailer).
#[derive(Clone)]
pub struct SesAdapter {
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
    region: String,
    base_url: String,
    client: reqwest::Client,
}

impl SesAdapter {
    /// Start configuring an adapter with an IAM access key/secret key pair and the
    /// AWS region to send through. Chain
    /// [`session_token`](SesBuilder::session_token) for temporary credentials,
    /// [`base_url`](SesBuilder::base_url) / [`timeout`](SesBuilder::timeout), then
    /// [`build`](SesBuilder::build).
    pub fn builder(
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
        region: impl Into<String>,
    ) -> SesBuilder {
        SesBuilder {
            access_key: access_key.into(),
            secret_key: secret_key.into(),
            session_token: None,
            region: region.into(),
            base_url: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Shorthand for `SesAdapter::builder(access_key, secret_key, region).build()`
    /// — the defaults are right for the common case.
    pub fn new(
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
        region: impl Into<String>,
    ) -> Result<Self> {
        SesAdapter::builder(access_key, secret_key, region).build()
    }
}

#[async_trait]
impl MailerAdapter for SesAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        email.validate()?;
        let body = build_request(email)?;
        let body_bytes = serde_json::to_vec(&body)
            .map_err(|e| Error::internal(format!("ses: could not encode the request body: {e}")))?;

        let url = format!("{}/v2/email/outbound-emails", self.base_url);
        let signed = sigv4::sign(&sigv4::SignRequest {
            method: "POST",
            url: &url,
            body: &body_bytes,
            access_key: &self.access_key,
            secret_key: &self.secret_key,
            session_token: self.session_token.as_deref(),
            region: &self.region,
            service: SERVICE,
        })?;

        let mut request = self
            .client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Amz-Date", &signed.amz_date)
            .header("Authorization", &signed.authorization);
        if let Some(token) = &self.session_token {
            request = request.header("X-Amz-Security-Token", token);
        }

        let resp = request
            .body(body_bytes)
            .send()
            .await
            .context("ses: send failed")?;

        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(Error::internal(format!(
            "ses: provider rejected the message ({status}): {text}"
        )))
    }

    fn name(&self) -> &'static str {
        "ses"
    }
}

#[derive(Debug, Serialize)]
struct SesDestination {
    #[serde(rename = "ToAddresses", skip_serializing_if = "Vec::is_empty")]
    to: Vec<String>,
    #[serde(rename = "CcAddresses", skip_serializing_if = "Vec::is_empty")]
    cc: Vec<String>,
    #[serde(rename = "BccAddresses", skip_serializing_if = "Vec::is_empty")]
    bcc: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SesRawContent {
    #[serde(rename = "Data")]
    data: String,
}

#[derive(Debug, Serialize)]
struct SesContent {
    #[serde(rename = "Raw")]
    raw: SesRawContent,
}

#[derive(Debug, Serialize)]
struct SesRequest {
    #[serde(rename = "FromEmailAddress")]
    from_email_address: String,
    #[serde(rename = "Destination")]
    destination: SesDestination,
    #[serde(rename = "Content")]
    content: SesContent,
}

/// Map [`Email`] onto SES `SendEmail`'s `POST /v2/email/outbound-emails` JSON
/// body. `Mailer::deliver` has already validated `email` has a sender and at least
/// one recipient before an adapter is called, but `deliver` can also be reached
/// directly (bypassing `Mailer`), so this still checks `from` defensively rather
/// than assuming it.
fn build_request(email: &Email) -> Result<SesRequest> {
    let from = email
        .from
        .as_ref()
        .ok_or_else(|| Error::internal("ses: email has no sender"))?
        .to_string();

    Ok(SesRequest {
        from_email_address: from,
        destination: SesDestination {
            to: mailboxes(&email.to),
            cc: mailboxes(&email.cc),
            bcc: mailboxes(&email.bcc),
        },
        content: SesContent {
            raw: SesRawContent {
                data: base64::engine::general_purpose::STANDARD.encode(email.to_rfc822()),
            },
        },
    })
}

fn mailboxes(mailboxes: &[Mailbox]) -> Vec<String> {
    mailboxes.iter().map(Mailbox::to_string).collect()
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
    async fn builder_constructs_with_a_region_derived_base_url() {
        let adapter = SesAdapter::builder("AKIATEST", "secret", "eu-west-1")
            .build()
            .unwrap();
        assert_eq!(adapter.name(), "ses");
        assert_eq!(adapter.base_url, "https://email.eu-west-1.amazonaws.com");
    }

    #[test]
    fn debug_redacts_the_secret_key_and_session_token() {
        let dbg = format!(
            "{:?}",
            SesAdapter::builder("AKIATEST", "super-secret-key", "us-east-1")
                .session_token("super-secret-token")
        );
        assert!(
            !dbg.contains("super-secret-key"),
            "secret key leaked: {dbg}"
        );
        assert!(
            !dbg.contains("super-secret-token"),
            "session token leaked: {dbg}"
        );
        assert!(
            dbg.contains("AKIATEST"),
            "access key (not secret) should be visible: {dbg}"
        );
        assert!(dbg.contains("***"));
    }

    #[test]
    fn missing_from_is_rejected_before_the_request() {
        let email = Email::new().to("user@example.com").subject("Hi").text("hi");
        let err = build_request(&email).unwrap_err();
        assert!(format!("{err}").contains("no sender"), "got: {err}");
    }

    #[test]
    fn build_request_carries_the_raw_rfc822_message_base64_encoded() {
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");
        let req = build_request(&email).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&req.content.raw.data)
            .unwrap();
        let decoded = String::from_utf8(decoded).unwrap();
        // Not a byte-for-byte comparison against a second `email.to_rfc822()` call
        // — it mints a fresh `Message-ID` every render, by design, so two calls
        // are never equal. Assert on the RFC 5322 shape instead.
        assert!(decoded.starts_with("Date: "));
        assert!(decoded.contains("From: no-reply@example.com"));
        assert!(decoded.contains("To: user@example.com"));
        assert!(decoded.contains("Subject: Hi"));
        assert!(decoded.contains("\r\n\r\nhello\r\n"));
    }

    type Captured = Arc<Mutex<Option<(HeaderMap, Vec<u8>)>>>;

    /// A tiny real HTTP server (a bound TCP socket, not a mock crate — none exists
    /// in this workspace) standing in for
    /// `POST https://email.<region>.amazonaws.com/v2/email/outbound-emails`,
    /// returning `status` with `response_body` and capturing the request's raw
    /// headers + body bytes (raw, not `Json<Value>`, so the captured body is
    /// exactly what was signed — reparsing through axum's JSON extractor could
    /// mask a byte-for-byte body/signature mismatch bug).
    async fn spawn_fake_ses(status: StatusCode, response_body: Value) -> (String, Captured) {
        let captured: Captured = Arc::new(Mutex::new(None));

        async fn handler(
            State((status, response_body, captured)): State<(StatusCode, Value, Captured)>,
            headers: HeaderMap,
            body: axum::body::Bytes,
        ) -> impl IntoResponse {
            *captured.lock().unwrap() = Some((headers, body.to_vec()));
            (status, Json(response_body))
        }

        let router = Router::new()
            .route("/v2/email/outbound-emails", post(handler))
            .with_state((status, response_body, captured.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{addr}"), captured)
    }

    /// Independently reconstruct the canonical request/signature from what was
    /// actually captured on the wire (not from what `deliver()` *intended* to
    /// send) and assert it matches the `Authorization` header's `Signature=`.
    /// This closes a real gap the AWS "get-vanilla" vector in `sigv4.rs` can't:
    /// that vector only exercises a GET with no body, no `content-type`, and no
    /// security token — never this adapter's actual POST-with-body shape, and
    /// `spawn_fake_ses` never validates signatures itself. A future refactor of
    /// `sign()`'s real request construction (header order, host derivation,
    /// payload hashing) that silently breaks real AWS sends would still pass
    /// every other test here, but fails this one.
    ///
    /// Also asserts the signed-header list is genuinely ascending-alphabetical
    /// (not just self-consistently reused in whatever order it happened to come
    /// in) — SigV4 requires this and AWS rejects a canonical request that gets
    /// it wrong.
    fn assert_signature_reverifies(
        headers: &HeaderMap,
        body: &[u8],
        base_url: &str,
        access_key: &str,
        secret_key: &str,
        region: &str,
    ) {
        let authz = headers.get("authorization").unwrap().to_str().unwrap();
        assert!(authz.starts_with(&format!("AWS4-HMAC-SHA256 Credential={access_key}/")));

        let signed_headers_str = authz
            .split("SignedHeaders=")
            .nth(1)
            .and_then(|s| s.split(',').next())
            .expect("Authorization header carries a SignedHeaders= field")
            .trim();
        let expected_signature = authz
            .split("Signature=")
            .nth(1)
            .expect("Authorization header carries a Signature= field")
            .trim();

        let names: Vec<&str> = signed_headers_str.split(';').collect();
        let mut sorted_names = names.clone();
        sorted_names.sort_unstable();
        assert_eq!(
            names, sorted_names,
            "signed headers must be ascending-alphabetical; AWS rejects anything else"
        );

        let amz_date = headers.get("x-amz-date").unwrap().to_str().unwrap();
        let date8 = &amz_date[..8];

        let mut canonical_headers = String::new();
        for name in &names {
            let value = headers.get(*name).unwrap().to_str().unwrap();
            canonical_headers.push_str(&format!("{name}:{value}\n"));
        }

        let url = reqwest::Url::parse(&format!("{base_url}/v2/email/outbound-emails")).unwrap();
        let payload_hash = crate::sigv4::hex_sha256(body);
        let creq = crate::sigv4::canonical_request(
            "POST",
            url.path(),
            "",
            &canonical_headers,
            signed_headers_str,
            &payload_hash,
        );
        let credential_scope = format!("{date8}/{region}/ses/aws4_request");
        let sts = crate::sigv4::string_to_sign(amz_date, &credential_scope, &creq);
        let key = crate::sigv4::signing_key(secret_key, date8, region, "ses");
        let recomputed_signature = crate::sigv4::signature(&key, &sts);

        assert_eq!(
            recomputed_signature, expected_signature,
            "the Authorization header's signature doesn't match an independent \
             reconstruction from the actual captured headers/body — sign()'s real \
             request construction has diverged from what it claims to have signed"
        );
    }

    #[tokio::test]
    async fn deliver_posts_a_signed_request_the_server_accepts() {
        let (base_url, captured) = spawn_fake_ses(StatusCode::OK, serde_json::json!({})).await;
        let adapter = SesAdapter::builder("AKIATEST", "test-secret-key", "us-east-1")
            .base_url(base_url.clone())
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .cc("cc@example.com")
            .subject("Hi")
            .text("hello");

        adapter.deliver(&email).await.unwrap();

        let (headers, body_bytes) = captured.lock().unwrap().take().unwrap();
        let authz = headers.get("authorization").unwrap().to_str().unwrap();
        assert!(authz.starts_with("AWS4-HMAC-SHA256 Credential=AKIATEST/"));
        assert!(authz.contains("/us-east-1/ses/aws4_request,"));
        assert!(headers.get("x-amz-date").is_some());
        assert!(headers.get("x-amz-security-token").is_none());
        assert_signature_reverifies(
            &headers,
            &body_bytes,
            &base_url,
            "AKIATEST",
            "test-secret-key",
            "us-east-1",
        );

        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body["FromEmailAddress"], "no-reply@example.com");
        assert_eq!(
            body["Destination"]["ToAddresses"],
            serde_json::json!(["user@example.com"])
        );
        assert_eq!(
            body["Destination"]["CcAddresses"],
            serde_json::json!(["cc@example.com"])
        );
        assert!(body["Destination"].get("BccAddresses").is_none());
        let raw = base64::engine::general_purpose::STANDARD
            .decode(body["Content"]["Raw"]["Data"].as_str().unwrap())
            .unwrap();
        assert!(String::from_utf8(raw).unwrap().contains("Subject: Hi"));
    }

    #[tokio::test]
    async fn deliver_sends_the_session_token_header_when_configured() {
        let (base_url, captured) = spawn_fake_ses(StatusCode::OK, serde_json::json!({})).await;
        let adapter = SesAdapter::builder("AKIATEST", "test-secret-key", "us-east-1")
            .session_token("temp-session-token")
            .base_url(base_url.clone())
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");

        adapter.deliver(&email).await.unwrap();

        let (headers, body_bytes) = captured.lock().unwrap().take().unwrap();
        assert_eq!(
            headers.get("x-amz-security-token").unwrap(),
            "temp-session-token"
        );
        // The token isn't just present — it must actually be folded into the
        // signature (a 4th signed header), not sent alongside an unrelated one.
        assert_signature_reverifies(
            &headers,
            &body_bytes,
            &base_url,
            "AKIATEST",
            "test-secret-key",
            "us-east-1",
        );
    }

    #[tokio::test]
    async fn deliver_maps_a_non_2xx_response_to_an_error_with_the_provider_message() {
        let (base_url, _captured) = spawn_fake_ses(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"message": "Email address is not verified.", "__type": "MessageRejected"}),
        )
        .await;
        let adapter = SesAdapter::builder("AKIATEST", "test-secret-key", "us-east-1")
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
            format!("{err}").contains("Email address is not verified."),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn deliver_surfaces_a_connection_error() {
        // Port 2 on loopback refuses immediately (no hang), exercising the error path
        // and our message mapping without needing a real server.
        let adapter = SesAdapter::builder("AKIATEST", "test-secret-key", "us-east-1")
            .base_url("http://127.0.0.1:2")
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");

        let err = adapter.deliver(&email).await.unwrap_err();
        assert!(format!("{err}").contains("ses: send failed"), "got: {err}");
    }

    #[tokio::test]
    async fn deliver_accepts_recipients_only_in_cc_unlike_the_other_three_adapters() {
        let (base_url, captured) = spawn_fake_ses(StatusCode::OK, serde_json::json!({})).await;
        let adapter = SesAdapter::builder("AKIATEST", "test-secret-key", "us-east-1")
            .base_url(base_url)
            .build()
            .unwrap();
        let email = Email::new()
            .from("no-reply@example.com")
            .cc("cc-only@example.com")
            .subject("Hi")
            .text("hello");

        adapter.deliver(&email).await.unwrap();

        let (_headers, body_bytes) = captured.lock().unwrap().take().unwrap();
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert!(body["Destination"].get("ToAddresses").is_none());
        assert_eq!(
            body["Destination"]["CcAddresses"],
            serde_json::json!(["cc-only@example.com"])
        );
    }
}
