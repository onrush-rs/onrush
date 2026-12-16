//! A `&mut` argument can't be a cache key (it isn't `Eq`-comparable in any stable
//! sense across calls) — rejected with a targeted error instead of a confusing
//! `Hash`/`Eq` failure several layers down.
use onrush_web::memoize;

#[memoize]
fn bump(cache: &onrush_web::MemoCache, counter: &mut i32) -> i32 {
    let _ = cache;
    *counter += 1;
    *counter
}

fn main() {}
