//! R10-s1: the `x:references` recipe says "`X` not generated yet?" only when the target
//! resource file does not exist.

use std::path::Path;
use std::process::Command;

fn rush(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_rush"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rush {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn the_not_generated_hint_prints_only_for_a_missing_target() {
    let base = std::env::temp_dir().join(format!("rush-ref-hint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    rush(&base, &["new", "app"]);
    let app = base.join("app");
    rush(&app, &["gen", "resource", "Product", "name:string"]);

    let present = rush(&app, &["gen", "resource", "Review", "product:references"]);
    assert!(!present.contains("not generated yet"), "{present}");

    let missing = rush(&app, &["gen", "resource", "Line", "item:references"]);
    assert!(missing.contains("`Item` not generated yet?"), "{missing}");
    let _ = std::fs::remove_dir_all(&base);
}
