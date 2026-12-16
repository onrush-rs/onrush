//! The message itself: [`Mailbox`] addresses and the [`Email`] builder, plus a
//! small, dependency-light RFC 5322 / MIME renderer ([`Email::to_rfc822`]) that
//! every transport adapter shares.
//!
//! The renderer is deliberately modest — it handles the common cases (a plain-text
//! mail, an HTML mail, or a `multipart/alternative` carrying both), switches to
//! `multipart/mixed`/`multipart/related` when attachments or inline (`cid:`) images
//! are present, and encodes non-ASCII subjects and display names as RFC 2047
//! "encoded-words". It is not an exhaustive MIME implementation; an adapter that
//! wants richer messages can read [`Email`]'s public fields and build its own
//! representation (e.g. map them onto a provider's JSON API).

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use onrush_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// An email address with an optional display name — the `"Ada <ada@example.com>"`
/// you put in a `From`/`To`/`Cc` header.
///
/// Build one explicitly with [`Mailbox::new`] / [`Mailbox::named`], or rely on the
/// `Into<Mailbox>` conversions the builder methods accept:
///
/// ```
/// use onrush_mailer::Mailbox;
/// let bare: Mailbox = "ada@example.com".into();
/// let named: Mailbox = ("Ada Lovelace", "ada@example.com").into();
/// let parsed: Mailbox = "Ada Lovelace <ada@example.com>".into();
/// assert_eq!(bare.address, "ada@example.com");
/// assert_eq!(named.name.as_deref(), Some("Ada Lovelace"));
/// assert_eq!(parsed.address, "ada@example.com");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mailbox {
    /// The optional display name shown to recipients.
    pub name: Option<String>,
    /// The bare address (`local@domain`).
    pub address: String,
}

impl Mailbox {
    /// A mailbox with just an address and no display name.
    pub fn new(address: impl Into<String>) -> Self {
        Mailbox {
            name: None,
            address: address.into(),
        }
    }

    /// A mailbox with a display name and an address.
    pub fn named(name: impl Into<String>, address: impl Into<String>) -> Self {
        Mailbox {
            name: Some(name.into()),
            address: address.into(),
        }
    }

    /// The address' domain (everything after the last `@`), if any.
    pub fn domain(&self) -> Option<&str> {
        self.address.rsplit_once('@').map(|(_, d)| d)
    }
}

impl From<&str> for Mailbox {
    /// Parse `"Name <addr>"` or a bare `"addr"`. Whitespace and surrounding quotes
    /// on the name are trimmed. This is best-effort, not a full RFC 5322 parser.
    fn from(s: &str) -> Self {
        let s = s.trim();
        if let (Some(lt), Some(gt)) = (s.find('<'), s.rfind('>'))
            && lt < gt
        {
            let address = s[lt + 1..gt].trim().to_string();
            let name = s[..lt].trim().trim_matches('"').trim().to_string();
            return if name.is_empty() {
                Mailbox::new(address)
            } else {
                Mailbox::named(name, address)
            };
        }
        Mailbox::new(s.to_string())
    }
}

impl From<String> for Mailbox {
    fn from(s: String) -> Self {
        Mailbox::from(s.as_str())
    }
}

impl From<&String> for Mailbox {
    fn from(s: &String) -> Self {
        Mailbox::from(s.as_str())
    }
}

impl From<(&str, &str)> for Mailbox {
    fn from((name, address): (&str, &str)) -> Self {
        Mailbox::named(name, address)
    }
}

impl From<(String, String)> for Mailbox {
    fn from((name, address): (String, String)) -> Self {
        Mailbox::named(name, address)
    }
}

impl fmt::Display for Mailbox {
    /// The header form: `Display Name <addr>` (name quoted/encoded as needed), or
    /// the bare address when there is no name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.name {
            Some(name) if !name.is_empty() => {
                write!(f, "{} <{}>", encode_display_name(name), self.address)
            }
            _ => f.write_str(&self.address),
        }
    }
}

/// How an [`Attachment`] is presented: a downloadable file, or content embedded in
/// the message and referenced from the HTML body by `Content-ID` (`cid:`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Disposition {
    /// A file the recipient sees as a download.
    Attachment,
    /// Embedded content (typically an image) referenced from the HTML as
    /// `<img src="cid:the-id">`.
    Inline,
}

/// A file or inline part carried in the message body. Build via
/// [`Email::attach`] / [`Email::attach_inline`], or construct directly and pass to
/// [`Email::attachment`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// The name shown to the recipient / used in `Content-Disposition; filename=`.
    pub filename: String,
    /// The MIME type, e.g. `application/pdf`, `image/png`.
    pub content_type: String,
    /// The raw bytes. Serialized as a base64 string (see `crate::b64`).
    #[serde(with = "crate::b64")]
    pub content: Vec<u8>,
    /// Download vs. embedded.
    pub disposition: Disposition,
    /// The `cid` token (no angle brackets) for an [`Inline`](Disposition::Inline)
    /// part; `None` for a plain attachment.
    pub content_id: Option<String>,
}

/// A complete email, assembled with chained builder methods.
///
/// ```
/// use onrush_mailer::Email;
/// let email = Email::new()
///     .from(("My App", "no-reply@example.com"))
///     .to("user@example.com")
///     .subject("Welcome!")
///     .text("Thanks for signing up.")
///     .html("<p>Thanks for signing up.</p>");
/// assert_eq!(email.recipients().len(), 1);
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Email {
    /// The sender. May be left unset and filled in from the mailer's default `from`.
    pub from: Option<Mailbox>,
    /// Primary recipients.
    pub to: Vec<Mailbox>,
    /// Carbon-copy recipients.
    pub cc: Vec<Mailbox>,
    /// Blind carbon-copy recipients. Kept out of the rendered headers — they are
    /// passed to the transport's envelope only.
    pub bcc: Vec<Mailbox>,
    /// Where replies should go, if different from `from`.
    pub reply_to: Option<Mailbox>,
    /// The subject line.
    pub subject: String,
    /// The plain-text body, if any.
    pub text_body: Option<String>,
    /// The HTML body, if any.
    pub html_body: Option<String>,
    /// Extra headers, in insertion order. Headers the renderer manages itself
    /// (`Date`, `From`, `Subject`, …) are ignored here so they can't be duplicated.
    pub headers: Vec<(String, String)>,
    /// File and inline attachments. Empty by default; when non-empty the renderer
    /// switches to a `multipart/mixed` (and `multipart/related` for inline parts)
    /// structure. See [`to_rfc822`](Self::to_rfc822).
    pub attachments: Vec<Attachment>,
}

impl Email {
    /// An empty email; fill it in with the builder methods.
    pub fn new() -> Self {
        Email::default()
    }

    /// Set the sender.
    pub fn from(mut self, mailbox: impl Into<Mailbox>) -> Self {
        self.from = Some(mailbox.into());
        self
    }

    /// Add a primary (`To`) recipient. Call repeatedly to add several.
    pub fn to(mut self, mailbox: impl Into<Mailbox>) -> Self {
        self.to.push(mailbox.into());
        self
    }

    /// Add a carbon-copy (`Cc`) recipient.
    pub fn cc(mut self, mailbox: impl Into<Mailbox>) -> Self {
        self.cc.push(mailbox.into());
        self
    }

    /// Add a blind-carbon-copy (`Bcc`) recipient.
    pub fn bcc(mut self, mailbox: impl Into<Mailbox>) -> Self {
        self.bcc.push(mailbox.into());
        self
    }

    /// Set the `Reply-To` address.
    pub fn reply_to(mut self, mailbox: impl Into<Mailbox>) -> Self {
        self.reply_to = Some(mailbox.into());
        self
    }

    /// Set the subject line.
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = subject.into();
        self
    }

    /// Set the plain-text body.
    pub fn text(mut self, body: impl Into<String>) -> Self {
        self.text_body = Some(body.into());
        self
    }

    /// Set the HTML body.
    pub fn html(mut self, body: impl Into<String>) -> Self {
        self.html_body = Some(body.into());
        self
    }

    /// Add an arbitrary header (e.g. `X-Mailer`). Headers the renderer manages
    /// itself are ignored, and a name that isn't a legal field name (one with
    /// spaces, control characters, `:`, or non-ASCII bytes) is dropped at render
    /// time, so a crafted name can't smuggle in an extra header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Attach a file, shown to the recipient as a download.
    pub fn attach(
        mut self,
        filename: impl Into<String>,
        content_type: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        self.attachments.push(Attachment {
            filename: filename.into(),
            content_type: content_type.into(),
            content: content.into(),
            disposition: Disposition::Attachment,
            content_id: None,
        });
        self
    }

    /// Embed an inline part (typically an image) referenced from the HTML body as
    /// `<img src="cid:CONTENT_ID">`. `content_id` is the `cid` token (no `<>`).
    pub fn attach_inline(
        mut self,
        content_id: impl Into<String>,
        content_type: impl Into<String>,
        content: impl Into<Vec<u8>>,
    ) -> Self {
        let content_id = content_id.into();
        self.attachments.push(Attachment {
            filename: content_id.clone(),
            content_type: content_type.into(),
            content: content.into(),
            disposition: Disposition::Inline,
            content_id: Some(content_id),
        });
        self
    }

    /// Push a fully-built [`Attachment`] (escape hatch for adapters / tests).
    pub fn attachment(mut self, attachment: Attachment) -> Self {
        self.attachments.push(attachment);
        self
    }

    /// Every envelope recipient — `to` then `cc` then `bcc` — in order.
    pub fn recipients(&self) -> Vec<&Mailbox> {
        self.to.iter().chain(&self.cc).chain(&self.bcc).collect()
    }

    /// Reject an email that can't be delivered: it must have a sender and at least
    /// one recipient. [`Mailer::deliver`](crate::Mailer::deliver) calls this for you
    /// (after applying any default `from`).
    pub fn validate(&self) -> Result<()> {
        if self.from.is_none() {
            return Err(Error::internal(
                "email has no sender — set `from`, or give the Mailer a default_from \
                 (a `Config::manage_override(Mailer::new(..))` in a test replaces the Mailer of \
                 the app, its default_from included: add `.with_default_from(..)` to the double, \
                 or build it with `manage_override_with` and `Mailer::with_adapter`)",
            ));
        }
        if self.to.is_empty() && self.cc.is_empty() && self.bcc.is_empty() {
            return Err(Error::internal(
                "email has no recipients — set at least one of to / cc / bcc",
            ));
        }
        for mailbox in self
            .from
            .iter()
            .chain(self.reply_to.iter())
            .chain(self.to.iter())
            .chain(self.cc.iter())
            .chain(self.bcc.iter())
        {
            let address = &mailbox.address;
            if address.is_empty()
                || address.starts_with('-')
                || address.chars().any(|c| {
                    c.is_whitespace() || c.is_control() || matches!(c, ',' | ';' | '<' | '>')
                })
            {
                return Err(Error::internal("invalid email mailbox address"));
            }
        }
        Ok(())
    }

    /// Apply the same custom-header policy to every transport.
    pub(crate) fn sanitized_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .filter(|(name, _)| !is_managed_header(name) && is_valid_header_name(name))
            .map(|(name, value)| (name.clone(), strip_header_controls(value)))
            .collect()
    }

    /// Render the message as an RFC 5322 string with CRLF line endings, ready to
    /// hand to a transport (e.g. piped to `sendmail`, or sent as the `DATA` of an
    /// SMTP session). `Bcc` recipients are intentionally **not** written into the
    /// headers — pass them via the envelope (see [`recipients`](Self::recipients)).
    pub fn to_rfc822(&self) -> String {
        let mut out = String::new();

        header(&mut out, "Date", &now_rfc2822());
        if let Some(from) = &self.from {
            header(&mut out, "From", &from.to_string());
        }
        if let Some(reply_to) = &self.reply_to {
            header(&mut out, "Reply-To", &reply_to.to_string());
        }
        if !self.to.is_empty() {
            header(&mut out, "To", &join_mailboxes(&self.to));
        }
        if !self.cc.is_empty() {
            header(&mut out, "Cc", &join_mailboxes(&self.cc));
        }
        header(&mut out, "Subject", &encode_header_text(&self.subject));
        header(
            &mut out,
            "Message-ID",
            &message_id(self.from.as_ref().and_then(Mailbox::domain)),
        );
        for (name, value) in self.sanitized_headers() {
            header(&mut out, &name, &value);
        }
        out.push_str("MIME-Version: 1.0\r\n");

        if self.attachments.is_empty() {
            out.push_str(&self.body_entity());
        } else {
            self.push_multipart_with_attachments(&mut out);
        }

        out
    }

    /// The message's *body* as a standalone MIME entity string (its own
    /// `Content-Type` header, blank line, and content). Either a single part or a
    /// `multipart/alternative`. This is exactly what `to_rfc822` emitted inline
    /// before attachments existed, so a message with no attachments is byte-identical.
    fn body_entity(&self) -> String {
        let mut out = String::new();
        match (&self.text_body, &self.html_body) {
            (Some(text), Some(html)) => {
                let boundary = boundary();
                out.push_str(&format!(
                    "Content-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n"
                ));
                out.push_str("This is a multi-part message in MIME format.\r\n");
                push_part(&mut out, &boundary, "text/plain", text);
                push_part(&mut out, &boundary, "text/html", html);
                out.push_str(&format!("--{boundary}--\r\n"));
            }
            (Some(text), None) => push_single(&mut out, "text/plain", text),
            (None, Some(html)) => push_single(&mut out, "text/html", html),
            (None, None) => push_single(&mut out, "text/plain", ""),
        }
        out
    }

    /// The MIME type of [`body_entity`](Self::body_entity)'s root part — what a
    /// `multipart/related` wrapping it should name in its RFC 2387 `type=` parameter.
    fn body_content_type(&self) -> &'static str {
        match (&self.text_body, &self.html_body) {
            (Some(_), Some(_)) => "multipart/alternative",
            (None, Some(_)) => "text/html",
            _ => "text/plain",
        }
    }

    /// Render the body plus attachments into `out`, spec-correctly:
    /// `multipart/mixed` [ `multipart/related` ( body + inline ) ] + file parts.
    /// The `related` wrapper is skipped when there are no inline parts; the `mixed`
    /// wrapper is skipped when there are no file attachments.
    fn push_multipart_with_attachments(&self, out: &mut String) {
        let inline: Vec<&Attachment> = self
            .attachments
            .iter()
            .filter(|a| a.disposition == Disposition::Inline)
            .collect();
        let files: Vec<&Attachment> = self
            .attachments
            .iter()
            .filter(|a| a.disposition == Disposition::Attachment)
            .collect();

        // The body, optionally wrapped with inline parts in a multipart/related.
        let related_or_body: String = if inline.is_empty() {
            self.body_entity()
        } else {
            let rb = boundary();
            // `type=` (RFC 2387) names the root part's MIME type, so a strict reader
            // knows which part to render without having to guess from order.
            let root_type = self.body_content_type();
            let mut s = format!(
                "Content-Type: multipart/related; boundary=\"{rb}\"; type=\"{root_type}\"\r\n\r\n"
            );
            s.push_str(&format!("--{rb}\r\n"));
            s.push_str(&self.body_entity());
            for &att in &inline {
                s.push_str(&format!("--{rb}\r\n"));
                s.push_str(&render_attachment_part(att));
            }
            s.push_str(&format!("--{rb}--\r\n"));
            s
        };

        if files.is_empty() {
            // No file attachments: the related (or bare body) is the top-level entity.
            out.push_str(&related_or_body);
        } else {
            let mb = boundary();
            out.push_str(&format!(
                "Content-Type: multipart/mixed; boundary=\"{mb}\"\r\n\r\n"
            ));
            out.push_str(&format!("--{mb}\r\n"));
            out.push_str(&related_or_body);
            for &att in &files {
                out.push_str(&format!("--{mb}\r\n"));
                out.push_str(&render_attachment_part(att));
            }
            out.push_str(&format!("--{mb}--\r\n"));
        }
    }
}

// --- Rendering helpers -------------------------------------------------------

/// Write `Name: value\r\n`. The choke point for every header the renderer emits:
/// both the name and the value are stripped of CR / LF / NUL first, so an
/// attacker-controlled subject, display name, address, or custom-header name can't
/// inject extra headers or terminate the message early (header-injection / SMTP
/// smuggling). Callers that accept *user-supplied* names also gate on
/// [`is_valid_header_name`], which rejects a crafted name outright.
fn header(out: &mut String, name: &str, value: &str) {
    out.push_str(&strip_header_controls(name));
    out.push_str(": ");
    out.push_str(&strip_header_controls(value));
    out.push_str("\r\n");
}

/// One body part of a `multipart/alternative` message.
fn push_part(out: &mut String, boundary: &str, content_type: &str, body: &str) {
    out.push_str(&format!("--{boundary}\r\n"));
    out.push_str(&format!("Content-Type: {content_type}; charset=utf-8\r\n"));
    out.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");
    out.push_str(&normalize_newlines(body));
    out.push_str("\r\n");
}

/// A non-multipart body.
fn push_single(out: &mut String, content_type: &str, body: &str) {
    out.push_str(&format!("Content-Type: {content_type}; charset=utf-8\r\n"));
    out.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");
    out.push_str(&normalize_newlines(body));
    out.push_str("\r\n");
}

/// One attachment as a MIME entity: its headers, a blank line, then the base64 body
/// wrapped at 76 columns. The caller writes the `--boundary\r\n` delimiter before it.
fn render_attachment_part(att: &Attachment) -> String {
    let filename = encode_filename(&att.filename);
    let content_type = sanitize_content_type(&att.content_type);
    let mut out = String::new();
    out.push_str(&format!(
        "Content-Type: {content_type}; name=\"{filename}\"\r\n"
    ));
    out.push_str("Content-Transfer-Encoding: base64\r\n");
    match att.disposition {
        Disposition::Attachment => {
            out.push_str(&format!(
                "Content-Disposition: attachment; filename=\"{filename}\"\r\n"
            ));
        }
        Disposition::Inline => {
            out.push_str(&format!(
                "Content-Disposition: inline; filename=\"{filename}\"\r\n"
            ));
            if let Some(cid) = &att.content_id {
                out.push_str(&format!("Content-ID: <{}>\r\n", sanitize_content_id(cid)));
            }
        }
    }
    out.push_str("\r\n");
    out.push_str(&wrap_base64(&att.content));
    out
}

/// Keep `content_type` only if it has a legal `type/subtype` shape (RFC 2045); fall
/// back to a safe, generic type otherwise. Callers pass this straight into
/// `Content-Type: {content_type}; name="…"` unquoted, so a value carrying a stray
/// `"`, `;`, `<`, or `>` (e.g. forwarded from unvalidated user input) can't produce a
/// malformed header — it's replaced wholesale rather than partially cleaned.
fn sanitize_content_type(content_type: &str) -> &str {
    if is_valid_content_type(content_type) {
        content_type
    } else {
        "application/octet-stream"
    }
}

/// `type/subtype`, both sides non-empty RFC 2045 `token`s: printable ASCII other
/// than the `tspecials` (`()<>@,;:\"/[]?=`) and space.
fn is_valid_content_type(s: &str) -> bool {
    match s.split_once('/') {
        Some((ty, subtype)) => is_mime_token(ty) && is_mime_token(subtype),
        None => false,
    }
}

fn is_mime_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b'(' | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b':'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                )
        })
}

/// A `Content-ID` token safe inside the `<...>` wrapper: control-stripped, plus
/// `<`, `>`, and `"` removed (they'd break out of the wrapper or the header).
fn sanitize_content_id(cid: &str) -> String {
    strip_header_controls(cid)
        .chars()
        .filter(|&c| c != '<' && c != '>' && c != '"')
        .collect()
}

/// A filename safe for a quoted `filename="…"` param: control-stripped, and either an
/// escaped ASCII string or an RFC 2047 encoded-word when non-ASCII. This reuses the
/// same injection guards subjects and display names get.
fn encode_filename(name: &str) -> String {
    let clean = strip_header_controls(name);
    if clean.is_ascii() {
        clean.replace('\\', "\\\\").replace('"', "\\\"")
    } else {
        encode_word(&clean)
    }
}

/// base64-encode `bytes` and hard-wrap at 76 columns with CRLF (RFC 2045), ending in
/// a CRLF. An empty payload renders a single blank line.
fn wrap_base64(bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    if encoded.is_empty() {
        return "\r\n".to_string();
    }
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 * 2 + 2);
    let bytes = encoded.as_bytes();
    for chunk in bytes.chunks(76) {
        // `chunk` is ASCII base64, always valid UTF-8.
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ascii"));
        out.push_str("\r\n");
    }
    out
}

fn join_mailboxes(mailboxes: &[Mailbox]) -> String {
    mailboxes
        .iter()
        .map(Mailbox::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Headers the renderer owns; user-supplied copies are dropped to avoid duplicates.
fn is_managed_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "date"
            | "from"
            | "to"
            | "cc"
            | "bcc"
            | "reply-to"
            | "subject"
            | "message-id"
            | "mime-version"
            | "content-type"
            | "content-transfer-encoding"
    )
}

/// Drop the bytes that can break a header out of its line (CR / LF) or terminate
/// the SMTP `DATA` stream early (NUL). Tabs and spaces are kept — they're legal
/// folding whitespace.
fn strip_header_controls(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

/// A legal RFC 5322 field name: non-empty, every byte a printable ASCII character
/// (`33..=126`) other than `:`. Anything else (spaces, controls, CR/LF, `:`, or
/// non-ASCII) means the caller passed something that can't be a real header name,
/// so we drop it rather than render a broken — or injected — header.
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| (33..=126).contains(&b) && b != b':')
}

/// Normalize a body's line endings to CRLF (lone `\n` or `\r` both become `\r\n`).
fn normalize_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut after_cr = false;
    for ch in s.chars() {
        match ch {
            '\r' => {
                out.push_str("\r\n");
                after_cr = true;
                continue;
            }
            '\n' if after_cr => {
                // The `\n` of a `\r\n` pair we already emitted.
            }
            '\n' => out.push_str("\r\n"),
            _ => out.push(ch),
        }
        after_cr = false;
    }
    out
}

/// A header *text* value (e.g. a subject): pass ASCII through untouched, RFC 2047
/// B-encode anything else.
fn encode_header_text(s: &str) -> String {
    if s.is_ascii() {
        s.to_string()
    } else {
        encode_word(s)
    }
}

/// A display name: bare if it's a clean ASCII atom, quoted if it has specials,
/// RFC 2047 B-encoded if it's non-ASCII.
fn encode_display_name(name: &str) -> String {
    if !name.is_ascii() {
        return encode_word(name);
    }
    let needs_quoting = name.bytes().any(|b| {
        matches!(
            b,
            b'"' | b',' | b';' | b'<' | b'>' | b'@' | b'\\' | b'(' | b')' | b':' | b'.'
        )
    });
    if needs_quoting {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        name.to_string()
    }
}

/// RFC 2047 "encoded-word", base64 (`B`) flavor, charset UTF-8.
fn encode_word(s: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
    format!("=?UTF-8?B?{b64}?=")
}

fn now_rfc2822() -> String {
    rfc2822_at_unix(jiff::Timestamp::now().as_second())
}

/// The RFC 2822 `Date:` value for a Unix-seconds instant, always in UTC (`+0000`).
fn rfc2822_at_unix(secs: i64) -> String {
    // Spelled out rather than jiff's RFC 2822 printer: that one zero-pads the day
    // and prints `-0000` for a bare timestamp; the wire format here is `+0000`
    // with an unpadded day (`Tue, 2 Jan 2024 03:04:05 +0000`).
    jiff::Timestamp::from_second(secs)
        .expect("in-range instant")
        .strftime("%a, %-d %b %Y %H:%M:%S +0000")
        .to_string()
}

/// A process-unique `Message-ID`. Not cryptographically random — uniqueness, not
/// unpredictability, is what a message id needs.
fn message_id(domain: Option<&str>) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = unix_nanos();
    let host = domain.unwrap_or("localhost");
    format!("<{nanos}.{n}.rush@{host}>")
}

fn boundary() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("rush_boundary_{}_{n}", unix_nanos())
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_transport_gets_safe_headers_and_single_mailboxes() {
        let email = super::Email::new()
            .from("sender@example.com")
            .to("recipient@example.com")
            .header("Bcc", "other@example.com")
            .header("X-Bad\r\nInjected", "value")
            .header("X-Good", "one\r\ntwo");
        assert_eq!(
            email.sanitized_headers(),
            vec![("X-Good".into(), "onetwo".into())]
        );
        assert!(email.validate().is_ok());
        for address in [
            "a@example.com,b@example.com",
            "a@example.com;b@example.com",
            "a\r\n@example.com",
            "<a@example.com>",
        ] {
            let bad = super::Email::new()
                .from("sender@example.com")
                .to(super::Mailbox::new(address));
            assert!(bad.validate().is_err(), "{address:?}");
        }
    }
    use super::*;

    #[test]
    fn pin_rfc2822_date_header_at_fixed_instants() {
        for (secs, expected) in [
            (0, "Thu, 1 Jan 1970 00:00:00 +0000"),
            (1_700_000_000, "Tue, 14 Nov 2023 22:13:20 +0000"),
            (1_704_164_645, "Tue, 2 Jan 2024 03:04:05 +0000"),
            (1_709_164_799, "Wed, 28 Feb 2024 23:59:59 +0000"),
            (1_709_251_200, "Fri, 1 Mar 2024 00:00:00 +0000"),
            (4_102_444_799, "Thu, 31 Dec 2099 23:59:59 +0000"),
        ] {
            assert_eq!(rfc2822_at_unix(secs), expected, "Date: at {secs}");
        }
    }

    #[test]
    fn mailbox_parses_named_and_bare() {
        let named = Mailbox::from("Ada Lovelace <ada@example.com>");
        assert_eq!(named.name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(named.address, "ada@example.com");

        let bare = Mailbox::from("  ada@example.com  ");
        assert_eq!(bare.name, None);
        assert_eq!(bare.address, "ada@example.com");

        // Quoted display name.
        let quoted = Mailbox::from("\"Ada, L\" <ada@example.com>");
        assert_eq!(quoted.name.as_deref(), Some("Ada, L"));
    }

    #[test]
    fn mailbox_display_quotes_and_encodes() {
        assert_eq!(Mailbox::new("a@b.com").to_string(), "a@b.com");
        assert_eq!(
            Mailbox::named("Ada", "a@b.com").to_string(),
            "Ada <a@b.com>"
        );
        // A comma forces quoting.
        assert_eq!(
            Mailbox::named("Doe, Jane", "j@b.com").to_string(),
            "\"Doe, Jane\" <j@b.com>"
        );
        // Non-ASCII is RFC 2047 encoded.
        let enc = Mailbox::named("Ådne", "a@b.com").to_string();
        assert!(enc.starts_with("=?UTF-8?B?"), "got {enc}");
        assert!(enc.ends_with("?= <a@b.com>"), "got {enc}");
    }

    #[test]
    fn domain_extraction() {
        assert_eq!(Mailbox::new("a@b.com").domain(), Some("b.com"));
        assert_eq!(Mailbox::new("invalid").domain(), None);
    }

    #[test]
    fn recipients_concatenate_to_cc_bcc() {
        let email = Email::new()
            .to("a@x.com")
            .cc("b@x.com")
            .bcc("c@x.com")
            .to("d@x.com");
        let addrs: Vec<_> = email
            .recipients()
            .iter()
            .map(|m| m.address.clone())
            .collect();
        assert_eq!(addrs, ["a@x.com", "d@x.com", "b@x.com", "c@x.com"]);
    }

    #[test]
    fn validate_requires_sender_and_recipient() {
        assert!(Email::new().to("a@x.com").validate().is_err()); // no from
        assert!(Email::new().from("a@x.com").validate().is_err()); // no recipient
        assert!(
            Email::new()
                .from("a@x.com")
                .to("b@x.com")
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn renders_plain_text() {
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("Hi")
            .text("Hello\nWorld")
            .to_rfc822();
        assert!(mime.contains("From: from@x.com\r\n"));
        assert!(mime.contains("To: to@x.com\r\n"));
        assert!(mime.contains("Subject: Hi\r\n"));
        assert!(mime.contains("Content-Type: text/plain; charset=utf-8\r\n"));
        // Lone \n became \r\n.
        assert!(mime.contains("Hello\r\nWorld"));
        // Headers and body are separated by a blank line.
        assert!(mime.contains("\r\n\r\n"));
    }

    #[test]
    fn renders_multipart_when_both_bodies_present() {
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("Hi")
            .text("plain")
            .html("<b>rich</b>")
            .to_rfc822();
        assert!(mime.contains("Content-Type: multipart/alternative; boundary="));
        assert!(mime.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(mime.contains("Content-Type: text/html; charset=utf-8"));
        assert!(mime.contains("<b>rich</b>"));
    }

    #[test]
    fn bcc_is_never_written_into_headers() {
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .bcc("secret@x.com")
            .subject("Hi")
            .text("body")
            .to_rfc822();
        assert!(
            !mime.contains("secret@x.com"),
            "bcc leaked into headers:\n{mime}"
        );
        assert!(!mime.to_lowercase().contains("bcc:"));
    }

    #[test]
    fn non_ascii_subject_is_encoded() {
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("Velkømmen")
            .text("body")
            .to_rfc822();
        assert!(mime.contains("Subject: =?UTF-8?B?"), "got:\n{mime}");
    }

    #[test]
    fn header_injection_is_stripped() {
        // A subject that tries to smuggle a Bcc header must not produce one.
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("Hi\r\nBcc: evil@x.com")
            .text("body")
            .to_rfc822();
        // No *header line* was injected: the smuggled text is folded into the Subject
        // value, not promoted to its own `Bcc:` header (which would start a new line).
        assert!(!mime.contains("\r\nBcc:"), "a header was injected:\n{mime}");
        assert!(mime.contains("Subject: HiBcc: evil@x.com\r\n"));
    }

    #[test]
    fn managed_headers_cannot_be_duplicated() {
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("real")
            .header("Subject", "fake")
            .header("X-Custom", "kept")
            .text("body")
            .to_rfc822();
        assert_eq!(mime.matches("Subject:").count(), 1);
        assert!(mime.contains("Subject: real\r\n"));
        assert!(mime.contains("X-Custom: kept\r\n"));
    }

    #[test]
    fn custom_header_name_cannot_inject_a_header() {
        // A custom-header *name* that smuggles a CRLF + a second header must not
        // produce that header — the crafted name isn't a legal field name, so the
        // whole entry is dropped.
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("Hi")
            .header("X-Evil\r\nBcc: evil@x.com", "v")
            .header("X-Ok", "kept")
            .text("body")
            .to_rfc822();
        assert!(
            !mime.contains("\r\nBcc:"),
            "header injected via name:\n{mime}"
        );
        assert!(
            !mime.contains("X-Evil"),
            "invalid header name leaked:\n{mime}"
        );
        // A legitimate custom header alongside it is unaffected.
        assert!(mime.contains("X-Ok: kept\r\n"));
    }

    #[test]
    fn nul_byte_is_stripped_from_header_values() {
        // NUL is forbidden in the SMTP DATA stream; it must never reach a header.
        let mime = Email::new()
            .from("from@x.com")
            .to("to@x.com")
            .subject("Hi\u{0}there")
            .text("body")
            .to_rfc822();
        assert!(mime.contains("Subject: Hithere\r\n"), "got:\n{mime}");
    }

    #[test]
    fn header_name_validation() {
        assert!(is_valid_header_name("X-Mailer"));
        assert!(is_valid_header_name("Content-ID"));
        assert!(!is_valid_header_name("")); // empty
        assert!(!is_valid_header_name("X Mailer")); // space
        assert!(!is_valid_header_name("X:Mailer")); // colon
        assert!(!is_valid_header_name("X-Evil\r\nBcc")); // CRLF
        assert!(!is_valid_header_name("Naïve")); // non-ASCII
    }

    #[test]
    fn email_json_round_trips() {
        let email = Email::new()
            .from(("App", "app@x.com"))
            .to("a@x.com")
            .cc("c@x.com")
            .subject("Hi")
            .text("body")
            .html("<b>body</b>")
            .header("X-Custom", "kept");
        let json = serde_json::to_string(&email).expect("serialize");
        let back: Email = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.subject, "Hi");
        assert_eq!(back.to, email.to);
        assert_eq!(back.headers, email.headers);
        assert_eq!(back.html_body.as_deref(), Some("<b>body</b>"));
    }

    #[test]
    fn attachments_builder_and_serde() {
        let email = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .attach("invoice.pdf", "application/pdf", b"%PDF-1.4 data".to_vec())
            .attach_inline("logo", "image/png", vec![0x89, b'P', b'N', b'G']);

        assert_eq!(email.attachments.len(), 2);
        assert_eq!(email.attachments[0].filename, "invoice.pdf");
        assert_eq!(email.attachments[0].disposition, Disposition::Attachment);
        assert_eq!(email.attachments[1].disposition, Disposition::Inline);
        assert_eq!(email.attachments[1].content_id.as_deref(), Some("logo"));

        // base64 round-trip preserves bytes.
        let json = serde_json::to_string(&email).unwrap();
        assert!(json.contains("\"content\":\"")); // base64 string, not a number array
        let back: Email = serde_json::from_str(&json).unwrap();
        assert_eq!(back.attachments[1].content, vec![0x89, b'P', b'N', b'G']);
    }

    #[test]
    fn file_attachment_produces_multipart_mixed_base64() {
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("see attached")
            .attach("notes.txt", "text/plain", b"hello attachment".to_vec())
            .to_rfc822();
        assert!(mime.contains("Content-Type: multipart/mixed; boundary="));
        assert!(mime.contains("Content-Disposition: attachment; filename=\"notes.txt\""));
        assert!(mime.contains("Content-Transfer-Encoding: base64"));
        // "hello attachment" base64 = aGVsbG8gYXR0YWNobWVudA==
        assert!(mime.contains("aGVsbG8gYXR0YWNobWVudA=="), "body:\n{mime}");
    }

    #[test]
    fn inline_image_produces_multipart_related_with_content_id() {
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .html("<img src=\"cid:logo\">")
            .attach_inline("logo", "image/png", vec![1, 2, 3])
            .to_rfc822();
        assert!(mime.contains("Content-Type: multipart/related; boundary="));
        assert!(mime.contains("Content-Disposition: inline; filename=\"logo\""));
        assert!(mime.contains("Content-ID: <logo>"));
        // RFC 2387 `type=` names the root part's MIME type — html-only here, so
        // `text/html` (no `text_body` was set, so it isn't `multipart/alternative`).
        assert!(
            mime.contains("type=\"text/html\""),
            "missing/incorrect related type=:\n{mime}"
        );
        // No mixed wrapper when there are only inline parts.
        assert!(
            !mime.contains("multipart/mixed"),
            "unexpected mixed:\n{mime}"
        );
    }

    #[test]
    fn inline_and_file_nest_mixed_over_related() {
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("plain")
            .html("<img src=\"cid:logo\">")
            .attach_inline("logo", "image/png", vec![1, 2, 3])
            .attach("doc.pdf", "application/pdf", vec![4, 5, 6])
            .to_rfc822();
        let mixed = mime.find("multipart/mixed").expect("mixed present");
        let related = mime.find("multipart/related").expect("related present");
        let alternative = mime
            .find("multipart/alternative")
            .expect("alternative present");
        assert!(
            mixed < related && related < alternative,
            "wrong nesting order:\n{mime}"
        );
        assert!(mime.contains("Content-Disposition: attachment; filename=\"doc.pdf\""));
        // Both text and html are set here, so the related wrapper's root is the
        // multipart/alternative, not either leaf.
        assert!(
            mime.contains("type=\"multipart/alternative\""),
            "missing/incorrect related type=:\n{mime}"
        );
    }

    #[test]
    fn no_attachments_output_is_unchanged() {
        // Same message with and without an (empty) attachments vec renders identically.
        let base = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("body");
        let mime = base.to_rfc822();
        assert!(!mime.contains("multipart/mixed"));
        assert!(!mime.contains("multipart/related"));
        assert!(mime.contains("Content-Type: text/plain; charset=utf-8"));
    }

    #[test]
    fn attachment_filename_cannot_inject_a_header() {
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("b")
            .attach("evil\r\nBcc: x@x.com", "text/plain", b"x".to_vec())
            .to_rfc822();
        assert!(
            !mime.contains("\r\nBcc:"),
            "header injected via filename:\n{mime}"
        );
    }

    #[test]
    fn non_ascii_attachment_filename_is_encoded() {
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("b")
            .attach("rapport\u{e9}.pdf", "application/pdf", b"x".to_vec())
            .to_rfc822();
        assert!(
            mime.contains("=?UTF-8?B?"),
            "filename not RFC2047-encoded:\n{mime}"
        );
    }

    #[test]
    fn malformed_content_type_falls_back_to_octet_stream() {
        // A content type carrying stray header-breaking characters (as if forwarded
        // from unvalidated user input) must not reach the header raw.
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("b")
            .attach("f.bin", "text/html\"; evil=\"x", vec![1, 2, 3])
            .to_rfc822();
        assert!(
            mime.contains("Content-Type: application/octet-stream; name=\"f.bin\"\r\n"),
            "did not fall back to a safe content type:\n{mime}"
        );
        assert!(
            !mime.contains("evil"),
            "malformed content-type leaked into the header:\n{mime}"
        );
    }

    #[test]
    fn valid_content_type_is_kept() {
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("b")
            .attach("logo.png", "image/png", vec![1, 2, 3])
            .to_rfc822();
        assert!(mime.contains("Content-Type: image/png; name=\"logo.png\"\r\n"));
    }

    #[test]
    fn content_id_with_illegal_chars_is_sanitized() {
        // `<`, `>`, and `"` in a content id would break the `Content-ID: <...>`
        // wrapper (or the header) if emitted raw.
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .html("<img src=\"cid:logo\">")
            .attach_inline("lo<go>\"1", "image/png", vec![1, 2, 3])
            .to_rfc822();
        assert!(
            mime.contains("Content-ID: <logo1>\r\n"),
            "content-id not sanitized into a well-formed header:\n{mime}"
        );
    }

    #[test]
    fn zero_byte_attachment_renders_without_panicking() {
        // `wrap_base64` returns just "\r\n" for empty content; the surrounding part
        // must still be well-formed.
        let mime = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("body")
            .attach("empty.txt", "text/plain", Vec::new())
            .to_rfc822();
        assert!(mime.contains("Content-Transfer-Encoding: base64"));
        assert!(mime.contains("Content-Disposition: attachment; filename=\"empty.txt\""));
    }
}
