# ADR 0036 - The words of the built-in pages are translatable

- Status: **accepted** (2026-12-10), as part of the fourth dogfood run fixes.
- Evidence: `scratch-pos4/COMPARISON.md`, R4-12 and R4-23.

## 1. Context

`onrush-i18n` translated the copy of the app, the validation messages and the error pages. It
stopped there. The derived pages, the admin pages, the default flash texts, the buttons, the
column titles and strings such as `(hidden)` and `Download CSV` were English only. A Polish
shop had to eject every page. `Conn` also gave no access to the request headers, so the app read
`?locale=` and not `Accept-Language`.

The default action flash was `Open done.`. The index heading of a nested resource was the mount
(`Lines`), not the title of the resource.

## 2. Decision

### 2.1 One resolver for every page that onrush renders

The error pages already have a resolver: `ErrorPages::locale(&RequestHead) -> Option<ErrorLocale>`.
`onrush_i18n::error_pages_locale(i18n)` implements it. It reads `?locale=`, the `locale` cookie and
`Accept-Language`, in that order, the same as the `Translator` extractor.

`Conn` now keeps the `RequestHead` and uses that one resolver:

- `conn.header(name)`, `conn.headers()`, `conn.accept_language()` and `conn.request_head()` read the
  request. They return the request as it arrived, before any `nest` rewrote the URI.
- `conn.locale()` is the `ErrorLocale` of the request. onrush resolves it on first use, once for
  each request.
- `conn.t(key)` and `conn.t_with(key, args)` give a built-in text.

Rejected: a second resolver for the derived pages. Two resolvers can disagree, and an app would
install both.

Rejected: a new `Conn::header` that returns the whole `HeaderMap` only. A small `Option<&str>`
accessor is the common need, and the map stays reachable.

### 2.2 One table of English defaults

`onrush::web::copy::COPY` lists every built-in text as `(key, English default)`. The docs list the
same keys, and a test keeps both in step. The message id in a Fluent catalogue is `onrush-<key>`
with dashes for underscores. This is the convention of the validation and error-page keys.

A placeholder is `{name}`. Plain substitution fills it after the lookup. This is how the
`{limit}` of the error pages works, and `ErrorLocale` has no other channel. A text that counts
has two keys (`..._one`, `..._many`). The cost is that a language with three plural forms
cannot be exact. The gain is that `onrush-web` needs no i18n library.

A missing key keeps the English default. onrush parses the catalogue once at boot. A lookup is a
map read, and the resolver runs once for each request, lazily. In development, the resolver of
`onrush-i18n` writes one warning for each missing message of a language other than English.

### 2.3 Templates read `rush_ui`

Each built-in page context has `rush_ui`: a map of the words that the page prints. The templates
print `{{ rush_ui.download_csv }}` and no English literal. `rush eject` copies these templates, so
an ejected page uses the same keys.

`rush_ui` is a reserved key. `extend_context` cannot add it. The name has the `rush_` prefix, as
`rush_origin` and `rush_time_zone` have, so that it does not meet an app key.

Rejected: a `t()` template function for the built-in pages. It needs `onrush-i18n` in every app
that renders a derived page, and an ejected page would not work without it.

### 2.4 Names of resources, columns and actions

`#[rush(title = "..")]` stays the default. A catalogue replaces it for one locale:
`onrush-resource-<resource>-title`, `-plural`, `-field-<column>`, `-action-<action>` and
`-action-<action>-done`. `<resource>` is the model name in snake case. The key is built from the
model name, not from the mount, because the model name does not change when the app moves a mount.

Two names can map to one message id. The model `OrderField` with `title` and the model `Order`
with the column `title` both give `onrush-resource-order-field-title`. The done text of the action
`close` and the label of an action named `close_done` both give
`onrush-resource-order-action-close-done`. We accept this: the names that collide are unusual, and
a Fluent identifier has no other separator that keeps the key readable.

### 2.5 Default texts

- The flash of an action without `done = ".."` is `Done: {action}.` (`Done: open.`). It does not
  repeat the title: the page already shows it.
- The flash of a bulk action is `Done: {action} (3 records).`.
- A nested resource with an explicit `title` names its list by the plural of the title
  (`Order lines`), not by its mount (`Lines`). A catalogue entry replaces the plural where the
  English rule is wrong.

## 3. Out of scope

- The authentication pages (`onrush:auth/*`). They have their own templates: eject them and use
  `t()`.
- The CSV header: it prints the `title` of a column as the app declared it.
- Text that the data layer produces (a validation message, `409` reasons). The validation
  messages have their own keys (`Translator::localize_errors`).
- The labels of the actors in the admin picker: they are data.
