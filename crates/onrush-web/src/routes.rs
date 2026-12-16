//! A process-wide registry of the routes rush *generates*.
//!
//! axum's `Router` doesn't expose its routing table, so rush records the routes
//! it expands on your behalf — [`RouterExt::resources`](crate::router::RouterExt::resources)
//! and the extension crates' mounts (`JsonApi`, the MCP servers) call
//! [`register`] as they wire themselves up. The `onrush-introspect` MCP `list_routes`
//! tool reads [`all`] so an agent can see the app's HTTP surface.
//!
//! This covers framework-generated routes; a plain `.route(...)` call you add by
//! hand, outside `onrush_macros::routes!`, is invisible to axum's table and so
//! isn't listed here. **Declared through `routes!`**, though, every non-`declare`d
//! entry *does* end up here: `routes!`'s generated `routes()` fn calls [`register`]
//! itself (source `"declared"`) for its hand-written `.route(...)` calls, on top
//! of `resources`' own existing `"controller"`-sourced registration — see
//! `onrush_macros::routes`'s doc.

use std::sync::{Mutex, OnceLock};

/// One registered route.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RouteEntry {
    /// HTTP method(s), e.g. `"GET"` or `"GET,POST"`.
    pub method: String,
    /// Path pattern, e.g. `"/posts/{id}"`.
    pub path: String,
    /// What generated it, e.g. `"controller"`, `"derived"`, `"json"`, `"mcp"`, `"observability"`.
    pub source: &'static str,
    /// A human label, e.g. the controller/resource name or action.
    pub note: String,
}

fn registry() -> &'static Mutex<Vec<RouteEntry>> {
    static REG: OnceLock<Mutex<Vec<RouteEntry>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Vec::new()))
}

/// Record a generated route. De-duplicates exact repeats so re-mounting in tests
/// doesn't inflate the list.
pub fn register(
    method: impl Into<String>,
    path: impl Into<String>,
    source: &'static str,
    note: impl Into<String>,
) {
    let entry = RouteEntry {
        method: method.into(),
        path: path.into(),
        source,
        note: note.into(),
    };
    let mut reg = registry().lock().unwrap_or_else(|p| p.into_inner());
    if !reg
        .iter()
        .any(|e| e.method == entry.method && e.path == entry.path && e.source == entry.source)
    {
        reg.push(entry);
    }
}

/// Every registered route, sorted by path then method.
pub fn all() -> Vec<RouteEntry> {
    // Clone under the lock, then release it before sorting so we don't hold the registry
    // mutex (which `register` also takes) across the comparison work.
    let mut out = {
        let reg = registry().lock().unwrap_or_else(|p| p.into_inner());
        reg.clone()
    };
    out.sort_by(|a, b| a.path.cmp(&b.path).then(a.method.cmp(&b.method)));
    out
}

// ---------------------------------------------------------------------------
// The template linter — Deliverable 3's other half of "verified paths"
// ---------------------------------------------------------------------------
//
// `routes!`/`path!` (`onrush-macros`) verify a path *built in Rust code* at compile
// time; the template `path()` global (`onrush_view::templating`) verifies one
// built *in a template* at render time. Neither catches a path written as a
// **plain string literal** in a template's `href`/`action`/`hx-*` attribute —
// the common case for a link that needs no dynamic segment at all
// (`<a href="/about">`). [`lint_templates`] is that third leg: a static scan
// over a templates directory that extracts every such literal-ish candidate and
// checks it against [`onrush_view::path::table`], the same declared-route table
// `path()` resolves against. It's deliberately *not* a template-engine parse —
// minijinja has no API for "list every attribute value in this template without
// rendering it" — just line-oriented text scanning, the same posture
// `onrush-test`'s CSRF-token scraper takes for the inverse problem (reading
// rendered HTML instead of template source).

/// One template-linting finding: a static path-ish candidate in `file` at
/// `line` that doesn't match any pattern in [`onrush_view::path::table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The template file the candidate was found in.
    pub file: std::path::PathBuf,
    /// 1-indexed line number within `file`.
    pub line: usize,
    /// The candidate path text, as written in the template (before `{{ … }}`
    /// hole normalization) — e.g. `"/postz"` or `"/posts/{{ p.id }}/ed"`.
    pub candidate: String,
    /// Why it was flagged, e.g. `"no route matches \"/postz\""`.
    pub reason: String,
}

/// Attribute names [`lint_templates`] extracts a candidate path from: the plain
/// navigation/form attributes plus every htmx verb attribute (htmx 4 spells
/// them `hx-get`/`hx-post`/…, matching `onrush-view`'s own `htmx` module).
const LINTED_ATTRS: &[&str] = &[
    "href",
    "action",
    "hx-get",
    "hx-post",
    "hx-put",
    "hx-patch",
    "hx-delete",
];

/// Scan every `.html`/`.htm`/`.xml` file under `dir` (recursively) for static
/// path candidates — `href="…"`/`action="…"`/`hx-get="…"` (and the other htmx
/// verbs, either quote style)/`path("…")`/`path('…')` — and report each one
/// that doesn't match a declared route in [`onrush_view::path::table`]. This
/// is what `routes --check-templates` (below) and `onrush-test`'s
/// `assert_templates_link_to_known_paths` both call.
///
/// A candidate value has any trailing query string or fragment cut off at the
/// first `?`/`#` before being checked (`"/posts?page=2"` is checked as
/// `"/posts"`, `"/about#team"` as `"/about"` — see
/// `strip_query_and_fragment`), and any `{{ … }}` Jinja hole normalized to
/// `{}` (`"/posts/{{ p.id }}/edit"` becomes `"/posts/{}/edit"`, then
/// [`onrush_view::path::normalize_pattern`] collapses any `{name}`-style
/// placeholder the same way) — so a template author who writes out a
/// placeholder inline is checked exactly like `path()`'s own normalized-pattern
/// argument would be. The resulting (query/fragment-stripped) candidate counts
/// as known when it matches a declared route in *either* of two shapes:
/// [`onrush_view::path::matches`] against the hole-normalized form above (a
/// pattern-shaped candidate, `href="/posts/{{ p.id }}"`), or
/// [`onrush_view::path::matches_concrete`] against the pre-normalization form
/// (a concrete candidate, `href="/posts/1"`, which `matches`' exact-string
/// comparison can never resolve on its own). A candidate is skipped entirely
/// (never even reaches the table check) when it:
///
/// - is empty, or
/// - starts with `http://`, `https://`, `//` (an absolute/protocol-relative
///   URL — outside this app's own route table by definition),
/// - starts with `#`, `mailto:`, or `tel:` (not an HTTP path at all),
/// - starts with `data:` (an inline resource, not a route),
/// - starts with `{{`, `{%`, or `?` (fully dynamic — the whole value is a
///   template expression/statement, or a query string with no path component
///   to check),
/// - **contains** `{%` anywhere, not just as a prefix (a Jinja statement
///   embedded mid-attribute, e.g. `href="/posts{% if x %}/new{% endif %}"` —
///   the value has template control flow spliced into it, so it isn't a
///   static path at all, even though it doesn't *start* with `{%`).
///
/// **An empty declared-route table skips linting entirely** (returns `[]`
/// without scanning any file), for the same reason [`onrush_view::templating`]'s
/// `path()` global treats an empty table as "unknown, don't verify" rather than
/// "everything is unknown": an app that hasn't adopted `routes!` yet would
/// otherwise get every single `href` in its templates reported as a finding,
/// which is noise, not signal.
pub fn lint_templates(dir: &std::path::Path) -> Vec<Finding> {
    // See this function's doc: no `routes!` anywhere in the app means nothing
    // to verify against, not that every candidate is wrong.
    if onrush_view::path::table().is_empty() {
        return Vec::new();
    }

    let mut files = Vec::new();
    collect_template_files(dir, &mut files);
    files.sort();

    let mut findings = Vec::new();
    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            // Unreadable (permissions, mid-write, not actually UTF-8, …) — a
            // template like that will fail to render/load long before this
            // linter's opinion matters; skip it rather than erroring the whole
            // scan over one file.
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            for (literal, args) in path_calls(line) {
                if let Some(reason) = path_call_arity_problem(&literal, &args) {
                    findings.push(Finding {
                        file: file.clone(),
                        line: idx + 1,
                        reason,
                        candidate: literal,
                    });
                }
            }
            for candidate in extract_candidates(line) {
                if skip_candidate(&candidate) {
                    continue;
                }
                // A declared route is a *path*, never a query string or
                // fragment — strip both before the table lookup so an
                // ordinary paginated/anchored link to a real route
                // (`/posts?page=2`, `/about#team`) isn't reported just
                // because it carries one. See `strip_query_and_fragment`'s
                // doc.
                let Some(path_part) = strip_query_and_fragment(&candidate) else {
                    continue;
                };
                let normalized =
                    onrush_view::path::normalize_pattern(&normalize_jinja_holes(path_part));
                // A candidate resolves against the declared table in either of
                // two shapes: `matches` recognizes a pattern-shaped candidate
                // (`href="/posts/{{ p.id }}"`, hole-normalized above) by exact
                // equality against a declared entry's own normalized form;
                // `matches_concrete` recognizes a concrete one
                // (`href="/posts/1"`) by walking it against each declared
                // pattern's segments — neither subsumes the other, so both are
                // tried.
                let known = onrush_view::path::matches(&normalized)
                    || onrush_view::path::matches_concrete(path_part);
                if !known {
                    findings.push(Finding {
                        file: file.clone(),
                        line: idx + 1,
                        reason: format!("no route matches {candidate:?}"),
                        candidate,
                    });
                } else if let Some(declared) =
                    onrush_view::path::name_mismatch(&normalize_jinja_holes(path_part))
                {
                    // Shape resolves, but a placeholder is spelled differently
                    // from the declaration — the template twin of `path!`'s
                    // compile error. A `{{ … }}` hole counts as unnamed.
                    findings.push(Finding {
                        file: file.clone(),
                        line: idx + 1,
                        reason: format!(
                            "placeholder names in {candidate:?} must match the declaration \
                             exactly; did you mean {}?",
                            declared
                                .iter()
                                .map(|d| format!("{d:?}"))
                                .collect::<Vec<_>>()
                                .join(" or ")
                        ),
                        candidate,
                    });
                }
            }
        }
    }
    findings
}

/// Non-failing style notes for `routes --check-templates`: every `path("…")` call in a
/// template whose literal is written in the **normalized** spelling (`path("/posts/{}", …)`,
/// unnamed `{}`/`{*}` placeholders) although the declared route names its placeholders
/// (`/posts/{id}`). The normalized spelling still works — the compiler cannot deprecate it
/// inside a string, which is why this is a note rather than a warning or an error — but
/// the declared spelling is checked against the table, so the note names it. Each note is a
/// [`Finding`] whose `reason` says which spelling to write; it never changes the exit code
/// and never reaches [`lint_templates`] or `assert_templates_link_to_known_paths`.
///
/// Literal `/static/` URLs in src, href and poster get an asset() reminder.
/// For route names, only `path(…)` calls are considered: an `href="/posts/{{ p.id }}"` is a URL, not a
/// placeholder spelling. An empty declared-route table yields no notes.
pub fn lint_template_notes(dir: &std::path::Path) -> Vec<Finding> {
    let table = onrush_view::path::table();
    if table.is_empty() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_template_files(dir, &mut files);
    files.sort();

    let mut notes = Vec::new();
    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            let mut urls = Vec::new();
            for attr in ["src=", "href=", "poster="] {
                find_quoted_values(line, attr, out_boundary_ok, &mut urls);
            }
            for candidate in urls
                .into_iter()
                .filter(|url| url.starts_with("/static/") && !url.contains('{'))
            {
                notes.push(Finding {
                    file: file.clone(),
                    line: idx + 1,
                    reason: format!("use asset({candidate:?}) for a content-hashed URL"),
                    candidate,
                });
            }
            let mut calls = Vec::new();
            find_quoted_values(line, "path(", ident_boundary_ok, &mut calls);
            for candidate in calls {
                if skip_candidate(&candidate) {
                    continue;
                }
                let Some(path_part) = strip_query_and_fragment(&candidate) else {
                    continue;
                };
                // Already named (or no placeholder at all): nothing to steer.
                if onrush_view::path::normalize_pattern(path_part) != path_part
                    || !path_part.contains('{')
                {
                    continue;
                }
                let mut declared: Vec<&str> = Vec::new();
                for (_, d) in &table {
                    if d != path_part
                        && onrush_view::path::normalize_pattern(d) == path_part
                        && !declared.contains(&d.as_str())
                    {
                        declared.push(d);
                    }
                }
                if declared.is_empty() {
                    continue;
                }
                notes.push(Finding {
                    file: file.clone(),
                    line: idx + 1,
                    reason: format!(
                        "note: write the declared spelling {} instead of the normalized \
                         {path_part:?} (the normalized spelling still works)",
                        declared
                            .iter()
                            .map(|d| format!("{d:?}"))
                            .collect::<Vec<_>>()
                            .join(" or ")
                    ),
                    candidate,
                });
            }
        }
    }
    notes
}

/// Recursively collect every `.html`/`.htm`/`.xml` file under `dir` into `out`.
/// A `dir` that doesn't exist (or isn't readable) simply contributes nothing —
/// [`lint_templates`]'s caller (the CLI hook, or a test) is in a better position
/// to decide whether a missing templates directory is itself worth reporting.
fn collect_template_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_template_files(&path, out);
            continue;
        }
        let is_template = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("html")
                    || ext.eq_ignore_ascii_case("htm")
                    || ext.eq_ignore_ascii_case("xml")
            });
        if is_template {
            out.push(path);
        }
    }
}

/// Every quoted candidate on one template source line: the value of any
/// [`LINTED_ATTRS`] attribute (`name="…"` **or** `name='…'` — HTML allows
/// either quote character, and so does the blog's own templates, which
/// single-quote every `path(...)` call), plus the string-literal first
/// argument of any `path("…")`/`path('…')` call. Both scans require the byte
/// immediately before the matched name not be an identifier character
/// (`[A-Za-z0-9_-]`), so `data-href="…"` is never mistaken for `href="…"` and
/// `get_path("…")` is never mistaken for a `path(...)` call — a plain
/// substring search alone would false-positive on both.
fn extract_candidates(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for attr in LINTED_ATTRS {
        let needle = format!("{attr}=");
        find_quoted_values(line, &needle, out_boundary_ok, &mut out);
    }
    find_quoted_values(line, "path(", ident_boundary_ok, &mut out);
    out
}

/// Every `path('…', args)` call on one template line whose first argument is a string literal:
/// the literal and the source text of the other arguments. A call whose `)` is not on the line
/// (it spans lines) is skipped: nothing sensible to check.
fn path_calls(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = line[from..].find("path(") {
        let at = from + rel;
        let after = at + "path(".len();
        from = after;
        if !ident_boundary_ok(line[..at].chars().next_back()) {
            continue;
        }
        let rest = line[after..].trim_start();
        let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            continue;
        };
        let Some(len) = rest[1..].find(quote) else {
            continue;
        };
        let literal = rest[1..1 + len].to_string();
        let tail = &rest[1 + len + 1..];
        // The literal must be the whole first argument: `path('/a/{id}' ~ x, ..)` builds the
        // pattern at run time, so there is nothing sensible to check.
        if !tail.trim_start().starts_with([',', ')'])
            || literal.ends_with('\\')
            || skip_candidate(&literal)
        {
            continue;
        }
        // Walk to the `)` that closes the call, skipping nested brackets and strings.
        let (mut depth, mut in_str, mut escaped) = (0usize, None::<char>, false);
        let mut end = None;
        for (i, c) in tail.char_indices() {
            match (in_str, c) {
                (Some(_), _) if escaped => escaped = false,
                (Some(_), '\\') => escaped = true,
                (Some(q), c) if c == q => in_str = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => in_str = Some(c),
                (None, '(' | '[' | '{') => depth += 1,
                (None, ')') if depth == 0 => {
                    end = Some(i);
                    break;
                }
                (None, ')' | ']' | '}') => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if let Some(end) = end {
            out.push((literal, tail[..end].to_string()));
        }
    }
    out
}

/// Split the argument text of a call at its top-level commas.
fn split_call_args(args: &str) -> Vec<&str> {
    let (mut depth, mut in_str, mut escaped) = (0usize, None::<char>, false);
    let (mut parts, mut start) = (Vec::new(), 0);
    for (i, c) in args.char_indices() {
        match (in_str, c) {
            (Some(_), _) if escaped => escaped = false,
            (Some(_), '\\') => escaped = true,
            (Some(q), c) if c == q => in_str = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => in_str = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                parts.push(&args[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&args[start..]);
    parts
        .into_iter()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect()
}

/// The template `path()` global binds each placeholder by position or by its own name, and a
/// keyword that is no placeholder name is a query parameter. Return what is wrong with the
/// arguments of one call: too many, a placeholder with no value, or one with two.
fn path_call_arity_problem(literal: &str, args: &str) -> Option<String> {
    let names = onrush_view::path::placeholder_names(literal)?;
    let mut positional = 0usize;
    let mut named: Vec<&str> = Vec::new();
    for arg in split_call_args(args) {
        let key_len = arg
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(arg.len());
        let after = arg[key_len..].trim_start();
        let is_kwarg = key_len > 0
            && after.starts_with('=')
            && !after.starts_with("==")
            && !arg.starts_with(|c: char| c.is_ascii_digit());
        if is_kwarg {
            named.push(&arg[..key_len]);
        } else {
            positional += 1;
        }
    }
    let n = names.len();
    if positional > n {
        return Some(format!(
            "path({literal:?}) takes {n} path argument(s), got {positional}"
        ));
    }
    let mut missing = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let by_name = !name.is_empty() && named.contains(&name.as_str());
        if i < positional && by_name {
            return Some(format!(
                "path({literal:?}): placeholder `{name}` has two values (by position and by name)"
            ));
        }
        if i >= positional && !by_name {
            missing.push(if name.is_empty() {
                format!("#{}", i + 1)
            } else {
                format!("`{name}`")
            });
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "path({literal:?}) takes {n} path argument(s), but {} has no value (pass it by \
             position or by its name)",
            missing.join(", ")
        )
    })
}

/// Whether the byte just before a `href="`/`hx-get="`/… match (or `None` at
/// line start) is a legitimate word boundary for an HTML attribute name —
/// rejects `data-href="` matching as `href="`.
fn out_boundary_ok(before: Option<char>) -> bool {
    !matches!(before, Some(c) if c.is_ascii_alphanumeric() || c == '-')
}

/// Whether the byte just before a `path("` match (or `None` at line start) is a
/// legitimate word boundary for a bare function call — rejects `get_path("`
/// matching as a `path(...)` call.
fn ident_boundary_ok(before: Option<char>) -> bool {
    !matches!(before, Some(c) if c.is_ascii_alphanumeric() || c == '_')
}

/// Find every non-overlapping occurrence of `needle` in `line` whose preceding
/// byte passes `boundary_ok` and which is immediately followed by a quote
/// character (`"` or `'`), and push the text up to the matching *same* quote
/// onto `out`. Quote-agnostic because both call sites need it to be: HTML
/// attribute values are legally single- or double-quoted, and so is the
/// string-literal argument of a `path(...)` call — the blog's own converted
/// templates write `path('/posts')`, not `path("/posts")`. An occurrence with
/// no closing quote of the same kind before the end of the line is dropped
/// (an unterminated value — malformed source the browser/parser would
/// mishandle too; nothing sensible to extract), as is one not immediately
/// followed by either quote character at all (`href=foo` with no quoting, or
/// `path(some_var)` — not a string literal, out of scope for this linter).
fn find_quoted_values(
    line: &str,
    needle: &str,
    boundary_ok: fn(Option<char>) -> bool,
    out: &mut Vec<String>,
) {
    let mut search_from = 0;
    while let Some(rel) = line[search_from..].find(needle) {
        let match_start = search_from + rel;
        let before = line[..match_start].chars().next_back();
        let value_start = match_start + needle.len();
        // Always advance past this occurrence of `needle`, matched or not, so
        // a rejected boundary can't loop forever re-finding the same spot.
        search_from = value_start;
        if !boundary_ok(before) {
            continue;
        }
        let Some(quote) = line[value_start..]
            .chars()
            .next()
            .filter(|c| *c == '"' || *c == '\'')
        else {
            continue;
        };
        let text_start = value_start + quote.len_utf8();
        if let Some(len) = line[text_start..].find(quote) {
            out.push(line[text_start..text_start + len].to_string());
            search_from = text_start + len + quote.len_utf8();
        }
    }
}

/// Whether `candidate` should never be checked against the route table at all
/// — see [`lint_templates`]'s doc for the full skip-prefix list. Matched on
/// the *raw* candidate, before any `{{ … }}` normalization, so a fully dynamic
/// value (`"{{ url }}"`) is recognized before normalization would otherwise
/// turn it into the indistinguishable-from-real-content `"{}"`.
///
/// The `{%` check is a `contains`, not a `starts_with` like every other
/// prefix here: a `{% if … %}`/`{% endif %}` pair can sit anywhere inside an
/// attribute value (`href="/posts{% if x %}/new{% endif %}"`), not just at
/// its front, and wherever it sits the value has template control flow
/// spliced into it — not a static path, so not this linter's business either
/// way.
fn skip_candidate(candidate: &str) -> bool {
    if candidate.is_empty() {
        return true;
    }
    if candidate.starts_with("/static/") {
        return true;
    }
    const SKIP_PREFIXES: &[&str] = &[
        "http://", "https://", "//", "#", "mailto:", "tel:", "data:", "{{", "{%", "?",
    ];
    SKIP_PREFIXES.iter().any(|p| candidate.starts_with(p)) || candidate.contains("{%")
}

/// The path portion of `candidate`, with any query string and/or fragment cut
/// off at the first `?` or `#` (whichever comes first) — `"/posts?page=2"`
/// becomes `"/posts"`, `"/about#team"` becomes `"/about"`. A declared route
/// pattern never includes either, so leaving them on would make the table
/// lookup fail for a perfectly ordinary link to a real route. Returns `None`
/// when nothing is left of the path (this never actually happens in
/// practice: a candidate starting with `?` is already dropped by
/// [`skip_candidate`] before this runs, and `extract_candidates` never
/// produces an empty string), which callers treat as "nothing to check"
/// rather than a match failure.
fn strip_query_and_fragment(candidate: &str) -> Option<&str> {
    let end = candidate.find(['?', '#']).unwrap_or(candidate.len());
    let path_part = &candidate[..end];
    (!path_part.is_empty()).then_some(path_part)
}

/// Collapse every `{{ … }}` Jinja interpolation hole in `candidate` to a bare
/// `{}` — `"/posts/{{ p.id }}/edit"` becomes `"/posts/{}/edit"` — so a template
/// author's inline value reads the same way `path()`'s own pattern argument
/// does. Run *before* [`onrush_view::path::normalize_pattern`], which then also
/// collapses any `{name}`-style placeholder the candidate might separately
/// contain. An unterminated `{{` (no matching `}}` before the line ends) keeps
/// its literal text from that point on — it will fail the table match on its
/// own merit (a `{{` this deep into a value already failed [`skip_candidate`]'s
/// whole-value check, so it's a template bug worth surfacing, not hiding).
fn normalize_jinja_holes(candidate: &str) -> String {
    let mut out = String::with_capacity(candidate.len());
    let mut rest = candidate;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        match rest[start..].find("}}") {
            Some(end) => {
                out.push_str("{}");
                rest = &rest[start + end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// The `routes` CLI hook
// ---------------------------------------------------------------------------

/// The `main()` hook that turns an onrush app binary into its own route dump tool —
/// the offline counterpart of `onrush-introspect`'s `list_routes` MCP tool.
///
/// When the process arguments (after argv0) start with `routes`, this prints the
/// route registry — an aligned human table by default, a JSON array with `--json` —
/// and returns `Some(exit_code)` for the caller to `std::process::exit` with. Any
/// other arguments return `None`: serve as usual. The `rush routes` CLI command
/// delegates to this via `cargo run --quiet -- routes`.
///
/// **Call it after the router is built.** The registry is populated *while* the
/// router is assembled (`resources::<C>()`, `JsonApi`, the MCP mounts,
/// `.observability()` each [`register`] as they wire themselves up) — called before
/// `build_app`, it would print an empty table. The scaffold's `main.rs` places it
/// between `build_app` and `serve`:
///
/// ```no_run
/// # async fn demo(app: onrush_web::Onrush, router: axum::Router<onrush_web::AppState>) -> onrush_core::Result<()> {
/// // let (app, router) = my_app::build_app(config).await?;
/// if let Some(code) = onrush_web::routes::maybe_run_cli() {
///     std::process::exit(code);
/// }
/// app.serve(router).await
/// # }
/// ```
///
/// **Known limitation:** hand-registered `.route(...)` handlers aren't in the
/// registry (axum doesn't expose its routing table), so they won't appear unless the
/// app registers them itself — one line per route:
///
/// ```no_run
/// onrush_web::routes::register("GET", "/about", "app", "About page");
/// ```
///
/// A route declared through `onrush_macros::routes!` never hits this limitation —
/// its generated `routes()` fn makes exactly this call on your behalf for every
/// hand-written entry.
pub fn maybe_run_cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_cli(&args)
}

/// [`maybe_run_cli`]'s dispatch, split out so it's unit-testable without touching
/// the process arguments. `None` when the arguments aren't a `routes` invocation.
fn run_cli(args: &[String]) -> Option<i32> {
    if args.first().map(String::as_str) != Some("routes") {
        return None;
    }
    match args.get(1).map(String::as_str) {
        None => {
            print!("{}", render_table(&all()));
            Some(0)
        }
        Some("--json") if args.len() == 2 => {
            println!("{}", render_json(&all()));
            Some(0)
        }
        Some("--check-templates") if args.len() <= 3 => {
            // No DIR argument: fall back to the app's configured templates dir
            // (`templating::configure_dir`/`templating::templates_dir`), and
            // if that was never called either, the scaffold's conventional
            // `templates`.
            let dir = args
                .get(2)
                .map(std::path::PathBuf::from)
                .or_else(onrush_view::templating::templates_dir)
                .unwrap_or_else(|| std::path::PathBuf::from("templates"));
            Some(run_check_templates(&dir))
        }
        _ => {
            eprintln!(
                "usage: <app> routes [--json]\n       <app> routes --check-templates [DIR]\n  \
                 print the routes onrush generated for this app (table by default, JSON \
                 array with --json), or lint templates/**'s static links against the \
                 declared-route table (DIR defaults to the app's configured templates \
                 directory, else \"templates\")"
            );
            Some(2)
        }
    }
}

/// What `routes --check-templates` would print, and with which exit code —
/// [`check_templates_report`]'s return value.
///
/// Split from the printing so a test can assert on the *message*, not just the
/// code: the empty-table case and the genuinely-clean case both exit `0`, and
/// the whole point of that branch is that they must not say the same thing. A
/// test that only asserted the exit code would pass with the distinction
/// removed.
struct CheckTemplatesReport {
    stdout: String,
    stderr: String,
    code: i32,
}

/// The pure half of `routes --check-templates [DIR]`: turn a directory, whether
/// the declared-route table was empty, and the findings into the exact output
/// and exit code — `0` clean (or nothing to check), `1` with findings.
fn check_templates_report(
    dir: &std::path::Path,
    table_empty: bool,
    findings: &[Finding],
) -> CheckTemplatesReport {
    // `lint_templates` intentionally treats an empty declared-route table as
    // "nothing to verify against" (see its doc) rather than reporting every
    // link in the app — but that means this check must say so out loud
    // instead of printing the same message it prints when the table *is*
    // populated and everything actually checked out clean. Silently
    // reporting "no unresolved links found" here would be indistinguishable
    // from a real clean bill of health, so a forgotten `routes()` call (or
    // `maybe_run_cli()` wired before `build_app` populates the table) would
    // pass this check forever. See `render_table`'s analogous hint for the
    // same "ran before the registry was populated" mistake.
    if table_empty {
        return CheckTemplatesReport {
            stdout: format!(
                "routes --check-templates: the declared-route table is empty — nothing was \
                 verified under {}. Did `routes()` (generated by `onrush::routes! {{ ... }}`) \
                 run before this? `routes::maybe_run_cli()` must run after `build_app`.\n",
                dir.display()
            ),
            stderr: String::new(),
            code: 0,
        };
    }
    if findings.is_empty() {
        return CheckTemplatesReport {
            stdout: format!(
                "routes --check-templates: no unresolved links found under {}\n",
                dir.display()
            ),
            stderr: String::new(),
            code: 0,
        };
    }
    let mut stdout = String::new();
    for f in findings {
        stdout.push_str(&format!(
            "{}:{}: {:?} — {}\n",
            f.file.display(),
            f.line,
            f.candidate,
            f.reason
        ));
    }
    CheckTemplatesReport {
        stdout,
        stderr: format!(
            "routes --check-templates: {} unresolved link(s) under {}\n",
            findings.len(),
            dir.display()
        ),
        code: 1,
    }
}

/// One `file:line: "candidate" — note: …` line per note (empty string when there are none).
fn render_notes(notes: &[Finding]) -> String {
    notes
        .iter()
        .map(|n| {
            format!(
                "{}:{}: {:?} — {}\n",
                n.file.display(),
                n.line,
                n.candidate,
                n.reason
            )
        })
        .collect()
}

/// `routes --check-templates [DIR]`'s body: run [`lint_templates`] over `dir`,
/// print every finding (`file:line: "candidate" — reason`), and return the exit
/// code — `0` clean, `1` with findings. Split out from [`run_cli`] so the
/// printing/exit-code contract is unit-testable without an app binary; the
/// message itself comes from [`check_templates_report`], which is pure.
fn run_check_templates(dir: &std::path::Path) -> i32 {
    let table_empty = onrush_view::path::table().is_empty();
    let findings = if table_empty {
        Vec::new()
    } else {
        lint_templates(dir)
    };
    let report = check_templates_report(dir, table_empty, &findings);
    if !report.stdout.is_empty() {
        print!("{}", report.stdout);
    }
    // Style notes never change the exit code (see `lint_template_notes`).
    print!("{}", render_notes(&lint_template_notes(dir)));
    if !report.stderr.is_empty() {
        eprint!("{}", report.stderr);
    }
    report.code
}

/// Render `entries` as an aligned human table (METHOD, PATH, SOURCE, DESCRIPTION).
fn render_table(entries: &[RouteEntry]) -> String {
    if entries.is_empty() {
        return "no routes registered — the registry is populated while the router is \
                built, so `routes::maybe_run_cli()` must run after `build_app`\n"
            .to_string();
    }
    let headers = ["METHOD", "PATH", "SOURCE", "DESCRIPTION"];
    let rows: Vec<[&str; 4]> = entries
        .iter()
        .map(|e| {
            [
                e.method.as_str(),
                e.path.as_str(),
                e.source,
                e.note.as_str(),
            ]
        })
        .collect();
    // Column widths from the widest cell (headers included); the last column is
    // never padded, so lines don't carry trailing spaces.
    let mut widths = headers.map(str::len);
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.len());
        }
    }
    let mut out = String::new();
    for row in std::iter::once(&headers).chain(rows.iter()) {
        let line = row
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                if i + 1 == row.len() {
                    cell.to_string()
                } else {
                    format!("{cell:<width$}", width = widths[i])
                }
            })
            .collect::<Vec<_>>()
            .join("  ");
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Render `entries` as a pretty-printed JSON array of
/// `{method, path, source, note}` objects.
fn render_json(entries: &[RouteEntry]) -> String {
    serde_json::to_string_pretty(entries).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_and_dedupes() {
        register(
            "GET",
            "/widgets/_unique_test",
            "controller",
            "Widgets#index",
        );
        register(
            "GET",
            "/widgets/_unique_test",
            "controller",
            "Widgets#index",
        );
        let hits = all()
            .into_iter()
            .filter(|e| e.path == "/widgets/_unique_test")
            .count();
        assert_eq!(hits, 1);
    }

    /// A small fixed registry for the rendering tests (the process-global one is
    /// shared across tests, so renderings of it wouldn't be deterministic).
    fn sample_entries() -> Vec<RouteEntry> {
        vec![
            RouteEntry {
                method: "GET".into(),
                path: "/posts".into(),
                source: "controller",
                note: "Posts#index".into(),
            },
            RouteEntry {
                method: "POST".into(),
                path: "/posts".into(),
                source: "controller",
                note: "Posts#create".into(),
            },
            RouteEntry {
                method: "GET".into(),
                path: "/health".into(),
                source: "observability",
                note: "liveness probe".into(),
            },
        ]
    }

    #[test]
    fn table_is_aligned_with_headers() {
        let table = render_table(&sample_entries());
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4); // header + 3 routes
        assert_eq!(lines[0], "METHOD  PATH     SOURCE         DESCRIPTION");
        // Columns line up: every PATH cell starts where the header's does.
        let path_col = lines[0].find("PATH").unwrap();
        assert_eq!(lines[1].find("/posts").unwrap(), path_col);
        assert_eq!(lines[3].find("/health").unwrap(), path_col);
        // No trailing padding on the last column.
        assert!(table.lines().all(|l| l == l.trim_end()));
        assert!(table.contains("Posts#create"));
    }

    #[test]
    fn empty_table_explains_the_ordering_requirement() {
        let msg = render_table(&[]);
        assert!(msg.contains("after `build_app`"), "got: {msg}");
    }

    #[test]
    fn json_rendering_is_a_valid_array_of_route_objects() {
        let json = render_json(&sample_entries());
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = parsed.as_array().expect("a JSON array");
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["method"], "GET");
        assert_eq!(arr[0]["path"], "/posts");
        assert_eq!(arr[0]["source"], "controller");
        assert_eq!(arr[0]["note"], "Posts#index");
    }

    #[test]
    fn cli_dispatch() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Not a `routes` invocation at all → None (the app serves as usual).
        assert_eq!(run_cli(&s(&[])), None);
        assert_eq!(run_cli(&s(&["serve"])), None);
        assert_eq!(run_cli(&s(&["db", "migrate"])), None);
        // `routes` and `routes --json` print (against the seeded global registry —
        // `registers_and_dedupes` and real mounts feed it) and succeed.
        register("GET", "/cli_dispatch_test", "controller", "Cli#test");
        assert_eq!(run_cli(&s(&["routes"])), Some(0));
        assert_eq!(run_cli(&s(&["routes", "--json"])), Some(0));
        // Anything else after `routes` is a usage error.
        assert_eq!(run_cli(&s(&["routes", "--yaml"])), Some(2));
        assert_eq!(run_cli(&s(&["routes", "--json", "extra"])), Some(2));
    }

    #[test]
    fn cli_dispatch_check_templates() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // No "templates" dir exists relative to the test binary's cwd, so this
        // finds nothing to scan and exits clean — regardless of the (shared,
        // untouched-by-this-test) declared-route table's state.
        assert_eq!(
            run_cli(&s(&["routes", "--check-templates"])),
            Some(0),
            "a missing templates dir must not be an error — nothing to scan"
        );
        assert_eq!(
            run_cli(&s(&[
                "routes",
                "--check-templates",
                "/definitely/not/a/real/dir"
            ])),
            Some(0)
        );
        // A stray extra argument after DIR is a usage error, same as `--json`.
        assert_eq!(
            run_cli(&s(&["routes", "--check-templates", "templates", "extra"])),
            Some(2)
        );
    }

    // --- the template linter ------------------------------------------------------
    //
    // Every test below reads/writes the process-global declared-route table
    // (`onrush_view::path::set_table`) — shared with `onrush-view`'s own tests,
    // but *that* crate's tests run in a wholly separate `cargo test -p
    // onrush-view` process, so the only real race is between these tests
    // themselves (`#[test]` fns run concurrently within one binary by
    // default). Each one holds this lock for its entire body.
    fn lint_test_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    /// A fresh, empty scratch directory for one test's template fixtures, removed when the
    /// test ends.
    fn fixture_dir(tag: &str) -> onrush_test::ScratchDir {
        onrush_test::ScratchDir::create(&format!("lint-{tag}")).unwrap()
    }

    #[test]
    fn asset_notes_do_not_report_public_files_as_missing_routes() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/")]);
        let dir = fixture_dir("assets");
        std::fs::write(dir.join("home.html"),r#"<link href="/static/style.css"><img src="{{ asset('/static/photo.png') }}"><script src='/static/boot.js'></script>"#).unwrap();
        assert!(lint_templates(&dir).is_empty());
        let notes = lint_template_notes(&dir);
        assert_eq!(notes.len(), 2);
        assert!(notes.iter().all(|n| n.reason.contains("asset(")));
    }

    #[test]
    fn lint_templates_flags_unmatched_links_and_skips_everything_it_should() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[
            ("GET", "/posts"),
            ("POST", "/posts"),
            ("GET", "/posts/{id}"),
            ("GET", "/posts/{id}/edit"),
            ("GET", "/uploads/{*key}"),
        ]);

        let dir = fixture_dir("skip-rules");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "<a href=\"/posts\">index</a>\n",                        // 1: good
                "<a href=\"/posts/{{ p.id }}\">show</a>\n",              // 2: good (hole)
                "<a href=\"/postz\">BAD</a>\n",                          // 3: BAD
                "<a href=\"https://example.com/x\">skip absolute</a>\n", // 4: skip
                "<a href=\"//cdn.example.com/x\">skip proto-relative</a>\n", // 5: skip
                "<a href=\"#top\">skip fragment</a>\n",                  // 6: skip
                "<a href=\"mailto:a@b.com\">skip mailto</a>\n",          // 7: skip
                "<a href=\"tel:+123\">skip tel</a>\n",                   // 8: skip
                "<a href=\"data:image/png;base64,AA\">skip data</a>\n",  // 9: skip
                "<a href=\"{{ dynamic_url }}\">skip fully dynamic</a>\n", // 10: skip
                "<a href=\"?sort=asc\">skip query-only</a>\n",           // 11: skip
                "<form action=\"/posts\" method=\"post\"></form>\n",     // 12: good
                "<button hx-get=\"/posts/{{ p.id }}/edit\">edit</button>\n", // 13: good (hole)
                "<button hx-delete=\"/postz/{{ p.id }}\">BAD</button>\n", // 14: BAD
                "{{ path(\"/posts/{}\", p.id) }}\n",                     // 15: good
                "{{ path(\"/nope/{}\", p.id) }}\n",                      // 16: BAD
                "<div data-href=\"/postz\">not a real href attr</div>\n", // 17: skip (boundary)
                "<script>var x = get_path(\"/postz3\");</script>\n",     // 18: skip (boundary)
                "<a href=\"/posts/1\">show concrete</a>\n", // 19: good (concrete, matches_concrete)
                "<a href=\"/uploads/covers/1.png\">cover</a>\n", // 20: good (concrete wildcard, matches_concrete)
                "<a href=\"/posts/1/2\">BAD concrete near-miss</a>\n", // 21: BAD (extra segment past a named placeholder)
                "<a href=\"/posts{% if x %}/new{% endif %}\">skip mid-attr statement</a>\n", // 22: skip (contains `{%`, not just prefixed by it)
            ),
        )
        .unwrap();

        let mut findings = lint_templates(&dir);
        findings.sort_by_key(|f| f.line);

        let lines: Vec<usize> = findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, vec![3, 14, 16, 21], "findings: {findings:?}");
        assert_eq!(findings[0].candidate, "/postz");
        assert_eq!(findings[1].candidate, "/postz/{{ p.id }}");
        assert_eq!(findings[2].candidate, "/nope/{}");
        assert_eq!(findings[3].candidate, "/posts/1/2");
        assert!(
            findings
                .iter()
                .all(|f| f.reason.contains("no route matches"))
        );
        assert!(findings.iter().all(|f| f.file == dir.join("page.html")));
    }

    /// Regression coverage for the linter being blind to single-quoted
    /// attribute values and `path('…')` calls — the blog's own converted
    /// templates single-quote every `path(...)` call, so this is the exact
    /// idiom `templates_link_only_to_declared_routes` (examples/blog) needs
    /// to actually exercise.
    #[test]
    fn lint_templates_sees_single_quoted_attrs_and_path_calls() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/posts"), ("GET", "/posts/{id}")]);

        let dir = fixture_dir("single-quote");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "<a href='/posts'>index</a>\n",                 // 1: good
                "<a href='/postz'>BAD</a>\n",                   // 2: BAD
                "<a href=\"{{ path('/posts') }}\">index</a>\n", // 3: good (path call)
                "<a href=\"{{ path('/nope') }}\">BAD</a>\n",    // 4: BAD (path call)
                "<a data-href='/postz'>skip (boundary)</a>\n",  // 5: skip
            ),
        )
        .unwrap();

        let mut findings = lint_templates(&dir);
        findings.sort_by_key(|f| f.line);

        let lines: Vec<usize> = findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, vec![2, 4], "findings: {findings:?}");
        assert_eq!(findings[0].candidate, "/postz");
        assert_eq!(findings[1].candidate, "/nope");
    }

    /// A `path("...")` pattern whose placeholder names differ from the
    /// declaration is flagged; the declared and normalized spellings, and an
    /// `href` with a `{{ … }}` hole, are not.
    #[test]
    fn lint_templates_flags_misnamed_placeholders() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/posts/{id}")]);

        let dir = fixture_dir("misnamed");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "<a href=\"{{ path('/posts/{id}', p.id) }}\">declared</a>\n", // 1: good
                "<a href=\"{{ path('/posts/{}', p.id) }}\">normalized</a>\n", // 2: good
                "<a href=\"{{ path('/posts/{post}', p.id) }}\">BAD</a>\n",    // 3: BAD
                "<a href=\"/posts/{{ p.id }}\">hole</a>\n",                   // 4: good
            ),
        )
        .unwrap();

        let findings = lint_templates(&dir);
        let lines: Vec<usize> = findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, vec![3], "findings: {findings:?}");
        assert!(
            findings[0].reason.contains("/posts/{id}"),
            "{}",
            findings[0].reason
        );
    }

    /// The arguments of a template `path()` call: one value for each placeholder, by position
    /// or by name. A keyword that is no placeholder name is a query parameter.
    #[test]
    fn lint_templates_checks_the_arguments_of_path_calls() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[
            ("POST", "/orders/{order_id}/lines/{id}/remove"),
            ("GET", "/posts/{id}"),
        ]);
        let dir = fixture_dir("path_args");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "{{ path('/orders/{order_id}/lines/{id}/remove', o.id, l.id) }}\n", // 1: good
                "{{ path('/orders/{order_id}/lines/{id}/remove', order_id=o.id, id=l.id) }}\n", // 2: good
                "{{ path('/orders/{order_id}/lines/{id}/remove', o.id, id=l.id) }}\n", // 3: good
                "{{ path('/orders/{order_id}/lines/{id}/remove') }}\n", // 4: BAD none
                "{{ path('/orders/{order_id}/lines/{id}/remove', o.id) }}\n", // 5: BAD one
                "{{ path('/orders/{order_id}/lines/{id}/remove', order=o.id, id=l.id) }}\n", // 6: BAD typo
                "{{ path('/posts/{id}', p.id, q=f(1, 2), page=3) }}\n", // 7: good, query kwargs
                "{{ path('/posts/{id}', p.id, id=3) }}\n",              // 8: BAD twice
                "{{ path('/posts/{id}', 1, 2) }}\n",                    // 9: BAD too many
            ),
        )
        .unwrap();
        let findings = lint_templates(&dir);
        let lines: Vec<usize> = findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, vec![4, 5, 6, 8, 9], "findings: {findings:?}");
        assert!(
            findings[2].reason.contains("`order_id`"),
            "{}",
            findings[2].reason
        );
    }

    /// The argument check of `path()` calls reports nothing it cannot judge: a pattern built
    /// with `~` or `if`, a string with an escaped quote or a comma, a nested call, a dict or a
    /// list, `==` and a filter. A call that spans lines is not checked.
    #[test]
    fn lint_templates_path_arguments_have_no_false_positives() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/posts/{id}"), ("GET", "/posts")]);
        let dir = fixture_dir("path_args_fp");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "{{ path('/posts/{id}' ~ suffix, p.id) }}\n",
                "{{ path('/posts/{id}' if a else '/posts', p.id) }}\n",
                "{{ path('/posts/{id}', p.id, q='a\\'b, c\\'d') }}\n",
                "{{ path(\"/posts/{id}\", p.id, q=\"x\\\", y\") }}\n",
                "{{ path('/posts/{id}', f(p.id, 2)) }}\n",
                "{{ path('/posts/{id}', {'a': 1, 'b': 2}[k]) }}\n",
                "{{ path('/posts/{id}', [1, 2][0]) }}\n",
                "{{ path('/posts/{id}', a == b) }}\n",
                "{{ path('/posts/{id}', p.id | default(1, true)) }}\n",
                "{{ path('/posts', page=x == 1) }}\n",
                "{{ path('/posts/{id}',\n  p.id) }}\n",
            ),
        )
        .unwrap();
        let findings = lint_templates(&dir);
        assert!(findings.is_empty(), "findings: {findings:?}");
    }

    /// Regression coverage for the false-positive on an otherwise-declared
    /// route carrying a query string or fragment.
    #[test]
    fn lint_templates_strips_query_strings_and_fragments_before_matching() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/posts"), ("GET", "/about")]);

        let dir = fixture_dir("query-fragment");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "<a href=\"/posts?page=2\">next</a>\n", // 1: good — declared, plus a query
                "<a href=\"/about#team\">about</a>\n",  // 2: good — declared, plus a fragment
                "<a href=\"/nope?page=2\">BAD</a>\n",   // 3: BAD — the path part isn't declared
                "<a href=\"/nope#top\">BAD</a>\n",      // 4: BAD — same, via a fragment
            ),
        )
        .unwrap();

        let mut findings = lint_templates(&dir);
        findings.sort_by_key(|f| f.line);

        let lines: Vec<usize> = findings.iter().map(|f| f.line).collect();
        assert_eq!(lines, vec![3, 4], "findings: {findings:?}");
        // The *full* candidate (query/fragment included) is what gets reported,
        // even though only the path portion drove the match.
        assert_eq!(findings[0].candidate, "/nope?page=2");
        assert_eq!(findings[1].candidate, "/nope#top");
    }

    #[test]
    fn lint_templates_recurses_and_only_looks_at_template_extensions() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/about")]);

        let dir = fixture_dir("recurse");
        std::fs::create_dir_all(dir.join("partials")).unwrap();
        std::fs::write(
            dir.join("partials/nav.htm"),
            "<a href=\"/nowhere\">bad, but nested</a>",
        )
        .unwrap();
        // A non-template file with href-shaped text must never be scanned.
        std::fs::write(
            dir.join("notes.txt"),
            "<a href=\"/also-nowhere\">not a template</a>",
        )
        .unwrap();

        let findings = lint_templates(&dir);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].file, dir.join("partials/nav.htm"));
        assert_eq!(findings[0].candidate, "/nowhere");
    }

    #[test]
    fn lint_templates_empty_table_skips_verification_entirely() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[]);

        let dir = fixture_dir("empty-table");
        std::fs::write(
            dir.join("page.html"),
            "<a href=\"/whatever-nobody-declared\">x</a>",
        )
        .unwrap();

        assert_eq!(
            lint_templates(&dir),
            Vec::new(),
            "an app with no `routes!` anywhere has nothing to verify against"
        );
    }

    /// The normalized `{}` spelling inside a template `path(...)` call gets a non-failing note
    /// naming the declared spelling; declared, plain and href uses get none.
    #[test]
    fn template_notes_steer_normalized_path_calls_to_the_declared_spelling() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[
            ("GET", "/posts/{id}"),
            ("GET", "/about"),
            ("GET", "/files/{*rest}"),
        ]);
        let dir = fixture_dir("notes");
        std::fs::write(
            dir.join("page.html"),
            concat!(
                "<a href=\"{{ path('/posts/{}', p.id) }}\">normalized</a>\n", // 1: note
                "<a href=\"{{ path('/posts/{id}', p.id) }}\">declared</a>\n", // 2: none
                "<a href=\"{{ path('/about') }}\">plain</a>\n",               // 3: none
                "<a href=\"/posts/{{ p.id }}\">href</a>\n",                   // 4: none
                "<a href=\"{{ path('/files/{*}', 'a') }}\">wild</a>\n",       // 5: note
            ),
        )
        .unwrap();

        let notes = lint_template_notes(&dir);
        let lines: Vec<usize> = notes.iter().map(|n| n.line).collect();
        assert_eq!(lines, vec![1, 5], "notes: {notes:?}");
        assert!(notes[0].reason.starts_with("note:"), "{}", notes[0].reason);
        assert!(
            notes[0].reason.contains("\"/posts/{id}\""),
            "{}",
            notes[0].reason
        );
        assert!(
            notes[1].reason.contains("\"/files/{*rest}\""),
            "{}",
            notes[1].reason
        );
        // Notes are not findings: the failing linter stays clean and the exit code is 0.
        assert!(lint_templates(&dir).is_empty());
        assert_eq!(run_check_templates(&dir), 0);
        assert!(render_notes(&notes).contains("page.html:1:"));
    }

    #[test]
    fn run_check_templates_exit_code_follows_finding_count() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[("GET", "/about")]);

        let clean = fixture_dir("check-clean");
        std::fs::write(clean.join("page.html"), "<a href=\"/about\">x</a>").unwrap();
        assert_eq!(run_check_templates(&clean), 0);

        let dirty = fixture_dir("check-dirty");
        std::fs::write(dirty.join("page.html"), "<a href=\"/nope\">x</a>").unwrap();
        assert_eq!(run_check_templates(&dirty), 1);
    }

    /// `run_check_templates` must not report a clean bill of health when
    /// nothing was actually checked (the declared-route table is empty,
    /// exactly the "forgot to call `routes()` first" mistake this test
    /// exists to guard). The exit code stays `0` (an unadopted app must not
    /// fail this check), but the printed message must not be the same "no
    /// unresolved links found" success message a real clean scan prints —
    /// see the doc comment inline in `run_check_templates` for why that
    /// distinction matters.
    #[test]
    fn run_check_templates_empty_table_does_not_claim_a_clean_scan() {
        let _guard = lint_test_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        onrush_view::path::set_table(&[]);

        // Deliberately dirty content: if this were mistaken for "checked and
        // clean" rather than "not checked", a real broken link would slip
        // through silently — which is exactly the bug being guarded against.
        let dir = fixture_dir("check-empty-table");
        std::fs::write(
            dir.join("page.html"),
            "<a href=\"/definitely-not-declared\">x</a>",
        )
        .unwrap();

        // Assert on the *message*, not just the code: both this branch and a
        // genuinely clean scan exit 0, so an exit-code-only assertion would
        // still pass with the distinction deleted.
        let report = check_templates_report(&dir, true, &[]);
        assert_eq!(report.code, 0);
        assert!(
            report.stdout.contains("the declared-route table is empty"),
            "empty-table scan must say nothing was verified, got: {}",
            report.stdout
        );
        assert!(
            !report.stdout.contains("no unresolved links found"),
            "empty-table scan must not print the clean-scan message, got: {}",
            report.stdout
        );
        // And the wired-up path agrees with the pure one.
        assert_eq!(run_check_templates(&dir), 0);
    }

    /// The counterpart to the test above: with a populated table, a clean tree
    /// prints the clean-scan message (and *not* the empty-table one), and a
    /// dirty tree exits 1 listing every finding.
    #[test]
    fn check_templates_report_distinguishes_clean_from_dirty() {
        let clean = check_templates_report(std::path::Path::new("templates"), false, &[]);
        assert_eq!(clean.code, 0);
        assert!(clean.stdout.contains("no unresolved links found"));
        assert!(!clean.stdout.contains("the declared-route table is empty"));

        let dirty = check_templates_report(
            std::path::Path::new("templates"),
            false,
            &[Finding {
                file: std::path::PathBuf::from("templates/page.html"),
                line: 3,
                candidate: "/definitely-not-declared".to_string(),
                reason: "no route matches \"/definitely-not-declared\"".to_string(),
            }],
        );
        assert_eq!(dirty.code, 1);
        assert!(dirty.stdout.contains("templates/page.html:3"));
        assert!(dirty.stderr.contains("1 unresolved link(s)"));
    }
}
