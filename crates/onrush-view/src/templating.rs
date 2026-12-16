//! The minijinja template [`Environment`] onrush renders HTML files through.
//!
//! This is onrush's one view engine: runtime Jinja2 over hot-reloadable HTML files.
//! The single most important invariant the module enforces is
//! **escape-by-default for every template**, a property of the [`Environment`]
//! itself rather than of any value passed into it — installed once in
//! [`base_environment`] and guarded by tests, because a missed escape in a LiveView
//! render is broadcast to every subscriber (stored-XSS, multiplexed).
//!
//! minijinja's stock behavior only auto-escapes templates whose name ends in
//! `.html`/`.htm`/`.xml`; anything rendered under a bare name or via `render_str`
//! would escape **nothing**, silently. onrush overrides that with a callback that
//! forces [`AutoEscape::Html`] regardless of name, so the safe path is the only
//! path. The visible, greppable opt-out is the `| safe` filter — and [`SafeHtml::from_trusted`](crate::SafeHtml::from_trusted), which
//! marks a value at the Rust end for the framework helpers that build finished,
//! already-escaped HTML.

use std::path::Path;
#[cfg(feature = "hot-reload")]
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, RwLock};

use minijinja::value::Value;
use minijinja::{AutoEscape, Environment, State, UndefinedBehavior, path_loader};
use serde::Serialize;

/// Set once by [`configure_development`]; never cleared.
static CONFIGURED_DEV: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record that the app runs in development, before any template loads.
///
/// `Onrush::startup` calls this with the configured environment. The template
/// engine is process-wide and built once, outside any request. So it cannot read the
/// request-scoped [`dev_mode`](onrush_core::error::dev_mode). This flag decides the
/// hot-reload variant and the undefined-variable strictness. Calling it with `false`
/// changes nothing: once any app in the process runs in development, the engine does.
pub fn configure_development(dev: bool) {
    if dev {
        CONFIGURED_DEV.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Whether the engine builds in development form: configured, or the global dev flag.
fn development() -> bool {
    CONFIGURED_DEV.load(std::sync::atomic::Ordering::Relaxed) || onrush_core::error::dev_mode()
}

/// Build onrush's base minijinja [`Environment`].
///
/// HTML auto-escaping is forced ON for every template, whatever its name — see the
/// module docs for why this is non-negotiable.
///
/// In [`dev_mode`](onrush_core::error::dev_mode), undefined template variables are
/// additionally a **render error** instead of an empty string, so a typo'd context
/// key (`{{ titel }}`) fails loudly rather than shipping a "working" blank page.
pub fn base_environment() -> Environment<'static> {
    let mut env = Environment::new();
    // Force HTML auto-escaping for EVERY template, regardless of name/extension.
    // This replaces minijinja's stock `default_auto_escape_callback` (escape only
    // `.html`/`.htm`/`.xml`), closing the `render_str`/bare-name silent-XSS hole.
    // The only escape opt-out is then the explicit, greppable `| safe` filter.
    env.set_auto_escape_callback(|_name| AutoEscape::Html);
    // In development, printing an undefined variable is a loud render error naming
    // the variable, not a silently empty string. SemiStrict — not Strict — so
    // `{% if maybe_missing %}` chrome checks (csrf, flash) keep working, and
    // `{{ title | default("…") }}` fallbacks still apply. Production keeps
    // minijinja's lenient default: a missing optional must never 500 a live page.
    if development() {
        env.set_undefined_behavior(UndefinedBehavior::SemiStrict);
    }
    // A `none` (a `None` of an `Option` in the context) prints nothing. Stock minijinja prints
    // a word (`none` in minijinja 2.21, `None` in 2.24), so `{{ maybe_html }}` would put it on
    // the page.
    env.set_formatter(|out, state, value| {
        if value.is_none() {
            Ok(())
        } else {
            minijinja::escape_formatter(out, state, value)
        }
    });
    register_stdlib(&mut env);
    apply_env_hooks(&mut env);
    env
}

/// The functions every onrush template can call — the template stdlib. Installed by
/// [`base_environment`], so they exist in the app engine, the hot-reload engine, and
/// the framework-layout engine alike. All output is returned as **safe** values:
/// `{{ csrf_field() }}` needs no `| safe`.
fn register_stdlib(env: &mut Environment<'static>) {
    // `csrf_field()` — the hidden input a hand-authored form needs to pass the
    // browser pipeline's CSRF check. Reads the `csrf` value `page_template`
    // injects, so templates never learn the magic field name.
    env.add_function(
        "csrf_field",
        |state: &State| -> Result<Value, minijinja::Error> {
            Ok(Value::from_safe_string(format!(
                r#"<input type="hidden" name="{}" value="{}">"#,
                crate::form::CSRF_FIELD,
                crate::escape_html(&csrf_from_state(state, "csrf_field()")?),
            )))
        },
    );

    // `form_open(action, method?)` / `form_close()` — author a whole form in the
    // template. Mirrors `Form::new(action).method(m).csrf(token)`: non-GET forms
    // get the CSRF field automatically, and PUT/PATCH/DELETE ride a POST with the
    // `_method` override the router dispatches on.
    env.add_function(
        "form_open",
        |state: &State, action: &str, method: Option<&str>| -> Result<Value, minijinja::Error> {
            let method = method.unwrap_or("post").to_ascii_lowercase();
            let (form_method, override_value) = match method.as_str() {
                "get" => ("get", None),
                "post" => ("post", None),
                "put" | "patch" | "delete" => ("post", Some(method.to_ascii_uppercase())),
                other => {
                    return Err(minijinja::Error::new(
                        minijinja::ErrorKind::InvalidOperation,
                        format!(
                            "form_open(): unsupported method {other:?} — use get, post, put, \
                             patch, or delete"
                        ),
                    ));
                }
            };
            let mut html = format!(
                r#"<form action="{}" method="{form_method}">"#,
                crate::escape_html(&crate::url::sanitize_url(action)),
            );
            if let Some(value) = override_value {
                html.push_str(&format!(
                    r#"<input type="hidden" name="{}" value="{value}">"#,
                    crate::form::METHOD_FIELD,
                ));
            }
            // As `Form::finish`: never put the token in a form that submits cross-origin.
            // An absolute action on the app's own origin (`rush_origin`, which the web
            // layer's `page_template` injects from `RUSH_HOST`) keeps it.
            let own_origin = state
                .lookup("rush_origin")
                .and_then(|v| v.as_str().map(str::to_string));
            if form_method == "post"
                && crate::url::submits_to_own_origin(
                    &crate::url::sanitize_url(action),
                    own_origin.as_deref(),
                )
            {
                html.push_str(&format!(
                    r#"<input type="hidden" name="{}" value="{}">"#,
                    crate::form::CSRF_FIELD,
                    crate::escape_html(&csrf_from_state(state, "form_open()")?),
                ));
            }
            Ok(Value::from_safe_string(html))
        },
    );
    env.add_function("form_close", || {
        Value::from_safe_string("</form>".to_string())
    });

    // `{{ url | sanitize_url }}` — the scheme filter, for a hand-written `href`/`src`/`action`
    // or an `hx-get`/`hx-post`/`hx-action`/`hx-confirm` value built from data. Returns a plain
    // `String`, not a safe value: autoescape still runs on the result, so entities stay
    // escaped; this filter changes the *scheme*, never the escaping.
    env.add_filter("sanitize_url", |url: String| -> String {
        crate::url::sanitize_url(&url).into_owned()
    });

    // `{{ price | decimal(2) }}` and `{{ price | money("EUR ") }}` — an exact decimal with a
    // fixed number of places, and as an amount (two places, a thousands separator, an
    // optional symbol). They read a `Decimal` as it serializes (a string) or a whole number,
    // and print nothing for `none`. See `crate::money`.
    env.add_filter("decimal", crate::money::decimal_filter);
    env.add_filter("money", crate::money::money_filter);

    // `{{ ts | local_time }}` and `{{ ts | local_date }}` — an epoch-second column in the
    // zone of the app (`RUSH_TIME_ZONE`), or in the zone named by the argument. See
    // `crate::local_time`.
    env.add_filter("local_time", crate::local_time::local_time_filter);
    env.add_filter("local_date", crate::local_time::local_date_filter);

    // `asset(path)` — the content-hashed URL for a self-hosted static file (an
    // `<img src>`, a `<script src>`), or `path` unchanged when nothing fingerprinted
    // it. Pairs with `RouterExt::fingerprinted_static`, which serves the hashed URL
    // `immutable`. Returned `safe` via `escape_attr_keep_slashes` — see that
    // function's doc — so a literal `/` in the URL survives instead of coming out
    // `&#x2f;`, with the same escaping (everything minijinja's auto-escaper would
    // do, minus `/`) applied whether or not the manifest actually recognized `path`.
    env.add_function("asset", |path: &str| {
        Value::from_safe_string(escape_attr_keep_slashes(&crate::assets::asset(path)))
    });

    // `path(pattern, ...)` — the template-side half of "verified paths"
    // (`onrush_macros::routes!`/`path!` is the Rust-code half): `{{ path("/posts/{}",
    // p.id) }}` renders `/posts/42` through the exact same `crate::path::build`
    // `path!` expands into — one implementation, not a second hand-rolled one that
    // could drift. Positional arguments after the pattern fill its `{}`/`{*}`
    // placeholders in order; keyword arguments become query parameters (`{{
    // path("/posts", page=2) }}` → `/posts?page=2`), skipped entirely when the
    // value is `none` (`{{ path("/posts", q=maybe_q) }}` with `maybe_q` undefined
    // or `none` omits `q`, not `q=none`). See [`template_path`]'s doc for the
    // unknown-pattern behavior (dev-mode error vs. production warn-once).
    env.add_function(
        "path",
        |pattern: &str, args: minijinja::value::Rest<Value>| -> Result<Value, minijinja::Error> {
            template_path(pattern, &args)
        },
    );

    // `class_merge(...)` — join any number of Tailwind class fragments into one
    // space-separated string, dropping falsy ones (`false`, `none`, an empty/
    // undefined value). The template-side analogue of a `clsx`/`cn` helper: a
    // component with several conditional class fragments (a variant, a size, a
    // disabled state, a forwarded `class` override) reads as one flat expression
    // instead of nested `{% if %}` blocks, and never emits doubled or leading/
    // trailing whitespace from an empty fragment:
    //
    // ```jinja
    // {{ class_merge(
    //     "inline-flex items-center rounded-md",
    //     variant == "destructive" and "bg-destructive text-destructive-foreground",
    //     disabled and "opacity-50 pointer-events-none",
    //     class,
    // ) }}
    // ```
    //
    // This does not deduplicate or resolve conflicting utilities (e.g. two
    // different `bg-*` classes both surviving) — it is a whitespace-safe join,
    // not a `tailwind-merge` port. It is useful in any Tailwind-styled template,
    // so it is a plain template global rather than something a component ships with.
    env.add_function(
        "class_merge",
        |parts: minijinja::value::Rest<Value>| -> String {
            let mut words: Vec<String> = Vec::new();
            for part in parts.iter().filter(|part| part.is_true()) {
                let text = part
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| part.to_string());
                words.extend(text.split_whitespace().map(str::to_string));
            }
            words.join(" ")
        },
    );
}

// --- the `path()` template global -------------------------------------------------

/// The `path(pattern, ...)` template global's implementation — split out of the
/// closure registered in [`register_stdlib`] so it's directly unit-testable.
///
/// `pattern` is split into literal fragments and placeholder kinds via
/// [`crate::path::split_pattern`] (accepting either the normalized `{}`/`{*}`
/// spelling `path!` uses, or a named `{id}`/`{*key}` spelling — either way only the
/// position and wildcard-ness of each placeholder matter, and a written name must be the declared one, since values are
/// supplied positionally). `args` supplies those positional values first, then
/// any trailing keyword arguments become query parameters — a `none` or
/// undefined `Value` is skipped (`{{ path("/posts", q=maybe_q) }}` renders
/// `q`'s param only when `maybe_q` is set to something other than `none`),
/// matching [`crate::path::build`]'s `None` skip for a query pair.
///
/// The pattern is resolved against [`crate::path::table`] the same way `path!`'s
/// generated arms are resolved at compile time, but here it's a runtime lookup
/// — a template isn't compiled Rust, so there's no way to make an unknown
/// pattern a *compile* error. Two outcomes:
///
/// - An **empty** table (no `routes!` invocation anywhere in the app —
///   `routes!` is what populates it, via `path::set_table`) is treated as
///   "unknown, don't verify", not "everything is unknown": an app that hasn't
///   adopted `routes!` yet must still be able to use `path()` for its query-
///   param-building convenience without every single call becoming an error.
/// - Otherwise, a pattern absent from a **non-empty** table is genuinely
///   unknown. In [`dev_mode`](onrush_core::error::dev_mode) **or**
///   [`test_mode`](onrush_core::error::test_mode) this is a render error
///   (matching the `SemiStrict` undefined-variable posture
///   [`base_environment`] already takes — a typo should fail loudly in
///   development, and — this is the one place this check reads `test_mode`
///   instead of just `dev_mode` — under `cargo test` too: templates render
///   automatically and constantly there, so a check that only ever logs a
///   warning nobody's watching is no check at all). In production it's a
///   `tracing::warn!`, logged once per pattern (not once per render — a hot
///   page would otherwise flood the log), naming both the pattern and the
///   path it rendered to, and the call still returns that rendered path
///   rather than failing the request over a linting concern.
///
/// A pattern written with placeholder **names** must use the declared names
/// exactly (`path("/posts/{post}")` against a declared `{id}` is the runtime
/// twin of `path!`'s compile error): a render error in dev/test, a one-time
/// `tracing::warn!` in production. The normalized `{}` spelling is always
/// accepted.
///
/// A malformed pattern (unmatched `{`/`}`) and a positional-argument count that
/// doesn't match the pattern's placeholder count are always render errors,
/// regardless of `dev_mode`/`test_mode` — these are template bugs with no
/// sensible "render anyway" fallback (unlike an *unknown* pattern, there's no
/// path to build), the runtime analogue of `path!`'s own arity-mismatch compile
/// error.
///
/// Reads [`onrush_core::error::dev_mode`] and [`onrush_core::error::test_mode`]
/// itself (via [`template_path_with_dev_mode`], whose `dev_mode` parameter is
/// really "be strict", `dev_mode() || test_mode()`) — tests exercise that
/// inner function directly with an explicit bool argument instead of flipping
/// either process-wide flag, which would race every other test in this binary
/// that reads them concurrently.
///
/// The rendered path is run through [`escape_attr_keep_slashes`] and returned
/// `safe` — see that function's doc for why this is exactly as safe as leaving
/// it to minijinja's own auto-escaping, just without the `&#x2f;` noise.
fn template_path(pattern: &str, args: &[Value]) -> Result<Value, minijinja::Error> {
    let strict = onrush_core::error::dev_mode() || onrush_core::error::test_mode();
    let rendered = template_path_with_dev_mode(pattern, args, strict)?;
    Ok(Value::from_safe_string(escape_attr_keep_slashes(&rendered)))
}

/// Escape a string exactly the way minijinja's HTML auto-escaper does — `<`,
/// `>`, `&`, `"`, and `'` become their entity forms — **except** `/`, which is
/// left literal instead of becoming `&#x2f;`.
///
/// This exists for the two template globals that build URLs, `asset()` and
/// `path()`: minijinja's escaper (`utils.rs`'s `HtmlEscape`, matching the
/// askama-escape table it's taken from) escapes six characters for
/// `AutoEscape::Html`, not the three HTML strictly requires — `/` is in that
/// list purely as defense-in-depth against a `</script>`-style tag breakout,
/// and it makes every URL these globals produce come out entity-mangled
/// (`href="&#x2f;features"`). Browsers decode it fine, but it's ugly, and it
/// ships in every rendered page.
///
/// Both globals mark their result `safe` so it can carry a literal `/` through
/// minijinja's own auto-escape pass unmolested — which means *this* function is
/// now the only thing standing between a template and injection, for both of
/// them, on every call, not just the trusted-looking ones. That is deliberate:
/// `asset(path)` returns `path` completely unchanged when the manifest has no
/// entry for it ([`crate::assets::asset`]), and `path()` in production returns
/// the plain interpolated path for a pattern `routes!` never declared — in
/// both cases the "rendered" string can be exactly the caller's input, and
/// that input can be a template variable, so either return value can carry
/// attacker-controlled text with no upstream trust check to rely on. Escaping
/// every character minijinja would have escaped — other than `/` — keeps the
/// XSS posture of both globals **exactly** as strong as it was before this
/// function existed; the only change to what a template *renders* is that `/`
/// survives. That equivalence is why neither caller's inputs need (or get) any
/// trust analysis: this function is the same safety net minijinja's escaper
/// already was, just missing one character.
///
/// Two non-rendering contexts do see a difference, and both see *more*
/// escaping, never less: a `{% autoescape false %}` block now emits the
/// entity text rather than the raw string, and a filter chained onto the
/// result (`{{ path("/a") | length }}`) measures the escaped form. Nothing
/// in this workspace does either, and neither can weaken output — the value
/// is escaped on the way in rather than on the way out.
fn escape_attr_keep_slashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

/// [`template_path`]'s actual logic, taking `dev_mode` as a plain argument
/// instead of reading the process-wide flag — see that function's doc for why.
fn template_path_with_dev_mode(
    pattern: &str,
    args: &[Value],
    dev_mode: bool,
) -> Result<String, minijinja::Error> {
    let (positional, kwargs) =
        minijinja::value::from_args::<(&[Value], minijinja::value::Kwargs)>(args)?;

    let Some((literals, kinds)) = crate::path::split_pattern(pattern) else {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!("path(): malformed pattern {pattern:?} — unmatched `{{`/`}}`"),
        ));
    };
    // A placeholder takes its value by position, or by keyword with its own name
    // (`path("/a/{a_id}/b/{id}", a_id=a.id, id=b.id)`). A keyword that names no placeholder is
    // a query parameter, as before.
    let names = crate::path::placeholder_names(pattern).unwrap_or_default();
    let mut slots: Vec<Option<Value>> = vec![None; kinds.len()];
    if positional.len() > kinds.len() {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "path(): pattern {pattern:?} takes {} path argument(s), got {}",
                kinds.len(),
                positional.len(),
            ),
        ));
    }
    for (slot, value) in slots.iter_mut().zip(positional) {
        *slot = Some(value.clone());
    }
    let mut query_keys: Vec<&str> = Vec::new();
    for key in kwargs.args() {
        match names.iter().position(|n| !n.is_empty() && n == key) {
            Some(i) if slots[i].is_some() => {
                return Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    format!(
                        "path(): placeholder `{key}` of {pattern:?} has two values (by position \
                         and by name)"
                    ),
                ));
            }
            Some(i) => slots[i] = Some(kwargs.get(key)?),
            None => query_keys.push(key),
        }
    }
    if slots.iter().any(Option::is_none) {
        let missing: Vec<String> = slots
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_none())
            .map(|(i, _)| match names.get(i) {
                Some(n) if !n.is_empty() => format!("`{n}`"),
                _ => format!("#{}", i + 1),
            })
            .collect();
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "path(): pattern {pattern:?} takes {} path argument(s), got {} (missing {}; a \
                 keyword argument that is not a placeholder name is a query parameter)",
                kinds.len(),
                slots.iter().flatten().count(),
                missing.join(", "),
            ),
        ));
    }
    let positional: Vec<Value> = slots.into_iter().flatten().collect();

    let normalized = crate::path::normalize_pattern(pattern);
    let table = crate::path::table();
    let unknown = !table.is_empty() && !crate::path::matches(&normalized);
    if unknown && dev_mode {
        return Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "path(): no route matches {pattern:?} (normalized {normalized:?}) — declare \
                 it via `routes!`, or fix the template. This error only happens in \
                 development and under `cargo test`; in production it becomes a one-time \
                 `tracing::warn!` and the path still renders."
            ),
        ));
    }

    // The pattern resolves by shape, but its placeholder names differ from the
    // declaration (`/posts/{post}` against a declared `/posts/{id}`): the same
    // mistake `path!` makes a compile error. Names are not matched to values
    // here, so a wrong one is harmless to the output but misleads the reader.
    let misnamed = if unknown {
        None
    } else {
        crate::path::name_mismatch(pattern)
    };
    if let Some(declared) = &misnamed {
        let list = declared
            .iter()
            .map(|d| format!("{d:?}"))
            .collect::<Vec<_>>()
            .join(" or ");
        if dev_mode {
            return Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                format!(
                    "path(): placeholder names in {pattern:?} must match the declaration \
                     exactly; did you mean {list}? (the normalized spelling {normalized:?} is \
                     also accepted). This error only happens in development and under \
                     `cargo test`; in production it becomes a one-time `tracing::warn!` and \
                     the path still renders."
                ),
            ));
        }
    }

    // Each positional value renders through `PathSegment` — `Value` itself
    // qualifies via the blanket `impl<T: Display> PathSegment for T` (minijinja's
    // `Value` implements `Display`); a wildcard slot wraps it in `path::Wildcard`
    // so its `/`s survive encoding, exactly like `path!`'s generated arms do.
    let owned: Vec<Box<dyn crate::path::PathSegment>> = kinds
        .iter()
        .zip(&positional)
        .map(|(kind, value)| -> Box<dyn crate::path::PathSegment> {
            match kind {
                crate::path::PlaceholderKind::Wildcard => {
                    Box::new(crate::path::Wildcard(value.clone()))
                }
                crate::path::PlaceholderKind::Named => Box::new(value.clone()),
            }
        })
        .collect();
    let refs: Vec<&dyn crate::path::PathSegment> = owned.iter().map(AsRef::as_ref).collect();
    let literal_strs: Vec<&str> = literals.iter().map(String::as_str).collect();

    // Keyword arguments become query params, in key order (minijinja's `Kwargs`
    // is backed by a sorted map without the `preserve_order` feature, which this
    // workspace doesn't enable — see `Cargo.toml`'s `minijinja` entry — so this
    // is alphabetical by key, not call-site order, but always deterministic).
    let mut query: Vec<(String, Option<String>)> = Vec::new();
    for key in query_keys {
        let value: Value = kwargs.get(key)?;
        // `none` and undefined are both "no value" from a caller's point of
        // view (`{{ path("/posts", q=maybe_q) }}` with `maybe_q` unset in the
        // context is exactly as absent as `maybe_q = none`) — treat them the
        // same so an undefined kwarg omits its param entirely instead of
        // rendering an empty `q=`.
        let rendered = if value.is_none() || value.is_undefined() {
            None
        } else {
            Some(value.to_string())
        };
        query.push((key.to_string(), rendered));
    }
    let query_refs: Vec<(&str, Option<String>)> =
        query.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();

    let built = crate::path::build(&literal_strs, &refs, &query_refs);
    let rendered = built.as_str().to_string();

    if unknown {
        warn_unknown_pattern_once(pattern, &rendered);
    }
    if let Some(declared) = &misnamed {
        warn_pattern_once(
            pattern,
            &rendered,
            "path(): placeholder names differ from the declared route — rendered anyway. \
             Warned once per pattern per process; use the declared spelling or the \
             normalized `{}` form.",
            declared,
        );
    }

    Ok(rendered)
}

/// Log `path()`'s production-mode "no declared route matches this pattern"
/// warning — once per distinct `pattern` string per process, not once per
/// render, so a hot page with an undeclared `path()` call doesn't flood the log
/// on every request. Uses the raw call-site `pattern`, not its normalized form,
/// as the dedup key: two different call-site spellings of what normalizes to
/// the same unknown route are two separate template mistakes worth flagging
/// independently.
fn warn_unknown_pattern_once(pattern: &str, rendered: &str) {
    static WARNED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let mut warned = WARNED
        .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if warned.insert(pattern.to_string()) {
        tracing::warn!(
            pattern,
            rendered,
            "path(): no declared route matches this pattern — rendered anyway. Warned once \
             per pattern per process; declare it via `routes!` or fix the template."
        );
    }
}

/// [`warn_unknown_pattern_once`]'s sibling for a placeholder-name mismatch,
/// deduplicated separately (a pattern can be both fine-shaped and misnamed, never
/// both unknown and misnamed).
fn warn_pattern_once(pattern: &str, rendered: &str, message: &str, declared: &[String]) {
    static WARNED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let mut warned = WARNED
        .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if warned.insert(pattern.to_string()) {
        tracing::warn!(pattern, rendered, declared = ?declared, "{message}");
    }
}

/// The `csrf` context value as a string, or an actionable error naming the helper
/// that needed it — the failure mode is "rendered outside `page_template`", and the
/// fix belongs in the error message.
fn csrf_from_state(state: &State, helper: &str) -> Result<String, minijinja::Error> {
    match state.lookup("csrf") {
        Some(v) if !v.is_undefined() && !v.is_none() => Ok(v
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| v.to_string())),
        _ => Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "{helper} needs the `csrf` context value, which `page_template(&session, …)` \
                 injects — this template was rendered without it (render_template/\
                 layout_template have no session, so no CSRF token)"
            ),
        )),
    }
}

/// App hooks that extend every template environment (custom filters, functions,
/// globals), registered via [`configure_env`] and re-applied whenever an engine is
/// (re)built — including each hot-reload rebuild.
type EnvHook = Box<dyn Fn(&mut Environment<'static>) + Send + Sync + 'static>;

static ENV_HOOKS: RwLock<Vec<EnvHook>> = RwLock::new(Vec::new());

/// Lock the hooks for writing, **recovering** from a poisoned lock rather than
/// panicking — matching the idiom used for every other poisonable lock in the
/// codebase (see `Session::lock` in `onrush-web`). `RwLock` only poisons from a
/// panic while a *write* guard is held (a panicking reader doesn't poison it,
/// since other concurrent readers are unaffected), so `env_hooks_read` below
/// doesn't strictly need this to avoid a poisoned-lock panic — but both are
/// covered for consistency and because a future change to `configure_env`'s
/// write-guarded body (currently just `Vec::push`) could introduce one.
fn env_hooks_write() -> std::sync::RwLockWriteGuard<'static, Vec<EnvHook>> {
    ENV_HOOKS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn env_hooks_read() -> std::sync::RwLockReadGuard<'static, Vec<EnvHook>> {
    ENV_HOOKS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Register a hook that customizes every template [`Environment`] onrush builds —
/// the way an app adds its own filters, functions, or globals (including an i18n
/// `t()`, see `onrush-i18n`):
///
/// ```ignore
/// templating::configure_env(|env| {
///     env.add_filter("shout", |s: String| s.to_uppercase());
/// });
/// ```
///
/// Call at boot, **before the first render** (alongside `configure_dir`): engines
/// are built lazily on first use and hooks registered after that are ignored (a
/// warning is logged). The one exception is an app with no templates dir: its framework-only
/// environment (for `onrush:` templates) is rebuilt when a hook is added, so a late hook
/// applies there. With dev hot-reload, hooks re-run on every rebuild, so
/// custom filters survive template edits.
pub fn configure_env(hook: impl Fn(&mut Environment<'static>) + Send + Sync + 'static) {
    if ENGINE.get().is_some() {
        // Once per process: the condition is a property of the process (the one
        // engine is already built), and the situation that repeats it is a *test*
        // binary booting many apps — where one warning informs and fifty are noise
        // the reader learns to skip past.
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "templating::configure_env called after the template engine was already built — \
                 the hook will not apply (register hooks at boot, before the first render). \
                 Warned once per process."
            );
        });
    }
    env_hooks_write().push(Box::new(hook));
}

fn apply_env_hooks(env: &mut Environment<'static>) {
    for hook in env_hooks_read().iter() {
        hook(env);
    }
}

/// Render the registered template `name` with `ctx` to an HTML `String`.
///
/// This is the single rendering boundary the web and live layers funnel through, so
/// it is also the one place the escaping rule has to hold. Values are HTML-escaped
/// by default (see [`base_environment`]); the only raw-HTML opt-out is the explicit
/// `| safe` filter inside the template.
pub fn render_to_string<S: Serialize>(
    env: &Environment,
    name: &str,
    ctx: S,
) -> Result<String, minijinja::Error> {
    env.get_template(name)?.render(ctx)
}

/// Build an [`Environment`] that loads app templates from `dir` (via minijinja's
/// `path_loader`), with onrush's forced escape-by-default installed. Template names
/// are paths relative to `dir` (e.g. `pages/home.html`).
///
/// This is the parsed-once engine. True dev hot-reload (re-reading on edit) is a
/// separate, feature-gated layer added on top.
pub fn build_static_env(dir: &Path) -> Environment<'static> {
    let mut env = base_environment();
    // The owned `PathBuf` is required, not redundant: `set_loader` stores a `'static`
    // closure, so the loader can't borrow `dir` (clippy's lint misses the lifetime bound).
    #[allow(clippy::unnecessary_to_owned)]
    env.set_loader(non_empty_path_loader(dir.to_path_buf()));
    register_framework_templates(&mut env);
    env
}

/// Wrap [`path_loader`] so a template file that reads as an **empty string** is a
/// load error, not a valid empty template.
///
/// minijinja's `path_loader` is a plain `fs::read_to_string`: a 0-byte file reads as
/// `Ok("")`, which compiles into a template with no tags. minijinja then memoizes
/// that parse in an append-only map — onrush never calls `remove`/`clear` on the
/// static engine — so the empty render sticks for the life of the process. A
/// deployment that rewrites `templates/` in place under a running process (`cp`,
/// `rsync` without `--delay-updates`, a ConfigMap remount) can land a page's first
/// read inside the writer's truncate window (`File::create` truncates to 0 bytes,
/// then `write_all` fills it), and that page then serves blank forever with no
/// error, no log, no failed health check.
///
/// Turning the empty read into an error closes the hole because minijinja does
/// **not** memoize errors — a template missing on one request and present on the
/// next already just works (`TemplateNotFound` retries). So does this: the next
/// render after the writer finishes re-reads the file and heals.
///
/// A literal 0-byte template file is treated as always invalid — there's no
/// legitimate reason to author one. A page that is meant to render nothing can say
/// so with `{# intentionally empty #}`, which is not 0 bytes and sails through this
/// guard untouched. That one-line workaround is what makes the guard safe: without
/// it, "empty on purpose" and "truncated mid-write" would be indistinguishable from
/// file contents alone, and this fix would have to choose between closing the hole
/// and breaking a legitimate empty template.
fn non_empty_path_loader<P: AsRef<Path>>(
    dir: P,
) -> impl for<'a> Fn(&'a str) -> Result<Option<String>, minijinja::Error> + Send + Sync + 'static {
    let inner = path_loader(dir);
    move |name| match inner(name)? {
        Some(source) if source.is_empty() => Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            format!(
                "template {name:?} read as 0 bytes — most likely caught mid-write by a \
                 deploy that rewrites templates in place; retrying should heal it (a \
                 template meant to render nothing needs a non-empty body, e.g. \
                 `{{# intentionally empty #}}`)"
            ),
        )),
        other => Ok(other),
    }
}

/// The built-in derived-HTML page templates as `(name, source)`: `onrush:resource/index.html`,
/// `show.html` and `form.html`. `rush gen resource --eject` and `rush eject` copy these as an
/// app's own `{table}_index.html` etc., so the one source feeds both.
pub const RESOURCE_TEMPLATES: [(&str, &str); 3] = [
    (
        "onrush:resource/index.html",
        include_str!("../assets/resource/index.html"),
    ),
    (
        "onrush:resource/show.html",
        include_str!("../assets/resource/show.html"),
    ),
    (
        "onrush:resource/form.html",
        include_str!("../assets/resource/form.html"),
    ),
];

/// The built-in page templates of the auth router (`onrush::auth::routes` and, for the two-factor
/// pages, `onrush::auth::mfa_routes`) as `(name, source)`: `onrush:auth/register.html`,
/// `login.html`, `forgot.html`, `reset.html`, `confirm.html`, `change_password.html`, the
/// two-factor pages `mfa_enroll.html`, `mfa_enroll_confirm.html`, `mfa_confirm.html`,
/// `mfa_recovery_codes.html`, `mfa_challenge.html` and `mfa_disable.html`, and the passkey pages `passkeys.html` and
/// `passkey_register.html`, and the invitation pages `invite.html` (the page of the link and its
/// error pages) and `invite_send.html` (the form of the sender), and the text of the invitation
/// mail `invite_email.html`. An app's own `auth/{name}.html` wins over the built-in page of the
/// same name. Every page gets `title`. Most also get `form` (the finished form, as safe HTML).
/// The pages that carry more list their values in the "Page templates" section of the
/// authentication chapter.
pub const AUTH_TEMPLATES: [(&str, &str); 17] = [
    (
        "onrush:auth/register.html",
        include_str!("../assets/auth/register.html"),
    ),
    (
        "onrush:auth/login.html",
        include_str!("../assets/auth/login.html"),
    ),
    (
        "onrush:auth/forgot.html",
        include_str!("../assets/auth/forgot.html"),
    ),
    (
        "onrush:auth/reset.html",
        include_str!("../assets/auth/reset.html"),
    ),
    (
        "onrush:auth/confirm.html",
        include_str!("../assets/auth/confirm.html"),
    ),
    (
        "onrush:auth/change_password.html",
        include_str!("../assets/auth/change_password.html"),
    ),
    (
        "onrush:auth/mfa_enroll.html",
        include_str!("../assets/auth/mfa_enroll.html"),
    ),
    (
        "onrush:auth/mfa_enroll_confirm.html",
        include_str!("../assets/auth/mfa_enroll_confirm.html"),
    ),
    (
        "onrush:auth/mfa_confirm.html",
        include_str!("../assets/auth/mfa_confirm.html"),
    ),
    (
        "onrush:auth/mfa_recovery_codes.html",
        include_str!("../assets/auth/mfa_recovery_codes.html"),
    ),
    (
        "onrush:auth/mfa_challenge.html",
        include_str!("../assets/auth/mfa_challenge.html"),
    ),
    (
        "onrush:auth/mfa_disable.html",
        include_str!("../assets/auth/mfa_disable.html"),
    ),
    (
        "onrush:auth/passkeys.html",
        include_str!("../assets/auth/passkeys.html"),
    ),
    (
        "onrush:auth/passkey_register.html",
        include_str!("../assets/auth/passkey_register.html"),
    ),
    (
        "onrush:auth/invite.html",
        include_str!("../assets/auth/invite.html"),
    ),
    (
        "onrush:auth/invite_send.html",
        include_str!("../assets/auth/invite_send.html"),
    ),
    (
        "onrush:auth/invite_email.html",
        include_str!("../assets/auth/invite_email.html"),
    ),
];

/// The admin page templates (`onrush-admin`) as `(name, source)`. Each page extends the matching
/// built-in resource page (or the layout, for an error) and swaps the header for the admin chrome (the acting-actor banner
/// and picker). An app's own `{table}_*.html` never replaces them.
pub const ADMIN_TEMPLATES: [(&str, &str); 6] = [
    (
        "onrush:admin/chrome.html",
        include_str!("../assets/admin/chrome.html"),
    ),
    (
        "onrush:admin/style.html",
        include_str!("../assets/admin/style.html"),
    ),
    (
        "onrush:admin/error.html",
        include_str!("../assets/admin/error.html"),
    ),
    (
        "onrush:admin/index.html",
        include_str!("../assets/admin/index.html"),
    ),
    (
        "onrush:admin/show.html",
        include_str!("../assets/admin/show.html"),
    ),
    (
        "onrush:admin/form.html",
        include_str!("../assets/admin/form.html"),
    ),
];

/// Register the framework-provided templates an app can build on — currently the
/// default page shell, so an app page can `{% extends "onrush:layout" %}` and get the
/// onrush header/footer/CSRF/flash/assets. Added to every app engine (static and
/// reloading) alongside its own `path_loader` templates.
fn register_framework_templates(env: &mut Environment<'static>) {
    env.add_template(
        crate::layout::LAYOUT_TEMPLATE_NAME,
        crate::layout::LAYOUT_TEMPLATE,
    )
    .expect("onrush layout template compiles");
    // The derived-HTML pages (`onrush_web::crud`): an app's own `{table}_index.html` etc. win
    // over these, by name, in the engine that renders them.
    env.add_template("onrush:report.html", include_str!("../assets/report.html"))
        .expect("onrush report template compiles");
    env.add_template(
        "onrush:operations.html",
        include_str!("../assets/operations.html"),
    )
    .expect("onrush operations template compiles");
    for (name, source) in RESOURCE_TEMPLATES {
        env.add_template(name, source)
            .expect("onrush resource template compiles");
    }
    for (name, source) in AUTH_TEMPLATES {
        env.add_template(name, source)
            .expect("onrush auth template compiles");
    }
    for (name, source) in ADMIN_TEMPLATES {
        env.add_template(name, source)
            .expect("onrush admin template compiles");
    }
}

/// The file extensions onrush treats as templates when walking a templates dir.
fn is_template_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("html" | "htm" | "xml" | "txt" | "j2" | "jinja")
    )
}

/// Every template file under `dir`, as the engine names them: paths relative to
/// `dir`, `/`-separated (e.g. `pages/home.html`). Sorted for stable output. Used by
/// the boot check and by the enriched template-not-found error (the did-you-mean).
fn template_names(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if is_template_file(&path) {
                names.push(
                    path.strip_prefix(dir)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    names.sort();
    names
}

/// Parse every template file under `dir` through `env`, returning the count parsed or
/// the first error. Call at boot so a broken template fails fast (a loud startup
/// error) instead of surfacing as a runtime 500 on the first request that hits it —
/// templates are parsed at runtime, so this boot-time pass is what stands in for a
/// compiler catching a syntax error.
pub fn check_dir(env: &Environment, dir: &Path) -> Result<usize, minijinja::Error> {
    let names = template_names(dir);
    for name in &names {
        env.get_template(name)?; // forces a parse of the file
    }
    Ok(names.len())
}

/// The process-wide app template engine. Either parses templates once
/// ([`Static`](Engine::Static)) or, in dev with the `hot-reload` feature, re-reads
/// them from disk on edit ([`Reloading`](Engine::Reloading)).
enum Engine {
    Static(Environment<'static>),
    #[cfg(feature = "hot-reload")]
    Reloading(ReloadSlot),
}

/// The development engine: an [`AutoReloader`](minijinja_autoreload::AutoReloader) that
/// is replaced after a panic.
///
/// `AutoReloader` holds its environment behind a `Mutex` for the whole render and
/// unwraps that lock. A panic during a render (a template function from a
/// [`configure_env`] hook, a `Serialize` impl) poisons the lock, and every later
/// render then panics too, until a restart. A template edit does not help. So a
/// render runs under `catch_unwind`. After a panic, the slot builds a fresh reloader
/// and the panic continues to unwind to the caller.
#[cfg(feature = "hot-reload")]
struct ReloadSlot {
    dir: PathBuf,
    current: std::sync::RwLock<std::sync::Arc<minijinja_autoreload::AutoReloader>>,
}

#[cfg(feature = "hot-reload")]
impl ReloadSlot {
    fn new(dir: PathBuf) -> Self {
        let reloader = std::sync::Arc::new(build_reloading(dir.clone()));
        Self {
            dir,
            current: std::sync::RwLock::new(reloader),
        }
    }

    /// Run `f` on the current environment. A panic replaces the reloader, then unwinds.
    fn with_env<T>(
        &self,
        f: impl FnOnce(&Environment<'static>) -> T,
    ) -> Result<T, minijinja::Error> {
        let reloader = self
            .current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let run = std::panic::AssertUnwindSafe(|| reloader.acquire_env().map(|env| f(&env)));
        match std::panic::catch_unwind(run) {
            Ok(result) => result,
            Err(panic) => {
                let mut slot = self
                    .current
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Another render may have replaced it already.
                if std::sync::Arc::ptr_eq(&slot, &reloader) {
                    *slot = std::sync::Arc::new(build_reloading(self.dir.clone()));
                }
                drop(slot);
                std::panic::resume_unwind(panic)
            }
        }
    }
}

/// Configured once at boot by [`configure_dir`]. Kept global (like
/// [`assets`](crate::assets)) because the render boundary is reached from places that
/// can't see app state.
static ENGINE: OnceLock<Engine> = OnceLock::new();

/// The templates dir [`configure_dir`] was pointed at, remembered so [`check`] can
/// walk it independently of which engine variant is live.
static TEMPLATES_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Build the dev hot-reload engine: an [`AutoReloader`](minijinja_autoreload::AutoReloader)
/// that watches `dir` and rebuilds the [`Environment`] (with forced escape-by-default)
/// whenever a template changes.
///
/// Uses [`non_empty_path_loader`] too, not just `build_static_env`. The truncation
/// hole is much narrower here, because the write that completes the file is itself
/// a watched event: once the watcher delivers it, `AutoReloader` rebuilds the
/// `Environment` (a fresh, empty memo map) and the page heals on its own. What
/// remains is the window between that write finishing and the event arriving — a
/// render inside the truncate window memoizes an empty parse, and renders in the
/// delivery window keep serving it. The guard turns those into errors that heal on
/// the next request, same as the static engine.
#[cfg(feature = "hot-reload")]
fn build_reloading(dir: PathBuf) -> minijinja_autoreload::AutoReloader {
    minijinja_autoreload::AutoReloader::new(move |notifier| {
        let mut env = base_environment();
        notifier.watch_path(&dir, true);
        env.set_loader(non_empty_path_loader(dir.clone()));
        register_framework_templates(&mut env);
        Ok(env)
    })
}

/// Point the process-wide template engine at `dir`. Call once at startup (the app
/// scaffold / `build_router` does this); the first call wins.
///
/// The path is resolved to an absolute one against the boot working directory, so
/// renders (and the error messages that name the dir) don't shift if the process
/// changes directory later. Whether it actually exists is verified by [`check`] —
/// which onrush-web's `Onrush::serve` runs at boot.
///
/// # A relative `dir` follows the working directory, not the crate
///
/// This is the usual source of a "templates dir … does not exist" boot failure. A
/// relative path is resolved against **the directory the process was started in**,
/// which for `cargo run` is wherever you invoked cargo — not the crate root. So
/// `configure_dir("templates")` in a workspace member boots fine from that member's
/// own directory and fails from the workspace root.
///
/// For an application that is the right behaviour, and the plain relative form is what
/// `rush new` scaffolds: templates ship next to the binary and the app is started from
/// its own directory, so the path follows the deployment rather than the build machine.
///
/// Code that must boot from *any* directory — an example inside a Cargo workspace, or a
/// test binary — should pin the path at compile time with [`crate_dir!`](crate::crate_dir)
/// instead:
///
/// ```no_run
/// onrush_view::templating::configure_dir(onrush_view::crate_dir!("templates"));
/// ```
///
/// Don't reach for that in an application. `CARGO_MANIFEST_DIR` is a *build-time* path
/// baked into the binary, so a deployed binary would point at a directory that exists
/// only on the machine that compiled it.
///
/// With the `hot-reload` feature, a process in development re-reads templates on edit;
/// otherwise templates are parsed once. Only the path is recorded here. The engine is
/// built on first use ([`check`] or the first render). Call
/// [`configure_development`] before that, as `Onrush::startup` does.
pub fn configure_dir(dir: impl AsRef<Path>) {
    let dir = std::path::absolute(dir.as_ref()).unwrap_or_else(|_| dir.as_ref().to_path_buf());
    // Re-entry with the SAME dir is harmless (and expected — see the doc comment on
    // ordering with `Onrush::new`), so only a second, DIFFERENT dir is worth a
    // warning: that one is silently dropped (first call wins), and is exactly the
    // kind of mistake `configure_env` above already warns about for the analogous
    // late-hook case.
    if let Some(existing) = TEMPLATES_DIR.get() {
        if existing != &dir {
            tracing::warn!(
                "templating::configure_dir called again with a different directory ({} vs the \
                 already-configured {}) — the second call is ignored (first call wins; call \
                 configure_dir once, at boot)",
                dir.display(),
                existing.display(),
            );
        }
        return;
    }
    let _ = TEMPLATES_DIR.set(dir);
}

/// The directory [`configure_dir`] was pointed at (absolutized), or `None` if it was
/// never called. Lets sibling crates — e.g. `onrush-mailer`, which resolves
/// `mail/*.mjml` under the app's one templates dir — find it without taking their own.
pub fn templates_dir() -> Option<std::path::PathBuf> {
    TEMPLATES_DIR.get().cloned()
}

/// The live engine, built on first use from the configured dir (`None` when
/// [`configure_dir`] was never called). Deferring the build past app construction is
/// what makes the dev-mode read inside [`base_environment`] and the hot-reload
/// variant choice order-independent.
fn engine() -> Option<&'static Engine> {
    let dir = TEMPLATES_DIR.get()?;
    Some(ENGINE.get_or_init(|| {
        #[cfg(feature = "hot-reload")]
        if development() {
            return Engine::Reloading(ReloadSlot::new(dir.clone()));
        }
        Engine::Static(build_static_env(dir))
    }))
}

/// Parse every template under the configured dir, returning the number parsed or the
/// first error. `Onrush::serve` runs this at boot (next to the schema check), so a
/// broken template is a loud startup failure rather than a `500` on the first request
/// that reaches it. Templates are parsed at runtime, so this pass is what stands in
/// for a compiler catching a syntax error.
/// Call it yourself (`templating::check()?`) when you serve through your own setup.
///
/// Returns `Ok(0)` if [`configure_dir`] was never called, so apps with no
/// `templates/` dir can call it unconditionally. A dir that **was** configured but
/// does not exist is an error naming the missing path — every render would fail
/// anyway, and at boot the fix is obvious.
pub fn check() -> Result<usize, minijinja::Error> {
    match TEMPLATES_DIR.get() {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    format!(
                        "templates dir {} does not exist — templating::configure_dir points \
                         there; create the directory, or start the app from the directory the \
                         configured (relative) path was meant to resolve against",
                        dir.display()
                    ),
                ));
            }
            // Check through the LIVE engine, not a throwaway environment: on the
            // parsed-once engine this both validates every template and warms the
            // cache the first requests will hit, instead of parsing the tree twice.
            match engine().expect("TEMPLATES_DIR is set, so engine() builds") {
                Engine::Static(env) => check_dir(env, dir),
                #[cfg(feature = "hot-reload")]
                Engine::Reloading(slot) => slot.with_env(|env| check_dir(env, dir))?,
            }
        }
        None => Ok(0),
    }
}

/// The loader-less environment that serves the framework's own `onrush:` templates when the
/// app never configured a templates dir (see [`render_global`]).
///
/// Cached with the number of [`configure_env`] hooks it was built under, and rebuilt when that
/// number changes, so a hook registered after the first render still applies (the dir-backed
/// engine can only warn; this one has no reason to ignore it). Hooks are append-only, so the
/// count is a complete version.
fn framework_env() -> std::sync::Arc<Environment<'static>> {
    static FRAMEWORK: std::sync::Mutex<Option<(usize, std::sync::Arc<Environment<'static>>)>> =
        std::sync::Mutex::new(None);
    let mut cached = FRAMEWORK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let hooks = env_hooks_read().len();
    match cached.as_ref() {
        Some((n, env)) if *n == hooks => env.clone(),
        _ => {
            let mut env = base_environment();
            register_framework_templates(&mut env);
            let env = std::sync::Arc::new(env);
            *cached = Some((hooks, env.clone()));
            env
        }
    }
}

/// Render app template `name` with `ctx` through the process-wide engine.
///
/// With no templates dir configured, a framework template (a name starting `onrush:`, e.g.
/// the derived pages' `onrush:resource/index.html`) still renders; any other name errors.
///
/// Errors if [`configure_dir`] was never called, or if the template is missing or
/// fails to render — the web layer maps that to a logged `500`. A missing template
/// error names the searched dir, how many templates it holds, and the nearest
/// existing name.
pub fn render_global<S: Serialize>(name: &str, ctx: S) -> Result<String, minijinja::Error> {
    let rendered = match engine() {
        Some(Engine::Static(env)) => render_to_string(env, name, ctx),
        #[cfg(feature = "hot-reload")]
        Some(Engine::Reloading(slot)) => slot
            .with_env(|env| render_to_string(env, name, ctx))
            .and_then(|rendered| rendered),
        // No templates dir: only the framework's own `onrush:`-named templates (the layout and
        // the derived-HTML pages) can render, from an engine that has no loader. An app's own
        // template still gets the "not configured" error below.
        None if name.starts_with("onrush:") => render_to_string(&framework_env(), name, ctx),
        None => Err(minijinja::Error::new(
            minijinja::ErrorKind::InvalidOperation,
            "onrush template engine not configured; call onrush_view::templating::configure_dir at boot",
        )),
    };
    rendered.map_err(|e| enrich_not_found(e, name))
}

/// Whether app template `name` exists in the process-wide engine.
///
/// Used by the web layer's htmx fragment convention (see
/// `onrush_web::response::page_template`) to decide whether a `_`-prefixed
/// partial is available before falling back to the full page.
///
/// A template that exists but **fails to parse** reports `true`, not `false`: the
/// caller should go on to render it and surface the real syntax error, rather
/// than silently treating a broken partial as an absent one and rendering
/// something else instead.
///
/// `false` when the engine was never configured — the caller's own render will
/// produce the "engine not configured" error with the actionable message.
pub fn has_template(name: &str) -> bool {
    fn exists(env: &Environment<'static>, name: &str) -> bool {
        match env.get_template(name) {
            Ok(_) => true,
            Err(e) => e.kind() != minijinja::ErrorKind::TemplateNotFound,
        }
    }
    match engine() {
        Some(Engine::Static(env)) => exists(env, name),
        #[cfg(feature = "hot-reload")]
        Some(Engine::Reloading(slot)) => slot.with_env(|env| exists(env, name)).unwrap_or(false),
        None => false,
    }
}

/// Rewrite a bare `TemplateNotFound` from the global engine into an actionable error:
/// name the absolute dir that was searched, how many templates it holds, and — when
/// the miss looks like a typo — the nearest existing name.
fn enrich_not_found(err: minijinja::Error, requested: &str) -> minijinja::Error {
    if err.kind() != minijinja::ErrorKind::TemplateNotFound {
        return err;
    }
    let Some(dir) = TEMPLATES_DIR.get() else {
        return err;
    };
    // An `{% include %}`/`{% extends %}` miss names the *inner* template, not the
    // page being rendered — recover it from the detail (minijinja quotes it there),
    // falling back to the name the caller asked for.
    let missing = err
        .detail()
        .and_then(|d| d.split('"').nth(1))
        .unwrap_or(requested)
        .to_string();
    let names = template_names(dir);
    let mut msg = format!(
        "template {missing:?} not found: searched {} ({} template{} loaded)",
        dir.display(),
        names.len(),
        if names.len() == 1 { "" } else { "s" },
    );
    match nearest_name(&missing, &names) {
        Some(nearest) => msg.push_str(&format!(" — did you mean {nearest:?}?")),
        None => msg
            .push_str(" — template names are paths relative to that dir, e.g. \"pages/home.html\""),
    }
    minijinja::Error::new(minijinja::ErrorKind::TemplateNotFound, msg).with_source(err)
}

/// The closest known template name to `wanted`, when it's close enough to be a
/// plausible typo (edit distance ≤ 3, compared case-insensitively).
fn nearest_name<'a>(wanted: &str, names: &'a [String]) -> Option<&'a str> {
    let wanted = wanted.to_ascii_lowercase();
    names
        .iter()
        .map(|n| (edit_distance(&wanted, &n.to_ascii_lowercase()), n))
        .filter(|(d, _)| *d <= 3)
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n.as_str())
}

/// Plain Levenshtein edit distance — inputs are template names, so always tiny.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur.push((prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::context;

    /// A unique, fresh scratch dir for a test's template fixtures, removed when the test ends
    /// (also when it fails).
    fn fixture_dir(tag: &str) -> onrush_test::ScratchDir {
        onrush_test::ScratchDir::create(&format!("tmpl-{tag}")).unwrap()
    }

    /// Templates loaded from `.html` FILES (path_loader) are escape-by-default too,
    /// just like in-memory ones — escaping is a property of the Environment, not the
    /// source.
    #[test]
    fn file_templates_load_and_escape() {
        let dir = fixture_dir("escape");
        std::fs::write(dir.join("greet.html"), "<p>{{ name }}</p>").unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(&env, "greet.html", context! { name => "<x>" }).unwrap();
        assert_eq!(out, "<p>&lt;x&gt;</p>");
    }

    /// An app page authored as a template can `{% extends "onrush:layout" %}` and get
    /// the framework shell (doctype, header, title, csrf, assets) wrapped around its
    /// own `content` block — the keystone for HTML-first page authoring.
    #[test]
    fn app_template_can_extend_the_framework_layout() {
        let dir = fixture_dir("extends");
        std::fs::write(
            dir.join("home.html"),
            r#"{% extends "onrush:layout" %}{% block content %}<h1>{{ heading }}</h1>{% endblock %}"#,
        )
        .unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(
            &env,
            "home.html",
            context! {
                title => "Home",
                heading => "Welcome",
                csrf => "tok123",
                stylesheet => "", htmx => "", live_css => "", live_js => "",
            },
        )
        .unwrap();
        assert!(out.starts_with("<!DOCTYPE html>"), "shell missing: {out}");
        assert!(out.contains("<title>Home</title>"));
        assert!(out.contains(r#"<meta name="csrf-token" content="tok123">"#));
        assert!(
            out.contains("<h1>Welcome</h1>"),
            "block content missing: {out}"
        );
        // The framework header (its brand link) wraps the page.
        assert!(out.contains(r#"class="brand""#));
    }

    /// A page that forgets `title` still ships a non-empty `<title>` — the layout
    /// falls back to the framework brand instead of rendering `<title></title>`.
    #[test]
    fn layout_title_falls_back_when_page_omits_it() {
        let dir = fixture_dir("title-default");
        std::fs::write(
            dir.join("home.html"),
            r#"{% extends "onrush:layout" %}{% block content %}<p>x</p>{% endblock %}"#,
        )
        .unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(
            &env,
            "home.html",
            context! {
                csrf => "tok",
                stylesheet => "", htmx => "", live_css => "", live_js => "",
            },
        )
        .unwrap();
        assert!(
            out.contains("<title>onrush</title>"),
            "title fallback missing: {out}"
        );
        assert!(!out.contains("<title></title>"), "empty title: {out}");
    }

    /// The did-you-mean picker: a near-miss finds its neighbor, garbage finds none.
    #[test]
    fn nearest_name_finds_plausible_typos_only() {
        let names = vec!["posts_index.html".to_string(), "home.html".to_string()];
        assert_eq!(
            nearest_name("post_index.html", &names),
            Some("posts_index.html")
        );
        assert_eq!(nearest_name("HOME.HTM", &names), Some("home.html"));
        assert_eq!(nearest_name("dashboard.html", &names), None);
        assert_eq!(nearest_name("x", &[]), None);
    }

    /// The boot-time check parses every template file (incl. nested) and surfaces a
    /// broken one as an error — the runtime stand-in for compile-time checking.
    #[test]
    fn check_dir_counts_good_templates_and_reports_a_broken_one() {
        let dir = fixture_dir("check");
        std::fs::write(dir.join("ok.html"), "<p>{{ a }}</p>").unwrap();
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/also_ok.html"), "<b>{{ b }}</b>").unwrap();
        let env = build_static_env(&dir);
        assert_eq!(check_dir(&env, &dir).unwrap(), 2);

        // Introduce a syntactically broken template; the check now fails.
        std::fs::write(dir.join("bad.html"), "{% if %}oops{% endif %}").unwrap();
        let env = build_static_env(&dir);
        let err = check_dir(&env, &dir).unwrap_err();
        assert!(
            err.to_string().contains("bad.html"),
            "error should name the broken file, got: {err}"
        );
    }

    /// The dev hot-reload engine loads templates from disk and escapes by default too
    /// — escaping is a property of the Environment the reloader rebuilds, so it can't
    /// be lost across a reload. (Tested off the global so it doesn't perturb
    /// `render_global_errors_when_unconfigured`.)
    #[cfg(feature = "hot-reload")]
    #[test]
    fn reloading_engine_loads_and_escapes() {
        let dir = fixture_dir("reload");
        std::fs::write(dir.join("p.html"), "<i>{{ v }}</i>").unwrap();
        let reloader = build_reloading(dir.to_path_buf());
        let env = reloader.acquire_env().unwrap();
        let out = render_to_string(&env, "p.html", context! { v => "<x>" }).unwrap();
        assert_eq!(out, "<i>&lt;x&gt;</i>");
    }

    // ----- truncated-template self-heal (#159) -----------------------------------------

    /// A 0-byte template file is a render ERROR naming the file, not a silent empty
    /// page. This is the difference between the bug and the fix: `path_loader` alone
    /// would compile the empty read into a valid do-nothing template.
    #[test]
    fn zero_byte_template_file_errors_instead_of_rendering_empty() {
        let dir = fixture_dir("truncated");
        std::fs::write(dir.join("p.html"), "").unwrap();
        let env = build_static_env(&dir);
        let err = render_to_string(&env, "p.html", context! {}).unwrap_err();
        assert!(
            err.to_string().contains("p.html"),
            "error must name the file, got: {err}"
        );
        assert!(
            err.to_string().contains("0 bytes"),
            "error must say why, got: {err}"
        );
    }

    /// The self-healing property, and the whole reason to error instead of caching an
    /// empty template: minijinja does not memoize a failed load, so once the file is
    /// rewritten with real content the very next render on the SAME (already-used)
    /// engine succeeds — no restart, no cache eviction, nothing. This is the exact
    /// truncate-then-rewrite race the issue proves against raw `path_loader`: with the
    /// guard, the truncated read that lands mid-write fails instead of poisoning the
    /// cache, and the next request (after the writer finishes) just works.
    #[test]
    fn template_heals_on_next_render_after_a_truncated_file_is_rewritten() {
        let dir = fixture_dir("heal");
        let path = dir.join("p.html");
        std::fs::write(&path, "").unwrap(); // simulates the writer's truncate window
        let env = build_static_env(&dir);

        env.get_template("p.html")
            .expect_err("0-byte read must fail, not memoize an empty template");

        std::fs::write(&path, "<p>{{ name }}</p>").unwrap(); // writer finishes
        let out = render_to_string(&env, "p.html", context! { name => "ok" }).unwrap();
        assert_eq!(out, "<p>ok</p>", "must heal on the next render: {out}");
    }

    /// Same self-heal, on the hot-reload engine's loader. The watcher would heal this
    /// case by itself eventually — the rewrite is a watched event that triggers a
    /// rebuild — but only once the event is delivered, and a render before that would
    /// otherwise serve a memoized empty parse. To prove the *guard* heals (and not the
    /// watcher), the environment guard is held across the rewrite: `AutoReloader`
    /// swaps environments only inside `acquire_env`, so no rebuild can take part in
    /// the render below.
    #[cfg(feature = "hot-reload")]
    #[test]
    fn reloading_engine_also_heals_after_a_truncated_file_is_rewritten() {
        let dir = fixture_dir("reload-heal");
        let path = dir.join("p.html");
        std::fs::write(&path, "").unwrap();
        let reloader = build_reloading(dir.to_path_buf());
        let env = reloader.acquire_env().unwrap();
        env.get_template("p.html")
            .expect_err("0-byte read must fail, not memoize an empty template");

        std::fs::write(&path, "<p>{{ name }}</p>").unwrap();
        // Render on the SAME held environment — deliberately not re-acquired, so a
        // watcher-triggered rebuild cannot be what heals it. The failed load above was
        // not memoized, so the loader re-reads the file here.
        let out = render_to_string(&env, "p.html", context! { name => "ok" }).unwrap();
        assert_eq!(out, "<p>ok</p>", "must heal on the next render: {out}");
    }

    /// The documented workaround for a template that is meant to render nothing: a
    /// one-line comment keeps the file above 0 bytes, so it renders (as an empty
    /// string) instead of tripping the truncation guard — pinning the fix's answer to
    /// "is a genuinely empty template ever legitimate?" (yes, when it says so).
    #[test]
    fn intentionally_empty_template_via_comment_renders_fine() {
        let dir = fixture_dir("intentional-empty");
        std::fs::write(dir.join("p.html"), "{# intentionally empty #}").unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(&env, "p.html", context! {}).unwrap();
        assert_eq!(out, "");
    }

    /// `render_global` fails clearly when the engine was never configured, rather than
    /// silently rendering nothing.
    #[test]
    fn render_global_errors_when_unconfigured() {
        // NOTE: ENGINE is a process-global OnceLock; this test must not configure it,
        // and no other test in this binary calls configure_dir.
        let err = render_global("whatever.html", context! {}).unwrap_err();
        assert!(err.to_string().contains("not configured"), "got: {err}");
    }

    /// `check()` is a no-op (not an error) when no templates dir was configured, so an
    /// app with no `templates/` can call it unconditionally at boot. Read-only — does
    /// not touch the ENGINE/TEMPLATES_DIR globals the other tests rely on being unset.
    #[test]
    fn check_is_ok_when_unconfigured() {
        assert_eq!(check().unwrap(), 0);
    }

    /// The load-bearing safety invariant: a value interpolated into ANY template —
    /// even one whose name is not `*.html` — must be HTML-escaped by default. This is
    /// exactly the `render_str`/bare-name footgun where minijinja's stock
    /// escape-by-extension default would let a payload through silently. If anyone
    /// removes the `set_auto_escape_callback` line in `base_environment`, this fails.
    #[test]
    fn autoescape_is_forced_for_any_template_name() {
        let mut env = base_environment();
        env.add_template_owned("x", "{{ v }}").unwrap();
        let out = env
            .get_template("x")
            .unwrap()
            .render(context! { v => "<img src=x onerror=alert(1)>" })
            .unwrap();
        assert!(out.contains("&lt;img"), "value must be escaped, got: {out}");
        assert!(
            !out.contains("<img src=x"),
            "raw XSS payload must not survive, got: {out}"
        );
    }

    /// The render boundary escapes interpolated values by default; the explicit
    /// `| safe` filter is the one opt-out — and the token the CI review gate greps
    /// for, which is exactly why it must stay rare and visible.
    #[test]
    fn render_to_string_escapes_and_safe_opts_out() {
        let mut env = base_environment();
        env.add_template_owned("greet", "<p>{{ a }}|{{ b | safe }}</p>")
            .unwrap();
        let out =
            render_to_string(&env, "greet", context! { a => "<x>", b => "<b>ok</b>" }).unwrap();
        assert_eq!(out, "<p>&lt;x&gt;|<b>ok</b></p>");
    }

    // ----- template stdlib (M-12) -----------------------------------------------------

    /// `csrf_field()` renders the hidden input from the context's `csrf` value
    /// (escaped, marked safe — no `| safe` needed), and fails with an actionable
    /// message when the chrome context is absent.
    #[test]
    fn csrf_field_renders_hidden_input_from_context() {
        let mut env = base_environment();
        env.add_template_owned("f", "{{ csrf_field() }}").unwrap();
        let out = render_to_string(&env, "f", context! { csrf => "tok\"123" }).unwrap();
        assert_eq!(
            out,
            r#"<input type="hidden" name="_csrf_token" value="tok&quot;123">"#
        );

        let err = render_to_string(&env, "f", context! {}).unwrap_err();
        assert!(err.to_string().contains("page_template"), "{err}");
    }

    /// `form_open`/`form_close` author a whole form in the template: non-GET forms
    /// carry the CSRF field automatically, and put/patch/delete ride a POST with
    /// the `_method` override — exactly what `Form::new(...)` emits from Rust.
    #[test]
    fn form_open_mirrors_the_rust_form_helper() {
        let mut env = base_environment();
        env.add_template_owned(
            "f",
            r#"{{ form_open("/posts/9", "delete") }}<button>Go</button>{{ form_close() }}"#,
        )
        .unwrap();
        let out = render_to_string(&env, "f", context! { csrf => "tok" }).unwrap();
        assert!(
            out.starts_with(r#"<form action="/posts/9" method="post">"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<input type="hidden" name="_method" value="DELETE">"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<input type="hidden" name="_csrf_token" value="tok">"#),
            "{out}"
        );
        assert!(out.ends_with("</form>"), "{out}");

        // A GET form: no CSRF, no override — and it renders without a csrf value.
        env.add_template_owned(
            "g",
            r#"{{ form_open("/search", "get") }}{{ form_close() }}"#,
        )
        .unwrap();
        let out = render_to_string(&env, "g", context! {}).unwrap();
        assert_eq!(out, r#"<form action="/search" method="get"></form>"#);

        // An unsupported method names itself in the error.
        env.add_template_owned("h", r#"{{ form_open("/x", "teapot") }}"#)
            .unwrap();
        let err = render_to_string(&env, "h", context! { csrf => "t" }).unwrap_err();
        assert!(err.to_string().contains("teapot"), "{err}");
    }

    /// `form_open` runs its action through `sanitize_url` like `Form::new` does: a script
    /// scheme from the context becomes `#`, and what passes is still escaped.
    #[test]
    fn form_open_refuses_script_schemes() {
        let mut env = base_environment();
        env.add_template_owned("f", r#"{{ form_open(u, "get") }}{{ form_close() }}"#)
            .unwrap();
        for bad in [
            "javascript:alert(1)",
            " JaVa\tScript:alert(1)",
            "data:text/html,x",
        ] {
            let out = render_to_string(&env, "f", context! { u => bad }).unwrap();
            assert_eq!(out, r##"<form action="#" method="get"></form>"##, "{bad:?}");
        }
        let out = render_to_string(&env, "f", context! { u => "javascript&colon;x" }).unwrap();
        assert_eq!(
            out,
            r#"<form action="javascript&amp;colon;x" method="get"></form>"#
        );
    }

    /// `form_open` keeps the CSRF token out of a form that posts to another origin.
    #[test]
    fn form_open_omits_the_csrf_token_cross_origin() {
        let mut env = base_environment();
        env.add_template_owned("f", r#"{{ form_open(u) }}{{ form_close() }}"#)
            .unwrap();
        for action in [
            "https://other.example/x",
            "//other.example/x",
            "/\\other.example/x",
        ] {
            let out = render_to_string(&env, "f", context! { u => action, csrf => "tok" }).unwrap();
            assert!(!out.contains("_csrf_token"), "{action:?}: {out}");
        }
        let out = render_to_string(&env, "f", context! { u => "/x", csrf => "tok" }).unwrap();
        assert!(out.contains("_csrf_token"), "{out}");
        // An absolute action on the app's own origin keeps it; the origin check is exact.
        let own = |u: &str| {
            render_to_string(
                &env,
                "f",
                context! { u => u, csrf => "tok", rush_origin => "https://myapp.example" },
            )
            .unwrap()
        };
        assert!(own("https://myapp.example/x").contains("_csrf_token"));
        assert!(!own("https://evil.example/x").contains("_csrf_token"));
        assert!(!own("https://myapp.example@evil.example/x").contains("_csrf_token"));
    }

    /// `{{ x | sanitize_url }}` turns a script scheme into `#`, passes a harmless URL, and
    /// returns a plain string, so autoescape still runs on whatever it returns.
    #[test]
    fn sanitize_url_filter_refuses_script_schemes_and_leaves_escaping_alone() {
        let mut env = base_environment();
        // A `.html` name turns autoescaping on, as in the app engine.
        env.add_template_owned("t.html", r#"<a href="{{ u | sanitize_url }}">x</a>"#)
            .unwrap();
        let r = |u: &str| render_to_string(&env, "t.html", context! { u => u }).unwrap();
        assert_eq!(r("javascript:alert(1)"), r##"<a href="#">x</a>"##);
        assert_eq!(r(" JaVa\tScript:alert(1)"), r##"<a href="#">x</a>"##);
        assert_eq!(r("js:alert(1)"), r##"<a href="#">x</a>"##);
        assert_eq!(r("data:text/html,x"), r##"<a href="#">x</a>"##);
        // Harmless input is returned unchanged, then escaped like any string.
        assert_eq!(
            r("/posts?a=1&b=2"),
            r#"<a href="&#x2f;posts?a=1&amp;b=2">x</a>"#
        );
        // Entities and quotes stay escaped: the filter is not an escaper and not `| safe`.
        assert_eq!(
            r("/x\"><script>"),
            r#"<a href="&#x2f;x&quot;&gt;&lt;script&gt;">x</a>"#
        );
        assert_eq!(
            r("javascript&colon;x"),
            r#"<a href="javascript&amp;colon;x">x</a>"#
        );
    }

    /// `{{ x | decimal(n) }}` and `{{ x | money(symbol) }}` format an exact decimal in a template,
    /// and print nothing for `none`.
    #[test]
    fn decimal_and_money_filters_format_an_exact_decimal() {
        let mut env = base_environment();
        env.add_template_owned(
            "t.html",
            r#"{{ a | decimal(2) }}|{{ a | money }}|{{ b | money("$") }}|{{ c | decimal }}|{{ n | decimal(2) }}"#,
        )
        .unwrap();
        let out = render_to_string(
            &env,
            "t.html",
            context! { a => "1234.5", b => "-0.5", c => 7, n => () },
        )
        .unwrap();
        assert_eq!(out, "1234.50|1,234.50|-$0.50|7.00|");
    }

    /// `SafeHtml` marks framework-built HTML as pre-escaped: `{{ v }}` renders it
    /// verbatim, while a plain String context value still escapes.
    #[test]
    fn safe_value_needs_no_safe_filter() {
        let mut env = base_environment();
        env.add_template_owned("s", "{{ a }}|{{ b }}").unwrap();
        let out = render_to_string(
            &env,
            "s",
            context! { a => crate::SafeHtml::from_trusted("<b>ok</b>"), b => "<b>raw</b>" },
        )
        .unwrap();
        assert_eq!(out, "<b>ok</b>|&lt;b&gt;raw&lt;&#x2f;b&gt;");
    }

    /// `class_merge` joins truthy fragments with single spaces, splits/rejoins
    /// each fragment so an internally-doubled-space input can't leak through,
    /// and drops falsy fragments (`false`, an undefined `class=""` default, a
    /// missing conditional) entirely — no leading, trailing, or doubled space
    /// regardless of how many fragments were empty.
    #[test]
    fn class_merge_joins_truthy_fragments_and_drops_falsy_ones() {
        let mut env = base_environment();
        env.add_template_owned(
            "c",
            r#"{{ class_merge("btn  primary", variant == "outline" and "border", false, "", class) }}"#,
        )
        .unwrap();
        let out = render_to_string(
            &env,
            "c",
            context! { variant => "solid", class => "w-full" },
        )
        .unwrap();
        assert_eq!(out, "btn primary w-full");

        let out_with_conditional =
            render_to_string(&env, "c", context! { variant => "outline", class => "" }).unwrap();
        assert_eq!(out_with_conditional, "btn primary border");
    }

    // ----- configure_env (M-13) --------------------------------------------------------

    /// An app hook extends every environment onrush builds — the static engine here
    /// (the hot-reload engine rebuilds through the same `base_environment`).
    #[test]
    fn configure_env_hook_applies_to_built_engines() {
        configure_env(|env| {
            env.add_filter("shout_m13", |s: String| s.to_uppercase());
        });
        let dir = fixture_dir("hooks");
        std::fs::write(dir.join("p.html"), "{{ v | shout_m13 }}").unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(&env, "p.html", context! { v => "hi" }).unwrap();
        assert_eq!(out, "HI");
    }

    /// With no templates dir the framework environment is built lazily; a hook registered
    /// after that first build still applies (it is rebuilt), instead of being ignored.
    #[test]
    fn framework_env_picks_up_a_late_env_hook() {
        let eval = |expr: &str| {
            framework_env()
                .compile_expression(expr)
                .and_then(|e| e.eval(()))
                .map(|v| v.to_string())
        };
        // Built (and cached) before the hook exists.
        assert!(eval("'a' | shout_late_fw").is_err());
        configure_env(|env| {
            env.add_filter("shout_late_fw", |s: String| s.to_uppercase());
        });
        assert_eq!(eval("'a' | shout_late_fw").unwrap(), "A");
    }

    /// A panic while `env_hooks_write` holds the lock (the only guard that can
    /// actually poison an `RwLock` — see its doc comment) must not cascade into
    /// every later `configure_env`/`apply_env_hooks` call panicking too — the same
    /// poison-recovery contract `Session`'s lock already has.
    #[test]
    fn configure_env_recovers_from_a_poisoned_lock() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = env_hooks_write();
            panic!("boom while holding the env hooks lock");
        }));
        // The lock is now poisoned, but registering and applying hooks keeps working
        // instead of cascading the panic into every later render.
        configure_env(|env| {
            env.add_filter("shout_poison_recovery", |s: String| s.to_uppercase());
        });
        let dir = fixture_dir("hooks-poison-recovery");
        std::fs::write(dir.join("p.html"), "{{ v | shout_poison_recovery }}").unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(&env, "p.html", context! { v => "hi" }).unwrap();
        assert_eq!(out, "HI");
    }

    // ----- layout blocks (M-15) --------------------------------------------------------

    /// A child template can *add* head tags and *replace* the footer without
    /// touching the rest of the shell — the block-override surface.
    #[test]
    fn layout_blocks_are_overridable() {
        let dir = fixture_dir("blocks");
        std::fs::write(
            dir.join("page.html"),
            r#"{% extends "onrush:layout" %}
{% block head %}<meta name="description" content="d"></meta>{% endblock %}
{% block title %}Custom · {{ title }}{% endblock %}
{% block footer %}<footer id="mine"></footer>{% endblock %}
{% block content %}<p>c</p>{% endblock %}
{% block scripts %}<script id="mine-too"></script>{% endblock %}"#,
        )
        .unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(
            &env,
            "page.html",
            context! {
                title => "T", csrf => "tok",
                stylesheet => "", htmx => "<script id=\"htmx\"></script>", live_css => "", live_js => "",
            },
        )
        .unwrap();
        assert!(
            out.contains(r#"<meta name="description" content="d">"#),
            "{out}"
        );
        assert!(out.contains("<title>Custom · T</title>"), "{out}");
        assert!(out.contains(r#"<footer id="mine">"#), "{out}");
        assert!(!out.contains("rush-footer"), "footer not replaced: {out}");
        // The default header (with the brand) is untouched.
        assert!(out.contains(r#"class="brand""#), "{out}");
        // `scripts` renders, and after htmx's own script tag — the whole point of the
        // block (see layout.rs's doc comment): a script needing `window.htmx` doesn't
        // need its own load-order workaround.
        assert!(out.contains(r#"<script id="mine-too">"#), "{out}");
        assert!(
            out.find(r#"id="htmx""#).unwrap() < out.find(r#"id="mine-too""#).unwrap(),
            "scripts block must render after the htmx script: {out}"
        );
    }

    /// `lang` and `brand` customize the shell from the context alone.
    #[test]
    fn layout_lang_and_brand_come_from_context() {
        let dir = fixture_dir("brand");
        std::fs::write(
            dir.join("p.html"),
            r#"{% extends "onrush:layout" %}{% block content %}x{% endblock %}"#,
        )
        .unwrap();
        let env = build_static_env(&dir);
        let out = render_to_string(
            &env,
            "p.html",
            context! {
                lang => "pl", brand => "Mój Blog", csrf => "t",
                stylesheet => "", htmx => "", live_css => "", live_js => "",
            },
        )
        .unwrap();
        assert!(out.contains(r#"<html lang="pl">"#), "{out}");
        assert!(out.contains(r#"class="brand" href="/">Mój Blog"#), "{out}");
        // With no title, the brand is the <title> fallback too.
        assert!(out.contains("<title>Mój Blog</title>"), "{out}");
    }

    // --- the `path()` template global -------------------------------------------

    // Every test below touches the process-global declared-route table
    // (`crate::path::set_table`) — the same `static TABLE` `path.rs`'s own
    // registry tests exercise, in this same crate's test binary — so each one
    // holds `crate::path::table_test_lock()` for its entire body. See that
    // function's doc for why.

    #[test]
    fn path_global_renders_a_named_placeholder_from_either_spelling() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts/{id}")]);

        let args = [Value::from(42i64)];
        // The normalized spelling `path!` uses…
        assert_eq!(
            template_path_with_dev_mode("/posts/{}", &args, true).unwrap(),
            "/posts/42"
        );
        // …and the named spelling both resolve — values are positional, and a
        // written name must be the declared one (see the misnamed test below).
        assert_eq!(
            template_path_with_dev_mode("/posts/{id}", &args, true).unwrap(),
            "/posts/42"
        );
    }

    #[test]
    fn path_global_percent_encodes_a_named_placeholder() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts/{id}")]);

        let args = [Value::from("../admin")];
        assert_eq!(
            template_path_with_dev_mode("/posts/{}", &args, true).unwrap(),
            "/posts/..%2Fadmin",
            "an ordinary placeholder must encode `/`, same as `path!`"
        );
    }

    #[test]
    fn path_global_wildcard_preserves_internal_slashes() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/uploads/{*key}")]);

        let args = [Value::from("a/b.png")];
        assert_eq!(
            template_path_with_dev_mode("/uploads/{*}", &args, true).unwrap(),
            "/uploads/a/b.png"
        );
    }

    #[test]
    fn path_global_binds_placeholders_by_keyword() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("POST", "/orders/{order_id}/lines/{id}/remove")]);
        let pat = "/orders/{order_id}/lines/{id}/remove";
        let kw = |pairs: Vec<(&str, Value)>| {
            Value::from(minijinja::value::Kwargs::from_iter(
                pairs.into_iter().map(|(k, v)| (k.to_string(), v)),
            ))
        };
        // All by name, in any order, plus a query parameter.
        let args = [kw(vec![
            ("id", Value::from(2i64)),
            ("order_id", Value::from(1i64)),
            ("page", Value::from(3i64)),
        ])];
        assert_eq!(
            template_path_with_dev_mode(pat, &args, true).unwrap(),
            "/orders/1/lines/2/remove?page=3"
        );
        // Positional first, then by name.
        let args = [Value::from(1i64), kw(vec![("id", Value::from(2i64))])];
        assert_eq!(
            template_path_with_dev_mode(pat, &args, true).unwrap(),
            "/orders/1/lines/2/remove"
        );
        // A missing placeholder (here a typo that becomes a query key) is an error that names it.
        let args = [kw(vec![
            ("order", Value::from(1i64)),
            ("id", Value::from(2i64)),
        ])];
        let err = template_path_with_dev_mode(pat, &args, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("takes 2 path argument(s), got 1"), "{err}");
        assert!(err.contains("`order_id`"), "{err}");
        // Two values for one placeholder.
        let args = [
            Value::from(1i64),
            kw(vec![
                ("order_id", Value::from(9i64)),
                ("id", Value::from(2i64)),
            ]),
        ];
        let err = template_path_with_dev_mode(pat, &args, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("two values"), "{err}");
    }

    #[test]
    fn path_global_kwargs_become_query_params_none_is_skipped() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts")]);

        let kwargs = minijinja::value::Kwargs::from_iter([
            ("page".to_string(), Value::from(2i64)),
            ("q".to_string(), Value::from(Option::<i64>::None)),
        ]);
        let args = [Value::from(kwargs)];
        assert_eq!(
            template_path_with_dev_mode("/posts", &args, true).unwrap(),
            "/posts?page=2",
            "a `none` kwarg must be skipped entirely, not rendered as `q=none`"
        );
    }

    #[test]
    fn path_global_kwargs_an_undefined_value_is_skipped_like_none() {
        // Regression coverage: `value.is_none()` alone let an *undefined*
        // kwarg (a template variable that was never set, as opposed to one
        // explicitly bound to `none`) through to `Value::to_string()`, which
        // rendered it as an empty query param (`?q=`) rather than omitting
        // `q` entirely — contradicting this function's own doc, which
        // promises the same "skipped" treatment for both.
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts")]);

        let kwargs = minijinja::value::Kwargs::from_iter([
            ("page".to_string(), Value::from(2i64)),
            ("q".to_string(), Value::UNDEFINED),
        ]);
        let args = [Value::from(kwargs)];
        assert_eq!(
            template_path_with_dev_mode("/posts", &args, true).unwrap(),
            "/posts?page=2",
            "an undefined kwarg must be skipped entirely, not rendered as `q=`"
        );
    }

    #[test]
    fn path_global_empty_table_skips_verification_instead_of_erroring() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An app that hasn't called `routes!` yet has an empty table — every
        // `path()` call must still work (it just isn't verified), even in
        // dev_mode, or the helper would be unusable before adoption.
        crate::path::set_table(&[]);
        assert_eq!(
            template_path_with_dev_mode("/anything/{}", &[Value::from(1i64)], true).unwrap(),
            "/anything/1"
        );
    }

    #[test]
    fn path_global_unknown_pattern_is_a_render_error_in_dev_mode() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts")]); // non-empty, but doesn't declare /nope
        let err = template_path_with_dev_mode("/nope", &[], true).unwrap_err();
        assert!(err.to_string().contains("no route matches"), "{err}");
    }

    #[test]
    fn path_global_misnamed_placeholder_is_a_render_error_in_dev_mode() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts/{post_id}/comments/{id}")]);
        let args = [Value::from(1i64), Value::from(2i64)];
        let err = template_path_with_dev_mode("/posts/{post}/comments/{id}", &args, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must match the declaration"), "{err}");
        assert!(err.contains("/posts/{post_id}/comments/{id}"), "{err}");
        // Declared and normalized spellings stay fine.
        assert_eq!(
            template_path_with_dev_mode("/posts/{post_id}/comments/{id}", &args, true).unwrap(),
            "/posts/1/comments/2"
        );
        assert_eq!(
            template_path_with_dev_mode("/posts/{}/comments/{}", &args, true).unwrap(),
            "/posts/1/comments/2"
        );
    }

    #[test]
    fn path_global_misnamed_placeholder_still_renders_in_production() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts/{id}")]);
        assert_eq!(
            template_path_with_dev_mode("/posts/{slug}", &[Value::from(7i64)], false).unwrap(),
            "/posts/7"
        );
    }

    #[test]
    fn path_global_unknown_pattern_warns_and_still_renders_in_production() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts")]);
        // dev_mode = false: no error, the interpolated path is still returned —
        // the caller gets a working (if unverified) link, and the mistake is a
        // logged warning instead of a broken page.
        assert_eq!(
            template_path_with_dev_mode("/nope/{}", &[Value::from(1i64)], false).unwrap(),
            "/nope/1"
        );
    }

    #[test]
    fn path_global_arity_mismatch_errors_regardless_of_dev_mode() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts/{id}")]);
        for dev_mode in [true, false] {
            let err = template_path_with_dev_mode("/posts/{}", &[], dev_mode).unwrap_err();
            assert!(err.to_string().contains("takes 1 path argument"), "{err}");
        }
    }

    #[test]
    fn path_global_malformed_pattern_is_always_a_render_error() {
        let err = template_path_with_dev_mode("/posts/{", &[], false).unwrap_err();
        assert!(err.to_string().contains("malformed pattern"), "{err}");
    }

    /// End-to-end through the real registered `path` global (not the split-out
    /// `template_path_with_dev_mode`), proving it's actually wired into
    /// [`base_environment`] under the name `"path"` and that a template author's
    /// `{{ path(...) }}` call site works.
    #[test]
    fn path_global_is_registered_and_callable_from_a_template() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/posts/{id}")]);
        let env = base_environment();
        let out = env
            .render_str(r#"{{ path("/posts/{}", id) }}"#, context! { id => 7 })
            .unwrap();
        // `path()` returns a `safe`-marked string run through
        // `escape_attr_keep_slashes` — `{{ }}` output skips minijinja's own
        // auto-escaping (it would just redundantly mangle the `/` again), and
        // the rendered path comes out with its slashes literal.
        assert_eq!(out, "/posts/7");
    }

    /// The repro of R5-B3 through a real template: placeholders bound by name, and a value
    /// given by name is encoded exactly like a positional one (`/` and `?` cannot escape its
    /// segment).
    #[test]
    fn path_global_keywords_bind_placeholders_from_a_template() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("POST", "/orders/{order_id}/lines/{id}/remove")]);
        let env = base_environment();
        let tpl = "{{ path('/orders/{order_id}/lines/{id}/remove', order_id=o, id=l) }}";
        let out = env.render_str(tpl, context! { o => 1, l => 2 }).unwrap();
        assert_eq!(out, "/orders/1/lines/2/remove");
        let by_name = env
            .render_str(tpl, context! { o => "../x", l => "a/b?c" })
            .unwrap();
        let by_position = env
            .render_str(
                "{{ path('/orders/{order_id}/lines/{id}/remove', o, l) }}",
                context! { o => "../x", l => "a/b?c" },
            )
            .unwrap();
        assert_eq!(by_name, by_position);
        assert!(!by_name.contains("a/b"), "{by_name}");
    }

    /// `escape_attr_keep_slashes` matches minijinja's HTML-escaping table for
    /// every character except `/` — `<`, `>`, `&`, `"`, and `'` still come out
    /// entity-escaped, so a `path()`/`asset()` argument that happens to carry
    /// markup-significant characters is exactly as safe `safe`-marked as it
    /// would have been left to minijinja's own escaper.
    #[test]
    fn escape_attr_keep_slashes_matches_minijinja_except_slash() {
        assert_eq!(
            escape_attr_keep_slashes(r#"</script>&"'x"#),
            r#"&lt;/script&gt;&amp;&quot;&#x27;x"#,
        );
        assert_eq!(escape_attr_keep_slashes("/posts/7"), "/posts/7");
    }

    /// `path()`'s *positional and keyword argument values* are always
    /// percent-encoded by `crate::path::build` before this ever sees them —
    /// `&`/`<` in a `page`/`q` value comes out `%26`/`%3C`, not live HTML,
    /// exactly like `path!`'s Rust equivalent. But the *pattern itself* can be a
    /// template variable too (`{{ path(user_supplied_pattern, id) }}`), and
    /// its literal segments pass through `build` completely unescaped — so an
    /// attacker-controlled pattern is the one place `path()` can emit raw
    /// markup, and this pins that the registered `path` global still escapes
    /// it (the `safe` marking only ever changes how `/` renders, never the
    /// framework's XSS posture for any other character).
    #[test]
    fn path_global_still_escapes_markup_carried_in_the_pattern_itself() {
        let _guard = crate::path::table_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::path::set_table(&[("GET", "/x&y<z\"'")]);
        let env = base_environment();
        let out = env
            .render_str(
                r#"{{ path(pattern) }}"#,
                context! { pattern => "/x&y<z\"'" },
            )
            .unwrap();
        assert_eq!(out, "/x&amp;y&lt;z&quot;&#x27;");
    }

    /// `asset()` returns its argument unchanged when the manifest has no entry
    /// for it — including when that argument is attacker-controlled markup —
    /// and the registered `asset` global still escapes it exactly as strongly
    /// as minijinja's own auto-escaper would, `/` aside.
    #[test]
    fn asset_global_escapes_an_unrecognized_argument_containing_markup() {
        let env = base_environment();
        let out = env
            .render_str(
                r#"{{ asset(p) }}"#,
                context! { p => r#"x"><script>alert(1)</script>"# },
            )
            .unwrap();
        assert_eq!(out, r#"x&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;"#);
    }
}
