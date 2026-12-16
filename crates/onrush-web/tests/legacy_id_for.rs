//! U3: `conn.legacy_id_for::<R>()` answers an old integer URL from a hand-made `onrush_id_map`.
//! The negatives come first: a garbage or uuid segment, an id nobody mapped, another table's
//! id, and a database that was never migrated all give `None`, never a wrong record.
//!
//! Runs on in-memory SQLite, and against PostgreSQL when `TEST_DATABASE_URL` is set and the
//! crate is built with `--features onrush-orm/postgres` (CI's `postgres` job).

use axum::http::{StatusCode, header};
use onrush::prelude::*;
use onrush_orm::uuid::Uuid;
use onrush_test::TestClient;

const POST: Uuid = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f60);
const NOTE: Uuid = Uuid::from_u128(0x0190_f3b0_7c41_7a52_8f4e_3b1c_2d4e_5f61);

#[derive(Clone, toasty::Model, Resource)]
#[table = "u3_web_posts"]
struct LPost {
    #[key]
    #[auto]
    id: Uuid,
    #[rush(required)]
    title: String,
}

/// The guide's `show` recipe: the new key type first, then a `301` for the old integer.
async fn show(conn: Conn) -> Result<Response> {
    let id = match conn.id_for::<LPost>() {
        Ok(id) => id,
        Err(_) => {
            return match conn.legacy_id_for::<LPost>().await? {
                Some(new) => Ok((
                    StatusCode::MOVED_PERMANENTLY,
                    [(header::LOCATION, format!("/posts/{new}"))],
                )
                    .into_response()),
                None => Err(Error::not_found("no such post")),
            };
        }
    };
    Ok(Html(format!("new {id}")).into_response())
}

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn run(repo: &Repo, sql: &str) {
    let mut conn = repo.db().connection().await.unwrap();
    toasty::sql::statement(sql.to_string())
        .exec(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[tokio::test]
async fn legacy_id_for_redirects_old_urls() {
    let _guard = LOCK.lock().await;
    let url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".into());
    let repo = match Repo::builder().register::<LPost>().connect(&url).await {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    let postgres = matches!(repo.sql_backend(), Ok(onrush_orm::SqlBackend::Postgres));
    let drop_map = if postgres {
        "DROP TABLE IF EXISTS onrush_id_map CASCADE"
    } else {
        "DROP TABLE IF EXISTS onrush_id_map"
    };
    run(&repo, drop_map).await;

    let state = AppState::new(&Config::for_test(), repo.clone(), PubSub::new());
    let router = Router::new()
        .route("/posts/{id}", get(show))
        .layer(from_fn_with_state(state.clone(), browser_pipeline));
    let client = TestClient::new(router, state);

    // A database that was never migrated: every integer is a plain 404.
    client.get("/posts/7").await.assert_status(404);

    let (int, uuid, p1, p2, p3) = if postgres {
        ("BIGINT", "UUID", "$1", "$2::bigint", "$3")
    } else {
        ("INTEGER", "BLOB", "?1", "?2", "?3")
    };
    run(
        &repo,
        &format!(
            "CREATE TABLE onrush_id_map (table_name TEXT NOT NULL, old_id {int} NOT NULL, \
             new_id {uuid} NOT NULL, PRIMARY KEY (table_name, old_id), UNIQUE (new_id))"
        ),
    )
    .await;
    for (table, old, new) in [("u3_web_posts", 7, POST), ("u3_web_notes", 8, NOTE)] {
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

    // Negatives: not an integer, not mapped, another table's id, out of range.
    // `+7` and `007` would parse as 7; only the canonical form redirects.
    for bad in [
        "banana",
        "9",
        "8",
        "0",
        "-7",
        "+7",
        "007",
        "99999999999999999999",
    ] {
        client
            .get(&format!("/posts/{bad}"))
            .await
            .assert_status(404);
    }
    // A uuid segment takes the new path and never touches the map.
    let r = client.get(&format!("/posts/{NOTE}")).await;
    r.assert_ok();
    assert_eq!(r.text(), format!("new {NOTE}"));
    // The mapped old id answers with the new uuid.
    let r = client.get("/posts/7").await;
    r.assert_status(301);
    r.assert_redirect(&format!("/posts/{POST}"));

    run(&repo, drop_map).await;
    client.get("/posts/7").await.assert_status(404);
}
