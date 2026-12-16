//! A build publishes the manifest last. Previous files keep working until an explicit clean.
use super::{fingerprint_rel, register_mount};
use std::collections::{BTreeMap, HashMap};
use std::{fs, io, path::Path};

/// Private output below the source tree. The ordinary asset walker skips dot directories.
pub const DIRECTORY: &str = ".rush-digest";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Catalog {
    current: BTreeMap<String, String>,
    // Key by hashed path so several versions of a file can coexist.
    previous: BTreeMap<String, String>,
}

fn invalid(path: &Path) -> io::Error {
    io::Error::other(format!(
        "invalid digest path or content: {}",
        path.display()
    ))
}

fn check_path(root: &Path, name: &str) -> io::Result<()> {
    let mut path = root.to_path_buf();
    if path.is_symlink() {
        return Err(invalid(root));
    }
    for part in name.split('/') {
        if part.is_empty()
            || part.starts_with('.')
            || !part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err(invalid(Path::new(name)));
        }
        path.push(part);
        if path.is_symlink() {
            return Err(invalid(&path));
        }
    }
    Ok(())
}

impl Catalog {
    fn read(root: &Path) -> io::Result<Option<Self>> {
        check_path(root, "manifest.json")?;
        let path = root.join("manifest.json");
        let raw = match fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let catalog: Self = serde_json::from_slice(&raw)?;
        for (original, hashed) in catalog
            .current
            .iter()
            .chain(catalog.previous.iter().map(|(h, o)| (o, h)))
        {
            check_path(root, original)?;
            check_path(root, &format!("files/{hashed}"))?;
            let file = Path::new(hashed);
            let stem = if Path::new(original).extension().is_some() {
                file.file_stem()
            } else {
                file.file_name()
            };
            let hash = stem
                .and_then(|n| n.to_str())
                .and_then(|n| n.rsplit_once('-'))
                .map_or("", |(_, h)| h);
            if hash.len() != 16
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || fingerprint_rel(Path::new(original), hash) != *hashed
            {
                return Err(invalid(&path));
            }
        }
        Ok(Some(catalog))
    }
}

/// Register current URLs and return the physical names the router can cache immutably.
pub fn load(mount: &str, dir: &Path) -> io::Result<Option<HashMap<String, String>>> {
    let root = dir.join(DIRECTORY);
    let Some(catalog) = Catalog::read(&root)? else {
        return Ok(None);
    };
    let current: HashMap<_, _> = catalog.current.into_iter().map(|(o, h)| (h, o)).collect();
    let mut paths = HashMap::new();
    for hashed in current.keys().chain(catalog.previous.keys()) {
        let path = root.join("files").join(hashed);
        if !path.is_file() {
            return Err(invalid(&path));
        }
        paths.insert(hashed.clone(), hashed.clone());
    }
    register_mount(mount.trim_end_matches('/'), &current);
    Ok(Some(paths))
}

#[cfg(feature = "asset-digest")]
mod build {
    use super::super::digest_hex;
    use super::*;
    use std::io::Write;

    fn publish(path: &Path, bytes: &[u8]) -> io::Result<()> {
        if path.is_symlink() {
            return Err(invalid(path));
        }
        if fs::read(path).is_ok_and(|old| old == bytes) {
            return Ok(());
        }
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        file.persist(path)?;
        Ok(())
    }

    fn save(root: &Path, catalog: &Catalog) -> io::Result<()> {
        publish(
            &root.join("manifest.json"),
            &serde_json::to_vec_pretty(catalog)?,
        )
    }

    fn compressible(path: &Path) -> bool {
        matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("css" | "js" | "mjs" | "html" | "svg" | "json" | "xml" | "txt" | "wasm" | "map")
        )
    }

    /// Check the source list, hashes, retained versions and both compressed representations.
    /// This does no publishing, registration or cleanup.
    pub fn check(dir: impl AsRef<Path>) -> io::Result<usize> {
        use std::io::Read;
        let dir = dir.as_ref();
        let root = dir.join(DIRECTORY);
        let catalog = Catalog::read(&root)?
            .ok_or_else(|| io::Error::other("missing manifest, run rush assets digest"))?;
        let mut sources = HashMap::new();
        super::super::walk(dir, dir, &mut sources)?;
        for (hash, name) in &sources {
            if catalog.current.get(name) != Some(hash) {
                return Err(io::Error::other(format!(
                    "stale digest for {name}, run rush assets digest"
                )));
            }
        }
        for (name, hash) in &catalog.current {
            if !sources.contains_key(hash) || catalog.previous.contains_key(hash) {
                return Err(invalid(&dir.join(name)));
            }
        }
        for (hash, name) in sources.iter().chain(&catalog.previous) {
            let path = root.join("files").join(hash);
            let bytes = fs::read(&path).map_err(|_| invalid(&path))?;
            if fingerprint_rel(Path::new(name), &digest_hex(&bytes)) != *hash {
                return Err(invalid(&path));
            }
            if compressible(&path) {
                for ext in ["gz", "br"] {
                    check_path(&root, &format!("files/{hash}.{ext}"))?;
                    let compressed = path.with_added_extension(ext);
                    let file = fs::File::open(&compressed).map_err(|_| invalid(&compressed))?;
                    let decoder: Box<dyn Read> = if ext == "gz" {
                        Box::new(flate2::read::GzDecoder::new(file))
                    } else {
                        Box::new(brotli::Decompressor::new(file, 4096))
                    };
                    let mut decoded = Vec::new();
                    decoder
                        .take(bytes.len() as u64 + 1)
                        .read_to_end(&mut decoded)
                        .map_err(|_| invalid(&compressed))?;
                    if decoded != bytes {
                        return Err(invalid(&compressed));
                    }
                }
            }
        }
        Ok(sources.len())
    }

    /// Build physical copies of public files and precompress text assets.
    pub fn digest(dir: impl AsRef<Path>) -> io::Result<usize> {
        let dir = dir.as_ref();
        let root = dir.join(DIRECTORY);
        let mut catalog = Catalog::read(&root)?.unwrap_or_default();
        for (name, hashed) in std::mem::take(&mut catalog.current) {
            catalog.previous.insert(hashed, name);
        }
        let mut entries = HashMap::new();
        super::super::walk(dir, dir, &mut entries)?;
        for (hashed, name) in entries {
            check_path(dir, &name)?;
            check_path(&root, &format!("files/{hashed}"))?;
            let bytes = fs::read(dir.join(&name))?;
            if fingerprint_rel(Path::new(&name), &digest_hex(&bytes)) != hashed {
                return Err(invalid(&dir.join(&name)));
            }
            let out = root.join("files").join(&hashed);
            publish(&out, &bytes)?;
            if compressible(&out) {
                let mut gzip =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
                gzip.write_all(&bytes)?;
                publish(&out.with_added_extension("gz"), &gzip.finish()?)?;
                let mut br = Vec::new();
                brotli::CompressorWriter::new(&mut br, 4096, 6, 22).write_all(&bytes)?;
                publish(&out.with_added_extension("br"), &br)?;
            }
            catalog.previous.remove(&hashed);
            catalog.current.insert(name, hashed);
        }
        save(&root, &catalog)?;
        Ok(catalog.current.len())
    }

    /// Retire only old versions recorded by digest. Leave source files and the current build alone.
    pub fn clean(dir: impl AsRef<Path>, dry_run: bool) -> io::Result<usize> {
        let root = dir.as_ref().join(DIRECTORY);
        let Some(mut catalog) = Catalog::read(&root)? else {
            return Ok(0);
        };
        let count = catalog.previous.len();
        let mut remove = Vec::new();
        for (hashed, name) in std::mem::take(&mut catalog.previous) {
            let path = root.join("files").join(&hashed);
            if catalog.current.get(&name) == Some(&hashed)
                || fingerprint_rel(Path::new(&name), &digest_hex(&fs::read(&path)?)) != hashed
            {
                return Err(invalid(&path));
            }
            remove.extend([
                path.with_added_extension("gz"),
                path.with_added_extension("br"),
                path,
            ]);
        }
        if !dry_run && count > 0 {
            save(&root, &catalog)?;
            for path in remove {
                match fs::remove_file(path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    result => result?,
                }
            }
        }
        Ok(count)
    }
}
#[cfg(feature = "asset-digest")]
pub use build::{check, clean, digest};
