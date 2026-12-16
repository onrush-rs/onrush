//! Persistent node identity.
//!
//! A cluster node's `EndpointId` (its iroh public key) is its address on the
//! mesh, so it must survive restarts: peers that have already learned this
//! node's id keep dialing the same identity rather than seeing a "new" node on
//! every boot. We achieve that by persisting the raw 32-byte `SecretKey` to a
//! file on first boot and reloading it thereafter — the public half (and thus
//! the `EndpointId`) is deterministically recovered from those bytes.
//!
//! ## The key file is a credential
//!
//! Those 32 bytes ARE the node's identity: anyone who can read them can
//! impersonate this node on the cluster. So the file is written readable only
//! by its owner (`0o600`) inside an owner-only directory (`0o700`), and a
//! pre-existing key file with looser permissions is tightened on load. On
//! non-Unix platforms we fall back to default permissions (best-effort), since
//! POSIX mode bits don't apply.

use std::path::Path;

use iroh::SecretKey;
use onrush_core::{Context, Error, Result};

/// Load the node's secret key from `path`, generating and persisting a new one
/// on first boot. The resulting `EndpointId` is stable across restarts.
///
/// The persisted key is treated as a secret: a freshly written file is owner
/// read/write only, and an existing file with group/other access is tightened
/// before it is trusted.
pub async fn load_or_create_secret(path: &Path) -> Result<SecretKey> {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let arr: [u8; 32] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| Error::internal("cluster key file is not 32 bytes"))?;
            // A key written by an older build (or copied in by hand) may be
            // world-readable; clamp it to owner-only before we rely on it.
            harden_key_file(path).await?;
            Ok(SecretKey::from_bytes(&arr))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_private_dir(parent).await?;
            }
            // iroh 1.0's `SecretKey::generate` is argless and self-seeds via
            // `rand::random()`, so the crate needs no direct `rand` dependency.
            let key = SecretKey::generate();
            write_key_file(path, &key.to_bytes()).await?;
            Ok(key)
        }
        Err(e) => Err(Error::internal(format!("read cluster key: {e}"))),
    }
}

/// Create `dir` (and parents) as an owner-only directory.
#[cfg(unix)]
async fn create_private_dir(dir: &Path) -> Result<()> {
    // `mode` is applied by `mkdir(2)`; 0o700 has no group/other bits so it is
    // unaffected by the process umask. Existing directories are left untouched.
    tokio::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .await
        .context("create key dir")
}

/// Write the 32-byte secret to `path`, readable only by its owner.
#[cfg(unix)]
async fn write_key_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;

    // `create_new` refuses to clobber an existing file, closing the TOCTOU gap
    // between the `read`-returned-NotFound above and this create. `mode(0o600)`
    // makes the secret owner read/write only (umask can only further restrict).
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
        .context("write cluster key")?;
    file.write_all(bytes).await.context("write cluster key")?;
    file.flush().await.context("flush cluster key")?;
    Ok(())
}

/// Clamp an existing key file to owner-only (`0o600`) if group/other have any
/// access. A no-op when the file is already locked down.
#[cfg(unix)]
async fn harden_key_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let meta = tokio::fs::metadata(path)
        .await
        .context("stat cluster key")?;
    if meta.permissions().mode() & 0o077 != 0 {
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .await
            .context("chmod cluster key")?;
    }
    Ok(())
}

/// Non-Unix fallback: POSIX mode bits don't apply, so create with defaults.
#[cfg(not(unix))]
async fn create_private_dir(dir: &Path) -> Result<()> {
    tokio::fs::create_dir_all(dir)
        .await
        .context("create key dir")
}

/// Non-Unix fallback: write with default permissions (best-effort).
#[cfg(not(unix))]
async fn write_key_file(path: &Path, bytes: &[u8]) -> Result<()> {
    tokio::fs::write(path, bytes)
        .await
        .context("write cluster key")
}

/// Non-Unix fallback: no POSIX mode to tighten.
#[cfg(not(unix))]
async fn harden_key_file(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn key_is_stable_across_loads() {
        let dir = onrush_test::unique_temp_dir("cluster-key");
        let path = dir.join("cluster_key");

        let first = load_or_create_secret(&path).await.expect("create");
        let second = load_or_create_secret(&path).await.expect("reload");
        assert_eq!(first.public(), second.public(), "identity must persist");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fresh_key_file_and_dir_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = onrush_test::unique_temp_dir("cluster-perm");
        let path = dir.join("cluster_key");

        load_or_create_secret(&path).await.expect("create");

        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "key file must be owner read/write only");
        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "key directory must be owner-only");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_tightens_overly_permissive_key_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = onrush_test::unique_temp_dir("cluster-tighten");
        let path = dir.join("cluster_key");
        std::fs::create_dir_all(&dir).unwrap();

        // Simulate a key persisted by an older build / sloppy deploy: valid
        // 32 bytes but world-readable.
        std::fs::write(&path, [7u8; 32]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        load_or_create_secret(&path).await.expect("reload");

        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode, 0o600,
            "load must clamp an over-permissive key file"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
