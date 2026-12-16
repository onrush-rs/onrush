//! The words onrush prints on its own pages: one table, one lookup.
//!
//! The derived pages, the admin pages and the default flash texts print English by default.
//! Each text has a **key** and an English default in [`COPY`], the one list of them. An app
//! that installs a locale resolver (`Onrush::error_pages(..)` with `ErrorPages::locale`, which
//! `onrush_i18n::error_pages_locale` provides) can translate any of them: the resolver gets the
//! key, and `None` keeps the English default. `onrush-i18n` reads the message `onrush-<key>`,
//! with dashes for underscores.
//!
//! A text may hold `{placeholders}`. Plain substitution fills them after the lookup, so a
//! translation puts each one where its grammar needs it. In an `.ftl` file, write a
//! placeholder as `{"{name}"}`.
//!
//! An app can also rename a resource, a column and an action per locale. The keys are in
//! [`resource_key`]. The `title = ".."` of a column and of a struct stay the default.
//!
//! The keys are listed in `docs/src/i18n.md`. A test keeps that list and [`COPY`] in step.

use std::collections::BTreeMap;

use crate::error::ErrorLocale;
use crate::extract::Conn;

pub use onrush_view::copy::{COPY, english};

/// The key that names one thing of a resource, for a per-resource override.
///
/// `resource` is the model name (`OrderLine`), `rest` the part after it:
///
/// | `rest` | Names | Default |
/// |---|---|---|
/// | `title` | the singular name in headings and flashes | `#[rush(title = "..")]`, else `Order line` |
/// | `plural` | the name of the list | the mount, humanized |
/// | `field_<name>` | a column title | `#[rush(title = "..")]`, else the humanized column |
/// | `action_<name>` | the button of an action | the humanized action |
///
/// `resource_key("OrderLine", "field_unit_price")` is `resource_order_line_field_unit_price`,
/// and `onrush-resource-order-line-field-unit-price` in a Fluent catalogue.
pub fn resource_key(resource: &str, rest: &str) -> String {
    format!("resource_{}_{rest}", snake(resource))
}

/// `OrderLine` -> `order_line`. An acronym stays one word: `HTTPServer` -> `http_server`.
pub(crate) fn snake(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_uppercase() {
            let prev = i.checked_sub(1).map(|p| chars[p]);
            let next = chars.get(i + 1);
            let starts_word = match prev {
                None | Some('_') => false,
                Some(p) if p.is_lowercase() || p.is_ascii_digit() => true,
                Some(p) => p.is_uppercase() && next.is_some_and(|n| n.is_lowercase()),
            };
            if starts_word {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// `locale.t(..)` for a built-in key, with `args` filled in.
pub(crate) fn text(locale: &ErrorLocale, key: &str, args: &[(&str, &str)]) -> String {
    match english(key) {
        Some(default) => locale.t_with(key, default, args),
        None => {
            // A typo in app code (`conn.t("dowload_csv")`) must not end the request. The key
            // prints as it is, and development names it.
            if onrush_core::error::dev_mode() {
                tracing::warn!(
                    key,
                    "`{key}` is neither an app message nor a built-in text key (see onrush::web::copy::COPY): the page prints the key"
                );
            }
            key.to_string()
        }
    }
}

/// The texts of `keys` in `locale`, by key.
pub(crate) fn ui_map(locale: &ErrorLocale, keys: &[&str]) -> BTreeMap<String, String> {
    keys.iter()
        .map(|k| ((*k).to_string(), text(locale, k, &[])))
        .collect()
}

/// The words of the admin chrome (the actor banner and the picker).
pub(crate) const ADMIN_KEYS: &[&str] = &[
    "admin_act_anonymous",
    "admin_act_as",
    "admin_act_as_user_id",
    "admin_acting_actor",
    "admin_acting_as",
    "admin_anonymous",
    "admin_back_to_parent",
    "admin_impersonating",
    "admin_reset_to_myself",
    "admin_switch",
    "admin_title",
    "admin_user_id_hint",
    "admin_you_are",
];

impl Conn {
    /// The locale of this request, resolved on first use.
    ///
    /// It is the one that error pages use: the `ErrorPages::locale` that the app installed
    /// (`onrush_i18n::error_pages_locale` negotiates `?locale=`, the `locale` cookie and
    /// `Accept-Language`), else English. [`ErrorLocale::tag`] is the language tag.
    pub fn locale(&self) -> &ErrorLocale {
        self.locale_arc()
    }

    /// [`locale`](Self::locale), as a shared handle that outlives the borrow of the `Conn`. A
    /// live view takes it for its first paint (`conn.live` does).
    pub fn locale_shared(&self) -> std::sync::Arc<ErrorLocale> {
        std::sync::Arc::clone(self.locale_arc())
    }

    /// [`locale`](Self::locale), shared: the page helpers keep it while they build a table.
    pub(crate) fn locale_arc(&self) -> &std::sync::Arc<ErrorLocale> {
        self.locale_cell().get_or_init(|| {
            std::sync::Arc::new(crate::error_pages::resolve_locale(
                self.state(),
                self.request_head(),
            ))
        })
    }

    /// A text in the locale of the request. It resolves two key spaces:
    ///
    /// 1. A **built-in text**: a key of [`COPY`], such as `login_required`. It reads the chrome
    ///    catalogue (`onrush-login-required`), else its English default.
    /// 2. Any other key is a **message of the app catalogue**, by its full Fluent id
    ///    (`orders-paid`). Use [`t_with`](Self::t_with) to fill its `{ $n }` placeholders.
    ///
    /// The built-in keys use `snake_case`, so an app id with a hyphen never meets one. With no
    /// catalogue, a built-in key gives the English default. A key that is in neither space
    /// prints as it is (development logs a warning): a typo never ends the request.
    ///
    /// ```ignore
    /// // `ignore`: needs a request.
    /// conn.flash(Flash::Info, &conn.t("login_required"));   // built-in
    /// conn.flash(Flash::Info, &conn.t("clinic-welcome"));   // app catalogue
    /// ```
    pub fn t(&self, key: &str) -> String {
        self.t_with(key, &[])
    }

    /// [`t`](Self::t) with arguments. An app message fills its `{ $name }` placeholders. A
    /// built-in text takes a plain `{name}` substitution for each of `args`.
    pub fn t_with(&self, key: &str, args: &[(&str, &str)]) -> String {
        // A built-in key never asks the app catalogue: that lookup would log a miss.
        if english(key).is_none()
            && let Some(found) = self.locale().message(key, args)
        {
            return found;
        }
        text(self.locale(), key, args)
    }

    /// A built-in text only (a key of [`COPY`]). The derived pages use it, so an app message
    /// with the same id never replaces the chrome.
    pub(crate) fn t_builtin(&self, key: &str) -> String {
        text(self.locale(), key, &[])
    }

    /// [`t_builtin`](Self::t_builtin) with a plain `{name}` substitution for each of `args`.
    pub(crate) fn t_builtin_with(&self, key: &str, args: &[(&str, &str)]) -> String {
        text(self.locale(), key, args)
    }

    /// The texts of `keys`, by key: what the built-in page templates read as `rush_ui`.
    pub(crate) fn ui(&self, keys: &[&str]) -> BTreeMap<String, String> {
        ui_map(self.locale(), keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A typo in a key prints the key: it never panics the request, not even in a debug build.
    #[test]
    fn an_unknown_key_prints_the_key() {
        assert_eq!(
            text(&ErrorLocale::default(), "no_such_key", &[]),
            "no_such_key"
        );
    }

    #[test]
    fn the_table_is_sorted_and_free_of_duplicates() {
        for pair in COPY.windows(2) {
            assert!(pair[0].0 < pair[1].0, "{} before {}", pair[0].0, pair[1].0);
        }
    }

    #[test]
    fn a_resource_key_is_snake_case() {
        assert_eq!(
            resource_key("OrderLine", "field_unit_price"),
            "resource_order_line_field_unit_price"
        );
        assert_eq!(snake("HTTPServer"), "http_server");
        assert_eq!(snake("Item"), "item");
        assert_eq!(snake("SKUCode2Line"), "sku_code2_line");
        assert_eq!(english("download_csv"), Some("Download CSV"));
        assert_eq!(english("nope"), None);
    }

    /// The key list of the guide and the table say the same.
    #[test]
    fn the_guide_lists_every_key() {
        let guide = include_str!("../../../docs/src/i18n.md");
        for (key, default) in COPY {
            let id = format!("onrush-{}", key.replace('_', "-"));
            assert!(
                guide.contains(&format!("| `{id}` | {default} |")),
                "{id}: {default}"
            );
        }
    }
}
