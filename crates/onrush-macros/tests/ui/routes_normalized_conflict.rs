//! Negative-case coverage for `routes!`'s normalized-shape conflict check: two
//! *differently-spelled* patterns that collide once their `{name}`/`{*name}`
//! placeholders are erased down to `{}`/`{*}` shape must be a
//! `compile_error!`, not a route that compiles clean and panics axum's real
//! router at boot ("Insertion failed due to conflict with previously
//! registered route") — the exact runtime-surprise class `routes!`'s
//! compile-time validation exists to eliminate. See
//! `check_wired_shape_conflict`'s doc in `onrush-macros/src/routes.rs`.

onrush_web::routes! {
    get "/orders/{id}" => show;
    get "/orders/{oid}" => show_again;
}

async fn show() -> &'static str {
    "unreachable"
}

async fn show_again() -> &'static str {
    "unreachable"
}

fn main() {}
