//! `p!` (the older name of `path!`) was removed in 0.23: `routes!` no longer emits it, so a
//! call is the compiler's ordinary "cannot find macro" error. `path!` stays clean.
async fn index() -> &'static str {
    "ok"
}

onrush_macros::routes! {
    get "/widgets" => index;
}

fn main() {
    let _ = path!("/widgets"); // fine
    let _ = p!("/widgets"); // removed in 0.23
}
