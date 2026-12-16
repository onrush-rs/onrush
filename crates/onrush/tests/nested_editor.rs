//! Exercise the real form with an owner, a dependent picker and two browser tabs.
use onrush::prelude::*;
use onrush_test::TestClient;

onrush::routes! {
    get "/bills/new" => new;
    get "/bills/{id}/edit" => edit;
    post "/bills" => create;
    post "/bills/{id}" => update;
}

#[onrush::resource(id=i64)]
struct Supplier {
    #[rush(actor)]
    owner_id: i64,
    #[rush(label)]
    name: String,
}

#[onrush::resource(id=i64)]
struct Product {
    #[rush(actor)]
    owner_id: i64,
    #[rush(label)]
    name: String,
    #[index]
    supplier_id: i64,
    #[belongs_to(key=supplier_id,references=id)]
    supplier: BelongsTo<Supplier>,
}

fn manager(a: &Actor) -> bool {
    a.is(42_i64)
}

#[onrush::resource(id=i64)]
struct Bill {
    #[rush(actor)]
    owner_id: i64,
    #[rush(required)]
    title: String,
    #[rush(read_if=manager)]
    internal_note: Option<String>,
    #[rush(lock_version)]
    revision: i64,
    #[has_many]
    lines: HasMany<Line>,
}

#[onrush::resource(id=i64)]
struct Line {
    #[index]
    #[rush(parent)]
    bill_id: i64,
    #[belongs_to(key=bill_id,references=id)]
    bill: BelongsTo<Bill>,
    #[index]
    #[rush(required)]
    supplier_id: i64,
    #[belongs_to(key=supplier_id,references=id)]
    supplier: BelongsTo<Supplier>,
    #[index]
    #[rush(required)]
    product_id: i64,
    #[belongs_to(key=product_id,references=id)]
    product: BelongsTo<Product>,
    #[rush(required, min = 1)]
    qty: i64,
    #[rush(lock_version)]
    revision: i64,
}

fn editor() -> NestedEditor<Bill, Line> {
    NestedEditor::new("/bills", "lines", "editor.html")
        .layout(
            |form| form.map_field("title", |f| f.label("Bill name")),
            |line| line.fields_first(&["qty"]),
        )
        .totals(|_, lines: &[Changeset<Line>]| {
            vec![(
                "Units".into(),
                lines
                    .iter()
                    .filter_map(|line| line.get(Line::QTY))
                    .sum::<i64>()
                    .to_string(),
            )]
        })
}
async fn new(conn: Conn) -> Result<Response> {
    editor().new_page(conn).await
}
async fn edit(conn: Conn) -> Result<Response> {
    editor().edit(conn).await
}
async fn create(conn: Conn) -> Result<Response> {
    editor().create(conn).await
}
async fn update(conn: Conn) -> Result<Response> {
    editor().update(conn).await
}

#[tokio::test]
async fn scoped_picker_and_review() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let app = Onrush::new(Config::for_test(), repo.clone())
        .templates("tests/fixtures/editor")
        .startup()
        .await?;
    let state = app.state().clone();
    let router = PolicyRouter::browser(routes(), state.clone());
    let client = TestClient::from_final(app.final_router(router).await?, state);
    client.log_in(1);
    let db = repo.as_actor(Actor::user(1));
    let supplier = |name| Changeset::new().put(Supplier::NAME, name);
    let a = db.create_with(supplier("North")).await?;
    let b = db.create_with(supplier("South")).await?;
    let product = |id, name, owner| {
        Changeset::new()
            .put(Product::NAME, name)
            .put(Product::SUPPLIER_ID, id)
            .put(Product::OWNER_ID, owner)
    };
    let milk = repo.create_with(product(a.id, "Milk", 1_i64)).await?;
    let tea = repo.create_with(product(b.id, "Tea", 1_i64)).await?;
    let hidden = repo.create_with(product(a.id, "Hidden", 2_i64)).await?;
    let url = "/bills";
    let new = client.get("/bills/new").await;
    new.assert_status(200).assert_text_contains("North");
    assert!(!new.text().contains("Milk"));
    let supplier_id = a.id.to_string();
    let milk_id = milk.id.to_string();
    let form = |intent, item| {
        [
            ("_intent", intent),
            ("title", "Draft"),
            ("lines[7][supplier_id]", supplier_id.as_str()),
            ("lines[7][product_id]", item),
            ("lines[7][qty]", "2"),
        ]
    };
    let partial = client.htmx().post_form(url, &form("", "")).await;
    partial
        .assert_status(200)
        .assert_text_contains("Milk")
        .assert_text_contains("Draft")
        .assert_text_contains("Bill name")
        .assert_text_contains("Complete each line");
    client
        .htmx()
        .post_form(url, &form("", &milk_id))
        .await
        .assert_text_contains("<output>2</output>");
    assert!(!partial.text().contains("Tea"));
    assert!(!partial.text().contains("Hidden"));
    let forged_ids = [tea.id.to_string(), hidden.id.to_string()];
    for forged in &forged_ids {
        client
            .post_form(url, &form("save", forged.as_str()))
            .await
            .assert_status(422);
    }
    assert_eq!(repo.count::<Bill>().await?, 0);
    client
        .post_form(url, &form("save", &milk_id))
        .await
        .assert_status(303);
    let bill = db.list::<Bill>().await?.remove(0);
    let line = db
        .under::<Bill>(bill.id)
        .await?
        .list::<Line>()
        .await?
        .remove(0);
    let url = format!("/bills/{}", bill.id);
    client
        .get(&format!("{url}/edit"))
        .await
        .assert_status(200)
        .assert_text_contains("Milk");
    repo.update_with(
        bill.id,
        Changeset::new()
            .put(Bill::TITLE, "New <name>")
            .put(Bill::INTERNAL_NOTE, "Secret"),
    )
    .await?;
    let stale = [
        ("_intent", "save"),
        ("title", "My entry"),
        ("revision", "1"),
    ];
    let review = client.htmx().post_form(&url, &stale).await;
    review
        .assert_status(409)
        .assert_text_contains("My entry")
        .assert_text_contains("Currently saved: New &lt;name&gt;")
        .assert_text_contains("Save reviewed changes");
    assert!(!review.text().contains("Secret"));
    assert!(!review.text().contains("internal_note"));
    assert_eq!(review.header("hx-retarget"), Some("#rush-editor"));
    let retry = |version| {
        [
            ("_intent", "retry"),
            ("title", "My entry"),
            ("revision", "1"),
            ("_reviewed", version),
        ]
    };
    db.update_with(bill.id, Changeset::new().put(Bill::TITLE, "Third"))
        .await?;
    client
        .post_form(&url, &retry("2"))
        .await
        .assert_status(409)
        .assert_text_contains("Third");
    client.post_form(&url, &retry("3")).await.assert_status(303);
    assert_eq!(db.fetch_or_404::<Bill>(bill.id).await?.title, "My entry");

    let id = line.id.to_string();
    db.under::<Bill>(bill.id)
        .await?
        .update_with(line.id, Changeset::new().put(Line::QTY, 8_i64))
        .await?;
    let mut stale = form("save", &milk_id).to_vec();
    stale.extend([
        ("revision", "4"),
        ("lines[7][id]", &id),
        ("lines[7][revision]", "1"),
    ]);
    let conflict = client.post_form(&url, &stale).await;
    conflict
        .assert_status(409)
        .assert_text_contains("Currently saved: 8")
        .assert_text_contains("lines[7][_reviewed]");
    assert_eq!(db.fetch_or_404::<Bill>(bill.id).await?.revision, 4);
    stale[0] = ("_intent", "retry");
    stale.push(("lines[7][_reviewed]", "2"));
    client.post_form(&url, &stale).await.assert_status(303);
    assert_eq!(
        db.under::<Bill>(bill.id)
            .await?
            .fetch_or_404::<Line>(line.id)
            .await?
            .qty,
        2
    );
    // The original signed fields let the server distinguish the untouched
    // quantity from the edited title. A forged baseline gets manual review.
    let load = || async { client.get(&format!("{url}/edit")).await.text() };
    fn original(html: &str, name: &str) -> String {
        html.split_once(&format!(r#"name="{name}" value=""#))
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    }
    let html = load().await;
    let token = original(&html, "lines[0][_original]");
    let parent_token = original(&html, "_original");
    let child = db.under::<Bill>(bill.id).await?;
    child
        .update_with(line.id, Changeset::new().put(Line::QTY, 11_i64))
        .await?;
    let mut independent = form("save", &milk_id).to_vec();
    independent.extend([
        ("revision", "5"),
        ("_original", &parent_token),
        ("lines[7][id]", &id),
        ("lines[7][revision]", "3"),
        ("lines[7][_original]", "bad"),
    ]);
    independent[1] = ("title", "My separate change");
    client
        .post_form(&url, &independent)
        .await
        .assert_status(409);
    independent.pop();
    independent.push(("lines[7][_original]", &token));
    client
        .post_form(&url, &independent)
        .await
        .assert_status(303);
    assert_eq!(child.fetch_or_404::<Line>(line.id).await?.qty, 11);
    assert_eq!(
        db.fetch_or_404::<Bill>(bill.id).await?.title,
        "My separate change"
    );

    let html = load().await;
    let token = original(&html, "lines[0][_original]");
    let mut pending = form("save", &milk_id).to_vec();
    pending.extend([
        ("revision", "6"),
        ("lines[7][id]", &id),
        ("lines[7][revision]", "5"),
        ("lines[7][_original]", &token),
    ]);
    child
        .update_with(line.id, Changeset::new().put(Line::QTY, 12_i64))
        .await?;
    client
        .post_form(&url, &pending)
        .await
        .assert_status(409)
        .assert_text_contains("Currently saved: 12");
    child.destroy::<Line>(line.id).await?;
    let gone = client.post_form(&url, &pending).await;
    gone.assert_status(409)
        .assert_text_contains("no longer available")
        .assert_text_contains("lines[7][qty]");
    assert!(!gone.text().contains("lines[7][id]"));
    pending.pop();
    client.post_form(&url, &pending).await.assert_status(404);
    assert_eq!(repo.count::<Line>().await?, 0);

    // Both sides of the picker exceed the small-list cap. A search must
    // never retain another supplier's item or another user's product.
    for n in 0..201 {
        db.create_with(Changeset::new().put(Supplier::NAME, format!("A supplier {n:03}")))
            .await?;
        db.create_with(
            Changeset::new()
                .put(Product::NAME, format!("A product {n:03}"))
                .put(Product::SUPPLIER_ID, a.id),
        )
        .await?;
    }
    let mut search = form("", &milk_id).to_vec();
    search.extend([
        ("lines[7][_rush_find_supplier_id]", "supplier 200"),
        ("lines[7][_rush_find_product_id]", "product 200"),
    ]);
    let (found, single) =
        onrush_test::count_queries(client.htmx().post_form("/bills", &search)).await;
    found
        .assert_status(200)
        .assert_text_contains("A supplier 200")
        .assert_text_contains("A product 200")
        .assert_text_contains("North")
        .assert_text_contains("Milk")
        .assert_text_contains("lines[7][_rush_find_product_id]");
    assert!(!found.text().contains("A product 199"));
    assert!(!found.text().contains("Hidden"));
    let mut twice = search.clone();
    twice.extend([
        ("lines[8][supplier_id]", supplier_id.as_str()),
        ("lines[8][_rush_find_supplier_id]", "supplier 200"),
        ("lines[8][_rush_find_product_id]", "product 200"),
    ]);
    // Reuse the search page without leaking the first row's retained selection.
    let both = onrush_test::assert_queries(single, client.htmx().post_form("/bills", &twice)).await;
    both.assert_status(200);
    assert_eq!(both.text().matches(">Milk</option>").count(), 1);
    search[0] = ("_intent", "save");
    for forged in &forged_ids {
        search[3] = ("lines[7][product_id]", forged);
        client.post_form("/bills", &search).await.assert_status(422);
    }
    search[3] = ("lines[7][product_id]", &milk_id);
    client.post_form("/bills", &search).await.assert_status(303);
    let (one, two) = tokio::join!(
        onrush_test::count_queries(db.list::<Bill>()),
        onrush_test::count_queries(async {
            db.list::<Bill>().await?;
            db.list::<Bill>().await
        })
    );
    assert_eq!((one.1, two.1), (1, 2));
    onrush_test::assert_queries(
        2,
        db.order_by_count(Bill::LINES, SortDir::Desc).limit(1).all(),
    )
    .await?;
    client.log_in(2);
    client.post_form(&url, &stale).await.assert_status(404);
    Ok(())
}

#[tokio::test]
#[should_panic(expected = "query budget exceeded: 2 statements, maximum 1")]
async fn query_budget_catches_a_repeated_read() {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    onrush_test::assert_queries(1, async {
        for _ in 0..2 {
            repo.list::<Bill>().await.unwrap();
        }
    })
    .await;
}
