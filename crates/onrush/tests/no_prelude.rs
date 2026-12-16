//! `#[onrush::resource]` needs nothing in scope: compile a real external crate that depends
//! only on `onrush`, with its models in a module that has no import at all.
//!
//! Every crate inside this workspace has `toasty` in its extern prelude, which would hide a
//! missing import in the expansion, so the proof has to come from a crate outside it. The
//! fixture (`tests/fixtures/no_prelude`) is copied to a scratch directory, its path
//! dependency pointed at this checkout, and checked with the workspace's own `Cargo.lock`
//! and `--offline`: no network, the same versions the workspace already built.
//!
//! A control run adds one line that names `toasty` at the fixture's crate root and must
//! fail (with exactly that one error), which shows `toasty` really is absent from that crate's extern prelude (so the
//! passing run is not passing for the wrong reason).

use std::path::{Path, PathBuf};
use std::process::Command;

const ONRUSH_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

/// A fresh scratch copy of the fixture; returns its directory.
fn scratch(name: &str) -> PathBuf {
    // A new directory per run, so nothing from an earlier run is reused.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no_prelude");
    let dir = root.join(format!("{name}-{}-{stamp}", std::process::id()));
    copy_dir(
        &Path::new(ONRUSH_DIR).join("tests/fixtures/no_prelude"),
        &dir,
    );
    let manifest = dir.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    // A distinct package name per scratch copy: cargo hashes a root package by name and
    // workspace-relative path, so two copies of one name share a fingerprint in the shared
    // target directory and the second can be judged "fresh" without compiling.
    let text = text
        .replace("__ONRUSH_PATH__", &ONRUSH_DIR.replace('\\', "/"))
        .replace("no-prelude-fixture", &format!("no-prelude-{name}"));
    std::fs::write(&manifest, text).unwrap();
    // The workspace lock pins every transitive version, so `--offline` resolves from the
    // registry cache the workspace build already filled.
    let lock = Path::new(ONRUSH_DIR).join("../../Cargo.lock");
    std::fs::copy(lock, dir.join("Cargo.lock")).unwrap();
    dir
}

/// `cargo check` of the scratch crate, then the scratch copy is removed. The inner target
/// directory, which holds the compiled dependencies, stays so local reruns are quick; under
/// CI (`CI` set) it is removed by the test once both runs are done, since a hosted runner's
/// disk has no room to keep a second build of onrush's dependency tree around.
fn check(dir: &Path) -> (bool, String) {
    let target = inner_target();
    let out = Command::new(env!("CARGO"))
        .args(["check", "--offline", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", target)
        // CI sets `CARGO_TERM_COLOR=always`; escape codes would split the text matched below.
        .env("CARGO_TERM_COLOR", "never")
        .output()
        .expect("run cargo");
    let _ = std::fs::remove_dir_all(dir);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn inner_target() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no_prelude/target")
}

/// `--offline` can only use crates the workspace build already downloaded.
fn offline_hint(text: &str) -> &'static str {
    if text.contains("offline") {
        "\n(hint: the check runs `--offline` against the workspace's registry cache; run \
         `cargo fetch` in the workspace first)"
    } else {
        ""
    }
}

/// One test, two runs in order: the control is only meaningful once the passing run passed,
/// and running them one after the other keeps both off a shared inner target directory at
/// the same time.
#[test]
fn an_onrush_only_crate_compiles_models_in_a_bare_module_and_toasty_is_absent() {
    let dir = scratch("pass");
    let (ok, text) = check(&dir);
    assert!(
        ok,
        "the fixture crate (onrush as its only dependency) failed to compile:\n{text}{}",
        offline_hint(&text)
    );

    // Control: the same crate plus one line naming `toasty` must fail, and only on that
    // line, so the passing run above did not pass for want of a `toasty` to collide with.
    let dir = scratch("control");
    let lib = dir.join("src/lib.rs");
    let mut src = std::fs::read_to_string(&lib).unwrap();
    src.push_str("\npub fn control() -> Option<toasty::Deferred<u8>> { None }\n");
    std::fs::write(&lib, src).unwrap();
    let (ok, text) = check(&dir);
    assert!(
        !ok,
        "naming `toasty` unimported should not compile:\n{text}"
    );
    // rustc 1.95: "error[E0433]: failed to resolve: use of unresolved module or unlinked
    // crate `toasty`". Match the code and the name, not the wording.
    assert!(
        text.contains("error[E0433]") && text.contains("crate `toasty`"),
        "the control must fail on the unresolved `toasty`, not for another reason:\n{text}{}",
        offline_hint(&text)
    );
    assert_eq!(
        text.matches("error[").count(),
        1,
        "the control's only error must be the `toasty` line:\n{text}"
    );

    if std::env::var_os("CI").is_some() {
        let _ = std::fs::remove_dir_all(inner_target());
    }
}
