//! `Idempotency-Key` for write requests (ADR 0032).
//!
//! A client that retries a write over a bad network must not write twice. With this module
//! the client sends one `Idempotency-Key` header for each logical write. The server runs the
//! write once and stores its response. A retry with the same key gets the stored response
//! and the header `Idempotent-Replayed: true`.
//!
//! The rules follow the IETF draft `draft-ietf-httpapi-idempotency-key-header` and the
//! practice of Stripe:
//!
//! - The store key is the caller (the actor), the key, the method and the path.
//! - The first request claims the key and runs. A retry with the same request fingerprint
//!   (a hash of the query and the body) replays the stored response.
//! - The same key with another fingerprint is `422`. A retry while the first request still
//!   runs is `409`.
//! - A final answer is stored: `2xx`, `3xx` and `4xx`, except `408`, `425` and `429`. A
//!   response that is too large to keep, or that is not text, is stored as a marker with no
//!   body (the header `Idempotent-Response-Omitted`).
//! - A refusal that says "try again" (`425`, `429` and `503`) releases the claim, so a retry
//!   runs again. onrush answers `503` when the database was busy or ended the transaction.
//! - Any other server error (`500`, `408`, a panic) may come after the write committed. The
//!   claim is kept with the outcome "unknown": a retry gets `409` and does not run again.
//! - A key expires after [`IdempotencyConfig::ttl`] (24 hours by default).
//! - An anonymous caller has no identity to scope a key to. The header is ignored for it.
//!
//! The claim is committed **before** the write runs. The response is stored **after** the
//! write commits. A crash between the two leaves a claim with no response. A retry gets `409`
//! (`idempotency_key_in_flight`) and, after [`IdempotencyConfig::in_flight_timeout`],
//! `409` (`idempotency_key_outcome_unknown`). It never runs the write again before the key
//! expires. ADR 0032 states the guarantee and its limits.
//!
//! The table `onrush_idempotency_keys` belongs to this module. Create it once at boot with
//! [`sync_schema`], like the jobs table. An app with migrations gets the table from them: `rush db
//! baseline` and `rush db diff` write it into a migration file.
//!
//! The JSON API mounts the layer with `JsonApi::idempotency`. The MCP server reads the key
//! from `_meta` and calls [`claim`], [`complete`] and [`release`] itself.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use onrush_core::{Actor, Context, Error, Result};
use onrush_orm::Repo;
use onrush_orm::toasty;
use sha2::{Digest, Sha256};
use toasty::stmt::{Type, Value};

use crate::authz::actor_from_request;
use crate::{AppState, Session};

/// The request header that carries the key.
pub const HEADER: &str = "idempotency-key";
/// The response header on a replayed response.
pub const REPLAYED_HEADER: &str = "idempotent-replayed";
/// The table this module owns.
pub const TABLE: &str = "onrush_idempotency_keys";

/// The response header on a replay of a response that was not kept. The value says why:
/// `too-large`, `not-text` or `unreadable`. The replay has the stored status and no body.
pub const OMITTED_HEADER: &str = "idempotent-response-omitted";

/// The longest key that onrush accepts, in bytes.
pub const MAX_KEY_LEN: usize = 255;

/// How a mount handles `Idempotency-Key`.
#[derive(Debug, Clone)]
pub struct IdempotencyConfig {
    ttl: Duration,
    in_flight_timeout: Duration,
    required: bool,
    max_request_bytes: usize,
    max_response_bytes: usize,
}

impl Default for IdempotencyConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(24 * 60 * 60),
            in_flight_timeout: Duration::from_secs(5 * 60),
            required: false,
            max_request_bytes: 2 * 1024 * 1024,
            max_response_bytes: 1024 * 1024,
        }
    }
}

impl IdempotencyConfig {
    /// How long a finished key stays valid. The default is 24 hours.
    ///
    /// A key that is still in flight stays valid for at least
    /// [`in_flight_timeout`](Self::in_flight_timeout), also with a shorter `ttl`. So a short
    /// `ttl` cannot let a retry run the write while the first request still runs.
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// How long a claim with no stored response counts as "still running". The default is
    /// 5 minutes.
    ///
    /// Before this time, a retry gets `409` with the code `idempotency_key_in_flight` and
    /// `Retry-After: 1`. After it, the first request crashed or was cut off, and nobody knows
    /// whether its write committed. A retry then gets `409` with the code
    /// `idempotency_key_outcome_unknown` and no `Retry-After`. The write does not run again
    /// until the key expires. The client must read the state of the resource, and then send
    /// a new key if the write did not happen.
    pub fn in_flight_timeout(mut self, timeout: Duration) -> Self {
        self.in_flight_timeout = timeout;
        self
    }

    /// Answer `400` to a write that has no `Idempotency-Key`. The default is `false`: a
    /// write without a key runs as before.
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// The largest request body that the layer buffers to fingerprint it. A larger body
    /// gets `413`. The default is 2 MiB.
    pub fn max_request_bytes(mut self, bytes: usize) -> Self {
        self.max_request_bytes = bytes;
        self
    }

    /// The largest response body that the layer stores. A larger response is returned in
    /// full, but the store keeps only its status and the header
    /// `Idempotent-Response-Omitted: too-large`. A retry gets that marker and does not run
    /// the write again. The default is 1 MiB.
    pub fn max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    /// The configured time to live.
    pub fn ttl_value(&self) -> Duration {
        self.ttl
    }

    /// The configured in-flight timeout.
    pub fn in_flight_timeout_value(&self) -> Duration {
        self.in_flight_timeout
    }

    /// The largest response that is stored.
    pub fn max_response_bytes_value(&self) -> usize {
        self.max_response_bytes
    }

    /// Whether a write must carry a key.
    pub fn is_required(&self) -> bool {
        self.required
    }
}

/// A response that the store keeps, to replay it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResponse {
    /// The HTTP status.
    pub status: u16,
    /// `content-type` and `location`, when the response had them.
    pub headers: Vec<(String, String)>,
    /// The body (UTF-8 text).
    pub body: String,
}

/// The result of [`claim`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Claim {
    /// This request owns the key. Run the write, then [`complete`] or [`release`].
    Claimed,
    /// An earlier request with the same fingerprint finished. Replay its response.
    Replay(StoredResponse),
    /// The key was used with another request body.
    Mismatch,
    /// The first request with this key still runs.
    InFlight,
    /// The first request with this key did not finish (a crash, a panic, a server error or a
    /// timeout), or it runs for longer than [`IdempotencyConfig::in_flight_timeout`]. Its
    /// write may have committed. Do not run the write again.
    Unknown,
}

/// What to do with a claim after the handler answered with a status. See [`outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// A final answer: store it, and replay it to a retry.
    Store,
    /// A refusal that says "try again": the write did not happen. Free the key.
    Release,
    /// The write may or may not have committed. Keep the claim as "unknown".
    Unknown,
}

/// The identity of one stored entry: a hash of the actor, the key, the method and the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope(String);

impl Scope {
    /// The scope of `key` for `actor` on `method` and `path`. An anonymous or system caller
    /// has no identity to scope a key to: the result is `None`.
    pub fn new(actor: &Actor, key: &str, method: &str, path: &str) -> Option<Scope> {
        let Actor::User { id, .. } = actor else {
            return None;
        };
        Some(Scope(digest(&[
            b"user",
            id.to_string().as_bytes(),
            key.as_bytes(),
            method.as_bytes(),
            path.as_bytes(),
        ])))
    }
}

/// A hash that is safe against joins: each part carries its length.
pub fn digest(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `key` is a valid key: 1 to 255 visible ASCII characters.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_LEN && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Dialect {
    Sqlite,
    Postgres,
}

fn dialect(repo: &Repo) -> Result<Dialect> {
    let url = repo.db().driver().url().to_string();
    match url
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "sqlite" => Ok(Dialect::Sqlite),
        "postgres" | "postgresql" => Ok(Dialect::Postgres),
        other => Err(Error::internal(format!(
            "Idempotency-Key does not support the `{other}` backend (supported: sqlite, postgres)"
        ))),
    }
}

fn ph(dialect: Dialect, n: usize) -> String {
    match dialect {
        Dialect::Sqlite => format!("?{n}"),
        Dialect::Postgres => format!("${n}"),
    }
}

#[derive(Clone)]
enum Bind {
    Text(String),
    I64(i64),
}

async fn execute(repo: &Repo, sql: String, binds: Vec<Bind>) -> Result<u64> {
    retry_busy(|| async {
        // A write: on SQLite it queues on the write gate of the repo, so the driver never
        // blocks a runtime thread in its busy handler (`Repo::write_permit`).
        let permit = repo.write_permit().await?;
        let conn = repo
            .db()
            .connection()
            .await
            .context("could not acquire a database connection")?;
        let sql = sql.clone();
        let binds = binds.clone();
        // The spawn shields the caller from a driver panic.
        let task = tokio::spawn(async move {
            let mut conn = conn;
            let mut stmt = toasty::sql::statement(sql);
            for bind in binds {
                stmt = match bind {
                    Bind::Text(s) => stmt.bind(s),
                    Bind::I64(n) => stmt.bind(n),
                };
            }
            stmt.exec(&mut conn).await
        });
        let done = task.await;
        drop(permit);
        unshield(done)
    })
    .await
}

async fn query(repo: &Repo, sql: String, binds: Vec<Bind>, types: Vec<Type>) -> Result<Vec<Value>> {
    retry_busy(|| async {
        let conn = repo
            .db()
            .connection()
            .await
            .context("could not acquire a database connection")?;
        let sql = sql.clone();
        let binds = binds.clone();
        let types = types.clone();
        let task = tokio::spawn(async move {
            let mut conn = conn;
            let mut q = toasty::sql::query(sql).column_types(types);
            for bind in binds {
                q = match bind {
                    Bind::Text(s) => q.bind(s),
                    Bind::I64(n) => q.bind(n),
                };
            }
            q.exec(&mut conn).await
        });
        unshield(task.await)
    })
    .await
}

fn unshield<T>(
    joined: std::result::Result<toasty::Result<T>, tokio::task::JoinError>,
) -> Result<T> {
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(map_db_error(&e.to_string())),
        Err(join) => Err(Error::internal(format!(
            "the database connection failed while running idempotency SQL; the \
             `{TABLE}` table may be missing: call `onrush::json::idempotency_sync_schema(&repo)` \
             once at boot (detail: {join})"
        ))),
    }
}

fn map_db_error(text: &str) -> Error {
    let lower = text.to_ascii_lowercase();
    if lower.contains("no such table")
        || (lower.contains("relation") && lower.contains("does not exist"))
    {
        Error::internal(format!(
            "the `{TABLE}` table is missing; call `onrush::json::idempotency_sync_schema(&repo)` \
             once at boot, after connecting (detail: {text})"
        ))
    } else {
        Error::internal(format!("idempotency database error: {text}"))
    }
}

async fn retry_busy<T, F, Fut>(attempt: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut tries = 0;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(e) if tries < 25 && is_busy(&e) => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(5 + (tries % 5) * 5)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

fn is_busy(e: &Error) -> bool {
    // The wait on the write gate timed out: the caller waited long enough already.
    if matches!(e, Error::ServiceUnavailable(_)) {
        return false;
    }
    let text = e.to_string().to_ascii_lowercase();
    text.contains("database is locked")
        || text.contains("database table is locked")
        || text.contains("database is busy")
}

/// The statements that create the idempotency table and its index. The same on both backends.
fn schema_statements() -> Vec<String> {
    vec![
        format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (\
             scope TEXT PRIMARY KEY, \
             fingerprint TEXT NOT NULL, \
             state TEXT NOT NULL, \
             status BIGINT, \
             headers TEXT, \
             body TEXT, \
             created_at BIGINT NOT NULL, \
             ttl_ms BIGINT NOT NULL, \
             expires_at BIGINT NOT NULL)"
        ),
        format!("CREATE INDEX IF NOT EXISTS {TABLE}_expires_idx ON {TABLE} (expires_at)"),
    ]
}

// The table is in the migrations of an app that adopts them (`rush db baseline` and `rush db diff`
// read this entry), and `Repo::sync_schema` creates it. Every app links this crate, so every app
// has the table, also one that never turns idempotent writes on (one empty table).
onrush_orm::inventory::submit! {
    onrush_orm::FrameworkTable {
        name: TABLE,
        statements: |_| schema_statements(),
    }
}

/// Create the idempotency table. Idempotent: call it once at boot, next to
/// `repo.sync_schema()`.
///
/// An app that uses migrations does not need this call: `rush db baseline` and `rush db diff`
/// put the table in a migration file, like the table of the jobs. The call stays harmless.
pub async fn sync_schema(repo: &Repo) -> Result<()> {
    dialect(repo)?;
    for statement in schema_statements() {
        execute(repo, statement, Vec::new())
            .await
            .with_context(|| format!("could not create `{TABLE}`"))?;
    }
    Ok(())
}

/// Delete every expired entry. Returns the count. [`claim`] prunes now and then by itself;
/// call this from a scheduled job when you want a fixed rhythm.
pub async fn prune(repo: &Repo) -> Result<u64> {
    let d = dialect(repo)?;
    execute(
        repo,
        format!("DELETE FROM {TABLE} WHERE expires_at <= {}", ph(d, 1)),
        vec![Bind::I64(now_ms())],
    )
    .await
}

/// Claim `scope` for a request with `fingerprint`.
///
/// The claim is one `INSERT ... ON CONFLICT DO NOTHING`, so two parallel requests cannot
/// both win. An expired entry is taken over with a compare-and-swap on its expiry. A claim
/// that is still in flight stays valid for at least [`IdempotencyConfig::in_flight_timeout`],
/// also with a shorter `ttl`.
pub async fn claim(
    repo: &Repo,
    scope: &Scope,
    fingerprint: &str,
    config: &IdempotencyConfig,
) -> Result<Claim> {
    let d = dialect(repo)?;
    // A cheap, bounded clean-up: about one claim in 64 deletes the expired rows.
    if rand::random::<u8>().is_multiple_of(64) {
        let _ = prune(repo).await;
    }
    let ttl_ms = duration_ms(config.ttl);
    let lease_ms = duration_ms(config.in_flight_timeout);
    let insert = format!(
        "INSERT INTO {TABLE} (scope, fingerprint, state, created_at, ttl_ms, expires_at) \
         VALUES ({}, {}, 'in_flight', {}, {}, {}) ON CONFLICT (scope) DO NOTHING",
        ph(d, 1),
        ph(d, 2),
        ph(d, 3),
        ph(d, 4),
        ph(d, 5)
    );
    let select = format!(
        "SELECT fingerprint, state, status, headers, body, created_at, expires_at FROM {TABLE} \
         WHERE scope = {}",
        ph(d, 1)
    );
    let takeover = format!(
        "UPDATE {TABLE} SET fingerprint = {}, state = 'in_flight', status = NULL, \
         headers = NULL, body = NULL, created_at = {}, ttl_ms = {}, expires_at = {} \
         WHERE scope = {} AND expires_at = {}",
        ph(d, 1),
        ph(d, 2),
        ph(d, 3),
        ph(d, 4),
        ph(d, 5),
        ph(d, 6)
    );
    // A row can vanish between the insert and the select (a prune). Three rounds are
    // enough: a fourth miss means a hot loop of deletes, which is a real error.
    for _ in 0..3 {
        let now = now_ms();
        // An in-flight claim lives for the longer of the two, so that a short `ttl` cannot
        // free the key while the first request still runs. `complete` sets the real expiry.
        let expires = now.saturating_add(ttl_ms.max(lease_ms));
        let inserted = execute(
            repo,
            insert.clone(),
            vec![
                Bind::Text(scope.0.clone()),
                Bind::Text(fingerprint.to_string()),
                Bind::I64(now),
                Bind::I64(ttl_ms),
                Bind::I64(expires),
            ],
        )
        .await?;
        if inserted == 1 {
            return Ok(Claim::Claimed);
        }
        let rows = query(
            repo,
            select.clone(),
            vec![Bind::Text(scope.0.clone())],
            vec![
                Type::String,
                Type::String,
                Type::I64,
                Type::String,
                Type::String,
                Type::I64,
                Type::I64,
            ],
        )
        .await?;
        let Some(row) = rows.into_iter().next() else {
            continue;
        };
        let mut fields = fields(row).into_iter();
        let mut next = || fields.next().unwrap_or(Value::Null);
        let stored_fp = text(next());
        let state = text(next());
        let status = next().to_i64();
        let headers = text_opt(next());
        let body = text_opt(next());
        let created = next().to_i64().unwrap_or(0);
        let entry_expires = next().to_i64().unwrap_or(0);

        if entry_expires <= now {
            // Expired: take it over, unless another request did first.
            let won = execute(
                repo,
                takeover.clone(),
                vec![
                    Bind::Text(fingerprint.to_string()),
                    Bind::I64(now),
                    Bind::I64(ttl_ms),
                    Bind::I64(expires),
                    Bind::Text(scope.0.clone()),
                    Bind::I64(entry_expires),
                ],
            )
            .await?;
            if won == 1 {
                return Ok(Claim::Claimed);
            }
            continue;
        }
        if stored_fp != fingerprint {
            return Ok(Claim::Mismatch);
        }
        return Ok(match (state.as_str(), status) {
            ("done", Some(status)) => Claim::Replay(StoredResponse {
                status: u16::try_from(status).unwrap_or(500),
                headers: decode_headers(headers.as_deref()),
                body: body.unwrap_or_default(),
            }),
            ("in_flight", _) if now.saturating_sub(created) < lease_ms => Claim::InFlight,
            _ => Claim::Unknown,
        });
    }
    Err(Error::internal(
        "could not claim the idempotency key: the stored entry kept changing",
    ))
}

/// A duration in milliseconds, capped far below `i64::MAX` so that `now + ttl` cannot
/// overflow a `BIGINT` (PostgreSQL refuses an overflow).
fn duration_ms(d: Duration) -> i64 {
    const CAP: u128 = 1 << 50; // about 35 000 years
    i64::try_from(d.as_millis().min(CAP)).unwrap_or(i64::MAX)
}

/// Store the response of the request that holds the claim. A later request with the same
/// key and fingerprint replays it until the `ttl` of the claim ends.
pub async fn complete(repo: &Repo, scope: &Scope, response: &StoredResponse) -> Result<()> {
    let d = dialect(repo)?;
    execute(
        repo,
        format!(
            "UPDATE {TABLE} SET state = 'done', status = {}, headers = {}, body = {}, \
             expires_at = created_at + ttl_ms \
             WHERE scope = {} AND state = 'in_flight'",
            ph(d, 1),
            ph(d, 2),
            ph(d, 3),
            ph(d, 4)
        ),
        vec![
            Bind::I64(i64::from(response.status)),
            Bind::Text(encode_headers(&response.headers)),
            Bind::Text(response.body.clone()),
            Bind::Text(scope.0.clone()),
        ],
    )
    .await
    .map(|_| ())
}

/// Give the claim up, so a retry runs the write again. Use it only when the write certainly
/// did not commit: the request was refused before it ran, or its transaction rolled back.
pub async fn release(repo: &Repo, scope: &Scope) -> Result<()> {
    let d = dialect(repo)?;
    execute(
        repo,
        format!(
            "DELETE FROM {TABLE} WHERE scope = {} AND state = 'in_flight'",
            ph(d, 1)
        ),
        vec![Bind::Text(scope.0.clone())],
    )
    .await
    .map(|_| ())
}

/// Keep the claim, with the outcome "unknown". Use it when the write may have committed but
/// there is no response to store (a panic, a server error, a timeout). A retry gets
/// [`Claim::Unknown`] until the key expires, and does not run the write again.
pub async fn abandon(repo: &Repo, scope: &Scope) -> Result<()> {
    let d = dialect(repo)?;
    execute(
        repo,
        format!(
            "UPDATE {TABLE} SET state = 'unknown' WHERE scope = {} AND state = 'in_flight'",
            ph(d, 1)
        ),
        vec![Bind::Text(scope.0.clone())],
    )
    .await
    .map(|_| ())
}

fn fields(row: Value) -> Vec<Value> {
    match row {
        Value::Record(record) => record.into_iter().collect(),
        other => vec![other],
    }
}

fn text(value: Value) -> String {
    text_opt(value).unwrap_or_default()
}

fn text_opt(value: Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s),
        _ => None,
    }
}

fn encode_headers(headers: &[(String, String)]) -> String {
    serde_json::to_string(headers).unwrap_or_else(|_| "[]".into())
}

fn decode_headers(raw: Option<&str>) -> Vec<(String, String)> {
    raw.and_then(|r| serde_json::from_str(r).ok())
        .unwrap_or_default()
}

/// What to do with a claim after the handler answered with `status`.
///
/// - [`Outcome::Store`]: a final answer. `2xx`, `3xx` and `4xx`, except `408`, `425` and
///   `429`.
/// - [`Outcome::Release`]: a refusal that says "try again". `425` and `429` come before the
///   work. onrush answers `503` when the database was busy or ended the transaction, which
///   rolls the write back.
/// - [`Outcome::Unknown`]: every other status (`408`, `500`, `502`, `504`, ...). The error
///   can come after the write committed, for example when the response fails to render.
pub fn outcome(status: StatusCode) -> Outcome {
    match status.as_u16() {
        425 | 429 | 503 => Outcome::Release,
        408 => Outcome::Unknown,
        200..=499 => Outcome::Store,
        _ => Outcome::Unknown,
    }
}

// ---------------------------------------------------------------------------
// HTTP layer
// ---------------------------------------------------------------------------

fn is_write(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::json!({ "code": code, "error": message });
    (status, axum::Json(body)).into_response()
}

/// The `axum` middleware of the JSON API. Mount it with
/// `axum::middleware::from_fn(move |req, next| idempotency::layer(config.clone(), req, next))`
/// inside `api_pipeline`, which supplies the session and the state.
pub async fn layer(config: Arc<IdempotencyConfig>, req: Request, next: Next) -> Response {
    if !is_write(req.method()) {
        return next.run(req).await;
    }
    let key = match req.headers().get(HEADER) {
        None => {
            if config.required {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "idempotency_key_missing",
                    "this write needs an Idempotency-Key header",
                );
            }
            return next.run(req).await;
        }
        Some(value) => match value.to_str() {
            Ok(key) if valid_key(key) => key.to_string(),
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "idempotency_key_invalid",
                    "the Idempotency-Key header must be 1 to 255 visible ASCII characters",
                );
            }
        },
    };
    let (Some(state), Some(session)) = (
        req.extensions().get::<AppState>().cloned(),
        req.extensions().get::<Session>().cloned(),
    ) else {
        return Error::internal(
            "Idempotency-Key needs the api_pipeline or browser_pipeline around the route: \
             mount it with PolicyRouter::api",
        )
        .into_response();
    };
    let actor = actor_from_request(req.headers(), &session, &state).await;
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let Some(scope) = Scope::new(&actor, &key, &method, &path) else {
        // No identity: the key cannot be scoped, so it is not honoured.
        return next.run(req).await;
    };

    let (parts, body) = req.into_parts();
    let bytes = match to_bytes(body, config.max_request_bytes).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "the request body is too large",
            );
        }
    };
    let query = parts.uri.query().unwrap_or("");
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let fingerprint = digest(&[bytes.as_ref(), query.as_bytes(), content_type.as_bytes()]);

    let repo = state.repo().clone();
    match claim(&repo, &scope, &fingerprint, &config).await {
        Err(e) => return e.into_response(),
        Ok(Claim::Mismatch) => {
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency_key_reused",
                "this Idempotency-Key was used with a different request",
            );
        }
        Ok(Claim::InFlight) => {
            let mut resp = error_response(
                StatusCode::CONFLICT,
                "idempotency_key_in_flight",
                "a request with this Idempotency-Key is still running",
            );
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return resp;
        }
        Ok(Claim::Unknown) => {
            return error_response(
                StatusCode::CONFLICT,
                "idempotency_key_outcome_unknown",
                "the first request with this Idempotency-Key did not finish, and its outcome is \
                 unknown; read the resource to check, and send a new key to try again",
            );
        }
        Ok(Claim::Replay(stored)) => return replay(stored),
        Ok(Claim::Claimed) => {}
    }

    // The write runs in its own task. A client that hangs up must not cancel it: a cancelled
    // write would leave the claim open, and the retry would get 409 until the key expires.
    let req = Request::from_parts(parts, Body::from(bytes));
    let max_response = config.max_response_bytes;
    let task_repo = repo.clone();
    let release_scope = scope.clone();
    let task = tokio::spawn(async move {
        let response = next.run(req).await;
        finish(&task_repo, &scope, response, max_response).await
    });
    match task.await {
        Ok(response) => response,
        Err(_) => {
            // The handler panicked. The panic can come after the write committed, so the key
            // is not freed: a retry gets `409` (outcome unknown), never a second write.
            if let Err(e) = abandon(&repo, &release_scope).await {
                tracing::error!(error = %e, "could not mark an idempotency key as unknown");
            }
            Error::internal("the request failed").into_response()
        }
    }
}

/// Store, release or abandon the claim after the handler returned, then hand the response on.
async fn finish(repo: &Repo, scope: &Scope, response: Response, max_response: usize) -> Response {
    let (parts, body) = response.into_parts();
    match outcome(parts.status) {
        Outcome::Store => {}
        Outcome::Release => {
            if let Err(e) = release(repo, scope).await {
                // The claim stays in flight: the safe side.
                tracing::error!(error = %e, "could not release an idempotency key");
            }
            return Response::from_parts(parts, body);
        }
        _ => {
            if let Err(e) = abandon(repo, scope).await {
                tracing::error!(error = %e, "could not mark an idempotency key as unknown");
            }
            return Response::from_parts(parts, body);
        }
    }
    // The write is done. From here on the key is never freed: a body that cannot be kept is
    // stored as a marker, so a retry gets a stable answer and does not write again.
    let (stored, response) = match to_bytes(body, usize::MAX).await {
        Err(_) => {
            tracing::error!("an idempotent response body failed to read; a marker is stored");
            (
                omitted(parts.status, "unreadable"),
                Error::internal("the response body failed to read").into_response(),
            )
        }
        Ok(bytes) => {
            let stored = if bytes.len() > max_response {
                tracing::warn!(
                    bytes = bytes.len(),
                    max_response,
                    "an idempotent response is too large to store; a marker is stored"
                );
                omitted(parts.status, "too-large")
            } else {
                match std::str::from_utf8(&bytes) {
                    Ok(text) => StoredResponse {
                        status: parts.status.as_u16(),
                        headers: kept_headers(&parts.headers),
                        body: text.to_string(),
                    },
                    Err(_) => omitted(parts.status, "not-text"),
                }
            };
            (stored, Response::from_parts(parts, Body::from(bytes)))
        }
    };
    if let Err(e) = complete(repo, scope, &stored).await {
        // The write is committed but its response is not stored. The claim stays: a retry
        // gets `409`, and the write cannot run twice.
        tracing::error!(error = %e, "could not store an idempotent response");
    }
    response
}

/// The stored marker for a response that was not kept: its status, no body, and
/// [`OMITTED_HEADER`] with the reason.
pub fn omitted(status: StatusCode, reason: &str) -> StoredResponse {
    StoredResponse {
        status: status.as_u16(),
        headers: vec![(OMITTED_HEADER.to_string(), reason.to_string())],
        body: String::new(),
    }
}

fn kept_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    [header::CONTENT_TYPE, header::LOCATION]
        .iter()
        .filter_map(|name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| (name.as_str().to_string(), v.to_string()))
        })
        .collect()
}

/// The HTTP form of a stored response, with the replay marker.
pub fn replay(stored: StoredResponse) -> Response {
    let mut response = Response::new(Body::from(Bytes::from(stored.body)));
    *response.status_mut() = StatusCode::from_u16(stored.status).unwrap_or(StatusCode::OK);
    for (name, value) in stored.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response.headers_mut().insert(
        HeaderName::from_static(REPLAYED_HEADER),
        HeaderValue::from_static("true"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQLite lock contention is retried; a timed-out wait on the write gate is not (it
    /// already waited `write_wait`, and its text says "busy" too).
    /// On a SQLite file each write of the store queues on the write gate of the repo: a held
    /// permit makes it wait, then end with a `503`. A write that skipped the gate would run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_store_writes_queue_on_the_write_gate() {
        let dir = onrush_test::unique_temp_dir("idempotency-gate");
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo::builder()
            .write_wait(Duration::from_millis(150))
            .connect(&format!("sqlite:{}", dir.join("app.sqlite").display()))
            .await
            .unwrap();
        sync_schema(&repo).await.unwrap();
        let scope = Scope::new(&Actor::user(1), "k", "POST", "/x").unwrap();
        let config = IdempotencyConfig::default();

        let permit = repo.write_permit().await.unwrap();
        for (what, outcome) in [
            ("claim", claim(&repo, &scope, "fp", &config).await.map(drop)),
            ("prune", prune(&repo).await.map(drop)),
            ("release", release(&repo, &scope).await),
        ] {
            assert!(
                matches!(outcome, Err(Error::ServiceUnavailable(_))),
                "{what} did not wait for the write gate: {outcome:?}"
            );
        }
        drop(permit);
        assert!(matches!(
            claim(&repo, &scope, "fp", &config).await.unwrap(),
            Claim::Claimed
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn busy_detection_skips_the_write_gate_timeout() {
        assert!(is_busy(&Error::internal(
            "idempotency database error: database is locked"
        )));
        assert!(!is_busy(&Error::ServiceUnavailable(
            "the database is busy; retry shortly".into()
        )));
    }

    #[test]
    fn keys_are_visible_ascii_up_to_255_bytes() {
        assert!(valid_key("a"));
        assert!(valid_key(&"k".repeat(255)));
        assert!(!valid_key(""));
        assert!(!valid_key(&"k".repeat(256)));
        assert!(!valid_key("has space"));
        assert!(!valid_key("tab\t"));
        assert!(!valid_key("caf\u{e9}"));
    }

    #[test]
    fn final_answers_are_stored_and_only_retry_refusals_free_the_key() {
        let of = |code| outcome(StatusCode::from_u16(code).unwrap());
        for code in [200, 201, 204, 303, 400, 403, 404, 409, 422] {
            assert_eq!(of(code), Outcome::Store, "{code}");
        }
        for code in [425, 429, 503] {
            assert_eq!(of(code), Outcome::Release, "{code}");
        }
        for code in [100, 408, 500, 502, 504] {
            assert_eq!(of(code), Outcome::Unknown, "{code}");
        }
    }

    #[test]
    fn a_digest_does_not_confuse_split_points() {
        assert_ne!(digest(&[b"ab", b"c"]), digest(&[b"a", b"bc"]));
    }

    #[test]
    fn anonymous_and_system_callers_have_no_scope() {
        assert!(Scope::new(&Actor::Anonymous, "k", "POST", "/x").is_none());
        assert!(Scope::new(&Actor::System, "k", "POST", "/x").is_none());
        let a = Actor::user(1_i64);
        let b = Actor::user(2_i64);
        assert_ne!(
            Scope::new(&a, "k", "POST", "/x"),
            Scope::new(&b, "k", "POST", "/x")
        );
        assert_ne!(
            Scope::new(&a, "k", "POST", "/x"),
            Scope::new(&a, "k", "PUT", "/x")
        );
    }
}
