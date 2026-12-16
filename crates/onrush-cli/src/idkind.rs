//! The key type a generated app uses for record ids: `uuid` (the default) or `i64`,
//! and the `database` the app runs on.
//!
//! Three sources for the key type, in precedence order:
//!
//! 1. the `--id uuid|i64` flag on `rush new` / `rush gen resource|auth|job`;
//! 2. `[package.metadata.onrush] id = "uuid"` in the app's `Cargo.toml` (`rush new`
//!    writes it, so later generators follow the app without a flag);
//! 3. `uuid`.
//!
//! Both key types run on both databases (toasty 0.12 stores an `#[auto] i64` key in 8 bytes
//! on SQLite; onrush 0.18 to 0.23 refused it there, toasty#1200). The app says which database
//! it uses with `[package.metadata.onrush] database = "postgres"` (default `sqlite`).
//!
//! Everything here is a pure function over text (the callers read the files), so the
//! precedence, the manifest reader and the parent-key reader are unit-testable.

use std::fs;
use std::path::Path;

/// The type of a generated record key (`pub id: …`) and of the user id that follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdKind {
    /// `i64`: an auto-increment integer. What every pre-0.18 app uses.
    I64,
    /// `uuid::Uuid` (v7, minted by the database layer's `#[auto]`). The default.
    #[default]
    Uuid,
}

impl IdKind {
    /// Parse the `--id` / metadata value: exactly `i64` or `uuid`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "i64" => Ok(Self::I64),
            "uuid" => Ok(Self::Uuid),
            other => Err(format!(
                "invalid id type {other:?}: expected `i64` or `uuid`"
            )),
        }
    }

    /// The Rust type as the generated code spells it (`Uuid` comes from the prelude).
    pub fn rust_type(self) -> &'static str {
        match self {
            Self::I64 => "i64",
            Self::Uuid => "Uuid",
        }
    }

    pub fn is_uuid(self) -> bool {
        self == Self::Uuid
    }

    /// The name as written on the command line and in `Cargo.toml`.
    pub fn name(self) -> &'static str {
        match self {
            Self::I64 => "i64",
            Self::Uuid => "uuid",
        }
    }
}

/// The database an app runs on, as `[package.metadata.onrush] database` records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Database {
    /// SQLite: `DATABASE_URL=sqlite:rush.db`, tests on `sqlite::memory:`. The default.
    #[default]
    Sqlite,
    /// PostgreSQL: the scaffold's URL is `postgres://`, tests connect to
    /// `TEST_DATABASE_URL`. Either key type runs on it.
    Postgres,
}

impl Database {
    /// Parse the metadata value: exactly `sqlite` or `postgres`.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "sqlite" => Ok(Self::Sqlite),
            "postgres" => Ok(Self::Postgres),
            other => Err(format!(
                "invalid database {other:?}: expected `sqlite` or `postgres`"
            )),
        }
    }

    pub fn is_postgres(self) -> bool {
        self == Self::Postgres
    }
}

/// Take `--database <value>` / `--database=<value>` out of `args` (`rush new` only). Same
/// rules as [`extract_id_flag`]: an invalid or missing value, or the flag twice, is an error.
pub fn extract_database_flag(args: &[String]) -> Result<(Option<Database>, Vec<String>), String> {
    let mut found: Option<Database> = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "--database" {
            Some(iter.next().map(String::as_str).ok_or_else(|| {
                "`--database` needs a value: `--database sqlite` or `--database postgres`"
                    .to_string()
            })?)
        } else {
            arg.strip_prefix("--database=")
        };
        match value {
            Some(value) => {
                if found.is_some() {
                    return Err("`--database` given more than once".to_string());
                }
                found = Some(Database::parse(value).map_err(|e| format!("--database: {e}"))?);
            }
            None => rest.push(arg.clone()),
        }
    }
    Ok((found, rest))
}

/// Take `--id <value>` / `--id=<value>` out of `args`. Returns the parsed flag (if
/// any) and the remaining arguments in order. An invalid or missing value, or the
/// flag given twice, is an error naming the flag.
pub fn extract_id_flag(args: &[String]) -> Result<(Option<IdKind>, Vec<String>), String> {
    let mut found: Option<IdKind> = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "--id" {
            Some(
                iter.next()
                    .map(String::as_str)
                    .ok_or_else(|| "`--id` needs a value: `--id i64` or `--id uuid`".to_string())?,
            )
        } else {
            arg.strip_prefix("--id=")
        };
        match value {
            Some(value) => {
                if found.is_some() {
                    return Err("`--id` given more than once".to_string());
                }
                found = Some(IdKind::parse(value).map_err(|e| format!("--id: {e}"))?);
            }
            None => rest.push(arg.clone()),
        }
    }
    Ok((found, rest))
}

/// A TOML (dotted) key or table path with its quoting removed: `"database"` is
/// `database`, `package."metadata".onrush` is `package.metadata.onrush`. Whitespace
/// around the parts goes too; a quoted part with a dot inside stays quoted.
fn normalize_key(raw: &str) -> String {
    // A quoted part that itself contains a dot keeps its quotes, so `"metadata.onrush"`
    // (one key to TOML) never reads as the nested path `metadata.onrush`.
    fn finish(part: String) -> String {
        if part.contains('.') {
            format!("\"{part}\"")
        } else {
            part
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let mut part = String::new();
    let mut quote: Option<char> = None;
    for c in raw.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => part.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '.' => parts.push(finish(std::mem::take(&mut part))),
            None if c.is_whitespace() => {}
            None => part.push(c),
        }
    }
    parts.push(finish(part));
    parts.join(".")
}

/// The string value of `key` in `[package.metadata.onrush]` of a `Cargo.toml`, if the
/// table and key are present. Reads the table-header form only (the form `rush new`
/// writes); quoted keys and headers (`"database" = "postgres"`) read as bare ones. A
/// non-string value is an error, and so is the setting spelled another way
/// (`[package.metadata] onrush = { id = … }`, an inline `metadata = { onrush = … }`, a
/// dotted `onrush.id`, or the sub-table `[package.metadata.onrush.database]`; other
/// sub-tables of `[package.metadata.onrush]` are left alone), because silently falling back to the
/// default would generate the wrong key type or test backend for the app.
fn manifest_value(manifest: &str, key_name: &str) -> Result<Option<String>, String> {
    let mut header = String::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            header = if line.starts_with("[[") {
                String::new()
            } else {
                normalize_key(line.trim_start_matches('[').split(']').next().unwrap_or(""))
            };
            let setting_sub_table =
                header
                    .strip_prefix("package.metadata.onrush.")
                    .is_some_and(|sub| {
                        ["id", "database"]
                            .iter()
                            .any(|k| sub == *k || sub.starts_with(&format!("{k}.")))
                    });
            if setting_sub_table {
                return Err(format!(
                    "Cargo.toml: write the id and database settings as keys of the single \
                     `[package.metadata.onrush]` table (`id = \"uuid\"` / `database = \
                     \"postgres\"`), not as the sub-table `[{header}]`; rush reads only that form"
                ));
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = normalize_key(key);
        let key = key.as_str();
        let elsewhere = match header.as_str() {
            "package.metadata" => key == "onrush" || key.starts_with("onrush."),
            "package" => {
                key.starts_with("metadata.onrush")
                    || (key == "metadata" && value.contains("onrush"))
            }
            "" => {
                key.starts_with("package.metadata.onrush")
                    || (matches!(key, "package" | "package.metadata") && value.contains("onrush"))
            }
            _ => false,
        };
        if elsewhere {
            return Err(format!(
                "Cargo.toml: write the id and database settings as a `[package.metadata.onrush]` \
                 table with `id = \"uuid\"` / `database = \"postgres\"` (found `{key} = …` under \
                 `[{header}]`); rush reads only that form"
            ));
        }
        if header == "package.metadata.onrush" && key.starts_with(&format!("{key_name}.")) {
            return Err(format!(
                "Cargo.toml: `[package.metadata.onrush] {key_name}` must be a string \
                 (found the dotted key `{key} = …`); write `{key_name} = \"…\"`"
            ));
        }
        if header != "package.metadata.onrush" || key != key_name {
            continue;
        }
        let value = value.trim();
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
        let inner = quote
            .and_then(|q| value[1..].split(q).next())
            .ok_or_else(|| {
                format!(
                    "Cargo.toml: `[package.metadata.onrush] {key_name}` must be a string \
                     (found `{value}`)"
                )
            })?;
        return Ok(Some(inner.to_string()));
    }
    Ok(None)
}

/// The `id = "…"` value of `[package.metadata.onrush]`, if present.
pub fn manifest_id(manifest: &str) -> Result<Option<IdKind>, String> {
    match manifest_value(manifest, "id")? {
        Some(inner) => IdKind::parse(&inner)
            .map(Some)
            .map_err(|e| format!("Cargo.toml: `[package.metadata.onrush] id`: {e}")),
        None => Ok(None),
    }
}

/// The `database = "…"` value of `[package.metadata.onrush]`, if present.
pub fn manifest_database(manifest: &str) -> Result<Option<Database>, String> {
    match manifest_value(manifest, "database")? {
        Some(inner) => Database::parse(&inner)
            .map(Some)
            .map_err(|e| format!("Cargo.toml: `[package.metadata.onrush] database`: {e}")),
        None => Ok(None),
    }
}

/// The app's id kind for a generator run: the flag, then the manifest metadata, then
/// `uuid`.
pub fn resolve(flag: Option<IdKind>, root: &Path) -> Result<IdKind, String> {
    if let Some(kind) = flag {
        return Ok(kind);
    }
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    Ok(manifest_id(&manifest)?.unwrap_or_default())
}

/// The database the app runs on, from its manifest (`sqlite` when unset).
pub fn resolve_database(root: &Path) -> Result<Database, String> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    Ok(manifest_database(&manifest)?.unwrap_or_default())
}

/// The key type and database for a generator run inside an app.
pub fn resolve_app(flag: Option<IdKind>, root: &Path) -> Result<(IdKind, Database), String> {
    let id = resolve(flag, root)?;
    let database = resolve_database(root)?;
    Ok((id, database))
}

/// What `src/resources/{rel}.rs` says about its `pub id` type, for FK inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentKey {
    /// `pub id: i64` or `pub id: Uuid`.
    Known(IdKind),
    /// The parent's source file does not exist (not generated yet, or hand-placed).
    Missing,
    /// A `pub id: <T>` that is neither `i64` nor `Uuid` (a hand edit).
    Unrecognized(String),
    /// The file exists but declares no `pub struct {target}` with a `pub id`.
    NoKey,
}

/// The text of the `pub id: <T>` declaration inside `pub struct {target}` (a file can
/// hold several models: `gen auth` puts the user, recovery-code and passkey models
/// together). `None` when the file does not declare that struct, or the struct has no
/// `pub id`: another struct's key is never a guess for this one.
pub fn pub_id_type(src: &str, target: &str) -> Option<String> {
    let scope = struct_body(src, target)?;
    scope.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix("pub id:")?;
        Some(rest.trim().trim_end_matches(',').trim().to_string())
    })
}

/// Whether the model `target` names its rows: a column marked `#[rush(label)]`, or a
/// struct-level `#[rush(label_with = ..)]` (ADR 0028). That is what makes the derived form of a
/// child show a `<select>` of its rows. `None` when the model file is missing or does not declare
/// the struct (the caller cannot tell).
pub fn target_has_label(root: &Path, module: &str, target: &str) -> Option<bool> {
    let candidates = [
        root.join("src/resources").join(format!("{module}.rs")),
        root.join("src/resources").join(module).join("mod.rs"),
    ];
    let src = candidates.iter().find_map(|p| fs::read_to_string(p).ok())?;
    source_has_label(&src, target)
}

/// [`target_has_label`] on the text of the model file.
fn source_has_label(src: &str, target: &str) -> Option<bool> {
    let body = struct_body(src, target)?;
    let names = |line: &str, key: &str| {
        let line = line.trim();
        line.starts_with("#[rush(")
            && line
                .trim_start_matches("#[rush(")
                .split([',', ')', ' ', '='])
                .any(|word| word == key)
    };
    if body.lines().any(|line| names(line, "label")) {
        return Some(true);
    }
    // The struct attributes sit above `pub struct`: read them up to the item before it.
    let start = body.as_ptr() as usize - src.as_ptr() as usize;
    let above = src[..start]
        .lines()
        .rev()
        .take_while(|line| {
            let line = line.trim();
            line.starts_with("#[") || line.starts_with("///") || line.starts_with("//")
        })
        .any(|line| names(line, "label_with"));
    Some(above)
}

/// The text from `pub struct {target}` up to the next `pub struct` (or end of file).
fn struct_body<'a>(src: &'a str, target: &str) -> Option<&'a str> {
    let head = format!("pub struct {target}");
    let mut from = 0;
    while let Some(at) = src[from..].find(&head) {
        let start = from + at;
        let after = &src[start + head.len()..];
        // `pub struct Post` must not match `pub struct PostComment`.
        if after
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        {
            let end = after
                .find("pub struct ")
                .map_or(src.len(), |e| start + head.len() + e);
            return Some(&src[start..end]);
        }
        from = start + head.len();
    }
    None
}

/// Classify a `pub id` type string.
pub fn classify_id_type(ty: &str) -> Option<IdKind> {
    match ty {
        "i64" => Some(IdKind::I64),
        "Uuid" | "uuid::Uuid" | "onrush::uuid::Uuid" | "onrush_core::uuid::Uuid" => {
            Some(IdKind::Uuid)
        }
        _ => None,
    }
}

/// Read the parent model's key type from the app tree: `src/resources/{module}.rs`
/// (or `src/resources/{module}/mod.rs`), the struct `{target}`.
pub fn parent_key(root: &Path, module: &str, target: &str) -> ParentKey {
    let candidates = [
        root.join("src/resources").join(format!("{module}.rs")),
        root.join("src/resources").join(module).join("mod.rs"),
    ];
    let Some(src) = candidates.iter().find_map(|p| fs::read_to_string(p).ok()) else {
        return ParentKey::Missing;
    };
    match pub_id_type(&src, target) {
        Some(ty) => match classify_id_type(&ty) {
            Some(kind) => ParentKey::Known(kind),
            None => ParentKey::Unrecognized(ty),
        },
        None => ParentKey::NoKey,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_label_column_or_a_label_function_names_the_rows() {
        let column = "pub struct Post {\n    #[rush(required, label)]\n    pub title: String,\n}\n";
        assert_eq!(super::source_has_label(column, "Post"), Some(true));
        let function = "#[onrush::resource]\n#[rush(label_with = post_label)]\npub struct Post {\n    pub title: String,\n}\n";
        assert_eq!(super::source_has_label(function, "Post"), Some(true));
        // A `label_with` on another struct does not count.
        let other = "#[rush(label_with = tag_label)]\npub struct Tag {}\n\n#[onrush::resource]\npub struct Post {\n    pub title: String,\n}\n";
        assert_eq!(super::source_has_label(other, "Post"), Some(false));
        assert_eq!(super::source_has_label(other, "Tag"), Some(true));
        assert_eq!(super::source_has_label(column, "Missing"), None);
    }

    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_accepts_exactly_i64_and_uuid() {
        assert_eq!(IdKind::parse("i64"), Ok(IdKind::I64));
        assert_eq!(IdKind::parse("uuid"), Ok(IdKind::Uuid));
        for bad in ["", "UUID", "i32", "u64", "string", "int", "Uuid"] {
            let err = IdKind::parse(bad).unwrap_err();
            assert!(err.contains("expected `i64` or `uuid`"), "{bad}: {err}");
        }
    }

    #[test]
    fn the_id_flag_is_taken_out_wherever_it_sits() {
        let (flag, rest) =
            extract_id_flag(&args(&["Post", "--id", "uuid", "title:string"])).unwrap();
        assert_eq!(flag, Some(IdKind::Uuid));
        assert_eq!(rest, args(&["Post", "title:string"]));

        let (flag, rest) = extract_id_flag(&args(&["--id=i64", "Post"])).unwrap();
        assert_eq!(flag, Some(IdKind::I64));
        assert_eq!(rest, args(&["Post"]));

        let (flag, rest) = extract_id_flag(&args(&["Post", "title:string"])).unwrap();
        assert_eq!((flag, rest), (None, args(&["Post", "title:string"])));
    }

    #[test]
    fn a_bad_id_flag_is_a_clear_error() {
        let err = extract_id_flag(&args(&["Post", "--id", "int"])).unwrap_err();
        assert!(
            err.contains("--id") && err.contains("`i64` or `uuid`"),
            "{err}"
        );
        let err = extract_id_flag(&args(&["Post", "--id=banana"])).unwrap_err();
        assert!(err.contains("\"banana\""), "{err}");
        let err = extract_id_flag(&args(&["Post", "--id"])).unwrap_err();
        assert!(err.contains("needs a value"), "{err}");
        let err = extract_id_flag(&args(&["--id", "uuid", "--id=i64"])).unwrap_err();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn the_manifest_metadata_is_read_from_its_own_table_only() {
        let uuid = "[package]\nname = \"a\"\n\n[package.metadata.onrush]\n# the key type\nid = \"uuid\" # opaque\n\n[dependencies]\nid = \"i64\"\n";
        assert_eq!(manifest_id(uuid), Ok(Some(IdKind::Uuid)));
        assert_eq!(
            manifest_id("[package.metadata.onrush]\nid = 'i64'\n"),
            Ok(Some(IdKind::I64))
        );
        // Another table's `id`, or no table at all, is not ours.
        assert_eq!(
            manifest_id("[package]\nname = \"a\"\n[package.metadata.docs]\nid = \"uuid\"\n"),
            Ok(None)
        );
        assert_eq!(manifest_id("[package]\nname = \"a\"\n"), Ok(None));
        assert_eq!(
            manifest_id("[package.metadata.onrush]\nother = 1\n[dependencies]\nid = \"uuid\"\n"),
            Ok(None)
        );
        // …and a bad value is an error, never a silent default.
        let err = manifest_id("[package.metadata.onrush]\nid = \"u64\"\n").unwrap_err();
        assert!(err.contains("package.metadata.onrush") && err.contains("`i64` or `uuid`"));
        let err = manifest_id("[package.metadata.onrush]\nid = 7\n").unwrap_err();
        assert!(err.contains("must be a string"), "{err}");
        // The setting spelled in a form rush does not read is an error, never a silent default.
        for other in [
            "[package]\nname = \"a\"\n[package.metadata]\nonrush = { id = \"uuid\" }\n",
            "[package.metadata]\nonrush.id = \"uuid\"\n",
            "[package]\nname = \"a\"\nmetadata.onrush.id = \"uuid\"\n",
        ] {
            let err = manifest_id(other).unwrap_err();
            assert!(err.contains("[package.metadata.onrush]"), "{other}: {err}");
        }
    }

    #[test]
    fn quoted_keys_and_headers_read_like_bare_ones_and_sub_tables_are_refused() {
        let quoted = "[package]\nname = \"a\"\n[package.metadata.onrush]\n\"id\" = \"i64\"\n'database' = \"postgres\"\n";
        assert_eq!(manifest_id(quoted), Ok(Some(IdKind::I64)));
        assert_eq!(manifest_database(quoted), Ok(Some(Database::Postgres)));
        let quoted_header = "[package.\"metadata\".'onrush']\nid = \"uuid\"\n";
        assert_eq!(manifest_id(quoted_header), Ok(Some(IdKind::Uuid)));
        // A quoted spelling of an unsupported form is refused like the bare one.
        let err = manifest_id("[package.metadata]\n\"onrush\" = { id = \"uuid\" }\n").unwrap_err();
        assert!(err.contains("[package.metadata.onrush]"), "{err}");
        // A sub-table (or a dotted key inside the table) is refused, naming the spelling.
        for other in [
            "[package.metadata.onrush.database]\nvalue = \"postgres\"\n",
            "[package.metadata.onrush.\"id\"]\nvalue = \"i64\"\n",
        ] {
            for err in [
                manifest_id(other).unwrap_err(),
                manifest_database(other).unwrap_err(),
            ] {
                assert!(
                    err.contains("sub-table") && err.contains("`[package.metadata.onrush]`"),
                    "{other}: {err}"
                );
            }
        }
        // Other sub-tables are some other tool's business: left alone, the keys still read.
        let other_sub = "[package.metadata.onrush]\nid = \"i64\"\ndatabase = \"postgres\"\n[package.metadata.onrush.assets]\ndir = \"static\"\n";
        assert_eq!(manifest_id(other_sub), Ok(Some(IdKind::I64)));
        assert_eq!(manifest_database(other_sub), Ok(Some(Database::Postgres)));
        // An inline `metadata = { onrush = … }` under `[package]` is refused, not ignored.
        let inline = "[package]\nname = \"a\"\nmetadata = { onrush = { id = \"i64\", database = \"postgres\" } }\n";
        assert!(
            manifest_id(inline)
                .unwrap_err()
                .contains("[package.metadata.onrush]")
        );
        assert!(manifest_database(inline).is_err());
        // `["package.metadata.onrush"]` is one top-level key to TOML, not the nested table.
        let one_key = "[\"package.metadata.onrush\"]\nid = \"i64\"\n";
        assert_eq!(manifest_id(one_key), Ok(None));
        let err = manifest_database("[package.metadata.onrush]\ndatabase.name = \"postgres\"\n")
            .unwrap_err();
        assert!(
            err.contains("must be a string") && err.contains("database = "),
            "{err}"
        );
    }

    #[test]
    fn the_flag_beats_the_metadata_beats_uuid() {
        let base = std::env::temp_dir().join(format!("rush-idkind-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"a\"\n[package.metadata.onrush]\nid = \"uuid\"\n",
        )
        .unwrap();
        assert_eq!(resolve(None, &base), Ok(IdKind::Uuid));
        assert_eq!(resolve(Some(IdKind::I64), &base), Ok(IdKind::I64));
        fs::write(base.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        assert_eq!(resolve(None, &base), Ok(IdKind::Uuid));
        assert_eq!(resolve(Some(IdKind::Uuid), &base), Ok(IdKind::Uuid));
        fs::write(
            base.join("Cargo.toml"),
            "[package.metadata.onrush]\nid = \"wat\"\n",
        )
        .unwrap();
        assert!(resolve(None, &base).is_err());
        // An explicit flag does not need to read (or trust) the metadata.
        assert_eq!(resolve(Some(IdKind::Uuid), &base), Ok(IdKind::Uuid));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_default_key_is_uuid_and_the_default_database_is_sqlite() {
        assert_eq!(IdKind::default(), IdKind::Uuid);
        assert_eq!(Database::default(), Database::Sqlite);
    }

    #[test]
    fn the_database_flag_is_extracted_and_validated() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (flag, rest) =
            extract_database_flag(&args(&["shop", "--database", "postgres", "--id", "i64"]))
                .unwrap();
        assert_eq!(flag, Some(Database::Postgres));
        assert_eq!(rest, args(&["shop", "--id", "i64"]));
        let (flag, _) = extract_database_flag(&args(&["--database=sqlite", "shop"])).unwrap();
        assert_eq!(flag, Some(Database::Sqlite));
        assert_eq!(extract_database_flag(&args(&["shop"])).unwrap().0, None);
        assert!(extract_database_flag(&args(&["--database", "mysql"])).is_err());
        assert!(extract_database_flag(&args(&["--database"])).is_err());
        assert!(
            extract_database_flag(&args(&["--database=sqlite", "--database=postgres"])).is_err()
        );
    }

    #[test]
    fn database_parse_accepts_exactly_sqlite_and_postgres() {
        assert_eq!(Database::parse("sqlite"), Ok(Database::Sqlite));
        assert_eq!(Database::parse("postgres"), Ok(Database::Postgres));
        for bad in ["", "Postgres", "postgresql", "mysql", "SQLITE"] {
            let err = Database::parse(bad).unwrap_err();
            assert!(
                err.contains("expected `sqlite` or `postgres`"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn the_database_key_is_read_from_its_own_table_only_and_fails_closed() {
        let pg = "[package.metadata.onrush]\nid = \"i64\"\ndatabase = \"postgres\"\n";
        assert_eq!(manifest_database(pg), Ok(Some(Database::Postgres)));
        assert_eq!(manifest_id(pg), Ok(Some(IdKind::I64)));
        assert_eq!(
            manifest_database("[package.metadata.onrush]\ndatabase = 'sqlite'\n"),
            Ok(Some(Database::Sqlite))
        );
        assert_eq!(
            manifest_database(
                "[package.metadata.onrush]\nid = \"uuid\"\n[dependencies]\ndatabase = \"postgres\"\n"
            ),
            Ok(None)
        );
        let err =
            manifest_database("[package.metadata.onrush]\ndatabase = \"mysql\"\n").unwrap_err();
        assert!(
            err.contains("database") && err.contains("`sqlite` or `postgres`"),
            "{err}"
        );
        let err = manifest_database("[package.metadata.onrush]\ndatabase = 1\n").unwrap_err();
        assert!(err.contains("must be a string"), "{err}");
        for other in [
            "[package.metadata]\nonrush = { database = \"postgres\" }\n",
            "[package.metadata]\nonrush.database = \"postgres\"\n",
            "[package]\nmetadata.onrush.database = \"postgres\"\n",
        ] {
            let err = manifest_database(other).unwrap_err();
            assert!(err.contains("[package.metadata.onrush]"), "{other}: {err}");
        }
    }

    #[test]
    fn i64_keys_resolve_on_either_database() {
        let base = std::env::temp_dir().join(format!("rush-i64-db-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let write = |m: &str| fs::write(base.join("Cargo.toml"), m).unwrap();

        // No flag, no metadata: uuid on SQLite.
        write("[package]\nname = \"a\"\n");
        assert_eq!(
            resolve_app(None, &base),
            Ok((IdKind::Uuid, Database::Sqlite))
        );
        // `--id i64` and `id = "i64"` in a SQLite app resolve (toasty 0.12 stores 8 bytes).
        assert_eq!(
            resolve_app(Some(IdKind::I64), &base),
            Ok((IdKind::I64, Database::Sqlite))
        );
        write("[package.metadata.onrush]\nid = \"i64\"\n");
        assert_eq!(
            resolve_app(None, &base),
            Ok((IdKind::I64, Database::Sqlite))
        );
        write("[package.metadata.onrush]\nid = \"i64\"\ndatabase = \"sqlite\"\n");
        assert_eq!(
            resolve_app(None, &base),
            Ok((IdKind::I64, Database::Sqlite))
        );
        // A PostgreSQL app takes i64 from the flag or the manifest, and uuid too.
        write("[package.metadata.onrush]\ndatabase = \"postgres\"\n");
        assert_eq!(
            resolve_app(None, &base),
            Ok((IdKind::Uuid, Database::Postgres))
        );
        assert_eq!(
            resolve_app(Some(IdKind::I64), &base),
            Ok((IdKind::I64, Database::Postgres))
        );
        write("[package.metadata.onrush]\nid = \"i64\"\ndatabase = \"postgres\"\n");
        assert_eq!(
            resolve_app(None, &base),
            Ok((IdKind::I64, Database::Postgres))
        );
        assert_eq!(
            resolve_app(Some(IdKind::Uuid), &base),
            Ok((IdKind::Uuid, Database::Postgres))
        );
        // A bad database value is an error, never SQLite.
        write("[package.metadata.onrush]\ndatabase = \"pg\"\n");
        assert!(resolve_app(None, &base).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_parents_key_type_is_read_from_its_own_struct() {
        let src = "#[derive(Clone, toasty::Model, Resource)]\npub struct User {\n    #[key]\n    #[auto]\n    pub id: Uuid,\n    pub email: String,\n}\n\npub struct UserRecoveryCode {\n    #[key]\n    pub id: i64,\n}\n";
        assert_eq!(pub_id_type(src, "User").as_deref(), Some("Uuid"));
        assert_eq!(pub_id_type(src, "UserRecoveryCode").as_deref(), Some("i64"));
        // A struct that is not declared is no key at all, never another struct's.
        assert_eq!(pub_id_type(src, "Nope"), None);
        assert_eq!(pub_id_type("pub struct A { pub name: String }", "A"), None);
        assert_eq!(classify_id_type("uuid::Uuid"), Some(IdKind::Uuid));
        assert_eq!(classify_id_type("i64"), Some(IdKind::I64));
        assert_eq!(classify_id_type("PostId"), None);
        assert_eq!(classify_id_type("i32"), None);
    }

    #[test]
    fn a_prefix_named_struct_is_not_the_parent() {
        let src = "pub struct PostComment {\n    pub id: i64,\n}\npub struct Post {\n    pub id: Uuid,\n}\n";
        assert_eq!(pub_id_type(src, "Post").as_deref(), Some("Uuid"));
    }

    fn app_with_parent(tag: &str, file: &str, body: Option<&str>) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("rush-parent-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src/resources")).unwrap();
        if let Some(body) = body {
            let path = base.join("src/resources").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        base
    }

    #[test]
    fn parent_key_reads_the_parents_source() {
        let model = |ty: &str| {
            format!(
                "#[derive(Clone, toasty::Model, Resource)]\npub struct Post {{\n    #[key]\n    #[auto]\n    pub id: {ty},\n    pub title: String,\n}}\n"
            )
        };
        let cases: [(&str, &str, Option<String>, ParentKey); 6] = [
            (
                "i64",
                "post.rs",
                Some(model("i64")),
                ParentKey::Known(IdKind::I64),
            ),
            (
                "uuid",
                "post.rs",
                Some(model("Uuid")),
                ParentKey::Known(IdKind::Uuid),
            ),
            (
                "uuid-path",
                "post.rs",
                Some(model("uuid::Uuid")),
                ParentKey::Known(IdKind::Uuid),
            ),
            (
                "dir",
                "post/mod.rs",
                Some(model("Uuid")),
                ParentKey::Known(IdKind::Uuid),
            ),
            ("missing", "", None, ParentKey::Missing),
            (
                "newtype",
                "post.rs",
                Some(model("PostId")),
                ParentKey::Unrecognized("PostId".to_string()),
            ),
        ];
        for (tag, file, body, expected) in cases {
            let base = app_with_parent(tag, file, body.as_deref());
            assert_eq!(parent_key(&base, "post", "Post"), expected, "{tag}");
            fs::remove_dir_all(&base).unwrap();
        }
        // A parent file with no `pub id`, or whose only key belongs to another struct,
        // has no key for `Post`: not "missing", and not a guess.
        for (tag, body) in [
            ("noid", "pub struct Post { pub title: String }\n"),
            ("other", "pub struct PostTag {\n    pub id: Uuid,\n}\n"),
        ] {
            let base = app_with_parent(tag, "post.rs", Some(body));
            assert_eq!(parent_key(&base, "post", "Post"), ParentKey::NoKey, "{tag}");
            fs::remove_dir_all(&base).unwrap();
        }
    }
}
