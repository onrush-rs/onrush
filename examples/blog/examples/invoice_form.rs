//! Run with `cargo run -p blog --example invoice_form`. Everything stays in memory.
use onrush::prelude::*;
use onrush_test::TestClient;

onrush::routes! {
    get "/invoices/new" => form;
    post "/invoices" => create;
}

#[onrush::resource]
struct Invoice {
    #[rush(actor)]
    owner_id: i64,
    #[rush(required)]
    title: String,
    #[rush(lock_version)]
    revision: i64,
    #[has_many]
    lines: HasMany<Line>,
    #[many_to_many(through = InvoiceTag)]
    tags: ManyToMany<Tag>,
}

#[onrush::resource]
struct Line {
    #[index]
    #[rush(parent)]
    invoice_id: Uuid,
    #[belongs_to(key = invoice_id, references = id)]
    invoice: BelongsTo<Invoice>,
    #[rush(min = 1)]
    qty: i64,
}

#[onrush::resource]
struct Tag {
    #[rush(label)]
    name: String,
}

#[onrush::resource]
#[unique(invoice_id, tag_id)]
struct InvoiceTag {
    #[index]
    invoice_id: Uuid,
    #[belongs_to(key = invoice_id, references = id)]
    invoice: BelongsTo<Invoice>,
    #[index]
    tag_id: Uuid,
    #[belongs_to(key = tag_id, references = id)]
    tag: BelongsTo<Tag>,
}

#[derive(FromParams)]
struct LineInput {
    qty: i64,
}

async fn form(conn: Conn) -> Result<Response> {
    let html = conn
        .form("/invoices")
        .field(Field::text("title"))
        .field(Field::number("lines[0][qty]"))
        .field(Field::number("lines[1][qty]"))
        .submit("Save invoice");
    Ok(Html(html.to_string()).into_response())
}

async fn create(conn: Conn) -> Result<Response> {
    let invoice = Changeset::new().cast(conn.params(), Invoice::TITLE);
    let lines = conn
        .input()
        .typed_rows::<LineInput>("lines")?
        .into_values()
        .map(|line| Changeset::new().put(Line::QTY, line.qty))
        .collect();
    // The repo sets the owner and the foreign key. Either all rows save or none do.
    conn.as_actor().await.create_nested(invoice, lines).await?;
    Ok(conn.redirect("/invoices/new"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let app = Onrush::new(Config::for_test(), repo.clone())
        .startup()
        .await?;
    let state = app.state().clone();
    let router = PolicyRouter::browser(routes(), state.clone());
    let client = TestClient::from_final(app.final_router(router).await?, state);
    client.log_in(7_i64);

    let form = |qty| {
        [
            ("title", "Trip"),
            ("lines[0][qty]", "2"),
            ("lines[1][qty]", qty),
        ]
    };
    client
        .post_form("/invoices", &form("0"))
        .await
        .assert_status(422);
    assert_eq!(repo.count::<Invoice>().await?, 0);
    assert_eq!(repo.count::<Line>().await?, 0);
    client
        .post_form("/invoices", &form("4"))
        .await
        .assert_status(303);

    let db = repo.as_actor(Actor::user(7));
    let invoices = db.list::<Invoice>().await?;
    let lines = db.preload_many(&invoices, Invoice::LINES).await?;
    let draft = &invoices[0];
    assert_eq!(lines[&draft.id].len(), 2);

    // Aggregate the whole page without loading each invoice's lines again.
    let groups = db.group_related(&invoices, Invoice::LINES)?;
    assert_eq!(groups.sum(Line::QTY).await?[&draft.id], Some(6));
    // Find the ten largest invoices with at least six units each.
    // One statement ranks IDs. A second loads this page as the viewer.
    let ranked = onrush_test::assert_queries(
        2,
        db.order_by_sum(Invoice::LINES, Line::QTY, SortDir::Desc)
            .at_least(6_i64)
            .limit(10)
            .all(),
    )
    .await?;
    assert_eq!(ranked[0].id, draft.id);

    let change = NestedEdit::Update {
        id: lines[&draft.id][0].id,
        version: None, // Only the invoice has a revision in this example.
        changes: Changeset::new().put(Line::QTY, 3_i64),
    };
    let (edited, saved) = db
        .update_nested(
            draft.id,
            Some(draft.revision),
            Changeset::new().put(Invoice::TITLE, "Trip expenses"),
            "lines",
            std::collections::BTreeMap::from([(7, change)]),
        )
        .await?;
    assert_eq!(saved[&7].qty, 3);
    let draft = &edited;

    // Keep the version the editor saw. A second save of that version must fail.
    let tag = repo
        .create_with::<Tag>(Changeset::new().put(Tag::NAME, "Travel"))
        .await?;
    let rename = || Changeset::new().put(Invoice::TITLE, "Work trip");
    db.update_linked(draft, rename(), Invoice::TAGS, [tag.id])
        .await?;
    let stale = db
        .update_linked(draft, rename(), Invoice::TAGS, [])
        .await
        .unwrap_err();
    assert_eq!(stale.status_code(), 409);
    assert_eq!(
        db.preload_many(&invoices, Invoice::TAGS).await?[&draft.id][0].id,
        tag.id
    );
    assert!(
        repo.as_actor(Actor::user(8))
            .list::<Invoice>()
            .await?
            .is_empty()
    );
    println!("Saved two lines and a tag. Rejected an invalid line and a stale edit.");
    Ok(())
}
