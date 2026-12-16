//! Publishing committed change notices on the app's pub/sub hub.
//!
//! [`AppState::new`](crate::state::AppState::new) installs a [`PubSubChangeSink`] on the
//! repo, so every write the ORM commits becomes messages on the reserved `rush:changed:`
//! topics (see [`onrush_orm::changes`]). The live-view helpers (`Socket::subscribe_changes`)
//! and [`Changed::from_info`](onrush_orm::Changed::from_info) are the subscriber side.

use onrush_orm::changes::{CHANGE_BATCH_TOPIC, ChangeNotice, ChangeSink};
use onrush_pubsub::{BundleSender, PubSub};

/// A [`ChangeSink`] that publishes each committed batch on [`PubSub`].
///
/// The sink delivers a notice once for each topic in [`ChangeNotice::topics`]. A topic without
/// a subscriber costs nothing, because the sink does not serialise the notice.
///
/// With a cluster forwarder, the sink sends the whole commit as **one** envelope on
/// [`CHANGE_BATCH_TOPIC`]. A batch over `MAX_BATCH_BYTES` splits into more envelopes.
/// The sink sends the envelope although it does not know the remote subscriptions.
/// Each receiving node expands the batch and delivers locally. [`install_batch_relay`] does this,
/// and `AppState::new` installs it with the sink.
/// Delivery is at most once. The order is not fixed across topics and nodes.
pub struct PubSubChangeSink {
    pubsub: PubSub,
    /// The only way to send on [`CHANGE_BATCH_TOPIC`]: the hub refuses it for every other
    /// caller.
    batches: BundleSender,
}

/// Install the relay for [`CHANGE_BATCH_TOPIC`] on `pubsub`. The relay expands a batch from a
/// peer into the per-topic messages for the local subscribers.
/// A message for any other topic needs no relay. A node of a release before 0.23 sends no
/// change notices at all.
/// The returned [`BundleSender`] is the only way to send a batch: the hub refuses
/// `broadcast`, `broadcast_local` and `forward` on the batch topic.
pub fn install_batch_relay(pubsub: &PubSub) -> BundleSender {
    pubsub.set_bundle_relay(
        CHANGE_BATCH_TOPIC,
        std::sync::Arc::new(|pubsub: &PubSub, bytes: &[u8]| {
            let Some(batch) = ChangeNotice::decode_batch(bytes) else {
                tracing::debug!("ignored a change batch this build cannot read");
                return;
            };
            for notice in &batch {
                deliver_local(pubsub, notice);
            }
        }),
    )
}

fn deliver_local(pubsub: &PubSub, notice: &ChangeNotice) {
    let mut payload: Option<Vec<u8>> = None;
    for topic in notice.topics() {
        if pubsub.subscriber_count(&topic) > 0 {
            let bytes = payload.get_or_insert_with(|| notice.encode());
            pubsub.broadcast_local(&topic, bytes.clone());
        }
    }
}

impl PubSubChangeSink {
    /// Make a sink that publishes on `pubsub`. This also installs the batch relay (see
    /// [`install_batch_relay`]), so this node reads the batches of its peers.
    pub fn new(pubsub: PubSub) -> Self {
        let batches = install_batch_relay(&pubsub);
        PubSubChangeSink { pubsub, batches }
    }
}

impl ChangeSink for PubSubChangeSink {
    fn publish(&self, batch: &[ChangeNotice]) {
        for notice in batch {
            deliver_local(&self.pubsub, notice);
        }
        if self.pubsub.has_forwarder() {
            for payload in ChangeNotice::encode_batch(batch) {
                self.batches.forward(&payload);
            }
        }
    }
}
