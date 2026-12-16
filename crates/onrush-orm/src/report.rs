//! An actor-scoped report with one dimension, row count and exact sum.
//! Always run it as the intended viewer, including in an export or MCP tool.
use crate::{
    ActorRepo, FieldRef, Filter, FilterNode, GroupKey, Query, Resource, SortDir, SummableField,
};
use onrush_core::{Actor, Error, Result};

/// Refuse overly broad reports instead of showing an incomplete total.
pub const MAX_GROUPS: usize = 1000;

/// One group. Count includes nulls. A missing total means all amounts are null.
#[derive(Debug, serde::Serialize, PartialEq)]
pub struct Group<K, V> {
    pub key: K,
    pub count: u64,
    pub total: Option<V>,
}

/// Grouping and optional filters for one resource.
#[must_use]
pub struct ReportQuery<'a, R: Resource, K> {
    query: Query<'a, R>,
    actor: Actor,
    key: K,
    order: Option<SortDir>,
}

fn check<R: Resource>(actor: &Actor, field: &str) -> Result<()> {
    if R::resource_schema().readable_field(field, actor).is_some() {
        Ok(())
    } else {
        Err(Error::forbidden("field is not visible"))
    }
}

impl<R: Resource> Filter<R> {
    /// Check all direct fields in a user-facing filter. Relation predicates
    /// need their own scope and cannot be used in a dataset or report.
    pub fn check_readable(&self, actor: &Actor) -> Result<()> {
        check_filter::<R>(actor, self.node())
    }
}

// Check only the filters supplied to the report. An internal policy may
// legitimately narrow the rows by a field the viewer cannot read.
fn check_filter<R: Resource>(actor: &Actor, node: &FilterNode) -> Result<()> {
    match node {
        FilterNode::Cmp(spec) => check::<R>(actor, spec.field),
        FilterNode::Null { field, .. } | FilterNode::InList { field, .. } => {
            check::<R>(actor, field)
        }
        FilterNode::All(parts) | FilterNode::Any(parts) => {
            parts.iter().try_for_each(|n| check_filter::<R>(actor, n))
        }
        FilterNode::Parent(_) | FilterNode::Rel { .. } => {
            Err(Error::bad_request("filters must use direct fields"))
        }
    }
}

impl<'a> ActorRepo<'a> {
    /// Start a report with a field or a local day as its key.
    pub fn report<R: Resource, K: GroupKey<R>>(&self, key: K) -> Result<ReportQuery<'a, R, K>> {
        let query = self.query::<R>()?;
        let actor = self.actor();
        check::<R>(&actor, key.group_spec().column())?;
        Ok(ReportQuery {
            query,
            actor,
            key,
            order: None,
        })
    }
}

impl<R: Resource, K: GroupKey<R>> ReportQuery<'_, R, K> {
    /// Restrict rows before aggregation. Hidden filter fields are refused.
    pub fn filter(mut self, filter: Filter<R>) -> Result<Self> {
        filter.check_readable(&self.actor)?;
        self.query = self.query.filter(filter);
        Ok(self)
    }

    /// Sort the bounded result by total. Equal totals keep key order, nulls last.
    pub fn order_by_total(mut self, direction: SortDir) -> Self {
        self.order = Some(direction);
        self
    }

    /// Count all matching rows and sum an integer or Decimal column in one query.
    pub async fn sum<T: SummableField, W>(
        self,
        field: FieldRef<R, T, W>,
    ) -> Result<Vec<Group<K::Key, T::Sum>>>
    where
        T::Sum: Ord,
    {
        check::<R>(&self.actor, field.name())?;
        let mut groups = self.query.report_sum(self.key, field).await?;
        if let Some(dir) = self.order {
            groups.sort_by(|a, b| match (&a.total, &b.total) {
                (Some(a), Some(b)) if dir == SortDir::Desc => b.cmp(a),
                (Some(a), Some(b)) => a.cmp(b),
                _ => a.total.is_none().cmp(&b.total.is_none()),
            });
        }
        Ok(groups)
    }
}
