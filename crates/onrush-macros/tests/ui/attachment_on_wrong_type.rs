//! `#[rush(attachment)]` marks an `Option<String>` storage-key column (the upload
//! helper fills it in after streaming the file to storage). On any other type the
//! convention can't hold — an `i64` can't carry a storage key.
use onrush_orm::{Resource, toasty};

#[derive(Clone, toasty::Model, Resource)]
struct Bad {
    #[key]
    #[auto]
    id: i64,
    #[rush(attachment)]
    size: i64, // attachment must be Option<String>
}

fn main() {}
