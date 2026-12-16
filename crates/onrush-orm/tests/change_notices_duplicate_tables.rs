//! Two resources on one table would share change-notice topics (they key on the table name), so
//! `connect` refuses the pair with a named error, before Toasty 0.12 would panic on it ("TODO:
//! handle mapping many models to one table").

use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, toasty};

mod blog {
    use super::*;
    #[derive(Clone, toasty::Model, Resource)]
    pub struct Post {
        #[key]
        #[auto]
        pub id: Uuid,
        pub title: String,
    }
}

mod news {
    use super::*;
    #[derive(Clone, toasty::Model, Resource)]
    pub struct Post {
        #[key]
        #[auto]
        pub id: Uuid,
        pub title: String,
    }
}

#[tokio::test]
async fn two_same_named_resources_are_refused_at_connect() {
    let result = Repo::builder()
        .register::<blog::Post>()
        .register::<news::Post>()
        .connect("sqlite::memory:")
        .await;
    let message = match result {
        Ok(_) => panic!("two resources on one table must be refused"),
        Err(e) => e.to_string(),
    };
    assert!(message.contains("share table `posts`"), "{message}");
    assert!(message.contains("#[table"), "names the fix: {message}");
}

#[tokio::test]
async fn one_of_them_alone_connects() {
    Repo::builder()
        .register::<blog::Post>()
        .connect("sqlite::memory:")
        .await
        .expect("a single Post is fine");
}
