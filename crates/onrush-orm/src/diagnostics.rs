//! Count repeated ORM reads inside one request. Never retain bind values.
use std::cell::RefCell;
use std::collections::BTreeMap;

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

pub(crate) fn record<R: crate::Resource>(operation: &'static str, filters: &[crate::FilterNode]) {
    let _ = READS.try_with(|counts| {
        let column = filters.iter().rev().find_map(|f| match f {
            crate::FilterNode::Cmp(spec) => Some(spec.field),
            crate::FilterNode::InList { field, .. } => Some(*field),
            _ => None,
        });
        *counts
            .borrow_mut()
            .entry((R::resource_schema().name, operation, column))
            .or_default() += 1;
    });
}
