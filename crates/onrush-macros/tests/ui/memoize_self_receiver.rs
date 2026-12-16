//! `#[memoize]` does not support methods — a `self` receiver is rejected outright,
//! before the macro tries (and fails more confusingly) to make sense of it.
use onrush_web::memoize;

struct Store;

impl Store {
    #[memoize]
    fn get(&self, cache: &onrush_web::MemoCache, id: i64) -> i64 {
        let _ = cache;
        id
    }
}

fn main() {}
