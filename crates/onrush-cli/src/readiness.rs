//! Offline checks by default. Only --database runs the application schema check.
mod patch;
mod upgrade_pins;

use crate::{app_files, find_app_root, generators, i18n, idkind, vendor, wants_help};
use std::{fs, path::Path};
type Result<T = ()> = std::result::Result<T, String>;

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn manifest(root: &Path) -> Result<toml::Table> {
    read(&root.join("Cargo.toml"))?
        .parse()
        .map_err(|_: toml::de::Error| "cannot parse Cargo.toml".into())
}

fn name(root: &Path) -> Result<String> {
    manifest(root)?
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .filter(|s| crate::inflect::is_valid_name(s))
        .map(str::to_owned)
        .ok_or("expected an application package name in Cargo.toml".into())
}

fn dependency<'a>(toml: &'a toml::Table, section: &str, dep: &str) -> Option<&'a toml::Value> {
    toml.get(section)?.get(dep)
}

pub(super) fn pin(dep: &toml::Value) -> Option<(&'static str, &str)> {
    if dep.get("git").is_none() {
        if ["path", "workspace", "registry", "package"]
            .iter()
            .any(|key| dep.get(key).is_some())
        {
            return None;
        }
        let version = dep.as_str().or_else(|| dep.get("version")?.as_str())?;
        return Some(("version", version.strip_prefix('=')?.trim()));
    }
    ["rev", "tag", "branch"]
        .into_iter()
        .find_map(|k| Some((k, dep.get(k)?.as_str()?)))
}

fn dependencies(root: &Path, prod: bool) -> Result {
    let doc = manifest(root)?;
    let app = dependency(&doc, "dependencies", "onrush").ok_or("missing onrush dependency")?;
    if let Some(test) = dependency(&doc, "dev-dependencies", "onrush-test")
        && pin(app) != pin(test)
    {
        return Err("onrush and onrush-test use different pins".into());
    }
    if app.get("git").is_some() && (pin(app).is_none() || app.get("branch").is_some()) {
        return Err("pin onrush to a revision or a release tag".into());
    }
    if let Some(msg) = crate::pin_mismatch(
        &read(&root.join("Cargo.toml"))?,
        &crate::release_tag(),
        &generators::release_revision(),
    ) {
        return Err(msg);
    }
    let lock = root.join("Cargo.lock");
    if lock.exists() {
        let lock: toml::Table = read(&lock)?
            .parse()
            .map_err(|_: toml::de::Error| "invalid Cargo.lock")?;
        let packages = lock
            .get("package")
            .and_then(|p| p.as_array())
            .ok_or("missing package list in Cargo.lock")?;
        if !packages.iter().any(|p| {
            p.get("name").and_then(|n| n.as_str()) == Some("onrush")
                && match pin(app) {
                    Some(("version", version)) => {
                        p.get("version").and_then(|v| v.as_str()) == Some(version)
                    }
                    Some(("rev", rev)) => p
                        .get("source")
                        .and_then(|s| s.as_str())
                        .and_then(|s| s.rsplit_once('#'))
                        .is_some_and(|(_, hash)| hash.starts_with(rev)),
                    _ => true,
                }
        }) {
            return Err("Cargo.lock is missing onrush or uses another revision".into());
        }
    } else if prod {
        return Err("missing Cargo.lock".into());
    }
    Ok(())
}

fn config(root: &Path, prod: bool) -> Result {
    // Do not echo configuration errors that could contain a credential or a database URL.
    let config = if prod {onrush_core::Config::from_env()} else {onrush_core::Config::from_env_for_local_dev()}
        .map_err(|_|"invalid environment, check RUSH_ENV, RUSH_HOST, SECRET_KEY_BASE, PORT and RUSH_TIME_ZONE")?;
    config
        .validate()
        .map_err(|_| "invalid runtime configuration")?;
    if prod {
        if !config.environment.is_prod() {
            return Err("set RUSH_ENV=production".into());
        }
        let origin = std::env::var("RUSH_HOST").unwrap_or_default();
        if !reqwest::Url::parse(&origin).is_ok_and(|u| {
            u.scheme() == "https"
                && u.host().is_some()
                && u.username().is_empty()
                && u.password().is_none()
                && u.path() == "/"
                && u.query().is_none()
                && u.fragment().is_none()
        }) {
            return Err("set RUSH_HOST to the public HTTPS origin".into());
        }
        let url = std::env::var("DATABASE_URL").map_err(|_| "set DATABASE_URL")?;
        let expected = if idkind::resolve_database(root)?.is_postgres() {
            "postgres"
        } else {
            "sqlite"
        };
        if crate::dialect_of_url(&url) != Some(expected)
            || config.require_persistent_database().is_err()
            || url.ends_with(':')
        {
            return Err(format!("expected a persistent {expected} DATABASE_URL"));
        }
    }
    Ok(())
}

fn migrations(root: &Path) -> Result {
    let dialect = if idkind::resolve_database(root)?.is_postgres() {
        "postgres"
    } else {
        "sqlite"
    };
    let dir = crate::migrations_dir_in(root, dialect);
    if !dir.is_dir() {
        if crate::app_runs_migrations(root) {
            return Err(format!("missing {}", dir.display()));
        }
        return Ok(());
    }
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_none_or(|x| x != "sql") {
            continue;
        }
        if let Some(stem) = path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .strip_suffix(".down.sql")
        {
            if !path.with_file_name(format!("{stem}.sql")).is_file() {
                return Err(format!("orphan rollback {}", path.display()));
            }
        } else if read(&path)?
            .lines()
            .all(|l| l.trim().is_empty() || l.trim_start().starts_with("--"))
        {
            return Err(format!("empty migration {}", path.display()));
        }
    }
    Ok(())
}

fn templates(root: &Path) -> Result {
    for file in app_files(root)? {
        if file.starts_with("templates/") && i18n::is_template(Path::new(&file)) {
            let source = read(&root.join(&file))?;
            minijinja::machinery::parse(&source, &file, Default::default(), Default::default())
                .map_err(|e| format!("{file}: {e}"))?;
        }
    }
    Ok(())
}

fn assets(root: &Path, required: bool) -> Result {
    let dir = root.join("static");
    let vendor_file = root.join("rush-assets.json");
    if vendor_file.exists() {
        let list: vendor::VendorFile = serde_json::from_str(&read(&vendor_file)?)
            .map_err(|e| format!("rush-assets.json: {e}"))?;
        for entry in list.asset {
            vendor::validate_dest(&entry.dest, "rush-assets.json")?;
            let bytes =
                fs::read(root.join(&entry.dest)).map_err(|_| format!("missing {}", entry.dest))?;
            if vendor::checksum_of(&bytes) != entry.checksum {
                return Err(format!("checksum mismatch: {}", entry.dest));
            }
        }
    }
    // Accept either a plain HTML link or the asset helper. Dynamic URLs are not statically knowable.
    let url=regex::Regex::new(r#"(?i)(?:\basset\s*\(\s*|\b(?:src|href|poster)\s*=\s*)["'](/static/[^"'{}?#\n]+)(?:[?#][^"'{}]*)?["']"#).unwrap();
    for file in app_files(root)? {
        if !file.starts_with("templates/") || !i18n::is_template(Path::new(&file)) {
            continue;
        }
        let text = read(&root.join(&file))?;
        for c in url.captures_iter(&text) {
            let path = &c[1][1..];
            if path.split('/').any(|p| p.starts_with('.')) || !root.join(path).is_file() {
                return Err(format!("{file}: missing or private asset {path}"));
            }
        }
    }
    if required || dir.join(".rush-digest").exists() {
        onrush_view::assets::digest::check(&dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn check_assets(args: &[String]) -> Result {
    if wants_help(args) {
        println!("rush assets check");
        return Ok(());
    }
    if !args.is_empty() {
        return Err("usage: rush assets check".into());
    }
    assets(&find_app_root()?, true)?;
    println!("Asset references, vendor pins and digest OK");
    Ok(())
}

pub fn doctor(args: &[String]) -> Result {
    const HELP: &str = "rush doctor [--production] [--database]";
    if wants_help(args) {
        println!("{HELP}");
        return Ok(());
    }
    let (prod, rest) = crate::wiring::take_flag(args, "--production");
    let (database, rest) = crate::wiring::take_flag(&rest, "--database");
    if !rest.is_empty() {
        return Err(HELP.into());
    }
    let root = find_app_root()?;
    inspect(&root, prod)?;
    if database {
        crate::ensure_db_hook(&root, "doctor --database")?;
        if let Some(path) = crate::database_url(&root).strip_prefix("sqlite:") {
            crate::sqlite::open(Path::new(path), false).map_err(|e| e.to_string())?;
        }
        crate::delegate_to_app(&root, &["db", "check"], &[])?;
    }
    Ok(())
}

fn inspect(root: &Path, prod: bool) -> Result {
    let mut failures = 0;
    for (label, result) in [
        ("Configuration", config(root, prod)),
        ("Dependencies", dependencies(root, prod)),
        ("Migration files", migrations(root)),
        ("Template syntax", templates(root)),
        (
            "Translations",
            if root.join("locales/.onrush.json").exists() {
                i18n::check(root)
            } else if read(&root.join("src/lib.rs"))
                .unwrap_or_default()
                .contains(".locales(")
            {
                Err("missing locales/.onrush.json, run rush i18n init".into())
            } else {
                Ok(())
            },
        ),
        ("Assets", assets(root, prod && root.join("static").exists())),
    ] {
        match result {
            Ok(()) => println!("ok   {label}"),
            Err(e) => {
                failures += 1;
                println!("FAIL {label}: {e}");
            }
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!("{failures} checks failed"))
    }
}

/// Write only to an optional new comparison folder. Never replace application files.
pub fn upgrade(args: &[String]) -> Result {
    const HELP: &str = "rush upgrade [--out <new-directory> | --patch-from <previous-scaffold> | --apply-pins]\nPreview by default. --apply-pins updates Cargo.toml only.";
    if wants_help(args) {
        println!("{HELP}");
        return Ok(());
    }
    let out = match args {
        [] => None,
        [flag, path] if flag == "--patch-from" && !path.starts_with("--") => {
            return patch::print(&find_app_root()?, Path::new(path));
        }
        [flag] if flag == "--apply-pins" => return upgrade_pins::apply(&find_app_root()?),
        [flag, path] if flag == "--out" && !path.starts_with("--") => Some(Path::new(path)),
        _ => return Err(HELP.into()),
    };
    preview(&find_app_root()?, out)
}

fn preview(root: &Path, out: Option<&Path>) -> Result {
    let name = name(root)?;
    let (id, db) = idkind::resolve_app(None, root)?;
    let app = manifest(root)?;
    let revision = generators::release_revision();
    println!("Preview {} at {revision}", crate::release_tag());
    for (section, dep) in [
        ("dependencies", "onrush"),
        ("dev-dependencies", "onrush-test"),
    ] {
        if let Some(value) = dependency(&app, section, dep) {
            if let Some((kind, old)) = pin(value) {
                if kind == "version" {
                    println!("{dep}: version {old} -> {}", env!("CARGO_PKG_VERSION"));
                } else {
                    println!("{dep}: {kind} {old} -> rev {revision}");
                }
            } else {
                println!("{dep}: manual dependency (keep the existing source)");
            }
        }
    }
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    crate::write_files(scratch.path(), &generators::scaffold_app(&name, id, db))?;
    let fresh = scratch.path().join(&name);
    for rel in app_files(&fresh)? {
        let current = root.join(&rel);
        let status = if !current.exists() {
            "missing"
        } else if fs::read(current).map_err(|e| e.to_string())?
            != fs::read(fresh.join(&rel)).map_err(|e| e.to_string())?
        {
            "review"
        } else {
            continue;
        };
        println!("{status} {rel}");
    }
    if let Some(dest) = out {
        fs::create_dir(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        for file in app_files(&fresh)? {
            let target = dest.join(&file);
            fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::copy(fresh.join(&file), target).map_err(|e| e.to_string())?;
        }
    }
    println!(
        "Review includes custom edits. Compare with --out. Run rush upgrade --apply-pins for exact Onrush versions or Git pins, then cargo check and cargo test --locked."
    );
    Ok(())
}

pub fn deployment(args: &[String]) -> Result {
    const HELP: &str = "rush gen deployment [--dry-run]";
    if wants_help(args) {
        println!("{HELP}");
        return Ok(());
    }
    let (dry, rest) = crate::wiring::take_flag(args, "--dry-run");
    if !rest.is_empty() {
        return Err(HELP.into());
    }
    if dry {
        return crate::dry_run("deployment", find_app_root, |find| {
            generate_deployment(&find()?)
        });
    }
    generate_deployment(&find_app_root()?)
}

fn generate_deployment(root: &Path) -> Result {
    let name = name(root)?;
    if root.join("deploy").is_symlink() {
        return Err("refusing to write through deploy symlink".into());
    }
    let pg = idkind::resolve_database(root)?.is_postgres();
    let preamble = "#!/bin/sh\nset -eu\ncd \"$(dirname \"$0\")/..\"\n";
    let backup = if pg {
        r#"# Use libpq settings for the same database, keeping credentials off the command line.
: "${PGDATABASE:?set PGDATABASE and matching libpq credentials}"
pg_dump --format=custom --file="$snapshot/database.dump"
pg_restore --list "$snapshot/database.dump" >/dev/null"#
    } else {
        r#": "${DATABASE_URL:?set DATABASE_URL}"
rush db backup "$snapshot/database.sqlite3""#
    };
    let files = [
        (
            "deploy/README.md".into(),
            format!(
                r#"# Deploy {name} on one host

- Use the matching rush CLI and a committed Cargo.lock. Build in a fresh release directory.
- Configure RUSH_ENV=production, RUSH_HOST (the public HTTPS origin), SECRET_KEY_BASE from rush gen secret, DATABASE_URL and an absolute BACKUP_DIR outside the app. Keep secrets outside Git. Set BIND_IP and PORT for the local reverse proxy.
- Run sh deploy/build.sh. Keep templates, static including .rush-digest, locales and migrations with the binary.
- For an existing database run sh deploy/backup.sh before switching. Test a restore separately, keep a second copy off the host and schedule regular snapshots. {restore}
- Review pending migrations with rush db status. Follow the app's migration policy and stop old writers before incompatible changes.
- Start sh deploy/start.sh under a supervisor with the same environment. Run sh deploy/health.sh and check the public origin separately.
- If the health check fails, stop the new process. Switch back only when the schema is compatible. Rehearse any database recovery away from the live database.
"#,
                restore = if pg {
                    "Point PGDATABASE and the other libpq settings at the same database. Inspect the dump with pg_restore."
                } else {
                    "Use rush db rehearse on a copy of the snapshot."
                }
            ),
        ),
        (
            "deploy/build.sh".into(),
            format!(
                "{preamble}cargo build --locked --release --bin {name}\nif [ -d static ]; then rush assets digest; fi\n"
            ),
        ),
        (
            "deploy/start.sh".into(),
            format!(
                "{preamble}rush doctor --production\nexec \"${{CARGO_TARGET_DIR:-target}}/release/{name}\"\n"
            ),
        ),
        (
            "deploy/health.sh".into(),
            format!(
                "{preamble}exec curl --fail --silent --show-error --max-time 5 \"http://127.0.0.1:${{PORT:-4321}}/health\"\n"
            ),
        ),
        (
            "deploy/backup.sh".into(),
            format!(
                r#"{preamble}umask 077
case "${{BACKUP_DIR:-}}" in /*) ;; *) echo "Set an absolute BACKUP_DIR" >&2; exit 1 ;; esac
mkdir -p "$BACKUP_DIR"
snapshot=$(mktemp -d "$BACKUP_DIR/{name}-$(date -u +%Y%m%dT%H%M%SZ)-XXXXXX")
{backup}
touch "$snapshot/complete"
printf '%s\n' "$snapshot"
"#
            ),
        ),
    ];
    crate::write_files(root, &files)?;
    println!("See deploy/README.md for the release checklist");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn app() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname=\"loans\"\n[dependencies]\nonrush={path=\"../onrush\"}\n",
        )
        .unwrap();
        dir
    }
    #[test]
    fn checks_find_bad_files_and_never_change_them() {
        let dir = app();
        let root = dir.path();
        for folder in ["templates", "static", "migrations"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        fs::write(
            root.join("templates/view.html"),
            "{{ asset('/static/book.css') }}",
        )
        .unwrap();
        assert!(assets(root, false).is_err());
        fs::write(root.join("static/book.css"), "p{}").unwrap();
        assets(root, false).unwrap();
        assert!(assets(root, true).is_err());
        onrush_view::assets::digest::digest(root.join("static")).unwrap();
        assets(root, true).unwrap();
        fs::write(root.join("migrations/01.down.sql"), "DROP TABLE loans;").unwrap();
        assert!(migrations(root).is_err());
        fs::write(root.join("templates/view.html"), "{% if open %}").unwrap();
        assert!(templates(root).is_err());
    }
    #[test]
    fn upgrades_and_scripts_preserve_existing_work() {
        let dir = app();
        let root = dir.path();
        let before = read(&root.join("Cargo.toml")).unwrap();
        let out = root.join("preview");
        preview(root, Some(&out)).unwrap();
        assert!(out.join("src/lib.rs").exists());
        assert!(preview(root, Some(&out)).is_err());
        assert_eq!(before, read(&root.join("Cargo.toml")).unwrap());
        generate_deployment(root).unwrap();
        assert!(
            read(&root.join("deploy/backup.sh"))
                .unwrap()
                .contains("rush db backup")
        );
        assert!(generate_deployment(root).is_err());
        let pg = app();
        fs::write(
            pg.path().join("Cargo.toml"),
            format!("{before}[package.metadata.onrush]\ndatabase=\"postgres\"\n"),
        )
        .unwrap();
        generate_deployment(pg.path()).unwrap();
        assert!(
            read(&pg.path().join("deploy/backup.sh"))
                .unwrap()
                .contains("pg_dump")
        );
    }
}
