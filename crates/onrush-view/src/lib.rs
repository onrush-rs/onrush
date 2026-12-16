// This `#![doc = include_str!(...)]` must be the crate's *only* doc source — no
// `//!` lines before or after it. rustdoc only maps a doctest's reported
// file/line back to the included `.md` file when the whole module doc comes from
// one `include_str!`; mixing in native `//!` comments makes rustdoc attribute
// every doctest in the merged block to this file's (wrong) line instead.
#![doc = include_str!("../docs/views-templating.md")]

pub mod assets;
pub mod copy;
pub mod form;
pub mod htmx;
#[cfg(feature = "icu")]
pub(crate) mod icu;
pub mod layout;
mod local_time;
pub mod localize;
mod money;
pub mod path;
pub mod safe_html;
pub mod templating;
pub mod url;

// minijinja is re-exported so apps can build template contexts (`context!`) and reach
// the engine without adding it as a direct dependency. The HTML-file view path — the
// one onrush template system — renders through [`templating`]; pages are authored as
// `.html` files and helpers (forms, htmx) build escaped HTML strings.
pub use minijinja;
pub use safe_html::SafeHtml;
pub use url::{sanitize_url, sanitize_url_or};

/// A path under the **calling crate's own source directory**, resolved at compile
/// time — `crate_dir!("templates")` is that crate's `templates/`, whatever the
/// process working directory turns out to be.
///
/// This is the fix for the one recurring boot failure of a relative
/// [`templating::configure_dir`] (and the `Onrush::templates` builder method over it):
/// a relative path is resolved against **the directory the process was started in**,
/// which for `cargo run -p my_example` is wherever you invoked cargo, not the crate
/// root. Code that must boot from any directory — an example inside a workspace, a
/// test binary — pins the path instead:
///
/// ```ignore
/// let app = Onrush::new(config, repo).templates(crate_dir!("templates"));
/// let i18n = I18n::from_dir(crate_dir!("locales"), langid!("en-US"))?;
/// ```
///
/// It has to be a macro: `CARGO_MANIFEST_DIR` is set per *compiled crate*, so a
/// function in onrush-view reading it would report onrush-view's own directory.
/// Only expansion in the caller sees the caller's.
///
/// **Don't reach for this in an application.** `CARGO_MANIFEST_DIR` is a build-time
/// path baked into the binary: a deployed app would point at a directory that exists
/// only on the machine that compiled it. Applications want the plain relative form,
/// which follows the deployment.
#[macro_export]
macro_rules! crate_dir {
    () => {
        env!("CARGO_MANIFEST_DIR")
    };
    ($rel:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/", $rel)
    };
}

/// Minimal HTML escaping for the string-building view helpers (the htmx and form
/// helpers, and app code assembling fragment strings): escapes the characters that
/// matter in element text and double-quoted attribute values (`& < > "`). For full
/// documents/pages the templating engine auto-escapes instead.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// The items you want in scope when writing views.
pub mod prelude {
    pub use crate::assets::{self, Assets, HtmxChoice, Stylesheet};
    pub use crate::crate_dir;
    pub use crate::escape_html;
    pub use crate::form::{Field, Fieldset, Form, SubmitRow};
    pub use crate::htmx;
    pub use crate::safe_html::SafeHtml;
    pub use crate::templating;
    pub use minijinja::context;
}
