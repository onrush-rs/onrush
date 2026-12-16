//! Infer a picker only when a line names both ends of a single direct
//! relationship, such as a supplier and a product belonging to that supplier.
use super::*;
use onrush_orm::{
    Choice, FieldSpec, FieldType, FilterNode, FilterOp, FilterSpec, RelKind, choice_source,
};

type Catalog = &'static [(&'static str, &'static [&'static str])];

#[derive(Clone, Copy)]
enum Source {
    Catalog(Catalog),
    Database {
        target: &'static str,
        field: &'static FieldSpec,
        column: &'static str,
        kind: FieldType,
    },
}
#[derive(Clone, Copy)]
pub(super) struct Picker {
    driver: &'static str,
    dependent: &'static str,
    source: Source,
}
fn option(text: &str) -> Choice {
    Choice {
        value: text.into(),
        label: text.into(),
    }
}

impl Picker {
    pub(super) fn catalog(driver: &'static str, dependent: &'static str, items: Catalog) -> Self {
        Self {
            driver,
            dependent,
            source: Source::Catalog(items),
        }
    }

    fn infer<C: Resource>(actor: &Actor) -> Vec<Self> {
        let schema = C::resource_schema();
        let refs = schema
            .relationships
            .iter()
            .filter(|r| r.kind == RelKind::BelongsTo)
            .filter_map(|rel| {
                let fk = rel.foreign_key?;
                let spec = schema.fields.iter().find(|f| f.name == fk)?;
                ((choice_source(rel.target)?.has_label)()
                    && schema.can_read(fk, actor)
                    && !schema.is_hidden_in(fk, DisplayPage::Form)
                    && !spec.constraints.contains(&Constraint::ReadOnly))
                .then_some((rel.target, spec))
            })
            .collect::<Vec<_>>();
        let mut pickers = Vec::new();
        for &(target, field) in &refs {
            let Some(source) = choice_source(target) else {
                continue;
            };
            let child = (source.schema)();
            let matches = child
                .relationships
                .iter()
                .filter(|r| r.kind == RelKind::BelongsTo)
                .filter_map(|r| Some((r.target, r.foreign_key?)))
                .flat_map(|(name, column)| {
                    refs.iter()
                        .filter(move |(t, f)| *t == name && f.name != field.name)
                        .map(move |(_, f)| (*f, column))
                })
                .collect::<Vec<_>>();
            let [(driver, column)] = matches.as_slice() else {
                continue;
            };
            if !child.can_read(column, actor)
                || !child.queryable_fields.iter().any(|f| f.name == *column)
            {
                continue;
            }
            pickers.push(Self {
                driver: driver.name,
                dependent: field.name,
                source: Source::Database {
                    target,
                    field,
                    column,
                    kind: driver.field_type,
                },
            });
        }
        pickers
    }
}

// Recheck a retained ID with the same restriction as the search. Looking
// up the ID by label alone could retain an item from a different supplier.
fn equals(field: &'static str, kind: FieldType, raw: &str) -> Option<FilterNode> {
    let value = match kind {
        FieldType::Integer => onrush_orm::Value::Int(raw.parse().ok()?),
        FieldType::Uuid => onrush_orm::Value::Uuid(raw.parse().ok()?),
        _ => return None,
    };
    Some(FilterNode::Cmp(FilterSpec {
        field,
        op: FilterOp::Eq,
        value,
    }))
}

type Reference = (&'static str, &'static FieldSpec);
type CacheKey = (&'static str, String);

pub(super) struct PickerCache {
    base: Choices,
    pickers: Vec<Picker>,
    drivers: BTreeMap<&'static str, Reference>,
    loaded: BTreeMap<CacheKey, Option<Vec<Choice>>>,
    // A common search term needs one page across all rows. Keep off-page
    // selections separate so they never become options in another row.
    pages: BTreeMap<(CacheKey, String), Vec<Choice>>,
    retained: BTreeMap<(CacheKey, String), Vec<Choice>>,
}

impl PickerCache {
    pub(super) async fn new<C: Resource>(conn: &Conn, catalog: Option<Picker>) -> Result<Self> {
        let actor = conn.actor().await;
        let pickers = catalog.map_or_else(|| Picker::infer::<C>(&actor), |p| vec![p]);
        let skip = pickers.iter().map(|p| p.dependent).collect::<Vec<_>>();
        let mut base = conn.choices_except::<C>(None, None, &skip).await?;
        if let Some(picker) = catalog
            && let Source::Catalog(items) = picker.source
        {
            base.by_field.insert(
                picker.driver,
                items.iter().map(|(s, _)| option(s)).collect(),
            );
        }
        let schema = C::resource_schema();
        let mut drivers = BTreeMap::new();
        for picker in &pickers {
            if base.get(picker.driver).is_none()
                && let Some(rel) = schema
                    .relationships
                    .iter()
                    .find(|r| r.kind == RelKind::BelongsTo && r.foreign_key == Some(picker.driver))
                && let Some(field) = schema.fields.iter().find(|f| f.name == picker.driver)
            {
                drivers.insert(picker.driver, (rel.target, field));
            }
        }
        let loaded = drivers
            .keys()
            .map(|name| ((*name, String::new()), None))
            .collect();
        Ok(Self {
            base,
            pickers,
            drivers,
            loaded,
            pages: BTreeMap::new(),
            retained: BTreeMap::new(),
        })
    }
    pub(super) fn drivers(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.pickers.iter().map(|p| p.driver)
    }
    async fn options(
        &mut self,
        conn: &Conn,
        row: &Input,
        reference: Reference,
        parent: Option<(&'static str, FieldType, &str)>,
    ) -> Result<(Vec<Choice>, bool)> {
        let (target, field) = reference;
        let key = (field.name, parent.map_or("", |p| p.2).to_owned());
        let filter = match parent {
            Some((column, kind, value)) => Some(
                equals(column, kind, value)
                    .ok_or_else(|| Error::bad_request("Invalid reference"))?,
            ),
            None => None,
        };
        let load = |search, filter| {
            choices::filtered_options(
                conn,
                target,
                field.field_type,
                field.choices,
                search,
                filter,
            )
        };
        if let std::collections::btree_map::Entry::Vacant(slot) = self.loaded.entry(key.clone()) {
            slot.insert(load(None, filter.clone()).await?);
        }
        if let Some(rows) = &self.loaded[&key] {
            return Ok((rows.clone(), false));
        }
        let term = row
            .fields
            .single(&format!("_rush_find_{}", field.name))?
            .unwrap_or_default();
        let selected = row.get(field.name).unwrap_or_default();
        let page_key = (key.clone(), term.to_owned());
        if let std::collections::btree_map::Entry::Vacant(slot) = self.pages.entry(page_key.clone())
        {
            let Some(page) = load(Some(term), filter.clone()).await? else {
                return Ok((Vec::new(), false));
            };
            slot.insert(page);
        }
        let mut rows = self.pages[&page_key].clone();
        if !rows.iter().any(|o| o.value == selected)
            && let Some(id) = equals("id", field.field_type, &selected)
        {
            let lookup = (key, selected);
            if let std::collections::btree_map::Entry::Vacant(slot) =
                self.retained.entry(lookup.clone())
            {
                let exact = FilterNode::All(filter.into_iter().chain([id]).collect());
                slot.insert(load(None, Some(exact)).await?.unwrap_or_default());
            }
            rows.extend_from_slice(&self.retained[&lookup]);
        }
        Ok((rows, true))
    }

    pub(super) async fn for_row(
        &mut self,
        conn: &Conn,
        row: &Input,
    ) -> Result<(Choices, Vec<&'static str>)> {
        let mut choices = self.base.clone();
        let mut searchable = Vec::new();
        for (name, reference) in self.drivers.clone() {
            let (options, large) = self.options(conn, row, reference, None).await?;
            if large {
                searchable.push(name);
            }
            choices.by_field.insert(name, options);
        }
        for picker in self.pickers.clone() {
            let value = row.get(picker.driver).unwrap_or_default();
            let mut rows = Vec::new();
            if choices
                .get(picker.driver)
                .is_some_and(|options| options.iter().any(|o| o.value == value))
            {
                match picker.source {
                    Source::Catalog(items) => {
                        if let Some((_, list)) = items.iter().find(|(group, _)| *group == value) {
                            rows.extend(list.iter().map(|s| option(s)));
                        }
                    }
                    Source::Database {
                        target,
                        field,
                        column,
                        kind,
                    } => {
                        let (options, large) = self
                            .options(conn, row, (target, field), Some((column, kind, &value)))
                            .await?;
                        if large {
                            searchable.push(field.name);
                        }
                        rows = options;
                    }
                }
            }
            choices.by_field.insert(picker.dependent, rows);
        }
        Ok((choices, searchable))
    }
    pub(super) async fn validate(
        &mut self,
        conn: &Conn,
        row: &Input,
        errors: &mut ValidationErrors,
    ) -> Result<()> {
        if self.pickers.is_empty() {
            return Ok(());
        }
        let (options, _) = self.for_row(conn, row).await?;
        for picker in &self.pickers {
            for name in [picker.driver, picker.dependent] {
                let Some(value) = row.fields.single(name)? else {
                    errors.add(name, conn.t("editor_choice"));
                    continue;
                };
                if !value.is_empty()
                    && !options
                        .get(name)
                        .is_some_and(|list| list.iter().any(|opt| opt.value == value))
                {
                    errors.add(
                        name,
                        if matches!(picker.source, Source::Catalog(_)) {
                            conn.t("editor_item")
                        } else {
                            conn.t("editor_choice")
                        },
                    );
                }
            }
        }
        Ok(())
    }
}
