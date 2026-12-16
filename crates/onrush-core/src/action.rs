//! The [`Action`] — *what* an actor is trying to do to a resource.
//!
//! The companion to [`Actor`](crate::Actor): authorization asks "may this **actor** perform
//! this **action** on this resource?". Lifting it into `onrush-core` (next to `Actor`) lets the
//! web edge (`onrush_web`'s `Policy`) and the data layer (`onrush_orm`'s `#[policy]` and owner rule)
//! speak one verb vocabulary without `onrush-orm` taking a dependency on `onrush-web`.

/// The operation a caller wants to perform on a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Read many records.
    List,
    /// Read a single record.
    Show,
    /// Create a record.
    Create,
    /// Update a record.
    Update,
    /// Delete a record.
    Destroy,
    /// A custom (non-CRUD) action, carrying its name so a policy can gate per action
    /// (e.g. allow `publish` but deny `archive`).
    Custom(&'static str),
}

impl Action {
    /// Whether the action changes state (everything but `List`/`Show`).
    pub fn is_mutating(self) -> bool {
        !matches!(self, Action::List | Action::Show)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutating_flag() {
        assert!(!Action::List.is_mutating());
        assert!(!Action::Show.is_mutating());
        assert!(Action::Create.is_mutating());
        assert!(Action::Update.is_mutating());
        assert!(Action::Destroy.is_mutating());
        assert!(Action::Custom("publish").is_mutating());
    }
}
