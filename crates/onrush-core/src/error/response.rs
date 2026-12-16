//! `impl IntoResponse for Error` — the glue that makes one `Result` work everywhere.
//!
//! The orphan rule says this impl must live next to [`Error`], so it lives here
//! behind the `axum` feature (which `onrush-web` enables). The rendering produced
//! here is deliberately minimal and dependency-free: a small self-contained HTML
//! page with the right status code that never leaks internal detail in production.
//!
//! The response also carries an [`ErrorContext`] extension holding the original
//! [`Error`]. Format-aware middleware — onrush-web's `browser_pipeline` /
//! `api_pipeline` — uses it to *re-render* the error at the edge: the full styled
//! error page for HTML clients, a structured JSON envelope for JSON clients,
//! negotiated from the request's `Accept` header.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::{Error, ValidationErrors, dev_mode};

/// Response extension carrying the [`Error`] a handler returned, so middleware that
/// *can* see the request (unlike `IntoResponse`) may re-render it with content
/// negotiation. onrush-web's pipelines do exactly that.
#[derive(Clone)]
pub struct ErrorContext(pub Arc<Error>);

/// What kind of failure an error page is for. Lets an app's
/// error-page renderer branch without matching on status codes or on
/// [`Error`] variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    NotFound,
    MethodNotAllowed,
    NotImplemented,
    BadRequest,
    Unauthorized,
    Forbidden,
    Csrf,
    Origin,
    Conflict,
    PayloadTooLarge,
    UnsupportedMediaType,
    Validation,
    TooManyRequests,
    ServiceUnavailable,
    Timeout,
    Internal,
    Panic,
}

impl ErrorKind {
    /// The kind a `?`-bubbled [`Error`] belongs to.
    pub fn of(err: &Error) -> Self {
        match err {
            Error::BadRequest(_) => ErrorKind::BadRequest,
            Error::Unauthorized(_) => ErrorKind::Unauthorized,
            Error::Forbidden(_) | Error::ForbiddenKey(_) => ErrorKind::Forbidden,
            Error::NotFound(_) => ErrorKind::NotFound,
            Error::Conflict(_) => ErrorKind::Conflict,
            Error::PayloadTooLarge(_) => ErrorKind::PayloadTooLarge,
            Error::Validation(_) => ErrorKind::Validation,
            Error::ServiceUnavailable(_) => ErrorKind::ServiceUnavailable,
            Error::Internal(_) => ErrorKind::Internal,
        }
    }

    /// A stable lowercase name (`"not_found"`), exposed to error templates as `kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::NotFound => "not_found",
            ErrorKind::MethodNotAllowed => "method_not_allowed",
            ErrorKind::NotImplemented => "not_implemented",
            ErrorKind::BadRequest => "bad_request",
            ErrorKind::Unauthorized => "unauthorized",
            ErrorKind::Forbidden => "forbidden",
            ErrorKind::Csrf => "csrf",
            ErrorKind::Origin => "origin",
            ErrorKind::Conflict => "conflict",
            ErrorKind::PayloadTooLarge => "payload_too_large",
            ErrorKind::UnsupportedMediaType => "unsupported_media_type",
            ErrorKind::Validation => "validation",
            ErrorKind::TooManyRequests => "too_many_requests",
            ErrorKind::ServiceUnavailable => "service_unavailable",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Internal => "internal",
            ErrorKind::Panic => "panic",
        }
    }
}

/// A response extension any layer can attach to say "render an error page for
/// this" without building one itself: onrush-web's error-page renderer replaces
/// the response body with the app's page (or the built-in one) for `status`.
///
/// `key` / `fallback` name the public message the way `ErrorLocale::t`
/// (onrush-web) does: a bare `snake_case` key plus the English default. `args`
/// fill `{name}` placeholders in the translated text.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PendingErrorPage {
    pub status: StatusCode,
    pub kind: ErrorKind,
    pub key: std::borrow::Cow<'static, str>,
    pub fallback: std::borrow::Cow<'static, str>,
    pub args: Vec<(String, String)>,
    pub retry_after: Option<std::time::Duration>,
}

impl PendingErrorPage {
    /// A pending page for `status`, classed as `kind`. `key` is a bare
    /// `snake_case` message key and `fallback` its English default.
    pub fn new(
        status: StatusCode,
        kind: ErrorKind,
        key: impl Into<std::borrow::Cow<'static, str>>,
        fallback: impl Into<std::borrow::Cow<'static, str>>,
    ) -> Self {
        Self {
            status,
            kind,
            key: key.into(),
            fallback: fallback.into(),
            args: Vec::new(),
            retry_after: None,
        }
    }

    /// Fill the `{name}` placeholder of the message with `value`.
    pub fn arg(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.args.push((name.into(), value.into()));
        self
    }

    /// Expose `Retry-After` (seconds) to the error template.
    pub fn retry_after(mut self, d: std::time::Duration) -> Self {
        self.retry_after = Some(d);
        self
    }
}

impl IntoResponse for Error {
    /// Render the error as a minimal HTML page with the status from
    /// [`Error::status_code`]. Internal errors are logged in full here (once) and
    /// their message replaced by a generic phrase unless [`dev_mode`] is on.
    fn into_response(self) -> Response {
        if !self.is_public() {
            tracing::error!(error = %self, "request failed");
        }
        let err = Arc::new(self);
        let mut resp = render_minimal(&err);
        resp.extensions_mut().insert(ErrorContext(err));
        resp
    }
}

/// The publicly-safe message for an error: the real message (without the English
/// variant prefix) when it's public, a generic phrase when it isn't (internal errors).
pub(crate) fn public_message(err: &Error) -> String {
    if err.is_public() {
        err.to_string()
    } else {
        "Something went wrong on our end.".to_string()
    }
}

/// Build the minimal, self-contained HTML rendering. Validation errors get the
/// per-field list plus a "go back" affordance (a `422` should never be a dead end);
/// everything else gets status + public message (+ dev detail in development).
fn render_minimal(err: &Error) -> Response {
    let status =
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let title = format!(
        "{} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Error")
    );

    let body = match err {
        Error::Validation(errors) => validation_body(&title, errors),
        other => {
            let detail = if dev_mode() && !other.is_public() {
                format!(
                    "<p><em>Development detail (hidden in production):</em></p><pre>{}</pre>",
                    escape_html(&other.to_string())
                )
            } else {
                String::new()
            };
            format!(
                "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
                 <title>{title}</title><style>{CSS}</style></head>\
                 <body><main><h1>{title}</h1><p>{msg}</p>{detail}\
                 <p><a href=\"/\">&larr; Back home</a></p></main></body></html>",
                msg = escape_html(
                    &other
                        .public_detail()
                        .map_or_else(|| public_message(other), str::to_string)
                ),
            )
        }
    };

    html_response(status, body)
}

/// The shared 422 body: every field error listed, plus a way back (the form input
/// was not saved, and the page must say so rather than stranding the user).
fn validation_body(title: &str, errors: &ValidationErrors) -> String {
    let mut items = String::new();
    for (field, messages) in errors.iter() {
        for message in messages {
            items.push_str(&format!(
                "<li><b>{}</b> {}</li>",
                escape_html(field),
                escape_html(message)
            ));
        }
    }
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>{title}</title><style>{CSS}</style></head>\
         <body><main><h1>Please fix the following</h1><ul>{items}</ul>\
         <p>Your input was not saved.</p>\
         <p><a href=\"#\" onclick=\"history.back();return false\">&larr; Go back</a></p>\
         </main></body></html>"
    )
}

const CSS: &str = "body{font-family:system-ui,sans-serif;margin:0;background:#fafafa;color:#1a1a24}\
main{max-width:40rem;margin:4rem auto;padding:0 1rem}\
pre{background:#16161e;color:#e8e8f0;padding:1rem;border-radius:8px;overflow:auto}";

fn html_response(status: StatusCode, body: String) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(body))
        .expect("static parts are valid")
}

/// Minimal HTML escaping for interpolated messages (error text can echo user
/// input, so this is load-bearing for XSS safety).
fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn parts(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn error_renders_with_status_and_carries_context() {
        let resp = Error::not_found("the post").into_response();
        assert!(resp.extensions().get::<ErrorContext>().is_some());
        let (status, body) = parts(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("404"));
        assert!(body.contains("the post"));
    }

    #[tokio::test]
    async fn internal_message_is_hidden() {
        // Unit tests never call set_dev_mode(true), so this exercises production
        // behavior: the message is replaced, never leaked.
        let resp = Error::internal("db password is hunter2").into_response();
        let (status, body) = parts(resp).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!body.contains("hunter2"));
        assert!(body.contains("Something went wrong"));
    }

    #[tokio::test]
    async fn validation_renders_fields_and_a_way_back() {
        let mut errs = ValidationErrors::new();
        errs.add("title", "can't be blank");
        let resp = Error::Validation(errs).into_response();
        let (status, body) = parts(resp).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("title"));
        assert!(body.contains("can&#39;t be blank"));
        assert!(body.contains("history.back()"));
    }

    #[tokio::test]
    async fn messages_are_html_escaped() {
        let resp = Error::bad_request("<script>alert(1)</script>").into_response();
        let (_, body) = parts(resp).await;
        assert!(!body.contains("<script>"));
        assert!(body.contains("&lt;script&gt;"));
    }
}
