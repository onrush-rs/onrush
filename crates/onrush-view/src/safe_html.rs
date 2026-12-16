//! [`SafeHtml`]: finished, already-escaped markup that a template prints as-is.

use std::fmt;
use std::ops::Deref;

use axum::response::{Html, IntoResponse, Response};
use minijinja::Value;
use serde::{Serialize, Serializer};

/// HTML the framework has already escaped — what the [`Form`](crate::form::Form) and
/// [`Field`](crate::form::Field) terminal builders, the `htmx` script/flash helpers and
/// `live_container`/`live_render` return.
///
/// It exists so the escaping decision is made once, by the builder, instead of by the
/// template author: put it in a context (`context! { form => form }`) and print it with
/// plain `{{ form }}` — no `| safe` and no wrapper. It is not a
/// way to bless user input: build one only from markup you escaped yourself.
/// [`SafeHtml::from_trusted`] is the one spelling for raw markup, and the one to grep for;
/// the old `templating::safe(..)` is gone.
///
/// It reads like the string it wraps: [`Display`](fmt::Display), `Deref<Target = str>` (so
/// `html.contains(..)` and `&html` as `&str` work), `From<SafeHtml> for String`, and
/// [`IntoResponse`] (an `text/html` body). Not named `Html`: the prelude's `Html` is axum's.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SafeHtml(String);

impl SafeHtml {
    /// Wrap markup that is **already escaped**. Nothing is checked or escaped here.
    pub fn from_trusted(html: impl Into<String>) -> Self {
        SafeHtml(html.into())
    }

    /// The markup as a `&str`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The markup as an owned `String`.
    pub fn into_string(self) -> String {
        self.0
    }

    /// Append `other`. Both sides are already-escaped markup, so the result is too.
    pub fn push(&mut self, other: &SafeHtml) {
        self.0.push_str(&other.0);
    }

    /// Join already-escaped fragments, in order, into one: `SafeHtml::concat([banner, form])`.
    /// The same as `collect::<SafeHtml>()`. Concatenating safe markup stays safe, which is
    /// why this takes `SafeHtml` and not strings: a `String` part would have to go through
    /// [`from_trusted`](Self::from_trusted) first, where the decision is visible.
    pub fn concat(parts: impl IntoIterator<Item = SafeHtml>) -> SafeHtml {
        parts.into_iter().collect()
    }
}

impl FromIterator<SafeHtml> for SafeHtml {
    fn from_iter<I: IntoIterator<Item = SafeHtml>>(iter: I) -> Self {
        let mut out = String::new();
        for part in iter {
            out.push_str(&part.0);
        }
        SafeHtml(out)
    }
}

impl fmt::Display for SafeHtml {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Deref for SafeHtml {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for SafeHtml {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<SafeHtml> for String {
    fn from(html: SafeHtml) -> String {
        html.0
    }
}

impl PartialEq<str> for SafeHtml {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for SafeHtml {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for SafeHtml {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl From<SafeHtml> for Value {
    fn from(html: SafeHtml) -> Value {
        Value::from_safe_string(html.0)
    }
}

/// Serializes through minijinja's own `Value`, which carries the "already safe" mark when
/// the serializer is minijinja's (a `context!`/`render` context) and is a plain string
/// everywhere else (JSON).
impl Serialize for SafeHtml {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Value::from_safe_string(self.0.clone()).serialize(serializer)
    }
}

impl IntoResponse for SafeHtml {
    fn into_response(self) -> Response {
        Html(self.0).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::{Environment, context};

    #[test]
    fn prints_unescaped_in_a_template_without_the_safe_filter() {
        // A `.html` template name turns autoescaping on, as in the app engine.
        let mut env = Environment::new();
        env.add_template("t.html", "{{ h }}").unwrap();
        let tmpl = env.get_template("t.html").unwrap();
        let html = SafeHtml::from_trusted("<b>x</b>");
        // Through `context!` (`Into<Value>`)…
        assert_eq!(
            tmpl.render(context! { h => html.clone() }).unwrap(),
            "<b>x</b>"
        );
        // …and through `Value::from_serialize`, which `page_template` uses for any Serialize ctx.
        let ctx = Value::from_serialize(std::collections::BTreeMap::from([("h", html)]));
        assert_eq!(tmpl.render(ctx).unwrap(), "<b>x</b>");
        // A plain String is still escaped (the contrast the type exists for).
        assert_eq!(
            tmpl.render(context! { h => "<b>x</b>" }).unwrap(),
            "&lt;b&gt;x&lt;&#x2f;b&gt;"
        );
    }

    #[test]
    fn a_none_prints_nothing_in_the_app_engine() {
        let mut env = crate::templating::base_environment();
        env.add_template("t.html", "[{{ h }}]").unwrap();
        let tmpl = env.get_template("t.html").unwrap();
        let ctx = |h: Option<SafeHtml>| {
            Value::from_serialize(std::collections::BTreeMap::from([("h", h)]))
        };
        let some = Some(SafeHtml::from_trusted("<b>x</b>"));
        assert_eq!(tmpl.render(ctx(some)).unwrap(), "[<b>x</b>]");
        assert_eq!(tmpl.render(ctx(None)).unwrap(), "[]");
        // `context!` takes an `Option` the same way, whatever its type.
        let none: Option<SafeHtml> = None;
        assert_eq!(tmpl.render(context! { h => none }).unwrap(), "[]");
        let none_str: Option<String> = None;
        assert_eq!(tmpl.render(context! { h => none_str }).unwrap(), "[]");
        let none_int: Option<i64> = None;
        assert_eq!(tmpl.render(context! { h => none_int }).unwrap(), "[]");
        // A value that is not `none` still prints, and still escapes.
        assert_eq!(tmpl.render(context! { h => 0 }).unwrap(), "[0]");
        assert_eq!(tmpl.render(context! { h => "<i>" }).unwrap(), "[&lt;i&gt;]");
        // The placeholder that the docs give: `default` does not replace a `none`.
        env.add_template(
            "p.html",
            r#"[{{ h if h is not none else "-" }}|{{ h | default("-") }}]"#,
        )
        .unwrap();
        let p = env.get_template("p.html").unwrap();
        assert_eq!(p.render(context! { h => none_int }).unwrap(), "[-|]");
        assert_eq!(p.render(context! { h => 3 }).unwrap(), "[3|3]");
    }

    #[test]
    fn fragments_join_in_order_and_stay_safe() {
        let a = SafeHtml::from_trusted("<i>a</i>");
        let b = SafeHtml::from_trusted("<b>b</b>");
        assert_eq!(SafeHtml::concat([a.clone(), b.clone()]), "<i>a</i><b>b</b>");
        let collected: SafeHtml = vec![a.clone(), b.clone()].into_iter().collect();
        assert_eq!(collected, "<i>a</i><b>b</b>");
        let mut grown = a.clone();
        grown.push(&b);
        assert_eq!(grown, collected);
        assert_eq!(SafeHtml::concat([]), "");
        // The join is still a SafeHtml: a template prints it unescaped.
        let mut env = Environment::new();
        env.add_template("t.html", "{{ h }}").unwrap();
        let out = env
            .get_template("t.html")
            .unwrap()
            .render(context! { h => grown })
            .unwrap();
        assert_eq!(out, "<i>a</i><b>b</b>");
    }

    #[test]
    fn behaves_like_the_string_it_wraps() {
        let html = SafeHtml::from_trusted("<p>hi</p>");
        assert!(html.contains("hi"));
        assert_eq!(html.to_string(), "<p>hi</p>");
        assert_eq!(String::from(html.clone()), "<p>hi</p>");
        assert_eq!(serde_json::to_string(&html).unwrap(), r#""<p>hi</p>""#);
        assert!(html == "<p>hi</p>");
    }
}
