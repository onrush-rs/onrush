//! Negative-case coverage for `routes!`'s pattern validation: a pattern with
//! an empty segment (`//`) must be a `compile_error!`, not a route that
//! `routes!` happily declares and `path!` happily builds `path!`-links for but the
//! real router can never serve.
//!
//! Without this rejection, `path!("//x")` would compile down to
//! `path::build`'s leading-`//` open-redirect rewrite (see
//! `onrush_view::path::build`'s doc) and render `/%2Fx` — a string axum
//! never registered a route for (it registered the literal `//x`), so the
//! link `path!` builds could never actually match.

onrush_web::routes! {
    get "//x" => handler;
}

async fn handler() -> &'static str {
    "unreachable"
}

fn main() {}
