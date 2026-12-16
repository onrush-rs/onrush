//! SQLite file operations. Never create a missing source or replace a destination.
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, backup::Backup};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn run(args: &[String]) -> std::result::Result<(), String> {
    execute(args).map_err(|error| format!("db {}: {error}", args[0]))
}

fn execute(args: &[String]) -> Result<()> {
    match args {
        [cmd, source, rest @ ..] if cmd == "rehearse" => {
            let dest = match rest {
                [] => None,
                [flag, path] if flag == "--to" => Some(Path::new(path)),
                _ => return Err("usage: rush db rehearse <backup> [--to <new-file>]".into()),
            };
            let root = super::find_app_root()?;
            rehearse(Path::new(source), &super::migrations_dir_in(&root, "sqlite"), dest)?;
        }
        [cmd, dest] if cmd == "backup" => {
            let source = app_database()?;
            copy(&source, Path::new(dest))?;
            println!("Verified backup written to {dest}");
        }
        [cmd, source, flag, dest] if cmd == "restore" && flag == "--to" => {
            copy(Path::new(source), Path::new(dest))?;
            println!("Verified restore written to {dest}");
        }
        [cmd, source] if cmd == "verify" => {
            verify(Path::new(source))?;
            println!("SQLite integrity and foreign keys OK");
        }
        [cmd, operation] if cmd == "maintenance" => {
            let path = app_database()?;
            maintain(&path, operation)?;
            println!("SQLite {operation} completed");
        }
        _ => return Err("usage: rush db backup <file> | rehearse <backup> [--to <new-file>] | verify <file> | restore <file> --to <new-file> | maintenance <optimize|checkpoint|vacuum>".into()),
    }
    Ok(())
}

fn app_database() -> Result<PathBuf> {
    let root = super::find_app_root()?;
    let url = super::database_url(&root);
    let path = url
        .strip_prefix("sqlite:")
        .filter(|p| !p.is_empty() && *p != ":memory:" && !p.contains('?'))
        .ok_or("requires a file-backed SQLite DATABASE_URL")?;
    Ok(PathBuf::from(path))
}

pub(super) fn open(path: &Path, write: bool) -> Result<Connection> {
    let metadata =
        fs::metadata(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("expected a nonempty SQLite database file".into());
    }
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, flags)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "trusted_schema", false)?;
    Ok(db)
}

fn verify(path: &Path) -> Result<()> {
    let mut db = open(path, false)?;
    let tx = db.transaction()?;
    let check: String = tx.query_one("PRAGMA integrity_check", [], |row| row.get(0))?;
    if check != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    if tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err("SQLite foreign key check failed".into());
    }
    tx.commit()?;
    Ok(())
}

fn require_unused(path: &Path) -> Result<()> {
    // An orphaned journal or WAL under the new name could be replayed on first open.
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = path.as_os_str().to_owned();
        candidate.push(suffix);
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => {
                return Err(
                    format!("refusing to overwrite {}", Path::new(&candidate).display()).into(),
                );
            }
        }
    }
    Ok(())
}

fn copy(source: &Path, dest: &Path) -> Result<()> {
    require_unused(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Stage alongside the destination. TempDir removes SQLite sidecars on every exit.
    let dir = tempfile::Builder::new()
        .prefix(".rush-backup-")
        .tempdir_in(parent)?;
    let staged = dir.path().join("snapshot.db");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
    }
    {
        let mut db = open(source, false)?;
        let tx = db.transaction()?;
        // Pin one read snapshot so concurrent commits cannot restart the backup forever.
        let pages: i64 = tx.query_one("PRAGMA page_count", [], |row| row.get(0))?;
        if pages == 0 {
            return Err("empty database".into());
        }
        let mut output = Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        {
            use rusqlite::backup::StepResult;
            let backup = Backup::new(&tx, &mut output)?;
            loop {
                match backup.step(256)? {
                    StepResult::Done => break,
                    StepResult::More => continue,
                    _ => return Err("SQLite backup is busy or locked, retry later".into()),
                }
            }
        }
        tx.commit()?;
        // The published file must stand alone even when the live app uses WAL.
        let mode: String = output.query_one("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err("could not produce a standalone database".into());
        }
        output.close().map_err(|(_, e)| e)?;
    }
    verify(&staged)?;
    fs::File::open(&staged)?.sync_all()?;
    require_unused(dest)?;
    // Atomic no-clobber publication, even if a second process won the name.
    fs::hard_link(&staged, dest)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Run the same migration engine as `rush db migrate` on a private copy.
/// Never read DATABASE_URL here. Publish only a fully verified result.
fn rehearse(source: &Path, migrations: &Path, dest: Option<&Path>) -> Result<()> {
    if !migrations.is_dir() {
        return Err(format!("missing migrations directory {}", migrations.display()).into());
    }
    if let Some(path) = dest {
        require_unused(path)?;
    }
    let dir = tempfile::Builder::new()
        .prefix("rush-rehearse-")
        .tempdir()?;
    let scratch = dir.path().join("trial.db");
    copy(source, &scratch)?;
    let path = scratch
        .to_str()
        .filter(|s| !s.contains(['?', '#']))
        .ok_or("invalid temporary SQLite path")?;
    let result = tokio::runtime::Runtime::new()?
        .block_on(async {
            let repo = onrush_orm::Repo::builder()
                .connect(&format!("sqlite:{path}"))
                .await?;
            onrush_orm::migrations::migrate(&repo, migrations).await
        })
        .map_err(|error| onrush_orm::migrations::cli_message(&error))?;
    verify(&scratch)?;
    if let Some(path) = dest {
        copy(&scratch, path)?;
        println!("Verified rehearsal written to {}", path.display());
    }
    for version in &result.applied {
        println!("Rehearsed {version}");
    }
    println!(
        "{} applied on a copy, {} already applied. SQLite integrity and foreign keys OK.",
        result.applied.len(),
        result.previously_applied
    );
    Ok(())
}

fn maintain(path: &Path, operation: &str) -> Result<()> {
    let db = open(path, true)?;
    match operation {
        "optimize" => db.execute_batch("PRAGMA optimize=0x10002")?,
        "checkpoint" => {
            let (busy, pages): (i64, i64) =
                db.query_one("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            if pages < 0 {
                return Err("checkpoint requires WAL mode".into());
            }
            if busy != 0 {
                return Err("checkpoint blocked by another connection".into());
            }
        }
        "vacuum" => db.execute_batch("VACUUM")?,
        _ => return Err("choose optimize, checkpoint or vacuum".into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rehearsal_only_publishes_a_verified_copy() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("snapshot.db");
        let target = root.path().join("result.db");
        let sql = root.path().join("001_add.sql");
        Connection::open(&source)?
            .execute_batch("CREATE TABLE a(x TEXT); INSERT INTO a VALUES ('kept');")?;
        let original = fs::read(&source)?;
        fs::write(&sql, "ALTER TABLE a ADD COLUMN y INTEGER DEFAULT 2;")?;
        rehearse(&source, root.path(), None)?;
        rehearse(&source, root.path(), Some(&target))?;
        let value: i64 =
            open(&target, false)?.query_one("SELECT y FROM a WHERE x='kept'", [], |r| r.get(0))?;
        assert_eq!(value, 2);
        assert!(rehearse(&source, root.path(), Some(&target)).is_err());
        let failed = root.path().join("failed.db");
        fs::write(
            root.path().join("002_bad.sql"),
            "INSERT INTO missing VALUES (1);",
        )?;
        assert!(rehearse(&source, root.path(), Some(&failed)).is_err());
        assert!(!failed.exists());
        assert_eq!(fs::read(&source)?, original);
        Ok(())
    }

    #[test]
    fn backup_reads_live_wal_and_restore_is_independent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("live.db");
        let archive = dir.path().join("archive.db");
        let restored = dir.path().join("restored.db");
        let live = Connection::open(&source)?;
        live.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE test(value TEXT); INSERT INTO test VALUES ('committed');
            BEGIN; INSERT INTO test VALUES ('in progress');",
        )?;
        assert!(dir.path().join("live.db-wal").metadata()?.len() > 0);
        copy(&source, &archive)?;
        live.execute_batch("COMMIT; DELETE FROM test;")?;
        verify(&archive)?;
        copy(&archive, &restored)?;
        let db = open(&restored, false)?;
        let row: String = db.query_one("SELECT value FROM test", [], |row| row.get(0))?;
        assert_eq!(row, "committed");
        drop(db);
        assert!(!dir.path().join("archive.db-wal").exists());
        assert!(!dir.path().join("restored.db-wal").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(archive.metadata()?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }

    #[test]
    fn failure_leaves_no_database_or_temporary_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("bad.db");
        let dest = dir.path().join("out.db");
        assert!(copy(&source, &dest).is_err());
        assert!(!source.exists());
        for data in ["", "not a database"] {
            fs::write(&source, data)?;
            assert!(verify(&source).is_err());
            assert!(copy(&source, &dest).is_err());
            assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        }
        fs::remove_file(&source)?;
        let db = Connection::open(&source)?;
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
            CREATE TABLE p(id INTEGER PRIMARY KEY);
            CREATE TABLE c(parent INTEGER REFERENCES p(id));
            INSERT INTO c VALUES(1);",
        )?;
        drop(db);
        assert!(
            verify(&source)
                .unwrap_err()
                .to_string()
                .contains("foreign key")
        );
        assert!(copy(&source, &dest).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn refuses_existing_database_and_orphaned_sidecars() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source");
        Connection::open(&source)?.execute_batch("CREATE TABLE t(id INTEGER)")?;
        assert!(copy(&source, &source).is_err());
        for suffix in ["", "-shm", "-wal", "-journal"] {
            let path = dir.path().join(format!("dest{suffix}"));
            fs::write(&path, "keep")?;
            assert!(copy(&source, &dir.path().join("dest")).is_err());
            assert_eq!(fs::read_to_string(&path)?, "keep");
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[test]
    fn maintenance_requires_an_existing_database_and_explicit_operation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("live.db");
        assert!(maintain(&source, "vacuum").is_err());
        assert!(!source.exists());
        Connection::open(&source)?.execute_batch("CREATE TABLE t(id INTEGER)")?;
        assert!(maintain(&source, "checkpoint").is_err());
        assert!(maintain(&source, "unknown").is_err());
        let live = Connection::open(&source)?;
        live.execute_batch("PRAGMA journal_mode=WAL; INSERT INTO t VALUES(1);")?;
        for operation in ["optimize", "vacuum", "checkpoint"] {
            maintain(&source, operation)?;
        }
        verify(&source)?;
        assert_eq!(
            live.query_one("SELECT id FROM t", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }
}
