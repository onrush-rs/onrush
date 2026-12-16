//! Compare two clean scaffolds, then merge those changes onto a scratch
//! copy of the user's files. Only a reviewable diff goes to stdout.
use super::{Result, app_files, generators, idkind, name};
use std::{fs, io::Write, path::Path, process::Command};

pub(super) fn print(root: &Path, previous: &Path) -> Result {
    let package = name(root)?;
    if previous.is_symlink()
        || previous.join("Cargo.toml").is_symlink()
        || previous.canonicalize().map_err(|e| e.to_string())?
            == root.canonicalize().map_err(|e| e.to_string())?
        || name(previous)? != package
    {
        return Err("Supply a separate, clean previous scaffold for this package".into());
    }
    let (id, db) = idkind::resolve_app(None, root)?;
    if idkind::resolve_app(None, previous)? != (id, db) {
        return Err("Supply the previous scaffold with the same database and key type".into());
    }
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    crate::write_files(tmp.path(), &generators::scaffold_app(&package, id, db))?;
    let patch = diff(root, previous, &tmp.path().join(package))?;
    std::io::stdout()
        .write_all(&patch)
        .map_err(|e| e.to_string())
}

fn regular(root: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let mut file = root.to_owned();
    for component in Path::new(rel) {
        file.push(component);
        if file.is_symlink() {
            return Err(format!("Refusing symlink {}", file.display()));
        }
    }
    match fs::metadata(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() => fs::read(file).map(Some).map_err(|e| e.to_string()),
        _ => Err(format!("Expected a regular file at {}", file.display())),
    }
}

fn diff(root: &Path, old: &Path, fresh: &Path) -> Result<Vec<u8>> {
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = tmp.path();
    let write = |path: &Path, data: &[u8]| -> Result {
        fs::create_dir_all(path.parent().unwrap())
            .and_then(|_| fs::write(path, data))
            .map_err(|e| e.to_string())
    };
    let mut changed = false;
    for rel in app_files(fresh)? {
        // The CLI's fresh scaffold defines the allowlist. Never infer deletions
        // from the absence of an application file in a newer scaffold.
        let new = fs::read(fresh.join(&rel)).map_err(|e| e.to_string())?;
        let base = regular(old, &rel)?;
        if base.as_ref() == Some(&new) {
            continue;
        }
        let current = regular(root, &rel)?;
        if current.as_ref() == Some(&new) {
            continue;
        }
        let proposed = match (&base, &current) {
            (None, None) => new,
            (Some(base), Some(local)) if base == local => new,
            (Some(base), Some(local)) => {
                write(&dir.join("local"), local)?;
                write(&dir.join("base"), base)?;
                write(&dir.join("fresh"), &new)?;
                let merge = Command::new("git")
                    .current_dir(dir)
                    .args(["merge-file", "-p", "local", "base", "fresh"])
                    .output()
                    .map_err(|e| e.to_string())?;
                match merge.status.code() {
                    Some(0) => merge.stdout,
                    Some(1..=127) => {
                        eprintln!("Review manually (overlapping edits): {rel}");
                        continue;
                    }
                    _ => return Err(format!("Could not compare {rel}")),
                }
            }
            _ => {
                eprintln!("Review manually (local addition or deletion): {rel}");
                continue;
            }
        };
        if current.as_ref() == Some(&proposed) {
            continue;
        }
        if let Some(local) = current {
            write(&dir.join("a").join(&rel), &local)?;
        }
        write(&dir.join("b").join(&rel), &proposed)?;
        changed = true;
    }
    if !changed {
        return Ok(Vec::new());
    }
    fs::create_dir_all(dir.join("a")).map_err(|e| e.to_string())?;
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "diff",
            "--no-index",
            "--no-prefix",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "a",
            "b",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    match output.status.code() {
        Some(0 | 1) => Ok(output.stdout),
        _ => Err(String::from_utf8_lossy(&output.stderr).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_local_changes_and_skips_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let [root, old, fresh] = ["app", "old", "new"].map(|p| tmp.path().join(p));
        for dir in [&root, &old, &fresh] {
            fs::create_dir(dir).unwrap();
        }
        for (dir, first, last) in [
            (&root, "mine", "old"),
            (&old, "base", "old"),
            (&fresh, "base", "new"),
        ] {
            fs::write(dir.join("file"), format!("{first}\na\nb\nc\nd\n{last}\n")).unwrap();
            fs::write(dir.join("overlap"), format!("{first}-{last}\n")).unwrap();
        }
        fs::write(fresh.join("added"), "from scaffold\n").unwrap();
        let patch = diff(&root, &old, &fresh).unwrap();
        assert!(!String::from_utf8_lossy(&patch).contains("overlap"));
        assert!(!root.join("added").exists());
        let file = tmp.path().join("changes.patch");
        fs::write(&file, patch).unwrap();
        assert!(
            Command::new("git")
                .current_dir(&root)
                .arg("apply")
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            fs::read_to_string(root.join("file")).unwrap(),
            "mine\na\nb\nc\nd\nnew\n"
        );
        assert!(root.join("added").exists());
    }
}
