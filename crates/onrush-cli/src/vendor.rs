//! `rush assets vendor` — build-time vendoring of remote assets, pinned by checksum.
//!
//! onrush's static-file story is a directory scan (see `onrush_view::assets`): put
//! files under a directory, serve/fingerprint that directory. The one gap that left
//! was third-party files (htmx, a font, a small library) — until now the honest
//! choices were "trust the CDN at every request" or "download it yourself and hope
//! you didn't fat-finger the URL". This module is the missing piece: declare the
//! remote asset once, with the checksum you verified, and `rush assets vendor`
//! downloads it into your static directory — verifying the pin every time, so a
//! build fails loudly the day the upstream file changes instead of silently
//! shipping whatever it changed to.
//!
//! The declaration file (default `rush-assets.json` at the app root) is a flat JSON
//! list:
//!
//! ```json
//! {
//!   "asset": [
//!     {
//!       "url": "https://unpkg.com/htmx.org@4.0.0/dist/htmx.min.js",
//!       "checksum": "sha256:9f8c1e2d...",
//!       "dest": "static/vendor/htmx.min.js"
//!     }
//!   ]
//! }
//! ```
//!
//! `dest` is relative to the app root — an absolute path or a `..` segment
//! (`"../../etc/thing"`) is rejected before anything is written, naming the
//! offending declaration. Run `rush assets checksum <url>` once to print the
//! `sha256:` pin for a URL you've reviewed, paste it into the declaration, then
//! `rush assets vendor` on every build/CI run after that — idempotent (a `dest`
//! that's already present and hashes to `checksum` is left alone, no network
//! call) and loud on drift (a mismatch is a hard error, never a silent
//! overwrite).

use std::path::Path;

use serde::Deserialize;

/// One declared remote asset.
#[derive(Debug, Clone, Deserialize)]
pub struct VendorAsset {
    /// The URL to download from.
    pub url: String,
    /// The pin: `sha256:` followed by 64 lowercase hex characters. The raw
    /// downloaded bytes must hash to exactly this, or vendoring fails.
    pub checksum: String,
    /// Where to write the file, relative to the app root (e.g.
    /// `"static/vendor/htmx.min.js"`).
    pub dest: String,
}

/// The whole declaration file: a flat list of [`VendorAsset`]s under the `asset` key
/// (so the file reads as `{"asset": [...]}`, matching the shape a growing app keeps
/// appending to).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VendorFile {
    /// The declared assets, in file order (also the order `rush assets vendor`
    /// processes and reports them).
    #[serde(default)]
    pub asset: Vec<VendorAsset>,
}

/// What [`vendor_asset`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorOutcome {
    /// `dest` already existed and matched `checksum` — nothing downloaded.
    AlreadyVerified,
    /// `dest` was fetched (or re-fetched, if the on-disk bytes didn't match) and
    /// written after its checksum was verified.
    Fetched,
}

/// The lowercase-hex SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Parse and validate a `sha256:<64 hex chars>` checksum, returning the lowercased
/// hex digest. Named errors — no generic "invalid checksum" — since a malformed pin
/// almost always means it was pasted wrong.
fn parse_checksum(checksum: &str) -> Result<String, String> {
    let Some(hex) = checksum.strip_prefix("sha256:") else {
        return Err(format!(
            "invalid checksum {checksum:?}: expected the form `sha256:<64 hex chars>` \
             (get one with `rush assets checksum <url>`)"
        ));
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid checksum {checksum:?}: the part after `sha256:` must be exactly 64 hex \
             characters ({} given) — get one with `rush assets checksum <url>`",
            hex.len()
        ));
    }
    Ok(hex.to_ascii_lowercase())
}

/// Format `hex` as a `sha256:` checksum, matching what [`parse_checksum`] accepts
/// and what `rush assets checksum` prints.
pub fn format_checksum(hex_digest: &str) -> String {
    format!("sha256:{hex_digest}")
}

/// Reject a `dest` that could write outside the app root: an absolute path, or any
/// `..` path segment. `dest` comes from a developer-authored, checked-in
/// `rush-assets.json` — roughly the trust level of `build.rs` — but a declaration
/// like `"dest": "../../etc/thing"` (a typo, or a compromised dependency's
/// generated manifest) would otherwise write wherever the attacker likes, so the
/// guard is cheap insurance against a bad failure mode. Checked on the raw string,
/// splitting on both `/` and `\` so a Windows-style `..\..\etc` declaration is
/// caught the same way on every platform `rush assets vendor` runs on, not just
/// the one whose native separator matches.
pub(super) fn validate_dest(dest: &str, url: &str) -> Result<(), String> {
    if dest.trim().is_empty() {
        return Err(format!(
            "empty dest in the vendor declaration for {url}: dest is required (e.g. \
             \"static/vendor/htmx.min.js\")"
        ));
    }
    if Path::new(dest).is_absolute() || dest.starts_with('/') || dest.starts_with('\\') {
        return Err(format!(
            "invalid dest {dest:?} in the vendor declaration for {url}: dest must be a path \
             relative to the app root, not absolute — an absolute dest would write outside the \
             app tree"
        ));
    }
    if dest.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(format!(
            "invalid dest {dest:?} in the vendor declaration for {url}: dest may not contain a \
             `..` path segment — it must resolve to a location inside the app root, not escape \
             it"
        ));
    }
    Ok(())
}

/// The `sha256:` checksum of `bytes`, ready to paste into a [`VendorAsset`].
pub fn checksum_of(bytes: &[u8]) -> String {
    format_checksum(&sha256_hex(bytes))
}

/// Vendor one declared asset under `root`: verify an already-present `dest` against
/// `checksum` first (no network call if it already matches — vendoring is
/// idempotent), otherwise call `fetch` to get the bytes, verify **those** against
/// `checksum`, and only then write `dest` (creating parent directories as needed).
///
/// `fetch` is injected rather than hard-coded to an HTTP client so this stays a
/// pure, network-free function to test — the real `rush assets vendor` command
/// passes a closure that performs the actual download.
///
/// A checksum mismatch is an error, never a silent overwrite: the file at `dest` is
/// left exactly as it was (untouched on a local mismatch, unwritten on a fetch
/// mismatch).
pub fn vendor_asset(
    root: &Path,
    asset: &VendorAsset,
    fetch: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<VendorOutcome, String> {
    let expected = parse_checksum(&asset.checksum)?;
    validate_dest(&asset.dest, &asset.url)?;
    let dest = root.join(&asset.dest);

    if let Ok(existing) = std::fs::read(&dest)
        && sha256_hex(&existing) == expected
    {
        return Ok(VendorOutcome::AlreadyVerified);
    }

    let bytes = fetch()?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        return Err(format!(
            "checksum mismatch for {}: expected {}, got {} — the remote file changed since \
             the checksum was pinned, or the checksum in the declaration is wrong. Re-review \
             the file before trusting it (`rush assets checksum {}`), then update the pin if \
             the new content is intentional. Nothing was written to {}.",
            asset.url,
            asset.checksum,
            format_checksum(&actual),
            asset.url,
            asset.dest,
        ));
    }

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(&dest, &bytes)
        .map_err(|e| format!("could not write {}: {e}", dest.display()))?;
    Ok(VendorOutcome::Fetched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(url: &str, checksum: &str, dest: &str) -> VendorAsset {
        VendorAsset {
            url: url.to_string(),
            checksum: checksum.to_string(),
            dest: dest.to_string(),
        }
    }

    fn temp_root(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "onrush-vendor-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn checksum_of_round_trips_through_parse() {
        let sum = checksum_of(b"hello");
        assert!(sum.starts_with("sha256:"));
        assert_eq!(parse_checksum(&sum).unwrap(), &sum[7..]);
    }

    #[test]
    fn parse_checksum_rejects_malformed_input() {
        assert!(parse_checksum("not-a-checksum").is_err());
        assert!(parse_checksum("sha1:aaaa").is_err());
        assert!(parse_checksum("sha256:tooshort").is_err());
        assert!(parse_checksum(&format!("sha256:{}", "zz".repeat(32))).is_err()); // not hex
    }

    #[test]
    fn vendors_a_new_asset_when_the_fetched_bytes_match() {
        let root = temp_root("fresh");
        let bytes = b"console.log('vendored')".to_vec();
        let a = asset(
            "https://example.com/lib.js",
            &checksum_of(&bytes),
            "static/vendor/lib.js",
        );

        let outcome = vendor_asset(&root, &a, || Ok(bytes.clone())).unwrap();
        assert_eq!(outcome, VendorOutcome::Fetched);
        assert_eq!(std::fs::read(root.join(&a.dest)).unwrap(), bytes);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn checksum_mismatch_is_an_error_and_writes_nothing() {
        let root = temp_root("mismatch");
        let bytes = b"the actual downloaded bytes".to_vec();
        // Pinned checksum is for different content — a drifted/forged upstream file.
        let a = asset(
            "https://example.com/lib.js",
            &checksum_of(b"what the developer verified"),
            "static/vendor/lib.js",
        );

        let err = vendor_asset(&root, &a, || Ok(bytes)).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(!root.join(&a.dest).exists(), "must not write on mismatch");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dest_with_a_parent_dir_segment_is_rejected_before_any_fetch() {
        let root = temp_root("traversal");
        let a = asset(
            "https://example.com/evil.js",
            &checksum_of(b"whatever"),
            "../../etc/thing",
        );

        // The fetch closure must never run — the guard has to fire before any
        // network call, not just before the write.
        let err = vendor_asset(&root, &a, || panic!("fetch must not be called")).unwrap_err();
        assert!(err.contains("\"../../etc/thing\""), "{err}");
        assert!(err.contains(".."), "{err}");
        assert!(err.contains(&a.url), "{err}");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_parent_dir_segment_buried_in_the_middle_of_dest_is_also_rejected() {
        let root = temp_root("traversal-mid");
        let a = asset(
            "https://example.com/evil.js",
            &checksum_of(b"whatever"),
            "static/../../secret",
        );

        let err = vendor_asset(&root, &a, || panic!("fetch must not be called")).unwrap_err();
        assert!(err.contains(".."), "{err}");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_absolute_dest_is_rejected() {
        let root = temp_root("absolute");
        let a = asset(
            "https://example.com/evil.js",
            &checksum_of(b"whatever"),
            "/etc/thing",
        );

        let err = vendor_asset(&root, &a, || panic!("fetch must not be called")).unwrap_err();
        assert!(err.contains("absolute"), "{err}");
        assert!(err.contains("/etc/thing"), "{err}");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_empty_dest_is_rejected() {
        let root = temp_root("empty-dest");
        let a = asset("https://example.com/evil.js", &checksum_of(b"whatever"), "");

        let err = vendor_asset(&root, &a, || panic!("fetch must not be called")).unwrap_err();
        assert!(err.contains("required") || err.contains("empty"), "{err}");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_filename_that_merely_starts_with_dot_dot_is_not_a_false_positive() {
        // "..allowed.js" is one path segment, not the special `..` parent-dir
        // token — the guard must not reject it.
        let root = temp_root("dotdot-prefix-ok");
        let bytes = b"console.log('ok')".to_vec();
        let a = asset(
            "https://example.com/lib.js",
            &checksum_of(&bytes),
            "static/..allowed.js",
        );

        let outcome = vendor_asset(&root, &a, || Ok(bytes.clone())).unwrap();
        assert_eq!(outcome, VendorOutcome::Fetched);
        assert_eq!(std::fs::read(root.join(&a.dest)).unwrap(), bytes);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn vendoring_is_idempotent_no_network_call_when_already_verified() {
        let root = temp_root("idempotent");
        let bytes = b"console.log('vendored')".to_vec();
        let a = asset(
            "https://example.com/lib.js",
            &checksum_of(&bytes),
            "static/vendor/lib.js",
        );

        // First run fetches and writes.
        assert_eq!(
            vendor_asset(&root, &a, || Ok(bytes.clone())).unwrap(),
            VendorOutcome::Fetched
        );

        // Second run must NOT call fetch at all — proven by making fetch panic if invoked.
        let outcome = vendor_asset(&root, &a, || panic!("fetch must not be called again")).unwrap();
        assert_eq!(outcome, VendorOutcome::AlreadyVerified);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_locally_drifted_file_is_re_verified_against_a_fresh_fetch() {
        let root = temp_root("drift");
        let bytes = b"console.log('vendored')".to_vec();
        let a = asset(
            "https://example.com/lib.js",
            &checksum_of(&bytes),
            "static/vendor/lib.js",
        );
        // Something else wrote a different file at `dest` (hand-edited, wrong version, …).
        std::fs::create_dir_all(root.join("static/vendor")).unwrap();
        std::fs::write(root.join(&a.dest), b"stale content").unwrap();

        let outcome = vendor_asset(&root, &a, || Ok(bytes.clone())).unwrap();
        assert_eq!(outcome, VendorOutcome::Fetched);
        assert_eq!(std::fs::read(root.join(&a.dest)).unwrap(), bytes);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn vendor_file_parses_the_declared_shape() {
        let json = r#"{"asset": [
            {"url": "https://a", "checksum": "sha256:aa", "dest": "static/a.js"},
            {"url": "https://b", "checksum": "sha256:bb", "dest": "static/b.js"}
        ]}"#;
        let file: VendorFile = serde_json::from_str(json).unwrap();
        assert_eq!(file.asset.len(), 2);
        assert_eq!(file.asset[0].dest, "static/a.js");
    }
}
