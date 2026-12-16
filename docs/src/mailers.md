# Mailers (onrush-mailer)

The `onrush-mailer` extension crate sends email in the style of Phoenix's
[Swoosh](https://hexdocs.pm/swoosh). You **build** a message with a small builder and
**send** it through a **pluggable adapter**. The adapter is the main idea. Choose the
transport once for each environment, and the code that composes mail never changes.

## Add the dependency

onrush is not on crates.io yet. Depend on it from git. Pin it to the same release tag as the rest of your app (the pin of the scaffold):

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer"] }
```

## The three pieces

- **`Email` / `Mailbox`** are the message and its addresses. You assemble them with chained
  builder methods.
- **`MailerAdapter`** is the seam. It has one method, `async fn deliver(&self, &Email)`. Implement
  it to connect any transport that onrush does not ship.
- **`Mailer`** is the handle that your app holds. It wraps an adapter. It can fill in a
  default `from`. It validates each message (a sender and at least one recipient). It then
  dispatches the message.

## Build and send

```rust
use onrush::mailer::{Email, Mailer, LoggerAdapter};

# #[tokio::main(flavor = "current_thread")]
# async fn main() -> onrush::core::Result<()> {
// At boot, pick a transport. LoggerAdapter just logs — perfect for development.
let mailer = Mailer::new(LoggerAdapter::new())
    .with_default_from(("My App", "no-reply@example.com"));

mailer.deliver(
    Email::new()
        .to("ada@example.com")
        .cc("team@example.com")
        .subject("Welcome!")
        .text("Thanks for signing up.")
        .html("<p>Thanks for signing up.</p>"),
).await?;
# Ok(())
# }
```

`.to` / `.cc` / `.bcc` **append**. Call them more than once to add several recipients.
An address can be a bare string (`"ada@example.com"`), a `(name, address)` tuple, or a
`"Name <addr>"` string. All of these convert into a `Mailbox`. If you set a `default_from` on the
`Mailer`, any email without its own `from` inherits it.

## Connecting it to an app

`Mailer` is `Clone` (it holds an `Arc`), so you wire it like any other shared service. The
simplest way is an axum `Extension` (from `onrush::web::axum`). Apps have no direct
`axum` dependency:

```rust
# use onrush::mailer::Mailer;
# fn demo(mailer: Mailer) {
use onrush::prelude::*;
use onrush::web::axum::Extension;
use onrush::mailer::{Email, Mailer};

let router: Router = Router::new()
    .route("/signup", post(signup))
    .layer(Extension(mailer.clone()));

async fn signup(session: Session, Extension(mailer): Extension<Mailer>) -> Result<Response> {
    let welcome = Email::new()
        .to("new-user@example.com")
        .subject("Welcome")
        .text("Glad you're here.");
    mailer.deliver(welcome).await?;   // deliver returns the one onrush Result — `?` works
    Ok(redirect_with_flash(&session, "/", Flash::Success, "Check your inbox!"))
}
# }
```

The same `Mailer` works from controllers, background jobs, and live views. A handler reads it
from the state: `state.get::<Mailer>()`. A job reads it from its context: `ctx.get::<Mailer>()?`.
Both read the value that the app attached with `Onrush::manage`.

### Boot-time installer: MJML templates

The compiled MJML templates (`configure_mail_templates`, the `templates` feature) are
*process-global*, not owned by the app. Put the call in the ordered startup sequence of the app
builder. Do not put it at some line in `main`:

```rust
# use onrush::prelude::*;
use onrush::mailer::{LoggerAdapter, Mailer};
# fn main() {}
# #[cfg(feature = "mailer-templates")]
# async fn demo(config: Config, repo: Repo) -> Result<()> {
let app = Onrush::new(config, repo)
    // The `Mailer` that handlers and background jobs read from the state.
    .manage(Mailer::new(LoggerAdapter::new()))
    .templates("templates")
    // Compiles templates/mail/*.mjml. This *must* run after the templates dir and
    // any `template_env` hooks are installed — it resolves `mail/` under the app's
    // templates dir and snapshots those hooks (the i18n `t()`, custom filters) into
    // the mail environment. Registering it as a boot step is what guarantees that,
    // instead of a comment asking `main` to keep two calls in the right order.
    .boot(|_state| onrush::mailer::configure_mail_templates().map(|_| ()))
    .startup()
    .await?;
# Ok(())
# }
```

The installer is first-call-wins. It returns the one onrush `Result`, so
a `.boot(...)` step is just `?` and `Ok(())`. You can still call it directly, because it
is a plain function. But then you must maintain its order yourself. The test path
that never calls `serve()` must also repeat it.

### Background delivery (`mailer-jobs`)

`mailer.deliver_later(&repo, email)` renders and validates the message at once. It then enqueues
an `EmailJob` that carries the finished email. A worker sends it. These are the steps:

1. Manage the `Mailer` on the app (`Onrush::manage`).
2. Register `EmailJob` on your `JobRunner`, and hand the runner to `Onrush::service`.

The worker reads the `Mailer` from the managed state of its runner. Two apps in one process each
use their own `Mailer`. A runner that you drain in a test gets the state from
`JobRunner::state(app.state().handle())`. A worker in another process builds its own app. That app
must manage a `Mailer` too. Without one, the job fails, retries, and is discarded.

`deliver_later_tx(tx, email)` enqueues on an open transaction. The mail job commits with your
write, and a rollback sends nothing:

```rust
use onrush::prelude::*;
use onrush::jobs::JobRunner;
use onrush::mailer::{Email, EmailJob, Mailer};
# #[cfg(feature = "mailer-jobs")]
# async fn demo(config: Config, repo: Repo, mailer: Mailer) -> Result<()> {
let runner = JobRunner::new(repo.clone()).register::<EmailJob>();
let app = Onrush::new(config, repo.clone())
    .manage(mailer.clone())
    .service(runner);

let welcome = Email::new()
    .to("new-user@example.com")
    .subject("Welcome")
    .text("Glad you're here.");
// Enqueue now:
mailer.deliver_later(&repo, welcome.clone()).await?;
// Or enqueue with a write, so that no mail leaves for a write that rolled back:
repo.transaction(async |tx| mailer.deliver_later_tx(tx, welcome).await).await?;
# drop(app);
# Ok(())
# }
# fn main() {}
```

## Built-in adapters

| Adapter | Use it for |
|---|---|
| `LoggerAdapter` | Development — logs what *would* be sent, sends nothing. `.with_body()` also logs the full MIME at `DEBUG`. |
| `MemoryAdapter` | Tests — captures sent mail. Keep a clone and assert with `.delivered()`, `.last()`, `.len()`, `.clear()`. |
| `MailboxAdapter` | Development — wraps **any** adapter: delivers through it *and* retains the last N messages for the dev-mailbox pages (below). |
| `SendmailAdapter` | A real, dependency-free path via a local `sendmail`/MTA. `.program("…")` to point at a specific binary, `.timeout(Duration)` to change the 30 s limit after which a hung binary is killed and the delivery fails. |
| `SmtpAdapter` | Production SMTP over rustls. **Requires the `smtp` feature** (pulls in `lettre`). |
| `ResendAdapter` | Production HTTP delivery via [Resend](https://resend.com). **Requires the `resend` feature** (pulls in `reqwest`). |
| `PostmarkAdapter` | Production HTTP delivery via [Postmark](https://postmarkapp.com). **Requires the `postmark` feature** (pulls in `reqwest`). |
| `SendGridAdapter` | Production HTTP delivery via [SendGrid](https://sendgrid.com). **Requires the `sendgrid` feature** (pulls in `reqwest`). |
| `SesAdapter` | Production HTTP delivery via [AWS SES](https://aws.amazon.com/ses/), AWS Signature Version 4 signed. **Requires the `ses` feature** (pulls in `reqwest`, `hmac`, `sha2`, `serde_json`). |

### Testing what your code sends

Point the mailer at a `MemoryAdapter` and assert on the captured messages:

```rust
use onrush::mailer::{Email, Mailer, MemoryAdapter};

# #[tokio::main(flavor = "current_thread")]
# async fn main() -> onrush::core::Result<()> {
let mailbox = MemoryAdapter::new();
let mailer = Mailer::new(mailbox.clone()).with_default_from("app@example.com");

// ... exercise the code under test, which calls mailer.deliver(...) ...
# mailer.deliver(Email::new().to("u@example.com").subject("Hi").text("hi")).await?;

assert_eq!(mailbox.len(), 1);
assert_eq!(mailbox.last().unwrap().subject, "Hi");
# Ok(())
# }
```

### Test the mail that the app sends

To make a whole app deliver into a `MemoryAdapter`, override the managed `Mailer` on the test config. Mind the sender. `build_app` sets `default_from` on its own `Mailer`. `Config::manage_override(Mailer::new(..))` replaces that mailer as a whole, so the double has no `default_from`. A message with no `from` then fails with `email has no sender`. A job fails with it later, when it runs.

Build the double from the mailer of the app. `Mailer::with_adapter` returns a copy that delivers through another adapter and keeps `default_from`. `Config::manage_override_with` gives you the app's mailer:

```rust,ignore
// ignore: needs the build_app of an app.
let mailbox = MemoryAdapter::new();
// The closure must own its adapter: clone the mailbox and use `move`.
// The test keeps `mailbox` to read the mail.
let double = mailbox.clone();
let config = Config::for_test().manage_override_with(move |app: Option<&Mailer>| match app {
    Some(app) => app.with_adapter(double.clone()),
    // The app manages no mailer: the double needs its own sender.
    None => Mailer::new(double.clone()).with_default_from("test@example.com"),
});
let (app, router) = my_app::build_app(config).await?;
```

See [Replace a managed value in a test](testing.md#replace-a-managed-value-in-a-test).

## The dev mailbox

Phoenix developers get `/dev/mailbox`. It is a page that lists every email that the app sent. The
password-reset link or the confirmation mail is then one click away. It is not buried in a
log. rush has the same feature. Wrap your dev transport in a `MailboxAdapter` and mount
its pages. This takes two steps in `build_app`. First, build the mailbox and the managed mailer
from it. Do this before `startup()`, next to the other `.manage(..)` calls. The app has one
mailer. It delivers through the mailbox:

```rust
# use onrush::prelude::*;
# async fn demo(config: Config, repo: Repo) -> Result<()> {
use onrush::mailer::{LoggerAdapter, Mailer, MailboxAdapter};

let mailbox = MailboxAdapter::new(LoggerAdapter::new());
let mailer = Mailer::new(mailbox.clone()).with_default_from(("My App", "no-reply@example.com"));
let app = Onrush::new(config, repo).manage(mailer).startup().await?;
# let _ = (app, mailbox);
# Ok(())
# }
```

Second, mount the pages. Mount them outside the browser pipeline, and only in dev. Put the
line inside the existing `if in_dev { … }` block, next to the introspection mount:

```rust
# use onrush::prelude::*;
# fn demo(mut router: PolicyRouter, mailbox: onrush::mailer::MailboxAdapter) {
router = router.merge(PolicyRouter::independently_authenticated(mailbox.routes("/dev/mailbox")));
# }
```

The scaffold of `rush new` has both steps as comments (`rush:manage` and the `in_dev` block).
Handlers read the managed `Mailer` from the state, as above.

`MailboxAdapter` is a **deliver-through wrapper**. It is not a transport of its own. Every
email still goes to the adapter that it wraps. The logger keeps logging. In staging, a real
transport keeps sending. The wrapper also retains a copy of the last **50** messages in an
in-memory ring buffer. It evicts the oldest first. Use `.with_capacity(n)` to change the cap.
Clones share the buffer, so the handle that you mount pages on sees everything that the `Mailer`
sends. Mount the routes **outside the browser pipeline**, next to the introspection MCP
server. The pages carry no session.

### What you get

- `GET /dev/mailbox` shows every retained message, **newest first**. It shows the received time, from,
  to, and subject (linked). It also has a *Clear mailbox* button.
- `GET /dev/mailbox/{id}` shows one message: all headers (including custom ones), the text
  body, and the HTML body.
- `POST /dev/mailbox/clear` empties the buffer and returns to the index. The
  mailbox mounts outside the browser pipeline, so there is no CSRF token to check. The
  action is deliberately CSRF-exempt. It is dev-only. It needs a POST, so no prefetcher
  can trigger it. It can destroy only the dev buffer itself.

The route registry records all three routes, so `rush routes` lists them.

### The sandbox note

Emails can contain arbitrary HTML. In apps that echo user input into mail, this includes
*attacker-influenced* HTML. The detail page therefore never injects an HTML body into
its own DOM. It renders the body inside an `<iframe srcdoc="…" sandbox>`. `srcdoc` is
attribute-escaped. The bare `sandbox` attribute disables scripts, forms, popups, and
same-origin access inside the frame. The page HTML-escapes text bodies. A hostile message can
style itself in any way inside the frame, but it cannot run script against your dev
origin.

### Production behavior

The pages are **dev-gated with no override**. Outside `RUSH_ENV=development`, every
mailbox route answers a plain `404 Not Found` (not `403`). The mailbox does not reveal
that it exists. Sent mail is exactly the kind of data that a stray dev tool must not expose.
Unlike `IntrospectServer`, there is therefore no `allow_in_production()`. The retention buffer
is harmless in production (it holds at most N in-memory messages). But the idiomatic
setup wraps the adapter and mounts the pages in dev only, as in the snippet above.

The pages ship behind the **default-on `mailbox` cargo feature** of onrush-mailer. A binary
that only *sends* (a worker with no HTTP server) can make its tree smaller with
`default-features = false`. `MailboxAdapter` itself, like the rest of the crate, stays
available without the web stack.

## SMTP (the `smtp` feature)

The default build pulls in **no** network or TLS stack. Enable the `smtp` feature to get the
first-party `SmtpAdapter`. It is a [`lettre`](https://docs.rs/lettre) transport over **rustls**
(no OpenSSL, no system cert store; webpki roots are bundled):

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer", "mailer-smtp"] }
```

```rust
use onrush::mailer::{Mailer, SmtpAdapter};

# #[cfg(feature = "mailer-smtp")]
# async fn run() -> onrush::core::Result<()> {
let smtp = SmtpAdapter::builder("smtp.example.com")
    .starttls()                       // submission on port 587 (or .implicit_tls() for 465)
    .credentials("apikey", "s3cret")  // optional
    .build()?;

let mailer = Mailer::new(smtp).with_default_from(("My App", "no-reply@example.com"));
# let _ = mailer;
# Ok(())
# }
# fn main() {}
```

The builder defaults to implicit TLS (SMTPS, port 465). `.starttls()` switches to
submission (587). `.without_tls()` gives plaintext for `localhost` or a trusted relay.
`.port(n)` overrides the conventional port. The adapter sends the exact bytes
that `Email::to_rfc822()` produces. `Bcc` goes on the SMTP envelope, never in the headers.

Build the `SmtpAdapter` inside your async runtime (you already are, under
`#[tokio::main]`). Hold it for the lifetime of the app, because lettre keeps a connection pool.

> Hosted providers (SendGrid, SES, Postmark, Mailgun, …) all expose SMTP endpoints, so
> the same `SmtpAdapter` reaches them. If you prefer their HTTP API, Resend, Postmark,
> and SendGrid each have a first-party adapter (below). For any other provider, write a custom
> adapter (further below).

## Resend (the `resend` feature)

Many PaaS platforms block outbound port 587. SMTP then becomes a deployment problem, not a
preference. Enable the `resend` feature to get the first-party `ResendAdapter`. It sends
over the HTTPS API of [Resend](https://resend.com) instead:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer", "mailer-resend"] }
```

```rust
use onrush::mailer::{Mailer, ResendAdapter};

# #[cfg(feature = "mailer-resend")]
# async fn run() -> onrush::core::Result<()> {
let resend = ResendAdapter::builder("re_123...").build()?;
let mailer = Mailer::new(resend).with_default_from(("My App", "no-reply@example.com"));
# let _ = mailer;
# Ok(())
# }
# fn main() {}
```

`.base_url(...)` overrides the API base (mainly for tests or a Resend-compatible
self-hosted proxy). `.timeout(...)` overrides the default 20s request timeout. The adapter sends file
and inline attachments (`Email::attach` / `Email::attach_inline`) as base64 in
the request body. Custom headers go in the `headers` field of Resend. How you build the `Email`
does not change when you switch from `SmtpAdapter`. The API key
is redacted (`***`) in `Debug` output, like the password redaction of `SmtpAdapter`.

## Postmark (the `postmark` feature)

This is a second first-party HTTP adapter. The motivation is the same as for Resend. The provider is different:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer", "mailer-postmark"] }
```

```rust
use onrush::mailer::{Mailer, PostmarkAdapter};

# #[cfg(feature = "mailer-postmark")]
# async fn run() -> onrush::core::Result<()> {
let postmark = PostmarkAdapter::builder("server-token...").build()?;
let mailer = Mailer::new(postmark).with_default_from(("My App", "no-reply@example.com"));
# let _ = mailer;
# Ok(())
# }
# fn main() {}
```

`ResendAdapter` and `PostmarkAdapter` build the same `Email` in the same way. But the wire formats of the two
providers differ. This matters when you inspect a
request or switch between them:

- Postmark joins recipients into a comma-separated
  string, not a JSON array.
- Postmark sends custom headers as an array of `{Name, Value}`
  pairs, not a flat object. Unlike Resend, it does not
  silently collapse a duplicate header name to its last value.
- Postmark authenticates with a server-token header
  (`X-Postmark-Server-Token`), not a bearer token.
- Postmark needs inline attachment
  `ContentID`s with the prefix `cid:` to render inline. The adapter adds the prefix to the bare id of `Email::attach_inline` automatically, so the way you call it does not change.

The server
token is redacted (`***`) in `Debug` output, like the API key of Resend.

## SendGrid (the `sendgrid` feature)

This is a third first-party HTTP adapter. The motivation is the same as for Resend and Postmark. The
provider is different:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer", "mailer-sendgrid"] }
```

```rust
use onrush::mailer::{Mailer, SendGridAdapter};

# #[cfg(feature = "mailer-sendgrid")]
# async fn run() -> onrush::core::Result<()> {
let sendgrid = SendGridAdapter::builder("SG.xxx...").build()?;
let mailer = Mailer::new(sendgrid).with_default_from(("My App", "no-reply@example.com"));
# let _ = mailer;
# Ok(())
# }
# fn main() {}
```

`POST /v3/mail/send` of SendGrid is a third wire shape. It is more nested than the shape of
Resend or Postmark:

- Recipients and senders are `{email, name}` objects. They sit one
  level deeper, inside a `personalizations` array. SendGrid supports several
  personalizations in one request. This adapter always sends exactly one, for the one
  `Email` that it receives.
- The body is a typed `content` array
  (`[{type: "text/plain", value}, {type: "text/html", value}]`) and not flat
  `html`/`text` fields.
- Custom headers are a flat object, like Resend. A duplicate
  header name collapses to its last value. This is the same caveat as for Resend (not the
  array of pairs of Postmark).
- Auth is a bearer token, the same as Resend.

The API key is
redacted (`***`) in `Debug` output, like the other two adapters.

## AWS SES (the `ses` feature)

Among the four HTTP adapters, this one is different. [Amazon SES](https://aws.amazon.com/ses/)
does not take a bearer or server token. Every request needs [AWS Signature Version
4](https://docs.aws.amazon.com/general/latest/gr/signature-version-4.html) signing. This is a
much larger auth surface than for Resend, Postmark, or SendGrid. `SesAdapter` implements
the signing by hand. It is small and uses `hmac` and `sha2`. It is verified against the "get-vanilla" vector of the published SigV4 test suite of AWS.
This avoids the `aws-smithy-*` dependency family of the official `aws-sigv4` crate:

```toml
[dependencies]
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["mailer", "mailer-ses"] }
```

```rust
use onrush::mailer::{Mailer, SesAdapter};

# #[cfg(feature = "mailer-ses")]
# async fn run() -> onrush::core::Result<()> {
let ses = SesAdapter::builder("AKIA...", "secret...", "us-east-1").build()?;
let mailer = Mailer::new(ses).with_default_from(("My App", "no-reply@example.com"));
# let _ = mailer;
# Ok(())
# }
# fn main() {}
```

Unlike the other three adapters, `SesAdapter` does not map `Email` onto a typed JSON
body. It sends the rendered MIME message of `Email::to_rfc822()` as `Content.Raw` of SES. This is the
same rendering that `SmtpAdapter` already sends over SMTP. Attachments and
inline images therefore work exactly as they do over SMTP. There is no separate
body mapping that ignores attachments and can fall out of sync with the MIME
rendering of `to_rfc822` itself. An explicit `Destination` (`to`/`cc`/`bcc`) still travels with the raw
message. `Bcc` does not appear in the raw headers by design, so SES needs the
explicit list to deliver to blind-copy recipients.

`.session_token(...)` sets `X-Amz-Security-Token` for temporary credentials (AWS STS
`AssumeRole`, an instance or task role). Long-lived IAM user credentials do not need it.
The adapter captures the token once, at `.build()` time, and never refreshes it. Temporary
credentials expire (typically hourly). When you rotate in a new token, build a new adapter
(a new `SesAdapter::builder(...).session_token(...).build()`). Do not hold the adapter for the lifetime of the process, as you do for an adapter with long-lived credentials.
`.base_url(...)` overrides the default that comes from the region
(`https://email.{region}.amazonaws.com`). Use it mainly for tests. Check that `region`
matches the place where you verified your sending identity. Sending through the endpoint of the wrong
region is a common SES problem. The secret key (and the session token, if set)
are redacted (`***`) in `Debug` output. The access key is not secret, so `Debug` shows it
plainly, as the console of SES does.

## Writing your own adapter

To connect a transport that onrush does not ship (for example the HTTP API of a provider), implement
`MailerAdapter`. `Email::to_rfc822()` gives you a MIME string that is ready to send. Or read the
public fields of the message and map them onto the API:

```rust
use onrush::mailer::{async_trait, Email, MailerAdapter};
use onrush::prelude::{Error, Result};

struct MailgunApi { api_key: String }

#[async_trait]
impl MailerAdapter for MailgunApi {
    async fn deliver(&self, email: &Email) -> Result<()> {
        // POST to Mailgun's API using self.api_key and email's fields,
        // returning Err(Error::internal(..)) on a non-2xx response.
        let _ = (&self.api_key, email.to_rfc822());
        Ok(())
    }
    fn name(&self) -> &'static str { "mailgun-api" }
}
```

`async_trait` is re-exported from `onrush_mailer`, so you do not need a direct dependency
on it.

## What the renderer does (and doesn't)

`Email::to_rfc822()` produces a CRLF MIME message:

- a single `text/plain` or `text/html` part;
- a `multipart/alternative` when you set both bodies;
- `multipart/mixed` / `multipart/related` wrappers when the message carries file or inline (`cid:`)
  attachments (`Email::attach` / `Email::attach_inline`).

The renderer also does these things:

- It keeps **Bcc out of the headers**. It passes blind recipients on the envelope only.
  `SendmailAdapter` does exactly this.
- It **RFC 2047-encodes** non-ASCII subjects and display names.
- It **strips CR/LF from header values**, so an attacker-controlled subject or name cannot
  inject extra headers.

An adapter can use the native shape of a provider and not raw MIME. It reads the
public fields of `Email` instead. `ResendAdapter` does this. It maps attachments to base64
and custom headers to a JSON object.

All delivery transports reject mailbox addresses that contain whitespace, controls,
or recipient-list delimiters. Add recipients separately with `to`/`cc`/`bcc`.
Use `Mailbox::named` for display names. Custom headers share the RFC 5322
renderer policy across HTTP transports. The transports drop managed and invalid header names. They strip CR/LF/NUL from values.
