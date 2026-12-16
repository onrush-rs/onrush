//! Change notices on the web edge: the app's sink publishes them on the reserved topics, the
//! typed decoder reads them back, an attachment `store` names its row precisely, and a cluster
//! forwarder sees one envelope per commit, which a peer expands and delivers locally.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use onrush_core::Config;
use onrush_orm::changes::{CHANGE_BATCH_TOPIC, bulk_topic, record_topic, resource_topic};
use onrush_orm::{BulkOp, ChangeKind, ChangeNotice, Changed, Changeset, Repo, Resource};
use onrush_pubsub::{ClusterForwarder, PubSub};
use onrush_test::ChangeLog;
use onrush_web::attachments;
use onrush_web::axum::body::Bytes;
use onrush_web::storage::MemoryStorage;
use onrush_web::{AppState, UploadedFile};

#[derive(Clone, toasty::Model, Resource)]
struct Doc {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}

fn params(title: &str) -> BTreeMap<String, String> {
    [("title".to_string(), title.to_string())].into()
}

#[derive(Clone, toasty::Model, Resource)]
struct Folder {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    name: String,
    #[has_many]
    pages: onrush_orm::HasMany<Page>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Page {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    title: String,
    #[rush(parent)]
    #[index]
    folder_id: onrush_orm::uuid::Uuid,
    #[rush(soft_delete)]
    deleted_at: Option<i64>,
    #[belongs_to(key = folder_id, references = id)]
    folder: onrush_orm::BelongsTo<Folder>,
}

async fn state() -> (AppState, PubSub) {
    let repo = Repo::builder()
        .register::<Doc>()
        .register::<Folder>()
        .register::<Page>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let pubsub = PubSub::new();
    (
        AppState::new(&Config::for_test(), repo, pubsub.clone()),
        pubsub,
    )
}

async fn next(sub: &mut onrush_pubsub::Subscription) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(1), sub.recv())
        .await
        .expect("a message within a second")
        .expect("open")
}

#[tokio::test]
async fn the_app_publishes_each_notice_on_its_resource_and_record_topics() {
    let (state, pubsub) = state().await;
    let repo = state.repo().clone();
    let mut all = pubsub.subscribe(resource_topic::<Doc>());

    let doc = repo.create::<Doc>(&params("one")).await.unwrap();
    let other = repo.create::<Doc>(&params("two")).await.unwrap();
    let mut record = pubsub.subscribe(record_topic::<Doc>(doc.id));
    let mut bulk = pubsub.subscribe(bulk_topic::<Doc>());

    // The resource topic hears both creates, typed and decoded.
    for expected in [doc.id, other.id] {
        let bytes = next(&mut all).await;
        let changed = Changed::<Doc>::from_info("rush:changed:docs", &bytes).expect("a notice");
        assert_eq!(changed.kind, ChangeKind::Created);
        assert_eq!(changed.ids, vec![expected]);
    }

    // The record topic hears only its own row.
    repo.update::<Doc>(other.id, &params("elsewhere"))
        .await
        .unwrap();
    repo.update::<Doc>(doc.id, &params("mine")).await.unwrap();
    let bytes = next(&mut record).await;
    let changed = Changed::<Doc>::from_info(&record_topic::<Doc>(doc.id), &bytes).unwrap();
    assert_eq!(changed.kind, ChangeKind::Updated);
    assert_eq!(changed.ids, vec![doc.id]);
    assert_eq!(changed.fields, vec!["title".to_string()]);
    assert!(changed.may_affect(doc.id));

    // A bulk write names its ids (`RETURNING`): the record topic hears it as an update of
    // that row, and the bulk topic stays quiet.
    let n = repo
        .query::<Doc>()
        .update_all(Changeset::new().put(Doc::TITLE, "bulked"))
        .await
        .unwrap();
    assert_eq!(n, 2);
    let bytes = next(&mut record).await;
    let changed = Changed::<Doc>::from_info(&record_topic::<Doc>(doc.id), &bytes).unwrap();
    assert_eq!(changed.kind, ChangeKind::Updated);
    assert_eq!(changed.count, 2);
    assert!(changed.ids.contains(&doc.id) && changed.ids.contains(&other.id));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), bulk.recv())
            .await
            .is_err(),
        "a precise bulk write is not on the bulk topic"
    );

    // A coarse one (`coarse_notice`) names no ids: it reaches the bulk topic.
    repo.query::<Doc>()
        .coarse_notice()
        .update_all(Changeset::new().put(Doc::TITLE, "coarse"))
        .await
        .unwrap();
    let bytes = next(&mut bulk).await;
    let changed = Changed::<Doc>::from_info(&bulk_topic::<Doc>(), &bytes).unwrap();
    assert_eq!(changed.kind, ChangeKind::Bulk(BulkOp::Update));
    assert_eq!(changed.count, 2);
    assert!(changed.ids.is_empty());
    assert!(
        changed.may_affect(doc.id),
        "a bulk notice may be about any record"
    );
}

#[tokio::test]
async fn a_decoder_ignores_a_foreign_topic_a_foreign_resource_and_a_wrong_id_kind() {
    let (state, pubsub) = state().await;
    let mut all = pubsub.subscribe(resource_topic::<Doc>());
    state.repo().create::<Doc>(&params("x")).await.unwrap();
    let bytes = next(&mut all).await;

    assert!(Changed::<Doc>::from_info("rush:changed:docs", &bytes).is_some());
    assert!(Changed::<Doc>::from_info("rush:changed:docs:bulk", &bytes).is_some());
    assert!(Changed::<Doc>::from_info("room:docs", &bytes).is_none());
    assert!(Changed::<Doc>::from_info("rush:changed:docs_archive", &bytes).is_none());
    assert!(Changed::<Doc>::from_info("rush:changed:posts", &bytes).is_none());
    assert!(Changed::<Doc>::from_info("rush:changed:docs", b"{}").is_none());

    // An integer id is not a uuid `Doc` id: ignored, never mis-typed.
    let mut int_notice = onrush_orm::ChangeNotice::new("docs", ChangeKind::Updated);
    int_notice.ids = vec![onrush_orm::AnyId::Int(7)];
    assert!(Changed::<Doc>::from_info("rush:changed:docs", &int_notice.encode()).is_none());
}

#[tokio::test]
async fn nothing_is_published_when_nobody_listens() {
    let (state, pubsub) = state().await;
    state.repo().create::<Doc>(&params("quiet")).await.unwrap();
    assert_eq!(
        pubsub.topic_count(),
        0,
        "no subscriber, no topic, no payload kept alive"
    );
}

struct Sent(Mutex<Vec<(String, Vec<u8>)>>);
impl ClusterForwarder for Sent {
    fn forward(&self, topic: &str, payload: &[u8]) {
        self.0
            .lock()
            .unwrap()
            .push((topic.to_string(), payload.to_vec()));
    }
}

#[tokio::test]
async fn a_clustered_commit_is_one_envelope_carrying_every_notice() {
    let (state, pubsub) = state().await;
    let sent = Arc::new(Sent(Mutex::new(Vec::new())));
    pubsub.set_forwarder(sent.clone());

    // An autocommit write: one envelope (not one per topic), no local subscriber needed.
    let doc = state
        .repo()
        .create::<Doc>(&params("clustered"))
        .await
        .unwrap();
    {
        let sent = sent.0.lock().unwrap();
        assert_eq!(
            sent.len(),
            1,
            "{:?}",
            sent.iter().map(|s| &s.0).collect::<Vec<_>>()
        );
        assert_eq!(sent[0].0, CHANGE_BATCH_TOPIC);
        let batch = ChangeNotice::decode_batch(&sent[0].1).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].ids, vec![onrush_orm::AnyId::Uuid(doc.id)]);
    }
    sent.0.lock().unwrap().clear();

    // A transaction of three writes: still one envelope, in write order.
    state
        .repo()
        .transaction(async |tx| {
            tx.update::<Doc>(doc.id, &params("a")).await?;
            tx.update::<Doc>(doc.id, &params("b")).await?;
            tx.create::<Doc>(&params("c")).await?;
            Ok(())
        })
        .await
        .unwrap();
    let sent = sent.0.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let batch = ChangeNotice::decode_batch(&sent[0].1).unwrap();
    let kinds: Vec<_> = batch.iter().map(|n| n.kind).collect();
    assert_eq!(
        kinds,
        vec![
            ChangeKind::Updated,
            ChangeKind::Updated,
            ChangeKind::Created
        ]
    );
}

/// The receiving node expands a peer's batch into the topics its own subscribers listen to.
#[tokio::test]
async fn a_received_batch_is_fanned_out_locally_and_never_forwarded_again() {
    let (_state, pubsub) = state().await; // installs the relay
    let sent = Arc::new(Sent(Mutex::new(Vec::new())));
    pubsub.set_forwarder(sent.clone());
    let id = onrush_orm::uuid::Uuid::now_v7();
    let mut notice = ChangeNotice::new("docs", ChangeKind::Updated);
    notice.ids = vec![onrush_orm::AnyId::Uuid(id)];
    notice.count = 1;
    let mut all = pubsub.subscribe(resource_topic::<Doc>());
    let mut record = pubsub.subscribe(record_topic::<Doc>(id));
    let payload = ChangeNotice::encode_batch(&[notice.clone()]).remove(0);
    // What the cluster's receive path does with a peer's envelope.
    pubsub.deliver_from_peer(CHANGE_BATCH_TOPIC, payload);
    for sub in [&mut all, &mut record] {
        let got = ChangeNotice::decode(&next(sub).await).unwrap();
        assert_eq!(got, notice);
    }
    assert!(
        sent.0.lock().unwrap().is_empty(),
        "a relayed batch is not re-forwarded"
    );
}

/// Rolling upgrade: a node on the previous release sends one envelope per topic, each carrying
/// one notice; a node on this release still delivers those to its subscribers, byte for byte.
/// The other direction (this release's batch reaching an old node) is covered by
/// `an_old_node_ignores_a_batch`.
#[tokio::test]
async fn a_per_topic_envelope_from_an_older_node_is_still_delivered() {
    let (_state, pubsub) = state().await;
    let id = onrush_orm::uuid::Uuid::now_v7();
    let mut sub = pubsub.subscribe(record_topic::<Doc>(id));
    // The exact payload the previous release's `encode` wrote (a frozen fixture).
    let legacy = format!(
        r#"{{"v":1,"r":"docs","k":"updated","ids":["{id}"],"n":1,"f":["title"],"p":null,"a":null}}"#
    );
    pubsub.deliver_from_peer(&record_topic::<Doc>(id), legacy.clone().into_bytes());
    let bytes = next(&mut sub).await;
    assert_eq!(bytes, legacy.as_bytes());
    let changed = Changed::<Doc>::from_info(&record_topic::<Doc>(id), &bytes).unwrap();
    assert_eq!(changed.ids, vec![id]);
    assert_eq!(changed.fields, vec!["title".to_string()]);
}

/// Rolling upgrade, the other way: a node without the relay (the previous release) hands a
/// batch to the subscribers of the batch topic, of which there are none, and nothing else.
#[tokio::test]
async fn an_old_node_ignores_a_batch() {
    let old = PubSub::new(); // no sink, no relay: what the previous release has
    let id = onrush_orm::uuid::Uuid::now_v7();
    let mut sub = old.subscribe(record_topic::<Doc>(id));
    let mut notice = ChangeNotice::new("docs", ChangeKind::Updated);
    notice.ids = vec![onrush_orm::AnyId::Uuid(id)];
    let payload = ChangeNotice::encode_batch(&[notice]).remove(0);
    assert_eq!(
        old.deliver_from_peer(CHANGE_BATCH_TOPIC, payload.clone()),
        0
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sub.recv())
            .await
            .is_err(),
        "a node without the relay delivers nothing from a batch (a stale view until the next notice)"
    );
    // A batch version this build does not know is dropped by a node that has the relay.
    let (_state, new) = state().await;
    let mut sub = new.subscribe(record_topic::<Doc>(id));
    let future = String::from_utf8(payload)
        .unwrap()
        .replace("\"v\":1,\"b\"", "\"v\":2,\"b\"");
    new.deliver_from_peer(CHANGE_BATCH_TOPIC, future.into_bytes());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sub.recv())
            .await
            .is_err()
    );
}

fn upload(bytes: &[u8]) -> UploadedFile {
    UploadedFile::from_bytes(
        "cover",
        "c.png",
        Some("image/png".into()),
        Bytes::copy_from_slice(bytes),
    )
}

#[tokio::test]
async fn an_attachment_store_names_its_row_instead_of_a_bulk_notice() {
    let (state, _pubsub) = state().await;
    let repo = state.repo().clone();
    let doc = repo.create::<Doc>(&params("with cover")).await.unwrap();
    let log = ChangeLog::attach_repo(&repo);
    let storage = MemoryStorage::new();

    attachments::store::<Doc>(&repo, &storage, doc.id, "cover", &upload(b"img"))
        .await
        .unwrap();
    log.assert_emitted::<Doc>(ChangeKind::Updated)
        .assert_count(1)
        .assert_ids(&[doc.id])
        .assert_field("cover");
    assert_eq!(
        log.notices().len(),
        1,
        "no coarse bulk notice alongside: {:?}",
        log.notices()
    );

    // A store that matches no row (a missing id) writes nothing and says nothing.
    log.clear();
    let missing = onrush_orm::uuid::Uuid::now_v7();
    assert!(
        attachments::store::<Doc>(&repo, &storage, missing, "cover", &upload(b"img"))
            .await
            .is_err()
    );
    log.assert_nothing();
}

/// Building a second `AppState` over the same repo and pub/sub hub (a test harness, a second
/// router built from one boot) must not install a second sink on that hub: every notice
/// would reach each subscriber twice.
#[tokio::test]
async fn a_second_state_over_the_same_hub_does_not_double_deliver() {
    let (state, pubsub) = state().await;
    let repo = state.repo().clone();
    let _again = AppState::new(&Config::for_test(), repo.clone(), pubsub.clone());
    let mut all = pubsub.subscribe(resource_topic::<Doc>());
    repo.create::<Doc>(&params("once")).await.unwrap();
    next(&mut all).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), all.recv())
            .await
            .is_err(),
        "one write, one message"
    );
}

/// A parent-scoped row's notices reach the parent topic: create, update, destroy and a bulk
/// write, and another parent's topic hears none of them.
#[tokio::test]
async fn a_parent_topic_hears_its_children_only() {
    use onrush_orm::changes::parent_topic;
    let (state, pubsub) = state().await;
    let repo = state.repo().clone();
    let make = |name: &str| {
        let repo = repo.clone();
        let name = name.to_string();
        async move {
            repo.create::<Folder>(&[("name".to_string(), name)].into())
                .await
                .unwrap()
        }
    };
    let (a, b) = (make("a").await, make("b").await);
    let mut in_a = pubsub.subscribe(parent_topic::<Page>(a.id));
    let mut in_b = pubsub.subscribe(parent_topic::<Page>(b.id));
    let page = repo
        .transaction(async |tx| {
            tx.create_with::<Page>(
                Changeset::new()
                    .put(Page::TITLE, "p")
                    .put(Page::FOLDER_ID, a.id),
            )
            .await
        })
        .await
        .unwrap();
    let got =
        Changed::<Page>::from_info(&parent_topic::<Page>(a.id), &next(&mut in_a).await).unwrap();
    assert_eq!(got.kind, ChangeKind::Created);
    assert_eq!(got.parent, Some(onrush_orm::AnyId::Uuid(a.id)));
    assert!(got.may_affect_parent(a.id) && !got.may_affect_parent(b.id));

    assert!(repo.destroy::<Page>(page.id).await.unwrap());
    let got = Changed::<Page>::decode(&next(&mut in_a).await).unwrap();
    assert_eq!(
        got.kind,
        ChangeKind::Destroyed,
        "a destroy knows its parent"
    );
    assert!(repo.restore::<Page>(page.id).await.unwrap());
    assert_eq!(
        Changed::<Page>::decode(&next(&mut in_a).await)
            .unwrap()
            .kind,
        ChangeKind::Restored
    );
    repo.query::<Page>()
        .update_all(Changeset::new().put(Page::TITLE, "bulk"))
        .await
        .unwrap();
    let got = Changed::<Page>::decode(&next(&mut in_a).await).unwrap();
    assert_eq!(got.kind, ChangeKind::Updated);
    assert_eq!(got.ids, vec![page.id]);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), in_b.recv())
            .await
            .is_err(),
        "another parent hears nothing"
    );
}

/// App code cannot forge a batch: the hub refuses `broadcast`, `broadcast_local` and `forward`
/// on the batch topic, so a fake batch reaches neither the local relay nor the cluster. Only the
/// sink sends batches, and only a peer's envelope reaches the relay.
#[tokio::test]
async fn an_app_broadcast_on_the_batch_topic_is_refused() {
    assert!(onrush_pubsub::RESERVED_BUNDLE_TOPICS.contains(&CHANGE_BATCH_TOPIC));
    let (_state, pubsub) = state().await;
    let sent = Arc::new(Sent(Mutex::new(Vec::new())));
    pubsub.set_forwarder(sent.clone());
    let id = onrush_orm::uuid::Uuid::now_v7();
    let mut sub = pubsub.subscribe(record_topic::<Doc>(id));
    let mut fake = ChangeNotice::new("docs", ChangeKind::Updated);
    fake.ids = vec![onrush_orm::AnyId::Uuid(id)];
    let payload = ChangeNotice::encode_batch(&[fake]).remove(0);
    assert_eq!(pubsub.broadcast(CHANGE_BATCH_TOPIC, payload.clone()), 0);
    assert_eq!(
        pubsub.broadcast_local(CHANGE_BATCH_TOPIC, payload.clone()),
        0
    );
    pubsub.forward(CHANGE_BATCH_TOPIC, &payload);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), sub.recv())
            .await
            .is_err(),
        "a forged batch reached a local subscriber"
    );
    assert!(
        sent.0.lock().unwrap().is_empty(),
        "a forged batch reached the cluster"
    );
}
