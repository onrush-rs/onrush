//! A uuid-keyed pair of models compiles: the key type is `Resource::Id`, the FK is an
//! ordinary `FieldRef<_, Uuid>`, and the typed relation handles and filters work.
use onrush_orm::uuid::Uuid;
use onrush_orm::{
    Actions, FieldRef, Managed, ManyRel, OneRel, RecordId, RelationRef, Repo, Resource, toasty,
};

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[has_many]
    comments: toasty::Deferred<Vec<Comment>>,
}

#[derive(Clone, toasty::Model, Resource)]
struct Comment {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    body: String,
    #[index]
    post_id: Uuid,
    #[belongs_to(key = post_id, references = id)]
    post: toasty::Deferred<Post>,
}

/// The id type flows through the repo verbs by value.
async fn by_id(repo: &Repo, id: Uuid) {
    let _: Option<Post> = repo.fetch::<Post>(id).await.unwrap();
    let _: bool = repo.destroy::<Post>(id).await.unwrap();
    let _ = Post::run(repo, "show", onrush_orm::ActionCall::new().id(id)).await;
}

fn assert_id<R: Resource<Id = Uuid>>() {}
fn assert_kind<K: RecordId>() {}

fn main() {
    assert_id::<Post>();
    assert_id::<Comment>();
    assert_kind::<<Post as Resource>::Id>();
    let _ = by_id;

    let _: RelationRef<Post, Comment, ManyRel> = Post::COMMENTS;
    let _: RelationRef<Comment, Post, OneRel> = Comment::POST;
    let _: FieldRef<Post, Uuid, Managed> = Post::ID;
    let _: FieldRef<Comment, Uuid> = Comment::POST_ID;
    let _ = Comment::POST_ID.eq(Uuid::nil());
    let _ = Comment::POST_ID.is_in([Uuid::nil()]);
    let _ = Post::ID.gt(Uuid::nil());
}
