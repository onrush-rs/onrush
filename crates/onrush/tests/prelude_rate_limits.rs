//! `RateLimit` and `KeyedRateLimit` are both in the prelude (R4-20): an app that limits requests
//! for each address and for each token needs one import for the two.

use onrush::prelude::*;

#[test]
fn the_prelude_names_both_rate_limiters() {
    fn named<T>() -> &'static str {
        std::any::type_name::<T>()
    }
    assert!(named::<RateLimit>().ends_with("RateLimit"));
    assert!(named::<KeyedRateLimit>().ends_with("KeyedRateLimit"));
}
