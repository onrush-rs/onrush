//! Typed conveniences for [htmx](https://htmx.org), rush's default path to
//! interactivity without hand-written JavaScript.
//!
//! You can always write htmx attributes inline in an HTML template — `hx-post`,
//! `hx-swap`, etc. are ordinary attributes:
//!
//! ```html
//! <button hx-post="/clicked" hx-swap="outerHTML">Click me</button>
//! ```
//!
//! This module adds the surrounding bits: the script include, and a couple of
//! ready-made interactive widgets for the most common patterns. They return finished,
//! already-escaped markup as a [`SafeHtml`], so a template prints one with plain
//! `{{ widget }}` (no `| safe`).

use crate::SafeHtml;
use crate::escape_html as esc;

/// The pinned htmx version rush is tested against.
///
/// htmx **4.0.0** — the first stable 4.x release (2026-08-28), no longer a
/// pre-release. Note that npm's `latest` dist-tag still resolves to the 2.x
/// line; 4.0.0 ships under `next`, so the pinned URLs name the exact version
/// rather than a tag. htmx 4 changed two defaults that matter for
/// hand-written `hx-*` attributes: attribute
/// inheritance down the DOM is now opt-in (`hx-confirm:inherited`, not bare
/// `hx-confirm`) rather than implicit, and non-2xx responses (4xx/5xx) are
/// swapped into the target by default instead of being ignored — a page
/// returning a styled error body under, say, `hx-post` now needs an explicit
/// `hx-swap` policy if it doesn't want that body swapped in. Neither behavior
/// is enforced by rush itself (htmx runs entirely client-side); this is a
/// heads-up for templates written against htmx 1.x/2.x defaults.
pub const HTMX_VERSION: &str = "4.0.0";

/// The vendored, self-hosted htmx path both [`HtmxSource::default`] and
/// [`Assets::default`](crate::assets::Assets::default) resolve to — the one answer
/// this crate gives to "what is the default htmx source" (see the `onrush_view::assets`
/// module docs for why the vendored path won over the CDN). Defined once, here, so
/// the two defaults — one per type — can't independently drift apart again.
pub const DEFAULT_HTMX_PATH: &str = "/static/vendor/htmx.min.js";

/// Where the htmx runtime should be loaded from.
///
/// This type's own [`default`](HtmxSource::default) agrees with the default *layout*
/// a `rush new` app renders (which reads [`crate::assets::current`]'s
/// [`HtmxChoice`](crate::assets::HtmxChoice) instead of this type directly): both
/// resolve to the vendored, checksum-pinned [`HtmxSource::SelfHosted`] at
/// [`DEFAULT_HTMX_PATH`] (`rush new` scaffolds the file), not the CDN — see the
/// `onrush_view::assets` module docs for why. Reach for `HtmxSource::Cdn` directly
/// (via [`script`] or `script_from`) only for ad-hoc use outside the configured
/// layout — e.g. a standalone fragment with no `Assets` config of its own.
/// [`HtmxSource::CdnPinned`] (a Subresource Integrity hash you've verified against
/// the served bytes) is the fallback for a CDN you can't vendor from at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmxSource<'a> {
    /// The pinned CDN, no SRI — convenient, but a third-party supply-chain trust.
    Cdn,
    /// The pinned CDN plus an `integrity` hash (e.g. `"sha384-…"`) you supply.
    CdnPinned(&'a str),
    /// A same-origin URL you serve yourself (recommended for production).
    SelfHosted(&'a str),
    /// Don't emit an htmx `<script>` tag at all.
    None,
}

impl Default for HtmxSource<'_> {
    /// The vendored, checksum-pinned path ([`DEFAULT_HTMX_PATH`]) — agreeing with
    /// [`Assets::default`](crate::assets::Assets::default), not the CDN. A plain
    /// enum can't derive `#[default]` onto a variant that carries data, so this is
    /// a manual impl rather than `#[derive(Default)]`; keep it in sync with
    /// `Assets::default` if `DEFAULT_HTMX_PATH` ever changes.
    fn default() -> Self {
        HtmxSource::SelfHosted(DEFAULT_HTMX_PATH)
    }
}

/// Render the htmx `<script>` tag for a given [`HtmxSource`].
pub fn script_from(source: HtmxSource<'_>) -> SafeHtml {
    let cdn = format!("https://unpkg.com/htmx.org@{HTMX_VERSION}");
    SafeHtml::from_trusted(match source {
        HtmxSource::Cdn => {
            format!(
                r#"<script src="{}" crossorigin="anonymous"></script>"#,
                esc(&cdn)
            )
        }
        HtmxSource::CdnPinned(integrity) => format!(
            r#"<script src="{}" integrity="{}" crossorigin="anonymous"></script>"#,
            esc(&cdn),
            esc(integrity)
        ),
        // A self-hosted URL is run through the fingerprint manifest so it picks up a
        // content-hashed, immutably-cacheable URL when `fingerprinted_static` served it.
        HtmxSource::SelfHosted(src) => {
            format!(
                r#"<script src="{}"></script>"#,
                esc(&crate::assets::asset(src))
            )
        }
        HtmxSource::None => String::new(),
    })
}

/// A `<script>` tag loading htmx from a CDN, pinned to [`HTMX_VERSION`]. A
/// zero-config convenience for ad-hoc use — the default *layout* a `rush new` app
/// renders does **not** call this; it goes through [`crate::assets`], whose
/// default is the vendored, checksum-pinned path (see that module's docs). Prefer
/// self-hosting via [`HtmxSource::SelfHosted`] (or pin an SRI hash via
/// [`HtmxSource::CdnPinned`]) and render with [`script_from`]: a CDN without SRI is
/// a supply-chain trust, and `rush` deliberately doesn't hard-code an `integrity`
/// hash here since it must exactly match the served bytes.
pub fn script() -> SafeHtml {
    script_from(HtmxSource::Cdn)
}

/// The `id` of the default layout's flash region — the element an out-of-band
/// flash update replaces. Emitted by
/// [`layout_chrome_context`](crate::layout::layout_chrome_context), so the layout
/// and [`flash_oob`] can't disagree about the name.
pub const FLASH_REGION_ID: &str = "rush-flash";

/// An **out-of-band** flash banner: markup a fragment response can carry so htmx
/// updates the page's flash region even though the response isn't swapped there.
///
/// A fragment has no layout, so a flash message has nowhere to render on the swap
/// itself — this is how one gets shown without a full page load. htmx pulls any
/// element marked `hx-swap-oob` out of the response and applies it to the matching
/// `id` separately, so this can simply be appended to a fragment's HTML.
///
/// ```
/// use onrush_view::htmx;
///
/// let oob = htmx::flash_oob("success", "Post created!");
/// assert!(oob.contains(r#"hx-swap-oob="true""#));
/// assert!(oob.contains("Post created!"));
/// ```
///
/// `kind` and `message` are escaped. The rendered banner matches the layout's own
/// (`.flash.flash--{kind}`, `role="alert"`), so it is styled identically whether it
/// arrived with a full page or a swap.
///
/// **Requires the default layout's flash region to be on the page.** htmx drops an
/// out-of-band element whose target `id` doesn't exist, so a hand-written shell
/// needs `<div id="rush-flash"></div>` ([`FLASH_REGION_ID`]) somewhere, or the
/// message is silently discarded. That is why `onrush_web::response::fragment`
/// doesn't emit this automatically — its `fragment_with_flash` sibling is the
/// opt-in.
pub fn flash_oob(kind: &str, message: &str) -> SafeHtml {
    SafeHtml::from_trusted(format!(
        r#"<div id="{FLASH_REGION_ID}" hx-swap-oob="true">{}</div>"#,
        flash_banner(kind, message)
    ))
}

/// The flash banner on its own, without the region wrapper: what the default
/// layout renders *inside* `#rush-flash`, and what an error fragment carries when
/// it is retargeted at that region (`HX-Retarget: #rush-flash`, `HX-Reswap:
/// innerHTML`).
///
/// ```
/// use onrush_view::htmx;
///
/// let html = htmx::flash_banner("error", "<oops>");
/// assert_eq!(html, r#"<div class="flash flash--error" role="alert">&lt;oops&gt;</div>"#);
/// ```
///
/// `kind` and `message` are escaped.
pub fn flash_banner(kind: &str, message: &str) -> SafeHtml {
    SafeHtml::from_trusted(format!(
        r#"<div class="flash flash--{}" role="alert">{}</div>"#,
        esc(kind),
        esc(message)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_agrees_with_assets_default() {
        // Two disagreeing defaults for "the" htmx source used to live in this crate:
        // HtmxSource's own #[default] (Cdn) and Assets::default()'s (SelfHosted).
        // Pin them to the one answer instead — see DEFAULT_HTMX_PATH's docs.
        assert_eq!(
            HtmxSource::default(),
            HtmxSource::SelfHosted(DEFAULT_HTMX_PATH)
        );
    }

    #[test]
    fn script_includes_pinned_version() {
        let html = script();
        assert!(html.contains(HTMX_VERSION));
        assert!(html.contains("htmx.org"));
    }

    #[test]
    fn script_from_variants() {
        assert!(script_from(HtmxSource::Cdn).contains("htmx.org"));

        let pinned = script_from(HtmxSource::CdnPinned("sha384-abc"));
        assert!(pinned.contains("integrity=\"sha384-abc\""));
        assert!(pinned.contains("htmx.org"));

        let local = script_from(HtmxSource::SelfHosted("/assets/htmx.min.js"));
        assert!(local.contains("src=\"/assets/htmx.min.js\""));
        assert!(!local.contains("htmx.org")); // no third-party CDN

        assert_eq!(script_from(HtmxSource::None), "");
    }

    #[test]
    fn self_hosted_htmx_is_rewritten_to_the_fingerprinted_url() {
        let dir = onrush_test::unique_temp_dir("htmx-fp");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("htmx.min.js"), b"/* htmx */").unwrap();
        crate::assets::fingerprint_dir("/hxstatic", &dir).unwrap();

        let hashed = crate::assets::asset("/hxstatic/htmx.min.js");
        assert!(
            hashed.contains("/htmx.min-") && hashed != "/hxstatic/htmx.min.js",
            "{hashed}"
        );
        let tag = script_from(HtmxSource::SelfHosted("/hxstatic/htmx.min.js"));
        assert!(tag.contains(&format!("src=\"{hashed}\"")), "{tag}");
        assert!(
            !tag.contains("src=\"/hxstatic/htmx.min.js\""),
            "plain url leaked: {tag}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flash_oob_targets_the_layouts_flash_region() {
        let html = flash_oob("success", "Saved!");
        // The id must match the layout's container, or htmx drops the update and
        // the message is lost silently.
        assert!(html.contains(&format!(r#"id="{FLASH_REGION_ID}""#)));
        assert!(html.contains(r#"hx-swap-oob="true""#));
        // Styled by the same classes as the layout's own banner.
        assert!(html.contains(r#"class="flash flash--success""#));
        assert!(html.contains(r#"role="alert""#));
    }

    /// The helpers return `SafeHtml`, so a template prints them with plain `{{ x }}`: a
    /// `String` here would come out entity-escaped.
    #[test]
    fn markup_helpers_print_in_a_template_without_the_safe_filter() {
        use minijinja::{Environment, context};
        let mut env = Environment::new();
        env.add_template("t.html", "{{ a }}|{{ b }}|{{ c }}")
            .unwrap();
        let out = env
            .get_template("t.html")
            .unwrap()
            .render(context! {
                a => flash_banner("info", "hi"),
                b => flash_oob("info", "hi"),
                c => script_from(HtmxSource::SelfHosted("/s.js")),
            })
            .unwrap();
        assert!(!out.contains("&lt;"), "escaped a SafeHtml: {out}");
        assert!(out.contains(r#"<div class="flash flash--info" role="alert">hi</div>"#));
        assert!(out.contains(r#"hx-swap-oob="true""#));
        assert!(out.contains("<script src="));
    }

    #[test]
    fn flash_oob_escapes_both_halves() {
        let html = flash_oob("suc\"cess", "<script>evil()</script>");
        assert!(!html.contains("<script>"), "unescaped message: {html}");
        assert!(html.contains("&lt;script&gt;"));
        // A crafted kind must not break out of the class attribute.
        assert!(!html.contains(r#"flash--suc"cess"#));
    }
}
