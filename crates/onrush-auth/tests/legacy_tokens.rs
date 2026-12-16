//! U3: `tokens::verify_any_or_legacy::<R>` over a hand-made `onrush_id_map` (the migrator is a
//! separate slice). A link signed with an integer subject before the app moved to uuid ids
//! verifies and resolves to the migrated row's uuid; every other failure stays `None`.
//!
//! Security-sensitive, so the negatives come first: a forged, expired, wrong-purpose or
//! wrong-secret token, an unmapped subject, another table's mapping, and a database with no map.
//!
//! Runs on SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and the crate is built
//! with `--features onrush-orm/postgres` (CI's `postgres` job).

use std::time::Duration;

use onrush_auth::tokens;
use onrush_orm::uuid::Uuid;
use onrush_orm::{Repo, Resource, SqlBackend, toasty};

const SECRET: &str = "legacy-secret-key-base-0123456789abcdef";
const OLD_SECRET: &str = "previous-secret-key-base-0123456789abcd";
const PURPOSE: &str = "email_confirm";
const HOUR: Duration = Duration::from_secs(3600);

const NEW_USER: Uuid = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f60);
const OTHER_TABLE: Uuid = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f61);

#[derive(Clone, toasty::Model, Resource)]
#[table = "lt_users"]
struct LtUser {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    email: String,
}

#[derive(Clone, toasty::Model, Resource)]
#[table = "lt_orders"]
struct LtOrder {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    note: String,
}

/// `None` = skip (PostgreSQL requested but the driver is not built in).
async fn repo() -> Option<Repo> {
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    match Repo::builder()
        .register::<LtUser>()
        .register::<LtOrder>()
        .connect(&url)
        .await
    {
        Ok(repo) => Some(repo),
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            None
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    }
}

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn make_map(repo: &Repo) {
    let postgres = matches!(repo.sql_backend(), Ok(SqlBackend::Postgres));
    run(
        repo,
        if postgres {
            "DROP TABLE IF EXISTS onrush_id_map CASCADE"
        } else {
            "DROP TABLE IF EXISTS onrush_id_map"
        },
    )
    .await;
    let (int, uuid) = if postgres {
        ("BIGINT", "UUID")
    } else {
        ("INTEGER", "BLOB")
    };
    run(
        repo,
        &format!(
            "CREATE TABLE onrush_id_map (table_name TEXT NOT NULL, old_id {int} NOT NULL, \
             new_id {uuid} NOT NULL, PRIMARY KEY (table_name, old_id), UNIQUE (new_id))"
        ),
    )
    .await;
    let (p1, p2, p3) = if postgres {
        ("$1", "$2::bigint", "$3")
    } else {
        ("?1", "?2", "?3")
    };
    for (table, old, new) in [("lt_users", 42, NEW_USER), ("lt_orders", 43, OTHER_TABLE)] {
        let new = if postgres {
            toasty::stmt::Value::Uuid(new)
        } else {
            toasty::stmt::Value::Bytes(new.as_bytes().to_vec())
        };
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(format!(
            "INSERT INTO onrush_id_map (table_name, old_id, new_id) VALUES ({p1}, {p2}, {p3})"
        ))
        .bind(table.to_string())
        .bind(toasty::stmt::Value::I64(old))
        .bind(new)
        .exec(&mut conn)
        .await
        .unwrap();
    }
}

async fn verify(repo: &Repo, secrets: &[&str], purpose: &str, token: &str) -> Option<Uuid> {
    tokens::verify_any_or_legacy::<LtUser>(repo, secrets, purpose, token)
        .await
        .unwrap()
}

/// One test function: the cases share a database (and PostgreSQL's catalog).
#[tokio::test]
async fn legacy_tokens_resolve_through_the_map() {
    let Some(repo) = repo().await else { return };
    let postgres = matches!(repo.sql_backend(), Ok(SqlBackend::Postgres));
    run(
        &repo,
        if postgres {
            "DROP TABLE IF EXISTS onrush_id_map CASCADE"
        } else {
            "DROP TABLE IF EXISTS onrush_id_map"
        },
    )
    .await;

    let legacy = tokens::issue(SECRET, PURPOSE, 42, HOUR);

    // A database that was never migrated has no map: the integer link is simply invalid,
    // while a uuid link needs no map at all.
    assert_eq!(verify(&repo, &[SECRET], PURPOSE, &legacy).await, None);
    let fresh = tokens::issue(SECRET, PURPOSE, NEW_USER, HOUR);
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &fresh).await,
        Some(NEW_USER)
    );

    make_map(&repo).await;

    // Negatives: nothing but the subject is translated.
    let mut forged = legacy.clone();
    forged.push('A');
    assert_eq!(verify(&repo, &[SECRET], PURPOSE, &forged).await, None);
    let (payload, _) = legacy.split_once('.').unwrap();
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &format!("{payload}.AAAA")).await,
        None
    );
    assert_eq!(verify(&repo, &[SECRET], PURPOSE, "not-a-token").await, None);
    assert_eq!(verify(&repo, &[SECRET], PURPOSE, "").await, None);
    assert_eq!(
        verify(&repo, &[SECRET], "password_reset", &legacy).await,
        None,
        "wrong purpose"
    );
    assert_eq!(
        verify(
            &repo,
            &["another-secret-0123456789abcdefghij"],
            PURPOSE,
            &legacy
        )
        .await,
        None,
        "wrong secret"
    );
    let expired = tokens::issue(SECRET, PURPOSE, 42, Duration::from_secs(0));
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &expired).await,
        None,
        "expired"
    );
    let unmapped = tokens::issue(SECRET, PURPOSE, 44, HOUR);
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &unmapped).await,
        None,
        "an integer subject the map does not know"
    );
    let negative = tokens::issue(SECRET, PURPOSE, -42, HOUR);
    assert_eq!(verify(&repo, &[SECRET], PURPOSE, &negative).await, None);
    let other = tokens::issue(SECRET, PURPOSE, 43, HOUR);
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &other).await,
        None,
        "43 is an order's old id, not a user's"
    );
    assert_eq!(
        tokens::verify_any_or_legacy::<LtOrder>(&repo, &[SECRET], PURPOSE, &other)
            .await
            .unwrap(),
        Some(OTHER_TABLE),
        "the same token resolves for the model it belongs to"
    );

    // The positives: the old integer link, the same link under a rotated-out secret, and a
    // uuid link, which goes through unchanged.
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &legacy).await,
        Some(NEW_USER)
    );
    let old_signed = tokens::issue(OLD_SECRET, PURPOSE, 42, HOUR);
    assert_eq!(
        verify(&repo, &[SECRET, OLD_SECRET], PURPOSE, &old_signed).await,
        Some(NEW_USER)
    );
    assert_eq!(verify(&repo, &[SECRET], PURPOSE, &old_signed).await, None);
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &fresh).await,
        Some(NEW_USER)
    );
    // A uuid token the map has never heard of is still a valid uuid token.
    let stranger = Uuid::from_u128(7);
    let token = tokens::issue(SECRET, PURPOSE, stranger, HOUR);
    assert_eq!(
        verify(&repo, &[SECRET], PURPOSE, &token).await,
        Some(stranger)
    );

    run(
        &repo,
        if postgres {
            "DROP TABLE IF EXISTS onrush_id_map CASCADE"
        } else {
            "DROP TABLE IF EXISTS onrush_id_map"
        },
    )
    .await;
}
