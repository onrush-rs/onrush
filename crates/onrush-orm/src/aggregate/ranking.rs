//! Rank visible parents in the database, including those without children.
//! Both query scopes come from Query::prepare, including soft-delete filters.
use super::*;
use crate::{FromValue, SortDir, decimal_text};

pub(crate) struct Spec {
    pub child: ModelId,
    pub children: Option<Vec<FilterNode>>,
    pub fk: &'static str,
    pub sum: Option<&'static str>,
}

pub(crate) struct Window {
    pub min: Option<Value>,
    pub max: Option<Value>,
    pub direction: SortDir,
    pub offset: usize,
    pub limit: usize,
}

impl Spec {
    pub async fn ids<R: Resource>(
        self,
        repo: &Repo,
        parents: &[FilterNode],
        page: Window,
    ) -> Result<Vec<R::Id>> {
        let parent = R::rush_model_id().ok_or_else(aggregate_unsupported::<R>)?;
        let mut conn = Conn::pool(repo).await?;
        let backend = conn.backend()?;
        let schema = conn.schema();
        let mut r = SqlRenderer::new(&schema.app, &schema.db, &schema.mapping, backend);
        let pk = r.column(parent, "id")?;
        let id = r.column_text(0, &pk)?;
        let table = r.table_name(parent)?;
        r.sql = format!("WITH __rush_parents AS (SELECT {id} AS pid FROM {table} AS t0");
        r.render_where(parent, parents)?;

        let table = r.table_name(self.child)?;
        let fk = r.column_text(0, &r.column(self.child, self.fk)?)?;
        let mut decimal = false;
        let aggregate = if let Some(name) = self.sum {
            let field = r.column(self.child, name)?;
            let col = r.column_text(0, &field)?;
            decimal = field.decimal_text;
            if decimal {
                let mut parts = decimal_text::key_exprs(&col)
                    .into_iter()
                    .enumerate()
                    .map(|(i, k)| format!("SUM({k}) AS s{i}"))
                    .collect::<Vec<_>>();
                parts.push(format!(
                    "SUM({}) AS bad",
                    decimal_text::malformed_expr(&col)
                ));
                parts.join(", ")
            } else {
                match field.kind() {
                    Some(ScalarKind::Decimal) => format!("SUM({col}) AS score"),
                    Some(ScalarKind::Int) => format!("CAST(SUM({col}) AS BIGINT) AS score"),
                    _ => return Err(Error::internal("ranking requires an integer or decimal")),
                }
            }
        } else {
            "COUNT(*) AS score".into()
        };
        write!(r.sql, "), __rush_groups AS (SELECT {fk} AS owner_key, {aggregate} FROM {table} AS t0 JOIN __rush_parents AS p ON p.pid = {fk}").unwrap();
        if let Some(filters) = self.children {
            r.render_where(self.child, &filters)?;
        } else {
            // An empty child scope leaves all parents visible with empty groups.
            r.sql.push_str(" WHERE FALSE");
        }
        write!(r.sql, " GROUP BY {fk})").unwrap();
        let (source, scores) = if decimal {
            normalize(&mut r.sql)
        } else {
            let score = if self.sum.is_none() {
                "COALESCE(g.score, 0)"
            } else {
                "g.score"
            };
            ("__rush_groups".to_owned(), vec![score.to_owned()])
        };
        if decimal {
            r.sql.push_str(", __rush_page AS (");
        }
        write!(r.sql, " SELECT p.pid FROM __rush_parents p LEFT JOIN {source} g ON g.owner_key = p.pid WHERE TRUE").unwrap();
        for (op, bound) in [(">=", page.min), ("<=", page.max)] {
            if let Some(bound) = bound {
                write!(r.sql, " AND ({}) {op} (", scores.join(", ")).unwrap();
                match bound {
                    Value::Int(n) => r.push_raw_param(SqlValue::I64(n)),
                    Value::Decimal(d) if decimal => {
                        for (i, n) in normalized_bound(&d).into_iter().enumerate() {
                            if i > 0 {
                                r.sql.push_str(", ");
                            }
                            r.push_raw_param(SqlValue::I64(n));
                        }
                    }
                    Value::Decimal(d) => r.push_raw_param(SqlValue::Decimal(d)),
                    _ => return Err(Error::internal("invalid ranking threshold")),
                }
                r.sql.push(')');
            }
        }
        let dir = if page.direction == SortDir::Desc {
            "DESC"
        } else {
            "ASC"
        };
        write!(r.sql, " ORDER BY ({} IS NULL) ASC", scores[0]).unwrap();
        for key in scores {
            write!(r.sql, ", {key} {dir}").unwrap();
        }
        r.sql.push_str(", p.pid ASC LIMIT ");
        r.push_raw_param(SqlValue::I64(i64::try_from(page.limit).unwrap_or(i64::MAX)));
        r.sql.push_str(" OFFSET ");
        r.push_raw_param(SqlValue::I64(
            i64::try_from(page.offset).unwrap_or(i64::MAX),
        ));
        if decimal {
            r.sql.push_str(") SELECT pid FROM __rush_page");
            // A malformed visible value invalidates even a page that excludes its group.
            r.sql.push_str(
                " UNION ALL SELECT NULL WHERE EXISTS (SELECT 1 FROM __rush_groups WHERE bad > 0)",
            );
        }
        let hints = match (backend, pk.uuid) {
            (SqlBackend::Sqlite, _) => vec![],
            (_, Some(storage)) => vec![storage.decode_hint()],
            _ => vec![SqlType::I64],
        };
        run_on(conn.exec(), r.sql, r.params, hints)
            .await?
            .into_iter()
            .map(|row| {
                let cell = first_field(row)?;
                if cell == SqlValue::Null {
                    return Err(Error::internal("invalid decimal in ranking"));
                }
                let value = if pk.uuid.is_some() {
                    Value::Uuid(Uuid::from_sql_scalar(&cell)?)
                } else {
                    Value::Int(i64::from_sql_scalar(&cell)?)
                };
                R::Id::from_value(&value)
            })
            .collect()
    }
}

// SQLite stores decimals as text. Carry each signed chunk into the one
// on its left. Euclidean remainders keep tuple comparisons exact for
// negative totals too. Materializing each step avoids expression expansion.
const BASE: i64 = 10_000_000_000;
fn normalize(sql: &mut String) -> (String, Vec<String>) {
    let last = decimal_text::CHUNKS - 1;
    let mut source = "__rush_groups".to_owned();
    for i in (1..=last).rev() {
        let prev = i - 1;
        let n = if i == last {
            format!("s{i}")
        } else {
            format!("v{i}")
        };
        let next = format!("__rush_carry{i}");
        write!(sql, ", {next} AS MATERIALIZED (SELECT *, s{prev} + ({n}/{BASE}) - ({n}%{BASE} < 0) AS v{prev}, (({n}%{BASE})+{BASE})%{BASE} AS d{i} FROM {source})").unwrap();
        source = next;
    }
    let mut keys = vec!["g.v0".to_owned()];
    keys.extend((1..=last).map(|i| format!("g.d{i}")));
    (source, keys)
}

fn normalized_bound(d: &Decimal) -> [i64; decimal_text::CHUNKS] {
    let mut keys = decimal_text::key_params(d);
    for i in (1..keys.len()).rev() {
        keys[i - 1] += keys[i].div_euclid(BASE);
        keys[i] = keys[i].rem_euclid(BASE);
    }
    keys
}
