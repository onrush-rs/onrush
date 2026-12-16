//! `#[memoize]` requires `cache: &MemoCache` as the first parameter — a function
//! with no parameters at all is a spanned error naming exactly what to add.
use onrush_web::memoize;

#[memoize]
fn answer() -> i32 {
    42
}

fn main() {}
