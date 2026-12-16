//! `#[onrush_orm::actions]` on a resource: both shapes (sync, async with `ctx`), arguments by
//! handle and by name, `ACTION_*` handles, and the schema's action specs. The engine's
//! behaviour is covered end-to-end in `onrush-orm`'s `typed_actions` tests.
use onrush_orm::prelude::*;
use onrush_orm::actions;
use onrush_orm::Result;

#[derive(Clone, toasty::Model, Resource)]
struct Post {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
    #[rush(readonly)]
    published: bool,
    #[rush(actor)]
    author_id: i64,
}

#[actions]
impl Post {
    /// Publish a draft so readers can see it.
    #[action]
    fn publish(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, true))
    }

    #[action(args(Post::TITLE))]
    async fn retitle(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let title = ctx.arg(Post::TITLE)?.unwrap_or_default();
        Ok(Changeset::new().put(Post::TITLE, title))
    }

    #[action(args("title"))]
    fn by_name(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    #[action(edges(json, mcp))]
    fn narrowed(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    #[action(args(Post::TITLE), edges(html))]
    fn html_later(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    /// A collection action: no receiver, creates one record.
    #[action(args(Post::TITLE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Post::PUBLISHED, false))
    }

    #[action(args(Post::TITLE))]
    async fn issue(ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = ctx.arg(Post::TITLE)?;
        let _ = ctx.arg(Self::TITLE)?;
        Ok(Changeset::new())
    }

    /// `prepare` with a plain path, a module path and a turbofish.
    #[action(prepare = prep_plain)]
    async fn prepped(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = ctx.prepared::<u32>()?;
        Ok(Changeset::new())
    }

    #[action(prepare = prep::generic::<Post>)]
    async fn prepped_generic(&self, ctx: &ActionContext) -> Result<Changeset<Self>> {
        let _ = ctx.prepared::<usize>()?;
        Ok(Changeset::new())
    }

    #[policy(action = draft)]
    fn may_draft(actor: &Actor) -> Access {
        actor.user_any_id().is_some().into()
    }

    // not an action: ordinary methods in the block are left alone
    fn helper(&self) -> bool {
        self.published
    }
}

async fn prep_plain(_ctx: &PrepareContext<'_>) -> Result<u32> {
    Ok(1)
}

mod prep {
    pub async fn generic<T>(
        _ctx: &onrush_orm::PrepareContext<'_>,
    ) -> onrush_orm::Result<usize> {
        Ok(std::mem::size_of::<T>())
    }
}

// A resource without typed actions needs no flag and no impl.
#[derive(Clone, toasty::Model, Resource)]
struct Plain {
    #[key]
    #[auto]
    id: Uuid,
    name: String,
}

async fn call(repo: &Repo, id: Uuid) -> Result<Post> {
    let _typed: ActionRef<Post> = Post::ACTION_PUBLISH;
    let _collection: CollectionActionRef<Post> = Post::ACTION_DRAFT;
    let _made: Post = repo.as_actor(Actor::user(1)).run_collection(Post::ACTION_ISSUE).await?;
    let args = std::collections::BTreeMap::from([("title".to_string(), "x".to_string())]);
    repo.as_actor(Actor::user(1)).run_with_args(Post::ACTION_RETITLE, id, &args).await?;
    repo.run(Post::ACTION_PUBLISH, id).await
}

fn main() {
    let schema = Post::resource_schema();
    let names: Vec<_> = schema.actions.iter().map(|a| a.name).collect();
    assert!(names.contains(&"publish") && names.contains(&"retitle"));
    let publish = schema.actions.iter().find(|a| a.name == "publish").unwrap();
    assert_eq!(publish.description, Some("Publish a draft so readers can see it."));
    let retitle = schema.actions.iter().find(|a| a.name == "retitle").unwrap();
    assert_eq!(retitle.accepts, &["title"]);
    // `ActionSpec` stays `Copy`, built in a `const`; typed, every edge unless narrowed
    const SPEC: ActionSpec = ActionSpec::new("x", ActionKind::Custom, &[], true, Returns::Record, true)
        .typed(Edges::JSON.union(Edges::MCP));
    let copy = SPEC;
    assert!(copy.typed && copy.edges.contains(Edges::JSON) && !copy.edges.contains(Edges::HTML));
    assert!(publish.typed && publish.edges == Edges::ALL);
    let narrowed = schema.actions.iter().find(|a| a.name == "narrowed").unwrap();
    assert_eq!(narrowed.edges, Edges::JSON.union(Edges::MCP));
    assert!(narrowed.enabled_on(Edges::MCP) && !narrowed.enabled_on(Edges::HTML));
    let html = schema.actions.iter().find(|a| a.name == "html_later").unwrap();
    assert_eq!(html.edges, Edges::HTML);
    assert!(Plain::resource_schema().actions.iter().all(|a| a.kind != ActionKind::Custom));
    let prepped = schema.actions.iter().find(|a| a.name == "prepped_generic").unwrap();
    assert!(prepped.prepare);
    let _ = (call, Post::ACTION_BY_NAME.name());
}
