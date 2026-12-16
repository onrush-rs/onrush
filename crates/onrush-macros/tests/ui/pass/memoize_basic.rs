//! `#[memoize]` on both a sync and an async function, with owned and borrowed
//! arguments, compiles and runs — the combined "everything works" pass case
//! alongside the misuse cases pinned in `tests/ui/memoize_*.rs`.
use onrush_web::memoize;
use onrush_web::MemoCache;

#[memoize]
fn add(cache: &MemoCache, x: i32, y: i32) -> i32 {
    let _ = cache;
    x + y
}

#[memoize]
async fn shout(cache: &MemoCache, name: &str) -> String {
    let _ = cache;
    format!("{}!", name.to_uppercase())
}

fn main() {
    let cache = MemoCache::new();
    assert_eq!(*add(&cache, 1, 2), 3);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        assert_eq!(*shout(&cache, "hi").await, "HI!");
    });
}
