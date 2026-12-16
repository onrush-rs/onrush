//! `#[memoize]` does not support generic functions — each instantiation would need
//! its own cache slot, which the macro can't express.
use onrush_web::memoize;

#[memoize]
fn identity<T: Clone + std::hash::Hash + Eq + Send + Sync + 'static>(
    cache: &onrush_web::MemoCache,
    value: T,
) -> T {
    let _ = cache;
    value
}

fn main() {}
