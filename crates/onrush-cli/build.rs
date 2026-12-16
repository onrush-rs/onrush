// Bind generated apps to the exact source revision used to build this CLI.
fn main() {
    println!("cargo:rerun-if-env-changed=ONRUSH_RELEASE_REV");
    // Cargo records the release commit in a packaged crate. Never inherit
    // an unrelated checkout when installing inside another repository.
    let package = std::path::Path::new(".cargo_vcs_info.json");
    let packaged = package.is_file();
    if packaged {
        println!("cargo:rerun-if-changed=.cargo_vcs_info.json");
        println!("cargo:rustc-env=ONRUSH_PACKAGED=1");
    } else {
        println!("cargo:rerun-if-changed=../../.git/HEAD");
        println!("cargo:rerun-if-changed=../../.git/refs");
    }
    let revision = std::env::var("ONRUSH_RELEASE_REV")
        .ok()
        .or_else(|| {
            if packaged {
                let info: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(package).ok()?).ok()?;
                return Some(info["git"]["sha1"].as_str()?.to_owned());
            }
            let manifest = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
            let workspace = manifest.parent()?.parent()?.canonicalize().ok()?;
            // An unpacked archive inside another checkout must not inherit that
            // unrelated repository's revision.
            let top = std::process::Command::new("git")
                .current_dir(&workspace)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .ok()?;
            if !top.status.success() {
                return None;
            }
            let top = std::path::PathBuf::from(String::from_utf8(top.stdout).ok()?.trim());
            if top.canonicalize().ok()? != workspace {
                return None;
            }
            let output = std::process::Command::new("git")
                .current_dir(&workspace)
                .args(["rev-parse", "HEAD"])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        })
        .expect("building from an archive requires ONRUSH_RELEASE_REV (the full release commit)");
    assert!(
        revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()),
        "ONRUSH_RELEASE_REV must be a full commit ID"
    );
    println!("cargo:rustc-env=ONRUSH_RELEASE_REV={revision}");
}
