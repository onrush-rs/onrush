# Polish translations for onrush-web's *own* built-in error/CSRF/404 page copy —
# the `onrush-<key>` convention `onrush_i18n::I18n::localize_errors` also uses for
# validation messages (docs/src/i18n.md). Only a few keys are translated here;
# `error_pages_locale` falls back to the English default baked into
# `crates/onrush-web/src/error.rs` for anything not listed. Try
# `GET /posts/999999?locale=pl` (or an `Accept-Language: pl` header) — a 404
# through the framework's generic error page. This does *not* cover the blog's
# own inline `/posts/new` form-validation UI, which is a separate,
# English-hardcoded render path.
onrush-please-fix-the-following = Popraw poniższe błędy
onrush-something-went-wrong = Coś poszło nie tak
onrush-input-not-saved = Twoje dane nie zostały zapisane
onrush-go-back = ← Wróć
onrush-back-home = ← Strona główna
onrush-page-not-found = Nie znaleziono strony.
onrush-method-not-allowed = Metoda niedozwolona.
onrush-not-implemented = Ta akcja nie jest zaimplementowana.

# The words of the live reactions widget (`Reactions::mount` reads them with `socket.locale()`).
blog-reaction-one = reakcja
blog-reaction-other = reakcji
