//! [`sanitize_url`]: the scheme filter every builder that renders a URL runs first.

use std::borrow::Cow;

/// The schemes a rendered `href`/`action` may carry. Anything else is refused.
const ALLOWED_SCHEMES: &[&str] = &["http", "https", "mailto", "tel"];

/// Return `url` unchanged when its scheme is harmless in a URL attribute or redirect, or
/// `"#"` when it is not. Never panics.
///
/// The name says *sanitize*, not *safe*: in this codebase "safe" means "already escaped"
/// (`| safe`, [`SafeHtml`](crate::SafeHtml)), and this function escapes nothing.
///
/// A refusal is logged: a `tracing::warn!` in development, a `debug!` elsewhere, so a
/// stranger sending `?next=javascript:...` cannot fill a production log at warn level.
///
/// Allowed: relative URLs (`/path`, `path`, `?q=1`, `#frag`, and protocol-relative
/// `//host/path`), and the `http`, `https`, `mailto` and `tel` schemes. Everything else
/// (`javascript:`, `js:`, `data:`, `vbscript:`, `file:`, any unknown scheme) is refused:
/// like Phoenix's link helpers, with a narrower allowlist. (Phoenix.HTML's
/// `Phoenix.HTML.Link` raises on a script scheme in a link; onrush renders `#` instead
/// of raising because a render path must not panic on request data, and allows only
/// `http`, `https`, `mailto` and `tel`, a narrower list than Phoenix's.)
///
/// **Why refusal is load-bearing for `hx-*`.** htmx 4 does not treat a request action as a
/// URL only: `hx-get`/`hx-post`/`hx-action` (and `hx-confirm`, `hx-vals`, ...) whose value
/// starts with `js:` or `javascript:` are *evaluated* as code (`new Function(..)`), and a
/// response's `HX-Redirect` is assigned to `location.href` (so `javascript:` runs there
/// too). The vendored `htmx.min.js` shows all three paths (`#ie` strips the prefix,
/// `#k` builds the function, `#de` assigns the redirect). So an unfiltered URL in an
/// `hx-*` attribute or an `HX-Redirect`/`HX-Location` header is a script sink, not
/// only a link. `js:alert(1)` is refused for that reason.
///
/// The check mirrors what a browser does before it looks at the scheme: leading and
/// trailing C0 control characters and spaces are dropped, ASCII tab/CR/LF are removed
/// anywhere, and the scheme compares case-insensitively. It is stricter than a browser in
/// one direction: a colon before the first `/`, `?` or `\` (a leading `#` is a plain fragment) that does not follow an
/// allowed scheme (`java&#115;cript:`, `java\0script:`, `foo:bar`) is refused even where a
/// browser would read it as a relative path, because a filter that agrees with the browser
/// only on well-formed input is the kind that gets bypassed. No entity decoding happens
/// here: the builders escape `&` afterwards, so `&#106;avascript:` can never become a
/// scheme, and it is refused anyway.
///
/// Protocol-relative `//host` is allowed: it inherits the page's scheme, so it can only be
/// `http` or `https`, never a script scheme. Following it off-site is an open-redirect
/// question for the caller, the same as an absolute `https://` link, which is allowed too.
/// So are its spellings a browser normalizes to `//host` on an http(s) page: `/\host`,
/// `\\host`, and `//host` with a tab or newline inside (a backslash counts as `/` there, and
/// tab/CR/LF are dropped). This is a scheme filter, **not open-redirect protection**: never
/// pass it a user-supplied URL expecting it to keep the link on your own origin.
///
/// **Not an escaper.** The returned string still has to be HTML-escaped into the attribute,
/// as every onrush builder does. A character reference is not a colon to this filter, so
/// `javascript&colon;alert(1)` and `javascript&#58;alert(1)` pass it; escaped they render as
/// a harmless relative path, but written into an attribute unescaped the browser decodes
/// them to `javascript:`.
pub fn sanitize_url(url: &str) -> Cow<'_, str> {
    sanitize_url_or(url, "#")
}

/// [`sanitize_url`] with the replacement you choose: `url` unchanged when its scheme is
/// harmless, `fallback` otherwise. A rendered link wants `"#"` (stay on the page); a
/// redirect wants somewhere real, `"/"`. `fallback` is returned as given and is not
/// itself checked.
pub fn sanitize_url_or<'a>(url: &'a str, fallback: &'a str) -> Cow<'a, str> {
    if is_safe(url) {
        Cow::Borrowed(url)
    } else {
        // Log the scheme only. The rest of the URL can hold a secret (an `otpauth://` link
        // carries the TOTP secret, a reset link carries a token), and a log is no place for it.
        let scheme = url.split(':').next().unwrap_or("");
        let scheme = scheme.chars().take(20).collect::<String>();
        let shown = scheme.escape_debug();
        if onrush_core::error::dev_mode() {
            tracing::warn!(scheme = %shown, "refusing a URL with a disallowed scheme; using a fallback");
        } else {
            tracing::debug!(scheme = %shown, "refusing a URL with a disallowed scheme; using a fallback");
        }
        Cow::Borrowed(fallback)
    }
}

/// Whether `url` can only reach the page's own origin: a relative reference (`/path`,
/// `path`, `?q`, `#frag`, or the `#` a refused URL becomes). Anything with a scheme
/// (`https://…`, `mailto:`) or that a browser reads as protocol-relative (`//host`, `/\host`,
/// `\\host`, `\/host`, with tab/CR/LF/whitespace dropped as a browser does) is not.
/// Used to keep a CSRF token out of a form that submits elsewhere.
pub(crate) fn is_same_origin(url: &str) -> bool {
    let probe: String = url
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    let mut chars = probe.chars();
    if let (Some(a), Some(b)) = (chars.next(), chars.next())
        && matches!(a, '/' | '\\')
        && matches!(b, '/' | '\\')
    {
        return false;
    }
    let head_end = probe.find(['/', '?', '\\', '#']).unwrap_or(probe.len());
    !probe[..head_end].contains(':')
}

/// Whether a form posting to `url` (already through [`sanitize_url`]) submits to the app's
/// own origin: a relative reference ([`is_same_origin`]), or an absolute `http(s)://` URL
/// whose scheme, host and port equal `own_origin` (the configured `RUSH_HOST`, e.g.
/// `https://myapp.example`). Without `own_origin`, every absolute URL counts as foreign.
///
/// Errs toward "foreign": a userinfo (`@`) in the authority, a scheme spelling other than
/// `scheme://`, or an `own_origin` that is not a bare `http(s)://authority` all return
/// `false`, which only costs the token, never leaks it.
pub(crate) fn submits_to_own_origin(url: &str, own_origin: Option<&str>) -> bool {
    if is_same_origin(url) {
        return true;
    }
    let Some(own) = own_origin.and_then(normalize_origin) else {
        return false;
    };
    let probe: String = url
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    let Some((scheme, rest)) = probe.split_once("://") else {
        return false;
    };
    // A browser ends a special-scheme authority at `/`, `\`, `?` or `#`.
    let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    normalize_origin(&format!("{scheme}://{}", &rest[..authority_end]))
        .is_some_and(|target| target == own)
}

/// `scheme://authority`, lowercased, with the scheme's default port dropped; `None` unless
/// the scheme is `http`/`https` and the authority is non-empty with no userinfo, path, query
/// or fragment.
fn normalize_origin(origin: &str) -> Option<String> {
    let lowered = origin.trim().trim_end_matches('/').to_ascii_lowercase();
    let (scheme, authority) = lowered.split_once("://")?;
    let default_port = match scheme {
        "http" => ":80",
        "https" => ":443",
        _ => return None,
    };
    if authority.is_empty() || authority.contains(['/', '\\', '?', '#', '@']) {
        return None;
    }
    let authority = authority.strip_suffix(default_port).unwrap_or(authority);
    Some(format!("{scheme}://{authority}"))
}

fn is_safe(url: &str) -> bool {
    // What the browser compares: no control characters or whitespace of any kind, so every
    // whitespace/control variant of a scheme collapses to the plain one.
    let probe: String = url
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    if probe.starts_with('#') {
        return true;
    }
    // The scheme candidate is everything before the first path/query delimiter. `#` is not
    // one: `&#106;avascript:` must still be judged by its colon.
    let head_end = probe.find(['/', '?', '\\']).unwrap_or(probe.len());
    let head = &probe[..head_end];
    match head.find(':') {
        None => true, // relative: path, `?q`, `#frag`, `//host`
        Some(i) => {
            let scheme = head[..i].to_ascii_lowercase();
            ALLOWED_SCHEMES.contains(&scheme.as_str())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_filter_table() {
        let allowed = [
            "/posts",
            "/posts/1?x=1#top",
            "posts/1",
            "../up",
            "",
            "?page=2",
            "#frag",
            "//cdn.example.com/x",
            "http://example.com",
            "https://example.com/a?b=c:d",
            "HTTPS://EXAMPLE.COM",
            "mailto:a@b.com",
            "MailTo:a@b.com",
            "tel:+15551234",
            "/search?q=javascript:alert(1)",
            "/a#javascript:x",
            "/a:b",
            "  /padded  ",
            "ht\ttps://example.com",
            // A browser does not percent-decode a scheme: this is a relative path.
            "javascript%3Aalert(1)",
            // Off-site (open-redirect class), never a script scheme; see the doc comment.
            "/\\evil.com",
            "\\\\evil.com",
            "/\t/evil.com",
            // No literal colon: harmless only because the builders escape `&` afterwards.
            "javascript&colon;alert(1)",
            "javascript&#58;alert(1)",
        ];
        for u in allowed {
            assert_eq!(sanitize_url(u), u, "should be allowed: {u:?}");
        }
        let refused = [
            "javascript:alert(1)",
            "js:alert(1)",
            "JS:alert(1)",
            "JavaScript:alert(1)",
            "JAVASCRIPT:alert(1)",
            " javascript:alert(1)",
            "\tjavascript:alert(1)",
            "\n\rjavascript:alert(1)",
            "\u{1}javascript:alert(1)",
            "java\tscript:alert(1)",
            "java\nscript:alert(1)",
            "java\rscript:alert(1)",
            "java\0script:alert(1)",
            "javas\u{0b}cript:alert(1)",
            "\u{a0}javascript:alert(1)",
            "\u{2028}javascript:alert(1)",
            "javascript\t:alert(1)",
            "javascript :alert(1)",
            "javascript://%0aalert(1)",
            "javascript:/*x*/alert(1)",
            "&#106;avascript:alert(1)",
            "&#x6A;avascript:alert(1)",
            "java&Tab;script:alert(1)",
            "java&#115;cript:alert(1)",
            "jav&#x61;script:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "DATA:text/html;base64,AAAA",
            "vbscript:msgbox(1)",
            "file:///etc/passwd",
            "blob:https://example.com/x",
            "ftp://example.com",
            "foo:bar",
            "x:y",
            ":x",
        ];
        for u in refused {
            assert_eq!(sanitize_url(u), "#", "should be refused: {u:?}");
        }
    }

    #[test]
    fn own_origin_is_matched_exactly() {
        let own = Some("https://myapp.example");
        for same in [
            "/posts",
            "https://myapp.example/posts",
            "HTTPS://MyApp.Example/posts",
            "https://myapp.example:443/posts",
            "https://myapp.example",
            "https://myapp.example?x=1",
            " https://myapp.example/x",
        ] {
            assert!(submits_to_own_origin(same, own), "{same:?}");
        }
        for foreign in [
            "https://evil.example/posts",
            "http://myapp.example/posts",
            "https://myapp.example:8443/posts",
            "https://myapp.example.evil.example/x",
            "https://myapp.example@evil.example/x",
            "https://evil.example#@myapp.example",
            "https://evil.example\\@myapp.example",
            "//myapp.example/posts",
            "mailto:a@myapp.example",
        ] {
            assert!(!submits_to_own_origin(foreign, own), "{foreign:?}");
        }
        // No configured origin, or one that is not a bare origin: every absolute URL is foreign.
        assert!(!submits_to_own_origin("https://myapp.example/x", None));
        assert!(!submits_to_own_origin(
            "https://myapp.example/x",
            Some("myapp.example")
        ));
        assert!(submits_to_own_origin(
            "http://localhost:4321/x",
            Some("http://localhost:4321/")
        ));
    }

    #[test]
    fn never_panics_on_odd_input() {
        for u in [
            "\u{0}",
            "\u{10ffff}",
            ":",
            "::::",
            "é:é",
            "日本語:x",
            &"a:".repeat(10_000),
        ] {
            let _ = sanitize_url(u);
        }
    }
}
