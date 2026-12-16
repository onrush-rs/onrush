//! The first-party SMTP transport, behind the `smtp` feature.
//!
//! [`SmtpAdapter`] wraps a [`lettre`] async SMTP client (over rustls) and plugs into
//! the same [`MailerAdapter`] seam as every other transport. It reuses our own
//! [`Email::to_rfc822`] renderer and sends the raw message via lettre's `send_raw`,
//! so a message goes out byte-for-byte the same whether it's delivered over SMTP or
//! piped to `sendmail` — and `Bcc` stays on the envelope, never in the headers.

use std::fmt;

use async_trait::async_trait;
use lettre::address::Envelope;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

use onrush_core::{Context, Result};

use crate::email::Email;
use crate::mailer::MailerAdapter;

/// How the connection to the SMTP server is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TlsMode {
    /// TLS from the first byte (SMTPS, conventionally port 465).
    Implicit,
    /// Upgrade a plaintext connection with `STARTTLS` (submission, conventionally port 587).
    StartTls,
    /// No encryption at all. Only sane for `localhost` / a trusted relay in dev.
    None,
}

/// Configures an [`SmtpAdapter`]. Start from [`SmtpAdapter::builder`].
#[derive(Clone)]
pub struct SmtpBuilder {
    host: String,
    port: Option<u16>,
    tls: TlsMode,
    credentials: Option<(String, String)>,
}

impl fmt::Debug for SmtpBuilder {
    /// Deliberately hand-written so the SMTP password never lands in a log line:
    /// the username is shown (it aids debugging and isn't a secret), the password
    /// is redacted to `***`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let credentials = self
            .credentials
            .as_ref()
            .map(|(user, _)| (user.as_str(), "***"));
        f.debug_struct("SmtpBuilder")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("credentials", &credentials)
            .finish()
    }
}

impl SmtpBuilder {
    /// Override the port. Each TLS mode already implies the conventional port
    /// (465 implicit, 587 STARTTLS, 25 plaintext); set this only if your server differs.
    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Authenticate with a username and password (`AUTH PLAIN`/`LOGIN`, negotiated by lettre).
    pub fn credentials(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.credentials = Some((username.into(), password.into()));
        self
    }

    /// Use implicit TLS (SMTPS, port 465). This is the default.
    pub fn implicit_tls(mut self) -> Self {
        self.tls = TlsMode::Implicit;
        self
    }

    /// Use `STARTTLS` (submission, port 587).
    pub fn starttls(mut self) -> Self {
        self.tls = TlsMode::StartTls;
        self
    }

    /// Disable TLS entirely. **Plaintext** — only for `localhost` or a trusted relay.
    pub fn without_tls(mut self) -> Self {
        self.tls = TlsMode::None;
        self
    }

    /// Build the adapter, establishing the rustls TLS parameters (but not yet
    /// connecting — lettre's pool connects lazily on the first send).
    pub fn build(self) -> Result<SmtpAdapter> {
        let mut transport = match self.tls {
            TlsMode::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(&self.host)
                .with_context(|| format!("smtp: TLS setup for {}", self.host))?,
            TlsMode::StartTls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&self.host)
                    .with_context(|| format!("smtp: STARTTLS setup for {}", self.host))?
            }
            TlsMode::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&self.host),
        };

        if let Some(port) = self.port {
            transport = transport.port(port);
        }
        if let Some((username, password)) = self.credentials {
            transport = transport.credentials(Credentials::new(username, password));
        }

        Ok(SmtpAdapter {
            transport: transport.build(),
        })
    }
}

/// Delivers mail over SMTP via a pooled, async, rustls-secured [`lettre`] transport.
///
/// ```no_run
/// # use onrush_mailer::{Email, Mailer, SmtpAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let smtp = SmtpAdapter::builder("smtp.example.com")
///     .starttls()                       // submission on port 587
///     .credentials("apikey", "s3cret")
///     .build()?;
///
/// let mailer = Mailer::new(smtp).with_default_from(("My App", "no-reply@example.com"));
/// mailer
///     .deliver(Email::new().to("user@example.com").subject("Hi").text("Hello!"))
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// Cloning is cheap — lettre's transport is internally reference-counted and shares
/// the connection pool — so an `SmtpAdapter` behaves like the other adapters when
/// held in a [`Mailer`](crate::Mailer).
#[derive(Clone)]
pub struct SmtpAdapter {
    transport: AsyncSmtpTransport<Tokio1Executor>,
}

impl SmtpAdapter {
    /// Start configuring a transport to `host`. Defaults to implicit TLS (SMTPS,
    /// port 465); chain [`starttls`](SmtpBuilder::starttls),
    /// [`port`](SmtpBuilder::port), [`credentials`](SmtpBuilder::credentials), then
    /// [`build`](SmtpBuilder::build).
    pub fn builder(host: impl Into<String>) -> SmtpBuilder {
        SmtpBuilder {
            host: host.into(),
            port: None,
            tls: TlsMode::Implicit,
            credentials: None,
        }
    }

    /// Shorthand for an implicit-TLS relay (SMTPS, port 465) with no auth.
    pub fn relay(host: impl Into<String>) -> Result<Self> {
        SmtpAdapter::builder(host).build()
    }

    /// Shorthand for a `STARTTLS` submission relay (port 587) with no auth.
    pub fn starttls(host: impl Into<String>) -> Result<Self> {
        SmtpAdapter::builder(host).starttls().build()
    }
}

#[async_trait]
impl MailerAdapter for SmtpAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        let envelope = build_envelope(email)?;
        let raw = email.to_rfc822();
        self.transport
            .send_raw(&envelope, raw.as_bytes())
            .await
            .context("smtp: send failed")?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "smtp"
    }
}

/// The SMTP envelope: the sender and *every* recipient (`to` + `cc` + `bcc`). The
/// `Bcc` addresses ride here — never in the rendered headers — which is exactly how
/// blind copies are supposed to work.
fn build_envelope(email: &Email) -> Result<Envelope> {
    let from = match &email.from {
        Some(mailbox) => Some(parse_address(&mailbox.address)?),
        None => None,
    };
    let recipients = email.recipients();
    let mut to = Vec::with_capacity(recipients.len());
    for recipient in recipients {
        to.push(parse_address(&recipient.address)?);
    }
    Envelope::new(from, to).context("smtp: invalid envelope")
}

fn parse_address(address: &str) -> Result<Address> {
    address
        .parse::<Address>()
        .with_context(|| format!("smtp: invalid address {address:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Runs inside a runtime: lettre's pooled transport is meant to live for the
    // app's lifetime (built under `#[tokio::main]`), and its pool panics if dropped
    // with no runtime active — which is the only thing a bare `#[test]` would do here.
    #[tokio::test]
    async fn builder_constructs_each_tls_mode() {
        assert_eq!(
            SmtpAdapter::builder("smtp.example.com")
                .build()
                .unwrap()
                .name(),
            "smtp"
        );
        assert!(
            SmtpAdapter::builder("smtp.example.com")
                .starttls()
                .credentials("user", "pass")
                .port(2525)
                .build()
                .is_ok()
        );
        assert!(
            SmtpAdapter::builder("localhost")
                .without_tls()
                .build()
                .is_ok()
        );
    }

    #[test]
    fn envelope_includes_to_cc_and_bcc() {
        let email = Email::new()
            .from(("App", "app@example.com"))
            .to("to@example.com")
            .cc("cc@example.com")
            .bcc("bcc@example.com");
        let envelope = build_envelope(&email).unwrap();

        // Sender is the bare from address; all three recipient kinds are in the envelope.
        assert_eq!(envelope.from().unwrap().to_string(), "app@example.com");
        let recipients: Vec<String> = envelope.to().iter().map(ToString::to_string).collect();
        assert_eq!(
            recipients,
            ["to@example.com", "cc@example.com", "bcc@example.com"]
        );
    }

    #[test]
    fn envelope_rejects_a_malformed_address() {
        let email = Email::new().from("app@example.com").to("not-an-address");
        let err = build_envelope(&email).unwrap_err();
        assert!(format!("{err}").contains("invalid address"), "got: {err}");
    }

    #[tokio::test]
    async fn deliver_surfaces_a_connection_error() {
        // Port 2 on loopback refuses immediately (no hang), exercising the error path
        // and our message mapping without needing a real server.
        let adapter = SmtpAdapter::builder("127.0.0.1")
            .without_tls()
            .port(2)
            .build()
            .unwrap();
        let email = Email::new()
            .from("app@example.com")
            .to("user@example.com")
            .subject("Hi")
            .text("hello");
        let err = adapter.deliver(&email).await.unwrap_err();
        assert!(format!("{err}").contains("smtp: send failed"), "got: {err}");
    }

    #[test]
    fn debug_redacts_the_password() {
        let dbg = format!(
            "{:?}",
            SmtpAdapter::builder("smtp.example.com").credentials("api-user", "s3cret-pw")
        );
        // The username is fine to surface; the password must never appear.
        assert!(
            dbg.contains("api-user"),
            "username should be visible: {dbg}"
        );
        assert!(
            !dbg.contains("s3cret-pw"),
            "password leaked in Debug: {dbg}"
        );
    }
}
