use onrush_orm::{Result, diagnose_reads, prelude::*, resource};

#[resource(id=i64)]
#[table = "nested_053_company"]
struct Company {
    #[rush(actor)]
    owner_id: i64,
    name: String,
    #[has_many]
    bills: HasMany<Bill>,
}

#[resource(id=i64)]
#[table = "nested_053_bill"]
struct Bill {
    #[rush(lock_version)]
    revision: i64,
    #[index]
    #[rush(parent)]
    company_id: i64,
    #[belongs_to(key=company_id,references=id)]
    company: BelongsTo<Company>,
    number: i64,
    #[has_many]
    lines: HasMany<Line>,
}

#[resource(id=i64)]
#[table = "nested_053_line"]
struct Line {
    #[rush(lock_version)]
    revision: i64,
    #[index]
    #[rush(parent)]
    bill_id: i64,
    #[belongs_to(key=bill_id,references=id)]
    bill: BelongsTo<Bill>,
    #[rush(min = 1)]
    qty: i64,
    amount: Option<Decimal>,
    #[rush(read_if=staff)]
    cost: Option<i64>,
}

fn staff(actor: &Actor) -> bool {
    actor.has_role("staff")
}

#[tokio::test]
async fn typed_rows_rollback_and_load_through_two_scopes() -> Result<()> {
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let alice = repo.as_actor(Actor::user(1));
    let company = alice
        .create_with::<Company>(Changeset::new().put(Company::NAME, "Co"))
        .await?;
    let db = alice.under::<Company>(company.id).await?;
    let bill = || Changeset::new().put(Bill::NUMBER, 11_i64);
    let line = |qty: i64| Changeset::new().put(Line::QTY, qty);
    let err = db
        .create_nested(bill(), vec![line(4), line(0)])
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 422);
    assert_eq!(repo.count::<Bill>().await?, 0);
    assert_eq!(repo.count::<Line>().await?, 0);
    for _ in 0..4 {
        let (bill, lines) = db.create_nested(bill(), vec![line(4), line(1)]).await?;
        assert_eq!(lines[0].bill_id, bill.id);
    }
    let other = repo.as_actor(Actor::user(2));
    assert!(
        other
            .order_by_count(Company::BILLS, SortDir::Desc)
            .all()
            .await?
            .is_empty()
    );
    let path = Company::BILLS.through(Bill::LINES);
    let companies = std::slice::from_ref(&company);
    let (groups, reads) = diagnose_reads(alice.preload_many(companies, path)).await;
    assert_eq!(groups?[&company.id].len(), 8);
    assert!(reads.is_empty());
    assert_eq!(
        repo.as_actor(Actor::user(2))
            .preload_many(companies, path)
            .await
            .unwrap_err()
            .status_code(),
        404
    );
    let (ok, reads) = diagnose_reads(async {
        for bill in db.list::<Bill>().await? {
            db.fetch::<Bill>(bill.id).await?;
        }
        Ok::<_, onrush_core::Error>(())
    })
    .await;
    ok?;
    assert_eq!(reads[0].count, 4);
    Ok(())
}

#[tokio::test]
async fn nested_edits_and_totals_on_sqlite() -> Result<()> {
    edits("sqlite::memory:").await
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_nested_edits_and_totals() -> Result<()> {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return Ok(());
    };
    assert!(url.starts_with("postgres"));
    edits(&url).await
}

async fn edits(url: &str) -> Result<()> {
    use std::collections::BTreeMap;
    let repo = Repo::builder().register_all().connect(url).await?;
    repo.sync_schema().await?;
    let alice = repo.as_actor(Actor::user(5));
    let company = alice
        .create_with::<Company>(Changeset::new().put(Company::NAME, "A"))
        .await?;
    let db = alice.under::<Company>(company.id).await?;
    let bill = |n: i64| Changeset::new().put(Bill::NUMBER, n);
    let qty = |n: i64| Changeset::new().put(Line::QTY, n);
    let line = |n: i64| qty(n).put(Line::AMOUNT, Decimal::new(n, 2));
    let invalid = db
        .create_nested_rows(bill(1), "lines", BTreeMap::from([(8, line(0))]))
        .await
        .unwrap_err();
    assert!(
        matches!(invalid, onrush_core::Error::Validation(ref v) if v.get("lines[8][qty]").is_some()),
        "{invalid:?}"
    );
    let (a, rows) = db
        .create_nested_rows(
            bill(1),
            "lines",
            BTreeMap::from([(1, line(10)), (7, line(20)), (10, qty(1))]),
        )
        .await?;
    // A report uses the same parent scope and field permissions as the editor.
    let scoped = db.under::<Bill>(a.id).await?;
    let totals = scoped.report(Line::BILL_ID)?.sum(Line::AMOUNT).await?;
    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0].key, a.id);
    assert_eq!(totals[0].count, 3);
    assert_eq!(totals[0].total, Some(Decimal::new(30, 2)));
    let units = scoped
        .report(Line::QTY)?
        .filter(Line::QTY.le(10))?
        .order_by_total(onrush_orm::SortDir::Desc)
        .sum(Line::AMOUNT)
        .await?;
    assert_eq!(units.len(), 2);
    assert_eq!(units[0].key, 10);
    assert_eq!(units[1].total, None);
    assert!(scoped.report(Line::COST).is_err());
    assert!(scoped.report(Line::QTY)?.sum(Line::COST).await.is_err());
    assert!(
        scoped
            .report(Line::QTY)?
            .filter(Line::QTY.eq(1).or(Line::COST.is_null()))
            .is_err()
    );
    let b = db.create_with(bill(2)).await?;
    let c = db.create_with(bill(3)).await?;
    let other = db.under::<Bill>(c.id).await?.create_with(qty(1)).await?;
    let update = |id, v, n| NestedEdit::Update {
        id,
        version: v,
        changes: qty(n),
    };
    let remove = |id, v| NestedEdit::<Line>::Remove { id, version: v };
    let first = rows[&1].id;
    let second = rows[&7].id;
    let page = [a, b, c];
    let a = &page[0];
    let ranked = db
        .order_by_count(Bill::LINES, SortDir::Desc)
        .at_least(1)
        .limit(1)
        .all()
        .await?;
    assert_eq!(ranked[0].id, a.id);
    let empty = db
        .order_by_count(Bill::LINES, SortDir::Asc)
        .at_most(0)
        .all()
        .await?;
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].id, page[1].id);
    let ordered = db
        .order_by_sum(Bill::LINES, Line::AMOUNT, SortDir::Asc)
        .offset(1)
        .all()
        .await?;
    assert_eq!(
        ordered.iter().map(|r| r.id).collect::<Vec<_>>(),
        [page[1].id, page[2].id]
    );
    let above = db
        .order_by_sum(Bill::LINES, Line::AMOUNT, SortDir::Desc)
        .at_least(Decimal::new(30, 2))
        .all()
        .await?;
    assert_eq!(above.len(), 1);
    assert_eq!(above[0].id, a.id);
    assert_eq!(
        db.order_by_sum(Bill::LINES, Line::COST, SortDir::Desc)
            .all()
            .await
            .unwrap_err()
            .status_code(),
        403
    );
    let totals = db.group_related(&page, Bill::LINES)?;
    assert_eq!(totals.count().await?[&page[1].id], 0);
    assert_eq!(
        totals.sum(Line::AMOUNT).await?[&a.id],
        Some(Decimal::new(30, 2))
    );
    assert_eq!(
        totals.avg(Line::AMOUNT).await?[&a.id],
        Some(Decimal::new(15, 2))
    );
    assert_eq!(totals.sum(Line::AMOUNT).await?[&page[2].id], None);
    assert_eq!(totals.avg(Line::QTY).await?[&page[1].id], None);
    assert_eq!(totals.sum(Line::COST).await.unwrap_err().status_code(), 403);
    for (edit, code) in [
        (remove(first, Some(9)), 409),
        (update(first, Some(2), 2), 409),
        (remove(first, None), 422),
        (update(first, None, 2), 422),
        (update(other.id, Some(1), 5), 404),
        (remove(other.id, Some(1)), 404),
        (remove(second, Some(1)), 422),
    ] {
        let err = db
            .update_nested(
                a.id,
                Some(1),
                bill(4),
                "lines",
                BTreeMap::from([(0, remove(second, Some(1))), (3, edit)]),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), code, "{err:?}");
    }
    let invalid = db
        .update_nested(
            a.id,
            Some(1),
            bill(4),
            "lines",
            BTreeMap::from([
                (0, remove(second, Some(1))),
                (2, NestedEdit::Create(line(5))),
                (9, update(first, Some(1), 0)),
            ]),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(invalid, onrush_core::Error::Validation(ref v) if v.get("lines[9][qty]").is_some()),
        "{invalid:?}"
    );
    let saved = db.fetch_or_404::<Bill>(a.id).await?;
    assert_eq!((saved.number, saved.revision), (1, 1));
    assert_eq!(db.under::<Bill>(a.id).await?.count::<Line>().await?, 3);
    let (saved, changes) = db
        .update_nested(
            a.id,
            Some(1),
            bill(4),
            "lines",
            BTreeMap::from([
                (0, remove(second, Some(1))),
                (2, NestedEdit::Create(line(5))),
                (9, update(first, Some(1), 3)),
            ]),
        )
        .await?;
    assert_eq!(saved.revision, 2);
    assert_eq!(changes[&9].qty, 3);
    assert_eq!(changes[&2].bill_id, a.id);
    assert_eq!(db.under::<Bill>(a.id).await?.count::<Line>().await?, 3);
    let stale = db
        .update_nested(
            a.id,
            Some(1),
            bill(4),
            "lines",
            BTreeMap::from([(4, NestedEdit::Create(line(5)))]),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.status_code(), 409);
    // Carries and borrows cross several ten-digit chunks. A float loses the
    // last fractional digit, which decides whether the threshold matches.
    let amount = |value: &str| qty(1).put(Line::AMOUNT, value.parse::<Decimal>().unwrap());
    let (low, _) = db
        .create_nested(
            bill(11),
            vec![
                amount("-0.99999999999999999999"),
                amount("-0.00000000000000000002"),
            ],
        )
        .await?;
    let (high, _) = db
        .create_nested(
            bill(12),
            vec![amount("9999999999.9999999999"), amount("0.0000000001")],
        )
        .await?;
    let negative = db
        .order_by_sum(Bill::LINES, Line::AMOUNT, SortDir::Asc)
        .at_most("-1.00000000000000000001".parse().unwrap())
        .all()
        .await?;
    assert_eq!(negative.len(), 1);
    assert_eq!(negative[0].id, low.id);
    let positive = db
        .order_by_sum(Bill::LINES, Line::AMOUNT, SortDir::Desc)
        .at_least(Decimal::from(10_000_000_000_i64))
        .limit(1)
        .all()
        .await?;
    assert_eq!(positive[0].id, high.id);
    assert!(
        db.order_by_count(Bill::LINES, SortDir::Asc)
            .at_least(u64::MAX)
            .all()
            .await?
            .is_empty()
    );
    // A cached group must not keep granting access to a missing parent.
    db.destroy::<Bill>(page[1].id).await?;
    assert_eq!(totals.count().await.unwrap_err().status_code(), 404);
    Ok(())
}

#[tokio::test]
async fn refuses_partial_reports_without_capping_regular_aggregates() -> Result<()> {
    use onrush_orm::report::MAX_GROUPS;
    let repo = Repo::builder()
        .register_all()
        .connect("sqlite::memory:")
        .await?;
    repo.sync_schema().await?;
    let db = repo.as_actor(Actor::user(5));
    db.transaction(async |tx| {
        for n in 0..=MAX_GROUPS {
            tx.create_with(Changeset::new().put(Company::NAME, n.to_string()))
                .await?;
        }
        Ok(())
    })
    .await?;
    assert_eq!(
        db.query::<Company>()?
            .group_count(Company::NAME)
            .await?
            .len(),
        MAX_GROUPS + 1
    );
    let report = || db.report(Company::NAME);
    let err = report()?.sum(Company::ID).await.unwrap_err();
    assert!(matches!(err, onrush_core::Error::BadRequest(_)), "{err:?}");
    assert_eq!(
        report()?
            .filter(Company::NAME.ne("0"))?
            .sum(Company::ID)
            .await?
            .len(),
        MAX_GROUPS
    );
    Ok(())
}
