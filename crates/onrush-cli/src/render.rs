//! The tiny substitution engine behind `templates/`.
//!
//! The generators emit Rust, HTML, Dockerfiles and Markdown. Holding those bodies
//! in `format!` raw strings meant every literal `{` in the emitted text had to be
//! written `{{` — and the emitted text is *full* of them: Rust blocks, and minijinja
//! `{{ … }}` tags which come out as `{{{{ … }}}}`. That escaping is invisible until
//! it is wrong, so the substantial bodies live in `crates/onrush-cli/templates/`
//! instead, spliced with `__UPPER_SNAKE__` placeholders that no host language
//! claims. `include_str!` pulls each one in at compile time, [`render`] fills it in.
//!
//! The one thing that relocation costs is the compiler: a typo'd `format!` argument
//! is a build error, a typo'd placeholder would not be. [`render`] buys that back by
//! **panicking on any `__NAME__` it was not given a value for** (and on any value it
//! was given that the template never asks for). Every generator is covered by the
//! tests in `generators`/`gen_auth`, so a mismatch fails the suite rather than
//! reaching a user's scaffold.
//!
//! Detection is inline — during the scan, at the exact placeholder — rather than a
//! sweep over the finished string. That matters because substituted *values* are
//! arbitrary generated text: a post-hoc `__[A-Z_]+__` scan of the output would flag
//! whatever a user's field name happened to spell, while the inline check only ever
//! judges the template's own bytes.

/// Fill `__NAME__` placeholders in `tpl` from `vars`, panicking on any mismatch.
///
/// A placeholder is `__` + one or more of `A-Z`, `0-9`, `_` + `__`. Anything else
/// between double underscores is copied through untouched (`__proto__` in the
/// generated passkey JavaScript, for instance), and substituted values are never
/// re-scanned, so a value that happens to contain `__LIKE_THIS__` is inert.
///
/// # Panics
///
/// - on a placeholder with no entry in `vars` (a typo, or a variable that was
///   renamed on one side only);
/// - on an entry in `vars` the template never uses (the same drift, from the
///   other direction — a silently dead argument).
pub fn render(tpl: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(tpl.len() + 256);
    let mut used = vec![false; vars.len()];
    let mut rest = tpl;

    while let Some(run_start) = rest.find("__") {
        // A placeholder can abut a literal underscore on its left — the emitted
        // `reset_token_{singular}` is `reset_token___SINGULAR__` here — so the
        // opening delimiter is the *last* two underscores of the run, not the
        // first two. Getting this backwards makes the name start with `_` and the
        // lookup miss, which is why it is worth spelling out.
        let run_len = rest[run_start..].bytes().take_while(|b| *b == b'_').count();
        let open = run_start + run_len - 2;
        let after = &rest[open + 2..];
        if let Some(close) = after.find("__") {
            let name = &after[..close];
            if is_placeholder_name(name) {
                let Some(idx) = vars.iter().position(|(k, _)| *k == name) else {
                    panic!(
                        "template placeholder `__{name}__` has no value \
                         (known: {})",
                        var_names(vars)
                    );
                };
                out.push_str(&rest[..open]);
                out.push_str(vars[idx].1);
                used[idx] = true;
                rest = &after[close + 2..];
                continue;
            }
        }
        // Not a placeholder: keep the `__` verbatim and resume scanning after it.
        out.push_str(&rest[..open + 2]);
        rest = after;
    }
    out.push_str(rest);

    if let Some((name, _)) = used
        .iter()
        .position(|u| !u)
        .and_then(|i| vars.get(i).copied())
    {
        panic!("template variable `{name}` is never used by the template it was passed to");
    }
    out
}

/// `A-Z`, `0-9` and `_` only — so an emitted `__proto__` or a stray `a__b` is text,
/// not a placeholder the renderer would then demand a value for.
fn is_placeholder_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn var_names(vars: &[(&str, &str)]) -> String {
    vars.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_every_placeholder() {
        assert_eq!(
            render("hello __WHO__, __WHO__!", &[("WHO", "world")]),
            "hello world, world!"
        );
    }

    #[test]
    fn leaves_braces_and_non_placeholder_underscores_alone() {
        assert_eq!(
            render("fn __NAME__() { obj.__proto__; a__b }", &[("NAME", "go")]),
            "fn go() { obj.__proto__; a__b }"
        );
    }

    #[test]
    fn adjacent_placeholders_and_edges() {
        assert_eq!(
            render("__A____B__", &[("A", "x"), ("B", "y")]),
            "xy",
            "back-to-back placeholders share no underscores"
        );
        assert_eq!(render("__A__", &[("A", "only")]), "only");
    }

    #[test]
    fn a_placeholder_abutting_literal_underscores_still_resolves() {
        // `reset_token_{singular}` and `{table}_index.html` — the two shapes the
        // generated Rust actually contains.
        assert_eq!(
            render("fn reset_token___NAME__()", &[("NAME", "user")]),
            "fn reset_token_user()"
        );
        assert_eq!(
            render("__TABLE___index.html", &[("TABLE", "posts")]),
            "posts_index.html"
        );
        assert_eq!(
            render("__A_____B__", &[("A", "x"), ("B", "y")]),
            "x_y",
            "the odd underscore in the middle is content, not a delimiter"
        );
    }

    #[test]
    fn a_substituted_value_is_not_rescanned() {
        // A user's field could genuinely be named `__TABLE__`-ish; the value is
        // output, never input, so it must not trip the unknown-placeholder check.
        assert_eq!(
            render("x = __V__;", &[("V", "__TABLE__")]),
            "x = __TABLE__;"
        );
    }

    #[test]
    #[should_panic(expected = "`__MISSING__` has no value")]
    fn unsubstituted_placeholder_panics() {
        render("a __MISSING__ b", &[("PRESENT", "1")]);
    }

    #[test]
    #[should_panic(expected = "`STALE` is never used")]
    fn unused_variable_panics() {
        render("a __NAME__ b", &[("NAME", "1"), ("STALE", "2")]);
    }

    #[test]
    fn trailing_lone_underscores_are_literal() {
        assert_eq!(render("a __ b __", &[]), "a __ b __");
        assert_eq!(render("", &[]), "");
    }
}
