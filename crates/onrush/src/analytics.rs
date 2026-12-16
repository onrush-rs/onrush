//! Embedded DuckDB for app-defined queries over a viewer's dataset.
use crate::data::{Dataset, Kind, MAX_ROWS};
use duckdb::{Config, Connection, params_from_iter};
use onrush_core::{Decimal, Error, Result};
use serde_json::Value;
use tokio::sync::Semaphore;

// The worker holds its permit even if the request disconnects.
static ENGINES: Semaphore = Semaphore::const_new(2);

/// Query the in-memory table `dataset` with a trusted SELECT from app code.
/// Apply permissions before building the input. Never accept caller SQL.
/// The output is another dataset. Text preserves exact numbers and SQL NULL
/// stays distinct from an empty string. Give computed columns explicit aliases.
pub async fn query(data: &Dataset, sql: &'static str) -> Result<Dataset> {
    let permit = ENGINES.acquire().await.map_err(Error::internal)?;
    let columns = data.columns().to_vec();
    let rows = data.rows().to_vec();
    let title = data.title.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let db = open().map_err(Error::internal)?;
        let mut definitions = Vec::new();
        for (i, column) in columns.iter().enumerate() {
            let ty = match column.kind {
                Kind::Text => "VARCHAR".to_owned(),
                Kind::Int => "BIGINT".to_owned(),
                Kind::Float => "DOUBLE".to_owned(),
                Kind::Bool => "BOOLEAN".to_owned(),
                Kind::Uuid => "UUID".to_owned(),
                Kind::Decimal => {
                    let mut scale = 0;
                    for text in rows.iter().filter_map(|row| row[i].as_str()) {
                        let amount = Decimal::from_str_exact(text).map_err(Error::internal)?;
                        scale = scale.max(amount.scale());
                    }
                    format!("DECIMAL(38,{scale})")
                }
                _ => return Err(Error::internal("unsupported DuckDB column type")),
            };
            // Only identifiers enter the DDL. Double each embedded quote.
            let name = column.name.replace('"', "\"\"");
            definitions.push(format!("\"{name}\" {ty}"));
        }
        db.execute_batch(&format!("CREATE TABLE dataset({})", definitions.join(",")))
            .map_err(Error::internal)?;
        let params = vec!["?"; columns.len()].join(",");
        let mut insert = db
            .prepare(&format!("INSERT INTO dataset VALUES ({params})"))
            .map_err(Error::internal)?;
        for row in rows {
            let values = row.into_iter().map(|value| match value {
                Value::Null => None,
                Value::String(s) => Some(s),
                other => Some(other.to_string()),
            });
            insert
                .execute(params_from_iter(values))
                .map_err(|_| Error::internal("cannot represent dataset row in DuckDB"))?;
        }
        // Format before conversion to Arrow to preserve HUGEINT and decimal scale.
        let sql = sql.trim().trim_end_matches(';');
        let mut stmt = db
            .prepare(&format!(
                "SELECT COLUMNS(*)::VARCHAR FROM ({sql}\n) limited_result LIMIT {}",
                MAX_ROWS + 1
            ))
            .map_err(Error::internal)?;
        let mut result = stmt.query([]).map_err(Error::internal)?;
        let names = result.as_ref().unwrap().column_names();
        let mut output = Dataset::new(title, names.iter().map(|n| (n.as_str(), Kind::Text)))?;
        while let Some(row) = result.next().map_err(Error::internal)? {
            let cells = (0..names.len())
                .map(|i| row.get::<_, Option<String>>(i).map(onrush_orm::Value::from))
                .collect::<duckdb::Result<Vec<_>>>()
                .map_err(Error::internal)?;
            output.push(cells)?;
        }
        Ok(output)
    })
    .await
    .map_err(Error::internal)?
}

fn open() -> duckdb::Result<Connection> {
    let config = Config::default()
        .enable_external_access(false)?
        .enable_autoload_extension(false)?
        .threads(1)?
        .max_memory("128MB")?
        .with("lock_configuration", "true")?;
    Connection::open_in_memory_with_flags(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_orm::Value as Cell;

    #[tokio::test]
    async fn exact_windows_quoted_names_and_bound_values() -> Result<()> {
        let key = "a'); DELETE FROM dataset; --";
        let mut data = Dataset::new(
            "Readings",
            [
                ("sensor\"name", Kind::Text),
                ("select", Kind::Decimal),
                ("online", Kind::Bool),
                ("ratio", Kind::Float),
                ("id", Kind::Uuid),
            ],
        )?;
        let id = onrush_core::uuid::Uuid::nil();
        data.push([
            key.into(),
            Decimal::new(9007199254740993, 2).into(),
            true.into(),
            0.125.into(),
            id.into(),
        ])?;
        data.push([
            "b".into(),
            Decimal::new(-2, 2).into(),
            false.into(),
            Cell::Null,
            Cell::Null,
        ])?;
        data.push([const { Cell::Null }; 5])?;
        let result = query(
            &data,
            r#"SELECT "sensor""name" AS name, "select", sum("select") OVER () AS net,
            online, ratio * 2 AS scaled, id FROM dataset ORDER BY "select" DESC NULLS LAST;"#,
        )
        .await?;
        assert_eq!(result.columns()[0].name, "name");
        assert_eq!(
            result.rows()[0],
            [
                key,
                "90071992547409.93",
                "90071992547409.91",
                "true",
                "0.25",
                &id.to_string()
            ]
        );
        assert_eq!(result.rows()[2][..2], [Value::Null, Value::Null]);
        assert!(result.table().contains("90071992547409.91"));
        Ok(())
    }

    #[tokio::test]
    async fn scale_is_local_to_each_column_and_overflow_fails() -> Result<()> {
        let mut data = Dataset::new(
            "Precision",
            [("large", Kind::Decimal), ("tiny", Kind::Decimal)],
        )?;
        let tiny = Decimal::new(1, 28);
        data.push([Decimal::MAX.into(), tiny.into()])?;
        let result = query(&data, "SELECT * FROM dataset").await?;
        assert_eq!(
            result.rows()[0],
            [Decimal::MAX.to_string(), tiny.to_string()]
        );
        // These values cannot share a DECIMAL(38, 28) column.
        data.push([tiny.into(), tiny.into()])?;
        assert!(query(&data, "SELECT * FROM dataset").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn empty_schema_limits_and_external_access() -> Result<()> {
        let data = Dataset::new("Empty", [("n", Kind::Int)])?;
        let empty = query(&data, "SELECT n + 1 AS next_n FROM dataset").await?;
        assert!(empty.rows().is_empty());
        assert_eq!(empty.columns()[0].name, "next_n");
        assert!(query(&data, "SELECT * FROM range(1001)").await.is_err());
        assert!(
            query(
                &data,
                "SELECT * FROM read_csv('Cargo.toml', header=false, delim='|')"
            )
            .await
            .is_err()
        );
        let result = query(
            &data,
            "SELECT current_setting('enable_external_access') AS access",
        )
        .await?;
        assert_eq!(result.rows()[0][0], "false");
        Ok(())
    }
}
