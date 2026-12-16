//! `#[memoize]` detects an `&AppState` parameter by name only — a proc macro can't
//! resolve types. A user's own unrelated type that happens to be named `AppState`
//! must not compile as if it were `onrush_web::AppState` (which would either fail
//! with a bare "no method named `memoize_key`", or — worse — silently "work" if the
//! lookalike happened to expose a same-named method of its own). The `IsAppState`
//! bound behind `require_app_state` turns the wrong guess into this named diagnostic.
use onrush_web::MemoCache;
use onrush_web::memoize;

struct AppState;

#[memoize]
fn lookup(cache: &MemoCache, state: &AppState) -> i32 {
    let _ = cache;
    let _ = state;
    0
}

fn main() {}
