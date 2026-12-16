//! The page shell.
//!
//! `LAYOUT_TEMPLATE` is a complete, responsive HTML document — `<head>` with
//! sensible meta tags, a small built-in stylesheet, the htmx script, and the
//! onrush-live client — so a fresh app looks intentional instead of like a 1996
//! directory listing. A page fills it in by `{% extends "onrush:layout" %}` and
//! overriding the `content` block; for full control, replace the shell entirely with
//! your own template.
//!
//! Pages are rendered through `onrush_web::response`'s helpers — `page_template`
//! (with a session, so the shell carries the CSRF token and any pending flash) or
//! `layout_template` (without one, for a page safe to cache across sessions). Both
//! build their render context from [`layout_chrome_context`], which is the one place
//! the shell's session- and config-derived parts are assembled.

use minijinja::context;

/// Build the layout's *chrome* context — the parts of the page shell that come from
/// app config and the session rather than the page itself: the CSRF token, the flash
/// banner, the CSP nonce, and the trusted asset HTML (stylesheet, htmx runtime, live
/// client). The page's own template supplies its `title` and body.
///
/// This is the single spine both rendering paths sit on:
/// `onrush_web::response::page_template` (a full page whose template extends
/// `onrush:layout`) and `onrush_web::response::fragment` (a chrome-less htmx partial
/// that still needs the CSRF token for the form it re-renders). Keeping the
/// assembly here is what stops the two from drifting into disagreeing about, say,
/// which id the flash region uses.
///
/// # What each part buys you
///
/// `csrf`, when present, becomes `<meta name="csrf-token" content="…">` in the
/// document head — the Phoenix/Rails convention, so client-side code (and
/// `onrush-test`'s `TestClient`) can find the token on any page, not just pages that
/// happen to render a form or a live mount. Pass `None` for a page that will be
/// cached and shared across sessions: a baked-in token must never outlive the
/// session it was minted for.
///
/// `csp_nonce`, if present, is stamped onto the live-client `<script>`/`<style>`
/// tags as a `nonce="…"` attribute, so a `script-src`/`style-src 'nonce-…'` policy
/// doesn't block the client onrush-live ships in every page. `None` emits those tags
/// with no attribute at all. It follows the same share-nothing rule as `csrf` — a
/// nonce is only good for the one response it was minted for.
///
/// # htmx requests carry the CSRF token automatically
///
/// A `csrf` token also puts `hx-headers:inherited` on `<body>`, so **every** htmx
/// request from the page sends the token in the `X-CSRF-Token` header the browser
/// pipeline checks. Without it, any htmx request that isn't a real `<form>`
/// submission — an `hx-delete` on a button, say — is rejected: onrush requires
/// the token on non-form state-changing requests, and only a form carries the
/// hidden `_csrf_token` field.
///
/// Three htmx-4 details make this the whole story rather than a partial fix:
///
/// - The `:inherited` suffix is required. htmx 4 made attribute inheritance
///   opt-in, so a bare `hx-headers` on `<body>` would apply to `<body>` alone.
/// - Inheritance is resolved against the **live DOM** at request time, so content
///   htmx swaps in later is covered too, even though a fragment response never
///   re-renders this layout.
/// - **Both spellings are emitted on purpose.** htmx resolves an inherited
///   attribute by searching ancestors for `[hx-headers:inherited]` — but for
///   `[hx-headers]` instead when `htmx.config.implicitInheritance` is on, and the
///   official `hx-compat` extension turns that on *by default* (only
///   `htmx.config.compat.useExplicitInheritace: true` prevents it). An app loading
///   `hx-compat` would otherwise find every htmx button 403ing with nothing to
///   point at. Carrying both costs ~50 bytes and removes the footgun; whichever
///   spelling htmx looks for, it finds the same token.
///
/// Deliberately no JavaScript: an inline script would need a CSP nonce and
/// something to hang the registration off, where one attribute needs neither.
pub fn layout_chrome_context(
    flash: Option<(&str, &str)>,
    csrf: Option<&str>,
    csp_nonce: Option<&str>,
) -> minijinja::Value {
    let assets = crate::assets::current();
    let (flash_kind, flash_message) = match flash {
        Some((kind, message)) => (Some(kind), Some(message)),
        None => (None, None),
    };
    context! {
        csrf => csrf,
        csp_nonce => csp_nonce,
        flash_kind => flash_kind,
        flash_message => flash_message,
        // The id an out-of-band flash update targets — see `htmx::flash_oob`. In
        // the context (rather than hard-coded in the template) so the constant is
        // the single source of truth for both halves.
        flash_region_id => crate::htmx::FLASH_REGION_ID,
        stylesheet => stylesheet_block(&assets),
        htmx => crate::htmx::script_from(assets.htmx.as_source()),
        live_css => LIVE_CLIENT_CSS,
        live_js => LIVE_CLIENT_JS,
        dev_reload_js => dev_reload_js(),
        dev_agent_js => dev_agent_js(),
    }
}

/// The name onrush's default layout is registered under in every template engine
/// onrush builds — so any app template can extend it by that name. Registered by
/// `templating::register_framework_templates`, which every engine construction path
/// (including each dev hot-reload rebuild) runs.
pub(crate) const LAYOUT_TEMPLATE_NAME: &str = "onrush:layout";

/// onrush's default page shell, authored as a minijinja template so it is editable
/// and hot-reloadable rather than compiled in. Trusted framework HTML
/// (`stylesheet`, `htmx`, `live_css`, `live_js` — all built by onrush itself, from
/// [`layout_chrome_context`]) is injected with `| safe`; every other value is
/// auto-escaped, including anything the page put in its own context. App templates
/// author a page by `{% extends "onrush:layout" %}` and filling the `content` block,
/// which this shell leaves empty.
///
/// `title` falls back to the framework brand (matching the header) via `default()`,
/// so a page whose context forgets `title` never ships an empty `<title></title>` —
/// and doesn't error under dev mode's SemiStrict undefined handling (`default()` is
/// undefined-safe in every minijinja mode).
///
/// A child template can override, not just fill, the shell's parts — the
/// overridable blocks are `title`, `head` (empty by default; add meta tags or
/// per-page assets without replacing the shell), `header`, `content`, `footer`, and
/// `scripts` (empty by default; extra `<script>` tags, rendered *after* the htmx and
/// live-client scripts — the block to reach for when a script needs `window.htmx` to
/// already exist, e.g. registering an htmx extension, instead of `head`'s scripts,
/// which run before htmx has loaded and would need their own deferral). Two context
/// knobs customize the shell without a block override: `lang` (the `<html lang>`
/// attribute, default `en`) and `brand` (the header's home link text and the title
/// fallback, default `onrush`).
// The template source lives in `assets/layout.html` — a real file, so it gets
// editor tooling and stays out of this file's diffs. Embedded at compile time,
// exactly as a string literal here was, and registered as-is: nothing rewrites,
// trims, or reformats it on the way through.
pub(crate) const LAYOUT_TEMPLATE: &str = include_str!("../assets/layout.html");

/// Pinned DaisyUI version used by the Tailwind Play option.
const DAISYUI_VERSION: &str = "4.12.10";

/// The `<head>` stylesheet tags for the configured [`Assets`](crate::assets::Assets).
/// The built-in error page uses it, so it follows the same stylesheet choice as the
/// layout (inline default CSS, a link, a CDN script, or nothing).
pub fn stylesheet_html() -> String {
    stylesheet_block(&crate::assets::current())
}

/// The base stylesheet tags, then one `<link>` for each extra stylesheet, in order.
fn stylesheet_block(assets: &crate::assets::Assets) -> String {
    let mut out = stylesheet_tags(&assets.stylesheet);
    for href in &assets.extra_stylesheets {
        out.push_str(&format!(
            r#"<link rel="stylesheet" href="{}">"#,
            crate::escape_html(&crate::assets::asset(href))
        ));
    }
    out
}

/// Emit the `<head>` stylesheet/asset tags for a [`Stylesheet`](crate::assets::Stylesheet).
fn stylesheet_tags(stylesheet: &crate::assets::Stylesheet) -> String {
    use crate::assets::Stylesheet;
    use crate::escape_html as esc;
    match stylesheet {
        Stylesheet::Builtin => format!("<style>{DEFAULT_CSS}</style>"),
        Stylesheet::TailwindPlay { daisyui } => {
            // `crossorigin` lets the browser apply CORS to the CDN fetch (and is
            // required if you later pin it with SRI).
            let daisy = if *daisyui {
                format!(
                    r#"<link href="https://cdn.jsdelivr.net/npm/daisyui@{DAISYUI_VERSION}/dist/full.min.css" rel="stylesheet" type="text/css" crossorigin="anonymous">"#
                )
            } else {
                String::new()
            };
            format!(r#"{daisy}<script src="https://cdn.tailwindcss.com"></script>"#)
        }
        // Self-hosted hrefs pass through the fingerprint manifest (identity for a
        // foreign/CDN URL, content-hashed once `fingerprinted_static` registered it).
        Stylesheet::Href(href) => {
            format!(
                r#"<link rel="stylesheet" href="{}">"#,
                esc(&crate::assets::asset(href))
            )
        }
        Stylesheet::None => String::new(),
    }
}

/// The default stylesheet: deliberately tiny, system-font, light/dark aware.
// The stylesheet source lives in `assets/default.css`, embedded at compile time and
// served as-is. Its leading blank line is part of the shipped bytes — don't trim it.
pub const DEFAULT_CSS: &str = include_str!("../assets/default.css");

/// Styling for the live client's degraded states, always injected next to
/// [`LIVE_CLIENT_JS`] (independent of the app's stylesheet choice, so the
/// disconnected/error states are visible even with `Stylesheet::None`).
///
/// - `.rush-live-disconnected` is toggled on the mount element while its socket is
///   down (style it further in your own CSS if you want a spinner/banner).
/// - `data-rush-error` carries the dev-mode error badge text; it's rendered with a
///   CSS `::after` so the DOM morph can never wipe it.
/// - `.htmx-request` gives an htmx-driven control the same in-flight dim
///   onrush-live's own `.rush-*-loading` classes get, so a scaffolded app has a
///   loading affordance without writing CSS. It lives here, despite the constant's
///   name, for the same reason the live states do: this block is injected whatever
///   the app's `Stylesheet` choice, and an affordance that vanishes under
///   `Stylesheet::None` or Tailwind isn't one.
///
///   Scoped to form controls rather than every `.htmx-request` element on purpose.
///   htmx adds the class to the requesting element, which is often a container
///   holding an `hx-indicator`; `opacity` multiplies through descendants, so a
///   blanket rule would dim the very spinner htmx's own injected CSS reveals.
///   htmx ships those `.htmx-indicator` rules itself (`includeIndicatorCSS`
///   defaults on), so they are deliberately not duplicated here.
// The stylesheet source lives in `assets/live-client.css`, embedded at compile time
// and injected as-is. Its leading blank line is part of the shipped bytes.
pub const LIVE_CLIENT_CSS: &str = include_str!("../assets/live-client.css");

/// The onrush-live browser client: a vanilla-JS loop that joins every live view
/// on the page over **one shared WebSocket** (protocol v2 — each element gets a
/// client-generated instance ref, and all frames carry the ref), morphs
/// server-pushed HTML into the DOM (preserving focus, input values, and cursor),
/// ships DOM events back (with `rush-value-*` data and `rush-debounce` support),
/// reconnects with exponential backoff + jitter (re-joining every element), and
/// keeps the idle connection alive with application-level pings. Kept
/// dependency-free and inlined so there's nothing to install. (See `onrush-live`
/// for the server half of the protocol; `layout.rs` tests pin the load-bearing
/// hooks here.)
// The client source lives in `assets/live-client.js` — ~780 lines of real JavaScript,
// with syntax highlighting and editor tooling instead of a Rust raw string. Embedded
// at compile time and inlined into the page as-is: no minification, no templating.
// Its leading blank line is part of the shipped bytes.
pub const LIVE_CLIENT_JS: &str = include_str!("../assets/live-client.js");

/// The browser script of a derived page with `live;` (`resources "/posts" => derived Post { live; }`).
///
/// - It opens an `EventSource` for the page.
/// - On `refresh`, it gets the page again and replaces the content of `#rush-live-region`. It keeps
///   checked checkboxes. It waits while the viewer types in the region.
/// - On `gone`, it goes to the index.
///
/// The engine puts the script in the page with the CSP nonce, and only if the mount has `live;`.
pub const LIVE_REGION_JS: &str = include_str!("../assets/live-region.js");

/// The dev-only browser auto-reload client `rush dev` relies on: opens an
/// `EventSource` to `/__rush/dev/reload` (mounted only in development — see
/// `onrush_web::Onrush`'s `dev_reload` module, gated on
/// [`dev_mode`](onrush_core::error::dev_mode)) and reloads the page on every
/// `reload` event it sends. Never referenced directly by app code — injected
/// automatically (via the private `dev_reload_js` helper below) into
/// [`layout_chrome_context`], exactly like [`LIVE_CLIENT_JS`], so a page gets it
/// with zero wiring.
// The script source lives in `assets/dev-reload.js`, embedded at compile time and
// inlined as-is. Its leading blank line is part of the shipped bytes.
pub const DEV_RELOAD_JS: &str = include_str!("../assets/dev-reload.js");

/// [`DEV_RELOAD_JS`] when [`dev_mode`](onrush_core::error::dev_mode) is on, `""`
/// otherwise — what [`layout_chrome_context`] injects as `dev_reload_js`. The
/// layout template only emits a `<script>` tag for it when it's non-empty, so a
/// production page carries no trace of this feature at all — and, since
/// `Onrush::serve` mounts the endpoint it would talk to only in development,
/// nothing would answer it there either.
fn dev_reload_js() -> &'static str {
    if onrush_core::error::dev_mode() {
        DEV_RELOAD_JS
    } else {
        ""
    }
}

/// The dev-only in-page agent overlay: a chat panel, an element picker, and the browser half
/// of the agent's DevTools-grade inspection tools (computed styles, DOM snapshots, matched CSS
/// rules, and a console buffer). Talks to `onrush-introspect`'s `AgentServer`, which the app
/// mounts itself in development — see that crate's `agent` module doc for why this half and
/// the server half live in different crates.
///
/// Injected automatically, exactly like [`DEV_RELOAD_JS`], so a dev page gets it with zero
/// wiring. **It degrades to nothing when the endpoint is absent**: an app that hasn't mounted
/// `AgentServer` answers the overlay's boot probe with a 404, and the overlay removes itself
/// from the DOM rather than leaving a control that does nothing.
// The script source lives in `assets/dev-agent.js`, embedded at compile time and inlined
// as-is. Its leading blank line is part of the shipped bytes.
pub const DEV_AGENT_JS: &str = include_str!("../assets/dev-agent.js");

/// [`DEV_AGENT_JS`] when [`dev_mode`](onrush_core::error::dev_mode) is on, `""` otherwise —
/// the same production guarantee [`dev_reload_js`] gives: the layout only emits a `<script>`
/// tag for a non-empty value, so a production page carries none of the overlay's bytes at all.
fn dev_agent_js() -> &'static str {
    if onrush_core::error::dev_mode() {
        DEV_AGENT_JS
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::Stylesheet;

    /// Render a page the way an app does: a template that `{% extends %}` the shell
    /// and fills its `content` block, against a chrome context.
    ///
    /// The shell has no way to be rendered on its own — its `content` block is empty
    /// by design — so exercising it means going through a child template, which is
    /// also the only shape app code ever uses. `content` is spliced into the child's
    /// source as literal template text, so these tests pass finished HTML exactly as
    /// a real `{% block content %}` body would contain it.
    fn render_page(
        title: &str,
        flash: Option<(&str, &str)>,
        csrf: Option<&str>,
        csp_nonce: Option<&str>,
        content: &str,
    ) -> String {
        let mut env = crate::templating::base_environment();
        env.add_template(LAYOUT_TEMPLATE_NAME, LAYOUT_TEMPLATE)
            .expect("onrush's built-in layout template compiles");
        env.add_template_owned(
            "page",
            format!(
                r#"{{% extends "{LAYOUT_TEMPLATE_NAME}" %}}{{% block content %}}{content}{{% endblock %}}"#
            ),
        )
        .expect("the test page template compiles");
        let ctx = context! { title => title, ..layout_chrome_context(flash, csrf, csp_nonce) };
        crate::templating::render_to_string(&env, "page", ctx).expect("the test page renders")
    }

    /// [`render_page`] for the session-less case — the shape `layout_template`
    /// renders for a page that will be cached and shared across sessions.
    fn render_anonymous_page(title: &str, flash: Option<(&str, &str)>, content: &str) -> String {
        render_page(title, flash, None, None, content)
    }

    #[test]
    fn a_session_page_puts_the_csrf_token_on_body_for_htmx() {
        let html = render_page("Home", None, Some("tok123"), None, "<p>hi</p>");
        // `:inherited` is not decoration: htmx 4 made inheritance opt-in, so a bare
        // `hx-headers` here would cover `<body>` and nothing inside it — every
        // non-form htmx request on the page would still 403.
        assert!(
            html.contains(r#"hx-headers:inherited='{"X-CSRF-Token": "tok123"}'"#),
            "body is missing the inherited CSRF header: {html}"
        );
        // And the bare spelling, which is the one htmx looks up on ancestors when
        // `implicitInheritance` is on — which `hx-compat` enables by default.
        // Without this, loading hx-compat silently 403s every htmx button.
        assert!(
            html.contains(r#"hx-headers='{"X-CSRF-Token": "tok123"}'"#),
            "body is missing the implicit-inheritance fallback: {html}"
        );
    }

    #[test]
    fn a_session_less_page_carries_no_csrf_header() {
        // A cached/static page (the `layout_template` path, which passes no session)
        // must never bake in a token — the same reasoning that keeps it nonce-free.
        // This is the tripwire for the test above.
        let html = render_anonymous_page("Home", None, "<p>hi</p>");
        assert!(
            !html.contains("hx-headers"),
            "token leaked into a shared page"
        );
        assert!(!html.contains("X-CSRF-Token"));
    }

    #[test]
    fn the_flash_region_is_addressable_for_out_of_band_updates() {
        // `htmx::flash_oob` targets this id; without the container it renders into
        // nothing and the message is silently dropped.
        let html = render_anonymous_page("Home", Some(("success", "Saved!")), "<p>hi</p>");
        assert!(html.contains(&format!(r#"<div id="{}">"#, crate::htmx::FLASH_REGION_ID)));
        assert!(html.contains("Saved!"));
        // The container exists even with no flash, so a swap can populate it.
        let empty = render_anonymous_page("Home", None, "<p>hi</p>");
        assert!(empty.contains(&format!(r#"<div id="{}">"#, crate::htmx::FLASH_REGION_ID)));
    }

    #[test]
    fn the_always_injected_css_gives_htmx_controls_a_loading_state() {
        // Matches onrush-live's `.rush-*-loading` dim. Scoped to controls so it
        // can't multiply against htmx's own `.htmx-indicator` opacity.
        assert!(LIVE_CLIENT_CSS.contains("button.htmx-request"));
        // htmx injects the `.htmx-indicator` rules itself; duplicating them here
        // would fight its defaults.
        assert!(!LIVE_CLIENT_CSS.contains(".htmx-indicator"));
    }

    #[test]
    fn the_shell_renders_a_full_document() {
        let html = render_anonymous_page("Home", None, "<p>hi</p>");
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<title>Home</title>"));
        assert!(html.contains("hi"));
        // The default is vendored + self-hosted, not the CDN — see
        // `onrush_view::assets`'s module docs for why.
        assert!(html.contains("src=\"/static/vendor/htmx.min.js\""));
        assert!(!html.contains("htmx.org"));
    }

    #[test]
    fn default_assets_keep_the_builtin_stylesheet_and_the_switch_removes_it() {
        use crate::assets::Assets;
        // New apps keep the default stylesheet.
        let default = stylesheet_tags(&Assets::default().stylesheet);
        assert!(default.starts_with("<style>") && default.contains("--accent"));
        // One call removes it, with no link and no inline CSS left.
        let off = Assets::default().no_stylesheet();
        assert_eq!(off.stylesheet, Stylesheet::None);
        assert_eq!(stylesheet_tags(&off.stylesheet), "");
        // A pre-built sheet replaces it: a link, no default CSS.
        let tw = stylesheet_tags(
            &Assets::default()
                .stylesheet_href("/static/app.css")
                .stylesheet,
        );
        assert!(tw.contains("<link") && !tw.contains("--accent") && !tw.contains("<style"));
    }

    /// The built-in resource and auth pages (and so the pages that `rush eject` copies)
    /// style themselves with class names only. A page never needs the default
    /// stylesheet to work, and it carries no inline style that an app cannot replace.
    #[test]
    fn built_in_pages_use_class_names_only() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        for dir in ["resource", "auth"] {
            for entry in std::fs::read_dir(root.join(dir)).unwrap() {
                let path = entry.unwrap().path();
                let html = std::fs::read_to_string(&path).unwrap();
                assert!(
                    !html.contains(" style=") && !html.contains("<style"),
                    "{} carries inline style",
                    path.display()
                );
            }
        }
        // The layout has one inline style: the always-on live-client state CSS.
        let layout = std::fs::read_to_string(root.join("layout.html")).unwrap();
        assert_eq!(layout.matches("<style").count(), 1);
        assert!(layout.contains("{{ live_css | safe }}"));
        assert!(!layout.contains(" style="));
    }

    #[test]
    fn extra_stylesheets_follow_the_base_in_order() {
        let a = crate::assets::Assets::default()
            .stylesheet_href("/static/app.css")
            .extra_stylesheet("/static/one.css")
            .extra_stylesheet("/static/two.css");
        let html = stylesheet_block(&a);
        let at = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {html}"))
        };
        assert!(at("/static/app.css") < at("/static/one.css"));
        assert!(at("/static/one.css") < at("/static/two.css"));
        // It adds to the built-in sheet and to `no_stylesheet`, too.
        let builtin =
            stylesheet_block(&crate::assets::Assets::default().extra_stylesheet("/x.css"));
        assert!(builtin.starts_with("<style>") && builtin.ends_with(r#"href="/x.css">"#));
        let none = stylesheet_block(
            &crate::assets::Assets::default()
                .no_stylesheet()
                .extra_stylesheet("/x.css"),
        );
        assert_eq!(none, r#"<link rel="stylesheet" href="/x.css">"#);
        // The href is escaped.
        let odd = stylesheet_block(
            &crate::assets::Assets::default()
                .no_stylesheet()
                .extra_stylesheet("/a\"b.css"),
        );
        assert!(odd.contains("&quot;") && !odd.contains("a\"b"), "{odd}");
        // An absolute URL is linked as written (only escaped).
        let cdn = stylesheet_block(
            &crate::assets::Assets::default()
                .no_stylesheet()
                .extra_stylesheet("https://cdn.example/x.css?v=1&y=2"),
        );
        assert_eq!(
            cdn,
            r#"<link rel="stylesheet" href="https://cdn.example/x.css?v=1&amp;y=2">"#
        );
    }

    #[test]
    fn stylesheet_tags_per_source() {
        // Built-in inlines the stylesheet.
        assert!(stylesheet_tags(&Stylesheet::Builtin).contains("<style>"));
        // Tailwind Play pulls the CDN script (+ DaisyUI when asked).
        let tw = stylesheet_tags(&Stylesheet::TailwindPlay { daisyui: true });
        assert!(tw.contains("cdn.tailwindcss.com"));
        assert!(tw.contains("daisyui"));
        // The DaisyUI CDN link carries crossorigin (security-relevant; guard the regression).
        assert!(tw.contains("crossorigin=\"anonymous\""));
        let tw_no_daisy = stylesheet_tags(&Stylesheet::TailwindPlay { daisyui: false });
        assert!(!tw_no_daisy.contains("daisyui"));
        // A pre-built stylesheet is a plain link; no inline CSS or CDN.
        let href = stylesheet_tags(&Stylesheet::Href("/static/app.css".into()));
        assert!(href.contains("href=\"/static/app.css\""));
        assert!(!href.contains("<style>"));
        // None emits nothing.
        assert_eq!(stylesheet_tags(&Stylesheet::None), "");
    }

    // The headline M-18 guarantee: a self-hosted stylesheet URL is rewritten to its
    // fingerprinted form at render time. Without this test, deleting the `asset()` wrap
    // in stylesheet_tags would pass every other test (they use unregistered URLs).
    #[test]
    fn self_hosted_stylesheet_is_rewritten_to_the_fingerprinted_url() {
        let dir = onrush_test::unique_temp_dir("lay-fp");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.css"), b"body{color:blue}").unwrap();
        // Distinct mount so the process-global manifest can't collide with other tests.
        crate::assets::fingerprint_dir("/laystatic", &dir).unwrap();

        let hashed = crate::assets::asset("/laystatic/app.css");
        assert!(
            hashed.contains("/app-") && hashed != "/laystatic/app.css",
            "{hashed}"
        );

        // stylesheet_tags must emit the HASHED url, not the plain one.
        let tag = stylesheet_tags(&Stylesheet::Href("/laystatic/app.css".into()));
        assert!(tag.contains(&format!("href=\"{hashed}\"")), "{tag}");
        assert!(
            !tag.contains("href=\"/laystatic/app.css\""),
            "plain url leaked: {tag}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flash_renders_when_present() {
        let html = render_anonymous_page("X", Some(("error", "boom")), "");
        assert!(html.contains("flash--error"));
        assert!(html.contains("boom"));
    }

    #[test]
    fn no_flash_when_absent() {
        let html = render_anonymous_page("X", None, "");
        assert!(!html.contains("role=\"alert\""));
    }

    /// This crate's own unit tests run with `dev_mode()` off (see
    /// `tests/dev_reload_script.rs` for the on case, in its own binary — the flag
    /// is process-global) — pin that a plain build carries no trace of the
    /// dev-reload client: no `<script>` for it, and not even an `EventSource`
    /// string anywhere in the page a determined reader could find.
    #[test]
    fn dev_reload_script_is_absent_outside_dev_mode() {
        assert!(!onrush_core::error::dev_mode());
        let html = render_anonymous_page("X", None, "");
        assert!(!html.contains("EventSource"), "got: {html}");
        assert!(!html.contains("__rush/dev/reload"), "got: {html}");
    }

    /// Layer 1 of the dev agent's production-safety story (see `onrush_introspect::agent`'s
    /// module doc for all four): a production page must carry **none** of the overlay — not a
    /// disabled version of it, not an empty tag. This asserts on the endpoint path and on the
    /// panel's own markers rather than on something generic, so it keeps meaning if the
    /// overlay is rewritten.
    #[test]
    fn dev_agent_script_is_absent_outside_dev_mode() {
        assert!(!onrush_core::error::dev_mode());
        let html = render_anonymous_page("X", None, "");
        assert!(!html.contains("__rush/dev/agent"), "got: {html}");
        assert!(!html.contains("__rushDevAgent"), "got: {html}");
        assert!(!html.contains("data-rush-dev-agent"), "got: {html}");
    }

    /// The template name is a dev-only diagnostic; a production page must not advertise its
    /// own template path.
    #[test]
    fn template_attribution_is_absent_outside_dev_mode() {
        assert!(!onrush_core::error::dev_mode());
        let html = render_anonymous_page("X", None, "");
        assert!(!html.contains("data-onrush-template"), "got: {html}");
    }

    /// The overlay's load-bearing hooks, pinned the way `live_client_keeps_its_load_bearing_hooks`
    /// pins the live client's. Each of these is something a plausible refactor would quietly
    /// break, with no compiler and (in this repo) no JS test runner to catch it.
    #[test]
    fn dev_agent_keeps_its_load_bearing_hooks() {
        let js = DEV_AGENT_JS;

        // One overlay per page — the same guard shape dev-reload.js uses.
        assert!(js.contains("if (window.__rushDevAgent) return;"));

        // Every request carries the custom header that forces a CORS preflight. Without it the
        // server 404s (by design), so dropping it silently disables the whole feature.
        assert!(js.contains("'X-Rush-Agent': '1'"));

        // Turn lifecycle: start a turn, then read it back on a resumable stream. A refactor
        // back to "POST returns the stream" would break resumption across the reload the agent
        // itself triggers — see `agent::turns`' module doc.
        assert!(js.contains("BASE + '/turns'"));
        assert!(js.contains("new EventSource(BASE + '/turns/' + turnId + '/events')"));

        // The wire shape: one message plus the Claude Code session to resume, never a
        // transcript. The backend spawns `claude` per message and Claude Code owns the history,
        // so a POST that forgot `session_id` would start a fresh conversation every turn — the
        // panel would look fine and the agent would have amnesia.
        assert!(js.contains("JSON.stringify({ message: full, session_id: state.sessionId })"));
        assert!(
            js.contains("state.sessionId = body.session_id;"),
            "the session id the server mints must be stored, or every turn starts over"
        );

        // State must live in sessionStorage: it has to survive dev-reload.js's location.reload()
        // but must not leak between tabs.
        assert!(js.contains("sessionStorage.getItem(STORE)"));
        assert!(js.contains("sessionStorage.setItem(STORE, payload)"));
        // …and what is stored is the session id plus a display log, NOT a conversation. Pinned
        // as the state initializer because that is the one place the whole shape is visible.
        assert!(js.contains(
            "var state = { sessionId: null, renderedLog: [], open: false, turnId: null, epoch: null };"
        ));
        // The storage key is versioned, and v1 held the old Anthropic-style transcript. Reusing
        // it would merge a dead `messages` array into the live state.
        assert!(js.contains("var STORE = 'rush.devagent.v2';"));
        // Pinned against the key rather than against the API: the overlay does now use
        // localStorage, for where the developer parked the launcher — a per-machine preference
        // that should outlive the tab and carries nothing conversational. What must never move
        // is `STORE`, which is the conversation, so that is what is checked here.
        assert!(
            !js.contains("localStorage.setItem(STORE"),
            "localStorage would leak one tab's conversation into another"
        );
        assert!(!js.contains("localStorage.getItem(STORE"));

        // Shadow DOM isolation, so app CSS cannot restyle the panel and vice versa.
        assert!(js.contains("host.attachShadow({ mode: 'closed' })"));
        // adoptedStyleSheets rather than a <style> tag, so the panel needs no CSP style nonce.
        assert!(js.contains("root.adoptedStyleSheets = [sheet]"));

        // Placement. The overlay is fixed at the maximum z-index over a corner every app wants
        // (consent bars, chat widgets, toasts), so each of these is the difference between a
        // developer being able to reach their own UI and having to hide the overlay with CSS.
        //
        // Clamped on every application, not merely when the pill is dropped: a position stored
        // on a wide monitor otherwise puts it off-screen on a laptop, and an off-screen pill is
        // a worse version of the bug this fixes.
        assert!(js.contains("window.innerWidth - w - EDGE"));
        assert!(js.contains("window.addEventListener('resize', placeAll)"));
        // A node that is display:none measures 0x0; placing against that would move the visible
        // one to the wrong spot, so `place` declines and `setOpen` calls back after each flip.
        assert!(js.contains("if (!w || !h) return;"));
        // Both opposite offsets released together. A fixed element with `left` and `right` both
        // set stretches to span them, which silently turns the pill into a full-width bar.
        assert!(js.contains("node.style.right = 'auto';"));
        assert!(js.contains("node.style.bottom = 'auto';"));

        // Getting back from a hidden overlay. The hidden state renders nothing at all, so every
        // one of these is load-bearing in a way the visible controls are not.
        //
        // The chord lives on the document for the overlay's whole life. Wiring it to the pill
        // would mean hiding the pill also removed the only way to unhide it.
        assert!(js.contains("document.addEventListener('keydown', onChord, true);"));
        // Matched on the physical key. `e.key` for this key is a different character on a
        // non-US layout, so a switch to it would work for the author and nobody else.
        assert!(js.contains("e.code !== 'Backquote'"));
        // …and boot reprints the way out on every load while hidden, because a note shown once
        // at the moment of hiding is gone after the reload this overlay is built to survive.
        assert!(js.contains("dev agent overlay is hidden"));
        // Placement and the hidden flag persist across the tab closing, unlike the conversation.
        assert!(js.contains("localStorage.setItem(HIDE_KEY, hidden ? '1' : '0')"));
        // The drag threshold, and the flag that swallows the click trailing a real drag —
        // without it every drop of the pill also opens the panel.
        assert!(js.contains("var DRAG_SLOP = 4;"));
        assert!(js.contains("if (suppressClick) { suppressClick = false;"));
        // Cleared on the next press, so a drag whose click never arrives cannot eat a later one.
        assert!(
            js.contains("suppressClick = false;\n    var r = launcher.getBoundingClientRect();")
        );

        // The four browser-side tools the server advertises but cannot implement.
        for tool in [
            "inspect_element",
            "dom_snapshot",
            "matched_rules",
            "read_console",
        ] {
            assert!(
                js.contains(tool),
                "browser tool `{tool}` is missing from the overlay"
            );
        }
        // …and the POST that returns their results to the tool call waiting on the other side.
        // The `call_id` is what pairs the answer with that specific pending call; without it
        // the round trip still looks complete here and times out over there.
        assert!(js.contains("'/tool_result'"));
        assert!(js.contains("call_id: callId"));

        // The overlay no longer knows anything about an API key: the backend spawns the local
        // `claude` CLI, which is already authenticated. A copy-paste of the old 503 message
        // would send developers hunting for a variable that does nothing.
        assert!(
            !js.contains("ANTHROPIC"),
            "the dev agent is backed by the `claude` CLI, not by an API key"
        );

        // Degrading to nothing when the app didn't mount AgentServer.
        assert!(js.contains("host.remove()"));

        // The pre-reload flush: the turn id must hit sessionStorage before dev-reload.js
        // navigates, or the reconnect-after-reload story silently stops working whenever the
        // throttled save loses the race.
        assert!(js.contains("addEventListener('pagehide'"));

        // The two ways out of a stuck panel. Both were absent, and both were one-way doors:
        // `send()` refuses a second message while `state.turnId` is set, and nothing ever
        // cleared `state.sessionId`.
        //
        // * A turn can be abandoned. Removing it server-side is the cancellation — the driver's
        //   liveness check kills the `claude` process within two seconds — so this DELETE is the
        //   whole mechanism, not a hint to some other one.
        assert!(
            js.contains("fetch(BASE + '/turns/' + turnId, { method: 'DELETE', headers: HEADERS })"),
            "without a stop control a wedged `claude` can only be escaped by restarting `rush dev`"
        );
        // * A dead session id can be forgotten, both on the server's say-so and on demand.
        //   `sessionStorage` is keyed by origin, so a second project on the same
        //   `localhost:4321` inherits the first one's session and `--resume` fails forever.
        assert!(
            js.contains("case 'session_reset':"),
            "the server's dead-session signal must clear the stored id, or every later message \
             repeats the same failure"
        );
        assert!(
            js.contains("state.sessionId = null;"),
            "…and clearing it is what the signal has to actually do"
        );
    }

    #[test]
    fn title_is_escaped() {
        let html = render_anonymous_page("<x>", None, "");
        assert!(html.contains("&lt;x&gt;"));
    }

    /// A `{% block content %}` body is template *source*, not a context value, so
    /// the escaped entities an app writes there (or that an `| safe`-marked helper
    /// fragment carries) must reach the browser verbatim — NOT be re-escaped into
    /// `&amp;lt;`. Guards against a shell change that would wrap the block's output
    /// in a second escaping pass and double-escape every page body.
    #[test]
    fn the_content_block_is_not_double_escaped() {
        let html = render_anonymous_page("T", None, "<p>x&lt;script&gt;y</p>");
        assert!(html.contains("x&lt;script&gt;y"), "got: {html}");
        assert!(
            !html.contains("&amp;lt;"),
            "content must not be double-escaped: {html}"
        );
    }

    /// The script of a `derived … { live; }` page is an inline string that no test here runs.
    /// Pin the behaviour that a headless Chromium run against `examples/blog` checked, so a
    /// refactor cannot drop it silently.
    #[test]
    fn live_region_script_keeps_its_browser_contracts() {
        let js = LIVE_REGION_JS;
        // A deferred refresh (the viewer was typing, or a fetch was in flight) fetches the page
        // one time: `again` is cleared when a fetch starts, not only when the next one is queued.
        // Without it, the page was fetched twice, and the second fetch could find the record
        // destroyed (a 404 in the console).
        assert!(
            js.contains("again = false;\n    busy = true;"),
            "a refresh clears `again` as it starts"
        );
        assert!(js.contains("if (again) setTimeout(refresh, 250);"));
        // A region that left the document (htmx swapped the body for a boosted link) closes
        // its stream, and its `gone` does not move the page that replaced it.
        assert!(js.contains("region.isConnected"));
        assert!(js.contains("if (!detached() && gone) location.assign(gone);"));
        assert!(js.contains("if (window.__rushLiveSource) window.__rushLiveSource.close();"));
        // htmx 4 has no MutationObserver: swapped `hx-*` markup needs `process`.
        assert!(js.contains("window.htmx.process(region)"));
        // A page restored from the back-forward cache opens its stream again.
        assert!(js.contains("e.persisted"));
        // The swap reads the region of the app's own page (same URL, same origin), never the
        // stream: the stream carries no markup.
        assert!(js.contains("fetch(location.href, {credentials: 'same-origin'"));
        assert_eq!(js.matches("new EventSource(").count(), 1);
    }

    /// The live client is an inline string the compiler can't check, so pin its
    /// load-bearing hooks here: if a refactor drops multiplexing, reconnect,
    /// morphing, the observer, keepalive, or a protocol handler, this fails
    /// instead of users' widgets silently dying.
    #[test]
    fn live_client_keeps_its_load_bearing_hooks() {
        let js = LIVE_CLIENT_JS;
        // Protocol v2 multiplexing: the client constructs exactly ONE WebSocket —
        // a page with N mounts shares it; every view joins over it by ref.
        assert_eq!(
            js.matches("new WebSocket").count(),
            1,
            "the client must keep a single shared connection"
        );
        assert!(js.contains("var conn = null"));
        // Each element joins with its client-generated instance ref (+ csrf, and
        // params when present), and events/leaves carry the ref.
        assert!(js.contains("'r' + (++refSeq)"));
        assert!(js.contains("{t:'join', ref: state.ref, view: state.view, csrf: state.csrf}"));
        assert!(js.contains("{t:'leave', ref: state.ref}"));
        assert!(js.contains("{t:'event', ref: state.ref, event: event, payload: payload}"));
        assert!(js.contains("data-rush-params"));
        // Reconnect loop: backoff with jitter re-joins every live element; a fatal
        // per-ref error (the old 44xx close codes) kills only its ref, for good.
        assert!(js.contains("BACKOFF_BASE * Math.pow(2, attempts)"));
        assert!(js.contains("Math.random()"));
        assert!(js.contains("liveStates(c).forEach(function(state){ sendJoin(c, state); });"));
        assert!(js.contains("msg.fatal"));
        assert!(js.contains("state.dead = true"));
        assert!(js.contains("rush-live-disconnected"));
        // Keepalive against proxy idle timeouts — one ping loop per socket.
        assert!(js.contains("{t:'ping'}"));
        assert!(js.contains("PING_EVERY"));
        assert_eq!(js.matches("setInterval").count(), 1);
        // Morph entry point replaces the old innerHTML swap.
        assert!(js.contains("function morph(el, html, preserveAllFormState)"));
        assert!(js.contains("morphChildren"));
        assert!(!js.contains("el.innerHTML = msg.html"));
        // Every Outgoing protocol variant has a handler.
        for tag in [
            "'render'",
            "'stream'",
            "'reply'",
            "'pushevent'",
            "'uploadslots'",
            "'redirect'",
            "'patch'",
            "'error'",
            "'pong'",
        ] {
            assert!(js.contains(&format!("msg.t === {tag}")), "missing {tag}");
        }
        assert!(js.contains("location.assign(msg.to)"));
        // Live navigation (M-26): patch updates history without a socket
        // teardown; a reconnect after any patch must not replay stale params
        // (so it forces a real reload instead of a rejoin), and back/forward
        // always reloads (no client-side params-from-URL reconstruction yet).
        assert!(
            js.contains("history[msg.replace ? 'replaceState' : 'pushState'](null, '', msg.to)")
        );
        // `patched` is PER-REF state (set on the joining element's own mount
        // state), not a connection-wide flag — a patch on one widget must not
        // force a full-page reload for every other, never-patched widget on
        // the same shared socket.
        assert!(js.contains("state.patched = true"));
        assert!(
            !js.contains("c.patched"),
            "patched must not live on the connection object"
        );
        // The reload-vs-rejoin decision is scoped to still-alive refs only,
        // and goes through the SAME backoff/jitter as a normal reconnect —
        // never a synchronous, unstaggered `location.reload()` that would
        // turn a mass-disconnect (a redeploy) into a synchronized reload storm.
        assert!(js.contains("alive.some(function(state){ return state.patched; })"));
        assert!(
            !js.contains("if (c.patched) { location.reload(); return; }"),
            "the old unstaggered, connection-wide reload must be gone"
        );
        assert!(
            js.contains(
                "c.retryTimer = setTimeout(function(){ location.reload(); }, backoff(c.attempts++));"
            ),
            "the patch-triggered reload must be scheduled through the same jittered backoff as a normal reconnect"
        );
        // Ordering: a clean teardown of the last live ref (`!alive.length`)
        // must win over a stale `anyPatched` from some earlier, now-gone ref
        // — pin the exact adjacency so a reorder can't silently resurrect the
        // "reload on quiesce" bug the final review caught.
        assert!(
            js.contains(
                "if (!alive.length) { conn = null; return; } // every ref dead or removed: stay down\n      if (anyPatched) {"
            ),
            "the empty-alive-list check must come immediately before the anyPatched reload branch"
        );
        assert!(js.contains("window.addEventListener('popstate'"));
        // Streams: per-item ops applied into rush-stream containers, whose
        // children the morph must leave alone.
        assert!(js.contains("function applyStream"));
        assert!(js.contains("op.op === 'insert'"));
        assert!(js.contains("op.op === 'delete'"));
        assert!(js.contains("op.op === 'reset'"));
        assert!(js.contains("rush-stream-limit"));
        assert!(js.contains("from.hasAttribute('rush-stream')"));
        assert!(js.contains("console.error"));
        // Load-bearing stream invariants that a `contains` check alone would miss —
        // pin the exact orderings/directions whose inversion silently corrupts the DOM
        // (no JS engine runs here, so these guard the source against a bad refactor):
        // (1) the morph-skip must precede the morphChildren call, or a full render
        // wipes op-owned children — pin the exact adjacency (skip return, then the call).
        assert!(
            js.contains(
                "from.hasAttribute('rush-stream')) return;\n    morphChildren(from, to, preserveAllFormState);"
            ),
            "morph-skip must come immediately before the morphChildren call"
        );
        // (2) insert honors `at`: prepend before firstChild, append otherwise.
        assert!(js.contains("container.insertBefore(node, container.firstChild)"));
        assert!(js.contains("container.appendChild(node)"));
        // (3) the limit trims the FAR end from the insertion point.
        assert!(
            js.contains(
                "at === 'start' ? container.lastElementChild : container.firstElementChild"
            )
        );
        // (4) reconnect resets streams before the resync render; the post-render hook
        // pass skips op-owned items (they fire via applyStream, not the render).
        assert!(js.contains("resetStreams(state.el)"));
        assert!(js.contains("runHooks(state, state.el, true)"));
        // Event payload mechanics: rush-value-* collection and debounce.
        assert!(js.contains("rush-value-"));
        assert!(js.contains("rush-debounce"));
        // JS hooks' interop channel: hook -> server (pushEvent, correlated by a
        // per-view hook_ref carried on the same {t:'event'} frame rush-click
        // uses) and server -> hook (handleEvent, fed by 'pushevent' frames).
        // Callbacks run with `this` bound to the hook's own context object, not
        // the bare element — pin the `.call(ctx, el)` binding so a refactor
        // can't silently drop `this.pushEvent`/`this.handleEvent`.
        assert!(js.contains("pushEvent: function(event, payload, callback)"));
        assert!(js.contains("handleEvent: function(event, callback)"));
        assert!(js.contains("frame.hook_ref = 'h' + (++state.hookRefSeq)"));
        assert!(js.contains("hook.mounted.call(ctx, el)"));
        assert!(js.contains("hook.updated.call(el.__rushHookCtx, el)"));
        assert!(js.contains("hook.destroyed.call(ctx, el)"));
        // A destroyed hook's handleEvent registrations must be unregistered, or a
        // removed widget's callback keeps firing against a detached element —
        // pin both the per-context bookkeeping and the destroy-time cleanup call.
        assert!(js.contains("ctx.__offHookListeners()"));
        assert!(js.contains("registered.push({event: event, callback: callback})"));
        assert!(js.contains("function offHookEvent(state, event, callback)"));
        // A pending pushEvent reply can never be answered by a fresh post-reconnect
        // mount (the old socket — and its hook_ref numbering — is gone), so it must
        // be cleared on disconnect rather than left to leak forever.
        assert!(js.contains("state.hookReplies = {};"));
        // mounted() fires from mount() BEFORE this ref's join is even sent (see
        // the mount() call site below) — a pushEvent from mounted() must not be
        // silently dropped by a socket that isn't open/joined yet. Pin the
        // buffer-then-flush-after-join mechanism so a refactor can't quietly
        // reintroduce that footgun.
        assert!(js.contains("state.pendingHookPushes.push(frame)"));
        assert!(js.contains("state.joined = true"));
        assert!(
            js.contains("c.ws.send(JSON.stringify(join));\n    state.joined = true;"),
            "joined must flip true right after the join frame is actually sent, not before"
        );
        assert!(
            js.contains("state.pendingHookPushes.forEach(function(frame){ c.ws.send(JSON.stringify(frame)); });"),
            "buffered hook pushes must flush over the SAME socket send as the join, preserving order"
        );
        // File uploads: rush-upload (file input) and rush-drop-target (drag-drop)
        // both feed startUpload, which POSTs to the built-in /live/uploads route
        // and relays the signed completion ticket back over THIS socket — file
        // bytes never ride the WebSocket itself.
        assert!(js.contains("function startUpload(state, name, fileList, indicatorEl)"));
        assert!(js.contains("'/live/uploads'"));
        assert!(js.contains("body.append('ticket', slot.ticket)"));
        assert!(js.contains("body.append('entry_ref', entryRef)"));
        assert!(js.contains("body.append('file', file, file.name)"));
        assert!(
            js.contains("{t:'uploadcomplete', ref: state.ref, name: name, ticket: data.ticket}"),
            "the completion ticket the upload route returns must relay back with the EXACT tag uploadcomplete's Incoming variant expects"
        );
        // Client-side accept/size checks are UX only (pinned so a refactor can't
        // silently drop them, not because they're the security boundary — the
        // server re-derives the slot's real config from the signed ticket).
        assert!(js.contains("if (slot.maxSize && file.size > slot.maxSize)"));
        // Failures are reported, not just logged: the view gets the reserved
        // rush:upload_error event (the server doesn't warn about it as unhandled)
        // and the input gets a DOM event plus a CSS class.
        assert!(js.contains("send(state, 'rush:upload_error', detail)"));
        assert!(js.contains("new CustomEvent('rush:upload-error'"));
        assert!(js.contains("classList.add('rush-upload-error')"));
        for reason in [
            "too_large",
            "not_accepted",
            "too_many",
            "network",
            "server",
            "disconnected",
        ] {
            assert!(
                js.contains(reason),
                "upload failure reason {reason} missing"
            );
        }
        // The default message is client-only: the morph must skip it so it never
        // shifts positional matching of the view's own children (a rebuilt focused
        // input or rush-hook element) nor gets adopted by a view-rendered span.
        assert!(js.contains("msg.setAttribute('rush-client-only', '')"));
        assert!(js.contains("function skipClientOnly(n)"));
        assert!(js.contains("var cursor = skipClientOnly(from.firstChild)"));
        assert!(js.contains("cursor = skipClientOnly(cursor.nextSibling)"));
        // Stale messages are swept after each morph (owner gone/moved/no longer an
        // upload target), and the error class survives morphAttrs on upload targets.
        assert!(js.contains("function sweepClientOnly(parent)"));
        assert!(js.contains("msg._rushOwner = indicatorEl"));
        assert!(js.contains("if (keepErr) from.classList.add('rush-upload-error')"));
        // The error is tied to the slot, not the node (a positional morph reuses
        // nodes), and no default message is inserted inside a rush-stream container.
        assert!(js.contains("function slotOf(el)"));
        assert!(js.contains("from._rushErrSlot === slotOf(to)"));
        assert!(js.contains("slotOf(o) !== c._rushSlot"));
        assert!(js.contains("if (insideStream(indicatorEl)) return;"));
        // A late failure for slot A never lands on a node the morph re-pointed at slot B.
        assert!(js.contains("if (!indicatorEl || slotOf(indicatorEl) !== name) return;"));
        assert!(js.contains("indicatorEl._rushErrSlot = name;"));
        // Starting an upload clears the error on every target feeding that slot (input and
        // drop zone side by side), not just the element the upload started from.
        assert!(js.contains("function clearSlotErrors(state, name, indicatorEl)"));
        assert!(js.contains("if (slotOf(nodes[i]) === name) clearUploadError(nodes[i]);"));
        assert!(js.contains("clearSlotErrors(state, name, indicatorEl);"));
        assert!(js.contains("function acceptOk(accept, file)"));
        // rush-debounce (wait for quiet) vs rush-throttle (fire immediately, then
        // cool down) share one gate so click/submit/keydown/keyup all get both for
        // free — pin the exact semantics so a refactor can't collapse them into
        // the same behavior.
        assert!(js.contains("function scheduleOrFire(t, attr, fire){"));
        assert!(
            js.contains("timers[attr] = setTimeout(fire, debounceWait)"),
            "debounce state must be keyed per attr, not shared element-wide"
        );
        assert!(
            js.contains("if (until[attr] && now < until[attr]) return;"),
            "throttle must drop triggers inside the cooldown window, not queue them, and must be keyed per attr"
        );
        assert!(
            js.contains("until[attr] = now + throttleWait;\n      fire();"),
            "throttle must fire on the LEADING edge, immediately, not after the window"
        );
        // A single element can carry two independent triggers at once
        // (rush-keydown + rush-keyup, rush-focus + rush-blur) — the debounce
        // timer and throttle cooldown must not be shared between them, or a
        // quick keydown+keyup coalesces into just one of the two events.
        assert!(js.contains("scheduleOrFire(t, attr, function(){"));
        assert!(js.contains("scheduleOrFire(t, 'rush-submit', function(){"));
        // Loading-state classes: every triggering element gets a `rush-*-loading`
        // class the instant it fires, cleared in one shot by the next frame this
        // ref receives (success or error) — so a slow round trip has visible
        // feedback and a fast one never gets stuck showing it. The server sends
        // NO frame at all for an event that produces an identical render (a
        // no-op click, an ignored keypress), so a per-entry timeout is the
        // safety net — pin it, or a refactor can silently reintroduce a
        // permanently-dimmed element and an ever-growing pendingLoading array.
        assert!(js.contains("function markLoading(state, el, cls){"));
        assert!(js.contains("var LOADING_TIMEOUT = 10000;"));
        assert!(
            js.contains("state.pendingLoading.splice(i, 1);\n      el.classList.remove(cls);\n    }, LOADING_TIMEOUT);"),
            "an unanswered loading entry must self-clear its class AND unregister from pendingLoading"
        );
        assert!(js.contains("function clearLoading(state){"));
        assert!(
            js.contains("state.pendingLoading.forEach(function(p){ clearTimeout(p.timer); p.el.classList.remove(p.cls); });"),
            "a real frame arriving must cancel the fallback timeout, not race it"
        );
        assert!(
            js.contains("clearLoading(state);\n      if (msg.t === 'render') {"),
            "clearLoading must run as soon as a frame for this ref arrives, before dispatching on msg.t"
        );
        assert!(js.contains("markLoading(state, t, 'rush-submit-loading')"));
        // Form recovery on reconnect: `preserveAllFormState` threads morph ->
        // morphChildren -> morphNode -> syncFormState so a resync render (the
        // first render after a reconnect) never clobbers a field the user was
        // mid-edit on, even if it isn't the focused element right now — the
        // normal "only the focused field survives" rule only holds for renders
        // driven by a live, connected socket.
        assert!(js.contains("morphChildren(el, tpl.content, preserveAllFormState)"));
        assert!(js.contains("morphNode(match, want, preserveAllFormState)"));
        assert!(
            js.contains("morphChildren(from, to, preserveAllFormState);\n    syncFormState(from, to, preserveAllFormState);"),
            "morphNode must recurse into children before syncing this node's own form state"
        );
        assert!(
            js.contains("if (preserveAllFormState || from === document.activeElement) return;"),
            "a resync render's preserveAllFormState must bypass the focused-element-only check"
        );
        assert!(
            js.contains(
                "var wasResync = state.resync;\n        if (wasResync) { resetStreams(state.el); state.resync = false; }"
            ),
            "the resync flag must be captured before it's cleared, so it can still be passed into morph"
        );
        assert!(
            js.contains("morph(state.el, msg.html, wasResync);"),
            "the captured resync flag must be threaded into morph as preserveAllFormState"
        );
        // Dynamic mounts: the observer plus the public escape hatch.
        assert!(js.contains("MutationObserver"));
        assert!(js.contains("window.onrushLive"));
    }

    #[test]
    fn the_shell_inlines_the_live_client_and_its_css() {
        let html = render_anonymous_page("Home", None, "");
        assert!(html.contains("window.onrushLive"));
        assert!(html.contains("rush-live-disconnected"));
    }
}
