//! Pub/sub topic prefixes the framework reserves for itself.
//!
//! A reserved topic is written by server code only: the live and channels edges refuse
//! to subscribe a client to it or publish on it, whatever their topic policy says (even
//! `AllowAll`). Today the one reserved prefix is [`CHANGE_TOPIC_PREFIX`], the
//! after-commit change notices the ORM publishes.

/// The prefix of every change-notice topic (`rush:changed:<table>`,
/// `rush:changed:<table>:<id>`, `rush:changed:<table>:in:<parent>`, `rush:changed:<table>:bulk`). Build topics with
/// `onrush_orm::changes::topic_*`; subscribe through the typed live helpers
/// (`Socket::subscribe_changes`), never by string.
pub const CHANGE_TOPIC_PREFIX: &str = "rush:changed:";

/// The topic for the cluster envelope of one commit. The envelope carries every notice of the
/// commit (`onrush_orm::ChangeNotice::encode_batch`).
/// The receiving node expands it into the per-topic messages above and delivers them locally.
/// No subscriber uses this topic.
/// It is outside [`CHANGE_TOPIC_PREFIX`] (`!`, not `:`). A node of the previous release has no
/// relay for it, so it delivers the envelope to nobody. The topic is reserved ([`is_change_topic`]).
pub const CHANGE_BATCH_TOPIC: &str = "rush:changed!batch";

/// Whether `topic` is reserved for change notices. The reserved topics are the `rush:changed:`
/// prefix and the cluster batch topic ([`CHANGE_BATCH_TOPIC`]).
/// The test is exact and case-sensitive. A topic with different case is a different topic, and
/// nothing publishes change notices to it.
pub fn is_change_topic(topic: &str) -> bool {
    topic.starts_with(CHANGE_TOPIC_PREFIX) || topic == CHANGE_BATCH_TOPIC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefix_is_reserved_exactly() {
        assert!(is_change_topic("rush:changed:posts"));
        assert!(is_change_topic("rush:changed:"));
        assert!(!is_change_topic("rush:changed"));
        assert!(!is_change_topic("room:rush:changed:x"));
        assert!(!is_change_topic("rush:credential_revoked:1"));
        assert!(is_change_topic(CHANGE_BATCH_TOPIC));
        assert!(!is_change_topic("rush:changed!batch2"));
    }
}
