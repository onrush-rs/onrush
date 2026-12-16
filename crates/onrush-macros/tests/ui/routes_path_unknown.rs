//! Negative-case coverage for `routes!`'s generated `path!` — the trybuild
//! counterpart to `tests/ui/pass/routes_basic.rs`'s happy path. Every `p!`
//! call below is a misuse; the pinned `.stderr` is the contract that keeps
//! the catch-all's "did you mean"/"no close match" diagnostic, the
//! per-pattern arity diagnostic, and the non-literal-first-argument
//! diagnostic firing — instead of regressing to a raw, unhelpful
//! "no rules expected `...`" token error from `macro_rules!` itself.
//!
//! The fourth call (an undeclared pattern called *with* a query argument)
//! specifically pins the fix for the catch-all/arity arms' trailing-token
//! muncher: `$(, $tt)*` (a comma required before every trailing token tree)
//! cannot absorb a `?key = value` call's tokens, so that call used to match
//! no arm at all and surface a bare token error instead of this file's
//! intended "no route matches" message.

async fn list_posts() -> &'static str {
    "list"
}
async fn edit_post() -> &'static str {
    "edit"
}

onrush_web::routes! {
    get "/posts"           => list_posts;
    get "/posts/{id}/edit" => edit_post;
}

fn main() {
    // No declared route is anywhere close to this — the "no close match" message.
    let _ = path!("/completely/unrelated/thing");

    // A typo close enough (edit distance <= 3) to earn a "did you mean" suggestion.
    let _ = path!("/posts/{}/edti", 1);

    // The right literal, but the wrong arity (missing the one path argument) —
    // the per-pattern arity_error arm, not the catch-all.
    let _ = path!("/posts/{}/edit");

    // An undeclared pattern called with a query argument — must still report
    // as "no route matches", not a raw macro-expansion token error (see this
    // file's doc comment above).
    let _ = path!("/completely/unrelated/thing", ?page = 2);

    // `path!` named spellings must match the declaration exactly.
    let _ = path!("/posts/{post}/edit", 1);

    // The catch-all's non-literal-first-argument branch.
    let _ = path!(42);
}
