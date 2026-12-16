//! Merging the change notices that queued for one subscriber while it was busy.
//!
//! A subscriber that reads on every notice does one read for each write. For example, 500 viewers
//! of a list and 50 writes each second cause 25,000 scoped reads each second. [`coalesce`] turns
//! a batch of queued notices into the fewest notices that the subscriber needs. The subscriber
//! then reads **one time for each burst**.
//!
//! Two consumers use this module:
//!
//! - The live view connection loop merges the notices that queued while `handle_info` and the
//!   render ran.
//! - The derived pages with `live;` use the same rule. Their stream drains the queue and reads one
//!   time.
//!
//! # What merges
//!
//! Notices merge if they name the same resource (the key in the topic). A message that is not a
//! change notice passes through unchanged and in order. A merged group takes the position of its
//! first notice.
//!
//! | Merged field | Rule |
//! |---|---|
//! | `ids` | the union in first-seen order, up to [`MAX_COALESCED_IDS`]; with more ids, or with a bulk notice (no ids) in the group, the ids are dropped and the kind becomes `Bulk(Mixed)` |
//! | `kind` | the same kind if all notices have it; if not, `Bulk(Mixed)` (the ids stay as hints if there are few) |
//! | `count` | the sum |
//! | `fields` | the union |
//! | `parent`, `action` | the same value if all notices have it; if not, `None` |
//!
//! **A resync notice wins.** A synthetic resync notice
//! ([`Changed::is_resync`](onrush_orm::Changed::is_resync)) comes from a lagged or shed
//! subscription. A resync notice merged with other notices is still a resync notice. A burst can
//! never change "something was lost, read everything" into a smaller hint. The signal "something
//! changed" is never lost: each group in the batch gives exactly one notice.

use std::collections::HashMap;
use std::sync::Arc;

use onrush_orm::changes::{BulkOp, ChangeKind, ChangeNotice, is_change_topic};

/// The number of different ids that a merged notice keeps. If a burst touches more records, the
/// merged notice is a bulk notice with no ids ("something in `R` changed"). A view that reads
/// the whole list loses nothing, and the notice stays small.
pub const MAX_COALESCED_IDS: usize = 64;

/// One queued message: the topic it arrived on and its payload.
pub type Queued = (Arc<str>, Vec<u8>);

/// Merge the change notices in `batch` for each resource (see the [module docs](self)). Other
/// messages stay unchanged. A batch of zero or one message returns unchanged.
pub fn coalesce(batch: Vec<Queued>) -> Vec<Queued> {
    if batch.len() < 2 {
        return batch;
    }
    enum Slot {
        Plain(Queued),
        Group(usize),
    }
    struct Group {
        topic: Arc<str>,
        /// The bytes of the first message. A group of one uses them without change.
        first: Vec<u8>,
        merged: ChangeNotice,
        members: usize,
        overflowed: bool,
    }
    let mut slots: Vec<Slot> = Vec::with_capacity(batch.len());
    let mut groups: Vec<Group> = Vec::new();
    let mut by_resource: HashMap<String, usize> = HashMap::new();
    for (topic, bytes) in batch {
        let notice = is_change_topic(&topic)
            .then(|| ChangeNotice::decode(&bytes))
            .flatten();
        let Some(notice) = notice else {
            slots.push(Slot::Plain((topic, bytes)));
            continue;
        };
        match by_resource.get(&notice.resource) {
            Some(&at) => absorb(&mut groups[at], notice),
            None => {
                by_resource.insert(notice.resource.clone(), groups.len());
                slots.push(Slot::Group(groups.len()));
                // A notice that names no ids (a bulk write) cannot give a complete id list.
                let overflowed = names_no_ids(&notice);
                groups.push(Group {
                    topic,
                    first: bytes,
                    merged: notice,
                    members: 1,
                    overflowed,
                });
            }
        }
    }
    fn absorb(group: &mut Group, other: ChangeNotice) {
        group.members += 1;
        let other_names_no_ids = names_no_ids(&other);
        let acc = &mut group.merged;
        if is_resync(acc) || is_resync(&other) {
            *acc = resync_of(&acc.resource);
            group.overflowed = true;
            return;
        }
        if acc.kind != other.kind {
            acc.kind = ChangeKind::Bulk(BulkOp::Mixed);
        }
        acc.count = acc.count.saturating_add(other.count);
        for field in other.fields {
            if !acc.fields.contains(&field) {
                acc.fields.push(field);
            }
        }
        if acc.parent != other.parent {
            acc.parent = None;
        }
        if acc.action != other.action {
            acc.action = None;
        }
        if other_names_no_ids {
            // A bulk notice can include any record. Ids from the other notices would look like
            // the full list, so the merged notice keeps no ids.
            acc.ids.clear();
            group.overflowed = true;
        }
        if !group.overflowed {
            for id in other.ids {
                if !acc.ids.contains(&id) {
                    acc.ids.push(id);
                }
            }
            if acc.ids.len() > MAX_COALESCED_IDS {
                acc.ids.clear();
                acc.kind = ChangeKind::Bulk(BulkOp::Mixed);
                group.overflowed = true;
            }
        }
    }
    slots
        .into_iter()
        .map(|slot| match slot {
            Slot::Plain(message) => message,
            Slot::Group(at) => {
                let group = &mut groups[at];
                let bytes = if group.members == 1 {
                    std::mem::take(&mut group.first)
                } else {
                    group.merged.encode()
                };
                (group.topic.clone(), bytes)
            }
        })
        .collect()
}

/// A notice whose `ids` do not list the records it changed: a bulk write.
fn names_no_ids(notice: &ChangeNotice) -> bool {
    matches!(notice.kind, ChangeKind::Bulk(_)) && notice.ids.is_empty()
}

fn is_resync(notice: &ChangeNotice) -> bool {
    notice.kind == ChangeKind::Bulk(BulkOp::Mixed) && notice.count == 0
}

fn resync_of(resource: &str) -> ChangeNotice {
    ChangeNotice::new(resource, ChangeKind::Bulk(BulkOp::Mixed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::AnyId;
    use onrush_orm::changes::{topic_record, topic_resource};

    fn notice(resource: &str, kind: ChangeKind, ids: &[u128]) -> ChangeNotice {
        let mut n = ChangeNotice::new(resource, kind);
        n.ids = ids
            .iter()
            .map(|i| AnyId::Uuid(onrush_orm::uuid::Uuid::from_u128(*i)))
            .collect();
        n.count = ids.len() as u64;
        n
    }

    fn on_resource(n: &ChangeNotice) -> Queued {
        (Arc::from(topic_resource(&n.resource)), n.encode())
    }

    fn only(out: Vec<Queued>) -> ChangeNotice {
        assert_eq!(out.len(), 1, "{out:?}");
        ChangeNotice::decode(&out[0].1).unwrap()
    }

    #[test]
    fn a_burst_of_one_kind_becomes_one_notice_with_the_union_of_ids() {
        let mut batch: Vec<Queued> = (1..=5)
            .map(|i| on_resource(&notice("posts", ChangeKind::Updated, &[i])))
            .collect();
        batch.push(on_resource(&notice("posts", ChangeKind::Updated, &[1])));
        let merged = only(coalesce(batch));
        assert_eq!(merged.kind, ChangeKind::Updated);
        assert_eq!(merged.ids.len(), 5, "deduplicated: {:?}", merged.ids);
        assert_eq!(merged.count, 6);
    }

    #[test]
    fn different_kinds_become_a_mixed_bulk_that_keeps_a_few_ids_as_hints() {
        let merged = only(coalesce(vec![
            on_resource(&notice("posts", ChangeKind::Created, &[1])),
            on_resource(&notice("posts", ChangeKind::Destroyed, &[2])),
        ]));
        assert_eq!(merged.kind, ChangeKind::Bulk(BulkOp::Mixed));
        assert_eq!(merged.ids.len(), 2);
        assert_eq!(merged.count, 2, "not a resync: it names what changed");
    }

    #[test]
    fn more_ids_than_the_cap_collapse_to_a_bulk_notice() {
        let batch: Vec<Queued> = (0..MAX_COALESCED_IDS as u128 + 1)
            .map(|i| on_resource(&notice("posts", ChangeKind::Updated, &[i + 1])))
            .collect();
        let merged = only(coalesce(batch));
        assert_eq!(merged.kind, ChangeKind::Bulk(BulkOp::Mixed));
        assert!(merged.ids.is_empty());
        assert_eq!(merged.count, MAX_COALESCED_IDS as u64 + 1);
        // At the limit exactly, the ids stay.
        let batch: Vec<Queued> = (0..MAX_COALESCED_IDS as u128)
            .map(|i| on_resource(&notice("posts", ChangeKind::Updated, &[i + 1])))
            .collect();
        assert_eq!(only(coalesce(batch)).ids.len(), MAX_COALESCED_IDS);
    }

    #[test]
    fn a_bulk_write_in_the_burst_leaves_no_partial_id_list() {
        // `update_all` names no ids: it can include any record. Merged with notices that name
        // ids, the result must not look like a complete list of the changed records.
        let mut bulk = ChangeNotice::new("posts", ChangeKind::Bulk(BulkOp::Update));
        bulk.count = 3;
        for order in [0, 1] {
            let mut batch = vec![
                on_resource(&notice("posts", ChangeKind::Updated, &[1])),
                on_resource(&bulk),
            ];
            if order == 1 {
                batch.reverse();
            }
            batch.push(on_resource(&notice("posts", ChangeKind::Updated, &[2])));
            let merged = only(coalesce(batch));
            assert!(merged.ids.is_empty(), "order {order}: {merged:?}");
            assert_eq!(merged.kind, ChangeKind::Bulk(BulkOp::Mixed));
            assert_eq!(merged.count, 5, "not a resync: it still counts the rows");
        }
    }

    #[test]
    fn a_resync_swallows_everything_merged_with_it() {
        let resync = resync_of("posts");
        for order in [0, 1] {
            let mut batch = vec![
                on_resource(&notice("posts", ChangeKind::Updated, &[1])),
                on_resource(&resync),
            ];
            if order == 1 {
                batch.reverse();
            }
            batch.push(on_resource(&notice("posts", ChangeKind::Updated, &[2])));
            let merged = only(coalesce(batch));
            assert!(is_resync(&merged), "{merged:?}");
            assert!(merged.ids.is_empty());
        }
    }

    #[test]
    fn resources_stay_apart_and_other_messages_keep_their_place() {
        let plain: Queued = (Arc::from("chat:room"), b"hi".to_vec());
        let out = coalesce(vec![
            on_resource(&notice("posts", ChangeKind::Updated, &[1])),
            plain.clone(),
            on_resource(&notice("tags", ChangeKind::Created, &[9])),
            on_resource(&notice("posts", ChangeKind::Updated, &[2])),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(ChangeNotice::decode(&out[0].1).unwrap().resource, "posts");
        assert_eq!(ChangeNotice::decode(&out[0].1).unwrap().ids.len(), 2);
        assert_eq!(out[1], plain);
        assert_eq!(ChangeNotice::decode(&out[2].1).unwrap().resource, "tags");
    }

    #[test]
    fn a_lone_notice_is_delivered_byte_for_byte_on_its_own_topic() {
        let n = notice("posts", ChangeKind::Updated, &[7]);
        let id = n.ids[0];
        let message: Queued = (Arc::from(topic_record("posts", id)), n.encode());
        let out = coalesce(vec![message.clone(), (Arc::from("other"), b"x".to_vec())]);
        assert_eq!(out[0], message);
    }

    #[test]
    fn undecodable_change_payloads_are_passed_through_not_dropped() {
        let junk: Queued = (Arc::from("rush:changed:posts"), b"not json".to_vec());
        let out = coalesce(vec![junk.clone(), junk.clone()]);
        assert_eq!(out, vec![junk.clone(), junk]);
    }
}
