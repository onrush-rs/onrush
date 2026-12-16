use onrush_core::form_draft::FormDraft;
use onrush_orm::{Actor, Error, StoredDraft, prelude::*};

#[derive(Clone, toasty::Model, Resource)]
#[rush(sign_in_required)]
struct Draft {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    #[rush(lock_version)]
    revision: i64,
    #[rush(updated_at)]
    updated_at: i64,
    #[rush(private)]
    payload: String,
}
impl StoredDraft for Draft {
    fn draft_payload(&self) -> &str {
        &self.payload
    }
    fn draft_revision(&self) -> i64 {
        self.revision
    }
    fn draft_updated_at(&self) -> i64 {
        self.updated_at
    }
}
#[tokio::test]
async fn take_checks_owner_revision_and_rollback() {
    let repo = Repo::builder()
        .register::<Draft>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let me = repo.as_actor(Actor::user(1_i64));
    let payload = FormDraft::<_, 1>::new(42).encode().unwrap();
    let d = me
        .create_with(Changeset::new().put(Draft::PAYLOAD, payload))
        .await
        .unwrap();
    assert_eq!(
        *d.resume_draft::<i64, 1>(d.updated_at + 9, 10)
            .unwrap()
            .data(),
        42
    );
    assert!(d.resume_draft::<i64, 1>(d.updated_at + 10, 10).is_err());
    let (id, rev) = (d.id, d.revision);
    let other = repo.as_actor(Actor::user(2_i64));
    assert!(
        other
            .transaction(async |tx| tx.take_draft::<Draft>(id, rev).await)
            .await
            .is_err()
    );
    assert!(
        me.transaction(async |tx| tx.take_draft::<Draft>(id, rev + 1).await)
            .await
            .is_err()
    );
    let rolled_back = me
        .transaction(async |tx| {
            tx.take_draft::<Draft>(id, rev).await?;
            Err::<(), _>(Error::invalid("Retry"))
        })
        .await;
    assert!(rolled_back.is_err());
    me.transaction(async |tx| tx.take_draft::<Draft>(id, rev).await)
        .await
        .unwrap();
    assert!(me.fetch::<Draft>(id).await.unwrap().is_none());
}
