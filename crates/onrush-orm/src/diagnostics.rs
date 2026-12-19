//! Count repeated ORM reads inside one request. Never retain bind values.
use crate::{FilterNode, FilterOp, Repo, Resource, repo::index_column_names};
use serde::Serialize;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Counts = BTreeMap<(&'static str, &'static str, Option<&'static str>), usize>;
tokio::task_local! { static READS: RefCell<Counts>; }

/// A possible N+1 query. Repeated reads can also be deliberate.
#[derive(Debug, PartialEq, Eq)]
pub struct RepeatedRead {
    /// Resource name from the schema.
    pub model: &'static str,
    /// Select, fetch or count.
    pub operation: &'static str,
    /// Last simple comparison or list filter, when present.
    pub column: Option<&'static str>,
    /// Number of reads in this group.
    pub count: usize,
}

/// Collect groups of at least three similar ORM reads in this task.
/// Slow pool queries also contribute to [`Repo::index_advice`].
/// Use in tests or development middleware. Spawned tasks have their own scope.
pub async fn diagnose_reads<F: Future>(work: F) -> (F::Output, Vec<RepeatedRead>) {
    READS
        .scope(RefCell::default(), async {
            let output = work.await;
            let groups = READS.with(|counts| {
                counts
                    .take()
                    .into_iter()
                    .filter(|(_, count)| *count >= 3)
                    .map(|((model, operation, column), count)| RepeatedRead {
                        model,
                        operation,
                        column,
                        count,
                    })
                    .collect()
            });
            (output, groups)
        })
        .await
}

pub(crate) fn record<R: crate::Resource>(
    operation: &'static str,
    filters: &[crate::FilterNode],
) -> Option<Instant> {
    READS
        .try_with(|counts| {
            let column = filters.iter().rev().find_map(|f| match f {
                crate::FilterNode::Cmp(spec) => Some(spec.field),
                crate::FilterNode::InList { field, .. } => Some(*field),
                _ => None,
            });
            *counts
                .borrow_mut()
                .entry((R::resource_schema().name, operation, column))
                .or_default() += 1;
            Instant::now()
        })
        .ok()
}

const SLOW: Duration = Duration::from_millis(10);
const MIN_READS: u64 = 3;
const MAX_SHAPES: usize = 128;

/// Only schema names and timings survive the request.
#[derive(Default)]
pub(crate) struct SlowReads(Mutex<BTreeMap<(String, Vec<&'static str>), IndexSuggestion>>);

/// A repeated slow equality lookup. Check the plan before adding an index.
#[derive(Debug, Clone, Serialize)]
pub struct IndexSuggestion {
    /// Rust resource name.
    pub model: &'static str,
    /// Database table name.
    pub table: String,
    /// Rust fields in declaration order.
    pub fields: Vec<&'static str>,
    /// Place this above the field for one column or above the struct for a tuple.
    pub attribute: String,
    /// Successful slow reads since startup.
    pub slow_reads: u64,
    /// Longest observed read in milliseconds.
    pub max_ms: u64,
}

/// An ordinary index whose columns also start another declared index.
#[derive(Debug, Serialize)]
pub struct OverlappingIndex {
    /// Database table name.
    pub table: String,
    /// Columns of the ordinary index to review.
    pub columns: Vec<String>,
    /// Columns of the index with the same leading columns.
    pub covered_by: Vec<String>,
}

/// Review hints based on the registered schema. No database changes are made.
#[derive(Debug, Serialize)]
pub struct IndexAdvice {
    /// Candidates from repeated slow pool reads inside [`diagnose_reads`].
    pub suggestions: Vec<IndexSuggestion>,
    /// Declared indexes that may duplicate work.
    pub overlaps: Vec<OverlappingIndex>,
}

// Avoid proposing an index for just one arm of an OR or a relation predicate.
fn equalities(filters: &[FilterNode], names: &mut Vec<&'static str>) -> bool {
    filters.iter().all(|node| match node {
        FilterNode::All(children) => equalities(children, names),
        FilterNode::Cmp(c) if c.op == FilterOp::Eq => {
            if !names.contains(&c.field) {
                names.push(c.field);
            }
            names.len() <= 4
        }
        _ => false,
    })
}

impl Repo {
    pub(crate) fn observe_read<R: Resource>(&self, filters: &[FilterNode], elapsed: Duration) {
        if elapsed < SLOW || filters.is_empty() {
            return;
        }
        let mut fields = Vec::new();
        if !equalities(filters, &mut fields) || fields.is_empty() {
            return;
        }
        let Some(id) = R::rush_model_id() else { return };
        let schema = self.db().schema();
        let root = schema.app.model(id).as_root_unwrap();
        let mapped = schema.mapping.model(id);
        let table = schema.db.table(mapped.table);
        let resource = R::resource_schema();
        let mut columns = Vec::new();
        for name in &fields {
            // Skip private fields and exact numerics with special SQLite comparisons.
            if !resource
                .queryable_fields
                .iter()
                .any(|f| f.name == *name && f.field_type != crate::FieldType::Numeric)
            {
                return;
            }
            let Some(field) = root.field_by_name(name) else {
                return;
            };
            let Some(primitive) = mapped.fields[field.id.index].as_primitive() else {
                return;
            };
            columns.push(primitive.column);
        }
        // Equality conditions may appear in any order. A unique subset already
        // selects at most one row, even when the query checks extra fields.
        if table.indices.iter().any(|idx| {
            let n = idx.columns.len().min(columns.len());
            (n == columns.len() || idx.unique || idx.primary_key)
                && idx.columns[..n].iter().all(|c| columns.contains(&c.column))
        }) {
            return;
        }

        fields.sort_by_key(|name| root.field_by_name(name).map(|f| f.id.index));
        let key = (table.name.clone(), fields.clone());
        let mut reads = self.slow_reads.0.lock().unwrap_or_else(|e| e.into_inner());
        if reads.len() >= MAX_SHAPES && !reads.contains_key(&key) {
            return;
        }
        let suggestion = reads.entry(key).or_insert_with(|| IndexSuggestion {
            model: resource.name,
            table: table.name.clone(),
            attribute: if fields.len() == 1 {
                "#[index]".into()
            } else {
                format!("#[index({})]", fields.join(", "))
            },
            fields,
            slow_reads: 0,
            max_ms: 0,
        });
        suggestion.slow_reads += 1;
        suggestion.max_ms = suggestion.max_ms.max(elapsed.as_millis() as u64);
        if suggestion.slow_reads == MIN_READS {
            let hint = suggestion.clone();
            drop(reads);
            tracing::warn!(model=hint.model, fields=?hint.fields, attribute=hint.attribute, max_ms=hint.max_ms,
                "Repeated slow lookup. Check the query plan before adding this index.");
        }
    }

    /// Review slow reads and overlapping indexes in the registered models.
    /// This does not inspect additional indexes created by hand in SQL.
    pub fn index_advice(&self) -> IndexAdvice {
        let suggestions = self
            .slow_reads
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|s| s.slow_reads >= MIN_READS)
            .cloned()
            .collect();
        let mut overlaps = Vec::new();
        for table in &self.db().schema().db.tables {
            for (i, index) in table.indices.iter().enumerate() {
                if index.unique || index.primary_key {
                    continue;
                }
                let columns = index_column_names(table, index);
                if let Some(covered_by) = table
                    .indices
                    .iter()
                    .enumerate()
                    .filter(|(j, other)| {
                        other.columns.len() > columns.len()
                            || (other.columns.len() == columns.len()
                                && (*j < i || other.unique || other.primary_key))
                    })
                    .map(|(_, other)| index_column_names(table, other))
                    .find(|other| other.starts_with(&columns))
                {
                    overlaps.push(OverlappingIndex {
                        table: table.name.clone(),
                        columns,
                        covered_by,
                    });
                }
            }
        }
        IndexAdvice {
            suggestions,
            overlaps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_core::uuid::Uuid;

    #[derive(Clone, toasty::Model, Resource)]
    #[table = "example_reports"]
    #[index(venue, day)]
    struct Report {
        #[key]
        #[auto]
        id: Uuid,
        #[index]
        venue: String,
        day: i64,
        status: String,
        #[unique]
        code: String,
    }

    async fn repo() -> Repo {
        let repo = Repo::builder()
            .register::<Report>()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        repo.sync_schema().await.unwrap();
        repo
    }

    #[tokio::test]
    async fn repeated_slow_reads_keep_no_values_and_group_equalities_in_either_order() {
        let db = repo().await;
        let filter = Report::STATUS
            .eq("never retain this")
            .and(Report::DAY.eq(2))
            .into_node();
        for _ in 0..3 {
            db.observe_read::<Report>(std::slice::from_ref(&filter), Duration::from_millis(9));
        }
        for _ in 0..2 {
            db.observe_read::<Report>(std::slice::from_ref(&filter), SLOW);
        }
        assert!(db.index_advice().suggestions.is_empty());
        db.clone().observe_read::<Report>(
            &[
                Report::DAY.eq(8).into_node(),
                Report::STATUS.eq("open").into_node(),
            ],
            SLOW * 2,
        );
        let advice = db.index_advice();
        assert_eq!(advice.suggestions.len(), 1);
        let hint = &advice.suggestions[0];
        assert_eq!(hint.table, "example_reports");
        assert_eq!(hint.attribute, "#[index(day, status)]");
        assert_eq!((hint.slow_reads, hint.max_ms), (3, 20));
        assert!(
            !serde_json::to_string(&advice)
                .unwrap()
                .contains("never retain")
        );
        assert!(repo().await.index_advice().suggestions.is_empty());
    }

    #[tokio::test]
    async fn review_only_ordinary_prefixes_and_skip_covered_or_complex_queries() {
        let db = repo().await;
        for _ in 0..3 {
            for filter in [
                Report::VENUE.eq("A"),
                Report::DAY.eq(1).and(Report::VENUE.eq("A")),
                Report::CODE.eq("B").and(Report::STATUS.eq("open")),
                Report::ID.eq(Uuid::nil()),
                Report::DAY.gt(1),
                Report::STATUS.eq("open").or(Report::DAY.eq(1)),
                Report::DAY.eq(1),
            ] {
                db.observe_read::<Report>(&[filter.into_node()], SLOW);
            }
        }
        let advice = db.index_advice();
        assert_eq!(advice.overlaps.len(), 1);
        assert_eq!(advice.overlaps[0].columns, ["venue"]);
        assert_eq!(advice.overlaps[0].covered_by, ["venue", "day"]);
        assert_eq!(advice.suggestions.len(), 1);
        assert_eq!(advice.suggestions[0].fields, ["day"]);
        assert_eq!(advice.suggestions[0].attribute, "#[index]");
    }
}
