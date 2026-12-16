//! Tool fixtures shared by this crate's integration tests.
//!
//! These live here rather than in `onrush-test` because they are made of
//! `onrush-mcp`'s own types (`ToolDef`, `ToolResult`, `McpCtx`) — a harness crate that
//! every web app depends on has no business knowing about MCP.
//!
//! Not every test binary uses every fixture, and each one compiles this module
//! separately, so the unused ones would be dead code in most of them.
#![allow(dead_code)]

use onrush_core::Config;
use onrush_mcp::{ToolDef, ToolResult};
use onrush_orm::{Repo, toasty};
use onrush_pubsub::PubSub;
use onrush_web::AppState;
use serde_json::json;

/// The workhorse tool: takes anything, returns it unchanged.
///
/// Used wherever a test needs *a* tool to dispatch to and the tool itself is not what
/// is under test — transport framing, header assertions, pipeline placement, the
/// legacy/modern handshake.
pub fn echo_tool() -> ToolDef {
    ToolDef::from_handler(
        "echo",
        "Echo the arguments back",
        json!({ "type": "object", "additionalProperties": true }),
        |_ctx, args| async move { Ok(ToolResult::json(args)) },
    )
}

/// Reports the calling actor's user id — the tool the OAuth suites call once they have
/// a token, to prove *whose* identity the transport carried.
pub fn whoami_tool() -> ToolDef {
    ToolDef::from_handler(
        "whoami",
        "Report the caller",
        json!({ "type": "object" }),
        |ctx, _args| async move {
            Ok(ToolResult::json(
                json!({ "user": ctx.actor().user_id_as::<i64>() }),
            ))
        },
    )
    .with_scope(onrush_mcp::ToolScope::Read)
}

// --- the backend harness, for the tests whose subject is an `i64` key --------------------
//
// An `i64`-keyed fixture is the *subject* of a test here (its tool schema is pinned, or the
// result is ordered by the integer key), so it cannot move to `Uuid`. Those tests run on
// whatever `TEST_DATABASE_URL` names (CI's `postgres` job, with `--features
// onrush-orm/postgres`), and on SQLite when it is unset. Toasty 0.12 stores an `#[auto]` i64
// key in 8 bytes on SQLite, so both backends run the body.

/// The database URL for the i64-subject tests: `raw` is the value of `TEST_DATABASE_URL`.
/// Pure, so a test can check it without touching the environment (and none ever sets the
/// variable).
pub fn backend_url(raw: Option<&str>) -> String {
    match raw.map(str::trim) {
        Some(url) if !url.is_empty() => url.to_string(),
        _ => "sqlite::memory:".to_string(),
    }
}

/// Serializes the i64-subject tests of one binary when they share one PostgreSQL database.
pub static BACKEND_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Connects `repo` to the backend `TEST_DATABASE_URL` names, drops `tables` so each test
/// starts empty, creates the registered models' tables, and assembles the state, for an
/// **`i64`-keyed** model set. `None` = skip (PostgreSQL was requested but the driver is not
/// built in). A `Uuid`-keyed set uses [`backend_state_uuid`].
pub async fn backend_state(repo: onrush_orm::RepoBuilder, tables: &[&str]) -> Option<AppState> {
    backend_state_on(repo, tables).await
}

/// [`backend_state`] for a `Uuid`-keyed model set.
#[allow(dead_code)] // not every test target has a uuid-keyed set
pub async fn backend_state_uuid(
    repo: onrush_orm::RepoBuilder,
    tables: &[&str],
) -> Option<AppState> {
    backend_state_on(repo, tables).await
}

async fn backend_state_on(repo: onrush_orm::RepoBuilder, tables: &[&str]) -> Option<AppState> {
    let url = backend_url(std::env::var("TEST_DATABASE_URL").ok().as_deref());
    let repo: Repo = match repo.connect(&url).await {
        Ok(repo) => repo,
        Err(e) if e.to_string().contains("feature not enabled") => {
            eprintln!("skipping: built without `--features onrush-orm/postgres` ({e})");
            return None;
        }
        Err(e) => panic!("could not connect to {url}: {e}"),
    };
    for table in tables {
        let mut conn = repo.db().connection().await.unwrap();
        toasty::sql::statement(format!("DROP TABLE IF EXISTS {table}"))
            .exec(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("DROP TABLE {table}: {e}"));
    }
    repo.sync_schema().await.unwrap();
    Some(AppState::new(&Config::for_test(), repo, PubSub::new()))
}
