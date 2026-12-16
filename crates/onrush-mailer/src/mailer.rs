//! The adapter seam: the [`MailerAdapter`] trait every transport implements, and
//! the [`Mailer`] handle an app holds and calls.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use onrush_core::Result;

use crate::email::{Email, Mailbox};

/// A transport: the one thing every backend (logger, in-memory, sendmail, SMTP, a
/// provider's HTTP API, …) must do — take a fully-formed [`Email`] and deliver it.
///
/// This is the extension point. To wire rush up to a service it doesn't ship an
/// adapter for, implement this trait and hand it to [`Mailer::new`]:
///
/// ```
/// use onrush_mailer::{async_trait, Email, MailerAdapter};
/// use onrush_core::Result;
///
/// struct MyProvider { api_key: String }
///
/// #[async_trait]
/// impl MailerAdapter for MyProvider {
///     async fn deliver(&self, email: &Email) -> Result<()> {
///         // POST email.to_rfc822() (or email's fields) to the provider's API,
///         // using self.api_key for auth. Return Err(Error::internal(..)) on failure.
///         let _ = (&self.api_key, email.to_rfc822());
///         Ok(())
///     }
///     fn name(&self) -> &'static str { "my-provider" }
/// }
/// ```
///
/// Adapters are shared across tasks (`Send + Sync`) and held behind an `Arc`, so
/// `deliver` takes `&self`; keep per-send state in the [`Email`], not the adapter.
#[async_trait]
pub trait MailerAdapter: Send + Sync + 'static {
    /// Deliver `email`. Return an error if the transport rejects or fails to send
    /// it; the [`Mailer`] has already validated that it has a sender and recipients.
    async fn deliver(&self, email: &Email) -> Result<()>;

    /// A short identifier for logs and tests (e.g. `"sendmail"`). Defaults to
    /// `"mailer"`.
    fn name(&self) -> &'static str {
        "mailer"
    }
}

/// The handle your application holds and clones. It wraps an adapter, optionally
/// supplies a default `from`, and validates every message before handing it off.
///
/// `Mailer` is cheap to clone (an `Arc` bump) — keep one in your app state (or as
/// an axum `Extension`) and clone it into handlers / jobs / live views.
///
/// ```
/// # use onrush_mailer::{Email, Mailer, LoggerAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let mailer = Mailer::new(LoggerAdapter::new())
///     .with_default_from(("My App", "no-reply@example.com"));
///
/// mailer
///     .deliver(Email::new().to("user@example.com").subject("Hi").text("Hello!"))
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Mailer {
    adapter: Arc<dyn MailerAdapter>,
    default_from: Option<Mailbox>,
}

impl Mailer {
    /// Build a mailer over `adapter`.
    pub fn new(adapter: impl MailerAdapter) -> Self {
        Mailer {
            adapter: Arc::new(adapter),
            default_from: None,
        }
    }

    /// Build a mailer over an already-`Arc`'d adapter (useful when the same adapter
    /// instance — e.g. a test [`MemoryAdapter`](crate::MemoryAdapter) — is shared).
    pub fn from_arc(adapter: Arc<dyn MailerAdapter>) -> Self {
        Mailer {
            adapter,
            default_from: None,
        }
    }

    /// Set the sender used for any email that doesn't specify its own `from`.
    pub fn with_default_from(mut self, from: impl Into<Mailbox>) -> Self {
        self.default_from = Some(from.into());
        self
    }

    /// A copy of this mailer that delivers through `adapter`. The default sender stays. Use it
    /// in a test double that keeps the configuration of the app:
    /// `Config::manage_override_with(|app: Option<&Mailer>| …)`.
    pub fn with_adapter(&self, adapter: impl MailerAdapter) -> Self {
        Mailer {
            adapter: Arc::new(adapter),
            default_from: self.default_from.clone(),
        }
    }

    /// The configured default sender, if any.
    pub fn default_from(&self) -> Option<&Mailbox> {
        self.default_from.as_ref()
    }

    /// The underlying adapter's [`name`](MailerAdapter::name).
    pub fn adapter_name(&self) -> &'static str {
        self.adapter.name()
    }

    /// Fill in the default `from` (if the email has none), validate, and deliver.
    ///
    /// Returns the adapter's error on transport failure, or
    /// [`Error::Internal`](onrush_core::Error::Internal) if the message has no sender
    /// or no recipients.
    pub async fn deliver(&self, email: Email) -> Result<()> {
        let mut email = email;
        if email.from.is_none()
            && let Some(default) = &self.default_from
        {
            email.from = Some(default.clone());
        }
        email.validate()?;
        self.adapter.deliver(&email).await
    }
}

impl fmt::Debug for Mailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mailer")
            .field("adapter", &self.adapter.name())
            .field("default_from", &self.default_from)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryAdapter;

    #[tokio::test]
    async fn applies_default_from_when_missing() {
        let mem = MemoryAdapter::new();
        let mailer = Mailer::new(mem.clone()).with_default_from(("App", "app@x.com"));

        mailer
            .deliver(Email::new().to("user@x.com").subject("Hi").text("yo"))
            .await
            .unwrap();

        let sent = mem.last().unwrap();
        assert_eq!(sent.from.unwrap().address, "app@x.com");
    }

    #[tokio::test]
    async fn explicit_from_wins_over_default() {
        let mem = MemoryAdapter::new();
        let mailer = Mailer::new(mem.clone()).with_default_from(("App", "app@x.com"));

        mailer
            .deliver(
                Email::new()
                    .from("override@x.com")
                    .to("user@x.com")
                    .subject("Hi")
                    .text("yo"),
            )
            .await
            .unwrap();

        assert_eq!(mem.last().unwrap().from.unwrap().address, "override@x.com");
    }

    #[tokio::test]
    async fn with_adapter_swaps_the_transport_and_keeps_the_default_from() {
        let app_side = MemoryAdapter::new();
        let app = Mailer::new(app_side.clone()).with_default_from(("App", "app@x.com"));
        let double = MemoryAdapter::new();
        let test_mailer = app.with_adapter(double.clone());

        test_mailer
            .deliver(Email::new().to("user@x.com").subject("Hi").text("yo"))
            .await
            .unwrap();

        assert!(app_side.is_empty(), "the old adapter is not used");
        assert_eq!(double.last().unwrap().from.unwrap().address, "app@x.com");
    }

    #[tokio::test]
    async fn a_mailer_without_default_from_names_the_override_trap() {
        // R3-16: `Config::manage_override(Mailer::new(..))` drops the default_from of the
        // app, so a job failed later with a bare "no sender". The error now says why.
        let mailer = Mailer::new(MemoryAdapter::new());
        let err = mailer
            .deliver(Email::new().to("user@x.com").subject("Hi").text("yo"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("default_from"), "{err}");
        assert!(err.contains("manage_override"), "{err}");
        assert!(err.contains("with_adapter"), "{err}");
    }

    #[tokio::test]
    async fn missing_recipient_is_rejected_before_adapter() {
        let mem = MemoryAdapter::new();
        let mailer = Mailer::new(mem.clone()).with_default_from("app@x.com");

        let err = mailer
            .deliver(Email::new().subject("Hi").text("yo"))
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 500);
        assert!(
            mem.is_empty(),
            "adapter must not be called for an invalid email"
        );
    }

    #[test]
    fn debug_shows_adapter_name() {
        let mailer = Mailer::new(MemoryAdapter::new());
        assert!(format!("{mailer:?}").contains("memory"));
        assert_eq!(mailer.adapter_name(), "memory");
    }
}
