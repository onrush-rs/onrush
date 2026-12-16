//! Read descendants without handing an unscoped query to application code.
use crate::{
    FieldRef, Filter, Query, Resource, ScopedTx, SortDir,
    parent::__ChildOf,
    query::{BulkScope, FilterNode},
};
use onrush_core::{Error, Result};

/// A read-only child query. Its parent and child scopes cannot be removed.
pub struct Across<'a, C: Resource>(Query<'a, C>);
impl<C: Resource> Across<'_, C> {
    pub fn filter(self, f: Filter<C>) -> Self {
        Self(self.0.filter(f))
    }
    pub fn order_by<T, W>(self, field: FieldRef<C, T, W>, dir: SortDir) -> Self {
        Self(self.0.order_by(field, dir))
    }
    pub fn limit(self, n: usize) -> Self {
        Self(self.0.limit(n))
    }
    pub async fn all(self) -> Result<Vec<C>> {
        self.0.all().await
    }
    pub async fn first(self) -> Result<Option<C>> {
        self.0.first().await
    }
    pub async fn count(self) -> Result<u64> {
        self.0.count().await
    }
}
impl ScopedTx<'_, '_, '_> {
    /// Read C across all readable P rows in this transaction's current scope.
    /// A SQL subquery applies the parent policy without materializing parent rows.
    pub async fn across<P: Resource, C: Resource + __ChildOf<P>>(
        &mut self,
    ) -> Result<Across<'_, C>> {
        let actor = self.actor();
        crate::repo::sign_in_gate::<C>(&actor)?;
        let link = C::RUSH_PARENT
            .filter(|link| (link.parent_type)() == std::any::TypeId::of::<P>())
            .ok_or_else(|| Error::internal("Mismatched parent scope."))?;
        let scope = if C::rush_actor_aware() {
            crate::policy::read_scope::<C>(&actor)?
        } else {
            if !actor.is_system() {
                crate::parent::trusted_gate::<C>("reading across parents")?
            }
            None
        };
        let parents = match self.query::<P>()?.parent_filters()? {
            Some(filters) => FilterNode::Parent(crate::query::ParentScope {
                model: P::rush_model_id().ok_or_else(|| Error::internal("Unknown parent model"))?,
                field: link.field,
                decimal: filters.iter().any(P::rush_decimal_filter),
                filters,
                expr: C::parent_filter,
            }),
            None => FilterNode::InList {
                field: link.field,
                values: Vec::new(),
                not: false,
            },
        };
        let seed = match scope {
            Some(rule) => FilterNode::All(vec![parents, rule]),
            None => parents,
        };
        Query::seeded(
            crate::query::Target::Tx(self.txr()),
            seed,
            (BulkScope::Plain, BulkScope::Plain),
        )
        .map(Across)
    }
}
