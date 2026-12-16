//! Change only the source selectors of the scaffold's direct dependencies.
use super::{Result, read};
use std::{fs, io::Write, path::Path};

const SOURCES: [&str; 2] = [
    "https://github.com/onrush-rs/onrush",
    "https://github.com/onrush-rs/onrush.git",
];

// A target-specific or renamed dependency can keep a second copy of the
// framework in the app. Leave the whole manifest alone in that case.
fn check_layout(root: &dyn toml_edit::TableLike, target: bool) -> Result {
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(deps) = root.get(section).and_then(|item| item.as_table_like()) else {
            continue;
        };
        for (key, entry) in deps.iter() {
            let name = entry
                .get("package")
                .and_then(|item| item.as_str())
                .unwrap_or(key);
            let expected = match name {
                "onrush" => "dependencies",
                "onrush-test" => "dev-dependencies",
                _ => continue,
            };
            if target || section != expected || key != name {
                return Err(format!(
                    "Review {name} manually. Only direct [{expected}] entries named {name} can be updated."
                ));
            }
        }
    }
    Ok(())
}

fn updated(source: &str, revision: &str) -> Result<String> {
    // Use source spans so comments, CRLF and unrelated TOML survive byte for byte.
    let doc = toml_edit::Document::parse(source).map_err(|_| "cannot parse Cargo.toml")?;
    check_layout(doc.as_table(), false)?;
    if let Some(targets) = doc
        .as_table()
        .get("target")
        .and_then(|item| item.as_table_like())
    {
        for (_, target) in targets.iter() {
            if let Some(table) = target.as_table_like() {
                check_layout(table, true)?;
            }
        }
    }
    let mut edits = Vec::new();
    let mut git_source = None;
    for (section, name) in [
        ("dependencies", "onrush"),
        ("dev-dependencies", "onrush-test"),
    ] {
        let deps = doc
            .as_table()
            .get(section)
            .and_then(|item| item.as_table_like());
        let manual = || {
            format!(
                "Review {name} manually. Expected an exact crates.io version or a direct Git dependency on https://github.com/onrush-rs/onrush with one rev, tag or branch."
            )
        };
        let Some(dep) = deps.and_then(|table| table.get(name)) else {
            if name == "onrush-test" {
                continue;
            }
            return Err(manual());
        };
        let git = dep.get("git").is_some();
        if git_source.replace(git).is_some_and(|prev| prev != git)
            || ["workspace", "path", "registry", "registry-index", "package"]
                .iter()
                .any(|key| dep.get(key).is_some())
        {
            return Err(manual());
        }
        if !git {
            let version = dep.get("version").unwrap_or(dep);
            let old = version
                .as_str()
                .and_then(|v| v.strip_prefix('='))
                .ok_or_else(manual)?;
            if old != env!("CARGO_PKG_VERSION") {
                edits.push((
                    version.span().ok_or_else(manual)?,
                    format!("\"={}\"", env!("CARGO_PKG_VERSION")),
                ));
            }
            continue;
        }
        let table = dep.as_table_like().ok_or_else(manual)?;
        let url = table
            .get("git")
            .and_then(|item| item.as_str())
            .ok_or_else(manual)?;
        if !SOURCES.contains(&url) || table.contains_key("version") {
            return Err(manual());
        }
        let mut selectors = ["rev", "tag", "branch"]
            .into_iter()
            .filter_map(|key| table.get_key_value(key));
        let (key, value) = selectors.next().ok_or_else(manual)?;
        if selectors.next().is_some() || value.as_str().is_none() {
            return Err(manual());
        }
        if key.get() != "rev" {
            edits.push((key.span().ok_or_else(manual)?, "rev".to_owned()));
        } else if value.as_str() == Some(revision) {
            continue;
        }
        edits.push((value.span().ok_or_else(manual)?, format!("\"{revision}\"")));
    }
    let mut next = source.to_owned();
    edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
    for (span, value) in edits {
        next.replace_range(span, &value);
    }
    next.parse::<toml::Table>()
        .map_err(|_| "invalid result, leaving Cargo.toml alone")?;
    Ok(next)
}

/// Validate the entire pair before replacing the manifest once. Cargo owns the lockfile.
pub(super) fn apply(root: &Path) -> Result {
    let path = root.join("Cargo.toml");
    let metadata = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.permissions().readonly() {
        return Err("Expected a writable Cargo.toml file. Symlinks need manual review.".into());
    }
    let before = read(&path)?;
    let revision = crate::generators::release_revision();
    let after = updated(&before, &revision)?;
    if before == after {
        println!("Cargo.toml already matches this CLI.");
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(|e| e.to_string())?;
    temp.write_all(after.as_bytes())
        .map_err(|e| e.to_string())?;
    temp.as_file()
        .set_permissions(metadata.permissions())
        .map_err(|e| e.to_string())?;
    if path.is_symlink() || read(&path)? != before {
        return Err("Cargo.toml changed during the upgrade. Review it and try again.".into());
    }
    temp.persist(&path).map_err(|e| e.to_string())?;
    println!(
        "Updated Onrush pins in Cargo.toml. Run cargo check to refresh Cargo.lock, then cargo test --locked."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const OLD: &str = r#"[package]
name = "orders"
version = "0.1.0"
[dependencies]
# tag = "old-example" is an example.
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "old-release", features = ["auth", "json"] } # main
other = { git = "https://example.com/other", rev = "abc" }
[dev-dependencies.onrush-test]
git = 'https://github.com/onrush-rs/onrush.git'
branch  = 'main' # tests
"#;

    #[test]
    fn registry_updates_preserve_features_and_reject_mixed_sources() {
        let input = "[dependencies]\nonrush = { version = \"=0.1.0\", features = ['auth'] } # app\n[dev-dependencies]\nonrush-test = \"=0.1.0\"\n";
        let wanted = input.replace("=0.1.0", &format!("={}", env!("CARGO_PKG_VERSION")));
        assert_eq!(updated(input, "abcd").unwrap(), wanted);
        assert_eq!(updated(&wanted, "abcd").unwrap(), wanted);
        assert!(updated(&input.replace("=0.1.0", "0.1"), "abcd").is_err());
        assert!(
            updated(
                &input.replace("version =", "path = '../app', version ="),
                "abcd"
            )
            .is_err()
        );
        assert!(
            updated(
                &input.replace("version =", "registry = 'other', version ="),
                "abcd"
            )
            .is_err()
        );
    }

    #[test]
    fn updates_only_the_pin_spans_and_preserves_line_endings() {
        let input = OLD.replace('\n', "\r\n");
        let rev = crate::generators::release_revision();
        let wanted = input
            .replace("tag = \"old-release\"", &format!("rev = \"{rev}\""))
            .replace("branch  = 'main'", &format!("rev  = \"{rev}\""));
        assert_eq!(updated(&input, &rev).unwrap(), wanted);
        assert_eq!(updated(&wanted, &rev).unwrap(), wanted);
    }

    #[test]
    fn updates_a_direct_revision_without_adding_a_test_dependency() {
        let source = "[dependencies]\nonrush.git='https://github.com/onrush-rs/onrush'\nonrush.rev='abcdef'\n";
        assert_eq!(
            updated(source, "deadbeef").unwrap(),
            source.replace("'abcdef'", "\"deadbeef\"")
        );
    }

    #[test]
    fn invalid_second_dependency_never_leaves_a_half_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = root.join("Cargo.toml");
        let lock = root.join("Cargo.lock");
        fs::write(&lock, "keep").unwrap();
        for bad in [
            OLD.replace("onrush-rs/onrush.git", "fork/onrush.git"),
            OLD.replace("branch  = 'main'", "tag='old-release'\nrev='abcdef'"),
            OLD.replace("branch  = 'main'", "path = '../onrush-test'"),
            OLD.replace("branch  = 'main'", "workspace = true"),
            OLD.replace("branch  = 'main'", "rev = 3"),
            OLD.replace(
                "dev-dependencies.onrush-test]",
                "dev-dependencies.helper]\npackage='onrush-test'",
            ),
            OLD.replace("branch  = 'main'", ""),
            OLD.replace("dev-dependencies.onrush-test]", "dependencies.onrush-test]"),
            format!("{OLD}[target.'cfg(unix)'.dependencies]\nonrush = '1'\n"),
        ] {
            fs::write(&manifest, &bad).unwrap();
            assert!(apply(root).is_err());
            assert_eq!(read(&manifest).unwrap(), bad);
        }
        fs::write(&manifest, OLD).unwrap();
        apply(root).unwrap();
        assert_eq!(
            read(&manifest).unwrap(),
            updated(OLD, &crate::generators::release_revision()).unwrap()
        );
        assert_eq!(read(&lock).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_manifest_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("other.toml");
        fs::write(&target, OLD).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("Cargo.toml")).unwrap();
        assert!(apply(dir.path()).is_err());
        assert_eq!(read(&target).unwrap(), OLD);
    }
}
