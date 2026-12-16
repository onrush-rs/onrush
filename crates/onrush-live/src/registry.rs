//! The [`LiveRegistry`] — names mapped to view factories.
//!
//! The browser asks for a view by name (`data-rush-live="counter"`); the registry
//! is how the server knows what to build. Register each view once at startup.

use std::collections::HashMap;

use crate::policy::{SharedTopicPolicy, TopicPolicy};
use crate::view::LiveView;

/// A factory that produces a fresh [`LiveView`] for each new connection.
type Factory = Box<dyn Fn() -> Box<dyn LiveView> + Send + Sync>;

/// Maps view names to their factories, plus an optional pub/sub [`TopicPolicy`].
#[derive(Default)]
pub struct LiveRegistry {
    factories: HashMap<String, Factory>,
    topic_policy: Option<SharedTopicPolicy>,
}

impl LiveRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a view that implements [`Default`], built fresh per connection.
    pub fn register<V>(mut self, name: impl Into<String>) -> Self
    where
        V: LiveView + Default,
    {
        self.factories
            .insert(name.into(), Box::new(|| Box::new(V::default())));
        self
    }

    /// Register a view with a custom factory closure (for views that need
    /// constructor arguments or shared handles).
    pub fn register_with<F>(mut self, name: impl Into<String>, factory: F) -> Self
    where
        F: Fn() -> Box<dyn LiveView> + Send + Sync + 'static,
    {
        self.factories.insert(name.into(), Box::new(factory));
        self
    }

    /// Install a pub/sub [`TopicPolicy`] that gates every live
    /// connection's `subscribe`/`broadcast` against its [`Actor`](crate::Actor). Without
    /// one, all topics are allowed (the prior behavior). A closure works too:
    ///
    /// ```
    /// # use onrush_core::AnyId;
    /// # use onrush_live::{Actor, LiveRegistry, policy::TopicAction};
    /// let registry = LiveRegistry::new().topic_policy(
    ///     |actor: &Actor, topic: &str, _: TopicAction| {
    ///         topic.strip_prefix("user:").map_or(true, |id| {
    ///             matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid))
    ///         })
    ///     },
    /// );
    /// ```
    pub fn topic_policy(mut self, policy: impl TopicPolicy) -> Self {
        self.topic_policy = Some(crate::policy::shared(policy));
        self
    }

    /// The installed topic policy, if any (a cheap `Arc` clone, handed to each connection).
    /// Internal: `crate::server` threads it into each `LiveSession`. Apps install a policy
    /// with [`topic_policy`](Self::topic_policy) and never need the handle.
    pub(crate) fn topic_policy_handle(&self) -> Option<SharedTopicPolicy> {
        self.topic_policy.clone()
    }

    /// Build a fresh instance of the named view, or `None` if unknown.
    pub fn build(&self, name: &str) -> Option<Box<dyn LiveView>> {
        self.factories.get(name).map(|f| f())
    }

    /// Whether a view name is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.factories.contains_key(name)
    }

    /// Number of registered views.
    pub fn len(&self) -> usize {
        self.factories.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.factories.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Empty;
    #[crate::async_trait]
    impl LiveView for Empty {
        fn render(&self) -> String {
            "empty".to_string()
        }
    }

    #[test]
    fn register_and_build() {
        let reg = LiveRegistry::new().register::<Empty>("empty");
        assert!(reg.contains("empty"));
        assert_eq!(reg.len(), 1);
        assert!(reg.build("empty").is_some());
        assert!(reg.build("missing").is_none());
    }

    #[test]
    fn register_with_closure() {
        let reg = LiveRegistry::new().register_with("e", || Box::new(Empty));
        assert!(reg.build("e").is_some());
    }
}
