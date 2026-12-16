//! Authorization for live pub/sub topics.
//!
//! By default the live layer lets a view [`subscribe`](crate::Socket::subscribe) to — or
//! [`broadcast`](crate::Socket::broadcast) on — *any* topic string. That's fine for public
//! topics (a landing-page counter), but a topic like `user:42` or `org:7:admin` carries
//! data only some connections should see or send. A [`TopicPolicy`] is the enforcement
//! point: installed on the [`LiveRegistry`](crate::LiveRegistry), it's consulted with the
//! connection's [`Actor`] — *who* is on the socket, resolved from its (current) session on
//! each check — before every subscribe/broadcast, so the rule lives in one place instead of
//! being re-checked (or forgotten) in each view.
//!
//! It mirrors onrush-web's [`Policy`](onrush_web::authz::Policy) for the data layer, but is
//! **allow-by-default**: a live app with no policy behaves exactly as before, so adding one
//! is opt-in and non-breaking. Tighten it where a topic is sensitive.
//!
//! ```
//! use onrush_core::AnyId;
//! use onrush_live::policy::{TopicAction, TopicPolicy};
//! use onrush_live::Actor;
//!
//! // Only let a connection touch `user:<id>` when it *is* that user. `AnyId` parses an integer
//! // or a canonical uuid, so the same rule serves an app whose user ids are either kind.
//! struct OwnTopicsOnly;
//! impl TopicPolicy for OwnTopicsOnly {
//!     fn authorize(&self, actor: &Actor, topic: &str, _action: TopicAction) -> bool {
//!         match topic.strip_prefix("user:") {
//!             // Allow only when the actor *is* the user named in the topic.
//!             Some(id) => matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid)),
//!             None => true, // non-user topics are public here
//!         }
//!     }
//! }
//! ```

use std::sync::Arc;

use onrush_web::Actor;

/// What a live connection wants to do with a topic — so a policy can allow reading
/// (`Subscribe`) while denying writing (`Broadcast`), or vice versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopicAction {
    /// Receive messages published to the topic (`Socket::subscribe`).
    Subscribe,
    /// Publish a message to the topic (`Socket::broadcast`).
    Broadcast,
}

/// Decides whether a connection may use a topic. Installed on the
/// [`LiveRegistry`](crate::LiveRegistry) via
/// [`topic_policy`](crate::LiveRegistry::topic_policy); consulted by the
/// [`Socket`](crate::Socket) with the connection's [`Actor`]. A bare closure
/// `Fn(&Actor, &str, TopicAction) -> bool` also implements this, for quick rules.
pub trait TopicPolicy: Send + Sync + 'static {
    /// Return `true` to allow `action` on `topic` for this `actor`, `false` to deny.
    fn authorize(&self, actor: &Actor, topic: &str, action: TopicAction) -> bool;
}

/// A shareable, type-erased [`TopicPolicy`] (one per process, cloned per connection).
pub type SharedTopicPolicy = Arc<dyn TopicPolicy>;

/// Wrap a [`TopicPolicy`] in the shared handle the registry stores.
pub fn shared<P: TopicPolicy>(policy: P) -> SharedTopicPolicy {
    Arc::new(policy)
}

/// Any matching closure is a [`TopicPolicy`], so a quick rule needs no new type.
impl<F> TopicPolicy for F
where
    F: Fn(&Actor, &str, TopicAction) -> bool + Send + Sync + 'static,
{
    fn authorize(&self, actor: &Actor, topic: &str, action: TopicAction) -> bool {
        self(actor, topic, action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::AnyId;

    #[test]
    fn closure_is_a_policy() {
        let p = shared(|_: &Actor, topic: &str, _: TopicAction| topic.starts_with("public:"));
        assert!(p.authorize(&Actor::Anonymous, "public:lobby", TopicAction::Subscribe));
        assert!(!p.authorize(&Actor::Anonymous, "user:1", TopicAction::Subscribe));
    }

    #[test]
    fn action_distinguishes_read_from_write() {
        // Read-only on a topic: subscribe allowed, broadcast denied.
        let p = shared(|_: &Actor, _: &str, a: TopicAction| a == TopicAction::Subscribe);
        assert!(p.authorize(&Actor::user(1), "feed", TopicAction::Subscribe));
        assert!(!p.authorize(&Actor::user(1), "feed", TopicAction::Broadcast));
    }

    #[test]
    fn actor_scoped_topic() {
        // The canonical use: a user may only touch their own `user:<id>` topic.
        let p = shared(|actor: &Actor, topic: &str, _: TopicAction| {
            match topic.strip_prefix("user:") {
                Some(id) => {
                    matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid))
                }
                None => true,
            }
        });
        assert!(p.authorize(&Actor::user(42), "user:42", TopicAction::Subscribe));
        assert!(!p.authorize(&Actor::user(42), "user:7", TopicAction::Subscribe));
        assert!(!p.authorize(&Actor::Anonymous, "user:42", TopicAction::Subscribe));
    }

    #[test]
    fn actor_scoped_topic_for_a_uuid_user() {
        const A: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
        const B: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f61";
        let p = shared(|actor: &Actor, topic: &str, _: TopicAction| {
            match topic.strip_prefix("user:") {
                Some(id) => {
                    matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid))
                }
                None => true,
            }
        });
        let a: onrush_core::uuid::Uuid = A.parse().unwrap();
        assert!(p.authorize(
            &Actor::user(a),
            &format!("user:{A}"),
            TopicAction::Subscribe
        ));
        assert!(!p.authorize(
            &Actor::user(a),
            &format!("user:{B}"),
            TopicAction::Subscribe
        ));
        // Non-canonical spellings of the same uuid name nobody.
        assert!(!p.authorize(
            &Actor::user(a),
            &format!("user:{}", A.to_uppercase()),
            TopicAction::Subscribe
        ));
        assert!(!p.authorize(
            &Actor::user(a),
            &format!("user:{}", A.replace('-', "")),
            TopicAction::Subscribe
        ));
        // An integer user is not the uuid, and the uuid is not an integer user.
        assert!(!p.authorize(
            &Actor::user(1),
            &format!("user:{A}"),
            TopicAction::Subscribe
        ));
        assert!(!p.authorize(&Actor::user(a), "user:1", TopicAction::Subscribe));
    }
}
