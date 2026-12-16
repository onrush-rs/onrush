# The default locale. onrush-web's built-in error-page strings already have an
# English default baked in (`crates/onrush-web/src/error.rs`'s `locale.t("key",
# "English fallback")` calls), so this catalog only needs to exist — it doesn't
# need every `onrush-<key>` id repeated in English. `pl/main.ftl` carries the
# translations that actually exercise `error_pages_locale`.

# The words of the live reactions widget. A message that a catalogue lacks falls back to the
# English text in `Reactions::mount`.
blog-reaction-one = reaction
blog-reaction-other = reactions
