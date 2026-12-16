//! ADR 0069: with the `i18n-icu` feature, a derived page prints its `Decimal`, `decimal` and
//! `datetime` columns in the locale that the app's resolver picks, in the app zone. Without the
//! feature, and with no resolver, the page prints what onrush has always printed.
//!
//! Run it twice: `--features i18n-error-pages` and `--features i18n-icu,i18n-error-pages`.
#![cfg(feature = "i18n-error-pages")]

use onrush::prelude::*;
use onrush_core::Environment;
use onrush_i18n::{I18n, error_pages_locale, langid};
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

/// An invoice.
#[derive(Clone, toasty::Model, Resource)]
#[table = "icu_invoices"]
#[rush(audited)]
struct Invoice {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    number: String,
    #[rush(scale = 2)]
    price: Decimal,
    #[rush(decimal)]
    fee: i64,
    #[rush(datetime)]
    paid_at: i64,
}

#[onrush::resource]
struct Cost {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(actor)]
    owner_id: i64,
    day: i64,
    #[rush(scale = 2)]
    amount: Decimal,
}

#[onrush::actions]
impl Invoice {
    #[action(args(Invoice::PRICE, Invoice::FEE))]
    fn reprice(&self) -> Result<Changeset<Self>> {
        Ok(Changeset::new())
    }

    #[action(args(Invoice::NUMBER, Invoice::PRICE, Invoice::FEE))]
    fn draft() -> Result<Changeset<Self>> {
        Ok(Changeset::new().put(Invoice::PAID_AT, PAID))
    }
}

onrush::routes! {
    resources "/invoices" => derived Invoice { actions reprice, collection draft; };
    post "/costs" => save_costs;
}

// 2026-12-03 14:05:07 UTC: 15:05 in Warsaw.
const PAID: i64 = 1_796_306_707;

async fn client(resolver: bool) -> TestClient {
    boot(resolver, false).await.0
}

async fn boot(resolver: bool, admin: bool) -> (TestClient, Repo) {
    let repo = Repo::builder()
        .register::<Invoice>()
        .register::<Cost>()
        .audit_trail()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    repo.sync_schema().await.unwrap();
    repo.create_with::<Invoice>(
        Changeset::new()
            .put(Invoice::NUMBER, "F-1")
            .put(Invoice::PRICE, "12345.5".parse::<Decimal>().unwrap())
            .put(Invoice::FEE, 12_345_678)
            .put(Invoice::PAID_AT, PAID),
    )
    .await
    .unwrap();
    let mut config = Config::for_test().with_time_zone("Europe/Warsaw").unwrap();
    config.environment = Environment::Development;
    let mut app = Onrush::new(config, repo.clone());
    if resolver {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/icu_locales");
        let catalogue = I18n::builder(dir, langid!("en-US"))
            .build()
            .unwrap()
            .shared();
        app = app.error_pages(
            onrush::web::error_pages::from_fn(|_, _| None).locale(error_pages_locale(catalogue)),
        );
    }
    let app = app.startup().await.unwrap();
    let state = app.state().clone();
    #[allow(unused_mut)]
    let mut raw = routes();
    #[cfg(feature = "admin")]
    if admin {
        use onrush::admin::AdminResources;
        raw = raw.merge(Router::new().admin_resource::<Invoice>("/admin/invoices"));
    }
    #[cfg(not(feature = "admin"))]
    let _ = admin;
    let router = app
        .final_router(PolicyRouter::browser(raw, state.clone()))
        .await
        .unwrap();
    (TestClient::from_final(router, state), repo)
}

async fn get_in(client: &TestClient, path: &str, language: &str) -> onrush_test::TestResponse {
    let headers: Vec<(&str, &str)> = if language.is_empty() {
        vec![]
    } else {
        vec![("accept-language", language)]
    };
    client.request("GET", path, &headers, "").await
}

/// The HTML of the page. A no-break space stays one: the tests spell it `\u{a0}`.
fn visible(page: &onrush_test::TestResponse) -> String {
    page.text()
}

#[tokio::test]
async fn the_index_prints_numbers_and_dates_in_the_locale_of_the_request() {
    let client = client(true).await;
    let pl = get_in(&client, "/invoices", "pl-PL,pl;q=0.9").await;
    pl.assert_ok();
    let text = visible(&pl);
    if cfg!(feature = "i18n-icu") {
        assert!(text.contains("12\u{a0}345,50"), "{text}");
        assert!(text.contains("123\u{a0}456,78"), "{text}");
        assert!(text.contains("3 gru 2026, 15:05 CET"), "{text}");
    } else {
        assert!(text.contains("12345.50"), "{text}");
        assert!(text.contains("123456.78"), "{text}");
        assert!(text.contains("2026-12-03 15:05 CET"), "{text}");
    }
}

#[tokio::test]
async fn the_show_page_prints_the_same_way_and_the_machine_value_stays_iso() {
    let (client, repo) = boot(true, false).await;
    let id = repo.list::<Invoice>().await.unwrap()[0].id;
    let show = get_in(&client, &format!("/invoices/{id}"), "pl").await;
    show.assert_ok();
    let text = visible(&show);
    if cfg!(feature = "i18n-icu") {
        assert!(text.contains("12\u{a0}345,50"), "{text}");
        assert!(text.contains("3 gru 2026, 15:05 CET"), "{text}");
    } else {
        assert!(text.contains("12345.50"), "{text}");
    }
    // The `datetime` attribute is for programs: always ISO 8601 UTC.
    show.assert_text_contains(r#"datetime="2026-12-03T14:05:07Z""#);
}

#[tokio::test]
async fn english_and_no_resolver_keep_the_english_output() {
    let with = client(true).await;
    // `en` is a resolved locale: with the feature it prints ICU English.
    let en = visible(&get_in(&with, "/invoices", "en").await);
    if cfg!(feature = "i18n-icu") {
        assert!(en.contains("12,345.50"), "{en}");
        assert!(en.contains("Dec 3, 2026"), "{en}");
    } else {
        assert!(en.contains("12345.50"), "{en}");
    }
    // No resolver: no locale, so today's output, even with the feature and a Polish header.
    let without = client(false).await;
    let page = visible(&get_in(&without, "/invoices", "pl").await);
    assert!(page.contains("12345.50"), "{page}");
    assert!(page.contains("2026-12-03 15:05 CET"), "{page}");
    // A language that the catalogue lacks negotiates to its default, `en-US`: a resolved
    // locale, so with the feature it prints ICU English, as `en` does.
    let xx = visible(&get_in(&with, "/invoices", "xx").await);
    if cfg!(feature = "i18n-icu") {
        assert!(xx.contains("Dec 3, 2026"), "{xx}");
    } else {
        assert!(xx.contains("2026-12-03 15:05 CET"), "{xx}");
    }
}

/// The admin uses the same display code as the derived pages: it prints in the locale too.
#[cfg(feature = "admin")]
#[tokio::test]
async fn the_admin_prints_numbers_and_dates_in_the_locale_of_the_request() {
    let (client, _) = boot(true, true).await;
    let pl = get_in(&client, "/admin/invoices", "pl").await;
    pl.assert_ok();
    let text = visible(&pl);
    if cfg!(feature = "i18n-icu") {
        assert!(text.contains("12\u{a0}345,50"), "{text}");
        assert!(text.contains("123\u{a0}456,78"), "{text}");
        assert!(text.contains("3 gru 2026, 15:05 CET"), "{text}");
    } else {
        assert!(text.contains("12345.50"), "{text}");
        assert!(text.contains("2026-12-03 15:05 CET"), "{text}");
    }
    // No resolver: the admin keeps the English output.
    let (plain, _) = boot(false, true).await;
    let text = visible(&get_in(&plain, "/admin/invoices", "pl").await);
    assert!(text.contains("12345.50"), "{text}");
    assert!(text.contains("2026-12-03 15:05 CET"), "{text}");
}

/// The "When" column of the History prints like the other date-time columns: in the locale of
/// the request with the feature, ISO without it, and always ISO with no resolver.
#[tokio::test]
async fn the_history_prints_its_dates_like_the_other_columns() {
    let (client, repo) = boot(true, true).await;
    let entry = repo.audit_entries().all().await.unwrap().remove(0);
    let zone = onrush::core::time::TimeZone::parse("Europe/Warsaw").unwrap();
    let id = entry.row_id.clone();
    let mut paths = vec![format!("/invoices/{id}")];
    if cfg!(feature = "admin") {
        paths.push(format!("/admin/invoices/{id}"));
    }
    for path in paths {
        let page = get_in(&client, &path, "pl").await;
        page.assert_ok();
        let expected = onrush::view::localize::date_time(
            &zone,
            entry.at,
            cfg!(feature = "i18n-icu").then_some("pl"),
        );
        assert!(
            page.text().contains(&format!("<td>{expected}</td>")),
            "{path}: {expected}"
        );
        if cfg!(feature = "i18n-icu") {
            assert!(
                !page
                    .text()
                    .contains(&format!("<td>{}</td>", zone.format(entry.at)))
            );
        }
    }
    let (plain, repo) = boot(false, false).await;
    let entry = repo.audit_entries().all().await.unwrap().remove(0);
    let page = get_in(&plain, &format!("/invoices/{}", entry.row_id), "pl").await;
    assert!(
        page.text()
            .contains(&format!("<td>{}</td>", zone.format(entry.at)))
    );
}

#[tokio::test]
async fn local_amounts_round_trip_as_exact_digits() {
    let (client, repo) = boot(true, false).await;
    let id = repo.list::<Invoice>().await.unwrap()[0].id;
    let path = format!("/invoices/{id}");
    let form = get_in(&client, &format!("{path}/edit"), "pl").await;
    form.assert_ok();
    let localized = cfg!(feature = "i18n-icu");
    let stored = if localized { "12345,50" } else { "12345.50" };
    form.assert_text_contains(&format!(r#"name="price" value="{stored}""#));
    let submit = |price: &str| {
        let token = client.csrf_token().unwrap();
        client.request(
            "POST",
            &path,
            &[
                ("accept-language", "pl"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            format!("_csrf_token={token}&_method=PATCH&price={price}&fee=2%2C30"),
        )
    };
    let invalid = submit("12%2C3.45").await;
    assert_eq!(invalid.status(), 422, "{}", invalid.text());
    invalid.assert_text_contains(r#"name="price" value="12,3.45""#);
    let scale = submit("1%2C234").await;
    assert_eq!(scale.status(), 422, "{}", scale.text());
    let saved = submit("12%C2%A0345%2C67").await;
    let invoice = repo.fetch_or_404::<Invoice>(id).await.unwrap();
    if localized {
        assert_eq!(saved.status(), 303, "{}", saved.text());
        assert_eq!(invoice.price.to_string(), "12345.67");
        assert_eq!(invoice.fee, 230);
    } else {
        assert_eq!(saved.status(), 422);
        assert_eq!(invoice.price.to_string(), "12345.50");
    }
}

#[cfg(feature = "i18n-icu")]
#[tokio::test]
async fn action_forms_accept_decimal_commas_and_refill_the_original_text() {
    let (client, repo) = boot(true, false).await;
    let id = repo.list::<Invoice>().await.unwrap()[0].id;
    let path = format!("/invoices/{id}");
    let show = get_in(&client, &path, "pl").await;
    show.assert_text_contains(r#"name="price" value="12345,50""#);
    let submit = async |path: &str, price: &str| {
        let token = client.csrf_token().unwrap();
        client
            .request(
                "POST",
                path,
                &[
                    ("accept-language", "pl"),
                    ("content-type", "application/x-www-form-urlencoded"),
                ],
                format!("_csrf_token={token}&number=F-2&price={price}&fee=1%2C75"),
            )
            .await
    };
    let reprice = format!("{path}/reprice");
    for action in [reprice.as_str(), "/invoices/draft"] {
        let invalid = submit(action, "2%2C123").await;
        invalid.assert_status(422);
        invalid.assert_text_contains(r#"name="price" value="2,123""#);
        submit(action, "2%2C12").await.assert_status(303);
    }
    let invoices = repo.list::<Invoice>().await.unwrap();
    assert_eq!(invoices.len(), 2);
    assert!(
        invoices
            .iter()
            .all(|i| i.price.to_string() == "2.12" && i.fee == 175)
    );
}

#[cfg(feature = "i18n-icu")]
#[test]
fn row_decimal_parsing_never_guesses_or_rounds() {
    let read = |s: &str, tag: &str| {
        Params([("price".into(), s.into())].into()).local_decimal("price", tag)
    };
    assert_eq!(read("", "pl").unwrap(), None);
    for text in ["12 345,67", "12\u{202f}345,67", "12345.67", "12345,67"] {
        assert_eq!(
            read(text, "pl-PL").unwrap().unwrap().to_string(),
            "12345.67"
        );
    }
    for text in [
        "1 23,50",
        "1.234,56",
        "1,23,4",
        "1e9",
        "2,3 45",
        "1,12345678901234567890123456789",
    ] {
        let Error::Validation(errors) = read(text, "pl").unwrap_err() else {
            panic!("expected a field error")
        };
        assert!(errors.get("price").is_some());
    }
    assert!(read("12,34", "en").is_err());
    assert_eq!(
        read("-0,0000000000000000000000000001", "pl")
            .unwrap()
            .unwrap()
            .scale(),
        28
    );
}

// Run through the request parser, session, locale resolver and scoped transaction together.
async fn save_costs(conn: Conn) -> Result<Response> {
    let rows = conn.input().rows("costs")?;
    let tag = conn.locale().tag();
    let day: BusinessDate = conn.input().get("day").unwrap_or_default().parse()?;
    let result = conn
        .as_actor()
        .await
        .transaction(async |tx| {
            for (&index, row) in &rows {
                let in_row = |error: Error| error.in_row("costs", index);
                let amount = row
                    .local_decimal("amount", tag)
                    .and_then(|v| v.ok_or_else(|| Error::invalid("Enter an amount.")))
                    .map_err(in_row)?;
                tx.create_with(
                    Changeset::new()
                        .put(Cost::DAY, day.key())
                        .put(Cost::AMOUNT, amount),
                )
                .await
                .map_err(in_row)?;
            }
            Ok(())
        })
        .await;
    match result {
        Err(Error::Validation(errors)) => {
            let mut form = conn.form("/costs");
            for &index in rows.keys() {
                let mut field = Field::exact_decimal("amount").in_row("costs", index);
                if onrush::view::localize::uses_decimal_comma(tag) {
                    field = field.decimal_comma();
                }
                form = form.field(field.value_from(conn.input()));
            }
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                form.errors(&errors).render().to_string(),
            )
                .into_response())
        }
        other => other.map(|()| conn.redirect("/invoices")),
    }
}

#[tokio::test]
async fn one_invalid_row_rolls_back_earlier_writes_and_refills_the_correct_field() {
    let (client, repo) = boot(true, false).await;
    client.log_in(17_i64);
    get_in(&client, "/invoices/new", "pl").await.assert_ok();
    let first = if cfg!(feature = "i18n-icu") {
        "1+234%2C50"
    } else {
        "1234.50"
    };
    let submit = |last: &str| {
        let token = client.csrf_token().unwrap();
        client.request(
            "POST",
            "/costs",
            &[
                ("accept-language", "pl"),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            format!("_csrf_token={token}&day=2024-02-29&costs[2][amount]={first}&costs[9][amount]={last}&costs[9][owner_id]=42"),
        )
    };
    for bad in ["12.345", "1%2C2.3"] {
        let invalid = submit(bad).await;
        assert_eq!(invalid.status(), 422, "{}", invalid.text());
        let html = invalid.text();
        let second = html.find(r#"name="costs[9][amount]""#).unwrap();
        assert!(html.find(r#"name="costs[2][amount]""#).unwrap() < second);
        assert!(html.find("field-errors").unwrap() > second);
        assert!(repo.list::<Cost>().await.unwrap().is_empty());
    }
    let saved = submit("0.01").await;
    assert_eq!(saved.status(), 303, "{}", saved.text());
    let costs = repo
        .query::<Cost>()
        .order_by(Cost::AMOUNT, SortDir::Asc)
        .all()
        .await
        .unwrap();
    assert_eq!(costs.len(), 2);
    assert!(costs.iter().all(|c| c.owner_id == 17 && c.day == 20240229));
    assert_eq!(costs[0].amount.to_string(), "0.01");
    assert_eq!(costs[1].amount.to_string(), "1234.50");
}
