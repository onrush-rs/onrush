//! Database foreign keys for every `#[belongs_to]`.
//!
//! Toasty writes no `FOREIGN KEY` clause, so onrush adds one for each `belongs_to` of a
//! registered model: inline in `CREATE TABLE` (`sync_schema`, `rush db baseline`), and as an
//! `ALTER TABLE … ADD CONSTRAINT` on PostgreSQL (`rush db diff`, a cycle). The rule for
//! `ON DELETE` follows the cascade of onrush (see `docs/design/0021-foreign-key-constraints.md`):
//!
//! - A required column gets `NO ACTION`. onrush deletes the children first, so a delete
//!   that leaves a child behind is an error instead of an orphan.
//! - A nullable column gets `SET NULL`. This is the detach that onrush already performs.
//!
//! This module only plans SQL. It reads the compiled schema of a [`toasty::Db`].

use std::collections::{BTreeMap, BTreeSet};

use toasty::schema::app::{FieldTy, Model};
use toasty::schema::{db, mapping};

use crate::repo::SqlBackend;

/// One declared foreign key: `table (columns)` references `parent (parent_columns)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForeignKey {
    /// The table that holds the foreign key columns.
    pub(crate) table: String,
    /// The foreign key columns, in declaration order.
    pub(crate) columns: Vec<String>,
    /// The referenced table (equal to `table` for a self reference).
    pub(crate) parent: String,
    /// The referenced columns, pairwise with `columns`.
    pub(crate) parent_columns: Vec<String>,
    /// Whether the foreign key columns allow NULL. A nullable key detaches on delete.
    pub(crate) nullable: bool,
}

impl ForeignKey {
    /// The constraint name: the PostgreSQL default, so a hand-made constraint of the
    /// same shape has the same name.
    pub(crate) fn name(&self) -> String {
        format!("{}_{}_fkey", self.table, self.columns.join("_"))
    }

    /// `ON DELETE SET NULL` for a nullable key, `ON DELETE NO ACTION` otherwise.
    pub(crate) fn on_delete(&self) -> &'static str {
        if self.nullable {
            "SET NULL"
        } else {
            "NO ACTION"
        }
    }

    /// The `CONSTRAINT … FOREIGN KEY … REFERENCES …` clause. It is valid inside a
    /// `CREATE TABLE` and after `ALTER TABLE … ADD`.
    pub(crate) fn clause(&self) -> String {
        self.clause_with(&self.name(), self.on_delete())
    }

    /// [`Self::clause`] with another constraint name and `ON DELETE` action: the key as the
    /// database has it, when that differs from the model.
    pub(crate) fn clause_with(&self, name: &str, on_delete: &str) -> String {
        format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}) ON DELETE {}",
            quote(name),
            quote_list(&self.columns),
            quote(&self.parent),
            quote_list(&self.parent_columns),
            on_delete
        )
    }

    /// The `REFERENCES … ON DELETE SET NULL` clause of an `ALTER TABLE … ADD COLUMN`, for a
    /// nullable key of one column. SQLite accepts a key in `ADD COLUMN` only when the new
    /// column is nullable with no default. `None` for any other key.
    pub(crate) fn add_column_clause(&self) -> Option<String> {
        if self.nullable {
            self.add_column_clause_for_nullable_column()
        } else {
            None
        }
    }

    /// The `REFERENCES …` clause for a column that the plan adds as nullable although the model
    /// says NOT NULL (a uuid owner: the next diff tightens it). The clause keeps the `ON DELETE`
    /// action of the model, so the later `SET NOT NULL` needs no change of the key.
    pub(crate) fn add_column_clause_for_nullable_column(&self) -> Option<String> {
        (self.columns.len() == 1 && self.parent_columns.len() == 1).then(|| {
            format!(
                "REFERENCES {} ({}) ON DELETE {}",
                quote(&self.parent),
                quote(&self.parent_columns[0]),
                self.on_delete()
            )
        })
    }

    /// The PostgreSQL statement that adds the constraint to an existing table. It is
    /// `NOT VALID`, so the lock stays short; [`Self::validate_sql`] checks the old rows.
    pub(crate) fn add_sql(&self) -> String {
        format!(
            "ALTER TABLE {} ADD {} NOT VALID",
            quote(&self.table),
            self.clause()
        )
    }

    /// The statement that checks the rows that existed before [`Self::add_sql`].
    pub(crate) fn validate_sql(&self) -> String {
        format!(
            "ALTER TABLE {} VALIDATE CONSTRAINT {}",
            quote(&self.table),
            quote(&self.name())
        )
    }

    /// The statement that adds the constraint to a table that has no rows to check
    /// (the table is created in the same plan).
    pub(crate) fn add_valid_sql(&self) -> String {
        format!("ALTER TABLE {} ADD {}", quote(&self.table), self.clause())
    }

    /// Whether `live` has the `ON DELETE` action of this key. A key whose action the catalog
    /// did not tell passes.
    pub(crate) fn action_matches(&self, live: &LiveForeignKey) -> bool {
        live.on_delete
            .as_deref()
            .is_none_or(|action| action == self.on_delete())
    }

    /// The PostgreSQL statement that drops the live constraint `live`, which this key replaces.
    pub(crate) fn drop_sql(&self, live: &LiveForeignKey) -> String {
        format!(
            "ALTER TABLE {} DROP CONSTRAINT {}",
            quote(&self.table),
            quote(live.name.as_deref().unwrap_or(&self.name()))
        )
    }

    /// Whether `live` is this key (same columns and parent), whatever its name.
    pub(crate) fn matches(&self, live: &LiveForeignKey) -> bool {
        // SQLite reports no parent column when the key names none (the parent's primary key).
        live.columns == self.columns
            && live.parent == self.parent
            && (live.parent_columns.is_empty() || live.parent_columns == self.parent_columns)
    }
}

/// One foreign key of the live database, as the catalog probe reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveForeignKey {
    /// The constraint name. PostgreSQL only: SQLite keeps no name for a key.
    pub(crate) name: Option<String>,
    pub(crate) columns: Vec<String>,
    pub(crate) parent: String,
    pub(crate) parent_columns: Vec<String>,
    /// The `ON DELETE` action in upper case (`NO ACTION`, `SET NULL`, `CASCADE`, …), when the
    /// catalog tells.
    pub(crate) on_delete: Option<String>,
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_list(names: &[String]) -> String {
    names
        .iter()
        .map(|n| quote(n))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every foreign key that the registered models declare through a `belongs_to`.
/// A key that does not reference the primary key or a unique index of its parent
/// is skipped, because the database would refuse the constraint.
pub(crate) fn declared(db: &toasty::Db) -> Vec<ForeignKey> {
    let schema = db.schema();
    let column = |field: toasty::schema::app::FieldId| {
        schema
            .mapping
            .models
            .get(&field.model)
            .and_then(|m| m.fields.get(field.index))
            .and_then(mapping::Field::as_primitive)
            .map(|p| schema.db.column(p.column))
    };
    let mut keys: Vec<ForeignKey> = Vec::new();
    for model in schema.app.models() {
        let Model::Root(root) = model else { continue };
        for field in &root.fields {
            let FieldTy::BelongsTo(belongs_to) = &field.ty else {
                continue;
            };
            if belongs_to.foreign_key.fields.is_empty() {
                continue;
            }
            // A required `has_one` pair: Toasty creates the pair in one builder call and
            // inserts the child first, so no immediate constraint can hold it.
            if let Some(pair) = belongs_to.pair
                && let FieldTy::Has(has) = &schema.app.field(pair).ty
                && has.cardinality.is_one()
                && !schema.app.field(pair).nullable
            {
                tracing::debug!(
                    field = ?field.name.app,
                    "a belongs_to paired with a required has_one gets no FOREIGN KEY"
                );
                continue;
            }
            let mut pairs = Vec::new();
            for pair in &belongs_to.foreign_key.fields {
                let (Some(source), Some(target)) = (column(pair.source), column(pair.target))
                else {
                    pairs.clear();
                    break;
                };
                pairs.push((source, target));
            }
            let Some((first_source, first_target)) = pairs.first().copied() else {
                continue;
            };
            let table = schema.db.table(first_source.id.table);
            let parent = schema.db.table(first_target.id.table);
            let parent_columns: Vec<String> = pairs.iter().map(|(_, t)| t.name.clone()).collect();
            if !references_a_key(parent, &parent_columns) {
                tracing::debug!(
                    table = %table.name,
                    parent = %parent.name,
                    "a belongs_to references no key of its parent; no FOREIGN KEY is declared"
                );
                continue;
            }
            let key = ForeignKey {
                table: table.name.clone(),
                columns: pairs.iter().map(|(s, _)| s.name.clone()).collect(),
                parent: parent.name.clone(),
                parent_columns,
                nullable: pairs.iter().any(|(s, _)| s.nullable),
            };
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    keys
}

/// Whether `columns` are exactly the primary key or a unique index of `table`.
fn references_a_key(table: &db::Table, columns: &[String]) -> bool {
    let names = |index: &db::Index| -> Vec<String> {
        index
            .columns
            .iter()
            .map(|c| {
                table
                    .columns
                    .iter()
                    .find(|col| col.id == c.column)
                    .map_or_else(String::new, |col| col.name.clone())
            })
            .collect()
    };
    table
        .indices
        .iter()
        .filter(|i| i.primary_key || i.unique)
        .any(|i| {
            let mut have = names(i);
            let mut want = columns.to_vec();
            have.sort();
            want.sort();
            have == want
        })
}

/// The tables in creation order: a parent before its children. A self reference needs no
/// order. In a cycle, the order is the first one the walk finds; [`Placement`] decides
/// which keys of a cycle wait for an `ALTER TABLE`.
pub(crate) fn creation_order(tables: &[&db::Table], keys: &[ForeignKey]) -> Vec<String> {
    let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    let mut order: Vec<String> = Vec::new();
    let mut state: BTreeMap<&str, u8> = BTreeMap::new(); // 1 = on the walk, 2 = done
    fn visit<'a>(
        name: &'a str,
        names: &[&'a str],
        keys: &'a [ForeignKey],
        state: &mut BTreeMap<&'a str, u8>,
        order: &mut Vec<String>,
    ) {
        if state.contains_key(name) {
            return;
        }
        state.insert(name, 1);
        for key in keys.iter().filter(|k| k.table == name && k.parent != name) {
            if names.contains(&key.parent.as_str()) {
                visit(&key.parent, names, keys, state, order);
            }
        }
        state.insert(name, 2);
        order.push(name.to_string());
    }
    for name in &names {
        visit(name, &names, keys, &mut state, &mut order);
    }
    order
}

/// Where each foreign key of a plan goes.
pub(crate) struct Placement {
    /// Per table: the keys that go inside its `CREATE TABLE`.
    pub(crate) inline: BTreeMap<String, Vec<ForeignKey>>,
    /// Per table: the keys that an `ALTER TABLE` adds right after that table is created.
    /// The table is the later one of the pair, so both tables exist.
    pub(crate) after: BTreeMap<String, Vec<ForeignKey>>,
}

/// Place the keys of every table in `created` (in the order given) on `backend`.
/// `existing` holds the tables that the database has already.
///
/// SQLite takes every key inline: it does not look at the parent when a table is created.
/// PostgreSQL takes a key inline when the parent exists or is the table itself. Otherwise
/// the key waits for the creation of its parent.
pub(crate) fn place(
    backend: SqlBackend,
    created: &[String],
    existing: &BTreeSet<String>,
    keys: &[ForeignKey],
) -> Placement {
    let position: BTreeMap<&str, usize> = created
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    let mut placement = Placement {
        inline: BTreeMap::new(),
        after: BTreeMap::new(),
    };
    for key in keys {
        let Some(&at) = position.get(key.table.as_str()) else {
            continue;
        };
        let parent_ready = key.parent == key.table
            || existing.contains(&key.parent)
            || position.get(key.parent.as_str()).is_some_and(|&p| p < at);
        if backend == SqlBackend::Sqlite || parent_ready {
            placement
                .inline
                .entry(key.table.clone())
                .or_default()
                .push(key.clone());
        } else {
            placement
                .after
                .entry(key.parent.clone())
                .or_default()
                .push(key.clone());
        }
    }
    placement
}

/// Put `keys` inside the first statement of `statements`, the `CREATE TABLE`.
/// The statement ends with the `)` of the column list, and the clauses go before it.
pub(crate) fn inline_into_create(statements: &mut [String], keys: &[ForeignKey]) {
    if keys.is_empty() {
        return;
    }
    let Some(create) = statements
        .first_mut()
        .filter(|s| s.starts_with("CREATE TABLE"))
    else {
        return;
    };
    // On PostgreSQL one string can hold the `CREATE TABLE` and the index statements after it.
    let (table, rest) = match create.split_once(';') {
        Some((table, rest)) => (table.to_string(), Some(rest.to_string())),
        None => (create.clone(), None),
    };
    let table = table.trim_end().to_string();
    let Some(body) = table.strip_suffix(')') else {
        return;
    };
    let mut text = body.trim_end().to_string();
    for key in keys {
        text.push_str(", ");
        text.push_str(&key.clause());
    }
    text.push(')');
    if let Some(rest) = rest {
        text.push(';');
        text.push_str(&rest);
    }
    *create = text;
}
