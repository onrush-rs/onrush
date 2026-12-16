//! `#[rush(parent)]` at the data layer, on SQLite. The cases live in
//! `common/parent_cases.rs` so the PostgreSQL lane (`postgres.rs`) runs the same assertions.

#[path = "common/parent_cases.rs"]
mod cases;

macro_rules! sqlite_case {
    ($($name:ident),* $(,)?) => {$(
        #[tokio::test]
        async fn $name() {
            let repo = cases::sqlite_repo().await;
            cases::$name(&repo).await;
        }
    )*};
}

sqlite_case!(
    case_stamp_and_never_castable,
    case_under_hidden_parent_is_not_found,
    case_direct_actor_access_is_refused,
    case_reads_are_scoped_to_the_parent,
    case_member_writes_under_another_parent_do_nothing,
    case_the_key_match_is_in_the_write_itself,
    case_the_key_is_stamped_and_cannot_be_moved,
    case_actions_restore_purge_and_may_under_the_parent,
    case_plain_child_is_as_open_as_its_parent,
    case_policy_child_is_matched_in_the_write,
);

use onrush_orm::Repo;

// A parent that is itself parent-scoped: its read scope includes its own parent's. A chain
// `Shelf (owned) -> Row (plain) -> Slot (plain)`: loading a slot's parent (a row) must also read
// the row's shelf under the actor's scope, or a plain middle level would expose every hidden
// shelf's grandchildren to anyone holding a row id.
mod chain {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    #[derive(Clone, toasty::Model, Resource)]
    pub struct ChShelf {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
        #[rush(actor)]
        pub owner_id: i64,
        #[has_many]
        pub rows: onrush_orm::HasMany<ChRow>,
    }

    #[derive(Clone, toasty::Model, Resource)]
    pub struct ChRow {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
        #[rush(parent)]
        #[index]
        pub ch_shelf_id: Uuid,
        #[belongs_to(key = ch_shelf_id, references = id)]
        pub ch_shelf: onrush_orm::BelongsTo<ChShelf>,
        #[has_many]
        pub slots: onrush_orm::HasMany<ChSlot>,
    }

    #[derive(Clone, toasty::Model, Resource)]
    pub struct ChSlot {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(required)]
        pub name: String,
        #[rush(parent)]
        #[index]
        pub ch_row_id: Uuid,
        #[belongs_to(key = ch_row_id, references = id)]
        pub ch_row: onrush_orm::BelongsTo<ChRow>,
    }

    // Two parent-scoped models that name each other: a data cycle must end, not recurse forever.
    #[derive(Clone, toasty::Model, Resource)]
    pub struct CyA {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(parent)]
        #[index]
        pub cy_b_id: Uuid,
        #[belongs_to(key = cy_b_id, references = id)]
        pub cy_b: onrush_orm::BelongsTo<CyB>,
        #[has_many]
        pub b_rows: onrush_orm::HasMany<CyB>,
    }

    #[derive(Clone, toasty::Model, Resource)]
    pub struct CyB {
        #[key]
        #[auto]
        pub id: Uuid,
        #[rush(parent)]
        #[index]
        pub cy_a_id: Uuid,
        #[belongs_to(key = cy_a_id, references = id)]
        pub cy_a: onrush_orm::BelongsTo<CyA>,
        #[has_many]
        pub a_rows: onrush_orm::HasMany<CyA>,
    }
}

#[tokio::test]
async fn a_parent_scoped_parent_is_read_under_its_own_parents_scope_too() {
    use chain::*;
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Actor, Changeset, Resource};

    let repo = Repo::builder()
        .register::<ChShelf>()
        .register::<ChRow>()
        .register::<ChSlot>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let shelf = |owner: i64| {
        let repo = repo.clone();
        async move {
            repo.create_with::<ChShelf>(
                Changeset::new()
                    .put(ChShelf::NAME, "s")
                    .put(ChShelf::OWNER_ID, owner),
            )
            .await
            .unwrap()
        }
    };
    let mine = shelf(1).await;
    let theirs = shelf(2).await;
    let row = |s: Uuid| {
        let repo = repo.clone();
        async move {
            repo.create_with::<ChRow>(
                Changeset::new()
                    .put(ChRow::NAME, "r")
                    .put(ChRow::CH_SHELF_ID, s),
            )
            .await
            .unwrap()
        }
    };
    let my_row = row(mine.id).await;
    let their_row = row(theirs.id).await;
    let link = ChSlot::RUSH_PARENT.unwrap();
    let alice = Actor::user(1i64);

    // My row (on my shelf) loads.
    (link.load)(&repo, &alice, &my_row.id.to_string())
        .await
        .unwrap();
    // A row on a shelf I cannot read is as hidden as the shelf: 404, for me and for anonymous.
    for actor in [alice, Actor::Anonymous] {
        let err = (link.load)(&repo, &actor, &their_row.id.to_string())
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), 404, "{err}");
    }
    // System is exempt all the way up.
    (link.load)(&repo, &Actor::System, &their_row.id.to_string())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_cyclic_parent_chain_ends_instead_of_recursing_forever() {
    use chain::*;
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Actor, Changeset, Resource};

    let repo = Repo::builder()
        .register::<CyA>()
        .register::<CyB>()
        // The test writes a key that names a row nobody made, and a cycle of keys.
        .foreign_keys(false)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    // a -> b -> a: written by trusted server code (no edge can make one: keys are immutable).
    let a = repo
        .create_with::<CyA>(Changeset::new().put(CyA::CY_B_ID, Uuid::now_v7()))
        .await
        .unwrap();
    let b = repo
        .create_with::<CyB>(Changeset::new().put(CyB::CY_A_ID, a.id))
        .await
        .unwrap();
    repo.update_with::<CyA>(a.id, Changeset::new().put(CyA::CY_B_ID, b.id))
        .await
        .unwrap();
    let link = CyB::RUSH_PARENT.unwrap();
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        (link.load)(&repo, &Actor::user(1i64), &a.id.to_string()),
    )
    .await
    .expect("the parent chain must end")
    .unwrap_err();
    assert!(err.status_code() >= 400, "{err}");
}

// Two models may share a struct name in different modules: a handle is narrowed to a parent
// *type*, never a name, or `under::<forum::Post>(id)` would reach `blog::Comment` rows whose key
// equals a forum post's id (with `i64` keys, every id collides) without reading the blog post.
mod same_name {
    use onrush_orm::uuid::Uuid;
    use onrush_orm::{Resource, toasty};

    pub mod blog {
        use super::*;
        #[derive(Clone, toasty::Model, Resource)]
        #[table = "sn_blog_posts"]
        pub struct Post {
            #[key]
            #[auto]
            pub id: Uuid,
            #[rush(actor)]
            pub owner_id: i64,
            #[has_many]
            pub comments: onrush_orm::HasMany<Comment>,
        }

        #[derive(Clone, toasty::Model, Resource)]
        #[table = "sn_comments"]
        pub struct Comment {
            #[key]
            #[auto]
            pub id: Uuid,
            pub body: String,
            #[rush(parent)]
            #[index]
            pub post_id: Uuid,
            #[belongs_to(key = post_id, references = id)]
            pub post: onrush_orm::BelongsTo<Post>,
        }
    }

    pub mod forum {
        use super::*;
        #[derive(Clone, toasty::Model, Resource)]
        #[table = "sn_forum_posts"]
        pub struct Post {
            #[key]
            #[auto]
            pub id: Uuid,
            pub title: String,
        }
    }
}

#[tokio::test]
async fn a_handle_is_narrowed_to_a_parent_type_not_a_name() {
    use onrush_orm::{Actor, Changeset};
    use same_name::{blog, forum};

    let repo = Repo::builder()
        .register::<blog::Post>()
        .register::<blog::Comment>()
        .register::<forum::Post>()
        // The comment's key names a row of another table: it only matches by value.
        .foreign_keys(false)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let public = repo
        .create_with::<forum::Post>(Changeset::new().put(forum::Post::TITLE, "public"))
        .await
        .unwrap();
    // A comment whose key equals the forum post's id: its blog post is nobody's to read.
    let secret = repo
        .create_with::<blog::Comment>(
            Changeset::new()
                .put(blog::Comment::BODY, "secret")
                .put(blog::Comment::POST_ID, public.id),
        )
        .await
        .unwrap();
    let actor = Actor::user(9i64);
    let wrong = repo
        .as_actor(actor)
        .under::<forum::Post>(public.id)
        .await
        .unwrap();
    let err = wrong.fetch::<blog::Comment>(secret.id).await.unwrap_err();
    assert_eq!(err.status_code(), 500, "{err}");
    // The real parent still narrows.
    let mine = repo
        .create_with::<blog::Post>(Changeset::new().put(blog::Post::OWNER_ID, 9i64))
        .await
        .unwrap();
    let child = repo
        .create_with::<blog::Comment>(
            Changeset::new()
                .put(blog::Comment::BODY, "b")
                .put(blog::Comment::POST_ID, mine.id),
        )
        .await
        .unwrap();
    let under = repo
        .as_actor(actor)
        .under::<blog::Post>(mine.id)
        .await
        .unwrap();
    assert!(
        under
            .fetch::<blog::Comment>(child.id)
            .await
            .unwrap()
            .is_some()
    );
}
