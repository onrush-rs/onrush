//! Authorization for channels topics.
//!
//! **Secure by default, unlike `onrush-live`'s `TopicPolicy`:**
//! a live view's `Socket::subscribe` is a server-side call a *trusted view*
//! makes on a topic *it* chose; a channels client instead sends the topic
//! name itself, straight off the wire, the same "who may ask for what"
//! shape `onrush-json`'s [`Policy`](onrush_web::authz::Policy) already
//! guards. So — mirroring that edge, not the live one — a channels
//! connection with **no policy installed is denied every subscribe and
//! publish**, not allowed by default. Install [`AllowAll`] to opt into a
//! deliberately public channels server, the same conscious choice
//! `onrush-json` requires.
//!
//! ```
//! use onrush_channels::policy::{ChannelAction, ChannelPolicy};
//! use onrush_core::{Actor, AnyId};
//!
//! // Only let a connection touch `user:<id>` when it *is* that user. `AnyId` parses an integer
//! // or a canonical uuid, so the same rule serves an app whose user ids are either kind.
//! struct OwnTopicsOnly;
//! impl ChannelPolicy for OwnTopicsOnly {
//!     fn authorize(&self, actor: &Actor, topic: &str, _action: ChannelAction) -> bool {
//!         match topic.strip_prefix("user:") {
//!             Some(id) => matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid)),
//!             None => true, // non-user topics are public here
//!         }
//!     }
//! }
//! ```

use std::sync::Arc;

use onrush_core::Actor;

/// What a connection wants to do with a topic — so a policy can allow
/// reading (`Subscribe`) while denying writing (`Publish`), or vice versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelAction {
    /// Receive messages published to the topic ([`Incoming::Join`](crate::protocol::Incoming::Join)).
    Subscribe,
    /// Publish a message to the topic ([`Incoming::Publish`](crate::protocol::Incoming::Publish)).
    Publish,
}

/// Decides whether a connection may use a topic. Installed on the router via
/// an `Extension<`[`SharedChannelPolicy`]`>` layer, the same shape
/// `onrush-json`'s [`Policy`](onrush_web::authz::Policy) is installed with.
/// A bare closure `Fn(&Actor, &str, ChannelAction) -> bool` also implements
/// this, for quick rules.
pub trait ChannelPolicy: Send + Sync + 'static {
    /// Return `true` to allow `action` on `topic` for this `actor`, `false`
    /// to deny.
    fn authorize(&self, actor: &Actor, topic: &str, action: ChannelAction) -> bool;
}

/// A shareable, type-erased [`ChannelPolicy`] (one per process, cloned per
/// connection via the axum `Extension`).
pub type SharedChannelPolicy = Arc<dyn ChannelPolicy>;

/// Wrap a [`ChannelPolicy`] in the shared handle [`crate::routes`] installs
/// as an `Extension`.
pub fn shared<P: ChannelPolicy>(policy: P) -> SharedChannelPolicy {
    Arc::new(policy)
}

/// Any matching closure is a [`ChannelPolicy`], so a quick rule needs no new type.
impl<F> ChannelPolicy for F
where
    F: Fn(&Actor, &str, ChannelAction) -> bool + Send + Sync + 'static,
{
    fn authorize(&self, actor: &Actor, topic: &str, action: ChannelAction) -> bool {
        self(actor, topic, action)
    }
}

/// A policy that allows **everything**. Install it to make a channels
/// server deliberately public — a conscious choice, since the default (no
/// policy installed) denies all.
pub struct AllowAll;

impl ChannelPolicy for AllowAll {
    fn authorize(&self, _actor: &Actor, _topic: &str, _action: ChannelAction) -> bool {
        true
    }
}

/// Consult `policy` for `action` on `topic`; a **missing** policy denies —
/// secure by default, so a channels server is never accidentally
/// world-open. Mirrors `onrush_web::authz::enforce`'s stance for the JSON
/// edge, adapted to this crate's bool-returning (not `Result`-returning)
/// shape, since a per-message authorization check on a hot WebSocket path
/// has no error detail worth carrying — just allow or deny.
pub(crate) fn enforce(
    policy: Option<&SharedChannelPolicy>,
    actor: &Actor,
    topic: &str,
    action: ChannelAction,
) -> bool {
    // The framework's own namespaces (`rush:credential_revoked:`, the ORM's `rush:changed:`
    // change notices, `onrush:cache`, presence), server-written and never a client's to join or
    // forge, whatever the policy says: `AllowAll` does not reach them.
    if topic.starts_with("rush:") || topic.starts_with("onrush:") {
        return false;
    }
    match policy {
        Some(p) => p.authorize(actor, topic, action),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::AnyId;

    #[test]
    fn reserved_topics_are_denied_even_with_allow_all() {
        let policy = shared(AllowAll);
        for topic in [
            "rush:credential_revoked:1",
            "rush:changed:posts",
            "rush:changed:posts:5",
            "rush:changed:posts:bulk",
            "onrush:cache",
            "onrush:presence:wire:x",
        ] {
            for action in [ChannelAction::Publish, ChannelAction::Subscribe] {
                assert!(!enforce(Some(&policy), &Actor::Anonymous, topic, action));
            }
        }
        assert!(enforce(
            Some(&policy),
            &Actor::Anonymous,
            "public:room",
            ChannelAction::Publish
        ));
    }

    #[test]
    fn closure_is_a_policy() {
        let p = shared(|_: &Actor, topic: &str, _: ChannelAction| topic.starts_with("public:"));
        assert!(p.authorize(&Actor::Anonymous, "public:lobby", ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::Anonymous, "user:1", ChannelAction::Subscribe));
    }

    #[test]
    fn action_distinguishes_read_from_write() {
        let p = shared(|_: &Actor, _: &str, a: ChannelAction| a == ChannelAction::Subscribe);
        assert!(p.authorize(&Actor::user(1), "feed", ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::user(1), "feed", ChannelAction::Publish));
    }

    #[test]
    fn actor_scoped_topic() {
        let p = shared(|actor: &Actor, topic: &str, _: ChannelAction| {
            match topic.strip_prefix("user:") {
                Some(id) => {
                    matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid))
                }
                None => true,
            }
        });
        assert!(p.authorize(&Actor::user(42), "user:42", ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::user(42), "user:7", ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::Anonymous, "user:42", ChannelAction::Subscribe));
    }

    #[test]
    fn a_user_uuid_channel_admits_its_owner_and_refuses_another_user() {
        const A: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
        const B: &str = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f61";
        let p = shared(|actor: &Actor, topic: &str, _: ChannelAction| {
            match topic.strip_prefix("user:") {
                Some(id) => {
                    matches!(actor.user_any_id(), Some(uid) if id.parse::<AnyId>() == Ok(uid))
                }
                None => true,
            }
        });
        let a: onrush_core::uuid::Uuid = A.parse().unwrap();
        let b: onrush_core::uuid::Uuid = B.parse().unwrap();
        let topic = format!("user:{A}");
        assert!(p.authorize(&Actor::user(a), &topic, ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::user(b), &topic, ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::user(1), &topic, ChannelAction::Subscribe));
        assert!(!p.authorize(&Actor::Anonymous, &topic, ChannelAction::Subscribe));
        assert!(!p.authorize(
            &Actor::user(a),
            &format!("user:{}", A.to_uppercase()),
            ChannelAction::Subscribe
        ));
    }

    #[test]
    fn allow_all_allows_everything() {
        let p = shared(AllowAll);
        assert!(p.authorize(&Actor::Anonymous, "anything", ChannelAction::Subscribe));
        assert!(p.authorize(&Actor::Anonymous, "anything", ChannelAction::Publish));
    }

    #[test]
    fn enforce_denies_with_no_policy_installed() {
        assert!(!enforce(
            None,
            &Actor::user(1),
            "topic",
            ChannelAction::Subscribe
        ));
    }

    #[test]
    fn enforce_delegates_to_the_installed_policy() {
        let p = shared(AllowAll);
        assert!(enforce(
            Some(&p),
            &Actor::Anonymous,
            "topic",
            ChannelAction::Subscribe
        ));
    }
}
