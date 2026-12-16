//! Forms where the easy path is the safe path.
//!
//! [`Form`] wraps your inputs in a `<form>` that always carries a CSRF token and
//! transparently supports `PUT`/`PATCH`/`DELETE` via a hidden `_method` field (the
//! convention the rush router understands). [`Field`] renders a label, the input,
//! and any validation errors for that attribute — so showing a user *why* their
//! submission bounced is one method call, not a forgotten afterthought.
//!
//! Build a form by composing pieces, never by `format!`-ing HTML strings together:
//! `.field(...)` for one labeled input, `.fieldset(...)` to group several under a
//! legend, `.html(...)` for a hand-rolled fragment (help text, a divider — anything
//! that isn't a field), and a terminal call — `.submit(label)` for the common single
//! button, or `.actions(...)` for a row with more than one — that finishes the form
//! and returns the escaped HTML as a `SafeHtml`:
//!
//! ```
//! use onrush_view::prelude::*;
//! use onrush_core::error::ValidationErrors;
//!
//! let mut errors = ValidationErrors::new();
//! errors.add("title", "can't be blank");
//!
//! let html = Form::new("/posts")
//!     .method("post")
//!     .csrf("tok123")
//!     .field(Field::text("title").label("Title").errors(errors.get("title")))
//!     .submit("Save");
//!
//! assert!(html.contains("name=\"_csrf_token\""));
//! assert!(html.contains("can't be blank")); // the field's error is rendered inline
//! ```

use crate::SafeHtml;
use crate::escape_html as esc;
use onrush_core::error::ValidationErrors;
use serde::{Serialize, Serializer};

/// ` name="escaped-value"` for an optional attribute, or empty when `None`.
fn attr(name: &str, value: Option<&str>) -> String {
    match value {
        Some(v) => format!(r#" {name}="{}""#, esc(v)),
        None => String::new(),
    }
}

/// The name of the hidden CSRF token field. The web layer reads the same constant.
pub const CSRF_FIELD: &str = "_csrf_token";
/// The name of the hidden method-override field.
pub const METHOD_FIELD: &str = "_method";

/// A `<form>` builder that bakes in CSRF protection and method override.
///
/// Compose the body with [`field`](Self::field), [`fieldset`](Self::fieldset), and
/// [`html`](Self::html) (any order, repeatable), then finish with
/// [`submit`](Self::submit) or [`actions`](Self::actions) — both consume the
/// builder and return the finished, escaped `<form>` HTML as a `SafeHtml`. A form
/// with no submit button of its own (e.g. one driven entirely by `rush-click`
/// elsewhere on the page) finishes with [`finish`](Self::finish) instead.
pub struct Form {
    action: String,
    method: String,
    csrf_token: Option<String>,
    own_origin: Option<String>,
    multipart: bool,
    parts: Vec<Part>,
    htmx: bool,
    hx_target: Option<String>,
    hx_swap: Option<String>,
    /// Label of the submit button appended when no terminal call added a closing row
    /// (set by `conn.form_for`; a plain `Form` has none).
    default_submit: Option<String>,
    /// Validation errors to show: per field on every [`Field`] added with
    /// [`field`](Form::field) (in a fieldset too), `_base` and the messages of fields the
    /// form does not show as a list above the fields.
    errors: Option<ValidationErrors>,
    /// Display names for the error list above the fields (see [`field_title`](Form::field_title)).
    titles: Vec<(String, String)>,
}

/// One piece of a form body. A `Field` stays a value until the form renders, so
/// [`Form::errors`] can reach it; everything else is already finished markup.
enum Part {
    Field(Box<Field>),
    Fieldset(Fieldset),
    Html(String),
}

impl Part {
    /// Every field in this part that shows its own errors (a hidden input shows none).
    fn shown_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Part::Field(field) if field.kind != FieldKind::Hidden => out.push(&field.name),
            Part::Fieldset(set) => set.parts.iter().for_each(|p| p.shown_fields(out)),
            Part::Field(_) | Part::Html(_) => {}
        }
    }

    fn render_into(&self, body: &mut String, errors: Option<&ValidationErrors>) {
        match self {
            Part::Html(html) => body.push_str(html),
            Part::Fieldset(set) => body.push_str(&set.render(errors)),
            Part::Field(field) => match errors.and_then(|e| e.get(&field.name)) {
                Some(extra) if !extra.is_empty() => {
                    let mut merged = field.errors.clone();
                    for m in extra {
                        if !merged.contains(m) {
                            merged.push(m.clone());
                        }
                    }
                    body.push_str(&field.render_with_errors(&merged));
                }
                _ => body.push_str(&field.render()),
            },
        }
    }
}

impl Form {
    /// Start a form posting to `action`. Defaults to the `POST` method.
    ///
    /// `action` goes through [`sanitize_url`](crate::url::sanitize_url) when the form renders: a
    /// `javascript:`/`data:`/unknown scheme becomes `#` (with a `tracing::warn!`), the same
    /// policy as Phoenix.HTML's link helpers.
    pub fn new(action: impl Into<String>) -> Self {
        Form {
            action: action.into(),
            method: "post".into(),
            csrf_token: None,
            own_origin: None,
            multipart: false,
            parts: Vec::new(),
            htmx: false,
            hx_target: None,
            hx_swap: None,
            default_submit: None,
            errors: None,
            titles: Vec::new(),
        }
    }

    /// Submit this form through htmx instead of a full-page browser navigation.
    ///
    /// Emits `hx-get`/`hx-post` alongside the ordinary `action`/`method`, so the
    /// form still works — as a normal submission — if htmx hasn't loaded.
    ///
    /// **What the server sees is unchanged.** A `delete` form still submits as a
    /// `POST` carrying the `_method` override field, exactly as it does without
    /// htmx, rather than issuing a native `DELETE`: only the transport moves to
    /// htmx, so nothing about routing, CSRF, or `_method` dispatch has to behave
    /// differently on the htmx path.
    ///
    /// ```
    /// use onrush_view::prelude::*;
    ///
    /// let html = Form::new("/posts")
    ///     .hx()
    ///     .hx_target("#posts")
    ///     .hx_swap("afterbegin")
    ///     .field(Field::text("title"))
    ///     .submit("Save");
    /// assert!(html.contains(r#"hx-post="/posts""#));
    /// assert!(html.contains(r##"hx-target="#posts""##));
    /// ```
    pub fn hx(mut self) -> Self {
        self.htmx = true;
        self
    }

    /// Where htmx should swap this form's response (`hx-target`), as a CSS
    /// selector. Implies [`hx`](Self::hx) — a target is meaningless on a form
    /// that isn't submitted by htmx.
    pub fn hx_target(mut self, selector: impl Into<String>) -> Self {
        self.hx_target = Some(selector.into());
        self.htmx = true;
        self
    }

    /// How htmx should swap this form's response (`hx-swap`) — any value the
    /// attribute accepts, e.g. `"outerHTML"` or `"afterbegin"`. Implies
    /// [`hx`](Self::hx).
    pub fn hx_swap(mut self, swap: impl Into<String>) -> Self {
        self.hx_swap = Some(swap.into());
        self.htmx = true;
        self
    }

    /// Set the logical HTTP method (`get`, `post`, `put`, `patch`, `delete`).
    /// Anything other than `get`/`post` is sent as `POST` with a `_method`
    /// override field, since browsers can't issue them natively.
    pub fn method(mut self, method: impl Into<String>) -> Self {
        self.method = method.into().to_lowercase();
        self
    }

    /// Attach the CSRF token to embed as a hidden field. The web layer rejects
    /// unprotected state-changing submissions, so a `POST` form wants it.
    ///
    /// The field is **left out** (the call is not an error) when the form could leak the
    /// token: a `GET` form, whose fields end up in the URL, and a form whose action is
    /// absolute (`https://…`) or protocol-relative (`//host`, `/\host`, `\\host`), which
    /// submits to another origin. Neither needs it: a `GET` is not state-changing, and
    /// another site checks its own token, never yours. An absolute action on the app's
    /// **own** origin keeps the token when the form knows that origin
    /// ([`own_origin`](Self::own_origin); `conn.form(..)` sets it from `RUSH_HOST`).
    pub fn csrf(mut self, token: impl Into<String>) -> Self {
        self.csrf_token = Some(token.into());
        self
    }

    /// The app's own origin (`https://myapp.example`, the configured `RUSH_HOST`), so an
    /// absolute action at exactly that scheme, host and port keeps the CSRF token. Without
    /// it, any absolute action counts as another origin and the token is left out.
    /// `conn.form(..)` sets this for you.
    pub fn own_origin(mut self, origin: impl Into<String>) -> Self {
        self.own_origin = Some(origin.into());
        self
    }

    /// Use `multipart/form-data` encoding — **required** for a form containing a file
    /// input ([`Field::file`]), without which the browser submits only the file's
    /// *name*, never its contents. Call this whenever the form has an upload.
    pub fn multipart(mut self, yes: bool) -> Self {
        self.multipart = yes;
        self
    }

    /// Add one field — its label, input, and any validation errors — to the form
    /// body, in the order called.
    ///
    /// ```
    /// use onrush_view::prelude::*;
    ///
    /// let html = Form::new("/posts")
    ///     .field(Field::text("title"))
    ///     .field(Field::textarea("body"))
    ///     .submit("Save");
    /// assert!(html.contains(r#"name="title""#) && html.contains(r#"name="body""#));
    /// ```
    pub fn field(mut self, field: Field) -> Self {
        self.parts.push(Part::Field(Box::new(field)));
        self
    }

    /// Show these validation errors: each message under its field (on every field added
    /// with [`field`](Self::field), inside a [`fieldset`](Self::fieldset) too, whatever order
    /// the calls come in) and the form-wide `_base` messages as a list above the fields. A
    /// message for a field the form does not show (no input of that name, or a hidden one)
    /// joins that list, prefixed with the field's humanized name, so no error is dropped. A
    /// message a field already carries from [`Field::errors`] is kept; nothing is duplicated.
    ///
    /// ```
    /// use onrush_view::prelude::*;
    /// use onrush_core::error::ValidationErrors;
    ///
    /// let mut errors = ValidationErrors::new();
    /// errors.add("title", "can't be blank");
    /// let html = Form::new("/posts").field(Field::text("title")).errors(&errors).submit("Save");
    /// assert!(html.contains("can't be blank"));
    /// ```
    pub fn errors(mut self, errors: &ValidationErrors) -> Self {
        self.errors = Some(errors.clone());
        self
    }

    /// Name the field `name` as `title` in the list of errors above the fields. Without it the
    /// list uses the humanized field name. A field that the form shows keeps its own label.
    /// `conn.form_for` sets it from `#[rush(title = "..")]`.
    pub fn field_title(mut self, name: impl Into<String>, title: impl Into<String>) -> Self {
        self.titles.push((name.into(), title.into()));
        self
    }

    /// Group fields inside a `<fieldset>`, built with a nested [`Fieldset`] — the
    /// same `.field()`/`.html()` composition, scoped under an optional
    /// [`legend`](Fieldset::legend):
    ///
    /// ```
    /// use onrush_view::prelude::*;
    ///
    /// let html = Form::new("/orders")
    ///     .fieldset(|address| {
    ///         address
    ///             .legend("Shipping address")
    ///             .field(Field::text("street"))
    ///             .field(Field::text("city"))
    ///     })
    ///     .submit("Save");
    /// assert!(html.contains("<fieldset>") && html.contains("<legend>Shipping address</legend>"));
    /// ```
    pub fn fieldset(mut self, build: impl FnOnce(Fieldset) -> Fieldset) -> Self {
        self.parts.push(Part::Fieldset(build(Fieldset::new())));
        self
    }

    /// Append an already-rendered HTML fragment to the form body — a paragraph of
    /// help text, a `<hr>`, the output of another view helper. Unlike
    /// [`field`](Self::field), **nothing here is escaped**: `html`
    /// is trusted, finished markup, exactly like [`Field::render`]'s own output —
    /// escape any dynamic value yourself (with [`crate::escape_html`]) before it
    /// reaches this call.
    ///
    /// Takes a [`SafeHtml`], so raw markup is an explicit, greppable decision:
    /// `.html(SafeHtml::from_trusted("<hr>"))`. A plain `&str`/`String` does not compile;
    /// the output of [`Field::render`] and the other builders already is a `SafeHtml`.
    pub fn html(mut self, html: SafeHtml) -> Self {
        self.parts.push(Part::Html(html.as_str().to_owned()));
        self
    }

    /// Append a submit button labeled `label` when the form finishes without a closing row
    /// of its own ([`submit`](Self::submit) and [`actions`](Self::actions) replace it,
    /// [`without_submit`](Self::without_submit) removes it). `conn.form_for` sets one.
    pub fn default_submit(mut self, label: impl Into<String>) -> Self {
        self.default_submit = Some(label.into());
        self
    }

    /// Drop the default submit button (see [`default_submit`](Self::default_submit)), for a
    /// form submitted from elsewhere or one whose closing row is added with [`html`](Self::html).
    pub fn without_submit(mut self) -> Self {
        self.default_submit = None;
        self
    }

    /// Finish the form with a single submit button labeled `label` (escaped) as
    /// its last element — the common case. For more than one button (e.g. Save
    /// alongside a Cancel link), use [`actions`](Self::actions) instead.
    ///
    /// This is the terminal call: it consumes the builder and returns the
    /// finished, escaped `<form>...</form>` HTML.
    pub fn submit(self, label: impl Into<String>) -> SafeHtml {
        self.actions(|actions| actions.submit(label))
    }

    /// Finish the form with a closing row built from a [`SubmitRow`] — a submit
    /// button plus, when the form needs it, other buttons or links (typically a
    /// Cancel):
    ///
    /// ```
    /// use onrush_view::prelude::*;
    ///
    /// let html = Form::new("/posts/1")
    ///     .field(Field::text("title"))
    ///     .actions(|row| row.submit("Save").link("/posts/1", "Cancel"));
    /// assert!(html.contains(r#"<button type="submit">Save</button>"#));
    /// assert!(html.contains(r#"<a href="/posts/1">Cancel</a>"#));
    /// ```
    ///
    /// This is the terminal call: it consumes the builder and returns the
    /// finished, escaped `<form>...</form>` HTML.
    pub fn actions(mut self, build: impl FnOnce(SubmitRow) -> SubmitRow) -> SafeHtml {
        self.parts
            .push(Part::Html(build(SubmitRow::new()).render()));
        self.default_submit = None;
        self.finish()
    }

    /// Customize an existing field without reimplementing its constraints.
    /// A field omitted for this viewer stays absent.
    pub fn map_field(mut self, name: &str, change: impl FnOnce(Field) -> Field) -> Self {
        if let Some(i) = self
            .parts
            .iter()
            .position(|p| matches!(p, Part::Field(f) if f.name == name))
            && let Part::Field(f) = self.parts.remove(i)
        {
            self.parts.insert(i, Part::Field(Box::new(change(*f))));
        }
        self
    }

    /// Move the named fields to the front, preserving the remaining controls.
    pub fn fields_first(mut self, names: &[&str]) -> Self {
        self.parts.sort_by_key(|p| match p {
            Part::Field(f) => names
                .iter()
                .position(|n| *n == f.name)
                .unwrap_or(names.len()),
            _ => names.len(),
        });
        self
    }

    /// Initial values of the visible direct fields, in their form representation.
    /// Passwords, file inputs and hidden fields are excluded.
    pub fn field_values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.parts.iter().filter_map(|part| {
            let Part::Field(f) = part else { return None };
            let value = match f.kind {
                FieldKind::Password | FieldKind::File | FieldKind::Hidden => return None,
                FieldKind::Checkbox => {
                    if f.checked {
                        "true"
                    } else {
                        "false"
                    }
                }
                _ => f.value.as_deref().unwrap_or_default(),
            };
            Some((f.name.as_str(), value))
        })
    }

    /// Add a search input before a select. Its debounced POST refreshes the
    /// target and carries the rest of the form, including its CSRF token.
    pub fn search_select(mut self, name: &str, term: &str, label: &str, target: &str) -> Self {
        let action = crate::url::sanitize_url(&self.action);
        if self.method == "post"
            && crate::url::submits_to_own_origin(&action, self.own_origin.as_deref())
        {
            for part in &mut self.parts {
                if let Part::Field(f) = part
                    && f.name == name
                    && matches!(f.kind, FieldKind::Select)
                {
                    f.search = Some(SearchInput {
                        name: format!("_rush_find_{name}"),
                        term: term.into(),
                        label: label.into(),
                        action: action.to_string(),
                        target: target.into(),
                    });
                }
            }
        }
        self
    }

    /// Append escaped, server-calculated outputs. Refresh just this block
    /// while typing, so a response never overwrites the active input.
    pub fn live_outputs(self, id: &str, rows: &[(String, String)]) -> Self {
        let action = crate::url::sanitize_url(&self.action);
        let id = esc(id);
        let attrs = if self.method == "post"
            && crate::url::submits_to_own_origin(&action, self.own_origin.as_deref())
        {
            format!(
                r##" hx-post="{}" hx-trigger="input delay:300ms from:'closest form'" hx-vals='{{"_rush_calculate":"true"}}' hx-include="closest form" hx-select="#{id}" hx-swap="outerHTML" hx-target="this" hx-sync="closest form:abort""##,
                esc(&action)
            )
        } else {
            String::new()
        };
        let mut html = format!(r#"<div id="{id}" aria-live="polite"{attrs}>"#);
        for (label, value) in rows {
            html.push_str(&format!(
                "<div>{} <output>{}</output></div>",
                esc(label),
                esc(value)
            ));
        }
        html.push_str("</div>");
        self.html(SafeHtml::from_trusted(html))
    }

    /// Copy the fields of a derived child form into this form, with names
    /// like `lines[7][qty]`. Only fields move. The outer form owns CSRF, errors
    /// and submission. No nested form tag or second submit button is emitted.
    pub fn nested_row(self, group: &str, index: usize, legend: &str, child: Form) -> Self {
        self.fieldset(|mut set| {
            set = set.legend(legend);
            for part in child.parts {
                if let Part::Field(field) = part {
                    set = set.field((*field).in_row(group, index));
                }
            }
            set
        })
    }

    /// Refresh a dependent select from this form's same-origin POST handler.
    /// A change sends the form values without pressing a submit button.
    pub fn refresh_on_change(mut self, name: &str, target: &str) -> Self {
        let action = crate::url::sanitize_url(&self.action);
        if self.method == "post"
            && crate::url::submits_to_own_origin(&action, self.own_origin.as_deref())
        {
            for part in &mut self.parts {
                if let Part::Field(field) = part
                    && field.name == name
                {
                    field.refresh = Some((action.to_string(), target.into()));
                }
            }
        }
        self
    }

    /// Finish the form exactly as built, with no closing row appended — for a form
    /// with no submit button of its own (e.g. one submitted entirely by a
    /// `rush-click` handler elsewhere on the page) or one whose action row was
    /// already added via [`html`](Self::html).
    ///
    /// This is the terminal call: it consumes the builder and returns the
    /// finished, escaped `<form>...</form>` HTML.
    pub fn finish(self) -> SafeHtml {
        self.render()
    }

    /// The finished form, without consuming the builder — what [`finish`](Self::finish)
    /// returns, and what a `Form` serializes as (so a `Form` can go straight into a template
    /// context, printed with plain `{{ form }}`).
    pub fn render(&self) -> SafeHtml {
        let browser_method = if self.method == "get" { "get" } else { "post" };
        let needs_override = !matches!(self.method.as_str(), "get" | "post");
        let enctype = if self.multipart {
            r#" enctype="multipart/form-data""#
        } else {
            ""
        };
        let method_field = if needs_override {
            format!(
                r#"<input type="hidden" name="{METHOD_FIELD}" value="{}">"#,
                esc(&self.method.to_uppercase())
            )
        } else {
            String::new()
        };
        // The scheme filter runs at render time, once, for both `action` and `hx-*`.
        let action = crate::url::sanitize_url(&self.action);
        // The CSRF token goes only into a same-origin, state-changing form: a GET form
        // would put the token in the URL (history, Referer, logs), and an absolute or
        // protocol-relative action would hand it to another site.
        let token_destination_ok = browser_method != "get"
            && crate::url::submits_to_own_origin(&action, self.own_origin.as_deref());
        let csrf_field = match self.csrf_token.as_deref().filter(|_| token_destination_ok) {
            Some(token) => format!(
                r#"<input type="hidden" name="{CSRF_FIELD}" value="{}">"#,
                esc(token)
            ),
            None => String::new(),
        };
        // htmx attributes sit *alongside* action/method, never replacing them, so
        // the form degrades to an ordinary submission if htmx never loads.
        use std::fmt::Write as _;
        let mut hx_attrs = String::new();
        if self.htmx {
            let verb = if browser_method == "get" {
                "hx-get"
            } else {
                "hx-post"
            };
            let _ = write!(hx_attrs, r#" {verb}="{}""#, esc(&action));
            if let Some(target) = &self.hx_target {
                let _ = write!(hx_attrs, r#" hx-target="{}""#, esc(target));
            }
            if let Some(swap) = &self.hx_swap {
                let _ = write!(hx_attrs, r#" hx-swap="{}""#, esc(swap));
            }
        }
        let mut body = String::new();
        if let Some(errors) = &self.errors {
            // `_base` first, then the messages of fields this form shows no input for (a
            // foreign key left out of a derived form, a column only a hook validates), which
            // would otherwise vanish and leave a 422 with nothing to fix.
            let mut shown = Vec::new();
            self.parts.iter().for_each(|p| p.shown_fields(&mut shown));
            let mut items = String::new();
            for m in errors.get(ValidationErrors::BASE).unwrap_or_default() {
                let _ = write!(items, "<li>{}</li>", esc(m));
            }
            for (name, messages) in errors.iter() {
                if name == ValidationErrors::BASE || shown.contains(&name.as_str()) {
                    continue;
                }
                let label = self
                    .titles
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or_else(|| humanize(name), |(_, t)| t.clone());
                for m in messages {
                    let _ = write!(items, "<li>{} {}</li>", esc(&label), esc(m));
                }
            }
            if !items.is_empty() {
                let _ = write!(body, r#"<ul class="form-errors">{items}</ul>"#);
            }
        }
        for part in &self.parts {
            part.render_into(&mut body, self.errors.as_ref());
        }
        if let Some(label) = &self.default_submit {
            body.push_str(&SubmitRow::new().submit(label.clone()).render());
        }
        SafeHtml::from_trusted(format!(
            r#"<form action="{}" method="{browser_method}"{enctype}{hx_attrs}>{method_field}{csrf_field}{body}</form>"#,
            esc(&action),
        ))
    }
}

/// A `Form` goes into a template context as its finished, already-safe HTML (see
/// [`Form::render`]), so `context! { form => conn.form_for::<Post>("/posts") }` and a plain
/// `{{ form }}` need no wrapper.
impl Serialize for Form {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.render().serialize(serializer)
    }
}

impl From<Form> for minijinja::Value {
    fn from(form: Form) -> Self {
        form.render().into()
    }
}

/// A group of fields under an optional `<legend>`, built inside
/// [`Form::fieldset`]. Compose it with [`field`](Self::field)/[`html`](Self::html)
/// exactly like [`Form`] itself — it just doesn't carry an action, method, or CSRF
/// token, since it's nested inside one that already does.
pub struct Fieldset {
    legend: Option<String>,
    parts: Vec<Part>,
}

impl Fieldset {
    fn new() -> Self {
        Fieldset {
            legend: None,
            parts: Vec::new(),
        }
    }

    /// Set the `<legend>` text (escaped). Omit it for an unlabeled grouping.
    pub fn legend(mut self, legend: impl Into<String>) -> Self {
        self.legend = Some(legend.into());
        self
    }

    /// Add one field to this fieldset, in the order called. [`Form::errors`] reaches it
    /// like a field added to the form itself.
    pub fn field(mut self, field: Field) -> Self {
        self.parts.push(Part::Field(Box::new(field)));
        self
    }

    /// Append an already-rendered HTML fragment — see [`Form::html`] for the same
    /// escaping contract (nothing here is escaped; pass a [`SafeHtml`]).
    pub fn html(mut self, html: SafeHtml) -> Self {
        self.parts.push(Part::Html(html.as_str().to_owned()));
        self
    }

    fn render(&self, errors: Option<&ValidationErrors>) -> String {
        let mut body = match &self.legend {
            Some(text) => format!("<legend>{}</legend>", esc(text)),
            None => String::new(),
        };
        for part in &self.parts {
            part.render_into(&mut body, errors);
        }
        format!("<fieldset>{body}</fieldset>")
    }
}

/// A form's closing row — a submit button plus, optionally, other buttons or
/// links — built inside [`Form::actions`]. Elements render in the order called,
/// with no wrapping markup of their own (style the row with a `<form>`-level CSS
/// selector, or open your own wrapper via [`html`](Self::html) before adding
/// elements).
pub struct SubmitRow {
    body: String,
}

impl SubmitRow {
    fn new() -> Self {
        SubmitRow {
            body: String::new(),
        }
    }

    /// A submit button: `<button type="submit">label</button>` (label escaped).
    pub fn submit(mut self, label: impl Into<String>) -> Self {
        self.body.push_str(&format!(
            r#"<button type="submit">{}</button>"#,
            esc(&label.into())
        ));
        self
    }

    /// A non-submitting button (`<button type="button">`) — for a `rush-click`
    /// handler or other client-side action that isn't this form's submit.
    pub fn button(mut self, label: impl Into<String>) -> Self {
        self.body.push_str(&format!(
            r#"<button type="button">{}</button>"#,
            esc(&label.into())
        ));
        self
    }

    /// A plain link (`<a href="…">label</a>`) — typically a "Cancel" back out of
    /// the form. Both `href` and `label` are escaped, and `href` goes through
    /// [`sanitize_url`](crate::url::sanitize_url): a `javascript:`/`data:`/unknown scheme renders as
    /// `#` (with a `tracing::warn!`), as Phoenix.HTML refuses unsafe schemes in links.
    pub fn link(mut self, href: impl Into<String>, label: impl Into<String>) -> Self {
        self.body.push_str(&format!(
            r#"<a href="{}">{}</a>"#,
            esc(&crate::url::sanitize_url(&href.into())),
            esc(&label.into())
        ));
        self
    }

    /// Append an already-rendered HTML fragment — see [`Form::html`] for the same
    /// escaping contract (nothing here is escaped; pass a [`SafeHtml`]).
    pub fn html(mut self, html: SafeHtml) -> Self {
        self.body.push_str(html.as_str());
        self
    }

    fn render(&self) -> String {
        self.body.clone()
    }
}

/// The kind of input a [`Field`] renders. `#[non_exhaustive]`: a `match` on it needs a `_`
/// arm, so a new input kind is not a breaking change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldKind {
    /// `<input type="text">`
    Text,
    /// `<input type="email">`
    Email,
    /// `<input type="url">`
    Url,
    /// `<input type="password">`
    Password,
    /// `<input type="number">`
    Number,
    /// `<input type="text" inputmode="decimal">` for an exact decimal string (`"19.99"`): the
    /// text a browser submits reaches the server unchanged, so no `f64` sits in between.
    ExactDecimal,
    /// `<textarea>`
    Textarea,
    /// `<input type="checkbox">`
    Checkbox,
    /// `<input type="date">`
    Date,
    /// `<input type="datetime-local">` — the input a `#[rush(datetime)]` column
    /// pairs with (`Changeset::cast_datetime` parses what it submits as UTC; a form in the app
    /// zone reads it with `conn.local_input::<R>()`).
    DateTimeLocal,
    /// `<input type="hidden">` (renders no label/errors).
    Hidden,
    /// `<select>` with the field's options.
    Select,
    /// `<input type="file">` — remember to set [`Form::multipart(true)`](Form::multipart)
    /// on the enclosing form; it is not inferred from the presence of a file field.
    File,
}

/// A single labeled form field that renders its own validation errors.
pub struct Field {
    name: String,
    kind: FieldKind,
    label: Option<String>,
    value: Option<String>,
    placeholder: Option<String>,
    required: bool,
    checked: bool,
    hint: Option<String>,
    errors: Vec<String>,
    options: Vec<(String, String)>,
    step: Option<String>,
    accept: Option<String>,
    minlength: Option<usize>,
    maxlength: Option<usize>,
    min: Option<String>,
    max: Option<String>,
    places: Option<u8>,
    decimal_comma: bool,
    refresh: Option<(String, String)>,
    search: Option<SearchInput>,
}

struct SearchInput {
    name: String,
    term: String,
    label: String,
    action: String,
    target: String,
}

impl Field {
    fn of(name: impl Into<String>, kind: FieldKind) -> Self {
        Field {
            name: name.into(),
            kind,
            label: None,
            value: None,
            placeholder: None,
            required: false,
            checked: false,
            hint: None,
            errors: Vec::new(),
            options: Vec::new(),
            step: None,
            accept: None,
            minlength: None,
            maxlength: None,
            min: None,
            max: None,
            places: None,
            decimal_comma: false,
            refresh: None,
            search: None,
        }
    }

    /// Name this field for one submitted row, keeping its ordinary label.
    /// `Field::text("label").in_row("costs", 2)` submits `costs[2][label]`.
    /// Match it with `Params::rows` and [`ValidationErrors::extend_row`].
    pub fn in_row(mut self, group: &str, index: usize) -> Self {
        self.label = Some(self.label_text());
        if let Some(search) = &mut self.search {
            search.name = format!("{group}[{index}][{}]", search.name);
        }
        self.name = format!("{group}[{index}][{}]", self.name);
        self
    }

    /// A text input.
    pub fn text(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Text)
    }
    /// An email input.
    pub fn email(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Email)
    }
    /// A URL input (`<input type="url">`) — the browser-side mirror of `#[rush(url)]`.
    pub fn url(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Url)
    }
    /// A password input (its value is never echoed back).
    pub fn password(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Password)
    }
    /// A number input (integer-stepping by default).
    pub fn number(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Number)
    }
    /// A decimal number input — `<input type="number" step="any">`, which lets the
    /// browser accept fractional values (a plain number input defaults to `step=1`
    /// and rejects decimals).
    pub fn decimal(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Number).step("any")
    }
    /// An exact decimal input (`<input type="text" inputmode="decimal" pattern="…">`) — the
    /// input of a `Decimal` column. Unlike [`decimal`](Self::decimal) it allows any scale and
    /// never lets the browser round the typed digits.
    pub fn exact_decimal(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::ExactDecimal)
    }
    /// Use a text input for an amount with a decimal comma. Accept a dot
    /// too. Call after setting the stored value and before refilling any user
    /// input, so a failed submission keeps its original spelling.
    pub fn decimal_comma(mut self) -> Self {
        if matches!(self.kind, FieldKind::Number | FieldKind::ExactDecimal) {
            self.kind = FieldKind::ExactDecimal;
            self.decimal_comma = true;
            if let Some(value) = self.value.as_mut() {
                *value = value.replace('.', ",");
            }
        }
        self
    }

    /// A multi-line textarea.
    pub fn textarea(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Textarea)
    }
    /// A checkbox. Renders a hidden `value="false"` input *before* the checkbox so the
    /// field is always submitted: unchecked → `false` (instead of nothing — which is
    /// what lets an edit form actually persist un-checking), checked → both values with
    /// `true` last, which the form parser keeps.
    pub fn checkbox(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Checkbox)
    }
    /// A date input.
    pub fn date(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Date)
    }
    /// A datetime-local input — pre-fill with
    /// `onrush_orm::format_datetime_local(epoch)` and let
    /// `Changeset::cast_datetime` parse the submission back to epoch seconds (both UTC).
    /// In the app zone, pre-fill with `conn.time_zone().format_input(epoch)` and read the
    /// submission with `conn.local_input::<R>()`.
    pub fn datetime_local(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::DateTimeLocal)
    }
    /// A hidden input (no label/errors rendered).
    pub fn hidden(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::Hidden)
    }
    /// A file input (`<input type="file">`), for uploads. The form **must** be
    /// [`multipart`](Form::multipart) — call `.multipart(true)` on the `Form` — or the
    /// browser submits only the file's name. The handler reads the upload through the
    /// `FormData` extractor. Use [`accept`](Self::accept) to hint at the file types the
    /// picker should offer (a UX hint only — the server must still check the content).
    pub fn file(name: impl Into<String>) -> Self {
        Self::of(name, FieldKind::File)
    }
    /// A `<select>` dropdown. Provide `(value, label)` options; mark one selected
    /// with [`value`](Self::value).
    pub fn select(
        name: impl Into<String>,
        options: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        let mut field = Self::of(name, FieldKind::Select);
        field.options = options
            .into_iter()
            .map(|(v, l)| (v.into(), l.into()))
            .collect();
        field
    }

    /// Set the visible label text (defaults to a humanized field name).
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Pre-fill the input's value (ignored for passwords, which are never echoed).
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// Pre-fill this field from submitted form params (e.g. `&params.0`), so a form
    /// re-rendered after a validation error keeps what the user typed — no need to
    /// reconstruct a model. Checkboxes become checked when the key is present and
    /// truthy.
    pub fn value_from(mut self, params: &std::collections::BTreeMap<String, String>) -> Self {
        if let Some(raw) = params.get(&self.name) {
            match self.kind {
                FieldKind::Checkbox => {
                    self.checked = matches!(
                        raw.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "on" | "yes"
                    );
                }
                FieldKind::Password => {} // never echo
                FieldKind::File => {}     // browsers ignore a value on file inputs
                _ => self.value = Some(raw.clone()),
            }
        }
        self
    }

    /// Help text shown under the input (`<small class="hint">`, escaped) — what
    /// `conn.form_for` fills from a field's `///` doc comment.
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Set placeholder text.
    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Set the `step` attribute for a number input (e.g. `"any"` for decimals,
    /// `"0.01"` for cents) or a date/time one (`"1"` lets a `datetime-local` hold seconds).
    /// Ignored by other inputs.
    pub fn step(mut self, step: impl Into<String>) -> Self {
        self.step = Some(step.into());
        self
    }

    /// Limit an [`exact_decimal`](Self::exact_decimal) input to `places` decimal places: the
    /// `pattern` then refuses a longer fraction in the browser (`0` allows whole numbers
    /// only). A hint for the user. The server checks the places again. Ignored by other inputs.
    pub fn places(mut self, places: u8) -> Self {
        self.places = Some(places);
        self
    }

    /// Set the `accept` attribute of a file input (e.g. `"image/*"` or
    /// `".pdf,.docx"`). A **browser-side UX hint only** — any client can submit
    /// anything, so the server must validate the upload regardless. Ignored by
    /// non-file inputs.
    pub fn accept(mut self, accept: impl Into<String>) -> Self {
        self.accept = Some(accept.into());
        self
    }

    /// Mark the field required.
    pub fn required(mut self, yes: bool) -> Self {
        self.required = yes;
        self
    }

    /// Set the `minlength` attribute (text inputs / textareas) — the browser-side
    /// mirror of a `#[rush(min_length = …)]` constraint. **UX only**: the server-side
    /// validation is the guard; this just surfaces it before the round-trip.
    pub fn min_length(mut self, n: usize) -> Self {
        self.minlength = Some(n);
        self
    }

    /// Set the `maxlength` attribute (text inputs / textareas) — the browser-side
    /// mirror of `#[rush(max_length = …)]`. UX only, like [`min_length`](Self::min_length).
    pub fn max_length(mut self, n: usize) -> Self {
        self.maxlength = Some(n);
        self
    }

    /// Alias of [`min_length`](Self::min_length), spelled like the HTML attribute it sets.
    pub fn minlength(self, n: usize) -> Self {
        self.min_length(n)
    }

    /// Alias of [`max_length`](Self::max_length), spelled like the HTML attribute it sets.
    pub fn maxlength(self, n: usize) -> Self {
        self.max_length(n)
    }

    /// Set the `min` attribute of a number/date input — the browser-side mirror of
    /// `#[rush(min = …)]`. UX only. On an [`exact_decimal`](Self::exact_decimal) input, a
    /// `min` of zero or more drops the minus sign from the `pattern`.
    pub fn min(mut self, min: impl Into<String>) -> Self {
        self.min = Some(min.into());
        self
    }

    /// Set the `max` attribute of a number/date input — the browser-side mirror of
    /// `#[rush(max = …)]`. UX only.
    pub fn max(mut self, max: impl Into<String>) -> Self {
        self.max = Some(max.into());
        self
    }

    /// Set the checked state of a checkbox.
    pub fn checked(mut self, yes: bool) -> Self {
        self.checked = yes;
        self
    }

    /// Attach this field's validation errors (e.g. `errors.get("title")`).
    pub fn errors(mut self, errors: Option<&[String]>) -> Self {
        if let Some(errs) = errors {
            self.errors = errs.to_vec();
        }
        self
    }

    /// The label to show: explicit if given, else a humanized field name.
    fn label_text(&self) -> String {
        self.label.clone().unwrap_or_else(|| humanize(&self.name))
    }

    fn input_type(&self) -> &'static str {
        match self.kind {
            FieldKind::Text => "text",
            FieldKind::Email => "email",
            FieldKind::Url => "url",
            FieldKind::Password => "password",
            FieldKind::Number => "number",
            FieldKind::ExactDecimal => "text",
            FieldKind::Checkbox => "checkbox",
            FieldKind::Date => "date",
            FieldKind::DateTimeLocal => "datetime-local",
            FieldKind::Hidden => "hidden",
            FieldKind::File => "file",
            FieldKind::Textarea | FieldKind::Select => "text", // handled specially
        }
    }
}

impl Field {
    /// Render this field — label, input, and any inline validation errors — to a
    /// [`SafeHtml`] (every interpolated value escaped). Put it in a template context and print
    /// it with plain `{{ field }}`: no `| safe`, no wrapper.
    pub fn render(&self) -> SafeHtml {
        SafeHtml::from_trusted(self.render_with_errors(&self.errors))
    }

    /// [`render`](Self::render) with `errors` in place of the field's own (the form merges
    /// its [`Form::errors`] in before calling this).
    fn render_with_errors(&self, field_errors: &[String]) -> String {
        let has_errors = !field_errors.is_empty();
        let name = esc(&self.name);
        let id = format!("field_{name}");
        // Passwords are never echoed back into the DOM; file inputs ignore values.
        let value = match self.kind {
            FieldKind::Password | FieldKind::File => None,
            _ => self.value.as_deref(),
        };

        // A hidden field is just the input — no wrapper, label, or errors.
        if self.kind == FieldKind::Hidden {
            return format!(
                r#"<input type="hidden" name="{name}"{}>"#,
                attr("value", value)
            );
        }

        let label = esc(&self.label_text());
        let required = if self.required { " required" } else { "" };
        let inner = match self.kind {
            FieldKind::Select => {
                let options: String = self
                    .options
                    .iter()
                    .map(|(opt_value, opt_label)| {
                        let selected = if value == Some(opt_value.as_str()) {
                            " selected"
                        } else {
                            ""
                        };
                        format!(
                            r#"<option value="{}"{selected}>{}</option>"#,
                            esc(opt_value),
                            esc(opt_label)
                        )
                    })
                    .collect();
                let refresh = self.refresh.as_ref().map(|(action, target)| {
                    format!(
                        r#" hx-post="{}" hx-trigger="change" hx-target="{}" hx-swap="innerHTML""#,
                        esc(action), esc(target)
                    )
                }).unwrap_or_default();
                let search = self.search.as_ref().map(|s| {
                    format!(r#"<input type="search" id="search_{id}" name="{}" value="{}" aria-label="{} {label}" placeholder="{}" hx-post="{}" hx-trigger="input changed delay:250ms" hx-target="{}" hx-swap="innerHTML" hx-sync="closest form:abort">"#,
                        esc(&s.name),esc(&s.term),esc(&s.label),esc(&s.label),esc(&s.action),esc(&s.target))
                }).unwrap_or_default();
                format!(
                    r#"{search}<label for="{id}">{label}</label><select id="{id}" name="{name}"{required}{refresh}>{options}</select>"#
                )
            }
            FieldKind::Textarea => {
                let content = value.map(esc).unwrap_or_default();
                format!(
                    r#"<label for="{id}">{label}</label><textarea id="{id}" name="{name}"{}{}{}{required}>{content}</textarea>"#,
                    attr("placeholder", self.placeholder.as_deref()),
                    attr(
                        "minlength",
                        self.minlength.map(|n| n.to_string()).as_deref()
                    ),
                    attr(
                        "maxlength",
                        self.maxlength.map(|n| n.to_string()).as_deref()
                    ),
                )
            }
            FieldKind::Checkbox => {
                // An unchecked checkbox submits *nothing*, so the hidden `false` (the
                // Rails/Phoenix trick) keeps the key present — so an unchecked box
                // persists `false` and a single-checkbox form isn't an empty changeset.
                // The real checkbox comes second so a checked box submits `true` last and
                // last-wins parsing keeps it.
                let checked = if self.checked { " checked" } else { "" };
                format!(
                    r#"<input type="hidden" name="{name}" value="false"><label class="checkbox" for="{id}"><input type="checkbox" id="{id}" name="{name}" value="true"{checked}> {label}</label>"#
                )
            }
            _ => {
                // `step` is only meaningful on number and date/time inputs (`step="1"` lets a
                // datetime-local hold seconds); `accept` only on file ones; length bounds on
                // text-like inputs, range bounds on number/date.
                let step = match self.kind {
                    FieldKind::Number | FieldKind::Date | FieldKind::DateTimeLocal => {
                        attr("step", self.step.as_deref())
                    }
                    _ => String::new(),
                };
                let accept = match self.kind {
                    FieldKind::File => attr("accept", self.accept.as_deref()),
                    _ => String::new(),
                };
                let lengths = match self.kind {
                    FieldKind::Text | FieldKind::Email | FieldKind::Url | FieldKind::Password => {
                        format!(
                            "{}{}",
                            attr(
                                "minlength",
                                self.minlength.map(|n| n.to_string()).as_deref()
                            ),
                            attr(
                                "maxlength",
                                self.maxlength.map(|n| n.to_string()).as_deref()
                            ),
                        )
                    }
                    _ => String::new(),
                };
                let range = match self.kind {
                    FieldKind::Number | FieldKind::Date | FieldKind::DateTimeLocal => format!(
                        "{}{}",
                        attr("min", self.min.as_deref()),
                        attr("max", self.max.as_deref()),
                    ),
                    _ => String::new(),
                };
                let decimal = match self.kind {
                    FieldKind::ExactDecimal => {
                        // A `min` of zero or more leaves no use for a minus sign.
                        let sign = if self.min.as_deref().is_some_and(is_non_negative) {
                            ""
                        } else {
                            "-?"
                        };
                        let (whole, separator) = if self.decimal_comma {
                            (r"([0-9]+|[0-9]{1,3}([ \u00a0\u202f][0-9]{3})+)", "[.,]")
                        } else {
                            ("[0-9]+", r"\.")
                        };
                        let fraction = match self.places {
                            None => format!("({separator}[0-9]+)?"),
                            Some(0) => String::new(),
                            Some(n) => format!("({separator}[0-9]{{1,{n}}})?"),
                        };
                        format!(r#" inputmode="decimal" pattern="{sign}{whole}{fraction}""#)
                    }
                    _ => String::new(),
                };
                format!(
                    r#"<label for="{id}">{label}</label><input type="{}" id="{id}" name="{name}"{}{}{step}{accept}{lengths}{range}{decimal}{required}>"#,
                    self.input_type(),
                    attr("value", value),
                    attr("placeholder", self.placeholder.as_deref())
                )
            }
        };

        let errors = if has_errors {
            let items: String = field_errors
                .iter()
                .map(|err| format!("<li>{}</li>", esc(err)))
                .collect();
            format!(r#"<ul class="field-errors">{items}</ul>"#)
        } else {
            String::new()
        };
        let class = if has_errors {
            "field field--error"
        } else {
            "field"
        };
        let hint = match self.hint.as_deref() {
            Some(text) if self.kind != FieldKind::Hidden => {
                format!(r#"<small class="hint">{}</small>"#, esc(text))
            }
            _ => String::new(),
        };
        format!(r#"<div class="{class}">{inner}{hint}{errors}</div>"#)
    }
}

/// Turn a snake_case field name into a Title Cased label (`first_name` →
/// `First name`).
fn humanize(name: &str) -> String {
    let spaced = name.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Whether decimal text such as `0`, `0.01` or `-0.00` is zero or more.
fn is_non_negative(min: &str) -> bool {
    let min = min.trim();
    match min.strip_prefix('-') {
        Some(rest) => !rest.is_empty() && rest.bytes().all(|b| matches!(b, b'0' | b'.')),
        None => !min.is_empty() && min.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_non_negative_min_drops_the_minus_sign_from_the_decimal_pattern() {
        let html = |f: super::Field| f.render().to_string();
        assert!(html(super::Field::exact_decimal("p")).contains(r#"pattern="-?[0-9]+"#));
        for min in ["0", "0.01", "-0.00", "5"] {
            let out = html(super::Field::exact_decimal("p").min(min));
            assert!(out.contains(r#"pattern="[0-9]+"#), "{min}: {out}");
        }
        let out = html(super::Field::exact_decimal("p").min("-1"));
        assert!(out.contains(r#"pattern="-?[0-9]+"#), "{out}");
    }

    use super::*;

    #[test]
    fn min_length_and_max_length_set_the_html_attributes_and_the_old_names_alias_them() {
        let canonical = Form::new("/p")
            .field(Field::text("title").min_length(3).max_length(9))
            .finish();
        let aliased = Form::new("/p")
            .field(Field::text("title").minlength(3).maxlength(9))
            .finish();
        assert!(canonical.contains("minlength=\"3\""), "{canonical}");
        assert!(canonical.contains("maxlength=\"9\""), "{canonical}");
        assert_eq!(canonical, aliased);
    }

    #[test]
    fn form_errors_reach_fields_in_any_order_and_base_renders_above() {
        let mut e = ValidationErrors::new();
        e.add("title", "is blank");
        e.add(ValidationErrors::BASE, "nothing changed");
        let html = Form::new("/p")
            .errors(&e)
            .field(Field::text("title").errors(Some(&["is blank".to_string()])))
            .field(Field::text("other"))
            .finish();
        assert_eq!(html.matches("is blank").count(), 1, "duplicated: {html}");
        assert!(html.contains(r#"<ul class="form-errors"><li>nothing changed</li></ul>"#));
        assert!(html.find("form-errors") < html.find("name=\"title\""));
    }

    #[test]
    fn form_errors_reach_fieldset_fields_and_unshown_fields_join_the_list() {
        let mut e = ValidationErrors::new();
        e.add("street", "can't be blank");
        e.add("post_id", "can't be blank");
        e.add("token", "<expired>");
        let html = Form::new("/p")
            .errors(&e)
            .fieldset(|fs| fs.legend("Address").field(Field::text("street")))
            .field(Field::hidden("token"))
            .finish();
        // Inside the fieldset, under its input.
        let street = html.find(r#"name="street""#).unwrap();
        let blank = html.find("<li>can't be blank</li>").unwrap();
        assert!(street < blank, "{html}");
        // No input (or only a hidden one): named, escaped, in the list above the fields.
        assert!(
            html.contains(r#"<ul class="form-errors"><li>Post id can't be blank</li><li>Token &lt;expired&gt;</li></ul>"#),
            "{html}"
        );
    }

    #[test]
    fn a_default_submit_is_replaced_by_a_terminal_call_and_removable() {
        let plain = Form::new("/p").default_submit("Save").finish();
        assert!(plain.contains(r#"<button type="submit">Save</button>"#));
        let replaced = Form::new("/p").default_submit("Save").submit("Go");
        assert!(replaced.contains(">Go<") && !replaced.contains(">Save<"));
        assert!(
            !Form::new("/p")
                .default_submit("Save")
                .without_submit()
                .finish()
                .contains("button")
        );
    }

    #[test]
    fn a_form_serializes_as_its_safe_html_and_hints_are_escaped() {
        let form = Form::new("/p").field(Field::url("site").hint("<b>x</b>"));
        let v = minijinja::Value::from(form);
        assert!(v.to_string().contains("&lt;b&gt;x&lt;/b&gt;"), "{v}");
        assert!(v.to_string().contains(r#"type="url""#));
    }

    #[test]
    fn get_form_has_no_method_override() {
        let html = Form::new("/search").method("get").finish();
        assert!(html.contains("method=\"get\""));
        assert!(!html.contains("_method"));
    }

    #[test]
    fn a_plain_form_carries_no_htmx_attributes() {
        // The tripwire for every assertion below: without `.hx()` the rendered
        // form must be byte-for-byte what it always was.
        let html = Form::new("/posts").field(Field::text("title")).finish();
        assert!(!html.contains("hx-"), "unexpected htmx attribute: {html}");
    }

    #[test]
    fn hx_adds_the_verb_without_removing_the_native_fallback() {
        let html = Form::new("/posts").hx().finish();
        assert!(html.contains(r#"hx-post="/posts""#));
        // action/method must survive, or the form breaks entirely when htmx
        // hasn't loaded — the whole point of layering the attributes on.
        assert!(html.contains(r#"action="/posts""#));
        assert!(html.contains(r#"method="post""#));
    }

    #[test]
    fn a_get_form_uses_hx_get() {
        let html = Form::new("/search").method("get").hx().finish();
        assert!(html.contains(r#"hx-get="/search""#));
        assert!(!html.contains("hx-post"));
    }

    #[test]
    fn an_htmx_delete_form_still_posts_with_the_method_override() {
        // htmx could issue a native DELETE, but then the htmx and non-htmx paths
        // would reach the server differently. Transport changes; nothing else.
        let html = Form::new("/posts/1").method("delete").hx().finish();
        assert!(html.contains(r#"hx-post="/posts/1""#));
        assert!(html.contains(r#"name="_method" value="DELETE""#));
        assert!(!html.contains("hx-delete"));
    }

    #[test]
    fn target_and_swap_imply_htmx_submission() {
        // A target on a natively-submitted form would silently do nothing.
        let html = Form::new("/posts").hx_target("#list").finish();
        assert!(html.contains(r#"hx-post="/posts""#));
        assert!(html.contains(r##"hx-target="#list""##));

        let html = Form::new("/posts").hx_swap("afterbegin").finish();
        assert!(html.contains(r#"hx-post="/posts""#));
        assert!(html.contains(r#"hx-swap="afterbegin""#));
    }

    #[test]
    fn htmx_attribute_values_are_escaped() {
        let html = Form::new(r#"/posts"onclick="evil()"#)
            .hx_target(r##"#a"onmouseover="evil()"##)
            .finish();
        // The injection needs a raw `"` to close the attribute and start a new
        // one; escaped, those quotes can't break out.
        assert!(
            !html.contains(r#""onclick=""#),
            "attribute broke out: {html}"
        );
        assert!(
            !html.contains(r#""onmouseover=""#),
            "attribute broke out: {html}"
        );
        assert!(html.contains("onclick=&quot;"));
        assert!(html.contains("onmouseover=&quot;"));
    }

    #[test]
    fn delete_form_uses_post_with_override() {
        let html = Form::new("/posts/1").method("delete").csrf("t").finish();
        assert!(html.contains("method=\"post\""));
        assert!(html.contains("name=\"_method\""));
        assert!(html.contains("value=\"DELETE\""));
    }

    #[test]
    fn csrf_token_embedded() {
        let html = Form::new("/x").csrf("abc123").finish();
        assert!(html.contains("name=\"_csrf_token\""));
        assert!(html.contains("value=\"abc123\""));
    }

    #[test]
    fn csrf_token_is_omitted_from_a_get_form() {
        // A GET form puts its fields (and so the token) in the URL: history, Referer, logs.
        let html = Form::new("/search")
            .method("get")
            .csrf("tok")
            .field(Field::text("q"))
            .finish();
        assert!(html.contains(r#"method="get""#), "{html}");
        assert!(
            !html.contains("_csrf_token"),
            "token leaked into a GET form: {html}"
        );
    }

    #[test]
    fn csrf_token_is_omitted_from_a_form_posting_to_another_origin() {
        for action in [
            "https://other.example/x",
            "http://other.example/x",
            "HTTPS://OTHER.EXAMPLE/x",
            "mailto:a@b.com",
            "//other.example/x",
            "/\\other.example/x",
            "\\\\other.example/x",
            "\\/other.example/x",
            "/\t/other.example/x",
            " https://other.example/x",
        ] {
            let html = Form::new(action).csrf("tok").finish();
            assert!(
                !html.contains("_csrf_token"),
                "token leaked to {action:?}: {html}"
            );
        }
    }

    #[test]
    fn csrf_token_stays_in_an_absolute_form_on_the_apps_own_origin() {
        let html = Form::new("https://myapp.example/posts")
            .own_origin("https://myapp.example")
            .csrf("tok")
            .finish();
        assert!(html.contains("_csrf_token"), "{html}");
        // The same origin check is exact: another host, or no configured origin, drops it.
        for (action, origin) in [
            ("https://evil.example/posts", Some("https://myapp.example")),
            ("https://myapp.example/posts", None),
        ] {
            let mut form = Form::new(action).csrf("tok");
            if let Some(origin) = origin {
                form = form.own_origin(origin);
            }
            let html = form.finish();
            assert!(!html.contains("_csrf_token"), "{action:?}: {html}");
        }
    }

    #[test]
    fn csrf_token_stays_in_a_same_origin_post_form() {
        for action in [
            "/x",
            "x",
            "../x",
            "?a=1",
            "#",
            "/x?next=https://a.example",
            "/a:b",
        ] {
            let html = Form::new(action).csrf("tok").finish();
            assert!(
                html.contains("_csrf_token"),
                "token missing for {action:?}: {html}"
            );
        }
        // A refused URL renders as `#` (same page), which is same-origin.
        let html = Form::new("javascript:alert(1)").csrf("tok").finish();
        assert!(
            html.contains(r##"action="#""##) && html.contains("_csrf_token"),
            "{html}"
        );
    }

    #[test]
    fn csrf_field_is_rendered_before_user_fields() {
        // Load-bearing ordering: the CSRF middleware scans a multipart body
        // only until the hidden token field has been read, so the token coming
        // FIRST is what keeps that scan to the first bytes of an upload
        // instead of the whole file. Pin it so it can't silently regress.
        let html = Form::new("/posts")
            .csrf("tok")
            .multipart(true)
            .field(Field::text("title"))
            .field(Field::file("avatar"))
            .finish();
        let csrf_at = html.find("name=\"_csrf_token\"").expect("csrf field");
        let title_at = html.find("name=\"title\"").expect("title field");
        let file_at = html.find("name=\"avatar\"").expect("file field");
        assert!(
            csrf_at < title_at && csrf_at < file_at,
            "hidden CSRF input must precede user fields: {html}"
        );
    }

    #[test]
    fn form_action_and_token_are_escaped() {
        // A crafted action/token can't break out of its attribute.
        let html = Form::new("/x?a=\"b").csrf("t\"x").finish();
        assert!(html.contains("action=\"/x?a=&quot;b\""), "{html}");
        assert!(html.contains("value=\"t&quot;x\""), "{html}");
    }

    #[test]
    fn field_humanizes_label() {
        let html = Field::text("first_name").render();
        assert!(html.contains("First name"));
    }

    #[test]
    fn field_shows_errors_and_marks_invalid() {
        let errs = vec!["can't be blank".to_string()];
        let html = Field::text("title").errors(Some(&errs)).render();
        assert!(html.contains("field--error"));
        assert!(html.contains("can't be blank"));
    }

    #[test]
    fn field_value_is_escaped() {
        // A value with a quote can't break out of the attribute and inject markup.
        let html = Field::text("title").value("a\"><script>").render();
        assert!(
            html.contains("value=\"a&quot;&gt;&lt;script&gt;\""),
            "{html}"
        );
        assert!(!html.contains("<script>"), "{html}");
    }

    #[test]
    fn password_value_not_echoed() {
        let html = Field::password("password").value("secret").render();
        assert!(!html.contains("secret"));
    }

    #[test]
    fn select_marks_selected_option() {
        let html = Field::select("role", [("admin", "Admin"), ("user", "User")])
            .value("user")
            .render();
        assert!(html.contains("<select"));
        assert!(html.contains("value=\"user\" selected"));
        assert!(html.contains("Admin"));
    }

    #[test]
    fn decimal_input_allows_fractions() {
        let html = Field::decimal("price").render();
        assert!(html.contains("type=\"number\""));
        assert!(html.contains("step=\"any\""));
        // A plain number input has no step (browser default integer stepping).
        assert!(!Field::number("count").render().contains("step="));
    }

    #[test]
    fn layout_keeps_omitted_fields_absent_and_escapes_outputs() {
        let form = Form::new("/bill")
            .field(Field::text("notes"))
            .field(Field::number("qty"))
            .fields_first(&["secret", "qty"])
            .map_field("qty", |f| f.label("Pieces"))
            .map_field("secret", |_| panic!("hidden field"))
            .live_outputs("totals", &[("<sum>".to_string(), "1 & 2".to_string())])
            .finish();
        assert!(form.find("Pieces").unwrap() < form.find("Notes").unwrap());
        assert!(form.contains("&lt;sum&gt; <output>1 &amp; 2</output>"));
        assert!(form.contains("from:'closest form'"));
        let external = Form::new("https://elsewhere.test/")
            .live_outputs("totals", &[])
            .finish();
        assert!(!external.contains("hx-post"));
    }

    #[test]
    fn nested_fields_use_one_form_and_refresh_only_on_its_origin() {
        let child = |url: &str| {
            Form::new(url)
                .csrf("unused")
                .field(Field::select("group", [("a", "A")]))
                .refresh_on_change("group", "#editor")
        };
        let form = Form::new("/save")
            .csrf("token")
            .nested_row("lines", 9, "Trip <one>", child("/save"))
            .finish();
        assert_eq!(form.matches("<form ").count(), 1);
        assert!(form.contains("Trip &lt;one&gt;"));
        assert!(form.contains("lines[9][group]"));
        assert!(form.contains("hx-post="));
        assert!(!form.contains("unused"));
        assert!(
            !child("https://elsewhere.test/")
                .finish()
                .contains("hx-post=")
        );
    }

    #[test]
    fn indexed_row_errors_keep_translations_and_bind_to_the_right_field() {
        let mut row = ValidationErrors::new();
        row.add_keyed("label", "blank", vec![], "cannot be blank")
            .add_base("Check the amount.");
        let mut errors = ValidationErrors::new();
        errors.extend_row("costs", 2, row);
        let errors = errors.localized(|key, _| (key == "blank").then(|| "Required".into()));
        assert!(errors.get("costs[2][_base]").is_some());
        let form = Form::new("/costs")
            .field(Field::text("label").in_row("costs", 2))
            .field(Field::text("label").in_row("costs", 3))
            .errors(&errors)
            .render()
            .to_string();
        assert!(form.contains(r#"name="costs[2][label]""#));
        assert!(form.contains(r#"for="field_costs[2][label]">Label</label>"#));
        assert!(form.find("Required").unwrap() < form.find("field_costs[3][label]").unwrap());
    }

    #[test]
    fn hidden_field_has_no_label() {
        let html = Field::hidden("token").value("abc").render();
        assert!(html.contains("type=\"hidden\""));
        assert!(html.contains("value=\"abc\""));
        assert!(!html.contains("<label"));
    }

    #[test]
    fn checkbox_emits_hidden_false_before_the_box() {
        // The hidden `false` is what lets an unchecked box persist `false` (instead of
        // submitting nothing) and keeps a single-checkbox form from posting an empty
        // changeset. Order matters: with both pairs submitted, the form parser keeps
        // the *last* value, so the real checkbox (value="true") must come second.
        let html = Field::checkbox("published").render();
        let hidden = html
            .find("type=\"hidden\" name=\"published\" value=\"false\"")
            .expect("hidden false input missing");
        let checkbox = html
            .find("type=\"checkbox\"")
            .expect("checkbox input missing");
        assert!(
            hidden < checkbox,
            "hidden false must precede the checkbox so a checked box submits true last: {html}"
        );
        // The checkbox itself still carries value="true".
        assert!(html.contains("value=\"true\""));
    }

    #[test]
    fn checked_checkbox_keeps_the_hidden_false() {
        // Checked or not, both inputs render — the browser submits `false` then `true`
        // when checked, and the last-wins form parsing yields `true`.
        let html = Field::checkbox("published").checked(true).render();
        assert!(html.contains("value=\"false\""));
        assert!(html.contains("checked"));
    }

    #[test]
    fn value_from_refills_text_and_checkbox() {
        let mut params = std::collections::BTreeMap::new();
        params.insert("title".to_string(), "Kept".to_string());
        params.insert("published".to_string(), "on".to_string());

        let text = Field::text("title").value_from(&params).render();
        assert!(text.contains("value=\"Kept\""));

        let check = Field::checkbox("published").value_from(&params).render();
        assert!(check.contains("checked"));

        // A password is never refilled from params.
        let pw = Field::password("title").value_from(&params).render();
        assert!(!pw.contains("Kept"));
    }

    #[test]
    fn file_field_renders_input_and_accept() {
        let html = Field::file("avatar")
            .label("Avatar")
            .accept("image/*")
            .required(true)
            .render();
        assert!(html.contains("type=\"file\""));
        assert!(html.contains("name=\"avatar\""));
        assert!(html.contains("accept=\"image/*\""));
        assert!(html.contains("required"));
        assert!(html.contains("Avatar"));
        // `accept` is a file-input thing; other kinds ignore it.
        assert!(
            !Field::text("title")
                .accept("image/*")
                .render()
                .contains("accept=")
        );
    }

    #[test]
    fn file_field_never_renders_a_value() {
        // Browsers ignore (and some reject) a value on file inputs; neither
        // `.value(…)` nor `.value_from(…)` may echo anything back.
        let html = Field::file("avatar").value("cat.png").render();
        assert!(!html.contains("cat.png"));
        let mut params = std::collections::BTreeMap::new();
        params.insert("avatar".to_string(), "cat.png".to_string());
        let html = Field::file("avatar").value_from(&params).render();
        assert!(!html.contains("cat.png"));
    }

    #[test]
    fn multipart_form_carries_its_fields_and_csrf() {
        // A file form must opt into multipart explicitly (`.multipart(true)`); the CSRF
        // hidden field still rides inside it.
        let html = Form::new("/posts")
            .csrf("t")
            .multipart(true)
            .field(Field::text("title"))
            .field(Field::file("avatar"))
            .finish();
        assert!(html.contains("enctype=\"multipart/form-data\""));
        assert!(html.contains("type=\"file\""));
        assert!(html.contains("name=\"_csrf_token\""));
    }

    #[test]
    fn form_without_multipart_stays_urlencoded() {
        let html = Form::new("/posts")
            .csrf("t")
            .field(Field::text("title"))
            .finish();
        assert!(!html.contains("enctype"));
    }

    #[test]
    fn explicit_multipart_forces_the_enctype() {
        let html = Form::new("/x").multipart(true).finish();
        assert!(html.contains("enctype=\"multipart/form-data\""));
    }

    #[test]
    fn textarea_renders_content() {
        let html = Field::textarea("body").value("hello world").render();
        assert!(html.contains("<textarea"));
        assert!(html.contains("hello world"));
    }

    #[test]
    fn humanize_handles_edges() {
        assert_eq!(humanize("first_name"), "First name");
        assert_eq!(humanize("title"), "Title");
        assert_eq!(humanize(""), "");
    }

    // -- The composable builder: .field()/.fieldset()/.html()/.submit()/.actions() --

    #[test]
    fn the_error_list_names_a_field_with_no_input_by_its_title() {
        let mut errors = ValidationErrors::new();
        errors.add("internal_note", "must not say bad");
        errors.add("other_note", "is odd");
        let html = Form::new("/posts")
            .field(Field::text("title"))
            .field_title("internal_note", "Internal note")
            .errors(&errors)
            .finish();
        assert!(
            html.contains("<li>Internal note must not say bad</li>"),
            "{html}"
        );
        // No title: the humanized name, as before.
        assert!(html.contains("<li>Other note is odd</li>"), "{html}");
    }

    #[test]
    fn field_calls_render_in_order() {
        // No format!-ing needed: each .field() call appends in the order it was
        // made, so a re-render keeps the fields in the same order as the source.
        let html = Form::new("/posts")
            .field(Field::text("title"))
            .field(Field::textarea("body"))
            .finish();
        let title_at = html.find(r#"name="title""#).expect("title field");
        let body_at = html.find(r#"name="body""#).expect("body field");
        assert!(title_at < body_at, "fields out of order: {html}");
    }

    #[test]
    fn submit_appends_a_button_and_finishes_the_form() {
        let html = Form::new("/posts")
            .field(Field::text("title"))
            .submit("Save");
        assert!(html.starts_with("<form"));
        assert!(html.ends_with("</form>"));
        assert!(html.contains(r#"<button type="submit">Save</button>"#));
        // The button comes after the field, not before.
        let title_at = html.find(r#"name="title""#).unwrap();
        let button_at = html.find("<button").unwrap();
        assert!(title_at < button_at);
    }

    #[test]
    fn submit_label_is_escaped() {
        // A crafted label can't break out of the button's text content.
        let html = Form::new("/x").submit("Save</button><script>");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
    }

    #[test]
    fn actions_composes_a_submit_button_with_a_cancel_link() {
        let html = Form::new("/posts/1")
            .field(Field::text("title"))
            .actions(|row| row.submit("Save").link("/posts/1", "Cancel"));
        assert!(html.contains(r#"<button type="submit">Save</button>"#));
        assert!(html.contains(r#"<a href="/posts/1">Cancel</a>"#));
        // The submit button precedes the cancel link, matching call order.
        let save_at = html.find("Save").unwrap();
        let cancel_at = html.find("Cancel").unwrap();
        assert!(save_at < cancel_at);
    }

    #[test]
    fn actions_link_href_and_label_are_escaped() {
        let html = Form::new("/x").actions(|row| row.link("/x?a=\"b", "<script>"));
        assert!(html.contains(r#"href="/x?a=&quot;b""#), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
    }

    #[test]
    fn actions_button_is_not_type_submit() {
        // A .button() is for a client-side action (e.g. rush-click), never this
        // form's own submit — it must not carry type="submit".
        let html = Form::new("/x").actions(|row| row.button("Preview"));
        assert!(html.contains(r#"<button type="button">Preview</button>"#));
        assert!(!html.contains(r#"type="submit""#));
    }

    #[test]
    fn fieldset_wraps_its_fields_and_renders_the_legend() {
        let html = Form::new("/orders")
            .fieldset(|address| {
                address
                    .legend("Shipping address")
                    .field(Field::text("street"))
                    .field(Field::text("city"))
            })
            .finish();
        assert!(html.contains("<fieldset>"));
        assert!(html.contains("<legend>Shipping address</legend>"));
        assert!(html.contains(r#"name="street""#));
        assert!(html.contains(r#"name="city""#));
        // Both fields land inside the fieldset, not after it.
        let fieldset_close = html.find("</fieldset>").unwrap();
        let city_at = html.find(r#"name="city""#).unwrap();
        assert!(city_at < fieldset_close);
    }

    #[test]
    fn fieldset_without_a_legend_omits_the_legend_tag() {
        let html = Form::new("/x")
            .fieldset(|fs| fs.field(Field::text("a")))
            .finish();
        assert!(html.contains("<fieldset>"));
        assert!(!html.contains("<legend>"));
    }

    #[test]
    fn fieldset_legend_is_escaped() {
        let html = Form::new("/x")
            .fieldset(|fs| fs.legend("<script>").field(Field::text("a")))
            .finish();
        assert!(!html.contains("<legend><script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
    }

    #[test]
    fn dangerous_schemes_render_as_hash_in_action_link_and_hx() {
        let html = Form::new("javascript:alert(1)").hx().finish();
        assert!(html.contains(r##"action="#""##), "{html}");
        assert!(html.contains(r##"hx-post="#""##), "{html}");
        assert!(!html.contains("javascript"), "{html}");
        let row = Form::new("/x").actions(|r| r.link(" JaVa\tScript:alert(1)", "Go"));
        assert!(row.contains(r##"<a href="#">Go</a>"##), "{row}");
        let ok = Form::new("https://example.com/x").actions(|r| r.link("mailto:a@b.c", "Mail"));
        assert!(ok.contains(r#"action="https://example.com/x""#), "{ok}");
        assert!(ok.contains(r#"href="mailto:a@b.c""#), "{ok}");
    }

    #[test]
    fn colonless_entity_spellings_pass_the_filter_but_render_escaped() {
        // `sanitize_url` sees no colon in these, so it lets them through; what keeps them inert
        // is that every builder escapes `&` after filtering, so the browser decodes the
        // attribute back to the literal text, a relative path, never `javascript:`.
        for url in [
            "javascript&colon;alert(1)",
            "javascript&#58;alert(1)",
            "javascript&#x3A;x",
        ] {
            let html = Form::new(url).hx().actions(|r| r.link(url, "Go"));
            let amp = url.replacen('&', "&amp;", 1);
            assert!(html.contains(&format!(r#"action="{amp}""#)), "{html}");
            assert!(html.contains(&format!(r#"hx-post="{amp}""#)), "{html}");
            assert!(html.contains(&format!(r#"href="{amp}""#)), "{html}");
            assert!(!html.contains(&format!(r#""{url}""#)), "{html}");
        }
    }

    #[test]
    fn html_appends_raw_markup_between_fields() {
        // A hand-rolled fragment (help text, a divider) between two fields, exactly
        // where it was inserted in the chain — the escape hatch for markup that
        // isn't a field, not a way around escaping field values.
        let html = Form::new("/x")
            .field(Field::text("a"))
            .html(SafeHtml::from_trusted("<hr>"))
            .field(Field::text("b"))
            .finish();
        let hr_at = html.find("<hr>").unwrap();
        let a_at = html.find(r#"name="a""#).unwrap();
        let b_at = html.find(r#"name="b""#).unwrap();
        assert!(a_at < hr_at && hr_at < b_at, "{html}");
    }

    #[test]
    fn finish_with_no_fields_still_yields_a_well_formed_form() {
        let html = Form::new("/x").csrf("t").finish();
        assert!(html.starts_with("<form"));
        assert!(html.ends_with("</form>"));
        assert!(html.contains("name=\"_csrf_token\""));
    }
}
