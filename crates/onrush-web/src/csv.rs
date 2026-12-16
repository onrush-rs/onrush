//! CSV export of a resource list (ADR 0034).
//!
//! `GET {list}?format=csv` on the JSON API and on a derived index answers `text/csv` instead of
//! a page. The JSON list and the derived index share this one writer.
//!
//! - **Same rows.** The rows come through the read scope of the caller (the owner rule, a
//!   `#[policy(read)]`, the edge policy) and the same `filter[..]` and `sort` parameters as the
//!   JSON list.
//! - **Same columns.** The columns are the public scalar columns of the resource, in
//!   declaration order. A `#[rush(private)]` column never appears. Neither do a relation, the
//!   soft-delete marker, a `#[rush(skip)]` column and an attachment key. `hide(..)` changes the
//!   HTML pages only, so it does not change the file.
//! - **Readable headers and cells.** With `headers=titles` (the default) each header is the
//!   title of the column, as the derived pages print it. A foreign key with a labelled target
//!   gets a label column after it, read as the viewer. A date-time prints as ISO 8601 with its
//!   offset in the app zone. `headers=names` keeps the raw names and adds no column.
//! - **Streamed.** The reader takes [`WINDOW`] rows at a time, so the table is never in memory.
//!   Each window starts after the last row of the one before (keyset paging on the sort and
//!   the key), so a row that another writer inserts or deletes during the export does not
//!   make a row repeat or go missing. A failure after the first byte breaks the download.
//!   There is no page size. A hard maximum of [`MAX_ROWS`] rows applies: a larger export is a
//!   `400` that asks for a filter, and one that grows past it while it streams ends with an
//!   error.
//! - **Safe in a spreadsheet.** A text cell that starts with `=`, `+`, `-`, `@`, a tab, a
//!   carriage return or a line feed gets a leading `'`, so a spreadsheet does not run it as a
//!   formula. The check looks past leading spaces and takes the full-width `＝ ＋ － ＠` too. A
//!   cell that is a plain number (`-12.50`) keeps its sign.

use std::borrow::Cow;
use std::collections::BTreeMap;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use onrush_core::time::TimeZone;
use onrush_core::{Action, Actor, Error, Result};
use onrush_orm::{
    ChoiceSet, ExportScope, FieldType, ListQuery, RegisteredChoices, RelKind, Repo, Resource,
};
use std::sync::Arc;

use crate::authz::{AuthzContext, ResourceRef, SharedPolicy};
use crate::error::ErrorLocale;
use crate::session::Session;
use serde::Serialize;
use serde_json::Value;

/// The most rows one export writes. A larger result is refused before the first byte.
pub const MAX_ROWS: usize = 100_000;

/// How many rows one read fetches.
pub const WINDOW: usize = 500;

/// Whether the request asks for CSV: `?format=csv`, or an `Accept` header that names
/// `text/csv`. `?format=csv` is the primary spelling: a plain link can carry it. A `format`
/// other than `csv` or `json` is a `400`.
pub fn wants_csv(headers: &HeaderMap, params: &BTreeMap<String, String>) -> Result<bool> {
    if let Some(format) = params.get("format") {
        return match format.trim().to_ascii_lowercase().as_str() {
            "csv" => Ok(true),
            "json" => Ok(false),
            other => Err(Error::bad_request(format!(
                "`format` is `csv` or `json`, got {other:?}"
            ))),
        };
    }
    Ok(headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("text/csv")))
}

/// What the header row shows for each column: its title (the default; see [`respond`]), or
/// the raw column name (`?headers=names`, for a program that reads the file).
pub fn titles_requested(params: &BTreeMap<String, String>) -> Result<bool> {
    match params.get("headers").map(|v| v.trim().to_ascii_lowercase()) {
        None => Ok(true),
        Some(v) if v == "titles" => Ok(true),
        Some(v) if v == "names" => Ok(false),
        Some(other) => Err(Error::bad_request(format!(
            "`headers` is `titles` or `names`, got {other:?}"
        ))),
    }
}

/// Who reads the export, and how it prints: the viewer's read rights decide the labels of the
/// reference columns, the zone decides the time cells.
pub struct ExportViewer<'a> {
    /// The caller. A reference label is read as this actor.
    pub actor: Actor,
    /// The real operator, while an admin acts as `actor`.
    pub impersonator: Option<Actor>,
    /// The session of the request, for the edge policy.
    pub session: &'a Session,
    /// The installed edge policy, if any.
    pub policy: Option<&'a SharedPolicy>,
    /// The app zone: date-time cells print in it, as ISO 8601 with their offset.
    pub zone: TimeZone,
    /// The locale of the request: the column titles. `None` is English.
    pub locale: Option<Arc<ErrorLocale>>,
}

/// A CSV response for the rows that `list` selects from `scope`.
///
/// The count and the first window run before the response starts, so a refusal (a hidden
/// parent, a policy, a bad filter, too many rows) is a normal HTTP error. The other windows
/// stream. A failure after the first byte ends the body with an error: the client sees a
/// broken download, never a file that looks complete.
///
/// With `titles`, each header is the column title (the rule of the derived pages: its
/// `#[rush(title)]`, else its humanized name), and a foreign key whose target names its rows
/// (`#[rush(label)]`, `label_with`) gets a second column after it with the label, read as the
/// viewer. A row that the viewer may not read prints `(hidden)`. Without `titles`, the header
/// is the column names, with no label column. Date-time cells print in the zone of the
/// viewer, in both modes.
pub async fn respond<R: Resource + Serialize>(
    repo: Repo,
    scope: ExportScope,
    list: ListQuery,
    titles: bool,
    viewer: &ExportViewer<'_>,
) -> Result<Response> {
    respond_with_max::<R>(repo, scope, list, titles, viewer, MAX_ROWS).await
}

/// [`respond`] with another maximum. For a test of the limit only.
#[doc(hidden)]
pub async fn respond_with_max<R: Resource + Serialize>(
    repo: Repo,
    scope: ExportScope,
    list: ListQuery,
    titles: bool,
    viewer: &ExportViewer<'_>,
    max_rows: usize,
) -> Result<Response> {
    let total = repo.export_count::<R>(&scope, &list).await?;
    if total > max_rows as u64 {
        return Err(Error::bad_request(format!(
            "this export has {total} rows and the maximum is {max_rows}: narrow it with \
             `filter[..]`"
        )));
    }
    let plan = Plan::build::<R>(&repo, titles, viewer).await?;
    let mut head = Vec::new();
    plan.write_head(&mut head);

    let first_limit = WINDOW.min(max_rows.max(1));
    let first = repo
        .export_window::<R>(&scope, &list, None, first_limit)
        .await?;
    let (chunk, count, last) = plan.rows_to_csv::<R>(&repo, first).await?;
    let mut body = head;
    body.extend_from_slice(&chunk);
    // The next windows page by key after the last row (see `Repo::export_window`).
    let more = (count == first_limit)
        .then_some(last)
        .flatten()
        .map(|after| Cursor {
            repo,
            scope,
            list,
            plan,
            after,
            sent: count,
            max_rows,
            done: false,
        });
    let mut response = Response::new(stream_body(body, more, Cursor::<R>::next));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    // A private export: no shared cache may keep it. The JSON list answers CSV by `Accept`.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    let file = file_name(onrush_orm::changes::table_key::<R>());
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{file}.csv\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response.into_response())
}

/// One data column of the file.
#[derive(Clone)]
struct Col {
    name: &'static str,
    /// An epoch-seconds column: prints as ISO 8601 in the zone.
    time: bool,
    /// The label column that follows, for a foreign key.
    label: Option<LabelCol>,
}

/// The label column of a foreign key.
#[derive(Clone)]
struct LabelCol {
    title: String,
    source: &'static RegisteredChoices,
    /// Whether the viewer may read the target. `false` prints `(hidden)` for every key.
    allowed: bool,
}

/// What the file holds: the header, the columns, and how a cell prints. It is built once,
/// before the first byte.
struct Plan {
    cols: Vec<Col>,
    /// The header cell of each column (and of each label column), in file order.
    head: Vec<String>,
    zone: TimeZone,
    /// The viewer's actor: the labels are read as this actor.
    actor: Actor,
    /// The text of an unreadable reference.
    hidden: String,
}

impl Plan {
    async fn build<R: Resource>(
        repo: &Repo,
        titles: bool,
        viewer: &ExportViewer<'_>,
    ) -> Result<Self> {
        let schema = R::resource_schema();
        let locale = viewer.locale.as_deref();
        let mut cols = Vec::new();
        let mut head = Vec::new();
        for field in schema.queryable_fields {
            let name = field.name;
            // A column the viewer may not read has no column in the file (ADR 0042).
            if !schema.can_read(name, &viewer.actor) {
                continue;
            }
            let time = field.field_type == FieldType::DateTime
                || R::created_at_field() == Some(name)
                || R::updated_at_fields().contains(&name);
            let mut label = None;
            if titles {
                // A foreign key keeps its own column and gets the label next to it.
                let relation = schema
                    .relationships
                    .iter()
                    .find(|r| r.kind == RelKind::BelongsTo && r.foreign_key == Some(name));
                // The owner column (`#[rush(actor)]`) names a row of the user model when the
                // app names it (R9-18).
                let owner = || {
                    (relation.is_none() && R::owner_field() == Some(name))
                        .then(|| repo.actor_model_name())
                        .flatten()
                };
                if let Some(source) = relation
                    .map(|r| r.target)
                    .or_else(owner)
                    .and_then(|target| crate::references::labelled_target(schema, name, target))
                    && !matches!(
                        (source.labels)(repo, viewer.actor, &[]).await,
                        Ok(ChoiceSet::None)
                    )
                {
                    label = Some(LabelCol {
                        title: crate::form_for::column_label_in(locale, schema, name),
                        source,
                        allowed: trusted_may_read(viewer, source).await,
                    });
                }
            }
            head.push(if titles {
                match label {
                    // The page names the key by its relation: here the key keeps its own name.
                    Some(_) => crate::crud::humanize(name),
                    None => crate::form_for::column_label_in(locale, schema, name),
                }
            } else {
                name.to_string()
            });
            if let Some(l) = &label {
                head.push(l.title.clone());
            }
            cols.push(Col { name, time, label });
        }
        let hidden = match locale {
            Some(l) => crate::copy::text(l, "hidden", &[]),
            None => crate::copy::english("hidden")
                .unwrap_or("(hidden)")
                .to_string(),
        };
        Ok(Plan {
            cols,
            head,
            zone: viewer.zone.clone(),
            actor: viewer.actor,
            hidden,
        })
    }

    fn write_head(&self, out: &mut Vec<u8>) {
        for (i, cell) in self.head.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            push_cell(out, &Value::String(cell.clone()));
        }
        out.extend_from_slice(b"\r\n");
    }

    /// The CSV lines of `rows`, how many rows there were, and the last row.
    async fn rows_to_csv<R: Resource + Serialize>(
        &self,
        repo: &Repo,
        mut rows: Vec<R>,
    ) -> Result<(Vec<u8>, usize, Option<R>)> {
        let count = rows.len();
        let mut values = Vec::with_capacity(count);
        for row in &rows {
            let value = serde_json::to_value(row).map_err(|e| Error::internal(e.to_string()))?;
            values.push(onrush_orm::project(
                R::resource_schema(),
                value,
                &self.actor,
            ));
        }
        // The labels of this window: one read for each reference column.
        let mut labels: BTreeMap<&'static str, BTreeMap<String, String>> = BTreeMap::new();
        for col in &self.cols {
            let Some(label) = &col.label else { continue };
            let mut keys: Vec<String> = Vec::new();
            for value in &values {
                if let Some(k) = value.get(col.name).and_then(crate::references::key_text)
                    && !keys.contains(&k)
                {
                    keys.push(k);
                }
            }
            let readable: &[String] = if label.allowed { &keys } else { &[] };
            let found = match (label.source.labels)(repo, self.actor, readable).await? {
                ChoiceSet::Rows(found) => found.into_iter().map(|c| (c.value, c.label)).collect(),
                _ => BTreeMap::new(),
            };
            labels.insert(col.name, found);
        }
        let mut out = Vec::with_capacity(count * 64);
        for value in &values {
            let mut first = true;
            for col in &self.cols {
                if !first {
                    out.push(b',');
                }
                first = false;
                let cell = value.get(col.name).unwrap_or(&Value::Null);
                match (col.time, cell.as_i64()) {
                    (true, Some(epoch)) => {
                        push_cell(&mut out, &Value::String(self.zone.format_iso(epoch)));
                    }
                    _ => push_cell(&mut out, cell),
                }
                if col.label.is_some() {
                    out.push(b',');
                    let text = match crate::references::key_text(cell) {
                        None => String::new(),
                        Some(key) => labels
                            .get(col.name)
                            .and_then(|m| m.get(&key))
                            .cloned()
                            .unwrap_or_else(|| self.hidden.clone()),
                    };
                    push_cell(&mut out, &Value::String(text));
                }
            }
            out.extend_from_slice(b"\r\n");
        }
        let last = rows.pop();
        Ok((out, count, last))
    }
}

/// Whether the viewer may read the rows of the target of a label column. An actor-aware target
/// decides in the data layer. Another target needs the edge policy to allow `List`, or, with no
/// policy, a signed-in viewer, or the target's derived pages (open to everyone).
async fn trusted_may_read(viewer: &ExportViewer<'_>, source: &'static RegisteredChoices) -> bool {
    if (source.actor_aware)() {
        return true;
    }
    match viewer.policy {
        Some(policy) => {
            let mut ctx = AuthzContext::with_actor(viewer.session, viewer.actor);
            if let Some(real) = viewer.impersonator {
                ctx = ctx.impersonated_by(real);
            }
            policy
                .authorize(
                    &ctx,
                    ResourceRef::typed((source.schema)(), (source.type_id)()),
                    Action::List,
                    None,
                )
                .await
                .is_ok()
        }
        None => {
            viewer.actor.is_authenticated() || crate::references::opens_to_anyone(source, "list")
        }
    }
}

/// The state between two windows of a streamed export: where the last window ended.
struct Cursor<R> {
    repo: Repo,
    scope: ExportScope,
    list: ListQuery,
    plan: Plan,
    /// The last row written: the next window starts after it.
    after: R,
    /// How many rows were written.
    sent: usize,
    max_rows: usize,
    /// The last window was short: nothing follows.
    done: bool,
}

impl<R: Resource + Serialize> Cursor<R> {
    /// Read and write the next window. `None` when the export is complete.
    async fn next(mut self) -> std::result::Result<Option<(Vec<u8>, Self)>, String> {
        if self.done {
            return Ok(None);
        }
        let limit = (self.max_rows - self.sent).min(WINDOW);
        if limit == 0 {
            // The maximum is reached. A row after it means that the table grew while the
            // export ran: end the body with an error, so the file does not look complete.
            let more = self
                .repo
                .export_window::<R>(&self.scope, &self.list, Some(&self.after), 1)
                .await
                .map_err(|e| e.to_string())?;
            return if more.is_empty() {
                Ok(None)
            } else {
                Err(format!(
                    "the export grew past its maximum of {} rows while it ran",
                    self.max_rows
                ))
            };
        }
        let rows = self
            .repo
            .export_window::<R>(&self.scope, &self.list, Some(&self.after), limit)
            .await
            .map_err(|e| e.to_string())?;
        let (chunk, count, last) = self
            .plan
            .rows_to_csv::<R>(&self.repo, rows)
            .await
            .map_err(|e| e.to_string())?;
        let Some(last) = last else {
            return Ok(None);
        };
        self.sent += count;
        // A short window is the last one: the next read would find nothing.
        self.done = count < limit;
        self.after = last;
        Ok(Some((chunk, self)))
    }
}

/// A body that sends `first`, then each chunk that `step` gives, until `step` answers `None`.
///
/// A `step` that fails ends the body with an **error**, not with a normal end: the client
/// sees a broken download (an HTTP/1.1 chunked body with no last chunk, an HTTP/2 reset), never a
/// file that looks complete. A window is read only after the client took the chunk before it.
fn stream_body<S, F, Fut>(first: Vec<u8>, state: Option<S>, step: F) -> Body
where
    S: Send + 'static,
    F: Fn(S) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = std::result::Result<Option<(Vec<u8>, S)>, String>> + Send,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(1);
    tokio::spawn(async move {
        if tx.send(Ok(Bytes::from(first))).await.is_err() {
            return;
        }
        let mut state = state;
        while let Some(current) = state.take() {
            // Read the next window only when the client has taken the last chunk: the body
            // never runs ahead of the reader, and a row that a writer adds meanwhile is seen.
            let Ok(permit) = tx.reserve().await else {
                return;
            };
            match step(current).await {
                Ok(Some((chunk, next))) => {
                    permit.send(Ok(Bytes::from(chunk)));
                    state = Some(next);
                }
                Ok(None) => return,
                Err(message) => {
                    tracing::error!(error = %message, "a CSV export failed after it started");
                    permit.send(Err(std::io::Error::other("the CSV export failed")));
                    return;
                }
            }
        }
    });
    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
}

/// A file name that is safe inside a quoted `Content-Disposition` value.
fn file_name(table: &str) -> String {
    let name: String = table
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() {
        "export".into()
    } else {
        name
    }
}

/// Write one cell: the JSON value as text, protected against formulas, quoted when it needs to be.
pub(crate) fn push_cell(out: &mut Vec<u8>, value: &Value) {
    let text: Cow<'_, str> = match value {
        Value::Null => Cow::Borrowed(""),
        Value::String(s) => protect_formula(s),
        Value::Bool(b) => Cow::Borrowed(if *b { "true" } else { "false" }),
        Value::Number(n) => Cow::Owned(n.to_string()),
        // A list or an object stays JSON text, in one cell.
        other => Cow::Owned(protect_formula(&other.to_string()).into_owned()),
    };
    if text.contains([',', '"', '\r', '\n']) {
        out.push(b'"');
        out.extend_from_slice(text.replace('"', "\"\"").as_bytes());
        out.push(b'"');
    } else {
        out.extend_from_slice(text.as_bytes());
    }
}

/// Put `'` before text that a spreadsheet would run as a formula (OWASP, "CSV injection"). A plain
/// number such as `-12.50` is not a formula and keeps its sign.
///
/// The check looks past leading spaces (a spreadsheet can drop them) and also takes the
/// full-width forms `＝ ＋ － ＠`, which some spreadsheets read as the ASCII signs.
fn protect_formula(text: &str) -> Cow<'_, str> {
    let first = text
        .trim_start_matches([' ', '\u{3000}', '\u{a0}'])
        .chars()
        .next();
    match first {
        Some(
            '=' | '+' | '-' | '@' | '\t' | '\r' | '\n' | '\u{ff1d}' | '\u{ff0b}' | '\u{ff0d}'
            | '\u{ff20}',
        ) if !is_plain_number(text) => Cow::Owned(format!("'{text}")),
        _ => Cow::Borrowed(text),
    }
}

/// Whether `text` is only a sign, digits and at most one point (`-12.50`, `+3`).
fn is_plain_number(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let mut points = 0;
    !digits.is_empty()
        && digits.chars().any(|c| c.is_ascii_digit())
        && digits.chars().all(|c| {
            if c == '.' {
                points += 1;
                points == 1
            } else {
                c.is_ascii_digit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(value: Value) -> String {
        let mut out = Vec::new();
        push_cell(&mut out, &value);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_formula_gets_a_quote_in_front() {
        for formula in [
            "=1+1",
            "+1+1",
            "-1+1",
            "@SUM(A1)",
            "\t=1",
            "\r=1",
            "\n=1",
            " =1+1",
            "  @SUM(A1)",
            "\u{3000}=1",
            "\u{ff1d}1+1",
            "\u{ff0b}1",
            "\u{ff0d}1",
            "\u{ff20}SUM(A1)",
            " -5",
        ] {
            let out = cell(Value::String(formula.into()));
            assert!(
                out.trim_start_matches('"').starts_with('\''),
                "{formula:?} -> {out:?}"
            );
        }
    }

    #[test]
    fn a_plain_number_keeps_its_sign() {
        assert_eq!(cell(Value::String("-12.50".into())), "-12.50");
        assert_eq!(cell(Value::String("+3".into())), "+3");
        assert_eq!(cell(serde_json::json!(-5)), "-5");
        assert_eq!(cell(Value::String("-".into())), "'-");
        assert_eq!(cell(Value::String("-1.2.3".into())), "'-1.2.3");
        assert_eq!(cell(Value::String("-1e5".into())), "'-1e5");
    }

    #[test]
    fn a_cell_is_quoted_when_it_needs_it() {
        assert_eq!(cell(Value::String("a,b".into())), "\"a,b\"");
        assert_eq!(
            cell(Value::String("say \"hi\"".into())),
            "\"say \"\"hi\"\"\""
        );
        assert_eq!(cell(Value::String("two\nlines".into())), "\"two\nlines\"");
        assert_eq!(cell(Value::Null), "");
        assert_eq!(cell(Value::Bool(true)), "true");
        assert_eq!(cell(Value::String("plain".into())), "plain");
    }

    #[test]
    fn the_format_is_csv_or_json() {
        let none = HeaderMap::new();
        let with = |k: &str, v: &str| BTreeMap::from([(k.to_string(), v.to_string())]);
        assert!(wants_csv(&none, &with("format", "CSV")).unwrap());
        assert!(!wants_csv(&none, &with("format", "json")).unwrap());
        assert!(wants_csv(&none, &with("format", "xml")).is_err());
        let mut accept = HeaderMap::new();
        accept.insert(header::ACCEPT, HeaderValue::from_static("text/csv"));
        assert!(wants_csv(&accept, &BTreeMap::new()).unwrap());
        // The query wins over the header.
        assert!(!wants_csv(&accept, &with("format", "json")).unwrap());
        assert!(!wants_csv(&none, &BTreeMap::new()).unwrap());
    }

    fn counting(fail: bool) -> Body {
        stream_body(b"head\r\n".to_vec(), Some(0u32), move |n: u32| async move {
            match n {
                0 | 1 => Ok(Some((format!("row{n}\r\n").into_bytes(), n + 1))),
                _ if fail => Err("the database went away".to_string()),
                _ => Ok(None),
            }
        })
    }

    #[tokio::test]
    async fn a_failure_after_the_first_byte_breaks_the_download() {
        let done = axum::body::to_bytes(counting(false), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&done[..], b"head\r\nrow0\r\nrow1\r\n");
        // The same rows and then a failure: the body ends with an error, never a normal end
        // that a client would take for a complete file.
        assert!(
            axum::body::to_bytes(counting(true), usize::MAX)
                .await
                .is_err()
        );
    }

    #[test]
    fn a_file_name_cannot_close_the_quote() {
        assert_eq!(file_name("posts"), "posts");
        assert_eq!(file_name("a\"b/c"), "a_b_c");
    }
}
