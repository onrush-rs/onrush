//! The one error type to rule them all.
//!
//! Every layer of onrush — ORM, view, web, live — speaks [`Error`]. Having a single
//! error enum means a handler can use `?` across a database read, a template
//! render, and a JSON decode without a tower of `From` conversions in user code.
//!
//! With the `axum` feature (enabled automatically by `onrush-web`), [`Error`] also
//! implements `IntoResponse`, so the **same** [`Result`] works as a handler return
//! type *and* as `main`'s return type — there is one `Result` in the prelude and
//! `?` works everywhere. The plain `IntoResponse` rendering is a minimal HTML page;
//! when the request runs inside `browser_pipeline`/`api_pipeline` (onrush-web), the
//! pipeline re-renders the error with the full styled page or a JSON envelope,
//! chosen from the request's `Accept` header. Internal error messages are never
//! sent to clients in production either way.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

/// A convenient alias: `onrush_core::Result<T>` is `Result<T, onrush_core::Error>`.
pub type Result<T, E = Error> = std::result::Result<T, E>;

tokio::task_local! {
    static REQUEST_ENV: (bool, bool);
}

/// Scope error rendering and diagnostics to this application's request.
/// Explicit global setters remain compatibility adapters outside request handling.
pub async fn with_environment<F: std::future::Future>(
    dev: bool,
    test: bool,
    future: F,
) -> F::Output {
    REQUEST_ENV.scope((dev, test), future).await
}

/// Process-wide "are we in development?" flag.
///
/// Error rendering (`IntoResponse` here and the rich pages in `onrush-web`) can't
/// see app state directly. Normal framework requests use `with_environment`;
/// this global is a compatibility default for rendering outside request scope.
/// Constructing an AppState no longer changes it.
static DEV_MODE: AtomicBool = AtomicBool::new(false);

/// Set the compatibility development default outside a scoped request.
/// This does not override an application's request-local environment.
pub fn set_dev_mode(dev: bool) {
    DEV_MODE.store(dev, Ordering::Relaxed);
}

/// Whether dev-mode error detail (and dev-only diagnostics) should be shown.
pub fn dev_mode() -> bool {
    REQUEST_ENV
        .try_with(|(dev, _)| *dev)
        .unwrap_or_else(|_| DEV_MODE.load(Ordering::Relaxed))
}

/// Process-wide "are we running the app's own automated tests?" flag —
/// [`Environment::Test`](crate::config::Environment::Test), set alongside
/// [`DEV_MODE`] by onrush-web's `AppState::new` (via [`set_test_mode`]) but
/// tracked separately rather than folded into [`dev_mode`]: `dev_mode()` gates
/// broad, security-relevant behavior (verbose error detail sent to the
/// client, CSRF/session relaxations — see `onrush-web`'s `middleware`/
/// `session`), and `Test` deliberately does **not** get any of that just
/// because it isn't `Production` either (the same reasoning
/// `AppState::hardened_cookies`'s doc comment spells out for cookies, after
/// an earlier version of that check *did* fold `Test` into an `is_dev`-keyed
/// `else` branch and shipped a real bug).
///
/// This flag exists for the narrower case where a mistake genuinely should
/// fail as loudly under `cargo test` as it does in development — a template
/// referencing an undeclared route, say — because `cargo test` is the one
/// environment where templates render automatically and constantly, and a
/// warning that's only ever logged (never asserted on) there is
/// indistinguishable from no check at all. Read it alongside [`dev_mode`],
/// never as a replacement for it.
static TEST_MODE: AtomicBool = AtomicBool::new(false);

/// Record whether the app is running under [`Environment::Test`](crate::config::Environment::Test).
/// Called once at boot (onrush-web's `AppState::new` does it for you).
pub fn set_test_mode(test: bool) {
    TEST_MODE.store(test, Ordering::Relaxed);
}

/// Whether the app is running under [`Environment::Test`](crate::config::Environment::Test).
/// See `TEST_MODE`'s doc for what this is (and deliberately isn't) meant to
/// gate.
pub fn test_mode() -> bool {
    REQUEST_ENV
        .try_with(|(_, test)| *test)
        .unwrap_or_else(|_| TEST_MODE.load(Ordering::Relaxed))
}

/// The message of a refusal that gave no reason: `Error::forbidden(NOT_PERMITTED)`. Not
/// public API: [`Error::refusal_reason`] reads it.
#[doc(hidden)]
pub const NOT_PERMITTED: &str = "not permitted";

/// A message that an app can translate: a stable catalogue `key`, the English `default` text,
/// and named `args` for the `{ $name }` placeholders of the translation.
///
/// The default is what every machine edge prints (JSON, MCP, logs, `Display`). The key is
/// resolved only where a request locale exists: a derived page, the admin and a flash. The key
/// is the Fluent message id as it stands in the catalogue of the app, for example
/// `orders-refund-manager-only`. onrush adds no prefix to it. A locale that has no message for
/// the key prints the default.
///
/// The default text may hold Fluent placeholders, `{ $name }`. [`arg`](Self::arg) fills each
/// one with its value, so you write a value once. A placeholder with no argument stays in the
/// text. The default text has no Fluent isolation marks.
///
/// ```
/// use onrush_core::error::MessageKey;
/// let msg = MessageKey::new("orders-too-big", "The order is too big (max { $max }).").arg("max", 5);
/// assert_eq!(msg.default_text(), "The order is too big (max 5).");
/// assert_eq!(msg.key(), "orders-too-big");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageKey {
    key: String,
    /// The text as given, with its `{ $name }` placeholders.
    template: String,
    /// The template with the bound arguments filled in.
    default: String,
    args: Vec<(String, String)>,
}

/// Fill each `{ $name }` placeholder of `template` with the value of the argument `name`.
/// A placeholder with no such argument, and any other `{ .. }` text, stays as it is.
fn fill_placeholders(template: &str, args: &[(String, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        let inner = tail.find('}').map(|close| (&tail[..close], close));
        let value = inner.and_then(|(inner, _)| {
            let name = inner.trim().strip_prefix('$')?;
            args.iter()
                .rev()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        });
        match (inner, value) {
            (Some((_, close)), Some(value)) => {
                out.push_str(value);
                rest = &tail[close + 1..];
            }
            _ => {
                out.push('{');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

impl MessageKey {
    /// A message with the catalogue `key` and the English `default` text.
    pub fn new(key: impl Into<String>, default: impl fmt::Display) -> Self {
        let template = default.to_string();
        MessageKey {
            key: key.into(),
            default: template.clone(),
            template,
            args: Vec::new(),
        }
    }

    /// Bind the placeholder `name` to `value`. The English default text gets the value too: each
    /// `{ $name }` in it becomes the value (the same placeholder that the translation uses).
    #[must_use]
    pub fn arg(mut self, name: impl Into<String>, value: impl fmt::Display) -> Self {
        self.args.push((name.into(), value.to_string()));
        self.default = fill_placeholders(&self.template, &self.args);
        self
    }

    /// The catalogue key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The English default text.
    pub fn default_text(&self) -> &str {
        &self.default
    }

    /// The bound arguments, as `(name, value)`.
    pub fn args(&self) -> &[(String, String)] {
        &self.args
    }
}

/// The canonical error type shared across the framework.
///
/// It deliberately carries enough structure to render a sensible HTTP response
/// (see `onrush-web`) without the web layer having to pattern-match on opaque
/// strings. Each variant maps to an intuitive status code.
#[derive(thiserror::Error)]
pub enum Error {
    /// The request was malformed: bad params, failed parsing, etc. → `400`.
    #[error("bad request: {0}")]
    BadRequest(String),

    /// Authentication is required or failed. → `401`.
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    /// The caller is authenticated but not permitted. → `403`.
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// A `403` whose reason is a translatable message key (`Access::deny_with_key(..)`,
    /// [`Error::forbidden_key`]). Every machine edge prints the English default; a page
    /// resolves the key in the locale of the request. → `403`.
    #[error("forbidden: {}", .0.default_text())]
    ForbiddenKey(MessageKey),

    /// A resource could not be found. → `404`.
    #[error("not found: {0}")]
    NotFound(String),

    /// A conflict with current state (e.g. unique constraint). → `409`.
    #[error("conflict: {0}")]
    Conflict(String),

    /// The request body (or a part of it) exceeded a configured size limit. → `413`.
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),

    /// Domain validation failed. Carries per-field messages so forms can render
    /// them inline. → `422`.
    ///
    /// [`Display`](std::fmt::Display) names each field and its messages, bounded in length
    /// (`validation failed: name: can't be blank; _base: Nope.`). It prints messages only,
    /// never input values, so a `private` or `Secret` value cannot reach a log through it.
    #[error("{}", validation_summary(.0))]
    Validation(ValidationErrors),

    /// Bounded work admission is exhausted. Retry later. → `503`.
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),

    /// Anything unexpected. → `500`. The payload is an [`anyhow::Error`] so the full
    /// source chain (context + causes) survives — the web layer logs it in full and
    /// dev-mode surfaces it, but it is never leaked to clients verbatim. The `{0:#}`
    /// alternate render walks the whole chain (`context: cause: root`).
    #[error("internal error: {0:#}")]
    Internal(anyhow::Error),
}

/// The longest `Display` of an [`Error::Validation`], in characters.
const VALIDATION_DISPLAY_MAX: usize = 300;

/// `validation failed: field: message, message; field: message`, cut at
/// [`VALIDATION_DISPLAY_MAX`] characters with the number of fields left out.
fn validation_summary(errors: &ValidationErrors) -> String {
    let mut out = String::from("validation failed");
    let total = errors.fields.len();
    for (i, (field, messages)) in errors.fields.iter().enumerate() {
        let part = format!("{field}: {}", messages.join(", "));
        let sep = if i == 0 { ": " } else { "; " };
        if out.chars().count() + sep.len() + part.chars().count() > VALIDATION_DISPLAY_MAX {
            if i == 0 {
                let keep = VALIDATION_DISPLAY_MAX.saturating_sub(out.len() + sep.len());
                out.push_str(sep);
                out.extend(part.chars().take(keep));
                out.push('…');
            } else {
                out.push_str(&format!(" (and {} more field(s))", total - i));
            }
            return out;
        }
        out.push_str(sep);
        out.push_str(&part);
    }
    out
}

/// The cause of a [`Error::refusal`]: the text is advice for the operator.
#[derive(Debug)]
struct Refusal(String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

/// `Debug` is the derived form, except for a refusal: that prints its plain advice, so
/// `fn main() -> Result<()>` shows `Error: table … lacks column …` and not `Internal(..)`.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::BadRequest(m) => f.debug_tuple("BadRequest").field(m).finish(),
            Error::Unauthorized(m) => f.debug_tuple("Unauthorized").field(m).finish(),
            Error::Forbidden(m) => f.debug_tuple("Forbidden").field(m).finish(),
            Error::ForbiddenKey(k) => f.debug_tuple("ForbiddenKey").field(k).finish(),
            Error::NotFound(m) => f.debug_tuple("NotFound").field(m).finish(),
            Error::Conflict(m) => f.debug_tuple("Conflict").field(m).finish(),
            Error::PayloadTooLarge(m) => f.debug_tuple("PayloadTooLarge").field(m).finish(),
            Error::Validation(v) => f.debug_tuple("Validation").field(v).finish(),
            Error::ServiceUnavailable(m) => f.debug_tuple("ServiceUnavailable").field(m).finish(),
            // The whole chain (`context: advice`), so a context line is not lost.
            Error::Internal(inner) if self.is_refusal() => write!(f, "{inner:#}"),
            Error::Internal(inner) => f.debug_tuple("Internal").field(inner).finish(),
        }
    }
}

/// For the end of `fn main`: a refusal (a bad variable, a placeholder secret, a database that
/// does not match the models) prints as one plain line, `error: <advice>`, and exits with
/// code `1`, like the `rush db` commands. Any other result passes through: a real internal
/// error keeps its `Error: Internal(..)` report, because that one means "report this".
///
/// ```no_run
/// # async fn run() -> onrush_core::Result<()> { Ok(()) }
/// #[tokio::main]
/// async fn main() -> onrush_core::Result<()> {
///     onrush_core::error::exit_on_refusal(run().await)
/// }
/// ```
pub fn exit_on_refusal<T>(result: Result<T>) -> Result<T> {
    if let Err(e) = &result
        && e.is_refusal()
    {
        eprintln!("error: {}", e.cli_line());
        std::process::exit(1);
    }
    result
}

impl Error {
    /// Build a [`Error::BadRequest`] from anything string-like.
    pub fn bad_request(msg: impl fmt::Display) -> Self {
        Error::BadRequest(msg.to_string())
    }

    /// Build a [`Error::NotFound`].
    pub fn not_found(msg: impl fmt::Display) -> Self {
        Error::NotFound(msg.to_string())
    }

    /// Build a [`Error::Unauthorized`].
    pub fn unauthorized(msg: impl fmt::Display) -> Self {
        Error::Unauthorized(msg.to_string())
    }

    /// Build a [`Error::Forbidden`].
    pub fn forbidden(msg: impl fmt::Display) -> Self {
        Error::Forbidden(msg.to_string())
    }

    /// Build a [`Error::Validation`] with one form-wide message: the `_base` error. Return it
    /// from an action or a hook to refuse the row for a reason that belongs to no field. It
    /// is a `422` on every edge. A page shows it above the form. JSON and MCP list it under
    /// `_base`.
    ///
    /// ```
    /// use onrush_core::Error;
    /// let e = Error::invalid("The order is already paid.");
    /// assert_eq!(e.status_code(), 422);
    /// ```
    pub fn invalid(msg: impl fmt::Display) -> Self {
        let mut errors = ValidationErrors::new();
        errors.add_base(msg.to_string());
        Error::Validation(errors)
    }

    /// A framework validation message with an English fallback for non-HTML responses.
    #[doc(hidden)]
    pub fn invalid_builtin(key: &'static str, text: &'static str) -> Self {
        let mut errors = ValidationErrors::new();
        errors.add_keyed(ValidationErrors::BASE, key, vec![], text);
        Self::Validation(errors)
    }

    /// [`Error::invalid`] with a translatable message: the `_base` error carries the key. JSON
    /// and MCP print the English default and keep the `422` and the `_base` field.
    ///
    /// ```
    /// use onrush_core::{Error, error::MessageKey};
    /// let e = Error::invalid_key(MessageKey::new("order-paid", "The order is already paid."));
    /// assert_eq!(e.status_code(), 422);
    /// ```
    pub fn invalid_key(message: MessageKey) -> Self {
        let mut errors = ValidationErrors::new();
        errors.add_message(ValidationErrors::BASE, message);
        Error::Validation(errors)
    }

    /// Attach a failed write's validation errors to a submitted row, for example
    /// `tx.create_with(changes).await.map_err(|e| e.in_row("lines", i))?`.
    /// All other errors pass through unchanged.
    ///
    /// ```
    /// use onrush_core::Error;
    /// let Error::Validation(errors) = Error::invalid("Check totals").in_row("lines", 2)
    ///     else { unreachable!() };
    /// assert_eq!(errors.get("lines[2][_base]").unwrap(), ["Check totals"]);
    /// assert_eq!(Error::forbidden("Denied").in_row("lines", 2).status_code(), 403);
    /// ```
    pub fn in_row(self, group: &str, index: usize) -> Self {
        let Self::Validation(row) = self else {
            return self;
        };
        let mut errors = ValidationErrors::new();
        errors.extend_row(group, index, row);
        Self::Validation(errors)
    }

    /// Attach form-wide errors to a control. Preserve the translation key and arguments.
    pub fn in_field(self, name: &str) -> Self {
        let Self::Validation(mut errors) = self else {
            return self;
        };
        if name != ValidationErrors::BASE
            && let Some(messages) = errors.fields.remove(ValidationErrors::BASE)
        {
            let mut keys = errors
                .keyed
                .remove(ValidationErrors::BASE)
                .unwrap_or_default();
            keys.resize_with(messages.len(), Default::default);
            let existing = errors.fields.entry(name.into()).or_default();
            let metadata = errors.keyed.entry(name.into()).or_default();
            metadata.resize_with(existing.len(), Default::default);
            existing.extend(messages);
            metadata.extend(keys);
        }
        Self::Validation(errors)
    }

    /// [`Error::forbidden`] with a translatable reason: a `403` that carries the key. A page
    /// shows the translation in the flash; JSON and MCP print the English default.
    pub fn forbidden_key(message: MessageKey) -> Self {
        Error::ForbiddenKey(message)
    }

    /// Build a [`Error::Conflict`].
    pub fn conflict(msg: impl fmt::Display) -> Self {
        Error::Conflict(msg.to_string())
    }

    /// Build a [`Error::PayloadTooLarge`].
    pub fn payload_too_large(msg: impl fmt::Display) -> Self {
        Error::PayloadTooLarge(msg.to_string())
    }

    /// Build a [`Error::Internal`] from a message. Use sparingly — most failures have
    /// a better home above. To wrap an existing error while keeping its source chain,
    /// prefer [`Context::context`] (`some_call().context("...")?`) or `?` on an
    /// [`anyhow::Error`].
    pub fn internal(msg: impl fmt::Display) -> Self {
        Error::Internal(anyhow::Error::msg(msg.to_string()))
    }

    /// Build a refusal: an [`Error::Internal`] whose text is **advice to the operator**, not a
    /// bug of onrush. The boot checks use it for a database that does not match the models
    /// (`table … lacks column …`). It is a `500` on the wire and never shown to a client, like
    /// every internal error. `{:?}` (what `fn main() -> Result<()>` prints) shows the plain
    /// advice, without the `Internal(..)` wrapper that reads like a crash. A real internal
    /// error keeps its label. [`Error::is_refusal`] tells the two apart.
    pub fn refusal(msg: impl fmt::Display) -> Self {
        Error::Internal(anyhow::Error::new(Refusal(msg.to_string())))
    }

    /// The one line that a command prints for this error: the plain advice of a
    /// [refusal](Self::refusal) (the whole `context: advice` chain, no `internal error:` label),
    /// else the `Display` text.
    #[must_use]
    pub fn cli_line(&self) -> String {
        match self {
            Error::Internal(inner) if self.is_refusal() => format!("{inner:#}"),
            other => other.to_string(),
        }
    }

    /// Whether this error is a [`refusal`](Self::refusal).
    #[must_use]
    pub fn is_refusal(&self) -> bool {
        matches!(self, Error::Internal(inner) if inner.root_cause().downcast_ref::<Refusal>().is_some())
    }

    /// The message of a `403` that says why: the reason of `Access::deny_with(..)`, or another
    /// [`Error::Forbidden`] with its own text (for example "the owner of a record cannot be
    /// reassigned", or an app's `Error::forbidden("..")`). `None` for any other error, and for
    /// the bare "not permitted" of `Access::deny()`. The derived pages use it to flash the text
    /// and redirect back instead of showing an error page. Every `403` text is already public
    /// (the error page and the JSON `error` show it), so this shows nothing new.
    pub fn refusal_reason(&self) -> Option<&str> {
        match self {
            Error::Forbidden(m) if m != NOT_PERMITTED => Some(m),
            Error::ForbiddenKey(m) => Some(m.default_text()),
            _ => None,
        }
    }

    /// The translatable message of a `403` made with [`Error::forbidden_key`] (or
    /// `Access::deny_with_key`). `None` for any other error.
    pub fn refusal_key(&self) -> Option<&MessageKey> {
        match self {
            Error::ForbiddenKey(m) => Some(m),
            _ => None,
        }
    }

    /// The HTTP status code this error should map to. Kept here (rather than in
    /// `onrush-web`) so the mapping is authoritative and testable without pulling
    /// in axum.
    pub fn status_code(&self) -> u16 {
        match self {
            Error::BadRequest(_) => 400,
            Error::Unauthorized(_) => 401,
            Error::Forbidden(_) | Error::ForbiddenKey(_) => 403,
            Error::NotFound(_) => 404,
            Error::Conflict(_) => 409,
            Error::PayloadTooLarge(_) => 413,
            Error::Validation(_) => 422,
            Error::Internal(_) => 500,
            Error::ServiceUnavailable(_) => 503,
        }
    }

    /// Whether the error's message is safe to show to end users. Internal errors
    /// are not — they may contain stack details or secrets.
    pub fn is_public(&self) -> bool {
        !matches!(self, Error::Internal(_))
    }

    /// The variant's own message without the English variant prefix
    /// (`"not found: "`, `"forbidden: "`, ...), for HTML pages that show the
    /// message under a (translatable) status heading. `None` for
    /// [`Error::Internal`] (never public) and [`Error::Validation`] (a field list,
    /// not one message). [`Display`](std::fmt::Display) is unchanged.
    pub fn public_detail(&self) -> Option<&str> {
        match self {
            Error::BadRequest(m)
            | Error::Unauthorized(m)
            | Error::Forbidden(m)
            | Error::NotFound(m)
            | Error::Conflict(m)
            | Error::PayloadTooLarge(m)
            | Error::ServiceUnavailable(m) => Some(m),
            Error::ForbiddenKey(m) => Some(m.default_text()),
            Error::Validation(_) | Error::Internal(_) => None,
        }
    }
}

/// A bag of field → messages, the shape forms and JSON APIs both want.
///
/// Modeled after Ecto/Ash changeset errors: a field may accumulate several
/// problems ("can't be blank", "is too short"), and there may be base (form-wide)
/// errors keyed under [`ValidationErrors::BASE`].
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ValidationErrors {
    #[serde(flatten)]
    fields: BTreeMap<String, Vec<String>>,
    /// Per-message translation metadata, parallel to `fields` (same keys, same order).
    /// Skipped from (de)serialization — the wire form stays `field: [messages]` — so a
    /// deserialized set carries no keys and localizes to its received strings.
    #[serde(skip)]
    keyed: BTreeMap<String, Vec<MessageMeta>>,
}

/// Translation metadata for one accumulated message: a stable message `key` (`None` for
/// a custom app message) plus interpolation `args`. Kept beside the rendered English
/// default so [`ValidationErrors::localized`] can re-render a *built-in* message in
/// another language while leaving custom messages untouched. Private — the public
/// surface stays `field → [strings]`; `localized` exposes only a resolver closure.
#[derive(Debug, Clone, Default)]
struct MessageMeta {
    key: Option<String>,
    args: Vec<(String, String)>,
    /// `true` for an app key (the full catalogue id), `false` for a built-in key.
    app: bool,
}

impl ValidationErrors {
    /// The pseudo-field used for errors that aren't tied to one attribute.
    pub const BASE: &'static str = "_base";

    /// An empty error set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `message` against `field`. Chainable. This is a **custom** message with no
    /// translation key — it renders exactly as given, even after
    /// [`localized`](Self::localized).
    pub fn add(&mut self, field: impl Into<String>, message: impl Into<String>) -> &mut Self {
        self.push(field.into(), message.into(), None, Vec::new());
        self
    }

    /// Record a **built-in** message that carries a stable translation `key` and
    /// interpolation `args` alongside its rendered English `default`. The default is what
    /// [`get`](Self::get) and serialization show; [`localized`](Self::localized) can swap
    /// in a translation of `key` when one is available, filling `{ $arg }` placeholders
    /// from `args`. Used by the framework's own validators (the changeset); apps normally
    /// use [`add`](Self::add).
    pub fn add_keyed(
        &mut self,
        field: impl Into<String>,
        key: &'static str,
        args: Vec<(&'static str, String)>,
        default: impl Into<String>,
    ) -> &mut Self {
        let args = args.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        self.push(field.into(), default.into(), Some(key.to_string()), args);
        self
    }

    /// Record an **app** message that carries a translation key (see [`MessageKey`]).
    /// [`get`](Self::get) and serialization show the English default.
    /// [`localized_messages`](Self::localized_messages) swaps in the translation. Use it in an
    /// action, a `validate` hook or a controller to make a custom error translatable.
    pub fn add_message(&mut self, field: impl Into<String>, message: MessageKey) -> &mut Self {
        let field = field.into();
        self.fields
            .entry(field.clone())
            .or_default()
            .push(message.default.clone());
        self.keyed.entry(field).or_default().push(MessageMeta {
            key: Some(message.key),
            args: message.args,
            app: true,
        });
        self
    }

    /// Shared push: keep `fields` (rendered) and `keyed` (metadata) in lockstep.
    fn push(
        &mut self,
        field: String,
        message: String,
        key: Option<String>,
        args: Vec<(String, String)>,
    ) {
        self.fields.entry(field.clone()).or_default().push(message);
        self.keyed.entry(field).or_default().push(MessageMeta {
            key,
            args,
            app: false,
        });
    }

    /// Record a form-wide error (no specific field).
    pub fn add_base(&mut self, message: impl Into<String>) -> &mut Self {
        self.add(Self::BASE, message)
    }

    /// `true` when there are no errors recorded.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Number of fields with at least one error.
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Messages recorded against `field`, if any.
    pub fn get(&self, field: &str) -> Option<&[String]> {
        self.fields.get(field).map(|v| v.as_slice())
    }

    /// Iterate over `(field, messages)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Vec<String>)> {
        self.fields.iter()
    }

    /// Remove every message recorded against `field` (rendered text and translation
    /// metadata together). Returns `true` if anything was removed. Used by the
    /// changeset layer when a deliberate server-side value supersedes the verdicts
    /// recorded against a field's client input.
    pub fn remove_field(&mut self, field: &str) -> bool {
        self.keyed.remove(field);
        self.fields.remove(field).is_some()
    }

    /// Attach the errors of one submitted row to the parent form. Translation
    /// keys and arguments follow the messages. A row-wide error becomes
    /// `lines[2][_base]` and a field error becomes e.g. `lines[2][price]`.
    pub fn extend_row(&mut self, group: &str, index: usize, mut row: Self) {
        for (field, messages) in row.fields {
            let name = format!("{group}[{index}][{field}]");
            let target = self.fields.entry(name.clone()).or_default();
            let meta = self.keyed.entry(name).or_default();
            meta.resize_with(target.len(), MessageMeta::default);
            let mut incoming = row.keyed.remove(&field).unwrap_or_default();
            incoming.resize_with(messages.len(), MessageMeta::default);
            target.extend(messages);
            meta.extend(incoming);
        }
    }

    /// Merge in every message of `other` that this set does not already hold verbatim
    /// against the same field (translation metadata travels with it). Not public API: the
    /// changeset uses it to re-run per-field rules over values that may already have been
    /// checked, without doubling an error.
    #[doc(hidden)]
    pub fn absorb_new(&mut self, other: &ValidationErrors) {
        for (field, msgs) in &other.fields {
            let metas = other.keyed.get(field);
            for (i, message) in msgs.iter().enumerate() {
                if self
                    .fields
                    .get(field)
                    .is_some_and(|have| have.contains(message))
                {
                    continue;
                }
                let meta = metas.and_then(|m| m.get(i)).cloned().unwrap_or_default();
                self.fields
                    .entry(field.clone())
                    .or_default()
                    .push(message.clone());
                self.keyed.entry(field.clone()).or_default().push(meta);
            }
        }
    }

    /// Keep, among the messages recorded against `field`, only those whose
    /// translation key satisfies `keep` (`None` = a custom [`add`](Self::add) or
    /// [`add_message`](Self::add_message) message). Rendered text and metadata are removed in lockstep, so surviving
    /// messages still [`localized`](Self::localized)-translate; the field disappears
    /// entirely when nothing survives. A deserialized set carries no metadata (the
    /// wire form is `field: [messages]`), so its messages count as custom.
    pub fn retain_keyed(&mut self, field: &str, mut keep: impl FnMut(Option<&str>) -> bool) {
        let Some(msgs) = self.fields.get_mut(field) else {
            return;
        };
        let meta = self.keyed.entry(field.to_string()).or_default();
        meta.resize_with(msgs.len(), MessageMeta::default);
        // An app message (`add_message`) is custom: its key is the app's own id and must never
        // match a built-in key such as `blank`.
        let kept: Vec<bool> = meta
            .iter()
            .map(|m| keep(if m.app { None } else { m.key.as_deref() }))
            .collect();
        let mut flags = kept.iter();
        msgs.retain(|_| *flags.next().expect("flags parallel to messages"));
        let mut flags = kept.iter();
        meta.retain(|_| *flags.next().expect("flags parallel to metadata"));
        if msgs.is_empty() {
            self.fields.remove(field);
            self.keyed.remove(field);
        }
    }

    /// Re-render the **built-in** messages through a translation `resolve` function,
    /// returning a new set. For each message that carries a key, `resolve(key, &args)` is
    /// called; `Some(translated)` replaces the default text, `None` keeps it. Custom
    /// messages (from [`add`](Self::add)) have no key and are always kept verbatim.
    ///
    /// `resolve` is a closure, not a concrete translator, so this stays free of any i18n
    /// dependency: `onrush-i18n` provides a ready-made resolver over a Fluent catalog
    /// (`Translator::localize_errors`), and apps can pass their own.
    pub fn localized<F>(&self, resolve: F) -> ValidationErrors
    where
        F: Fn(&str, &[(&str, &str)]) -> Option<String>,
    {
        self.localized_messages(resolve, |_, _| None)
    }

    /// [`localized`](Self::localized), and the **app** messages too (see
    /// [`add_message`](Self::add_message)): `app(key, args)` receives the full catalogue id of
    /// the app. `None` keeps the English default.
    pub fn localized_messages<F, G>(&self, builtin: F, app: G) -> ValidationErrors
    where
        F: Fn(&str, &[(&str, &str)]) -> Option<String>,
        G: Fn(&str, &[(&str, &str)]) -> Option<String>,
    {
        let mut out = ValidationErrors::new();
        for (field, msgs) in &self.fields {
            let metas = self.keyed.get(field);
            for (i, msg) in msgs.iter().enumerate() {
                let meta = metas.and_then(|m| m.get(i)).cloned().unwrap_or_default();
                let text = match &meta.key {
                    Some(key) => {
                        let argrefs: Vec<(&str, &str)> = meta
                            .args
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.as_str()))
                            .collect();
                        let found = if meta.app {
                            app(key, &argrefs)
                        } else {
                            builtin(key, &argrefs)
                        };
                        found.unwrap_or_else(|| msg.clone())
                    }
                    None => msg.clone(),
                };
                out.fields.entry(field.clone()).or_default().push(text);
                out.keyed.entry(field.clone()).or_default().push(meta);
            }
        }
        out
    }

    /// Turn a non-empty set into [`Error::Validation`]; an empty set into `Ok(())`.
    pub fn into_result(self) -> Result<()> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(Error::Validation(self))
        }
    }
}

impl PartialEq for ValidationErrors {
    /// Equality is by rendered messages (the public, serialized shape); the parallel
    /// translation metadata is an implementation detail.
    fn eq(&self, other: &Self) -> bool {
        self.fields == other.fields
    }
}
impl Eq for ValidationErrors {}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (field, msgs) in &self.fields {
            for msg in msgs {
                if !first {
                    write!(f, ", ")?;
                }
                write!(f, "{field} {msg}")?;
                first = false;
            }
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

impl From<ValidationErrors> for Error {
    fn from(e: ValidationErrors) -> Self {
        Error::Validation(e)
    }
}

// Common interop conversions so `?` Just Works in user code.
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::BadRequest(format!("invalid JSON: {e}"))
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Internal(anyhow::Error::new(e))
    }
}

/// Any [`anyhow::Error`] becomes an [`Error::Internal`], so a helper that returns
/// `anyhow::Result<T>` composes with framework code via `?` without a hand-written
/// conversion. The status is `500` and the message stays server-side — appropriate
/// for the "unexpected, unclassified" failures anyhow is used for.
impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Error::Internal(e)
    }
}

/// Ergonomic context-adding for fallible calls, mirroring [`anyhow::Context`], that
/// lands the result in [`Error::Internal`] with the source chain preserved.
///
/// This replaces the framework's most common error boilerplate —
/// `foo().map_err(|e| Error::internal(format!("doing X: {e}")))?` — with
/// `foo().context("doing X")?`, and keeps the underlying error as a `source` rather
/// than flattening it into a string. Use [`with_context`](Context::with_context) when
/// the message is expensive to build (it is only computed on the error path).
///
/// ```
/// use onrush_core::error::{Context, Result};
///
/// fn read_config(path: &str) -> Result<String> {
///     std::fs::read_to_string(path).with_context(|| format!("reading config {path}"))
/// }
/// ```
///
/// Reach for this on *foreign* errors (IO, drivers, third-party crates). Calling it on
/// a `Result` that already carries a framework [`Error`] would demote that error to
/// `Internal` (losing its status), same as `anyhow`'s own `Context`.
pub trait Context<T> {
    /// Wrap the error with `context`, converting it into [`Error::Internal`].
    fn context<C>(self, context: C) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static;

    /// Like [`context`](Context::context), but the message is built lazily and only
    /// when there is an error.
    fn with_context<C, F>(self, f: F) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C;
}

impl<T, E> Context<T> for std::result::Result<T, E>
where
    E: Into<anyhow::Error>,
{
    fn context<C>(self, context: C) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
    {
        self.map_err(|e| Error::Internal(e.into().context(context)))
    }

    fn with_context<C, F>(self, f: F) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.map_err(|e| Error::Internal(e.into().context(f())))
    }
}

impl<T> Context<T> for Option<T> {
    fn context<C>(self, context: C) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
    {
        self.ok_or_else(|| Error::internal(context))
    }

    fn with_context<C, F>(self, f: F) -> Result<T>
    where
        C: fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.ok_or_else(|| Error::internal(f()))
    }
}

mod response;
pub use response::{ErrorContext, ErrorKind, PendingErrorPage};

#[cfg(test)]
mod tests {
    #[test]
    fn cli_line_is_the_plain_advice_of_a_refusal_only() {
        assert_eq!(Error::refusal("set X").cli_line(), "set X");
        assert_eq!(Error::internal("boom").cli_line(), "internal error: boom");
        assert_eq!(Error::bad_request("no").cli_line(), "bad request: no");
    }

    /// R7-10: `{:?}` is what `fn main() -> Result<()>` prints. A refusal is plain advice. A
    /// real internal error keeps its label, and the other variants keep the derived form.
    #[test]
    fn a_refusal_debug_prints_plain_advice_and_a_bug_keeps_its_label() {
        let refusal = Error::refusal("table `t` lacks column `c`: run `rush db diff`");
        assert!(refusal.is_refusal());
        assert_eq!(
            format!("{refusal:?}"),
            "table `t` lacks column `c`: run `rush db diff`"
        );
        // Display and the status are those of any internal error.
        assert_eq!(refusal.status_code(), 500);
        assert_eq!(
            refusal.to_string(),
            "internal error: table `t` lacks column `c`: run `rush db diff`"
        );
        let bug = Error::internal("boom");
        assert!(!bug.is_refusal());
        assert!(format!("{bug:?}").starts_with("Internal("), "{bug:?}");
        // Context that anyhow adds to a refusal stays in the text, and it stays a refusal.
        let wrapped = match Error::refusal("run `rush db diff`") {
            Error::Internal(inner) => Error::Internal(inner.context("booting")),
            _ => unreachable!(),
        };
        assert!(wrapped.is_refusal());
        assert_eq!(format!("{wrapped:?}"), "booting: run `rush db diff`");
        assert_eq!(format!("{:?}", Error::not_found("x")), "NotFound(\"x\")");
        assert_eq!(
            format!("{:?}", Error::bad_request("y")),
            "BadRequest(\"y\")"
        );
    }

    #[test]
    fn args_fill_the_placeholders_of_the_default_text() {
        let m = MessageKey::new("k", "Pay { $due } of {$total}, { $none } or { $due }.")
            .arg("due", "5.00")
            .arg("total", 12);
        assert_eq!(m.default_text(), "Pay 5.00 of 12, { $none } or 5.00.");
        // Without an argument, and with other braces, the text is unchanged.
        assert_eq!(
            MessageKey::new("k", "a { $x } {").default_text(),
            "a { $x } {"
        );
        assert_eq!(
            MessageKey::new("k", "{ -brand } { \"q\" }")
                .arg("x", 1)
                .default_text(),
            "{ -brand } { \"q\" }"
        );
        // The values are text, never markup rules: a `{ $y }` inside a value stays.
        let n = MessageKey::new("k", "{ $a }").arg("a", "{ $a }");
        assert_eq!(n.default_text(), "{ $a }");
        // A selector is not English text: it stays, and nothing panics. Multi-byte text is kept.
        let s = MessageKey::new("k", "{ $n -> [one] żółw *[other] { $n } żółwie }").arg("n", 2);
        assert_eq!(s.default_text(), "{ $n -> [one] żółw *[other] 2 żółwie }");
        assert_eq!(
            MessageKey::new("k", "}{ $x").arg("x", 1).default_text(),
            "}{ $x"
        );
    }

    #[test]
    fn public_detail_drops_the_variant_prefix() {
        use super::Error;
        let e = Error::not_found("the post");
        assert_eq!(e.public_detail(), Some("the post"));
        assert_eq!(e.to_string(), "not found: the post");
        assert_eq!(Error::internal("x").public_detail(), None);
        assert_eq!(Error::Validation(Default::default()).public_detail(), None);
    }

    use super::*;

    #[test]
    fn status_codes_map_as_documented() {
        assert_eq!(Error::bad_request("x").status_code(), 400);
        assert_eq!(Error::unauthorized("x").status_code(), 401);
        assert_eq!(Error::forbidden("x").status_code(), 403);
        assert_eq!(Error::not_found("x").status_code(), 404);
        assert_eq!(Error::conflict("x").status_code(), 409);
        assert_eq!(Error::payload_too_large("x").status_code(), 413);
        assert_eq!(Error::internal("x").status_code(), 500);
    }

    #[test]
    fn internal_errors_are_not_public() {
        assert!(!Error::internal("db password is hunter2").is_public());
        assert!(Error::not_found("user").is_public());
    }

    #[test]
    fn context_wraps_foreign_error_as_internal_and_keeps_the_chain() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        let err = std::result::Result::<(), _>::Err(io)
            .context("loading the secret key")
            .unwrap_err();

        assert_eq!(err.status_code(), 500);
        assert!(!err.is_public());
        // The alternate Display walks the whole chain: context then root cause.
        let shown = err.to_string();
        assert!(shown.contains("loading the secret key"), "{shown}");
        assert!(shown.contains("no such file"), "{shown}");
    }

    #[test]
    fn with_context_message_is_lazy_and_only_built_on_error() {
        let mut built = false;
        let _ok: Result<i32> =
            std::result::Result::<i32, std::io::Error>::Ok(7).with_context(|| {
                built = true;
                "should not run"
            });
        assert!(!built, "context closure must not run on the Ok path");
    }

    #[test]
    fn option_context_turns_none_into_internal() {
        let err = None::<i32>.context("expected a value").unwrap_err();
        assert_eq!(err.status_code(), 500);
        assert!(err.to_string().contains("expected a value"));
    }

    #[test]
    fn anyhow_error_flows_in_via_question_mark() {
        fn boom() -> anyhow::Result<()> {
            anyhow::bail!("kaboom")
        }
        fn framework() -> Result<()> {
            boom()?;
            Ok(())
        }
        let err = framework().unwrap_err();
        assert_eq!(err.status_code(), 500);
        assert!(err.to_string().contains("kaboom"));
    }

    #[test]
    fn validation_errors_accumulate_per_field() {
        let mut errs = ValidationErrors::new();
        errs.add("email", "can't be blank")
            .add("email", "is invalid");
        errs.add("age", "must be positive");

        assert_eq!(errs.len(), 2);
        assert_eq!(errs.get("email").unwrap().len(), 2);
        assert_eq!(errs.get("age").unwrap(), &["must be positive".to_string()]);
        assert!(errs.get("missing").is_none());
    }

    #[test]
    fn empty_validation_into_result_is_ok() {
        assert!(ValidationErrors::new().into_result().is_ok());
    }

    #[test]
    fn nonempty_validation_into_result_is_err() {
        let mut errs = ValidationErrors::new();
        errs.add_base("something went wrong");
        let err = errs.into_result().unwrap_err();
        assert_eq!(err.status_code(), 422);
    }

    #[test]
    fn validation_errors_round_trip_through_json() {
        let mut errs = ValidationErrors::new();
        errs.add("name", "can't be blank");
        let json = serde_json::to_string(&errs).unwrap();
        let back: ValidationErrors = serde_json::from_str(&json).unwrap();
        assert_eq!(errs, back);
    }

    #[test]
    fn an_app_message_key_localizes_with_args_and_keeps_its_english_default() {
        let msg = MessageKey::new("orders-too-big", "Too big (max 5).").arg("max", 5);
        let mut errs = ValidationErrors::new();
        errs.add_message("size", msg.clone());
        errs.add_keyed("name", "blank", vec![], "can't be blank");
        // The wire form is the English default.
        assert_eq!(errs.get("size").unwrap(), ["Too big (max 5)."]);
        let pl = errs.localized_messages(
            |key, _| (key == "blank").then(|| "puste".to_string()),
            |id, args| {
                assert_eq!(args, [("max", "5")]);
                (id == "orders-too-big").then(|| "Za duże (max 5).".to_string())
            },
        );
        assert_eq!(pl.get("size").unwrap(), ["Za duże (max 5)."]);
        assert_eq!(pl.get("name").unwrap(), ["puste"]);
        // `localized` leaves an app message alone: a built-in resolver never sees its key.
        let only_builtin = errs.localized(|_, _| Some("X".to_string()));
        assert_eq!(only_builtin.get("size").unwrap(), ["Too big (max 5)."]);
        // The key survives `absorb_new` (the changeset re-runs rules over its errors).
        let mut merged = ValidationErrors::new();
        merged.absorb_new(&errs);
        let again = merged.localized_messages(|_, _| None, |_, _| Some("ok".to_string()));
        assert_eq!(again.get("size").unwrap(), ["ok"]);
    }

    #[test]
    fn an_app_key_never_matches_a_built_in_key_in_retain_keyed() {
        // The changeset drops `blank` for an unsent field on an update. An app message whose
        // own id happens to be `blank` is custom and must survive.
        let mut errs = ValidationErrors::new();
        errs.add_keyed("title", "blank", vec![], "can't be blank");
        errs.add_message("title", MessageKey::new("blank", "Pick a better title."));
        errs.retain_keyed("title", |key| key != Some("blank"));
        assert_eq!(errs.get("title").unwrap(), ["Pick a better title."]);
    }

    #[test]
    fn a_keyed_refusal_is_a_403_with_the_english_default() {
        let e = Error::forbidden_key(MessageKey::new("k", "Managers only."));
        assert_eq!(e.status_code(), 403);
        assert_eq!(e.refusal_reason(), Some("Managers only."));
        assert_eq!(e.refusal_key().unwrap().key(), "k");
        assert_eq!(e.public_detail(), Some("Managers only."));
        assert_eq!(e.to_string(), "forbidden: Managers only.");
        assert!(Error::forbidden("x").refusal_key().is_none());
        let invalid = Error::invalid_key(MessageKey::new("k2", "Nope."));
        let Error::Validation(errs) = invalid else {
            panic!("a validation error")
        };
        assert_eq!(errs.get(ValidationErrors::BASE).unwrap(), ["Nope."]);
    }

    #[test]
    fn validation_display_names_fields_and_messages() {
        let mut errs = ValidationErrors::new();
        errs.add("name", "can't be blank");
        errs.add("name", "is too short");
        errs.add(ValidationErrors::BASE, "Nope.");
        let text = Error::Validation(errs).to_string();
        assert_eq!(
            text,
            "validation failed: _base: Nope.; name: can't be blank, is too short"
        );
        assert_eq!(
            Error::Validation(ValidationErrors::new()).to_string(),
            "validation failed"
        );
    }

    #[test]
    fn validation_display_is_bounded() {
        let mut errs = ValidationErrors::new();
        for i in 0..60 {
            errs.add(format!("field_{i:02}"), "is not a valid value");
        }
        let text = Error::Validation(errs).to_string();
        assert!(text.chars().count() < 360, "{} chars", text.chars().count());
        assert!(text.contains("more field(s))"), "{text}");
        let mut one = ValidationErrors::new();
        one.add("a", "x".repeat(2000));
        let text = Error::Validation(one).to_string();
        assert!(text.chars().count() <= 301, "{}", text.chars().count());
    }

    #[test]
    fn keyed_messages_render_english_by_default_and_localize_on_demand() {
        let mut errs = ValidationErrors::new();
        errs.add_keyed("title", "blank", vec![], "can't be blank");
        errs.add_keyed(
            "title",
            "too_short",
            vec![("count", "3".to_string())],
            "should be at least 3 character(s)",
        );
        errs.add("title", "is reserved"); // custom — no key

        // Back-compat: `get()` and serialization still show the English defaults.
        assert_eq!(
            errs.get("title").unwrap(),
            &[
                "can't be blank".to_string(),
                "should be at least 3 character(s)".to_string(),
                "is reserved".to_string(),
            ]
        );

        // `localized` translates known keys (with args), passes through keys the resolver
        // doesn't know, and never rewrites custom (keyless) messages.
        let localized = errs.localized(|key, args| match key {
            "blank" => Some("nie może być puste".to_string()),
            "too_short" => {
                let count = args
                    .iter()
                    .find(|(k, _)| *k == "count")
                    .map(|(_, v)| *v)
                    .unwrap_or("?");
                Some(format!("za krótkie (min {count})"))
            }
            _ => None,
        });
        assert_eq!(
            localized.get("title").unwrap(),
            &[
                "nie może być puste".to_string(),
                "za krótkie (min 3)".to_string(),
                "is reserved".to_string(),
            ]
        );
    }
}
