//! Same as `min_len_removed_derive.rs`, through the `#[onrush::resource]` spelling
//! (`onrush_orm::resource`, the forwarder over the derive).
use onrush_orm::prelude::*;

#[onrush_orm::resource]
struct Post {
    #[rush(min_len = 2)]
    title: String,
    #[rush(max_len = 80)]
    body: String,
    #[rush(min_length = 2, max_length = 80)]
    slug: String,
}

fn main() {}
