//! R8-4: `rush gen resource` prints the `hide` warning for a column that no read page shows.
//! The note comes before the app check, so the run needs no app (`--dry-run` writes nothing).

use std::process::Command;

fn gen_stderr(field: &str) -> String {
    let dir = std::env::temp_dir().join(format!("rush-gen-hide-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rush"))
        .args(["gen", "resource", "Product", field, "--dry-run"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn gen_resource_warns_on_a_column_that_no_page_shows() {
    let stderr = gen_stderr("cost:int{hide=index/show/form}");
    assert!(
        stderr.contains("`hide=` on `cost` is layout only") && stderr.contains("read_if"),
        "{stderr}"
    );
    let stderr = gen_stderr("body:text{hide=index}");
    assert!(!stderr.contains("layout only"), "{stderr}");
}
