//! Read the catalog, never the application's rows. Imported resources start
//! without routes and with private scalar fields until someone reviews them.
use crate::{inflect, sqlite, wiring, write_files};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
type Result<T> = std::result::Result<T, String>;

struct Column {
    name: String,
    ty: String,
    nullable: bool,
    primary: bool,
}

/// Each row describes one part of an ordinary index or a single-column FK.
/// Keep names separate so punctuation in an identifier cannot split a key.
#[derive(Default)]
struct Schema {
    columns: Vec<Column>,
    indexes: BTreeMap<String, (bool, Vec<String>)>,
    references: BTreeMap<String, Vec<String>>,
}

impl Schema {
    fn add(&mut self, kind: &str, name: String, column: String) {
        if kind == "fk" {
            self.references.entry(column).or_default().push(name);
        } else {
            self.indexes
                .entry(name)
                .or_insert_with(|| (kind == "unique", vec![]))
                .1
                .push(column);
        }
    }
}

fn columns(url: &str, table: &str) -> Result<Schema> {
    if let Some(path) = url.strip_prefix("sqlite:") {
        let db = sqlite::open(Path::new(path), false).map_err(|e| e.to_string())?;
        let mut stmt = db
            .prepare(
                r#"SELECT name,type,"notnull",pk,hidden FROM pragma_table_xinfo(?1)
            WHERE EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1 AND type='table') ORDER BY cid"#,
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([table], |row| {
                Ok(Column {
                    name: row.get(0)?,
                    ty: if row.get::<_, i64>(4)? != 0 {
                        "generated".into()
                    } else {
                        row.get(1)?
                    },
                    nullable: !row.get::<_, bool>(2)?,
                    primary: row.get::<_, i64>(3)? > 0,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut schema = Schema {
            columns: rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?,
            ..Schema::default()
        };
        let mut stmt=db.prepare(r#"SELECT CASE i."unique" WHEN 1 THEN 'unique' ELSE 'index' END, i.name, x.name, x.seqno
            FROM pragma_index_list(?1) i JOIN pragma_index_xinfo(i.name) x
            WHERE i.origin!='pk' AND i.partial=0 AND x."key"=1
            AND NOT EXISTS (SELECT 1 FROM pragma_index_xinfo(i.name) k WHERE k."key"=1
                AND (k.cid<0 OR k."desc"=1 OR k.coll!='BINARY'))
            UNION ALL
            SELECT 'fk', f."table", f."from", 0 FROM pragma_foreign_key_list(?1) f
            WHERE f."to"='id' AND (SELECT count(*) FROM pragma_foreign_key_list(?1) g WHERE g.id=f.id)=1
            ORDER BY 1,2,4"#).map_err(|e|e.to_string())?;
        let rows = stmt
            .query_map([table], |row| {
                Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (kind, name, column) = row.map_err(|e| e.to_string())?;
            schema.add(&kind, name, column);
        }
        return Ok(schema);
    }
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        return Err("expected a file-backed SQLite or PostgreSQL DATABASE_URL".into());
    }
    tokio::runtime::Runtime::new()
        .map_err(|e| e.to_string())?
        .block_on(postgres(url, table))
}

async fn postgres(url: &str, table: &str) -> Result<Schema> {
    use onrush_orm::toasty::{
        sql,
        stmt::{Type, Value},
    };
    let repo = onrush_orm::Repo::builder()
        .connect(url)
        .await
        .map_err(|_| "could not connect to PostgreSQL")?;
    let mut conn = repo
        .db()
        .connection()
        .await
        .map_err(|_| "no PostgreSQL connection")?;
    let rows = sql::query(
        "SELECT a.attname::text, format_type(a.atttypid,NULL)::text,
        (NOT a.attnotnull)::text, EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k
        WHERE k.conrelid=c.oid AND k.contype='p' AND a.attnum=ANY(k.conkey))::text,
        a.attgenerated::text FROM pg_catalog.pg_attribute a
        JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
        JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
        WHERE n.nspname=current_schema() AND c.relname=$1 AND c.relkind IN ('r','p')
        AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum",
    )
    .bind(table.to_string())
    .column_types([
        Type::String,
        Type::String,
        Type::String,
        Type::String,
        Type::String,
    ])
    .exec(&mut conn)
    .await
    .map_err(|_| "could not read PostgreSQL catalog")?;
    let mut columns = Vec::new();
    for row in rows {
        let Value::Record(record) = row else {
            return Err("unexpected catalog row".into());
        };
        let values = record.into_iter().collect::<Vec<_>>();
        let [
            Value::String(name),
            Value::String(ty),
            Value::String(nullable),
            Value::String(primary),
            Value::String(generated),
        ] = values.as_slice()
        else {
            return Err("unexpected catalog columns".into());
        };
        if !generated.is_empty() {
            return Err(format!("map generated column {name} manually"));
        }
        columns.push(Column {
            name: name.clone(),
            ty: ty.clone(),
            nullable: nullable == "true",
            primary: primary == "true",
        });
    }
    let mut schema = Schema {
        columns,
        ..Schema::default()
    };
    let metadata = sql::query(
        "SELECT kind, name, col FROM (
        SELECT CASE WHEN i.indisunique THEN 'unique' ELSE 'index' END AS kind,
            idx.relname::text AS name, a.attname::text AS col, k.pos
        FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class t ON t.oid=i.indrelid
        JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
        JOIN pg_catalog.pg_class idx ON idx.oid=i.indexrelid
        JOIN pg_catalog.pg_am am ON am.oid=idx.relam
        CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(num,pos)
        JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.num
        WHERE n.nspname=current_schema() AND t.relname=$1 AND NOT i.indisprimary
            AND i.indisvalid AND i.indpred IS NULL AND i.indexprs IS NULL
            AND i.indnatts=i.indnkeyatts AND am.amname='btree' AND 0=ALL(i.indoption)
        UNION ALL
        SELECT 'fk', p.relname::text, a.attname::text, 0
        FROM pg_catalog.pg_constraint c JOIN pg_catalog.pg_class t ON t.oid=c.conrelid
        JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
        JOIN pg_catalog.pg_class p ON p.oid=c.confrelid AND p.relnamespace=t.relnamespace
        JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=c.conkey[1]
        JOIN pg_catalog.pg_attribute b ON b.attrelid=p.oid AND b.attnum=c.confkey[1]
        WHERE t.relname=$1 AND n.nspname=current_schema() AND c.contype='f'
            AND cardinality(c.conkey)=1 AND b.attname='id'
        ) s ORDER BY kind,name,pos",
    )
    .bind(table.to_string())
    .column_types([Type::String, Type::String, Type::String])
    .exec(&mut conn)
    .await
    .map_err(|_| "could not read PostgreSQL relationships and indexes")?;
    for row in metadata {
        let Value::Record(record) = row else {
            return Err("unexpected metadata row".into());
        };
        let values = record.into_iter().collect::<Vec<_>>();
        let [
            Value::String(kind),
            Value::String(name),
            Value::String(column),
        ] = values.as_slice()
        else {
            return Err("unexpected metadata columns".into());
        };
        schema.add(kind, name.clone(), column.clone());
    }
    Ok(schema)
}

fn identifier(name: &str) -> bool {
    inflect::is_valid_name(name)
        && !name.contains('-')
        && !inflect::is_rust_keyword(name)
        && inflect::snake_case(name) == name
}

// Only link to a model already generated for this table. Never guess from
// an _id suffix alone or add an inverse that would change delete behaviour.
fn target(root: &Path, table: &str, field: &str, ty: &str) -> Option<(String, String)> {
    let module = field.strip_suffix("_id")?;
    if !identifier(module) || !identifier(table) {
        return None;
    }
    let name = inflect::pascal_case(module);
    let path = root.join(format!("src/resources/{module}.rs"));
    if path.is_symlink() {
        return None;
    }
    let src = std::fs::read_to_string(path).ok()?;
    let imported = src.starts_with(&format!("//! Imported from {table}. "))
        && src.contains(&format!("#[table = \"{table}\"]"));
    let generated = src.starts_with(&format!("//! The `{name}` resource"))
        && inflect::pluralize(module) == table
        && !src.contains("#[table");
    if !(imported || generated) {
        return None;
    }
    let crate::idkind::ParentKey::Known(id) = crate::idkind::parent_key(root, module, &name) else {
        return None;
    };
    if id.rust_type() != ty {
        return None;
    }
    Some((module.into(), format!("crate::resources::{module}::{name}")))
}

fn source(root: &Path, model: &str, table: &str, schema: Schema, sqlite: bool) -> Result<String> {
    let Schema {
        columns,
        indexes,
        references,
    } = schema;
    if columns.is_empty() {
        return Err(format!("no visible table named {table}"));
    }
    if columns.iter().filter(|c| c.primary).count() != 1
        || !columns.iter().any(|c| c.primary && c.name == "id")
    {
        return Err("use a table with one primary key named id".into());
    }
    let names = columns
        .iter()
        .map(|c| c.name.clone())
        .collect::<BTreeSet<_>>();
    let mut keys = BTreeMap::new();
    for (unique, fields) in indexes.into_values() {
        if fields.is_empty()
            || fields.iter().collect::<BTreeSet<_>>().len() != fields.len()
            || fields.iter().any(|f| {
                !identifier(f)
                    || !names.contains(f)
                    || f == "id"
                    || columns
                        .iter()
                        .any(|c| c.name == *f && c.ty.eq_ignore_ascii_case("numeric"))
            })
        {
            continue;
        }
        *keys.entry(fields).or_insert(false) |= unique;
    }
    let mut attrs = String::new();
    let mut singles = BTreeMap::new();
    for (fields, unique) in keys {
        let kind = if unique { "unique" } else { "index" };
        if fields.len() == 1 {
            singles.insert(fields[0].clone(), kind);
        } else {
            attrs.push_str(&format!("#[{kind}({})]\n", fields.join(", ")));
        }
    }
    let mut s = format!(
        "//! Imported from {table}. Review types, privacy, constraints and relationships before exposing routes.\nuse onrush::prelude::*;\n\n#[onrush::resource]\n{attrs}#[table = \"{table}\"]\npub struct {model} {{\n"
    );
    for c in columns {
        if !identifier(&c.name) {
            return Err(format!("map non-standard column {:?} manually", c.name));
        }
        let mut ty = match c.ty.to_ascii_lowercase().as_str() {
            "integer" | "int" if sqlite => "i64",
            "bigint" | "int8" => "i64",
            "text" | "character varying" | "varchar" => "String",
            "real" if sqlite => "f64",
            "double precision" => "f64",
            "bool" | "boolean" => "bool",
            "numeric" if !sqlite => "Decimal",
            "uuid" if !sqlite => "Uuid",
            "blob" if sqlite && (c.primary || references.contains_key(&c.name)) => "Uuid",
            _ => {
                return Err(format!(
                    "map {}.{} ({}) manually before importing",
                    table, c.name, c.ty
                ));
            }
        }
        .to_string();
        let mut relation = None;
        if let Some(parents) = references.get(&c.name) {
            if let [parent] = parents.as_slice() {
                relation =
                    target(root, parent, &c.name, &ty).filter(|(field, _)| !names.contains(field));
            }
            if relation.is_none() {
                s.push_str("// Review this foreign key. Import the referenced model first or declare the relation manually.\n");
            }
        }
        if let Some(attr) = singles.get(&c.name) {
            s.push_str(&format!("#[{attr}]\n"));
        }
        if c.primary {
            if !matches!(ty.as_str(), "i64" | "Uuid") {
                return Err("expected an i64 or UUID primary key".into());
            }
            if sqlite && ty == "Uuid" {
                s.push_str("// Check that this BLOB stores a 16-byte UUID.\n");
            }
            s.push_str("#[key] #[auto]\n");
        } else {
            if c.nullable {
                ty = format!("Option<{ty}>");
            }
            s.push_str("#[rush(private)]\n");
        }
        s.push_str(&format!("pub {}: {ty},\n", c.name));
        if let Some((field, target)) = relation {
            let target = if c.nullable {
                format!("Option<{target}>")
            } else {
                target
            };
            s.push_str(&format!(
                "#[belongs_to(key = {}, references = id)]\npub {field}: BelongsTo<{target}>,\n",
                c.name
            ));
        }
    }
    s.push_str("}\n");
    Ok(s)
}

pub fn generate(root: &Path, name: &str, table: &str, url: &str) -> Result<()> {
    let module = inflect::snake_case(name);
    let model = inflect::pascal_case(name);
    if !identifier(table)
        || !identifier(&module)
        || !inflect::is_valid_name(name)
        || inflect::prelude_collision(name).is_some()
    {
        return Err("use a valid resource name and a snake_case table name".into());
    }
    let body = source(
        root,
        &model,
        table,
        columns(url, table)?,
        url.starts_with("sqlite:"),
    )?;
    let modules = root.join("src/resources/mod.rs");
    let src = std::fs::read_to_string(&modules).map_err(|e| e.to_string())?;
    let decl = format!("pub mod {module};");
    if modules.is_symlink()
        || root.join("src/resources").is_symlink()
        || src.lines().any(|s| s.trim() == decl)
    {
        return Err("cannot safely register the imported module".into());
    }
    let updated =
        wiring::insert_mod_sorted(&src, &decl, None).ok_or("cannot update resources/mod.rs")?;
    write_files(root, &[(format!("src/resources/{module}.rs"), body)])?;
    std::fs::write(modules, updated).map_err(|e| e.to_string())?;
    println!(
        "Imported {table} as {model}. Review private fields and key storage before adding routes."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn imports_only_supported_indexes_and_resolved_references() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mods = root.join("src/resources");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("mod.rs"), "// rush:resources\n").unwrap();
        let path = root.join("test.db");
        let url = format!("sqlite:{}", path.display());
        rusqlite::Connection::open(path).unwrap().execute_batch("
CREATE TABLE suppliers(id INTEGER PRIMARY KEY, label TEXT NOT NULL UNIQUE);
CREATE TABLE parts(id INTEGER PRIMARY KEY, supplier_id INTEGER NOT NULL REFERENCES suppliers(id), sku TEXT NOT NULL, label TEXT, UNIQUE(supplier_id,sku));
CREATE INDEX ix_supply ON parts(supplier_id);
CREATE INDEX partial_name ON parts(label) WHERE label IS NOT NULL;
        ").unwrap();
        let unresolved =
            source(root, "Part", "parts", columns(&url, "parts").unwrap(), true).unwrap();
        assert!(!unresolved.contains("#[belongs_to"));
        generate(root, "Supplier", "suppliers", &url).unwrap();
        generate(root, "Part", "parts", &url).unwrap();
        let model = std::fs::read_to_string(mods.join("part.rs")).unwrap();
        assert_eq!(model.matches("#[index]").count(), 1);
        assert!(model.contains("#[unique(supplier_id, sku)]"));
        assert!(model.contains("#[belongs_to(key = supplier_id, references = id)]"));
        assert_eq!(model.matches("#[rush(private)]").count(), 3);
        let parent = std::fs::read_to_string(mods.join("supplier.rs")).unwrap();
        assert!(parent.contains("#[unique]"));
        assert!(!parent.contains("has_many"));
    }

    #[test]
    fn imports_private_models_only_and_refuses_ambiguous_types() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mods = root.join("src/resources");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("mod.rs"), "// rush:resources\n").unwrap();
        let path = root.join("test.db");
        let url = format!("sqlite:{}", path.display());
        assert!(generate(root, "Book", "books", &url).is_err());
        assert!(!path.exists());
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE books(id INTEGER PRIMARY KEY, title TEXT NOT NULL, note TEXT);
            CREATE TABLE files(id INTEGER PRIMARY KEY, content BLOB);
            CREATE TABLE pairs(id INTEGER, other INTEGER, PRIMARY KEY(id,other));",
        )
        .unwrap();
        for table in ["files", "pairs", "missing", "books\"; DELETE", "bad-name"] {
            assert!(generate(root, "Item", table, &url).is_err());
        }
        generate(root, "Book", "books", &url).unwrap();
        let model = std::fs::read_to_string(mods.join("book.rs")).unwrap();
        assert_eq!(model.matches("#[rush(private)]").count(), 2);
        assert!(model.contains("note: Option<String>"));
        assert!(generate(root, "Book", "books", &url).is_err());
        assert_eq!(
            std::fs::read_to_string(mods.join("book.rs")).unwrap(),
            model
        );
    }
}
