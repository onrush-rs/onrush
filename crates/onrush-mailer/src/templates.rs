//! MJML mail templates (the `templates` feature).
//!
//! At boot, [`configure_mail_templates`] walks the app's `templates/mail/` subtree,
//! compiles each `.mjml` to HTML **once** with `mrml`, and registers the result (and
//! any `.html` files verbatim) into a mailer-owned minijinja [`Environment`] seeded
//! from onrush-view's [`base_environment`] — so mail templates inherit forced HTML
//! escaping, dev-mode strict-undefined, and every app-registered `configure_env`
//! extension (custom filters, the onrush-i18n `t()` function). Per-send rendering
//! happens in [`Email::template`](crate::Email::template).

use std::path::Path;
use std::sync::OnceLock;

use onrush_core::{Context, Error, Result};
use onrush_view::minijinja::Environment;
use serde::Serialize;

/// The compiled, registered mail templates, built once by [`configure_mail_templates`].
struct MailTemplates {
    env: Environment<'static>,
}

static MAIL_TEMPLATES: OnceLock<MailTemplates> = OnceLock::new();

/// Compile and register every mail template under the app's configured
/// `templates/mail/` directory. Call once at boot, **after**
/// [`onrush_view::templating::configure_dir`] and **after** any
/// [`configure_env`](onrush_view::templating::configure_env) hooks (so the i18n `t()`
/// function is present in the mail env). First call wins; returns the number of
/// templates loaded.
///
/// Errors if `configure_dir` was never called, if the `mail/` dir can't be read, if
/// any file reads as empty (see `load_dir`'s truncation-race comment), or if any
/// `.mjml` fails to compile / any template fails to parse — a loud boot failure, the
/// mailer's analogue of [`templating::check`](onrush_view::templating::check).
///
/// Getting the `configure_env` ordering wrong does **not** fail loudly here: this
/// function's `base_environment` call only snapshots whatever `configure_env` hooks
/// are registered at the moment it runs, so registering the i18n hook *after* this
/// call doesn't error — `t()` is simply absent from the mail env, and the failure
/// only surfaces later, at the first render of a mail template that calls `t()`.
pub fn configure_mail_templates() -> Result<usize> {
    let base = onrush_view::templating::templates_dir().ok_or_else(|| {
        Error::internal(
            "configure_mail_templates: no templates dir — call \
             onrush::view::templating::configure_dir(..) first",
        )
    })?;
    let mail_dir = base.join("mail");

    let mut env = onrush_view::templating::base_environment();
    let mut count = 0usize;
    if mail_dir.is_dir() {
        load_dir(&mail_dir, &mail_dir, &mut env, &mut count)?;
    }

    // First-wins: if already configured, keep the first (idempotent for tests).
    let _ = MAIL_TEMPLATES.set(MailTemplates { env });
    Ok(count)
}

/// Recursively register `.mjml` (compiled) and `.html` (verbatim) files under `dir`,
/// named by their path relative to `root` without extension (`welcome`, `nested/x`).
fn load_dir(
    root: &Path,
    dir: &Path,
    env: &mut Environment<'static>,
    count: &mut usize,
) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("mail templates: reading {}", dir.display()))?;
    for entry in entries {
        let entry = entry.context("mail templates: dir entry")?;
        let path = entry.path();
        if path.is_dir() {
            load_dir(root, &path, env, count)?;
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let is_mjml = ext.eq_ignore_ascii_case("mjml");
        let is_html = ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm");
        if !is_mjml && !is_html {
            continue;
        }
        let name = template_name(root, &path)?;
        let source = std::fs::read_to_string(&path)
            .with_context(|| format!("mail template {}", path.display()))?;
        // The truncation-race guard from #168 — same hole `non_empty_path_loader`
        // closed for onrush-view in v0.6.3; see its doc comment in
        // `onrush-view/src/templating.rs` for the mechanism. Duplicated rather than
        // shared because that guard wraps a lazy per-render loader and this module
        // has none: `load_dir` walks `mail/` once, eagerly, at boot. That also makes
        // the healing coarser — not the next render (renders never re-read the
        // filesystem), but a retried `configure_mail_templates`, in production a
        // process restart. A failed configure never populates `MAIL_TEMPLATES`
        // (first-wins set below runs only on success), so retrying is safe.
        if source.is_empty() {
            let escape = if is_mjml {
                "an empty `<mjml><mj-body></mj-body></mjml>`"
            } else {
                "`{# intentionally empty #}`"
            };
            return Err(Error::internal(format!(
                "mail template {name:?}: read as 0 bytes — most likely caught mid-write \
                 by a deploy that rewrites templates in place; retry the boot once the \
                 write finishes (a template meant to render nothing needs a non-empty \
                 body: {escape})"
            )));
        }
        let html = if is_mjml {
            compile_mjml(&name, &source)?
        } else {
            source
        };
        env.add_template_owned(name.clone(), html)
            .with_context(|| format!("mail template {name:?}"))?;
        *count += 1;
    }
    Ok(())
}

/// The logical name for a template file: its path relative to `root`, `/`-separated,
/// without the extension. `<root>/welcome.mjml` -> `welcome`, `<root>/a/b.html` -> `a/b`.
fn template_name(root: &Path, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(root).context("mail template path")?;
    let without_ext = rel.with_extension("");
    let name = without_ext
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Ok(name)
}

/// Compile MJML source to HTML with mrml, mapping either failure to a clear error
/// naming the template.
fn compile_mjml(name: &str, source: &str) -> Result<String> {
    let parsed =
        mrml::parse(source).with_context(|| format!("mail template {name:?}: MJML parse error"))?;
    parsed
        .element
        .render(&mrml::prelude::render::RenderOptions::default())
        .with_context(|| format!("mail template {name:?}: MJML render error"))
}

/// Render a registered mail template `name` with `ctx` to HTML. Used by
/// [`Email::template`](crate::Email::template).
pub(crate) fn render_mail_template<S: Serialize>(name: &str, ctx: S) -> Result<String> {
    let templates = MAIL_TEMPLATES.get().ok_or_else(|| {
        Error::internal("mail templates not configured — call configure_mail_templates() at boot")
    })?;
    onrush_view::templating::render_to_string(&templates.env, name, ctx)
        .with_context(|| format!("mail template {name:?}"))
}

use crate::email::Email;
use crate::html_to_text::html_to_text;

impl Email {
    /// Render mail template `name` (e.g. `"welcome"`, resolved from
    /// `templates/mail/welcome.mjml`) with `ctx` into this email's **HTML body**, and,
    /// unless a text body is already set, derive a `text/plain` alternative from it.
    ///
    /// Context values are HTML-escaped (onrush-view's forced autoescape). For i18n,
    /// put `locale => "<lang-tag>"` in `ctx`; the onrush-i18n `t()` function reads it.
    /// To keep a curated plain-text body, call [`text`](Self::text) — before or after
    /// (after wins) — and this method won't overwrite it.
    ///
    /// # Errors
    /// If templates weren't configured ([`configure_mail_templates`]), the name is
    /// unknown, or rendering fails.
    pub fn template<S: serde::Serialize>(
        mut self,
        name: &str,
        ctx: S,
    ) -> onrush_core::Result<Self> {
        let html = render_mail_template(name, ctx)?;
        if self.text_body.is_none() {
            self.text_body = Some(html_to_text(&html));
        }
        self.html_body = Some(html);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_view::minijinja::context;

    // In-crate so it can call the pub(crate) `render_mail_template`. Exercises the full
    // mrml-compile + minijinja-render path. Runs in the lib unit-test binary, isolated
    // from the integration-test binaries' template globals.
    #[test]
    fn compiles_and_renders_mjml() {
        onrush_view::templating::configure_dir(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/mail_fixtures"
        ));
        configure_mail_templates().expect("load");
        let html = render_mail_template("welcome", context! { name => "Ada" }).expect("render");
        assert!(html.contains("Hello Ada, welcome aboard!"), "html:\n{html}");
        // mrml compiled MJML → real HTML, not raw <mj-*> tags.
        assert!(!html.contains("<mj-text>"), "MJML not compiled:\n{html}");
    }
}
