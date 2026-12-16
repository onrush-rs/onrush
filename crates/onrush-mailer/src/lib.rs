//! # onrush-mailer
//!
//! Email for rush, in the shape of Phoenix's [Swoosh](https://hexdocs.pm/swoosh):
//! compose a message with a small builder, then hand it to a **pluggable adapter**
//! that does the actual sending. The adapter is the whole point — swap the transport
//! (dev logger → real SMTP → a provider's HTTP API) without touching the code that
//! *builds* the mail.
//!
//! ```
//! use onrush_mailer::{Email, Mailer, LoggerAdapter};
//!
//! # async fn run() -> onrush_core::Result<()> {
//! // Pick a transport once, at boot. `LoggerAdapter` just logs — perfect for dev.
//! let mailer = Mailer::new(LoggerAdapter::new())
//!     .with_default_from(("My App", "no-reply@example.com"));
//!
//! // Build and send a message anywhere you hold the (cheaply-cloned) `Mailer`.
//! mailer
//!     .deliver(
//!         Email::new()
//!             .to("ada@example.com")
//!             .subject("Welcome!")
//!             .text("Thanks for signing up.")
//!             .html("<p>Thanks for signing up.</p>"),
//!     )
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## The pieces
//!
//! - [`Email`] / [`Mailbox`] — the message and its addresses, assembled with chained
//!   builder methods. [`Email::to_rfc822`] renders a CRLF MIME string that transports
//!   share (`Bcc` is kept out of the headers and carried on the envelope instead).
//! - [`MailerAdapter`] — the **seam**. One async method, `deliver`, that every backend
//!   implements. This is what you write to connect a service rush doesn't ship.
//! - [`Mailer`] — the handle an app holds: it wraps an adapter, fills in a default
//!   `from`, validates each message (sender + at least one recipient), and dispatches.
//!
//! ## Built-in adapters
//!
//! | Adapter | Use it for |
//! |---|---|
//! | [`LoggerAdapter`] | Development — logs what *would* be sent, sends nothing. |
//! | [`MemoryAdapter`] | Tests — captures sent mail so you can assert on it. |
//! | [`MailboxAdapter`] | Development — wraps *any* adapter, delivers through it, and retains the last N messages for the dev-mailbox pages ([`MailboxAdapter::routes`], default-on `mailbox` feature). |
//! | [`SendmailAdapter`] | A real, dependency-free delivery path via a local `sendmail`/MTA. |
#![cfg_attr(
    feature = "smtp",
    doc = " | [`SmtpAdapter`] | Production SMTP over rustls — **requires the `smtp` feature**. |"
)]
#![cfg_attr(
    not(feature = "smtp"),
    doc = " | `SmtpAdapter` | Production SMTP over rustls — **requires the `smtp` feature**. |"
)]
#![cfg_attr(
    feature = "resend",
    doc = " | [`ResendAdapter`] | Production HTTP delivery via [Resend](https://resend.com) — **requires the `resend` feature**. |"
)]
#![cfg_attr(
    not(feature = "resend"),
    doc = " | `ResendAdapter` | Production HTTP delivery via [Resend](https://resend.com) — **requires the `resend` feature**. |"
)]
#![cfg_attr(
    feature = "postmark",
    doc = " | [`PostmarkAdapter`] | Production HTTP delivery via [Postmark](https://postmarkapp.com) — **requires the `postmark` feature**. |"
)]
#![cfg_attr(
    not(feature = "postmark"),
    doc = " | `PostmarkAdapter` | Production HTTP delivery via [Postmark](https://postmarkapp.com) — **requires the `postmark` feature**. |"
)]
//!
//! ## The dev mailbox (the default-on `mailbox` feature)
//!
//! Phoenix developers get `/dev/mailbox`; so do you. Wrap the dev transport in a
//! [`MailboxAdapter`] and mount its pages — three lines in `build_app`:
//!
//! ```no_run
//! # #[cfg(feature = "mailbox")]
//! # fn demo(
//! #     mut router: axum::Router<onrush_web::AppState>,
//! #     in_dev: bool,
//! # ) -> axum::Router<onrush_web::AppState> {
//! use onrush_mailer::{LoggerAdapter, Mailer, MailboxAdapter};
//!
//! let mailbox = MailboxAdapter::new(LoggerAdapter::new());
//! let mailer = Mailer::new(mailbox.clone()).with_default_from("no-reply@example.com");
//! if in_dev { router = router.merge(mailbox.routes("/dev/mailbox")); }
//! # let _ = mailer;
//! # router
//! # }
//! ```
//!
//! The pages are dev-gated (a plain `404` anywhere else), list every sent email
//! newest-first, render text bodies escaped and HTML bodies inside a **sandboxed
//! `<iframe srcdoc>`**, and offer a clear action. See [`MailboxAdapter::routes`].
//! Builds that never serve HTTP can drop the page stack with
//! `default-features = false`; the retaining adapter itself remains available.
//!
//! ## SMTP (the `smtp` feature)
//!
//! The default build pulls in **no** network/TLS stack. Enable the `smtp` feature to
#![cfg_attr(
    feature = "smtp",
    doc = " get the first-party [`SmtpAdapter`] (built on [`lettre`](https://docs.rs/lettre)"
)]
#![cfg_attr(
    not(feature = "smtp"),
    doc = " get the first-party `SmtpAdapter` (built on [`lettre`](https://docs.rs/lettre)"
)]
//! over rustls):
//!
//! ```toml
//! onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer-smtp"] }
//! ```
//!
//! ```no_run
//! # #[cfg(feature = "smtp")]
//! # async fn run() -> onrush_core::Result<()> {
//! use onrush_mailer::{Mailer, SmtpAdapter};
//!
//! let smtp = SmtpAdapter::builder("smtp.example.com")
//!     .starttls()
//!     .credentials("apikey", "s3cret")
//!     .build()?;
//! let mailer = Mailer::new(smtp).with_default_from("no-reply@example.com");
//! # let _ = mailer;
//! # Ok(())
//! # }
//! ```
//!
//! Other hosted providers (SendGrid, SES, Postmark, Mailgun, …) can be reached over
#![cfg_attr(
    feature = "smtp",
    doc = " their SMTP endpoints with the same [`SmtpAdapter`], or via their HTTP APIs by"
)]
#![cfg_attr(
    not(feature = "smtp"),
    doc = " their SMTP endpoints with the same `SmtpAdapter`, or via their HTTP APIs by"
)]
//! implementing [`MailerAdapter`] yourself — see its docs for a copy-pasteable skeleton.
//! Resend and Postmark's HTTP APIs have first-party adapters (next sections).
//!
//! ## Resend (the `resend` feature)
//!
//! Most PaaS platforms block outbound port 587, turning SMTP into a deployment problem
//! rather than a preference. Enable the `resend` feature to get the first-party
#![cfg_attr(
    feature = "resend",
    doc = " [`ResendAdapter`], which sends over [Resend](https://resend.com)'s HTTPS API instead:"
)]
#![cfg_attr(
    not(feature = "resend"),
    doc = " `ResendAdapter`, which sends over [Resend](https://resend.com)'s HTTPS API instead:"
)]
//!
//! ```toml
//! onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer-resend"] }
//! ```
//!
//! ```no_run
//! # #[cfg(feature = "resend")]
//! # async fn run() -> onrush_core::Result<()> {
//! use onrush_mailer::{Mailer, ResendAdapter};
//!
//! let resend = ResendAdapter::builder("re_123...").build()?;
//! let mailer = Mailer::new(resend).with_default_from("no-reply@example.com");
//! # let _ = mailer;
//! # Ok(())
//! # }
//! ```
//!
//! Attachments (both file and inline) are sent as base64 in the request body; custom
//! headers ride along in Resend's `headers` field. The API key is never shown in
//! `Debug` output.
//!
//! ## Postmark (the `postmark` feature)
//!
//! A second first-party HTTP adapter — same motivation as `resend`, a different
//! provider:
//!
//! ```toml
//! onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer-postmark"] }
//! ```
//!
//! ```no_run
//! # #[cfg(feature = "postmark")]
//! # async fn run() -> onrush_core::Result<()> {
//! use onrush_mailer::{Mailer, PostmarkAdapter};
//!
//! let postmark = PostmarkAdapter::builder("server-token...").build()?;
//! let mailer = Mailer::new(postmark).with_default_from("no-reply@example.com");
//! # let _ = mailer;
//! # Ok(())
//! # }
//! ```
//!
//! Postmark's wire format differs from Resend's — recipients are comma-joined
//! strings rather than JSON arrays, custom headers are an array of `{Name, Value}`
//! pairs rather than a flat object, auth is a server-token header rather than a
#![cfg_attr(
    feature = "postmark",
    doc = " bearer token — see [`PostmarkAdapter`]'s docs for the full list. The server token"
)]
#![cfg_attr(
    not(feature = "postmark"),
    doc = " bearer token — see `PostmarkAdapter`'s docs for the full list. The server token"
)]
//! is never shown in `Debug` output.
//!
//! ## Connecting it to an app
//!
//! [`Mailer`] is `Clone` (an `Arc` inside), so wire it like any other shared service:
//! keep it in your own application state, or install it as an axum `Extension` and pull
//! it out with `Extension<Mailer>` in handlers, jobs, and live views. Choose the
//! adapter per environment — `MemoryAdapter` in tests, `LoggerAdapter` in dev, a real
//! transport in production — and the call sites never change.
//!
//! ## Attachments
//!
//! [`Email::attach`] adds a file; [`Email::attach_inline`] embeds an image referenced
//! from the HTML as `<img src="cid:ID">`. The renderer switches to `multipart/mixed`
//! (and `multipart/related` for inline parts) automatically.
//!
//! ```
//! # use onrush_mailer::Email;
//! let email = Email::new().to("a@x.com").subject("Invoice")
//!     .html("<p>See attached. <img src=\"cid:logo\"></p>")
//!     .attach("invoice.pdf", "application/pdf", b"%PDF...".to_vec())
//!     .attach_inline("logo", "image/png", b"\x89PNG...".to_vec());
//! # let _ = email;
//! ```
//!
//! ## Templates (the `templates` feature)
//!
//! Author responsive bodies as MJML under `templates/mail/*.mjml`. Call
//! [`configure_mail_templates`] once at boot (after `configure_dir`); it compiles each
//! `.mjml` with [`mrml`](https://docs.rs/mrml) and validates them (a broken template is
//! a loud boot error). Render with [`Email::template`], which sets the HTML body and
//! derives a `text/plain` alternative automatically.
//!
//! ```no_run
//! # #[cfg(feature = "templates")]
//! # fn demo() -> onrush_core::Result<()> {
//! use onrush_mailer::Email;
//! use onrush_view::minijinja::context;
//! let email = Email::new().to("a@x.com").subject("Welcome")
//!     .template("welcome", context! { name => "Ada" })?;
//! # let _ = email; Ok(()) }
//! ```
//!
//! ### Internationalized email
//!
//! `t()` works inside mail templates because the mail env inherits the app's
//! `configure_env` hooks — register the onrush-i18n hook **before**
//! [`configure_mail_templates`]. Select the language with `locale => "<tag>"` in the
//! render context; translate the subject Rust-side with `onrush_i18n::I18n::t`.
//!
//! ## Background delivery (the `jobs` feature)
//!
//! Manage the [`Mailer`] on the app (`Onrush::manage`), register [`EmailJob`] on your
//! `onrush-jobs` runner, then use [`Mailer::deliver_later`] to enqueue instead of blocking the
//! request. The worker reads the mailer from the app state of its runner. A runner that you
//! hand to `Onrush::service` gets that state without more wiring. **If the job worker runs as a
//! separate process from the web tier, the worker process must manage a `Mailer` and register
//! [`EmailJob`] too.** Without a managed `Mailer` every enqueued email fails and is discarded
//! after retries.
//!
//! [`Mailer::deliver_later_tx`] enqueues on an open transaction: the email goes out only if the
//! write commits.
//!
//! ```no_run
//! # #[cfg(feature = "jobs")]
//! # async fn demo(repo: onrush_orm::Repo, mailer: onrush_mailer::Mailer) -> onrush_core::Result<()> {
//! use onrush_mailer::Email;
//! mailer.deliver_later(&repo, Email::new().to("a@x.com").subject("Hi").text("later")).await?;
//! # Ok(()) }
//! ```

#![forbid(unsafe_code)]

mod adapters;
mod b64;
mod email;
#[cfg(feature = "templates")]
mod html_to_text;
#[cfg(feature = "jobs")]
mod jobs;
mod mailbox;
mod mailer;
#[cfg(feature = "postmark")]
mod postmark;
#[cfg(feature = "resend")]
mod resend;
#[cfg(feature = "sendgrid")]
mod sendgrid;
#[cfg(feature = "ses")]
mod ses;
#[cfg(feature = "ses")]
mod sigv4;
#[cfg(feature = "smtp")]
mod smtp;
#[cfg(feature = "templates")]
mod templates;

pub use adapters::{LoggerAdapter, MemoryAdapter, SendmailAdapter};
pub use email::{Attachment, Disposition, Email, Mailbox};
#[cfg(feature = "jobs")]
pub use jobs::EmailJob;
pub use mailbox::{MailboxAdapter, MailboxEntry};
pub use mailer::{Mailer, MailerAdapter};
#[cfg(feature = "postmark")]
pub use postmark::{PostmarkAdapter, PostmarkBuilder};
#[cfg(feature = "resend")]
pub use resend::{ResendAdapter, ResendBuilder};
#[cfg(feature = "sendgrid")]
pub use sendgrid::{SendGridAdapter, SendGridBuilder};
#[cfg(feature = "ses")]
pub use ses::{SesAdapter, SesBuilder};
#[cfg(feature = "smtp")]
pub use smtp::{SmtpAdapter, SmtpBuilder};
#[cfg(feature = "templates")]
pub use templates::configure_mail_templates;

/// Re-exported so apps can write a custom [`MailerAdapter`] without taking a direct
/// `async-trait` dependency: `use onrush_mailer::async_trait;`.
pub use async_trait::async_trait;
