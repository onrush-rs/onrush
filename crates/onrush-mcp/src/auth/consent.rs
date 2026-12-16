//! The built-in Authorization Server's **consent screen** — the one page in an onrush app a third
//! party sees mid-integration.
//!
//! It appears at the moment a user decides whether to grant an MCP client access to their account,
//! so it has to look like part of the product they just signed into rather than a framework
//! artifact. Three things make that possible, cheapest first:
//!
//! 1. **Default styling.** [`ConsentPage::render_default`] ships a small inline `<style>` block —
//!    system font stack, a centred card, a visually distinct approve/deny pair. No external
//!    requests, no assets, no CSP implications.
//! 2. **Localization.** Every string routes through [`ConsentPage::t`], which is backed by
//!    onrush-web's [`ErrorLocale`] hook — the same seam
//!    `onrush_i18n::error_pages_locale` already plugs into for the
//!    framework's error/CSRF pages, under the same `onrush-<key>` message-id convention. An app
//!    with a catalog gets a translated consent screen with no extra wiring; one without keeps
//!    onrush's English.
//! 3. **A renderer override.** [`OAuth::consent_renderer`](super::OAuth::consent_renderer) lets the
//!    host render the page in its own shell, the way it renders every other page.
//!
//! ## What the AS keeps, whatever the host renders
//!
//! The form — its `POST` target, every hidden field, and the CSRF token that authenticates the
//! decision — is built here, and handed to the host as one pre-rendered [`ConsentPage::form_html`]
//! blob to embed rather than as parts to reassemble. `ConsentPage::finish` then checks the host's
//! markup actually contains that blob verbatim, falling back to the built-in page — loudly — when
//! it doesn't. See [`builtin_as`](super::builtin_as)'s doc for why CIMD/DCR clients get an
//! interactive screen at all.
//!
//! That check is a **guard rail, not a trust boundary**: a renderer is host code running in the
//! host's own process, so it could rewrite the form, extract the token from the string it was
//! handed, or reach the signing secret directly — there is nothing to defend against there, and no
//! containment being attempted. It is also only a substring test, so markup that embeds the form
//! inside a comment, a `<template>`/`<textarea>`, or an outer `<form>` passes it while still
//! producing a page that can't submit a valid approval. What it does catch is the mistake actually
//! worth catching: a renderer that forgets the form entirely and ships a consent screen that looks
//! finished and silently cannot authorize anything. The protection an approval depends on is
//! server-side and unaffected by any of this — `handle_consent`
//! recomputes the CSRF token from the app secret and the *current* session and constant-time
//! compares it, so a decision that didn't come from the signed-in user who was shown the page is
//! rejected however the page was rendered.

use std::sync::Arc;

use axum::http::{HeaderMap, Method, Uri};

use onrush_web::error::ErrorLocale;
use onrush_web::{AppState, RequestHead, resolve_locale};

/// A host-supplied renderer for the consent screen — see
/// [`OAuth::consent_renderer`](super::OAuth::consent_renderer).
pub type ConsentRenderer = Arc<dyn Fn(&ConsentPage) -> String + Send + Sync>;

/// Everything a [`ConsentRenderer`] needs to render the consent screen in the host application's
/// own shell, plus the [`form_html`](Self::form_html) blob it must embed verbatim.
///
/// **The string accessors return raw, un-escaped values, and a CIMD or dynamically-registered
/// client controls its own `client_id`, `redirect_uri`, and `scope`.** Rendering through a
/// template engine that escapes by default (onrush-view's minijinja does) is the safe path; a
/// renderer that concatenates HTML by hand must escape them itself with
/// [`html_escape`].
pub struct ConsentPage {
    client_name: String,
    client_id: String,
    redirect_uri: String,
    scope: String,
    loopback_redirect: bool,
    locale: ErrorLocale,
    form_html: String,
}

impl ConsentPage {
    /// Build the page for one authorization request. `form_html` is pre-rendered by
    /// [`builtin_as`](super::builtin_as), every value already escaped, so a host renderer embeds
    /// the form rather than reassembling it from parts — the shape that makes "forgot the CSRF
    /// token" impossible to reach by accident (see this module's doc for what that is and isn't).
    pub(crate) fn new(
        client_name: impl Into<String>,
        client_id: impl Into<String>,
        redirect_uri: impl Into<String>,
        scope: impl Into<String>,
        loopback_redirect: bool,
        locale: ErrorLocale,
        form_html: String,
    ) -> Self {
        ConsentPage {
            client_name: client_name.into(),
            client_id: client_id.into(),
            redirect_uri: redirect_uri.into(),
            scope: scope.into(),
            loopback_redirect,
            locale,
            form_html,
        }
    }

    /// The name to show for the requesting application: a Client ID Metadata Document's own
    /// `client_name` when it had one, otherwise the raw `client_id`.
    pub fn client_name(&self) -> &str {
        &self.client_name
    }

    /// The raw `client_id`, always — shown alongside [`client_name`](Self::client_name) so a
    /// self-asserted display name can't stand in for the identity being authorized.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// The redirect URI the code would be sent to. The MCP spec's CIMD security guidance makes
    /// displaying this hostname a **MUST**, so a custom renderer must show it too.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// The space-separated scope string being requested (see [`scopes`](Self::scopes) for it split).
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// The requested scopes, split — convenient for rendering them as a list.
    pub fn scopes(&self) -> Vec<&str> {
        self.scope.split_whitespace().collect()
    }

    /// Whether [`redirect_uri`](Self::redirect_uri) is a loopback `http` address. The same
    /// guidance's **SHOULD** ("display additional warnings for `localhost`-only redirect URIs"):
    /// nothing about a self-asserted registration proves which locally-running program actually
    /// listens on that port. A custom renderer should surface a warning when this is `true` — see
    /// [`t`](Self::t)'s `oauth_consent_localhost_warning` key for onrush's own wording.
    pub fn is_loopback_redirect(&self) -> bool {
        self.loopback_redirect
    }

    /// The negotiated language tag, for `<html lang="...">`.
    pub fn lang(&self) -> &str {
        self.locale.tag()
    }

    /// Translate one of onrush's own consent-screen strings, falling back to `fallback` when the
    /// app has installed no i18n backend or has no translation for `key`. The keys onrush uses —
    /// each looked up as `onrush-<key with dashes>` in the catalog — are
    /// `oauth_consent_title`, `oauth_consent_heading`, `oauth_consent_intro`,
    /// `oauth_consent_application`, `oauth_consent_scope`, `oauth_consent_no_scope`,
    /// `oauth_consent_redirect`, `oauth_consent_warning_label`,
    /// `oauth_consent_localhost_warning`, `oauth_consent_approve`, and `oauth_consent_deny`.
    pub fn t(&self, key: &str, fallback: &str) -> String {
        self.locale.t(key, fallback)
    }

    /// The complete `<form>` element — POST target, every hidden field, the CSRF token, and the
    /// approve/deny buttons — that a custom renderer **must** embed verbatim somewhere in the
    /// markup it returns. Its buttons carry the `onrush-consent-approve`/`onrush-consent-deny`
    /// classes (and the form `onrush-consent-form`) so a host can style them without rebuilding
    /// them.
    pub fn form_html(&self) -> &str {
        &self.form_html
    }

    /// onrush's own consent screen: a self-contained, styled, localized document. This is what a
    /// server without a [`ConsentRenderer`] serves, and what `finish` falls back
    /// to when a custom renderer drops the form.
    pub fn render_default(&self) -> String {
        let lang = html_escape(self.lang());
        let title = html_escape(&self.t("oauth_consent_title", "Authorize access"));
        let heading = html_escape(&self.t("oauth_consent_heading", "Authorize access"));
        let intro = html_escape(&self.t(
            "oauth_consent_intro",
            "An application is requesting access to your account.",
        ));
        let application_label = html_escape(&self.t("oauth_consent_application", "Application"));
        let scope_label = html_escape(&self.t("oauth_consent_scope", "Requested access"));
        let redirect_label = html_escape(&self.t("oauth_consent_redirect", "Redirects to"));

        let client_name = html_escape(self.client_name());
        // The raw id is shown under a self-asserted display name, but only when it adds something
        // — for a DCR client (no `client_name`) the two are the same string.
        let client_id_line = if self.client_name() == self.client_id() {
            String::new()
        } else {
            format!(
                "<div class=\"onrush-consent-sub\"><code>{}</code></div>",
                html_escape(self.client_id())
            )
        };
        let scopes = self.scopes();
        let scope_value = if scopes.is_empty() {
            format!(
                "<span class=\"onrush-consent-sub\">{}</span>",
                html_escape(&self.t("oauth_consent_no_scope", "No specific scopes requested"))
            )
        } else {
            scopes
                .iter()
                .map(|s| format!("<code>{}</code>", html_escape(s)))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let redirect = html_escape(self.redirect_uri());
        let warning = if self.is_loopback_redirect() {
            format!(
                "<p class=\"onrush-consent-warning\"><strong>{}</strong> {}</p>",
                html_escape(&self.t("oauth_consent_warning_label", "Warning:")),
                html_escape(&self.t(
                    "oauth_consent_localhost_warning",
                    "This application's redirect address is on your own machine (localhost). \
                     Nothing about its registration proves which program is actually listening \
                     there — any locally running program can claim that address. Only approve \
                     this if you just started this connection yourself.",
                ))
            )
        } else {
            String::new()
        };

        format!(
            "<!doctype html><html lang=\"{lang}\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<title>{title}</title><style>{CONSENT_CSS}</style></head><body>\
<main class=\"onrush-consent\">\
<h1>{heading}</h1>\
<p class=\"onrush-consent-intro\">{intro}</p>\
<dl class=\"onrush-consent-details\">\
<dt>{application_label}</dt><dd><strong>{client_name}</strong>{client_id_line}</dd>\
<dt>{scope_label}</dt><dd>{scope_value}</dd>\
<dt>{redirect_label}</dt><dd><code>{redirect}</code></dd>\
</dl>\
{warning}\
{form}\
</main></body></html>",
            form = self.form_html
        )
    }

    /// The HTML to actually serve: `renderer`'s output when one is configured *and* it embedded
    /// [`form_html`](Self::form_html) verbatim, otherwise [`render_default`](Self::render_default).
    ///
    /// Dropping the form is treated as a bug in the host's renderer rather than a choice: the
    /// hidden fields and CSRF token are what make an approval unforgeable, and a page that lost
    /// them either can't submit at all or submits something the AS will reject with a bare `403`.
    /// Falling back keeps the flow working and logs what happened. This is a guard rail against
    /// that mistake, not a boundary a renderer is being contained by — see this module's doc.
    pub(crate) fn finish(&self, renderer: Option<&ConsentRenderer>) -> String {
        let Some(renderer) = renderer else {
            return self.render_default();
        };
        let html = renderer(self);
        if html.contains(&self.form_html) {
            return html;
        }
        tracing::warn!(
            client_id = %self.client_id,
            "OAuth consent_renderer returned markup that does not embed `page.form_html()` \
             verbatim — the CSRF token and hidden fields would be missing, so onrush's built-in \
             consent page is being served instead"
        );
        self.render_default()
    }
}

/// The locale of a consent request: the app's installed `ErrorPages::locale` first, else English —
/// the same rule as every other framework-rendered page.
/// The signals are `?locale=`, the `locale` cookie and `Accept-Language` (plus path and host).
pub(crate) fn locale_for(
    state: &AppState,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> ErrorLocale {
    let target = match raw_query {
        Some(q) => format!("/authorize?{q}"),
        None => "/authorize".to_string(),
    };
    let uri = target
        .parse::<Uri>()
        .unwrap_or_else(|_| Uri::from_static("/authorize"));
    let head = RequestHead::new(Method::GET, uri, headers.clone());
    resolve_locale(state, &head)
}

/// Minimal HTML-escaping for values reflected into the consent page. A CIMD or
/// dynamically-registered client controls its own `client_id`/`redirect_uri`/`scope`, so these
/// must never be trusted as HTML — exposed publicly because a [`ConsentRenderer`] that builds
/// markup by hand needs exactly the same escaping for the values [`ConsentPage`] hands it.
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// The default consent screen's stylesheet: inline, asset-free, and deliberately small. It reads
/// as a product page rather than a raw form, adapts to a dark colour scheme, and makes approve and
/// deny visually distinct (approve is the affirmative action, but deny is not hidden — this page
/// is also what a user sees when an *unexpected* client asks for access).
const CONSENT_CSS: &str = "\
:root{color-scheme:light dark;--bg:#f6f7f9;--card:#fff;--fg:#1c1f23;--muted:#5b6470;\
--line:#e3e6ea;--accent:#2f6feb;--accent-fg:#fff;--warn-bg:#fff8e6;--warn-fg:#6b4e00;\
--warn-line:#f0d78c}\
@media(prefers-color-scheme:dark){:root{--bg:#14171a;--card:#1c2024;--fg:#e8eaed;--muted:#9aa4b0;\
--line:#2c3238;--accent:#4c8dff;--accent-fg:#0d1117;--warn-bg:#3a2f10;--warn-fg:#f3d78a;\
--warn-line:#5c4a1a}}\
*{box-sizing:border-box}\
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;\
padding:1.5rem;background:var(--bg);color:var(--fg);\
font:16px/1.5 system-ui,-apple-system,'Segoe UI',Roboto,'Helvetica Neue',Arial,sans-serif}\
.onrush-consent{width:100%;max-width:30rem;background:var(--card);border:1px solid var(--line);\
border-radius:12px;padding:2rem;box-shadow:0 1px 3px rgba(0,0,0,.06),0 8px 24px rgba(0,0,0,.06)}\
.onrush-consent h1{margin:0 0 .5rem;font-size:1.35rem;line-height:1.3}\
.onrush-consent-intro{margin:0 0 1.5rem;color:var(--muted)}\
.onrush-consent-details{margin:0 0 1.5rem;display:grid;grid-template-columns:1fr;gap:.25rem}\
.onrush-consent-details dt{font-size:.75rem;text-transform:uppercase;letter-spacing:.04em;\
color:var(--muted)}\
.onrush-consent-details dd{margin:0 0 1rem;overflow-wrap:anywhere}\
.onrush-consent-details dd:last-of-type{margin-bottom:0}\
.onrush-consent-sub{color:var(--muted);font-size:.85rem}\
.onrush-consent code{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;\
font-size:.85em;background:var(--bg);border:1px solid var(--line);border-radius:5px;\
padding:.1rem .35rem}\
.onrush-consent-warning{margin:0 0 1.5rem;padding:.75rem 1rem;background:var(--warn-bg);\
color:var(--warn-fg);border:1px solid var(--warn-line);border-radius:8px;font-size:.9rem}\
.onrush-consent-form{display:flex;gap:.75rem;flex-wrap:wrap}\
.onrush-consent-form button{flex:1 1 8rem;padding:.7rem 1rem;font:inherit;font-weight:600;\
border-radius:8px;border:1px solid transparent;cursor:pointer}\
.onrush-consent-approve{background:var(--accent);color:var(--accent-fg)}\
.onrush-consent-deny{background:transparent;color:var(--fg);border-color:var(--line)}\
.onrush-consent-form button:focus-visible{outline:2px solid var(--accent);outline-offset:2px}";

#[cfg(test)]
mod tests {
    use super::*;

    fn page(form: &str) -> ConsentPage {
        ConsentPage::new(
            "Acme Client",
            "https://acme.example/client",
            "https://acme.example/cb",
            "mcp:read mcp:write",
            false,
            ErrorLocale::default(),
            form.to_string(),
        )
    }

    #[test]
    fn the_default_page_is_styled_and_carries_the_form() {
        let html = page("<form class=\"onrush-consent-form\">FORM</form>").render_default();
        assert!(html.contains("<style>"), "default styling must ship");
        assert!(html.contains("FORM"), "the form must be embedded");
        assert!(html.contains("Acme Client"));
        assert!(html.contains("mcp:read"));
        assert!(html.contains("https://acme.example/cb"));
    }

    #[test]
    fn a_custom_renderer_replaces_the_page_when_it_keeps_the_form() {
        let page = page("<form>FORM</form>");
        let renderer: ConsentRenderer =
            Arc::new(|p: &ConsentPage| format!("<main>my shell{}</main>", p.form_html()));
        let html = page.finish(Some(&renderer));
        assert_eq!(html, "<main>my shell<form>FORM</form></main>");
    }

    #[test]
    fn a_custom_renderer_that_drops_the_form_falls_back_to_the_built_in_page() {
        // The constraint that makes the interactive screen worth having: a host that could omit
        // the CSRF token would silently defeat it, so dropping the form is not an option the hook
        // offers — it's a bug that fails back to onrush's own page.
        let page = page("<form>FORM</form>");
        let renderer: ConsentRenderer = Arc::new(|_: &ConsentPage| "<main>no form</main>".into());
        let html = page.finish(Some(&renderer));
        assert!(html.contains("FORM"), "the form must survive: {html}");
        assert!(html.contains("<style>"));
    }

    #[test]
    fn reflected_values_are_escaped_in_the_default_page() {
        let page = ConsentPage::new(
            "<script>alert(1)</script>",
            "dcr_x",
            "https://evil.example/cb?a=\"b\"",
            "mcp:read",
            false,
            ErrorLocale::default(),
            "<form>FORM</form>".to_string(),
        );
        let html = page.render_default();
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;"));
        assert!(html.contains("&quot;b&quot;"));
    }

    #[test]
    fn the_localhost_warning_appears_only_for_a_loopback_redirect() {
        // Match the rendered element, not the class name — the stylesheet always mentions it.
        const WARNING: &str = "<p class=\"onrush-consent-warning\">";
        let mut p = page("<form>FORM</form>");
        assert!(!p.render_default().contains(WARNING));
        p.loopback_redirect = true;
        assert!(p.render_default().contains(WARNING));
    }

    #[test]
    fn translated_copy_replaces_the_english_default() {
        // The `onrush-<key>` seam onrush-i18n plugs into, exercised without it: an installed
        // backend answers a key, and the page shows that instead of onrush's fallback.
        let page = ConsentPage::new(
            "Acme Client",
            "acme",
            "https://acme.example/cb",
            "mcp:read",
            false,
            ErrorLocale::new("pl", |key: &str| {
                (key == "oauth_consent_heading").then(|| "Autoryzuj dostęp".to_string())
            }),
            "<form>FORM</form>".to_string(),
        );
        let html = page.render_default();
        assert!(html.contains("lang=\"pl\""));
        assert!(html.contains("Autoryzuj dost"));
        // An untranslated key keeps onrush's English.
        assert!(html.contains("Application"));
    }
}
