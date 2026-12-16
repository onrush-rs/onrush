//! #[derive(Resource)] *owns* the model's Debug (and Serialize) impls so that
//! #[rush(private)] fields are structurally redacted — deriving Debug yourself is
//! therefore a conflicting-impl error (E0119). This test documents that shape; the
//! fix is to drop `Debug` from the derive list (the generated impl prints private
//! fields as "[redacted]" and everything else normally).
use onrush_orm::{Resource, toasty};

#[derive(Debug, Clone, toasty::Model, Resource)]
struct Account {
    #[key]
    #[auto]
    id: i64,
    #[rush(private)]
    token: String,
}

fn main() {}
