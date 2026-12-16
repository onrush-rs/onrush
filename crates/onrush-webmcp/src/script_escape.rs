//! [`escape_json_for_inline_script`] — the one function standing between an attacker-controlled
//! tool name/description/schema and script injection in every app that uses this crate.
//!
//! [`crate::registry::WebMcpRegistry::script`] embeds the tool table as a JSON literal inside a
//! JavaScript bootstrap that the app splices, verbatim, into a `<script>` element. Three things
//! about that placement each independently allow a JSON string — valid, unremarkable JSON — to
//! break out of the context it's embedded in if left unescaped:
//!
//! 1. **The HTML tokenizer, not the JS parser, decides where `<script>` ends.** While the
//!    tokenizer is in the "script data state" it is scanning for the literal (ASCII
//!    case-insensitive) byte sequence `</script` — it has no idea it's looking at JSON inside a
//!    JS string literal; it just ends the element the instant those bytes appear anywhere in
//!    the text. A tool description containing `</script><script>alert(1)</script>` would end
//!    the *real* script early and have the rest parsed as fresh HTML/script content — a
//!    reflected-XSS payload authored entirely in application data (a tool name an admin typed,
//!    a description read from a CMS field feeding a generated tool table), never in code.
//! 2. **`<!--` inside script data flips the tokenizer into "script data escaped state"**,
//!    which changes how `</script` is recognized until a matching `-->` is seen — a well-known
//!    technique for smuggling a real closing tag past a naive `</script`-only filter by hiding
//!    it inside (or immediately after) a bogus HTML comment open. Escaping `<!--` on its own,
//!    independent of the `</script` case, closes that smuggling route.
//! 3. **U+2028 (LINE SEPARATOR) and U+2029 (PARAGRAPH SEPARATOR) are legal, unescaped
//!    characters inside a JSON string** (JSON only requires escaping `"`, `\`, and control
//!    characters below U+0020) but are *raw line terminators* inside an ordinary JS string
//!    literal (not a template literal) — `LineTerminator` production, ECMA-262 — where an
//!    unescaped one is a syntax error. `serde_json::to_string` happily emits either character
//!    literally, so "valid JSON" and "valid JS source text" are not the same claim, and treating
//!    them as interchangeable breaks the very first tool description that happens to contain
//!    one.
//!
//! [`escape_json_for_inline_script`] fixes all three **without touching the JSON's meaning**:
//! every fix inserts characters both a JS string literal *and* `JSON.parse` already treat as
//! no-ops (an escaped `/`, or a `\uXXXX` escape — see the `<!--` case below for why it's a
//! `\uXXXX` escape and not the shorter `\!`), so the string a JS `JSON.parse` (or a plain string
//! literal) sees at runtime is byte-for-byte the original JSON, while the bytes an HTML
//! tokenizer sees while scanning script data no longer contain any of the three trigger
//! sequences.

/// Escape `json` (the output of `serde_json::to_string`/`to_string_pretty`, or any other valid
/// JSON text) so it is safe to splice, verbatim, into JavaScript source that itself sits inside
/// an HTML `<script>` element.
///
/// Three transforms, applied in one left-to-right scan (see the module doc for why each is
/// needed):
///
/// - Every case-insensitive occurrence of `</script` has a backslash inserted between `<` and
///   `/` (`</script` -> `<\/script`). `\/` is a legal JS string escape that evaluates to `/`, so
///   the string's *value* is unchanged; the HTML tokenizer scanning for the literal bytes
///   `</script` no longer finds them.
/// - Every occurrence of `<!--` has its `!` replaced with the `\u0021` escape
///   (`<!--` -> `<\u0021--`). An
///   earlier version of this function used `\!` instead (`!` is not one of JS's recognized
///   single-character escapes, so per the `NonEscapeCharacter` production it evaluates to the
///   literal `!` in a JS string literal) — but `\!` is **not** one of JSON's eight legal string
///   escapes, so that output was no longer valid JSON, breaking the documented `JSON.parse`
///   path this function's own doc promises byte-for-byte fidelity for. `\uXXXX` is a legal
///   escape in both JSON strings and JS string literals, so it fixes the HTML tokenizer trigger
///   the same way while staying valid under either reader.
/// - Every U+2028/U+2029 becomes a `\u2028`/`\u2029` escape — a no-op for JSON's own meaning,
///   and the standard fix for the "JSON is not a subset of JS string literals" gap described
///   above.
///
/// Nothing else in `json` is touched: quotes, backslashes, and every other byte JSON already
/// escapes are passed through unchanged, and this function is idempotent-adjacent in the sense
/// that none of its three insertions ever create a *new* occurrence of any of the three trigger
/// patterns (a lone inserted `\` is never itself part of `</script`, `<!--`, or a line
/// separator).
pub fn escape_json_for_inline_script(json: &str) -> String {
    let chars: Vec<char> = json.chars().collect();
    let mut out = String::with_capacity(json.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\u{2028}' => {
                out.push_str("\\u2028");
                i += 1;
            }
            '\u{2029}' => {
                out.push_str("\\u2029");
                i += 1;
            }
            '<' if matches_ascii_ci(&chars, i, "</script") => {
                out.push('<');
                out.push('\\');
                i += 1; // the rest ("/script...") is pushed verbatim by later iterations
            }
            '<' if matches_ascii_ci(&chars, i, "<!--") => {
                out.push('<');
                out.push_str("\\u0021"); // "!", escaped so the output stays valid JSON too
                i += 2; // skip the literal '<' and '!'; "--" is pushed verbatim by later iterations
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Whether `chars[i..]` starts with `pattern`, comparing ASCII letters case-insensitively (as
/// HTML tag-name matching does) and every other character exactly.
fn matches_ascii_ci(chars: &[char], i: usize, pattern: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    if i + pattern.len() > chars.len() {
        return false;
    }
    chars[i..i + pattern.len()]
        .iter()
        .zip(pattern.iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_json_passes_through_unchanged() {
        let json = r#"{"name":"search_posts","description":"Search posts"}"#;
        assert_eq!(escape_json_for_inline_script(json), json);
    }

    #[test]
    fn lowercase_closing_script_tag_is_broken_up() {
        let json = r#"{"description":"</script><script>alert(1)</script>"}"#;
        let escaped = escape_json_for_inline_script(json);
        assert!(!escaped.contains("</script"));
        assert!(escaped.contains(r"<\/script"));
    }

    #[test]
    fn uppercase_and_mixed_case_closing_script_tags_are_also_broken_up() {
        for payload in ["</SCRIPT>", "</ScRiPt>", "</Script >"] {
            let json = format!(r#"{{"d":"{payload}"}}"#);
            let escaped = escape_json_for_inline_script(&json);
            assert!(
                !contains_closing_script_tag_ci(&escaped),
                "escaped output still contains a closing script tag: {escaped:?}"
            );
        }
    }

    /// Whether `s` contains an un-broken, case-insensitive `</script` sequence — used to assert
    /// the *absence* of the exact trigger the HTML tokenizer scans for, independent of how this
    /// module happens to encode the break.
    fn contains_closing_script_tag_ci(s: &str) -> bool {
        let lower = s.to_ascii_lowercase();
        lower.contains("</script")
    }

    #[test]
    fn html_comment_open_is_broken_up() {
        let json = r#"{"d":"<!--<script>alert(1)</script>-->"}"#;
        let escaped = escape_json_for_inline_script(json);
        assert!(!escaped.contains("<!--"));
        assert!(escaped.contains("<\\u0021--"));
    }

    #[test]
    fn the_escaped_output_stays_valid_json() {
        // Regression test: an earlier version emitted `<\!--`, which is not valid JSON (`\!` is
        // not one of JSON's eight legal string escapes) — breaking this module's own documented
        // `JSON.parse` guarantee the first time a description contained `<!--`. `\uXXXX` is
        // legal JSON, so the escaped text must still parse.
        let json = r#"{"d":"<!--x-->"}"#;
        let escaped = escape_json_for_inline_script(json);
        let parsed: serde_json::Value =
            serde_json::from_str(&escaped).expect("escaped output must still be valid JSON");
        assert_eq!(parsed["d"], "<!--x-->");
    }

    #[test]
    fn line_separator_is_escaped() {
        let json = "{\"d\":\"a\u{2028}b\"}";
        let escaped = escape_json_for_inline_script(json);
        assert!(!escaped.contains('\u{2028}'));
        assert!(escaped.contains("\\u2028"));
    }

    #[test]
    fn paragraph_separator_is_escaped() {
        let json = "{\"d\":\"a\u{2029}b\"}";
        let escaped = escape_json_for_inline_script(json);
        assert!(!escaped.contains('\u{2029}'));
        assert!(escaped.contains("\\u2029"));
    }

    #[test]
    fn a_lone_less_than_sign_is_left_alone() {
        let json = r#"{"d":"1 < 2"}"#;
        assert_eq!(escape_json_for_inline_script(json), json);
    }

    #[test]
    fn back_to_back_closing_script_tags_are_each_escaped() {
        // A naive scan that skips past a matched pattern by more than one character could miss
        // an overlapping/adjacent second occurrence — check several in a row survive.
        let json = r#"{"d":"</script></script></script>"}"#;
        let escaped = escape_json_for_inline_script(json);
        assert!(!contains_closing_script_tag_ci(&escaped));
        assert_eq!(escaped.matches(r"<\/script").count(), 3);
    }

    #[test]
    fn escaping_is_stable_under_a_second_pass() {
        // Running the escaper twice must not find new trigger sequences to escape — the
        // backslash it inserts is never itself part of one of the three patterns.
        let json = r#"{"d":"</script><!--x y"}"#;
        let once = escape_json_for_inline_script(json);
        let twice = escape_json_for_inline_script(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn quotes_and_backslashes_already_escaped_by_json_are_untouched() {
        let json = r#"{"d":"a \"quoted\" \\ value"}"#;
        assert_eq!(escape_json_for_inline_script(json), json);
    }
}
