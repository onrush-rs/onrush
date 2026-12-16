//! An owned argument that isn't `Hash`/`Eq`/`Clone` fails at the call inside the
//! macro-generated body, naming the missing trait directly.
use onrush_web::memoize;
use onrush_web::MemoCache;

struct NotHashable {
    #[allow(dead_code)]
    value: i32,
}

#[memoize]
fn lookup(cache: &MemoCache, key: NotHashable) -> i32 {
    let _ = cache;
    key.value
}

fn main() {}
