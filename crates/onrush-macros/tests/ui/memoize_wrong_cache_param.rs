//! The first parameter must be literally named `cache` and typed `&MemoCache` — a
//! parameter of the wrong type (even a plausible one) is rejected with a targeted
//! error, not an inscrutable trait-solver wall further down.
use onrush_web::memoize;

#[memoize]
fn greeting(session: &onrush_web::Session, name: &str) -> String {
    let _ = session;
    format!("hi {name}")
}

fn main() {}
