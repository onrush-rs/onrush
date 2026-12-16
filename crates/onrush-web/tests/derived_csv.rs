//! ADR 0034: the derived index offers `?format=csv`. It lists the rows that the page lists
//! (through the same read scope), without the page cap, with the same columns as the JSON list
//! (`hide(..)` does not apply: it is presentation), titles in the header, and formulas defused.

use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_parts"]
struct Part {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "SKU")]
    sku: String,
    // Hidden on the index page, still a column of the file.
    #[rush(hide(index))]
    shelf: String,
    #[rush(private)]
    cost: Option<String>,
    #[rush(created_at)]
    created_at: i64,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_notes"]
struct Note {
    #[key]
    #[auto]
    id: Uuid,
    body: String,
    #[rush(actor)]
    author_id: i64,
}

onrush::routes! {
    resources "/parts" => derived Part;
    resources "/notes" => derived Note;
    resources "/clients" => derived Client;
    resources "/vendors" => derived Vendor;
    resources "/orders" => derived Order;
    resources "/vaults" => derived Vault;
    resources "/tickets" => derived Ticket;
}

async fn setup() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Part>()
        .register::<Note>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn part(repo: &Repo, sku: &str, shelf: &str) {
    repo.create_with::<Part>(
        Changeset::new()
            .put(Part::SKU, sku)
            .put(Part::SHELF, shelf)
            .put(Part::COST, Some("12.00".to_string())),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn the_index_links_to_the_csv_and_the_csv_has_the_columns_of_the_record() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    part(&repo, "AB-1", "=SUM(1)").await;
    part(&repo, "AB-2", "B2").await;

    let index = client.get("/parts").await;
    index.assert_ok();
    assert!(
        index
            .text()
            .contains(r#"parts?format=csv" download>Download CSV</a>"#),
        "{}",
        index.text()
    );
    assert!(!index.text().contains(">Shelf<"), "the page hides it");

    let csv = client.get("/parts?format=csv").await;
    csv.assert_ok();
    assert_eq!(csv.header("content-type"), Some("text/csv; charset=utf-8"));
    assert_eq!(
        csv.header("content-disposition"),
        Some("attachment; filename=\"dcsv_parts.csv\"")
    );
    let text = csv.text();
    let rows: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    // `hide(index)` is presentation: the shelf column is in the file. The title is the header.
    assert_eq!(rows[0], "Id,SKU,Shelf,Created at");
    assert_eq!(rows.len(), 3, "{text}");
    assert!(rows.iter().any(|r| r.contains(",AB-2,B2,")), "{text}");
    // A formula is defused; the private column never shows.
    assert!(text.contains("'=SUM(1)"), "{text}");
    assert!(!text.contains("12.00") && !text.contains("cost"), "{text}");

    let names = client.get("/parts?format=csv&headers=names").await;
    assert!(names.text().starts_with("id,sku,shelf,created_at\r\n"));
    // The time of a row is ISO 8601 with an offset, in every header mode.
    assert!(
        rows[1]
            .rsplit(',')
            .next()
            .is_some_and(|t| t.ends_with("+00:00") && t.contains('T')),
        "{text}"
    );
}

#[tokio::test]
async fn the_csv_follows_the_read_scope_and_the_order_of_the_page() {
    let (client, repo) = setup().await;
    for (body, author) in [("mine", 1_i64), ("theirs", 2), ("mine too", 1)] {
        repo.create_with::<Note>(
            Changeset::new()
                .put(Note::BODY, body)
                .put(Note::AUTHOR_ID, author),
        )
        .await
        .unwrap();
    }
    client.log_in(1_i64);
    let csv = client.get("/notes?format=csv").await;
    csv.assert_ok();
    assert!(csv.text().contains("mine"), "{}", csv.text());
    assert!(csv.text().contains("mine too"), "{}", csv.text());
    assert!(!csv.text().contains("theirs"), "{}", csv.text());
    client.log_in(2_i64);
    let other = client.get("/notes?format=csv").await;
    assert!(other.text().contains("theirs"), "{}", other.text());
    assert!(!other.text().contains("mine"), "{}", other.text());
}

#[tokio::test]
async fn the_csv_is_not_paged_and_filters_apply() {
    let (client, repo) = setup().await;
    client.log_in(1_i64);
    // More than one index page (the page size is smaller).
    for i in 0..60 {
        part(
            &repo,
            &format!("P{i:03}"),
            if i % 2 == 0 { "even" } else { "odd" },
        )
        .await;
    }
    let all = client.get("/parts?format=csv").await;
    assert_eq!(
        all.text().split("\r\n").filter(|l| !l.is_empty()).count(),
        61
    );
    let odd = client.get("/parts?format=csv&filter[shelf]=odd").await;
    assert_eq!(
        odd.text().split("\r\n").filter(|l| !l.is_empty()).count(),
        31
    );
    client.get("/parts?format=xml").await.assert_status(400);
}

// --- labels, titles and times (R4-15) -------------------------------------------------------

/// Actor-aware target: each owner reads their own rows.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_clients"]
struct Client {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
    #[rush(actor)]
    owner_id: i64,
}

/// Trusted target with a label.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_vendors"]
struct Vendor {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_orders"]
struct Order {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, title = "No.")]
    number: String,
    #[index]
    client_id: Option<Uuid>,
    #[belongs_to(key = client_id, references = id)]
    client: BelongsTo<Option<Client>>,
    #[index]
    vendor_id: Option<Uuid>,
    #[belongs_to(key = vendor_id, references = id)]
    vendor: BelongsTo<Option<Vendor>>,
    #[rush(datetime)]
    placed_at: i64,
    #[rush(created_at)]
    created_at: i64,
    #[rush(actor)]
    owner_id: i64,
}

async fn setup_labelled() -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Client>()
        .register::<Vendor>()
        .register::<Order>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let config = Config::for_test().with_time_zone("Europe/Warsaw").unwrap();
    let state = AppState::new(&config, repo.clone(), PubSub::new());
    let router = routes().layer(from_fn_with_state(state.clone(), browser_pipeline));
    (TestClient::new(router, state), repo)
}

async fn order(repo: &Repo, number: &str, client: Option<&Client>, vendor: Option<&Vendor>) {
    let mut cs = Changeset::new()
        .put(Order::NUMBER, number)
        // 2026-12-03 14:05:07 UTC: 15:05:07 in Warsaw (winter time).
        .put(Order::PLACED_AT, 1_796_306_707_i64)
        .put(Order::OWNER_ID, 1_i64);
    if let Some(c) = client {
        cs = cs.put(Order::CLIENT_ID, Some(c.id));
    }
    if let Some(v) = vendor {
        cs = cs.put(Order::VENDOR_ID, Some(v.id));
    }
    repo.create_with::<Order>(cs).await.unwrap();
}

#[tokio::test]
async fn the_csv_has_titles_for_every_column_a_label_column_and_times_in_the_zone() {
    let (client, repo) = setup_labelled().await;
    let mine = repo
        .create_with::<Client>(
            Changeset::new()
                .put(Client::NAME, "Acme, Inc.")
                .put(Client::OWNER_ID, 1_i64),
        )
        .await
        .unwrap();
    let theirs = repo
        .create_with::<Client>(
            Changeset::new()
                .put(Client::NAME, "Secret Ltd")
                .put(Client::OWNER_ID, 2_i64),
        )
        .await
        .unwrap();
    let vendor = repo
        .create_with::<Vendor>(Changeset::new().put(Vendor::NAME, "Bolts"))
        .await
        .unwrap();
    order(&repo, "A-1", Some(&mine), Some(&vendor)).await;
    order(&repo, "A-2", Some(&theirs), None).await;
    client.log_in(1_i64);

    let csv = client.get("/orders?format=csv").await;
    csv.assert_ok();
    let text = csv.text();
    let rows: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    // A title, or a humanized name, for every column; the label sits after its key.
    assert_eq!(
        rows[0], "Id,No.,Client id,Client,Vendor id,Vendor,Placed at,Created at,Owner",
        "{text}"
    );
    let a1 = rows.iter().find(|r| r.contains(",A-1,")).expect("A-1");
    // The label of a row that the viewer reads (quoted: it holds a comma), the vendor, and
    // the time in the app zone with its offset.
    assert!(
        a1.contains(&format!(",{},\"Acme, Inc.\",", mine.id)),
        "{a1}"
    );
    assert!(a1.contains(&format!(",{},Bolts,", vendor.id)), "{a1}");
    assert!(a1.contains(",2026-12-03T15:05:07+01:00,"), "{a1}");
    // A client that the viewer cannot read prints `(hidden)`, never its name.
    let a2 = rows.iter().find(|r| r.contains(",A-2,")).expect("A-2");
    assert!(a2.contains(&format!(",{},(hidden),", theirs.id)), "{a2}");
    assert!(!text.contains("Secret Ltd"), "{text}");
    // No vendor: an empty key and an empty label.
    assert!(a2.contains(",,,2026-12"), "{a2}");

    // `headers=names` stays raw: no label column, no titles; the time still has its zone.
    let names = client.get("/orders?format=csv&headers=names").await.text();
    let head = names.split("\r\n").next().unwrap();
    assert_eq!(
        head,
        "id,number,client_id,vendor_id,placed_at,created_at,owner_id"
    );
    assert!(
        !names.contains("Bolts") && !names.contains("Acme"),
        "{names}"
    );
    assert!(names.contains("2026-12-03T15:05:07+01:00"), "{names}");
}

// --- trusted targets: what an anonymous viewer reads (R4-6, R4-15) ---------------------------

/// A trusted target with a label that the app does not mount: an anonymous viewer cannot
/// open its pages, so the file prints `(hidden)` for it.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_bins"]
struct Bin {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

/// A trusted target that the app mounts with no `list` and no `show`: its rows are not open.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_vaults"]
#[rush(operations(create))]
struct Vault {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required, label)]
    name: String,
}

/// A trusted resource that refers to the three trusted targets.
#[derive(Clone, toasty::Model, Resource)]
#[table = "dcsv_tickets"]
struct Ticket {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    code: String,
    #[index]
    vendor_id: Option<Uuid>,
    #[belongs_to(key = vendor_id, references = id)]
    vendor: BelongsTo<Option<Vendor>>,
    #[index]
    bin_id: Option<Uuid>,
    #[belongs_to(key = bin_id, references = id)]
    bin: BelongsTo<Option<Bin>>,
    #[index]
    vault_id: Option<Uuid>,
    #[belongs_to(key = vault_id, references = id)]
    vault: BelongsTo<Option<Vault>>,
}

async fn setup_trusted(
    policy: Option<onrush_web::authz::SharedPolicy>,
) -> (TestClient, Repo, String) {
    let repo = Repo::builder()
        .register::<Vendor>()
        .register::<Bin>()
        .register::<Vault>()
        .register::<Ticket>()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    let vendor = repo
        .create_with::<Vendor>(Changeset::new().put(Vendor::NAME, "=HYPERLINK(\"x\")"))
        .await
        .unwrap();
    let bin = repo
        .create_with::<Bin>(Changeset::new().put(Bin::NAME, "Back room"))
        .await
        .unwrap();
    let vault = repo
        .create_with::<Vault>(Changeset::new().put(Vault::NAME, "Gold"))
        .await
        .unwrap();
    repo.create_with::<Ticket>(
        Changeset::new()
            .put(Ticket::CODE, "T-1")
            .put(Ticket::VENDOR_ID, Some(vendor.id))
            .put(Ticket::BIN_ID, Some(bin.id))
            .put(Ticket::VAULT_ID, Some(vault.id)),
    )
    .await
    .unwrap();
    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let mut router = routes();
    if let Some(policy) = policy {
        router = router.layer(Extension(policy));
    }
    let router = router.layer(from_fn_with_state(state.clone(), browser_pipeline));
    let csv = TestClient::new(router.clone(), state.clone())
        .get("/tickets?format=csv")
        .await;
    csv.assert_ok();
    (TestClient::new(router, state), repo, csv.text())
}

#[tokio::test]
async fn an_anonymous_export_labels_only_the_trusted_targets_whose_pages_are_open() {
    let (_, _, text) = setup_trusted(None).await;
    let rows: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert_eq!(
        rows[0], "Id,Code,Vendor id,Vendor,Bin id,Bin,Vault id,Vault",
        "{text}"
    );
    // The vendor pages are mounted: the label shows, and a formula in it is defused.
    assert!(rows[1].contains(",\"'=HYPERLINK(\"\"x\"\")\","), "{text}");
    // No pages of `Bin`, and `Vault` exposes neither `list` nor `show`: both are hidden.
    assert!(
        !text.contains("Back room") && !text.contains("Gold"),
        "{text}"
    );
    assert!(rows[1].ends_with(",(hidden)"), "{text}");
    assert_eq!(rows[1].matches("(hidden)").count(), 2, "{text}");
}

#[tokio::test]
async fn an_edge_policy_that_refuses_list_hides_the_label_column() {
    use onrush_web::authz::{Action, AuthzContext, Policy};

    struct NoVendorList;
    #[async_trait::async_trait]
    impl Policy for NoVendorList {
        async fn authorize(
            &self,
            _ctx: &AuthzContext<'_>,
            resource: onrush_web::authz::ResourceRef,
            action: Action,
            _id: Option<AnyId>,
        ) -> Result<()> {
            if resource.is::<Vendor>() && action == Action::List {
                Err(Error::forbidden("no"))
            } else {
                Ok(())
            }
        }
    }
    let (_, _, text) = setup_trusted(Some(onrush_web::authz::shared(NoVendorList))).await;
    assert!(!text.contains("HYPERLINK"), "{text}");
    // The policy allows the others, so even the unmounted `Bin` prints its label.
    assert!(
        text.contains("Back room") && text.contains("Gold"),
        "{text}"
    );
}
