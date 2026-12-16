//! Small, typed tables for HTML, CSV, JSON, MCP and optional analytics.
//! Build a fresh dataset for each viewer. A hand-built row is trusted app data.
use crate::{Conn, csv::push_cell};
use axum::{
    Json,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use onrush_core::{Error, Result};
pub use onrush_orm::ScalarKind as Kind;
use onrush_orm::{
    ActorRepo, FieldRef, FieldType, Filter, ListQuery, PageMeta, Resource, SortDir, Value,
};
use onrush_view::escape_html;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::fmt::Write;

/// Use a streaming resource export for larger results.
pub const MAX_ROWS: usize = 1000;

/// The name is also the CSV header and the quoted DuckDB column name.
#[derive(Debug, Serialize, Clone)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
}

/// A rectangular result with an explicit schema even when empty.
/// Every column accepts null. UUIDs and exact decimals travel as strings.
#[derive(Debug, Serialize)]
pub struct Dataset {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional display text. It never becomes a data row.
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<PageMeta>,
    columns: Vec<Column>,
    rows: Vec<Vec<JsonValue>>,
}

/// A reusable query definition. Only the column names and app filters are
/// stored. Each execution takes a fresh actor handle and rechecks access.
#[must_use]
pub struct Selection<'a, R> {
    title: String,
    fields: Vec<&'a str>,
    filters: Vec<Filter<R>>,
    order: Option<(&'static str, SortDir)>,
}

impl<'a, R: Resource> Selection<'a, R> {
    pub fn new(title: impl Into<String>, fields: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            title: title.into(),
            fields: fields.into_iter().collect(),
            filters: Vec::new(),
            order: None,
        }
    }

    /// App predicates always apply, even when the viewer submits more filters.
    pub fn filter(mut self, filter: Filter<R>) -> Self {
        self.filters.push(filter);
        self
    }

    /// Default order when the client supplies no sort.
    pub fn order_by<T, W>(mut self, field: FieldRef<R, T, W>, direction: SortDir) -> Self {
        self.order = Some((field.name(), direction));
        self
    }

    /// Load the complete bounded result. An oversized result is an error.
    pub async fn load(&self, db: &ActorRepo<'_>) -> Result<Dataset> {
        self.run(db, None).await
    }

    /// Apply the regular list parameters to the selected columns only.
    /// The page contains 50 rows by default, at most `MAX_ROWS`.
    pub async fn page(
        &self,
        db: &ActorRepo<'_>,
        params: &std::collections::BTreeMap<String, String>,
    ) -> Result<Dataset> {
        let list = ListQuery::parse_columns_as::<R>(
            params,
            &db.actor(),
            50,
            MAX_ROWS,
            Some(&self.fields),
        )?;
        self.run(db, Some(list)).await
    }

    async fn run(&self, db: &ActorRepo<'_>, list: Option<ListQuery>) -> Result<Dataset> {
        let fields = &self.fields;
        let mut query = db.query::<R>()?;
        let actor = db.actor();
        let schema = R::resource_schema();
        let mut columns = Vec::new();
        for &name in fields {
            let field = schema
                .readable_field(name, &actor)
                .ok_or_else(|| Error::forbidden("dataset field is not visible"))?;
            let kind = match field.field_type {
                FieldType::Text => Kind::Text,
                FieldType::Integer | FieldType::DateTime | FieldType::Decimal => Kind::Int,
                FieldType::Float => Kind::Float,
                FieldType::Bool => Kind::Bool,
                FieldType::Numeric => Kind::Decimal,
                FieldType::Uuid => Kind::Uuid,
                _ => return Err(Error::internal("unsupported dataset field")),
            };
            columns.push((name, kind));
        }
        let mut data = Dataset::new(&self.title, columns)?;
        for filter in &self.filters {
            filter.check_readable(&actor)?;
            query = query.filter_dyn(filter.node().clone());
        }
        if let Some((field, direction)) = self.order
            && list.as_ref().is_none_or(|l| l.order.is_none())
        {
            if schema.readable_field(field, &actor).is_none() {
                return Err(Error::forbidden("dataset order field is not visible"));
            }
            query = query.order_by_dyn(field, direction);
        }
        let (rows, meta) = if let Some(list) = list {
            let page = list.apply(query).paginate(list.page, list.per_page).await?;
            let meta = page.meta();
            (page.items, Some(meta))
        } else {
            (query.window(0, MAX_ROWS + 1).await?, None)
        };
        for row in rows {
            let values = fields
                .iter()
                .map(|name| {
                    row.rush_column_value(name)
                        .ok_or_else(|| Error::internal("missing dataset field"))
                })
                .collect::<Result<Vec<_>>>()?;
            data.push(values)?;
        }
        data.meta = meta;
        Ok(data)
    }
}

impl Dataset {
    /// Start an empty table for app-computed values. Names must be unique
    /// even when the ASCII letters differ only in case.
    pub fn new<'a>(
        title: impl Into<String>,
        columns: impl IntoIterator<Item = (&'a str, Kind)>,
    ) -> Result<Self> {
        let mut names = std::collections::HashSet::new();
        let mut schema = Vec::new();
        for (name, kind) in columns {
            if name.trim().is_empty()
                || name.contains('\0')
                || !names.insert(name.to_ascii_lowercase())
            {
                return Err(Error::internal("invalid or duplicate dataset column"));
            }
            schema.push(Column {
                name: name.into(),
                kind,
            });
        }
        if schema.is_empty() {
            return Err(Error::internal("a dataset needs at least one column"));
        }
        Ok(Self {
            title: title.into(),
            summary: None,
            meta: None,
            columns: schema,
            rows: Vec::new(),
        })
    }

    /// Select visible scalar columns in the supplied order. The actor handle
    /// enforces row policies and parent scope. Check every field before reading.
    pub async fn select<R: Resource>(
        db: &ActorRepo<'_>,
        title: &str,
        fields: &[&str],
    ) -> Result<Self> {
        Selection::<R>::new(title, fields.iter().copied())
            .load(db)
            .await
    }

    /// Page totals cover the same authorized, filtered rows.
    pub fn meta(&self) -> Option<PageMeta> {
        self.meta
    }

    /// The schema, in display and SQL column order.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// JSON cells in schema order. Null is distinct from an empty string.
    pub fn rows(&self) -> &[Vec<JsonValue>] {
        &self.rows
    }

    /// Append one complete row. A rejected row leaves the dataset unchanged.
    pub fn push(&mut self, row: impl AsRef<[Value]>) -> Result<()> {
        let row = row.as_ref();
        if self.rows.len() == MAX_ROWS {
            return Err(Error::bad_request("too many dataset rows"));
        }
        if row.len() != self.columns.len() {
            return Err(Error::internal("wrong number of dataset cells"));
        }
        for (value, column) in row.iter().zip(&self.columns) {
            let valid = match (value, column.kind) {
                (Value::Null, _)
                | (Value::Bool(_), Kind::Bool)
                | (Value::Int(_), Kind::Int)
                | (Value::Text(_), Kind::Text)
                | (Value::Uuid(_), Kind::Uuid)
                | (Value::Decimal(_), Kind::Decimal) => true,
                (Value::Float(n), Kind::Float) => n.is_finite(),
                _ => false,
            };
            if !valid {
                return Err(Error::internal(format!(
                    "wrong dataset type for {}",
                    column.name
                )));
            }
        }
        // Appending to a page invalidates the database count.
        self.meta = None;
        self.rows.push(row.iter().map(JsonValue::from).collect());
        Ok(())
    }

    /// Only data rows go into the export. Summary text is for display.
    pub fn csv(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut write = |row: &[JsonValue]| {
            for (i, cell) in row.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                push_cell(&mut out, cell);
            }
            out.extend_from_slice(b"\r\n");
        };
        write(
            &self
                .columns
                .iter()
                .map(|c| JsonValue::from(c.name.as_str()))
                .collect::<Vec<_>>(),
        );
        for row in &self.rows {
            write(row);
        }
        out
    }

    /// Escaped table fragment for an app layout.
    pub fn table(&self) -> onrush_view::SafeHtml {
        let mut out = format!(
            "<table><caption>{}</caption><thead><tr>",
            escape_html(&self.title)
        );
        for column in &self.columns {
            write!(out, "<th scope=\"col\">{}</th>", escape_html(&column.name)).unwrap();
        }
        out.push_str("</tr></thead><tbody>");
        for row in &self.rows {
            out.push_str("<tr>");
            for value in row {
                let text = match value {
                    JsonValue::Null => "—".into(),
                    JsonValue::String(s) => escape_html(s),
                    _ => escape_html(&value.to_string()),
                };
                write!(out, "<td>{text}</td>").unwrap();
            }
            out.push_str("</tr>");
        }
        out.push_str("</tbody></table>");
        onrush_view::SafeHtml::from_trusted(out)
    }

    /// An expandable panel for a custom page or dashboard.
    pub fn details(&self) -> onrush_view::SafeHtml {
        let summary = self
            .summary
            .as_ref()
            .map(|s| format!("<span>{}</span>", escape_html(s)))
            .unwrap_or_default();
        onrush_view::SafeHtml::from_trusted(format!(
            r#"<details><summary>{}{summary}</summary><div class="breakdown">{}</div></details>"#,
            escape_html(&self.title),
            self.table()
        ))
    }

    /// An HTML page in the Onrush layout, or the same data with `?format=csv` or `?format=json`.
    pub fn respond(self, conn: &Conn) -> Result<Response> {
        let mut response = match conn.input().single("format")?.unwrap_or("html") {
            "csv" => (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"report.csv\"",
                    ),
                ],
                self.csv(),
            )
                .into_response(),
            "json" => Json(self).into_response(),
            "html" => {
                // Preserve repeated filters, but never copy the request body to a link.
                let mut pairs: Vec<(String, String)> =
                    serde_urlencoded::from_str(conn.request_head().uri.query().unwrap_or_default())
                        .map_err(|_| Error::bad_request("invalid report filters"))?;
                pairs.retain(|(name, _)| name != "format");
                let link = |key: &str, value: &str| -> Result<String> {
                    let mut query = pairs
                        .iter()
                        .filter(|(k, _)| k != key)
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect::<Vec<_>>();
                    query.push((key, value));
                    Ok(format!(
                        "?{}",
                        serde_urlencoded::to_string(query).map_err(Error::internal)?
                    ))
                };
                let (mut prev, mut next, mut position) = (None, None, None);
                if let Some(meta) = self.meta {
                    if meta.has_prev {
                        prev = Some(link("page", &(meta.page - 1).to_string())?);
                    }
                    if meta.has_next {
                        next = Some(link("page", &(meta.page + 1).to_string())?);
                    }
                    position = Some(conn.t_with(
                        "page_of",
                        &[
                            ("number", &meta.page.to_string()),
                            ("total", &meta.total_pages.to_string()),
                        ],
                    ));
                }
                conn.render("onrush:report.html", minijinja::context! {
                    title => &self.title, summary => &self.summary, table => self.table(), download => conn.t("download_csv"),
                    csv_url => link("format","csv")?, json_url => link("format","json")?,
                    prev, next, position, previous => conn.t("previous"), following => conn.t("next"), pagination => conn.t("pagination"),
                })
            }
            _ => return Err(Error::bad_request("use html, csv or json")),
        };
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::Decimal;

    #[test]
    fn schema_and_rows_are_checked_before_use() -> Result<()> {
        assert!(Dataset::new("", []).is_err());
        assert!(Dataset::new("", [(" ", Kind::Text)]).is_err());
        assert!(Dataset::new("", [("x\0", Kind::Text)]).is_err());
        assert!(Dataset::new("", [("a", Kind::Int), ("A", Kind::Bool)]).is_err());
        let mut data = Dataset::new("", [("value", Kind::Float)])?;
        assert!(data.push([]).is_err());
        assert!(data.push([1.into()]).is_err());
        assert!(data.push([1.0.into(), 2.0.into()]).is_err());
        assert!(data.push([f64::NAN.into()]).is_err());
        assert!(data.rows().is_empty());
        for _ in 0..MAX_ROWS {
            data.push([1.25.into()])?;
        }
        assert!(data.push([Value::Null]).is_err());
        assert_eq!(data.rows().len(), MAX_ROWS);
        Ok(())
    }

    #[test]
    fn renderers_keep_precision_nulls_and_untrusted_text() -> Result<()> {
        let mut data = Dataset::new("A & B", [("=x", Kind::Text), ("<n>", Kind::Decimal)])?;
        data.push(["@hello,world".into(), Decimal::new(-115, 2).into()])?;
        data.push(["<b>unsafe".into(), Value::Null])?;
        data.push(["".into(), Decimal::new(2140, 2).into()])?;
        let json = serde_json::to_value(&data).unwrap();
        assert_eq!(json["rows"][2][1], "21.40");
        assert_eq!(json["rows"][2][0], "");
        assert!(json["rows"][1][1].is_null());
        assert_eq!(json["columns"][1]["kind"], "decimal");
        assert!(json.get("summary").is_none());
        let html = data.table();
        for text in ["A &amp; B", "&lt;n&gt;", "&lt;b&gt;unsafe", "—", "21.40"] {
            assert!(html.contains(text));
        }
        assert_eq!(
            data.csv(),
            b"'=x,<n>\r\n\"'@hello,world\",-1.15\r\n<b>unsafe,\r\n,21.40\r\n"
        );
        Ok(())
    }
}
