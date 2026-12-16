//! A hand-written `Resource::authorize` / `actor_aware` override was removed in 0.26: the
//! derive plumbing is `rush_authorize` / `rush_actor_aware`, so the old names do not compile.
//! Write the rule as `#[policy]` instead.
use onrush_orm::uuid::Uuid;
use onrush_orm::{Action, Actor, Changes, Resource, ResourceSchema, Result, toasty};

struct Document;

impl Resource for Document {
    type Id = Uuid;

    fn permitted() -> &'static [&'static str] {
        &[]
    }
    fn resource_schema() -> &'static ResourceSchema {
        static S: ResourceSchema = ResourceSchema::new("Document");
        &S
    }
    fn actor_aware() -> bool {
        true
    }
    fn authorize(_: &Actor, _: Action, _: Option<&Self>) -> Result<()> {
        Ok(())
    }
    async fn rush_create(_: &mut dyn toasty::Executor, _: &Changes) -> Result<Self> {
        unimplemented!()
    }
    async fn rush_get(_: &mut dyn toasty::Executor, _: Uuid) -> Result<Option<Self>> {
        unimplemented!()
    }
    async fn rush_list(_: &mut dyn toasty::Executor) -> Result<Vec<Self>> {
        unimplemented!()
    }
    async fn rush_update(_: &mut dyn toasty::Executor, _: Uuid, _: &Changes) -> Result<Self> {
        unimplemented!()
    }
    async fn rush_delete(_: &mut dyn toasty::Executor, _: Uuid) -> Result<bool> {
        unimplemented!()
    }
    async fn rush_count(_: &mut dyn toasty::Executor) -> Result<u64> {
        unimplemented!()
    }
    async fn rush_find_unique(
        _: &mut dyn toasty::Executor,
        _: &str,
        _: &str,
    ) -> Result<Option<Self>> {
        unimplemented!()
    }
}

fn main() {}
