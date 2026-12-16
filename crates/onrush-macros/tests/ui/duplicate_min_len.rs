//! Re-declaring a valued constraint used to silently last-win (`min_length = 10,
//! min_length = 1` kept 1 — the stricter bound vanished). Now the second occurrence
//! is an error.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: i64,
    #[rush(min_length = 10, min_length = 1)]
    title: String,
}

fn main() {}
