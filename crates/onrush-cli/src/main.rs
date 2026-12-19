//! The `rush` command-line tool.
//!
//! ```text
//! rush new <name>                       scaffold a new application
//! rush dev                              build, serve, and watch — rebuild/restart on a Rust
//!                                        change, reload the browser on a template change
//! rush gen resource <Name> --model-only register a storage model without routes
//! rush gen resource <Name> [field:type] generate a resource (model + derived pages + CRUD tests; `--controller` writes a controller + templates)
//! rush eject <Name> [--pages] [--missing] copy a derived resource's page templates (and a `ResourcePages` skeleton) into the app
//! rush eject auth [--missing]           copy the auth router's page templates to templates/auth/
//! rush eject auth --controller          write the auth router's handlers into the app (src/controllers/<name>_auth.rs)
//! rush eject css                        write the built-in stylesheet to static/app.css and switch the layout to it
//! rush gen auth [User]                  generate password authentication (resource + actions + router mount + 2FA controller + tests)
//! rush gen auth --registration invite   invitation-only sign-up (an Invite resource, /invite pages); also `closed`
//! rush gen auth --upgrade [User]        print what a 0.24 auth app changes to use the router (edits nothing)
//! rush gen mcp [name]                   generate an MCP server module (an #[mcp_tool] + routes(), OAuth-ready)
//! rush gen migration <name>             create empty timestamped up + down migration files
//! rush gen tailwind                     scaffold a Tailwind v4 (standalone CLI) setup
//! rush gen secret                       print a fresh SECRET_KEY_BASE
//! rush assets vendor [--file <path>]    download + checksum-verify declared remote assets
//! rush assets checksum <url>            print the sha256: pin for a URL to declare
//! rush assets fingerprint <mount> <dir> --out <path>   write a content-hash manifest offline
//! rush db diff [name]                   derive a migration + its .down.sql from the app's models (delegates to `cargo run`)
//! rush db baseline [name] [--catch-up]    adopt managed migrations at any point (first migration + ledger row)
//! rush db mark-applied <version> [--catch-up|--force]  record a migration as applied without running it (checks the file's tables, columns, NOT NULL and keys)
//! rush db migrate                       apply pending migrations/*.sql (standalone, DATABASE_URL)
//! rush db rollback [n]                  undo the newest n applied migrations via their *.down.sql files
//! rush db status                        list migrations and whether each is applied
//! rush db copy --from <url> --to <url> [--truncate]  copy every table of one database into another (SQLite or PostgreSQL; delegates to `cargo run`)
//! rush routes [--json]                  print the app's routes (delegates to `cargo run`)
//! rush routes --check-templates [DIR]   lint templates for links to undeclared routes (delegates to `cargo run`)
//! rush schema [--json]                  print every resource schema (delegates to `cargo run`)
//! rush seed [args]                      populate dev data by running src/bin/seed.rs (`cargo run --bin seed`)
//! rush console [args]                   open a REPL over the app's database (`cargo run --bin console`)
//! rush help                             show this help
//! ```
//!
//! The actual code generation lives in [`generators`] as pure functions; this file
//! is argument parsing, project detection (file-writing generators refuse to run
//! outside an onrush app), and writing the results to disk.

#[macro_use]
mod quiet;
mod dev;
mod from_db;
mod gen_auth;
mod gen_editor;
mod gen_form;
mod gen_join;
mod generators;
mod i18n;
mod idkind;
mod inflect;
#[cfg(test)]
mod pins;
mod readiness;
mod render;
#[cfg(test)]
mod snapshots;
mod sqlite;
mod vendor;
mod wiring;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        // An empty message: the app binary has printed its own `error:` line already
        // (see `delegate_failure`).
        Err(msg) if msg.is_empty() => ExitCode::FAILURE,
        Err(msg) => {
            eprintln!("\x1b[31merror:\x1b[0m {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    // A `rush` older or newer than the onrush the project pins prints wiring and
    // generates code for a different release. Warn (never fail) before any command that
    // works on a project.
    // `RUSH_NO_PIN_WARNING=1` silences it (a deliberately skewed CLI, CI logs).
    if std::env::var_os("RUSH_NO_PIN_WARNING").is_none_or(|v| v != "1")
        && checks_project_pin(args.first().map(String::as_str))
        && let Some(warning) = project_pin_warning()
    {
        eprintln!("warning: {warning}");
    }
    match args.first().map(String::as_str) {
        Some("doctor") => readiness::doctor(&args[1..]),
        Some("upgrade") => readiness::upgrade(&args[1..]),
        Some("new") => cmd_new(&args[1..]),
        Some("dev") => dev::cmd_dev(&args[1..]),
        Some("gen") | Some("generate") | Some("g") => cmd_gen(&args[1..]),
        Some("eject") => cmd_eject(&args[1..]),
        Some("i18n") => i18n::cmd(&args[1..]),
        Some("assets") => cmd_assets(&args[1..]),
        Some("db") => cmd_db(&args[1..]),
        Some("routes") => cmd_routes(&args[1..]),
        Some("schema") => cmd_schema(&args[1..]),
        Some("seed") => cmd_seed(&args[1..]),
        Some("console") => cmd_console(&args[1..]),
        Some("help") | Some("--help") | Some("-h") | None => {
            print_help();
            Ok(())
        }
        Some("version") | Some("--version") | Some("-V") => {
            println!("rush {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other:?}. Try `rush help`.")),
    }
}

/// `-h`/`--help` anywhere in a subcommand's arguments is a request for help, never a
/// name — `rush new --help` must explain itself, not complain about an invalid name.
fn wants_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "-h" || a == "--help")
}

fn cmd_new(args: &[String]) -> Result<(), String> {
    cmd_new_in(args, Path::new("."))
}

/// [`cmd_new`] scaffolding into `dir` instead of the current directory (tests).
fn cmd_new_in(args: &[String], dir: &Path) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush new <name> [--id uuid|i64] [--database sqlite|postgres]");
        println!();
        println!("Scaffold a new onrush application in ./<name>: src/lib.rs (build_app:");
        println!("repo + state + router), src/main.rs, module roots for generated code,");
        println!("tests/web.rs, AGENTS.md, .mcp.json (dev introspection MCP), and a vendored,");
        println!("checksum-pinned htmx (static/vendor/htmx.min.js + rush-assets.json) — the");
        println!("app is interactive with no CDN trust to configure away; `rush assets vendor`");
        println!("re-verifies the same bytes on every later build/CI run.");
        println!();
        println!("--id picks the key type of the app's records and users: `uuid` (the default) or");
        println!(
            "`i64`. Every app records `[package.metadata.onrush] id = \"...\"` in Cargo.toml,"
        );
        println!("which `rush gen resource|auth|job` follow without a flag.");
        println!();
        println!("Both key types run on SQLite, the default database. (Toasty 0.12 stores an");
        println!("`#[auto] i64` key in 8 bytes there.)");
        println!();
        println!("--database picks the database: `sqlite` (the default) or `postgres`. It is");
        println!("independent of --id. `postgres` records `database = \"postgres\"`, builds with");
        println!("the `postgres` feature, writes a postgres:// DATABASE_URL (.env.example), and");
        println!("its tests connect to TEST_DATABASE_URL (tests/common/mod.rs).");
        return Ok(());
    }
    let (id, args) = idkind::extract_id_flag(args)?;
    let id = id.unwrap_or_default();
    let (database, args) = idkind::extract_database_flag(&args)?;
    let database = database.unwrap_or_default();
    let name = args
        .first()
        .ok_or("usage: rush new <name> [--id uuid|i64] [--database sqlite|postgres]")?;
    // Reject anything that isn't a plain name *before* it reaches a path: `rush new
    // ../../tmp/evil` must not escape the current directory.
    if !inflect::is_valid_name(name) {
        return Err(format!(
            "invalid app name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    if inflect::is_rust_keyword(name) {
        return Err(format!(
            "{name:?} is a Rust keyword, so cargo would reject it as a package name; pick another app name"
        ));
    }
    if dir.join(name).exists() {
        return Err(format!("path {name:?} already exists"));
    }
    let files = generators::scaffold_app(name, id, database);
    write_files(dir, &files)?;
    println!("\x1b[32mCreated\x1b[0m a new onrush app in ./{name}");
    if id.is_uuid() {
        println!(
            "  ids are uuids (recorded in Cargo.toml's [package.metadata.onrush]; `rush gen` follows it)"
        );
    } else {
        println!(
            "  ids are i64 (recorded in Cargo.toml's [package.metadata.onrush]; `rush gen` follows it); uuid is the default"
        );
    }
    println!("\n  cd {name}");
    println!("  cargo run     # serve on http://localhost:4321");
    if database.is_postgres() {
        println!(
            "  cargo test    # run tests/web.rs on a fresh database per test (TEST_DATABASE_URL)"
        );
    } else {
        println!("  cargo test    # run tests/web.rs against an in-memory database");
    }
    Ok(())
}

fn cmd_gen(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("resource") | Some("res") => cmd_gen_resource(&args[1..]),
        Some("deployment") => readiness::deployment(&args[1..]),
        Some("i18n") => i18n::generate(&args[1..], find_app_root),
        Some("form") => gen_form::generate(&args[1..], find_app_root),
        Some("auth") => gen_auth::cmd_gen_auth(&args[1..]),
        Some("mcp") => cmd_gen_mcp(&args[1..]),
        Some("live") => cmd_gen_live(&args[1..]),
        Some("job") => cmd_gen_job(&args[1..]),
        Some("mailer") => cmd_gen_mailer(&args[1..]),
        Some("migration") => cmd_gen_migration(&args[1..]),
        Some("tailwind") => cmd_gen_tailwind(&args[1..]),
        Some("secret") => {
            if wants_help(args) {
                println!("usage: rush gen secret");
                println!();
                println!("Print a fresh 64-byte base64url secret, e.g.:");
                println!("  SECRET_KEY_BASE=$(rush gen secret)");
                return Ok(());
            }
            println!("{}", generate_secret());
            Ok(())
        }
        Some("-h") | Some("--help") | None => {
            print_gen_help();
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown generator {other:?}. Try `resource`, `deployment`, `i18n`, `form`, `auth`, `mcp`, `live`, `job`, \
             `mailer`, `migration`, `tailwind`, or `secret`."
        )),
    }
}

fn cmd_assets(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("check") => readiness::check_assets(&args[1..]),
        Some(cmd @ ("digest" | "clean")) => {
            use onrush_view::assets::digest;
            if wants_help(args) {
                print_assets_help();
                return Ok(());
            }
            let dry = cmd == "clean" && args.get(1).is_some_and(|s| s == "--dry-run");
            if args.len() != 1 + usize::from(dry) {
                return Err("usage: rush assets digest | clean [--dry-run]".into());
            }
            let dir = find_app_root()?.join("static");
            let n = if cmd == "digest" {
                digest::digest(&dir)
            } else {
                digest::clean(&dir, dry)
            }
            .map_err(|e| format!("assets {cmd} in {}: {e}", dir.display()))?;
            println!("{cmd}{}: {n} assets", if dry { " (dry run)" } else { "" });
            Ok(())
        }
        Some("vendor") => cmd_assets_vendor(&args[1..]),
        Some("checksum") => cmd_assets_checksum(&args[1..]),
        Some("fingerprint") => cmd_assets_fingerprint(&args[1..]),
        Some("-h") | Some("--help") | None => {
            print_assets_help();
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown assets command {other:?}. Try check, digest, clean, vendor, checksum or fingerprint."
        )),
    }
}

fn print_assets_help() {
    println!("usage: rush assets <command>");
    println!();
    println!("COMMANDS:");
    println!(
        "    digest                        Build hashed files and gzip/Brotli copies in static/.rush-digest"
    );
    println!(
        "    check                         Check references, vendor pins, hashes and compressed files"
    );
    println!("    clean [--dry-run]             Retire old digests, keeping the current build");
    println!("    vendor [--file <path>]        Download every asset declared in <path> (default");
    println!(
        "                                   rush-assets.json at the app root), verifying each"
    );
    println!(
        "                                   against its pinned sha256: checksum before writing"
    );
    println!("                                   it. Idempotent: a `dest` already on disk that");
    println!(
        "                                   matches its checksum is left alone, no network call."
    );
    println!("                                   A mismatch is a hard error — nothing is written.");
    println!(
        "    checksum <url>                 Download <url> and print its `sha256:<hex>` — the"
    );
    println!(
        "                                   pin to paste into a vendor declaration after you've"
    );
    println!("                                   reviewed the file.");
    println!("    fingerprint <mount> <dir>");
    println!(
        "        --out <path>               Content-hash every file under <dir> (same hashing"
    );
    println!(
        "                                   `RouterExt::fingerprinted_static` runs at boot) and"
    );
    println!("                                   write the mapping to <path> as JSON, without");
    println!(
        "                                   starting the app. Upload <dir>'s hashed files to a"
    );
    println!(
        "                                   CDN and ship <path> with the binary — the app loads"
    );
    println!("                                   it with `onrush_view::assets::load_manifest` or");
    println!("                                   `RouterExt::fingerprinted_static_with_manifest`.");
    println!();
    println!("Declare a vendored asset in rush-assets.json:");
    println!(r#"    {{ "asset": [ {{ "url": "https://unpkg.com/htmx.org@4.0.0/dist/htmx.min.js","#);
    println!(r#"                    "checksum": "sha256:<from `rush assets checksum <url>`>","#);
    println!(r#"                    "dest": "static/vendor/htmx.min.js" }} ] }}"#);
    println!();
    println!("Then reference it as an ordinary self-hosted asset:");
    println!(
        "    Onrush::new(config, repo).assets(Assets::default().htmx_self_hosted(\"/static/vendor/htmx.min.js\"))"
    );
}

/// Read `--file <path>` (default `rush-assets.json`) from `args`, or a usage error
/// naming the flag if a bare `--file` has no value.
fn parse_file_flag(args: &[String], default: &str) -> Result<String, String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--file" {
            return args.get(i + 1).cloned().ok_or_else(|| {
                "--file requires a path, e.g. `--file rush-assets.json`".to_string()
            });
        }
        i += 1;
    }
    Ok(default.to_string())
}

/// Fetch `url` and return its bytes, or a named error — the one place `assets
/// vendor`/`assets checksum` touch the network.
async fn http_get(url: &str) -> Result<Vec<u8>, String> {
    let resp = reqwest::get(url)
        .await
        .map_err(|e| format!("could not fetch {url}: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("could not fetch {url}: server responded {status}"));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("could not read the response body from {url}: {e}"))
}

fn cmd_assets_vendor(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        print_assets_help();
        return Ok(());
    }
    let file = parse_file_flag(args, "rush-assets.json")?;
    let root = find_app_root()?;
    let manifest_path = root.join(&file);
    let raw = fs::read_to_string(&manifest_path).map_err(|e| {
        format!(
            "could not read {}: {e}\n       Declare vendored assets there — run `rush assets` \
             with no arguments to see the format, or pass a different file with `--file`.",
            manifest_path.display()
        )
    })?;
    let manifest: vendor::VendorFile = serde_json::from_str(&raw)
        .map_err(|e| format!("could not parse {}: {e}", manifest_path.display()))?;
    if manifest.asset.is_empty() {
        println!("no assets declared in {}", manifest_path.display());
        return Ok(());
    }

    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| format!("could not start the async runtime: {e}"))?;
    for asset in &manifest.asset {
        let outcome =
            vendor::vendor_asset(&root, asset, || runtime.block_on(http_get(&asset.url)))?;
        match outcome {
            vendor::VendorOutcome::AlreadyVerified => {
                println!("\x1b[2m= up to date\x1b[0m  {}", asset.dest);
            }
            vendor::VendorOutcome::Fetched => {
                println!(
                    "\x1b[32m+ vendored\x1b[0m    {}  (sha256 verified)",
                    asset.dest
                );
            }
        }
    }
    println!("{} asset(s) vendored from {}", manifest.asset.len(), file);
    Ok(())
}

fn cmd_assets_checksum(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush assets checksum <url>");
        println!();
        println!("Download <url> and print its sha256: pin, ready to paste into a vendor");
        println!("declaration's \"checksum\" field. Review the file yourself first — this command");
        println!("only reports what it downloaded, it doesn't vouch for it.");
        return Ok(());
    }
    let [url] = args else {
        return Err("usage: rush assets checksum <url>".to_string());
    };
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| format!("could not start the async runtime: {e}"))?;
    let bytes = runtime.block_on(http_get(url))?;
    println!("{}", vendor::checksum_of(&bytes));
    Ok(())
}

fn cmd_assets_fingerprint(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush assets fingerprint <mount> <dir> --out <path>");
        println!();
        println!("Content-hash every file under <dir> and write the mapping to <path> as JSON —");
        println!("the same manifest `RouterExt::fingerprinted_static` builds in memory at boot,");
        println!("computed once, offline. Pairs with either:");
        println!(
            "  - a CDN deploy: upload <dir>'s files under their hashed names, ship <path> with"
        );
        println!(
            "    the binary, and load it with `onrush_view::assets::load_manifest(mount, path)`"
        );
        println!(
            "    + `hosted_at(mount, base_url)` — the app registers no route for <mount> at all."
        );
        println!("  - an immutable local deploy: `RouterExt::fingerprinted_static_with_manifest`");
        println!("    still serves <dir> itself, just without re-hashing it on every boot.");
        return Ok(());
    }
    let mut positionals = Vec::new();
    let mut out: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--out" {
            out = Some(
                args.get(i + 1)
                    .cloned()
                    .ok_or_else(|| "--out requires a path".to_string())?,
            );
            i += 2;
        } else {
            positionals.push(args[i].clone());
            i += 1;
        }
    }
    let [mount, dir] = positionals.as_slice() else {
        return Err("usage: rush assets fingerprint <mount> <dir> --out <path>".to_string());
    };
    let out = out.ok_or_else(|| {
        "--out <path> is required, e.g. `rush assets fingerprint /static public --out \
         static-manifest.json`"
            .to_string()
    })?;

    let root = find_app_root()?;
    let dir_path = root.join(dir);
    let out_path = root.join(&out);
    let reverse = onrush_view::assets::fingerprint_dir(mount, &dir_path)
        .map_err(|e| format!("could not read {}: {e}", dir_path.display()))?;
    onrush_view::assets::write_manifest(mount, &out_path)
        .map_err(|e| format!("could not write {}: {e}", out_path.display()))?;
    println!(
        "wrote {} entries to {} (mount {mount})",
        reverse.len(),
        out_path.display()
    );
    Ok(())
}

/// Shared validation for names that flow into generated Rust identifiers —
/// the same three gates `gen resource` applies (plain identifier, not a Rust
/// keyword, no prelude collision), factored so every generator refuses early
/// with the same quality of message.
fn validate_type_name(name: &str, what: &str) -> Result<(), String> {
    if !inflect::is_valid_name(name) {
        return Err(format!(
            "invalid {what} name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    if inflect::is_rust_keyword(name) {
        return Err(format!(
            "{name:?} is a Rust keyword, so the generated module/struct wouldn't compile; \
             pick another {what} name"
        ));
    }
    if let Some(collision) = inflect::prelude_collision(name) {
        return Err(format!(
            "{what} name {name:?} collides with `onrush::prelude::{collision}` — the generated \
             code would shadow it and fail to compile; pick another name (e.g. \"App{collision}\")"
        ));
    }
    Ok(())
}

/// Ensure `src/<dir>/mod.rs` declares `pub mod <module>;` — appending to an
/// existing mod root, or creating a fresh one. For a fresh root, also declare
/// `pub mod <dir>;` in the crate root (best-effort: inserted next to the
/// scaffold's own `pub mod resources;` line); when that anchor is missing the
/// caller's recipe must tell the user to add the declaration. Returns whether
/// the crate-root declaration is in place.
fn ensure_module_root(root: &Path, dir: &str, module: &str) -> Result<bool, String> {
    let mod_file = root.join(format!("src/{dir}/mod.rs"));
    if mod_file.exists() {
        register_module(&mod_file, &format!("pub mod {module};"));
        return Ok(true); // an existing root is already declared somewhere
    }
    std::fs::create_dir_all(root.join(format!("src/{dir}")))
        .map_err(|e| format!("could not create src/{dir}: {e}"))?;
    std::fs::write(
        &mod_file,
        format!(
            "//! The app's {dir} — one module per generated file; `rush gen` appends here.\n\
             pub mod {module};\n"
        ),
    )
    .map_err(|e| format!("could not write src/{dir}/mod.rs: {e}"))?;

    Ok(declare_crate_module(root, dir))
}

/// Declare `pub mod <module>;` in the crate root (`src/lib.rs`, else `src/main.rs`),
/// placed in alphabetical order in the scaffold's run of `pub mod` lines (the one holding `resources`; line-based, like every
/// manifest edit — never a rewrite). `false` when there is no such anchor: the caller's
/// recipe then tells the user to add the declaration. Idempotent.
fn declare_crate_module(root: &Path, module: &str) -> bool {
    let crate_root = if root.join("src/lib.rs").exists() {
        root.join("src/lib.rs")
    } else {
        root.join("src/main.rs")
    };
    let Ok(src) = std::fs::read_to_string(&crate_root) else {
        return false;
    };
    let decl = format!("pub mod {module};");
    if src
        .lines()
        .any(|l| l.trim() == decl || l.trim() == format!("mod {module};"))
    {
        return true;
    }
    let Some(out) = wiring::insert_mod_sorted(&src, &decl, Some("resources")) else {
        return false;
    };
    std::fs::write(&crate_root, out).is_ok()
}

/// Directories a generator never touches and a dry run need not copy.
const DRY_RUN_SKIP_DIRS: &[&str] = &["target", ".git", "node_modules", "storage"];

/// The files of an app a generator can read or change, as paths relative to `root`
/// (sorted). Symlinks, build output and database files are left out.
fn app_files(root: &Path) -> Result<Vec<String>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
        let entries =
            fs::read_dir(dir).map_err(|e| format!("could not read {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("could not read {}: {e}", dir.display()))?;
            let kind = entry
                .file_type()
                .map_err(|e| format!("could not stat {}: {e}", entry.path().display()))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                if !DRY_RUN_SKIP_DIRS.contains(&name.as_str()) {
                    walk(root, &path, out)?;
                }
            } else if kind.is_file() {
                let database = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(e, "db" | "sqlite" | "sqlite3" | "db-wal" | "db-shm")
                });
                if !database && let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

/// A scratch copy of the app, in the system temp dir.
fn copy_app(root: &Path) -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let scratch = std::env::temp_dir().join(format!("rush-dry-run-{}-{nanos}", std::process::id()));
    for rel in app_files(root)? {
        let to = scratch.join(&rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        fs::copy(root.join(&rel), &to).map_err(|e| format!("could not copy {rel}: {e}"))?;
    }
    fs::create_dir_all(&scratch).map_err(|e| format!("could not create a scratch dir: {e}"))?;
    Ok(scratch)
}

/// `--dry-run`: run the real generator, silently, against a scratch copy of the app and
/// print what it did as JSON — every path it created or modified (Cargo.toml, mod roots,
/// test helpers and all) and each anchored edit. The app itself is never written, and
/// because the report is a diff of a real run it lists exactly what the real run does:
/// a run the generator would refuse (a file already exists, say) fails with the same
/// error. `run` is handed the root finder for the scratch copy.
fn dry_run(
    generator: &str,
    find_root: impl FnOnce() -> Result<PathBuf, String>,
    run: impl for<'b> FnOnce(Box<dyn FnOnce() -> Result<PathBuf, String> + 'b>) -> Result<(), String>,
) -> Result<(), String> {
    let roots: std::cell::RefCell<Option<(PathBuf, PathBuf)>> = std::cell::RefCell::new(None);
    let find_scratch = || {
        let root = find_root()?;
        let scratch = copy_app(&root)?;
        *roots.borrow_mut() = Some((root, scratch.clone()));
        Ok(scratch)
    };
    let (result, edits) = wiring::recording(|| quiet::silenced(|| run(Box::new(find_scratch))));
    let Some((root, scratch)) = roots.into_inner() else {
        return result.and(Err("the dry run found no app to copy".to_string()));
    };
    let files = result.and_then(|()| {
        let mut files = Vec::new();
        for rel in app_files(&scratch)? {
            let after = fs::read(scratch.join(&rel))
                .map_err(|e| format!("could not read {rel} from the dry run: {e}"))?;
            match fs::read(root.join(&rel)) {
                Err(_) => files.push((rel, wiring::Kind::Create)),
                Ok(before) if before != after => files.push((rel, wiring::Kind::Modify)),
                Ok(_) => {}
            }
        }
        Ok(files)
    });
    fs::remove_dir_all(&scratch).ok();
    quiet::emit(&wiring::dry_run_json(generator, &files?, &edits));
    Ok(())
}

/// Refuse a stray `--json` on a generator that has no such option (only `gen resource`
/// does, and there it means "generate a JSON API"); `--dry-run` prints JSON by itself.
fn reject_json_flag(args: &[String], generator: &str) -> Result<(), String> {
    if args.iter().any(|a| a == "--json") {
        return Err(format!(
            "`--json` is not an option of `rush gen {generator}`; `--dry-run` already prints JSON"
        ));
    }
    Ok(())
}

fn cmd_gen_live(args: &[String]) -> Result<(), String> {
    cmd_gen_live_at(args, find_app_root)
}

/// [`cmd_gen_live`] with the app root supplied (tests pass a temp dir).
fn cmd_gen_live_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush gen live <Name> [--dry-run]");
        println!();
        println!("Generate a template-first live view: src/live/<name>.rs (state + events),");
        println!("templates/<name>.html (the fragment it renders), and a LiveSession-driven");
        println!("test, and registers the view on the live registry (`// rush:live` in");
        println!("src/lib.rs). --dry-run writes nothing and prints the files and edits as JSON.");
        println!();
        println!("EXAMPLE:");
        println!("    rush gen live Ticker");
        return Ok(());
    }
    reject_json_flag(args, "live")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("live", find_root, |root| cmd_gen_live_at(&args, root));
    }
    let name = args
        .first()
        .ok_or("usage: rush gen live <Name> [--dry-run]")?;
    validate_type_name(name, "view")?;

    let root = find_root()?;
    let app_crate = gen_auth::app_crate_name(&root).ok_or_else(|| {
        "could not read the package name from Cargo.toml at the app root — the generated \
         test imports the app crate, so a `[package] name = \"…\"` entry is required"
            .to_string()
    })?;
    let view_snake = inflect::snake_case(name);
    let view_pascal = inflect::pascal_case(name);
    let (_, database) = idkind::resolve_app(None, &root)?;

    let files = generators::generate_live(name, &app_crate);
    let edits = wiring::live_edits(&view_snake, &view_pascal);
    write_files(&root, &files)?;
    ensure_test_helper(&root, database, &app_crate)?;
    let module_declared = ensure_module_root(&root, "live", &view_snake)?;
    let report = wiring::run(&root, edits, true)?;

    println!("\x1b[32mGenerated\x1b[0m live view {view_pascal}:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    println!("  ~ src/live/mod.rs (registered the module)");
    for line in report.summary_lines() {
        println!("{line}");
    }

    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    println!("\nNext, wire it into your app ({wiring_file}):");
    if !module_declared {
        println!("\n  • declare the new module root (top of {wiring_file}):");
        println!("\n        pub mod live;");
    }
    if !report.wired("register") {
        println!("\n  • register the view on the live registry (where it's built):");
        println!("\n        use crate::live::{view_snake}::{view_pascal};");
        println!("        let live = LiveRegistry::new()");
        println!("            .register::<{view_pascal}>(\"{view_snake}\");");
        println!("        // …and keep `.merge(onrush::live::server::routes(live))` inside the");
        println!("        // browser pipeline (the scaffold already mounts it).");
    }
    println!("\n  • render the view in a handler (`conn.live` runs `mount` on the server, so the");
    println!("    page has real content before the socket connects; the result is a SafeHtml,");
    println!("    printed with plain {{{{ {view_snake} }}}}):");
    println!("\n        let {view_snake} = conn.live(\"{view_snake}\", &Value::Null).await?;");
    println!("        Ok(conn.render(\"page.html\", context! {{ {view_snake} => {view_snake} }}))");
    let manages_registry = fs::read_to_string(root.join(wiring_file))
        .map(|src| src.contains("Arc<LiveRegistry>") || src.contains(".manage(live"))
        .unwrap_or(false);
    if manages_registry {
        println!("\n    (`conn.live` reads the managed `Arc<LiveRegistry>`, which the scaffold");
        println!("    manages. `live_container` renders an empty container instead.)");
    } else {
        // An app scaffolded before 0.30 builds the registry after `startup()`, unmanaged:
        // `conn.live` would answer 500 there.
        println!("\n    `conn.live` reads the registry from the app state. {wiring_file} does not");
        println!("    manage it yet: build it before `Onrush::new(..)`, then manage the same Arc");
        println!("    that the socket routes serve:");
        println!("\n        let live = std::sync::Arc::new(live);");
        println!("        let app = Onrush::new(config, repo).manage(live.clone()) /* … */;");
        println!("        // later: .merge(onrush::live::server::routes(live))");
        println!("\n    (or use `live_container(conn.session(), \"{view_snake}\", &Value::Null)`,");
        println!("    an empty container that needs no managed registry.)");
    }
    println!("\n  • run the generated test:");
    println!("\n        cargo test --test {view_snake}_live");
    Ok(())
}

fn cmd_gen_job(args: &[String]) -> Result<(), String> {
    cmd_gen_job_at(args, find_app_root)
}

/// [`cmd_gen_job`] with the app root supplied (tests pass a temp dir; the cwd is process-global).
fn cmd_gen_job_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush gen job <Name> [--id uuid|i64] [--dry-run]");
        println!();
        println!("Generate a background job: src/jobs/<name>.rs (a serializable args struct");
        println!("with an async perform) and an inline test via onrush::jobs::testing::drain,");
        println!("then register it in `job_runner` in src/lib.rs (`// rush:functions`, then");
        println!("`// rush:jobs`): the one list of jobs, which `main` serves as a service");
        println!("(`// rush:services` in src/main.rs) and tests drain. It also creates the jobs");
        println!("table in build_app (`// rush:schema`), except in an app that runs migrations:");
        println!(
            "there the table comes from `rush db diff`. An app that builds its runner in main"
        );
        println!(
            "keeps that wiring. --dry-run writes nothing and prints the files and edits as JSON."
        );
        println!();
        println!("--id picks the type of the job's `subject_id` (the id of the record it works");
        println!("on): the flag, then `[package.metadata.onrush] id` in Cargo.toml, then uuid.");
        println!("`--id i64` runs on SQLite and PostgreSQL.");
        println!();
        println!("EXAMPLE:");
        println!("    rush gen job SendWelcomeEmail");
        return Ok(());
    }
    reject_json_flag(args, "job")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("job", find_root, |root| cmd_gen_job_at(&args, root));
    }
    let (id_flag, args) = idkind::extract_id_flag(&args)?;
    let name = args
        .first()
        .ok_or("usage: rush gen job <Name> [--id uuid|i64] [--dry-run]")?;
    validate_type_name(name, "job")?;

    let root = find_root()?;
    let (id, database) = idkind::resolve_app(id_flag, &root)?;
    let app_crate = gen_auth::app_crate_name(&root).ok_or_else(|| {
        "could not read the package name from Cargo.toml at the app root — the generated \
         test imports the app crate, so a `[package] name = \"…\"` entry is required"
            .to_string()
    })?;
    let job_snake = inflect::snake_case(name);
    let job_pascal = inflect::pascal_case(name);

    // An app that builds its `JobRunner` in `main` (generated before `job_runner` moved into
    // src/lib.rs) keeps that wiring; every other app gets the one `job_runner` function.
    let legacy_runner = main_builds_its_own_runner(&root);
    let files = generators::for_database(
        generators::generate_job_with(name, &app_crate, id, legacy_runner),
        id,
        database,
    );
    let mut edits = if legacy_runner {
        wiring::legacy_job_edits(&app_crate, &job_snake, &job_pascal)
    } else {
        wiring::job_edits(&app_crate, &job_snake, &job_pascal)
    };
    // An app that runs migrations gets its `onrush_jobs` table from `rush db diff`. A
    // `sync_schema` call beside the migrations would create the table outside the ledger.
    let migrations = app_runs_migrations(&root);
    if migrations {
        edits.retain(|e| !matches!(e.key, "jobs-table" | "jobs-table-seed"));
    }
    write_files(&root, &files)?;
    ensure_test_helper(&root, database, &app_crate)?;
    let module_declared = ensure_module_root(&root, "jobs", &job_snake)?;
    let report = wiring::run(&root, edits, true)?;

    // The generated code uses `onrush::jobs` (the `jobs` feature of the umbrella),
    // serde (derive), and tracing — turn on / add what's missing, else the recipe
    // prints the lines.
    let jobs_feature = gen_auth::ensure_umbrella_feature(&root, "jobs");
    let deps = [
        jobs_feature,
        gen_auth::ensure_dependency(
            &root,
            "serde",
            r#"serde = { version = "1", features = ["derive"] }"#,
        ),
        gen_auth::ensure_dependency(&root, "tracing", r#"tracing = "0.1""#),
    ];
    if deps.contains(&gen_auth::AuthDep::Added) {
        println!("  ~ Cargo.toml (enabled onrush's `jobs` feature / added missing dependencies)");
    }

    println!("\x1b[32mGenerated\x1b[0m job {job_pascal}:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    println!("  ~ src/jobs/mod.rs (registered the module)");
    for line in report.summary_lines() {
        println!("{line}");
    }

    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    println!("\nNext, wire it into your app ({wiring_file}):");
    if !module_declared {
        println!("\n  • declare the new module root (top of {wiring_file}):");
        println!("\n        pub mod jobs;");
    }
    if deps.contains(&gen_auth::AuthDep::Manual) {
        println!("\n  • fix up Cargo.toml — background jobs are the `jobs` feature of the one");
        println!("    `onrush` dependency, and the generated code also needs serde + tracing:");
        if jobs_feature == gen_auth::AuthDep::Manual {
            println!("\n        {}", gen_auth::umbrella_feature_line("jobs"));
        }
        println!("        serde = {{ version = \"1\", features = [\"derive\"] }}");
        println!("        tracing = \"0.1\"");
    }
    if migrations {
        println!(
            "\n  • this app runs migrations, so the `onrush_jobs` table comes from\n    \
             `rush db diff` (then `rush db migrate`): run it before the first job runs.\n    \
             `gen job` added no `onrush::jobs::sync_schema` call."
        );
    } else if !report.wired("jobs-table") {
        println!("{}", job_table_recipe());
    }
    if !migrations && !report.wired("jobs-table-seed") && root.join("src/bin/seed.rs").exists() {
        println!(
            "\n  • src/bin/seed.rs creates the tables of `build_app` too: add\n\n        \
             onrush::jobs::sync_schema(&repo).await?;\n\n    \
             after the line that prepares its schema (`prepare_schema(&repo).await?` or\n    \
             `repo.sync_schema().await?`): it has no `// rush:schema` anchor."
        );
    }
    if legacy_runner {
        // The runner is built in `main`: the older wiring, kept so the app keeps working.
        if report.conflict_note("runner").is_some() {
            // The app builds its own JobRunner under another name: never a second runner,
            // only this job's registration on the existing one.
            print_conflict_note(&report, "runner");
            println!(
                "{}",
                job_register_recipe(&app_crate, &job_snake, &job_pascal)
            );
        } else if !report.wired("runner") {
            println!(
                "{}",
                legacy_job_runner_recipe(&app_crate, &job_snake, &job_pascal)
            );
        } else if !report.wired("register") {
            println!(
                "{}",
                job_register_recipe(&app_crate, &job_snake, &job_pascal)
            );
        }
        println!(
            "\n  • this app builds its JobRunner in src/main.rs, so a test cannot reuse the list of\n    \
             jobs. To keep the list once, move the registrations into one function in src/lib.rs:\n    \
             `pub fn job_runner(app: &Onrush) -> onrush::jobs::JobRunner`, and call it from `main`\n    \
             and from the tests (see the Background Jobs chapter)."
        );
    } else {
        // The one `job_runner` function in src/lib.rs, called by `main` and by every test.
        if report.conflict_note("runner").is_some() {
            // `main` builds a JobRunner under another name: never a second runner.
            print_conflict_note(&report, "runner");
        } else if !report.wired("runner") {
            println!("{}", job_main_recipe(&app_crate));
        }
        if !report.wired("runner-fn") {
            // No `// rush:functions` in src/lib.rs: the whole function, this job included.
            println!("{}", job_fn_recipe(&job_snake, &job_pascal));
        } else if !report.wired("register") {
            // The function exists but has no `// rush:jobs` anchor to add the call at.
            println!(
                "{}",
                job_register_recipe(&app_crate, &job_snake, &job_pascal)
            );
        }
    }
    println!("\n  • enqueue anywhere you hold the repo (a handler, another job):");
    println!("{}", job_enqueue_example(&job_pascal, id));
    println!("\n  • enqueue with a write, so the job commits or rolls back with it (an action");
    println!("    body, or `repo.transaction`; `use onrush::prelude::*;` brings the verbs):");
    println!("{}", job_enqueue_in_action_example(&job_pascal, id));
    println!("\n  • run the generated test:");
    println!("\n        cargo test --test {job_snake}_job");
    Ok(())
}

/// The enqueue example `rush gen job` prints (the subject is a record id of the app's
/// key type).
fn job_enqueue_example(job_pascal: &str, id: idkind::IdKind) -> String {
    format!(
        "\n        onrush::jobs::enqueue(state.repo(), {job_pascal} {{ subject_id: {} }}).await?;",
        generators::job_subject_sample(id)
    )
}

/// The transactional enqueue that `rush gen job` prints: inside an action body, the job
/// commits with the action's update.
fn job_enqueue_in_action_example(job_pascal: &str, id: idkind::IdKind) -> String {
    format!(
        "\n        ctx.enqueue({job_pascal} {{ subject_id: {} }}).await?;",
        generators::job_subject_sample(id)
    )
}

/// The jobs-table step `rush gen job` prints when `// rush:schema` is missing. The table
/// is created in `build_app` (right after `repo.sync_schema()`, so every test booting the
/// app has it; `sync_schema` is safe on `sqlite::memory:`).
fn job_table_recipe() -> String {
    "\n  • in src/lib.rs's build_app, right after `repo.sync_schema().await?;`, create the\n    \
     jobs table (safe on sqlite::memory:, so tests booting build_app have it):\n\n\
     \x20       onrush::jobs::sync_schema(&repo).await?;"
        .to_string()
}

/// Both job steps as one block (the whole recipe, for an app with no wiring at all).
#[cfg(test)]
fn job_wiring_recipe(app_crate: &str, job_snake: &str, job_pascal: &str) -> String {
    format!(
        "{}\n{}\n{}",
        job_table_recipe(),
        job_fn_recipe(job_snake, job_pascal),
        job_main_recipe(app_crate)
    )
}

/// Whether `src/main.rs` builds its own `JobRunner` and `src/lib.rs` has no `job_runner`:
/// an app that `rush gen job` wired before the runner moved into `src/lib.rs`.
fn main_builds_its_own_runner(root: &Path) -> bool {
    let read = |file: &str| fs::read_to_string(root.join(file)).unwrap_or_default();
    let (main, lib) = (read("src/main.rs"), read("src/lib.rs"));
    let code = |src: &str| {
        src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    code(&main).contains("JobRunner::new(") && !code(&lib).contains("fn job_runner(")
}

/// The function step `rush gen job` prints when `src/lib.rs` has no `// rush:functions`
/// anchor to add `job_runner` at. The function holds the one list of jobs: `main` serves its
/// runner, and every test drains it (neither `final_router` nor `Environment::Test` starts
/// services, so tests that boot `build_app` get no live workers: they run jobs inline with
/// `jobs::testing::drain`).
fn job_fn_recipe(job_snake: &str, job_pascal: &str) -> String {
    format!(
        "\n  • in src/lib.rs, add the one function that lists every job (`main` serves its runner,\n    \
         and tests drain it with onrush::jobs::testing::drain; later jobs add a `register` line):\n\n\
         \x20       pub fn job_runner(app: &Onrush) -> onrush::jobs::JobRunner {{\n\
         \x20           onrush::jobs::JobRunner::new(app.repo().clone())\n\
         \x20               .state(app.state().handle())\n\
         \x20               .register::<crate::jobs::{job_snake}::{job_pascal}>()\n\
         \x20       }}"
    )
}

/// The `main` step `rush gen job` prints when `main` does not call `job_runner` and has no
/// `// rush:services` to add the call at: `serve` starts the runner after boot and drains it
/// after the HTTP drain.
fn job_main_recipe(app_crate: &str) -> String {
    format!(
        "\n  • in src/main.rs, next to `serve`, register the runner as a service; serve starts it\n    \
         after boot and drains it after the HTTP drain:\n\n\
         \x20       let (app, router) = {app_crate}::build_app(config).await?;\n\
         \x20       let runner = {app_crate}::job_runner(&app);\n\
         \x20       app.service(runner).serve(router).await"
    )
}

/// The runner step for an app that builds its runner in `main` and has no `// rush:services`
/// to add one at (the older layout).
fn legacy_job_runner_recipe(app_crate: &str, job_snake: &str, job_pascal: &str) -> String {
    format!(
        "\n  • in src/main.rs, next to `serve`, register the runner as a service; serve starts it\n    \
         after boot and drains it after the HTTP drain (tests booting build_app start no\n    \
         workers; run jobs in them with onrush::jobs::testing::drain):\n\n\
         \x20       use {app_crate}::jobs::{job_snake}::{job_pascal};\n\
         \x20       let (app, router) = {app_crate}::build_app(config).await?;\n\
         \x20       let runner = onrush::jobs::JobRunner::new(app.repo().clone())\n\
         \x20           .register::<{job_pascal}>();\n\
         \x20       app.service(runner).serve(router).await"
    )
}

/// The one line `rush gen job` prints when the app already builds a `JobRunner` but the new
/// job cannot be added at a `// rush:jobs` anchor: just the registration.
fn job_register_recipe(app_crate: &str, job_snake: &str, job_pascal: &str) -> String {
    format!(
        "\n  • add this job to the JobRunner you already build (in `job_runner` in src/lib.rs, or in\n    \
         src/main.rs for an older app; the runner and its service are in place, do not create\n    \
         a second one):\n\n\
         \x20       use {app_crate}::jobs::{job_snake}::{job_pascal};\n\
         \x20       .register::<{job_pascal}>()"
    )
}

fn cmd_gen_mailer(args: &[String]) -> Result<(), String> {
    cmd_gen_mailer_at(args, find_app_root)
}

/// [`cmd_gen_mailer`] with the app root supplied (tests pass a temp dir).
fn cmd_gen_mailer_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush gen mailer <Name> [--dry-run]");
        println!();
        println!("Generate a mailer module: src/mailers/<name>.rs — plain functions returning");
        println!("Email values (testable with no transport), delivered through the app-wide");
        println!("Mailer handle carried on the AppState, which it manages on the app (a logging");
        println!("Mailer at `// rush:manage` in src/lib.rs). --dry-run writes nothing and");
        println!("prints the files and edits as JSON.");
        println!();
        println!("EXAMPLE:");
        println!("    rush gen mailer UserMailer");
        return Ok(());
    }
    reject_json_flag(args, "mailer")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("mailer", find_root, |root| cmd_gen_mailer_at(&args, root));
    }
    let name = args
        .first()
        .ok_or("usage: rush gen mailer <Name> [--dry-run]")?;
    validate_type_name(name, "mailer")?;

    let root = find_root()?;
    let mailer_snake = inflect::snake_case(name);
    let mailer_pascal = inflect::pascal_case(name);

    let files = generators::generate_mailer(name);
    let mut edits = wiring::mailer_edits();
    wiring::mark_taken(
        &mut edits,
        "manage",
        "Mailer",
        wiring::mailer_taken(&root, &mailer_snake),
    );
    write_files(&root, &files)?;
    let module_declared = ensure_module_root(&root, "mailers", &mailer_snake)?;
    let dep = gen_auth::ensure_umbrella_feature(&root, "mailer");
    let report = wiring::run(&root, edits, true)?;

    println!("\x1b[32mGenerated\x1b[0m mailer {mailer_pascal}:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    println!("  ~ src/mailers/mod.rs (registered the module)");
    if dep == gen_auth::AuthDep::Added {
        println!("  ~ Cargo.toml (enabled onrush's `mailer` feature)");
    }
    for line in report.summary_lines() {
        println!("{line}");
    }

    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    println!("\nNext, wire it into your app ({wiring_file}):");
    if !module_declared {
        println!("\n  • declare the new module root (top of {wiring_file}):");
        println!("\n        pub mod mailers;");
    }
    if dep == gen_auth::AuthDep::Manual {
        println!("\n  • enable the `mailer` feature on your `onrush` dependency in Cargo.toml:");
        println!("\n        {}", gen_auth::umbrella_feature_line("mailer"));
    }
    if report.conflict_note("manage").is_some() {
        // The app already builds its own Mailer: say where, and add nothing.
        print_conflict_note(&report, "manage");
    } else if !report.wired("manage") {
        println!("\n  • build the Mailer once at boot and carry it on the state:");
        println!("\n        use onrush::mailer::{{Mailer, LoggerAdapter}};");
        println!("        let mailer = Mailer::new(LoggerAdapter::new())   // dev: logs; see");
        println!("            .with_default_from((\"My App\", \"no-reply@example.com\"));");
        println!("        // SmtpAdapter/SendmailAdapter for real delivery, MailboxAdapter to");
        println!("        // browse sent mail in dev — see the Mailers chapter.");
        println!("        let app = Onrush::new(config, repo).manage(mailer);");
    } else {
        println!(
            "\n  • the Mailer is a logging one (dev); swap in SmtpAdapter/SendmailAdapter for"
        );
        println!(
            "    real delivery, MailboxAdapter to browse sent mail in dev — see the Mailers chapter."
        );
        if report.applied("manage") {
            println!(
                "\n  ! a logging Mailer was added to {wiring_file} at `// rush:manage`. If the app already"
            );
            println!(
                "    manages a Mailer built elsewhere (a helper), remove the added lines: the state keeps"
            );
            println!("    the last value of a type, so this one would replace it.");
        }
    }
    println!(
        "\n  • deliver anywhere you hold the state (a job reads it with `ctx.get::<Mailer>()?`):"
    );
    println!("\n        use crate::mailers::{mailer_snake};");
    println!("        use onrush::mailer::Mailer;");
    println!("        let mailer = state.get::<Mailer>().expect(\"managed in build_app\");");
    println!(
        "        mailer.deliver({mailer_snake}::{}(&email, &name)).await?;",
        generators::mailer_message_fn(&mailer_snake)
    );
    Ok(())
}

fn cmd_gen_mcp(args: &[String]) -> Result<(), String> {
    cmd_gen_mcp_at(args, find_app_root)
}

/// [`cmd_gen_mcp`] with the app root supplied (tests pass a temp dir).
fn cmd_gen_mcp_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush gen mcp [server-name] [--dry-run]");
        println!();
        println!("Generate an MCP server module (src/mcp.rs) with an example #[mcp_tool] and a");
        println!("`routes()` that mounts it at /mcp (declared and mounted for you at");
        println!("`// rush:router` in src/lib.rs). Author tools/resources/prompts, expose a");
        println!("Resource's CRUD, and protect the endpoint with OAuth — see the MCP guide.");
        println!("--dry-run writes nothing and prints the files and edits as JSON.");
        println!();
        println!("EXAMPLE:");
        println!("    rush gen mcp my-app");
        return Ok(());
    }
    // The server name is interpolated into a Rust string literal; keep it a plain token.
    reject_json_flag(args, "mcp")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("mcp", find_root, |root| cmd_gen_mcp_at(&args, root));
    }
    let name = args.first().map(String::as_str).unwrap_or("mcp");
    if !inflect::is_valid_name(name) {
        return Err(format!(
            "invalid server name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }

    let root = find_root()?;
    let files = generators::generate_mcp(name);
    write_files(&root, &files)?;
    let module_declared = declare_crate_module(&root, "mcp");
    let report = wiring::run(&root, wiring::mcp_edits(), true)?;

    // The generated module uses `onrush::mcp`; turn on the umbrella's `mcp` feature
    // when we can do so safely (extend the `onrush` dependency's features list),
    // otherwise the recipe below prints the line — exactly like `gen auth`.
    let dep = gen_auth::ensure_umbrella_feature(&root, "mcp");

    println!("\x1b[32mGenerated\x1b[0m MCP server:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    if dep == gen_auth::AuthDep::Added {
        println!("  ~ Cargo.toml (enabled onrush's `mcp` feature)");
    }
    if module_declared {
        println!("  ~ declared `pub mod mcp;` in the crate root");
    }
    for line in report.summary_lines() {
        println!("{line}");
    }
    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    if !report.wired("mount") {
        print_conflict_note(&report, "mount");
    }
    print!(
        "{}",
        mcp_recipe_for(
            name,
            wiring_file,
            dep,
            module_declared,
            report.wired("mount")
        )
    );
    Ok(())
}

/// The post-generation wiring recipe for `gen mcp` — pure, so tests can pin its two
/// load-bearing claims: the MCP framework is a *feature* of the one pinned `onrush`
/// dependency, and the mount is its own `PolicyRouter::independently_authenticated`
/// group — merged into the browser group, the CSRF middleware 403s every MCP call.
#[cfg(test)]
fn mcp_recipe(name: &str, wiring_file: &str, dep: gen_auth::AuthDep) -> String {
    mcp_recipe_for(name, wiring_file, dep, false, false)
}

/// `mcp_recipe` minus the steps the generator already did (`module_declared`: the
/// `pub mod mcp;` line is in the crate root; `mount_wired`: the router mount is in).
fn mcp_recipe_for(
    name: &str,
    wiring_file: &str,
    dep: gen_auth::AuthDep,
    module_declared: bool,
    mount_wired: bool,
) -> String {
    let mut out = String::from("\nNext, wire it into your app:\n");
    if dep == gen_auth::AuthDep::Manual {
        out.push_str(
            "\n  • enable the `mcp` feature the generated module uses on your `onrush`\n    dependency in Cargo.toml:\n",
        );
        out.push_str(&format!(
            "\n        {}\n",
            gen_auth::umbrella_feature_line("mcp")
        ));
    }
    if !module_declared {
        out.push_str(&format!(
            "\n  • declare the module (top of {wiring_file}):\n\n        mod mcp;\n"
        ));
    }
    if !mount_wired {
        out.push_str(&format!(
            "\n  • mount it as its own policy group, NOT inside the browser one — MCP\n    \
         clients are token/JSON callers with no CSRF token, so the browser\n    \
         pipeline would 403 every call. In the scaffold's build_app\n    \
         ({wiring_file}) that's right after the `let mut router = …;` statement, like\n    \
         the introspect mount:\n\n        \
         router = router.merge(PolicyRouter::independently_authenticated(crate::mcp::routes()));\n"
        ));
    }
    out.push_str(&format!(
        "\n  • connect a client (.mcp.json):\n\n        \
         {{ \"mcpServers\": {{ \"{name}\": {{ \"type\": \"http\", \"url\": \"http://localhost:4321/mcp\" }} }} }}\n"
    ));
    out
}

/// Say why a step was left to the recipe when the app already wires a value of the same
/// type itself (`an existing Mailer was found at src/lib.rs:103; not adding another`).
fn print_conflict_note(report: &wiring::Report, key: &str) {
    if let Some(note) = report.conflict_note(key) {
        println!("\n  ! {note}");
    }
}

fn print_gen_help() {
    println!("usage: rush gen <generator> [args]");
    println!();
    println!("GENERATORS:");
    println!(
        "    i18n <default> [languages...]       Wire Fluent catalogs and template translations"
    );
    println!("    deployment [--dry-run]              Generate release, backup and health scripts");
    println!("    form <Name> field:type ...          Typed form + HTML + parsing test");
    println!(
        "    resource <Name> [field:type ...]    Model + derived pages + CRUD tests (--controller: RESTful controller + templates; --eject: the derived templates too)"
    );
    println!(
        "    resource <Name> --model-only        Register a model without routes or CRUD tests"
    );
    println!(
        "    resource <Name> --json [field ...]  Model + JSON API tests (mounted via JsonApi — no HTML)"
    );
    println!(
        "    auth [Name]                         Password authentication: resource + register/login/logout + tests (default name: User)"
    );
    println!(
        "    mcp [server-name]                   MCP server module — an example #[mcp_tool] + routes() at /mcp (OAuth-ready)"
    );
    println!(
        "    live <Name>                         Template-first live view + LiveSession tests"
    );
    println!(
        "    job <Name>                          Background job (onrush-jobs worker) + inline drain test"
    );
    println!(
        "    mailer <Name>                       Mailer module — Email builders + a transport-free test"
    );
    println!(
        "    migration <name>                    Empty timestamped migrations/*.sql for hand-written SQL,"
    );
    println!("                                        plus a paired *.down.sql rollback stub");
    println!(
        "    tailwind                            Tailwind v4 input CSS (standalone CLI, no Node)"
    );
    println!("    secret                              Print a fresh SECRET_KEY_BASE");
    println!();
    println!("FIELD TYPES:");
    print!("{}", generators::field_types_help("    "));
    println!();
    println!("FIELD CONSTRAINTS: append {{…}} to a field to declare its #[rush(...)]");
    println!("constraints. An index alone keeps the default `required`.");
    println!(
        "    title:string{{required,min_length=3,max_length=100}}  price:float{{min=0}}  bio:text{{private}}"
    );
    println!("Keys: {}", generators::constraint_keys_help());
    println!(
        "Optional: `note:string?` (an Option<String>, never required), `count:int?` and `paid_at:datetime?` (Option<i64>), `customer:references?` (a nullable key)."
    );
    println!(
        "Use `status:string{{index}}` or repeat --index venue_id,status for ordinary indexes."
    );
    println!("Use `slot:int{{required,unique(scope=room)}}` to make a slot unique per room.");
    println!(
        "Sequence: `number:int{{sequence}}` or `number:int{{sequence(scope=shop_id)}}` (the server numbers each row)."
    );
    println!(
        "Lifecycle: a bare `created_at` or `updated_at` is the epoch-seconds column that the server stamps."
    );
    println!();
    println!(
        "DRY RUN: every file-writing generator takes --dry-run: nothing is written, and stdout is a JSON"
    );
    println!("report of every path the real run would create or modify (with its kind) and each");
    println!(
        "edit it makes at a `// rush:` anchor. (`--json` is only `resource`'s option: the JSON"
    );
    println!("API variant; `--dry-run` already prints JSON.)");
    println!();
    println!("ID TYPE: `resource`, `auth` and `job` take --id uuid|i64 (the key type of the");
    println!("generated records and users). The flag wins over `[package.metadata.onrush] id` in");
    println!("Cargo.toml (`rush new` writes it); without either it is uuid. `i64` runs on");
    println!("SQLite and PostgreSQL (`database = \"postgres\"` in the same table marks a");
    println!("PostgreSQL app).");
    println!();
    println!("EXAMPLES:");
    println!(
        "    rush gen resource Post 'title:string{{required,max_length=100}}' body:text published:bool"
    );
    println!("    rush gen resource Comment body:text post:references");
    println!("    rush gen resource Order total:money");
}

fn cmd_gen_migration(args: &[String]) -> Result<(), String> {
    cmd_gen_migration_at(args, find_app_root)
}

/// [`cmd_gen_migration`] with the app root supplied (tests pass a temp dir).
fn cmd_gen_migration_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush gen migration <name> [--dry-run]");
        println!();
        println!("Create an empty <UTC timestamp>_<name>.sql for hand-written SQL — the changes");
        println!("`rush db diff` cannot derive (renames, type changes, data fixes) — in the");
        println!("migrations directory of DATABASE_URL (`migrations/<dialect>` when it exists),");
        println!("with a `-- dialect:` header for that database, so `rush db baseline` can tell");
        println!("the dialects apart. A paired <timestamp>_<name>.down.sql stub holds the");
        println!("reverse SQL (`rush db rollback`). The down stub starts with an");
        println!("`-- irreversible:` marker, so");
        println!("rollback refuses the version until you write the reverse and remove the");
        println!("marker (or leave it, if the change truly cannot be undone).");
        println!("Apply with `rush db migrate`. Names use lowercase letters, digits and '_'.");
        println!("--dry-run writes nothing and prints the two files as JSON.");
        return Ok(());
    }
    reject_json_flag(args, "migration")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("migration", find_root, |root| {
            cmd_gen_migration_at(&args, root)
        });
    }
    let name = args
        .first()
        .ok_or("usage: rush gen migration <name> [--dry-run]")?;
    let root = find_root()?;
    let files = migration_files_for(&root, name, &database_url(&root))?;
    write_files(&root, &files)?;
    for (path, _) in &files {
        println!("\x1b[32mGenerated\x1b[0m {path}");
    }
    println!("\nWrite your SQL in the first file (statements end with `;`, `--` comments are");
    println!("stripped) and the SQL that reverses it in the .down.sql file — replacing its");
    println!("`-- irreversible:` marker, which otherwise makes `rush db rollback` refuse the");
    println!("version. Apply with `rush db migrate`; undo with `rush db rollback`.");
    Ok(())
}

// --- `rush db …` — managed migrations -------------------------------------------------

fn cmd_db(args: &[String]) -> Result<(), String> {
    if wants_help(args) || args.is_empty() {
        print_db_help();
        return Ok(());
    }
    match args.first().map(String::as_str) {
        Some("migrate") => cmd_db_migrate(),
        Some("rollback") => cmd_db_rollback(&args[1..]),
        Some("status") => cmd_db_status(),
        Some("diff") => cmd_db_diff(&args[1..]),
        Some("baseline") => cmd_db_baseline(&args[1..]),
        Some("mark-applied") => cmd_db_mark_applied(&args[1..]),
        Some("rehash") => cmd_db_rehash(&args[1..]),
        Some("copy") => cmd_db_copy(&args[1..]),
        Some("backup" | "restore" | "verify" | "rehearse" | "maintenance") => sqlite::run(args),
        Some(other) => Err(format!(
            "unknown db command {other:?}. Try `baseline`, `diff`, `migrate`, `rollback`, \
             `status`, `mark-applied`, `rehash`, `copy`, `backup`, `verify`, `restore`, `rehearse`, or `maintenance`."
        )),
        None => unreachable!("handled by is_empty above"),
    }
}

fn print_db_help() {
    println!("usage: rush db <command>");
    println!();
    println!("SQLITE FILES");
    println!("    backup <file>               Snapshot DATABASE_URL into a new file and verify it");
    println!("    verify <file>               Check integrity and foreign keys");
    println!(
        "    restore <file> --to <new>    Create a verified database without overwriting files"
    );
    println!("    rehearse <backup> [--to <new-file>]    Migrate and verify a private copy");
    println!("    maintenance <operation>     optimize, checkpoint or vacuum DATABASE_URL");
    println!();
    println!("COMMANDS:");
    println!("    diff [name]    Derive a migration from the app's models vs. the live schema,");
    println!("                   plus a paired <ts>_<name>.down.sql rollback payload.");
    println!("                   Needs the models, so it runs `cargo run --quiet -- db diff`");
    println!("                   (requires the scaffold's `maybe_run_cli` hook in src/main.rs).");
    println!("    baseline [name] [--catch-up]");
    println!(
        "                   Adopt managed migrations at any point. Writes the first migration"
    );
    println!(
        "                   (a CREATE TABLE for every model). A database that already has the"
    );
    println!("                   tables records it as applied without running it; a fresh or test");
    println!("                   database applies it with `migrate`. --catch-up first adds the");
    println!(
        "                   columns and indexes the database lacks (rows stay). Also switches"
    );
    println!("                   `prepare_schema` in src/lib.rs from sync_schema to migrate.");
    println!("                   Runs through the app binary, so it takes --features.");
    println!("    mark-applied <version> [--catch-up | --force]");
    println!("                   Record a migration as applied without running it, for a database");
    println!(
        "                   that already matches the file. First it checks the tables, columns,"
    );
    println!(
        "                   NOT NULL and foreign keys (with ON DELETE) of the file, and refuses"
    );
    println!("                   with a list if they do not match;");
    println!("                   --force skips the check. Standalone. --catch-up first adds");
    println!(
        "                   the columns and indexes that a database made by sync_schema lacks"
    );
    println!("                   (production after a `baseline --catch-up`); it runs through the");
    println!("                   app binary, so it takes --features.");
    println!("    rehash <version>");
    println!("                   Record the checksum of an applied file as it is on disk now.");
    println!(
        "                   `migrate` records a checksum for each file it applies and refuses"
    );
    println!("                   while an applied file differs from it. Revert the edit, or use");
    println!("                   `rehash` when the edit is deliberate. Standalone.");
    println!("                   A <version> (here and in mark-applied) is the full file name, or");
    println!("                   its whole timestamp, or a longer start that fits one file.");
    println!("    migrate        Apply pending migrations/*.sql in order, recording each (and its");
    println!(
        "                   checksum) in schema_migrations. Standalone: connects to DATABASE_URL"
    );
    println!("                   directly (default: sqlite:rush.db, resolved at the app root).");
    println!("    rollback [n]   Undo the newest n applied versions (default 1) by applying");
    println!("                   their *.down.sql files and removing the ledger rows. Refuses");
    println!("                   up front — rolling back nothing — when any targeted version");
    println!("                   lacks a down file or carries an `-- irreversible:` marker.");
    println!("                   Standalone, like migrate.");
    println!("    status         List migrations and whether each is applied; versions without");
    println!("                   a down file are flagged, and so is an applied file that changed");
    println!("                   on disk (`modified`). Standalone.");
    println!("    copy --from <url> --to <url> [--truncate] [--table <name>] [--skip <name>]");
    println!("                   Copy every table of one database into another, SQLite or");
    println!("                   PostgreSQL in either direction. Both need the schema already");
    println!("                   (`migrate`). The target must be empty unless --truncate. The");
    println!("                   copy is one transaction, keeps ids, and moves the PostgreSQL");
    println!("                   counters. Stop the app first. Runs through the app binary, so");
    println!("                   it takes --features (--features postgres for a PostgreSQL URL).");
    println!();
    println!(
        "Migrations live in ./migrations at the app root. An app with two database dialects keeps"
    );
    println!(
        "the second in ./migrations/<dialect> (sqlite or postgres), which the app and `rush db`"
    );
    println!(
        "pick by DATABASE_URL; `baseline` creates it. RUSH_MIGRATIONS_DIR overrides the choice."
    );
    println!("See also `rush gen migration`.");
}

/// The database URL for the standalone `db` commands: `DATABASE_URL` or the
/// framework's dev default, with a relative SQLite path resolved against the app
/// root (matching where `cargo run` creates it, regardless of the current
/// directory `rush` was invoked from).
fn database_url(root: &Path) -> String {
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:rush.db".to_string());
    let url = onrush_core::Config::normalize_sqlite_url(&url).unwrap_or(url);
    if let Some(path) = url.strip_prefix("sqlite:")
        && path != ":memory:"
        && !path.starts_with('/')
    {
        return format!("sqlite:{}", root.join(path).display());
    }
    url
}

/// The files of `rush gen migration <name>` for the database at `url`. They follow its dialect:
/// the directory that `rush db migrate` reads for it (`migrations/<dialect>` when that exists),
/// and a `-- dialect:` header, so a later `rush db baseline` for a second dialect can tell which
/// dialect `migrations/` holds.
fn migration_files_for(
    root: &Path,
    name: &str,
    url: &str,
) -> Result<Vec<(String, String)>, String> {
    let dialect = dialect_of_url(url);
    let dir = match dialect {
        Some(d) => migrations_dir_in(root, d),
        None => root.join(onrush_orm::migrations::migrations_dir()),
    };
    let dir = dir
        .strip_prefix(root)
        .unwrap_or(&dir)
        .to_string_lossy()
        .replace('\\', "/");
    generators::migration_files(
        name,
        &onrush_orm::migrations::utc_version_timestamp(),
        dialect,
        &dir,
    )
}

/// The dialect of a database URL (`sqlite` or `postgres`), `None` for any other scheme.
fn dialect_of_url(url: &str) -> Option<&'static str> {
    let scheme = url.split(':').next()?;
    match scheme {
        "sqlite" => Some("sqlite"),
        "postgres" | "postgresql" => Some("postgres"),
        _ => None,
    }
}

/// Run an async `db` action against a model-less repo on `DATABASE_URL` — the
/// same `onrush_orm::migrations` functions the in-app hook uses; `migrate` and
/// `status` never need the models. `command` is the `rush` subcommand being run
/// (e.g. `"db migrate"`), so a failed connect can name its fallback exactly.
fn with_repo<F>(command: &str, action: F) -> Result<(), String>
where
    F: AsyncFnOnce(onrush_orm::Repo, std::path::PathBuf) -> onrush_orm::Result<()>,
{
    let root = find_app_root()?;
    let url = database_url(&root);
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| format!("could not start the async runtime: {e}"))?;
    let vars: std::collections::HashMap<String, String> = std::env::vars().collect();
    runtime.block_on(async move {
        let repo = connect_standalone(command, &url, &vars).await?;
        // The directory follows the dialect of `DATABASE_URL`: `migrations/<dialect>`,
        // else `migrations`, unless `RUSH_MIGRATIONS_DIR` is set.
        let dir = match repo.sql_backend() {
            Ok(onrush_orm::SqlBackend::Postgres) => migrations_dir_in(&root, "postgres"),
            Ok(_) => migrations_dir_in(&root, "sqlite"),
            Err(_) => root.join(onrush_orm::migrations::migrations_dir()),
        };
        action(repo, dir)
            .await
            .map_err(|e| onrush_orm::migrations::cli_message(&e))
    })
}

/// Connect the repo of a standalone `rush db` command. It reads the same pool variables as
/// the app (`DATABASE_POOL_SIZE`, `DATABASE_POOL_TIMEOUT`, from `vars`), so a PostgreSQL pool
/// of one is refused by `migrate`, as the migrations chapter says.
async fn connect_standalone(
    command: &str,
    url: &str,
    vars: &std::collections::HashMap<String, String>,
) -> Result<onrush_orm::Repo, String> {
    let pool = onrush_orm::PoolOptions::from_env_map(vars)
        .map_err(|e| onrush_orm::migrations::cli_message(&e))?;
    onrush_orm::Repo::builder()
        .pool(pool)
        .connect(url)
        .await
        .map_err(|e| connect_failure(command, e.to_string()))
}

/// The migrations directory under the app `root` for one dialect (the rule of
/// `onrush::orm::migrations::migrations_dir_for`).
fn migrations_dir_in(root: &Path, dialect: &str) -> PathBuf {
    onrush_orm::migrations::resolve_dir(root, dialect, false)
}

/// Explain a failed standalone connect. When the driver refused the URL's backend
/// because this `rush` build lacks its feature (toasty's "`postgresql` feature not
/// enabled"), name both fixes: reinstall the CLI (it now builds the postgres driver
/// unconditionally, so any current install has it), or run the command through the
/// app binary — the scaffold's own `postgres` feature builds the driver there.
fn connect_failure(command: &str, message: String) -> String {
    if !message.contains("feature not enabled") {
        return message;
    }
    let version = env!("CARGO_PKG_VERSION");
    format!(
        "{message}\n       \
         This `rush` binary was built without the driver for that DATABASE_URL. Either\n       \
         reinstall the CLI — current builds carry the `postgres` driver unconditionally:\n\n           \
         cargo install --locked onrush-cli --version ={version}\n\n       \
         or run the command through the app itself, whose scaffold carries a matching\n       \
         `postgres` feature:\n\n           \
         cargo run --features postgres -- {command}\n"
    )
}

/// `rush db baseline [name] [--catch-up]`: the app binary writes the baseline (it
/// needs the models). On success this switches `prepare_schema` in `src/lib.rs` from
/// `sync_schema` to migrations, so the app and its tests apply the files.
fn cmd_db_baseline(args: &[String]) -> Result<(), String> {
    let root = find_app_root()?;
    ensure_db_hook(&root, "db baseline")?;
    delegate_to_app(&root, &["db", "baseline"], args)?;
    match switch_to_migrations(&root.join("src/lib.rs"))? {
        SchemaSwitch::Switched => println!(
            "src/lib.rs: `prepare_schema` now applies migrations (it no longer calls sync_schema)"
        ),
        SchemaSwitch::AlreadyMigrations => {
            println!("src/lib.rs: `prepare_schema` already applies migrations; nothing to switch")
        }
        SchemaSwitch::NoMarker => println!(
            "src/lib.rs has no `// rush:schema-mode` line. Replace your `repo.sync_schema().await?` \
             with:\n\n    onrush::orm::migrations::migrate(&repo, \
             &onrush::orm::migrations::migrations_dir_for(&repo)).await?;\n\nand do the same in \
             src/bin/seed.rs."
        ),
    }
    if upgrade_migrate_line(&root.join("src/lib.rs"))? {
        println!(
            "src/lib.rs: `prepare_schema` now picks `migrations/<dialect>` for the database \
             (it ignored the dialect before)"
        );
    }
    Ok(())
}

const SYNC_MODE_LINE: &str = "repo.sync_schema().await // rush:schema-mode";
const MIGRATE_MODE_LINE: &str = "onrush::orm::migrations::migrate(repo, &onrush::orm::migrations::migrations_dir_for(repo))\n        .await\n        .map(|_| ()) // rush:schema-mode";
/// The text of the migrate line before 0.30. It ignores the dialect of the database.
const OLD_MIGRATE_MODE_LINE: &str = "onrush::orm::migrations::migrate(repo, &onrush::orm::migrations::migrations_dir())\n        .await\n        .map(|_| ()) // rush:schema-mode";

/// What [`switch_to_migrations`] found in `lib.rs`.
#[derive(Debug, PartialEq, Eq)]
enum SchemaSwitch {
    /// The marked `sync_schema` line now applies migrations.
    Switched,
    /// The marked line already applies migrations (a second `rush db baseline`, for
    /// example for another dialect).
    AlreadyMigrations,
    /// No marked line: an older app, or a hand-edited one. The caller prints the recipe.
    NoMarker,
}

/// Whether the `lib.rs` text has a marked `prepare_schema` line that applies migrations (the
/// state after `rush db baseline`), not `sync_schema`.
fn text_applies_migrations(text: &str) -> bool {
    text.lines()
        .any(|l| l.contains("// rush:schema-mode") && !l.contains("sync_schema"))
        && text.contains("migrations::migrate(")
}

/// Whether the app of `root` runs migrations (`prepare_schema` switched by `rush db baseline`).
/// Its tables then come from `rush db diff`, never from a `sync_schema` call in `build_app`.
fn app_runs_migrations(root: &Path) -> bool {
    fs::read_to_string(root.join("src/lib.rs")).is_ok_and(|text| text_applies_migrations(&text))
}

/// Rewrite the marked `prepare_schema` line of `lib.rs` to apply migrations.
fn switch_to_migrations(lib: &Path) -> Result<SchemaSwitch, String> {
    let Ok(text) = fs::read_to_string(lib) else {
        return Ok(SchemaSwitch::NoMarker);
    };
    if !text.contains(SYNC_MODE_LINE) {
        return Ok(if text_applies_migrations(&text) {
            SchemaSwitch::AlreadyMigrations
        } else {
            SchemaSwitch::NoMarker
        });
    }
    fs::write(lib, text.replacen(SYNC_MODE_LINE, MIGRATE_MODE_LINE, 1))
        .map_err(|e| format!("could not write {}: {e}", lib.display()))?;
    Ok(SchemaSwitch::Switched)
}

/// Rewrite the pre-0.30 migrate line of `prepare_schema` (it reads `migrations_dir()`) to
/// the dialect-aware one. `Ok(false)` when the file has no such line.
fn upgrade_migrate_line(lib: &Path) -> Result<bool, String> {
    let Ok(text) = fs::read_to_string(lib) else {
        return Ok(false);
    };
    if !text.contains(OLD_MIGRATE_MODE_LINE) {
        return Ok(false);
    }
    fs::write(
        lib,
        text.replacen(OLD_MIGRATE_MODE_LINE, MIGRATE_MODE_LINE, 1),
    )
    .map_err(|e| format!("could not write {}: {e}", lib.display()))?;
    Ok(true)
}

/// `rush db copy --from <url> --to <url>`: the app binary copies (it needs the models). It
/// reads no `DATABASE_URL`: the two URLs are the arguments.
fn cmd_db_copy(args: &[String]) -> Result<(), String> {
    for flag in ["--from", "--to"] {
        if !args.iter().any(|a| a == flag) {
            return Err(format!(
                "usage: rush db copy --from <url> --to <url> [--truncate] [--table <name>] \
                 [--skip <name>] [--batch <rows>]\n       missing {flag}"
            ));
        }
    }
    let root = find_app_root()?;
    ensure_db_hook(&root, "db copy")?;
    delegate_to_app(&root, &["db", "copy"], args)
}

/// `rush db mark-applied <version>`: standalone, like `migrate`. With `--catch-up` it
/// needs the models, so the app binary runs it (and it takes `--features`).
fn cmd_db_mark_applied(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--catch-up") && args.iter().any(|a| a == "--force") {
        return Err("`--force` and `--catch-up` do not combine: `--catch-up` already makes the database match".to_string());
    }
    if args.iter().any(|a| a == "--catch-up") {
        let root = find_app_root()?;
        ensure_db_hook(&root, "db mark-applied --catch-up")?;
        return delegate_to_app(&root, &["db", "mark-applied"], args);
    }
    let force = args.iter().any(|a| a == "--force");
    let rest: Vec<&String> = args.iter().filter(|a| *a != "--force").collect();
    let [version] = rest[..] else {
        return Err("usage: rush db mark-applied <version> [--catch-up | --force]".to_string());
    };
    let version = version.clone();
    with_repo("db mark-applied", async move |repo, dir| {
        if force {
            onrush_orm::migrations::mark_applied_unchecked(&repo, &dir, &version).await?;
        } else {
            onrush_orm::migrations::mark_applied(&repo, &dir, &version).await?;
        }
        println!("recorded {version} as applied (not run)");
        Ok(())
    })
}

/// A managed-migrations app has a database that `sync_schema` does not touch, so the
/// new table does not exist until a migration creates it. Say so before the tests
/// fail with "no such table".
fn print_migration_reminder(root: &Path, table: &str, name: &str) {
    print_migration_reminder_for(root, &format!("the `{table}` table does"), name);
}

/// [`print_migration_reminder`] for any new tables: `what` is the subject of the
/// sentence, for example "the `users` tables do".
pub(crate) fn print_migration_reminder_for(root: &Path, what: &str, name: &str) {
    if !app_uses_migrations(root) {
        return;
    }
    println!("\nThis app uses managed migrations, so {what} not exist yet:");
    println!("  rush db diff add_{name}   # writes migrations/<ts>_add_{name}.sql — review it");
    println!("  rush db migrate           # applies it to your dev database");
    println!("  (tests apply the migration files on their own database)");
}

/// Whether the app at `root` manages its schema with migrations: a migration file
/// exists in the migrations directory, or `prepare_schema` applies them.
pub(crate) fn app_uses_migrations(root: &Path) -> bool {
    let base = root.join(onrush_orm::migrations::migrations_dir());
    let has_sql = |dir: &Path| {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .any(|e| e.path().extension().is_some_and(|x| x == "sql"))
            })
            .unwrap_or(false)
    };
    // A dialect subdirectory (`migrations/postgres`) counts too.
    let has_files = has_sql(&base)
        || ["sqlite", "postgres"]
            .iter()
            .any(|dialect| has_sql(&base.join(dialect)));
    has_files
        || fs::read_to_string(root.join("src/lib.rs"))
            .map(|src| src.contains("migrations::migrate("))
            .unwrap_or(false)
}

/// `rush db rehash <version>`: standalone, like `migrate`.
fn cmd_db_rehash(args: &[String]) -> Result<(), String> {
    let [version] = args else {
        return Err("usage: rush db rehash <version>".to_string());
    };
    let version = version.clone();
    with_repo("db rehash", async move |repo, dir| {
        onrush_orm::migrations::rehash(&repo, &dir, &version).await?;
        println!("recorded the checksum of {version} as it is on disk now (not run)");
        Ok(())
    })
}

fn cmd_db_migrate() -> Result<(), String> {
    with_repo("db migrate", async |repo, dir| {
        let report = onrush_orm::migrations::migrate(&repo, &dir).await?;
        for version in &report.checksums_recorded {
            println!(
                "note: recorded the checksum of {version} as the file is now (the ledger had none)"
            );
        }
        if report.applied.is_empty() {
            println!(
                "nothing to apply ({} already applied)",
                report.previously_applied
            );
        } else {
            for version in &report.applied {
                println!("applied {version}");
            }
            println!(
                "{} applied, {} previously applied",
                report.applied.len(),
                report.previously_applied
            );
        }
        Ok(())
    })
}

/// `rush db rollback [n]`: standalone like `migrate` — only `DATABASE_URL` and the
/// migrations directory are needed (the down files carry the SQL; no models).
fn cmd_db_rollback(args: &[String]) -> Result<(), String> {
    let steps = match args {
        [] => 1,
        [n] => n
            .parse::<usize>()
            .ok()
            .filter(|steps| *steps >= 1)
            .ok_or_else(|| {
                format!(
                    "invalid rollback count {n:?}: expected a positive integer, e.g. `rush db rollback 2`"
                )
            })?,
        _ => return Err("usage: rush db rollback [n]".to_string()),
    };
    with_repo("db rollback", async move |repo, dir| {
        let report = onrush_orm::migrations::rollback(&repo, &dir, steps).await?;
        if report.rolled_back.is_empty() {
            println!("nothing to roll back");
        } else {
            for version in &report.rolled_back {
                println!("rolled back {version}");
            }
            println!("{} rolled back", report.rolled_back.len());
        }
        Ok(())
    })
}

fn cmd_db_status() -> Result<(), String> {
    with_repo("db status", async |repo, dir| {
        let rows = onrush_orm::migrations::status(&repo, &dir).await?;
        if rows.is_empty() {
            println!("no migrations in {}", dir.display());
        } else {
            for row in rows {
                println!(
                    "{} {}{}{}",
                    if row.applied { "applied" } else { "pending" },
                    row.version,
                    if row.has_down { "" } else { "  (no down file)" },
                    if row.modified {
                        "  (modified since it was applied)"
                    } else {
                        ""
                    }
                );
            }
        }
        Ok(())
    })
}

/// Split cargo feature-selection flags (`--features <list>`, `--features=<list>`,
/// `-F <list>`, `--no-default-features`) out of `args`, so `rush dev`, `seed`,
/// `console`, `db diff`, `routes` and `schema` can build the app with the same
/// features a plain `cargo run --features …` would (the scaffold's `postgres`
/// feature is the usual case). Returns `(cargo_flags, remaining_args)`. Scanning
/// stops at a bare `--`: what follows belongs to the app binary and is left alone,
/// `--` included.
pub(crate) fn split_cargo_feature_flags(
    args: &[String],
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut flags = Vec::new();
    let mut rest = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => {
                rest.push(arg.clone());
                rest.extend(iter.by_ref().cloned());
            }
            "--no-default-features" => flags.push(arg.clone()),
            "--features" | "-F" => {
                let value = iter.next().filter(|v| !v.starts_with('-')).ok_or_else(|| {
                    format!("`{arg}` needs a feature list, e.g. `{arg} postgres`")
                })?;
                flags.push("--features".to_string());
                flags.push(value.clone());
            }
            other if other.starts_with("--features=") || other.starts_with("-F=") => {
                let value = other.split_once('=').map_or("", |(_, v)| v);
                if value.is_empty() {
                    return Err(format!("`{other}` needs a feature list"));
                }
                flags.push("--features".to_string());
                flags.push(value.to_string());
            }
            _ => rest.push(arg.clone()),
        }
    }
    Ok((flags, rest))
}

/// `rush db diff` needs the app's **models**, and those exist only in the app
/// binary — so this delegates to `cargo run --quiet -- db diff`, which the
/// scaffold's `main.rs` routes into `onrush::orm::migrations::maybe_run_cli`.
/// Refuses with the wiring recipe when the app hasn't installed that hook.
fn cmd_db_diff(args: &[String]) -> Result<(), String> {
    let root = find_app_root()?;
    ensure_db_hook(&root, "db diff")?;
    delegate_to_app(&root, &["db", "diff"], args)
}

/// Run `cargo run --quiet --bin <app> -- <subcommand…> <extra…>` at the app root —
/// the delegation the model-needing commands share (`db diff`, `routes`, `schema`):
/// the models/routes exist only in the app binary, so the CLI runs the binary.
fn delegate_to_app(root: &Path, subcommand: &[&str], extra: &[String]) -> Result<(), String> {
    run_delegated(
        &subcommand.join(" "),
        delegate_command(root, subcommand, extra, &[])?,
    )
}

/// The environment of a command that only inspects the app but boots it (`rush routes`). With no
/// `DATABASE_URL` the default is `sqlite:rush.db`, and opening it would create that file in the
/// app directory. So the command gets a database in memory instead. A `DATABASE_URL` that the
/// user sets stays as it is.
fn inspection_env_for(database_url: Option<&str>) -> Vec<(&'static str, &'static str)> {
    match database_url {
        Some(url) if !url.trim().is_empty() => Vec::new(),
        _ => vec![("DATABASE_URL", "sqlite::memory:")],
    }
}

/// The `cargo run` command of [`delegate_to_app`], with extra environment variables for the
/// app binary. It is not run yet, so a test can read its arguments and environment.
fn delegate_command(
    root: &Path,
    subcommand: &[&str],
    extra: &[String],
    env: &[(&str, &str)],
) -> Result<std::process::Command, String> {
    let (cargo_flags, extra) = split_cargo_feature_flags(extra)?;
    let mut command = std::process::Command::new("cargo");
    command
        .args(delegate_args(root, subcommand, &cargo_flags, &extra))
        .envs(env.iter().copied())
        .current_dir(root);
    Ok(command)
}

/// Run a delegated `cargo run -- <label>` command and map its exit status.
fn run_delegated(label: &str, mut command: std::process::Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|e| format!("could not run `cargo run -- {label}`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(delegate_failure(label, status))
    }
}

/// The delegated command of `rush routes`. The app boots to record its routes, so with no
/// `database_url` it gets a database in memory and creates no `rush.db` (R9-15).
fn routes_command(
    root: &Path,
    args: &[String],
    database_url: Option<&str>,
) -> Result<std::process::Command, String> {
    delegate_command(root, &["routes"], args, &inspection_env_for(database_url))
}

/// The error of a delegated `cargo run -- <label>` that did not succeed. The app binary exits
/// with `1` after it printed a refusal (`error: …` with its advice) and with `2` after it
/// printed a usage line. Another `rush` line on top would only hide that text, so the message
/// is empty and `main` prints nothing more. Any other status is a crash or a failed build: the
/// message names the command and the status.
fn delegate_failure(label: &str, status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(1 | 2) => String::new(),
        _ => format!("`cargo run -- {label}` failed ({status})"),
    }
}

/// The cargo argv [`delegate_to_app`] runs, separated so tests can pin it. The app's
/// binary is named explicitly (`--bin <package>`): the scaffold ships two binaries
/// (the app + src/bin/seed.rs), and on apps predating the scaffold's `default-run` a
/// bare `cargo run` fails with "could not determine which binary to run". When the
/// `[package] name` can't be read, fall back to a bare `cargo run` (fine on
/// single-binary apps, and cargo's own error names the ambiguity otherwise).
fn delegate_args(
    root: &Path,
    subcommand: &[&str],
    cargo_flags: &[String],
    extra: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "--quiet".into()];
    args.extend(cargo_flags.iter().cloned());
    if let Some(package) = gen_auth::app_package_name(root) {
        args.push("--bin".into());
        args.push(package);
    }
    args.push("--".into());
    args.extend(subcommand.iter().map(|s| s.to_string()));
    args.extend(extra.iter().cloned());
    args
}

/// Whether any binary source under `root` (src/main.rs or src/bin/*) mentions
/// `needle` — the best-effort detection for the scaffold's `main()` hooks.
fn app_hook_wired(root: &Path, needle: &str) -> bool {
    let mut sources = vec![root.join("src/main.rs")];
    if let Ok(entries) = fs::read_dir(root.join("src/bin")) {
        sources.extend(entries.flatten().map(|e| e.path()));
    }
    sources.iter().any(|path| {
        fs::read_to_string(path)
            .map(|src| src.contains(needle))
            .unwrap_or(false)
    })
}

/// Best-effort check that the app's binary routes `db`/`schema` arguments into
/// `onrush::orm::migrations::maybe_run_cli` — without it, `cargo run -- db diff`
/// (or `-- schema`) would ignore the arguments and start serving.
fn ensure_db_hook(root: &Path, what: &str) -> Result<(), String> {
    if app_hook_wired(root, "maybe_run_cli") {
        Ok(())
    } else {
        let app = gen_auth::app_crate_name(root).unwrap_or_else(|| "my_app".to_string());
        Err(format!(
            "this app's src/main.rs doesn't call `onrush::orm::migrations::maybe_run_cli`, so \
             `cargo run -- {what}` would start the server instead.\n       \
             Add the hook to main() before building the app:\n\n           \
             if let Some(code) = onrush::orm::migrations::maybe_run_cli_with(|url| async move {{\n               \
             {app}::connect_repo(&url).await\n           \
             }}).await? {{\n               \
             std::process::exit(code);\n           \
             }}\n           \
             let config = Config::from_env()?;\n"
        ))
    }
}

/// Best-effort check for the **post-build** routes hook,
/// `onrush::web::routes::maybe_run_cli` — the registry is populated while the
/// router is built, so this one goes *between* `build_app` and `serve`.
fn ensure_routes_hook(root: &Path) -> Result<(), String> {
    if app_hook_wired(root, "routes::maybe_run_cli") {
        Ok(())
    } else {
        Err(
            "this app's src/main.rs doesn't call `onrush::web::routes::maybe_run_cli`, so \
             `cargo run -- routes` would start the server instead of printing the routes.\n       \
             Add the hook to main() after the app is built (building the router is what\n       \
             records the routes):\n\n           \
             let (app, router) = my_app::build_app(config).await?;\n           \
             if let Some(code) = onrush::web::routes::maybe_run_cli() {\n               \
             std::process::exit(code);\n           \
             }\n           \
             app.serve(router).await\n"
                .to_string(),
        )
    }
}

// --- `rush routes` / `rush schema` — machine-readable dumps ---------------------------

/// `rush routes [--json]`: print the routes onrush generated for the app. The route
/// registry lives in the app binary (populated while the router is built), so this
/// delegates to `cargo run --quiet -- routes`, handled by the scaffold's post-build
/// `onrush::web::routes::maybe_run_cli` hook.
fn cmd_routes(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush routes [--json]");
        println!("       rush routes --check-templates [DIR]");
        println!();
        println!("Print the HTTP routes onrush generated for this app (controllers, JSON API,");
        println!("MCP, observability) — an aligned table by default, a JSON array with --json.");
        println!("Delegates to `cargo run --quiet -- routes` (requires the scaffold's");
        println!("`onrush::web::routes::maybe_run_cli` hook after build_app in src/main.rs).");
        println!("With no DATABASE_URL the app boots on a database in memory, so the command");
        println!("leaves no rush.db behind.");
        println!();
        println!("Hand-registered `.route(...)` handlers aren't in the registry unless the app");
        println!("registers them itself:");
        println!(
            "    onrush::web::routes::register(\"GET\", \"/about\", \"app\", \"About page\");"
        );
        println!();
        println!("--check-templates [DIR] lints DIR's templates (default: the app's configured");
        println!("templates dir, else \"templates\") for static links — href/action/hx-*");
        println!("attributes and path(\"…\") calls — that match no route declared through");
        println!("`onrush::routes! {{ ... }}`. Prints each finding and exits 1 if any are found,");
        println!("0 if clean. An app with no `routes!` invocation has nothing to check against");
        println!("and always exits 0.");
        return Ok(());
    }
    let root = find_app_root()?;
    ensure_routes_hook(&root)?;
    let database_url = std::env::var("DATABASE_URL").ok();
    run_delegated(
        "routes",
        routes_command(&root, args, database_url.as_deref())?,
    )
}

/// `rush schema [--json]`: print every registered resource schema (fields,
/// constraints, relationships, identities, actions, private columns). The schemas
/// live in the app binary's resource inventory, so this delegates to
/// `cargo run --quiet -- schema`, handled by the scaffold's pre-build
/// `onrush::orm::migrations::maybe_run_cli` hook (no database is touched).
fn cmd_schema(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush schema [--json]");
        println!();
        println!("Print every registered resource schema: fields with constraints,");
        println!("relationships, identities, actions, and private columns — a human summary");
        println!("by default, full JSON with --json (the `describe_resource` MCP shape).");
        println!("Delegates to `cargo run --quiet -- schema` (requires the scaffold's");
        println!("`onrush::orm::migrations::maybe_run_cli` hook in src/main.rs).");
        return Ok(());
    }
    let root = find_app_root()?;
    ensure_db_hook(&root, "schema")?;
    delegate_to_app(&root, &["schema"], args)
}

/// `rush seed [args]`: populate dev data by running the app's `src/bin/seed.rs`
/// (Rails' `db:seed`, adapted). Rust can't interpret a loose script, so the seed is
/// a real binary — `rush seed` runs `cargo run --quiet --bin seed`, forwarding any
/// extra args after `--`. When the seed binary is absent (an older app, or one not
/// scaffolded by `rush new`), it refuses with the recipe to create it rather than
/// letting cargo emit an opaque "no bin target named `seed`" error.
fn cmd_seed(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush seed [-- args]");
        println!();
        println!("Populate development data by running this app's src/bin/seed.rs — connect");
        println!("the repo, sync the schema, and insert sample rows (Rails' `db:seed`, adapted).");
        println!("Runs `cargo run --quiet --bin seed`; anything after `--` is forwarded to the");
        println!("seed binary's own args. `rush new` scaffolds src/bin/seed.rs for you; edit it");
        println!("to add `repo.create` calls (models register themselves via `register_all()`).");
        return Ok(());
    }
    let root = find_app_root()?;
    ensure_seed_bin(&root)?;
    let (cargo_flags, args) = split_cargo_feature_flags(args)?;
    let status = std::process::Command::new("cargo")
        .args(["run", "--quiet"])
        .args(&cargo_flags)
        .args(["--bin", "seed", "--"])
        .args(&args)
        .current_dir(&root)
        .status()
        .map_err(|e| format!("could not run `cargo run --bin seed`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`cargo run --bin seed` failed ({status})"))
    }
}

/// Refuse `rush seed` with an actionable recipe when the app has no `src/bin/seed.rs`
/// — cargo's own "no bin target named `seed`" is far less obvious than naming the
/// file and pointing at `rush new`, which scaffolds it.
fn ensure_seed_bin(root: &Path) -> Result<(), String> {
    if root.join("src/bin/seed.rs").exists() {
        Ok(())
    } else {
        Err(
            "this app has no src/bin/seed.rs, so `cargo run --bin seed` has nothing to run.\n       \
             Create one (a `#[tokio::main] async fn main`) that gets the repo from the\n       \
             `connect_repo(&config.database_url)` of src/lib.rs (the function that\n       \
             build_app calls), calls the `prepare_schema(&repo)` of src/lib.rs, and inserts\n       \
             rows with `repo.create::<Model>(&params)`. An app without `connect_repo` moves\n       \
             its `Repo::builder()` chain from build_app into one (docs/src/cli.md). Apps\n       \
             made with `rush new` (this CLI's version) already include it."
                .to_string(),
        )
    }
}

/// `rush console [-- args]`: a REPL over the app's own database — `rails console` /
/// `iex -S mix`, adapted to a language that can't `eval`. Rust code can't be
/// interpreted at runtime, so the console is a real binary (`src/bin/console.rs`,
/// same shape as `src/bin/seed.rs`) offering a small set of built-in commands plus
/// arbitrary SQL against the app's own connection — real read/write data access, no
/// generated-per-resource glue required. `rush console` runs
/// `cargo run --quiet --bin console`, forwarding any extra args after `--`.
fn cmd_console(args: &[String]) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush console [-- args]");
        println!();
        println!("Open a REPL against this app's own database (every registered model, via");
        println!("`connect_repo` in src/lib.rs — no per-resource opt-in needed): `resources`");
        println!("lists registered resources, `schema <Name>` describes one, anything else runs");
        println!("as raw SQL against the connection the app itself would use. `rush new`");
        println!("scaffolds src/bin/console.rs for you; runs `cargo run --quiet --bin console`.");
        println!();
        println!("Anything after `--` forwards to the console binary's own argv, unused by the");
        println!("scaffolded console.rs (a no-op there); it's for a custom console.rs you edit.");
        return Ok(());
    }
    let root = find_app_root()?;
    ensure_console_bin(&root)?;
    let (cargo_flags, args) = split_cargo_feature_flags(args)?;
    let status = std::process::Command::new("cargo")
        .args(["run", "--quiet"])
        .args(&cargo_flags)
        .args(["--bin", "console", "--"])
        .args(&args)
        .current_dir(&root)
        .status()
        .map_err(|e| format!("could not run `cargo run --bin console`: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`cargo run --bin console` failed ({status})"))
    }
}

/// Refuse `rush console` with an actionable recipe when the app has no
/// `src/bin/console.rs` — mirrors [`ensure_seed_bin`].
fn ensure_console_bin(root: &Path) -> Result<(), String> {
    if root.join("src/bin/console.rs").exists() {
        Ok(())
    } else {
        Err(
            "this app has no src/bin/console.rs, so `cargo run --bin console` has nothing to \
             run.\n       \
             Create one (a `#[tokio::main] async fn main`) that gets the repo from the\n       \
             `connect_repo(&config.database_url)` of src/lib.rs and reads\n       \
             lines from stdin, running each as SQL via `repo.db().connection()` +\n       \
             `toasty::sql::query(sql).exec(&mut conn)`. Apps made with `rush new` (this CLI's\n       \
             version) already include it."
                .to_string(),
        )
    }
}

fn cmd_gen_tailwind(args: &[String]) -> Result<(), String> {
    cmd_gen_tailwind_at(args, find_app_root)
}

/// [`cmd_gen_tailwind`] with the app root supplied (tests pass a temp dir).
fn cmd_gen_tailwind_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush gen tailwind [--dry-run]");
        println!();
        println!("Scaffold a Tailwind v4 setup for the standalone CLI (no Node/npm):");
        println!("assets/tailwind.css imports Tailwind and scans your .rs sources, and the");
        println!("layout is pointed at the built static/app.css (`// rush:manage` in");
        println!("src/lib.rs). --dry-run writes nothing and prints the files and edits as JSON.");
        return Ok(());
    }
    reject_json_flag(args, "tailwind")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("tailwind", find_root, |root| {
            cmd_gen_tailwind_at(&args, root)
        });
    }
    let root = find_root()?;
    let files = generators::tailwind_files();
    write_files(&root, &files)?;
    let report = wiring::run(&root, wiring::tailwind_edits(), true)?;
    println!("\x1b[32mGenerated\x1b[0m a no-Node Tailwind v4 setup:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    for line in report.summary_lines() {
        println!("{line}");
    }
    println!("\nBuild your CSS with the standalone Tailwind CLI (no Node required):");
    println!("  1. Download the v4 binary for your OS from");
    println!("     https://github.com/tailwindlabs/tailwindcss/releases (tailwindcss-*)");
    println!("  2. Build (add --watch in dev):");
    println!("     tailwindcss -i assets/tailwind.css -o static/app.css --minify");
    if !report.wired("assets") {
        println!("\nThen, in build_app, point the layout at it:");
        println!("  let app = Onrush::new(config, repo)");
        println!("      .assets(Assets::default().stylesheet_href(\"/static/app.css\"))");
        println!("      /* … .templates(\"templates\").startup() as before */;");
    }
    println!("  // The scaffold already serves static/ via .static_assets(\"/static\",");
    println!(
        "  // \"static\", app.config().environment)? and the Dockerfile builds the digest. Avoid a"
    );
    println!("  // second /static (it conflicts), and build app.css before `docker build`.");
    println!("  // static_assets content-hashes static/ and serves the hashed URLs");
    println!("  // `immutable` for a year; the layout's stylesheet_href is rewritten to the");
    println!(
        "  // hashed URL automatically. In templates, wrap other assets: asset(\"/static/logo.png\")."
    );
    println!(
        "\nDev shortcut (zero build): .assets(Assets::default().tailwind_play()) on the builder."
    );
    Ok(())
}

/// Whether the parent resource of a `--nested` child has no source file yet: neither the
/// derived module nor a controller of the scaffold's layout.
fn parent_missing(root: &Path, rel: &str) -> bool {
    !root.join(format!("src/resources/{rel}.rs")).exists()
        && !root
            .join(format!("src/controllers/{rel}_controller.rs"))
            .exists()
}

/// What a printed `routes!` recipe names as the mount of a parent that is not routed yet.
/// A parent with its own controller file keeps the controller form. One without it (derived
/// pages) is written `derived crate::resources::<rel>::<Target>`: no `PostsController` exists.
fn parent_mount_recipe(
    derived: bool,
    has_controller_file: bool,
    rel: &str,
    target: &str,
    controller: &str,
) -> String {
    if derived || !has_controller_file {
        format!("derived crate::resources::{rel}::{target}")
    } else {
        format!("crate::controllers::{rel}_controller::{controller}")
    }
}

/// The `PolicyRouter::api` mount printed by `gen resource --json` — pure, so a test
/// can pin that it is a PolicyRouter group (a bare `Router` doesn't merge into the
/// scaffold's `PolicyRouter`, and the browser group's CSRF would 403 JSON writes).
fn json_mount_recipe(struct_name: &str, table: &str) -> String {
    format!(
        "\n  • mount the JSON CRUD as its own `PolicyRouter::api` group (api pipeline: CSRF\n    \
         only when a session cookie is present — the right shape for token/JSON clients;\n    \
         NOT merged into the browser group, which would 403 every cookie-less write). The Policy layer is\n    \
         REQUIRED: with none installed, every data request is denied (secure by\n    \
         default). `AllowAll` makes the API public — write your own Policy, or make\n    \
         the resource actor-aware (#[rush(actor)]), to gate it. In build_app, right\n    \
         after the `let mut router = …;` statement:\n\n        \
         use onrush::json::JsonApi;\n        \
         use onrush::web::authz::{{AllowAll, shared}};\n        \
         use onrush::web::axum::Extension;\n\n        \
         router = PolicyRouter::api(\n            \
         JsonApi::new()\n                \
         .resource::<{struct_name}>(\"/api/{table}\")\n                \
         .into_router()\n                \
         .layer(Extension(shared(AllowAll))),\n            \
         app.state().clone(),\n        \
         )\n        \
         .merge(router);\n"
    )
}

fn cmd_gen_resource(args: &[String]) -> Result<(), String> {
    cmd_gen_resource_at(args, find_app_root)
}

// Storage-only generators share the same module registration and migration advice.
fn write_model(root: &Path, module: &str, body: String, advice: &str) -> Result<(), String> {
    let file = format!("src/resources/{module}.rs");
    write_files(root, &[(file.clone(), body)])?;
    if !register_module(
        &root.join("src/resources/mod.rs"),
        &format!("pub mod {module};"),
    ) {
        println!("Add `pub mod {module};` to src/resources/mod.rs.");
    }
    println!("Generated {file} without routes.{advice}");
    print_migration_reminder(root, &inflect::pluralize(module), module);
    Ok(())
}

/// [`cmd_gen_resource`] with the app root supplied (tests pass a temp dir).
fn cmd_gen_resource_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!(
            "usage: rush gen resource <Name> [--model-only | --eject | --controller] [--json] [--nested] [--id uuid|i64] [--index col,col] [--dry-run] [field:type{{constraint,…}} ...]"
        );
        println!();
        println!(
            "Generate a resource (Toasty model + #[derive(Resource)] constraints) and end-to-end"
        );
        println!("CRUD tests (tests/<table>_crud.rs), register the module in the scaffold's mod");
        println!("roots and wire the route into src/lib.rs at its `// rush:routes` anchor. The");
        println!("pages are the framework's: the route is `resources \"/<table>\" => derived");
        println!("crate::resources::<name>::<Name>;` and there is no controller or template to");
        println!("maintain. The name is singular — the generator pluralizes it everywhere.");
        println!();
        println!(
            "--eject also writes templates/<table>_{{index,show,form}}.html, copies of the built-in"
        );
        println!(
            "pages (the same output, yours to edit); `rush eject <Name>` does that later for a"
        );
        println!(
            "resource generated without it, and `--pages` there adds a ResourcePages skeleton."
        );
        println!();
        println!("--model-only writes the model and registers its module. It skips routes,");
        println!("controllers, page templates and CRUD tests, including for integer IDs.");
        println!("--draft generates private, versioned storage for FormDraft. It adds no routes.");
        println!("--controller writes the older shape instead: a RESTful controller, its page");
        println!("templates (src/controllers/<name>_controller.rs, templates/<table>_*.html) and");
        println!("tests for them. A resource gets a controller on its own, with a note saying");
        println!("why, when it has an `attachment` field (the upload route is a controller's), a");
        println!("combination of an owner and a second reference, or `--id i64`");
        println!(
            "(PostgreSQL; its output is pinned and the derived pages are tested on uuid keys)."
        );
        println!("`--nested` has its own rule (below).");
        println!();
        println!(
            "--nested serves the resource under its parent: `rush gen resource Comment body:text"
        );
        println!(
            "post:references --nested` generates `/posts/{{post_id}}/comments` (the one non-owner"
        );
        println!("`references` field names the parent) as derived pages: the foreign key is");
        println!(
            "`#[rush(parent)]`, stamped from the parent in the URL and never a form field; the pages load"
        );
        println!(
            "the parent through the requester's read scope and a record under another parent is a 404."
        );
        println!(
            "The `resources \"/comments\" => derived …;` line goes inside the parent's `resources` block in"
        );
        println!(
            "`routes!` (the parent may be derived or a controller; it must be a `resources` statement,"
        );
        println!(
            "otherwise the lines are printed). `--eject` writes templates/comments_*.html too. `--controller`"
        );
        println!(
            "writes the older nested controller instead (`conn.parent()`, a `readonly` key), and so do `--id i64`"
        );
        println!(
            "and a second `references` field (an `{{actor}}` owner), with a note. Not with `--json`."
        );
        println!();
        println!("--dry-run writes nothing and prints the files and edits as JSON (here `--json`");
        println!("keeps its meaning: the JSON API resource).");
        println!();
        println!("--id picks the key type: uuid (the default) generates `pub id: Uuid` (and uuid");
        println!(
            "paths in the controller and tests). The flag wins over `[package.metadata.onrush]"
        );
        println!(
            "id` in Cargo.toml (which `rush new` writes); without either it is uuid. `--id i64`"
        );
        println!("runs on SQLite and PostgreSQL. A");
        println!("`references` FK takes its parent's key type, read from `pub id` in");
        println!("src/resources/<parent>.rs (the app's type when that file is missing).");
        println!();
        println!("FIELD TYPES:");
        print!("{}", generators::field_types_help("    "));
        println!();
        println!("FIELD CONSTRAINTS: an optional {{…}} suffix declares the field's #[rush(...)]");
        println!("constraints. An index alone keeps the default `required`.");
        println!(
            "    title:string{{required,min_length=3,max_length=100}}  price:float{{min=0}}  bio:text{{private}}"
        );
        println!("Keys: {}", generators::constraint_keys_help());
        println!(
            "Optional: `note:string?` (an Option<String>, never required), `count:int?` and `paid_at:datetime?` (Option<i64>), `customer:references?` (a nullable key)."
        );
        println!(
            "Use `status:string{{index}}` or repeat --index venue_id,status for ordinary indexes."
        );
        println!("Use `slot:int{{required,unique(scope=room)}}` to make a slot unique per room.");
        println!(
            "Sequence: `number:int{{sequence}}` or `number:int{{sequence(scope=shop_id)}}` (the server numbers each row)."
        );
        println!(
            "Lifecycle: a bare `created_at` or `updated_at` is the epoch-seconds column that the server stamps."
        );
        println!("(quote the token in shells that expand braces, e.g. zsh)");
        println!();
        println!("EXAMPLES:");
        println!(
            "    rush gen resource Post 'title:string{{required,max_length=100}}' body:text published:bool"
        );
        println!("    rush gen resource Comment body:text post:references");
        println!("    rush gen resource Book --from-db books [--dry-run]   # private model only");
        println!(
            "    rush gen resource PostTag post:references tag:references --join [--editable]"
        );
        println!(
            "      --join adds a unique pair and links both generated models, without CRUD routes."
        );
        println!(
            "      --editable enables the first model’s picker and JSON/MCP relationship operations."
        );
        println!(
            "    rush gen resource Article --json title:string body:text   # JSON API, no HTML"
        );
        return Ok(());
    }
    // `--json`: the same model, but the surface is the JSON API (`JsonApi`)
    // instead of an HTML controller + templates.
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if args.iter().any(|s| s == "--from-db") {
        let [name, flag, table] = args.as_slice() else {
            return Err("usage: rush gen resource Book --from-db books [--dry-run]".into());
        };
        if flag != "--from-db" {
            return Err("put --from-db between the model and table names".into());
        }
        let root = find_root()?;
        let url = database_url(&root);
        if dry {
            return dry_run(
                "resource --from-db",
                || Ok(root),
                |scratch| from_db::generate(&scratch()?, name, table, &url),
            );
        }
        return from_db::generate(&root, name, table, &url);
    }
    let json = args.iter().any(|a| a == "--json");
    if dry {
        // `--json` keeps its meaning here: `--dry-run` previews the HTML resource,
        // `--json --dry-run` the JSON API one; either way the report is JSON.
        let generator = if json {
            "resource --json"
        } else if args.iter().any(|a| a == "--model-only") {
            "resource --model-only"
        } else if args.iter().any(|a| a == "--draft") {
            "resource --draft"
        } else {
            "resource"
        };
        return dry_run(generator, find_root, |root| {
            cmd_gen_resource_at(&args, root)
        });
    }
    let args: Vec<String> = args.iter().filter(|a| *a != "--json").cloned().collect();
    let (join, args) = wiring::take_flag(&args, "--join");
    let (editable, args) = wiring::take_flag(&args, "--editable");
    if editable && !join {
        return Err("use --editable with --join to enable editing on the first resource".into());
    }
    let (draft, args) = wiring::take_flag(&args, "--draft");
    let (nested, args) = wiring::take_flag(&args, "--nested");
    let (controller_flag, args) = wiring::take_flag(&args, "--controller");
    let (eject, args) = wiring::take_flag(&args, "--eject");
    let (model_only, args) = wiring::take_flag(&args, "--model-only");
    let mut index_specs = Vec::new();
    let mut rest = Vec::new();
    let mut tokens = args.into_iter();
    while let Some(token) = tokens.next() {
        if token == "--index" {
            index_specs.push(
                tokens
                    .next()
                    .ok_or("--index needs columns, e.g. --index venue_id,status")?,
            );
        } else if let Some(columns) = token.strip_prefix("--index=") {
            index_specs.push(columns.to_owned());
        } else {
            rest.push(token);
        }
    }
    if draft && !index_specs.is_empty() {
        return Err("--draft uses a fixed model and takes no --index".into());
    }
    let args = rest;
    if model_only && (draft || nested || join || json || controller_flag || eject) {
        return Err("--model-only takes fields, --id, --index and --dry-run. It cannot be combined with a route or another generator mode.".into());
    }
    if controller_flag && eject {
        return Err(
            "`--controller` and `--eject` do not combine: a controller comes with its \
                    own page templates, and `--eject` copies the derived pages' templates"
                .to_string(),
        );
    }
    if json && (controller_flag || eject) {
        return Err(format!(
            "`--{}` does not combine with `--json`: the JSON API has no pages",
            if eject { "eject" } else { "controller" }
        ));
    }
    if nested && json {
        return Err(
            "`--nested` and `--json` do not combine yet: the JSON API has no nested mount \
             (`/api/posts/{post_id}/comments`). Generate the JSON resource flat, or the HTML \
             one with `--nested`"
                .to_string(),
        );
    }
    let (id_flag, args) = idkind::extract_id_flag(&args)?;
    let args = args.as_slice();
    let name = args.first().ok_or(
        "usage: rush gen resource <Name> [--model-only | --eject | --controller] [--json] [--nested] [--id uuid|i64] [--index col,col] [--dry-run] [field:type ...]",
    )?;
    // The name flows into generated Rust (struct/module/table) via case helpers that don't
    // strip punctuation, so validate it's a plain identifier — no code injection.
    if !inflect::is_valid_name(name) {
        return Err(format!(
            "invalid resource name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    // A Rust keyword would land in `pub mod …;` / `pub struct …` and break the build.
    if inflect::is_rust_keyword(name) {
        return Err(format!(
            "{name:?} is a Rust keyword, so the generated module/struct wouldn't compile; pick another resource name (e.g. \"Kind\" instead of \"Type\")"
        ));
    }
    // A prelude collision (Session, Form, Field, …) generates code that shadows the
    // framework type and fails with a wall of confusing trait errors — refuse early.
    if let Some(collision) = inflect::prelude_collision(name) {
        return Err(format!(
            "resource name {name:?} collides with `onrush::prelude::{collision}` — the generated controller would shadow it and fail to compile; pick another name (e.g. \"User{collision}\")"
        ));
    }
    // An already-plural name silently mangles every derived form (`Posts` →
    // `/postses` routes + `PostsesController`) — refuse with the singular instead.
    if let Some(singular) = inflect::probably_plural(name) {
        let singular_pascal = inflect::pascal_case(&singular);
        let plural = inflect::pluralize(&singular);
        let mangled = inflect::pluralize(&inflect::snake_case(name));
        return Err(format!(
            "resource name {name:?} looks plural — declare resources in the singular; the \
             generator derives the plural forms for you ({singular_pascal} → `/{plural}` routes + \
             {plural_pascal}Controller), while a plural input mangles them into `/{mangled}` + \
             {mangled_pascal}Controller. Did you mean `rush gen resource {singular_pascal}`?",
            plural_pascal = inflect::pascal_case(&plural),
            mangled_pascal = inflect::pascal_case(&mangled),
        ));
    }
    // Generators only run inside an onrush app (and write relative to its root), so
    // `rush gen resource` can't silently scatter src/ files into arbitrary directories.
    let root = find_root();
    // The key type: `--id`, then the app's `[package.metadata.onrush] id`, then uuid.
    // Resolved before the fields parse so their error texts advise in the right type;
    // outside an app the field errors still come first, as before.
    let (id, database) = match &root {
        Ok(root) => idkind::resolve_app(id_flag, root)?,
        Err(_) => (id_flag.unwrap_or_default(), idkind::Database::default()),
    };
    if join && (draft || nested || controller_flag || json || eject) {
        return Err("--join creates a link resource without routes. Use two references and optional extra columns.".into());
    }
    if draft {
        if args.len() != 1 || nested || controller_flag || json || eject {
            return Err(
                "usage: rush gen resource <Name> --draft [--id uuid|i64] [--dry-run]".into(),
            );
        }
        let root = root?;
        let owner = match idkind::parent_key(&root, "user", "User") {
            idkind::ParentKey::Known(kind) => kind,
            _ => id,
        };
        let module = inflect::snake_case(name);
        let model = inflect::pascal_case(name);
        let body = format!(
            r#"//! Saved form progress. Always load it through the signed-in actor.
use onrush::prelude::*;

#[onrush::resource]
#[rush(sign_in_required)]
pub struct {model} {{
    #[key] #[auto] pub id: {key},
    #[index] #[rush(actor)] pub owner_id: {owner},
    #[rush(lock_version)] pub revision: i64,
    #[rush(updated_at)] pub updated_at: i64,
    // Store FormDraft::encode() here. Never send the saved JSON to the browser.
    #[rush(private)] pub payload: String,
}}

impl onrush::orm::StoredDraft for {model} {{
    fn draft_payload(&self) -> &str {{ &self.payload }}
    fn draft_revision(&self) -> i64 {{ self.revision }}
    fn draft_updated_at(&self) -> i64 {{ self.updated_at }}
}}
"#,
            key = id.rust_type(),
            owner = owner.rust_type()
        );
        return write_model(&root, &module, body, " Use update_with_version for edits.");
    }
    let mut fields = generators::parse_fields_for(&args[1..], id)?;
    generators::add_indexes(&mut fields, &index_specs)?;
    if join && fields.iter().any(|f| !f.indexes.is_empty()) {
        return Err(
            "--join already indexes both keys. Add custom indexes on the generated model.".into(),
        );
    }
    for note in generators::lifecycle_notes(&args[1..]) {
        eprintln!("{note}");
    }
    for note in generators::hide_notes(&fields) {
        eprintln!("{note}");
    }
    let root = root?;
    // An `{actor}` reference to a model that does not exist yet is just the owner column.
    for note in generators::drop_missing_actor_targets(&mut fields, id, |r| {
        !matches!(
            idkind::parent_key(&root, &r.rel_name, &r.target),
            idkind::ParentKey::Missing
        )
    }) {
        eprintln!("{note}");
    }
    // A `references` FK follows its parent's key (read from the parent's source); a
    // missing parent file or an unrecognised `pub id` falls back to `id` with a note.
    let notes = generators::resolve_reference_types(&mut fields, id, |r| {
        idkind::parent_key(&root, &r.rel_name, &r.target)
    })?;
    for note in &notes {
        eprintln!("{note}");
    }
    if join {
        return gen_join::generate(&root, name, &fields, id, editable);
    }
    if model_only {
        generators::check_sequence_scopes(&fields, false)?;
        let body = generators::model_source(name, &fields, id, false, None);
        return write_model(&root, &inflect::snake_case(name), body, "");
    }
    // A plain `references` field is a writable key on the derived form: a `<select>` of the
    // target's rows when the target marks a text column `#[rush(label)]`, else a plain input.
    if !(nested || json || controller_flag || id != idkind::IdKind::Uuid) {
        for note in generators::missing_label_notes(&fields, |r| {
            idkind::target_has_label(&root, &r.rel_name, &r.target)
        }) {
            eprintln!("{note}");
        }
    }
    generators::check_sequence_scopes(&fields, nested)?;
    // An optional reference is a nullable key on the derived pages: no controller, no nesting.
    if fields.iter().any(|f| f.reference.is_some() && f.optional)
        && (nested || json || controller_flag || id != idkind::IdKind::Uuid)
    {
        return Err(
            "an optional reference (`customer:references?`) is a nullable key on the derived pages: \
             use it without `--nested`, `--json`, `--controller` or `--id i64`, or declare the \
             nullable `belongs_to` by hand"
                .to_string(),
        );
    }
    // `--nested`: pick the parent and make its foreign key `readonly` (stamped from the URL).
    let mut nest = if nested {
        Some(generators::prepare_nested(&mut fields)?)
    } else {
        None
    };
    // Derived nested pages need the app's route table: is the parent mounted `derived` (and at
    // which path)? Anything else (a controller, or not routed yet) keeps the controller's rules.
    let nested_derived_ok = match &mut nest {
        Some(parent) => {
            let routes_src = ["src/lib.rs", "src/main.rs"]
                .iter()
                .find_map(|f| fs::read_to_string(root.join(f)).ok())
                .unwrap_or_default();
            if let Some(path) = wiring::find_derived_mount(&routes_src, &parent.target) {
                parent.parent_derived = true;
                parent.table = path.trim_start_matches('/').to_string();
            }
            generators::nested_derived_blockers(&fields, id)
        }
        None => Vec::new(),
    };
    // An `{actor}` column must hold the user model's key: read it like a parent's.
    let user = match idkind::parent_key(&root, "user", "User") {
        idkind::ParentKey::Known(kind) => kind,
        _ => id,
    };
    for note in generators::actor_kind_notes(&fields, user) {
        eprintln!("{note}");
    }
    // The generated tests import the app crate (`my_app::build_app`) — same
    // requirement as `gen auth`.
    let app_crate = gen_auth::app_crate_name(&root).ok_or_else(|| {
        "could not read the package name from Cargo.toml at the app root — the generated \
         tests import the app crate (`my_app::build_app`), so a `[package] name = \"…\"` \
         entry is required"
            .to_string()
    })?;

    // Once `gen auth` has wired `SessionRevocationVerifier`, a primed `log_in` names no
    // account and is refused, so an actor-owned resource's tests register a real owner.
    let owner = if wiring::session_revocation_wired(&root) {
        generators::OwnerSignIn::Registered
    } else {
        generators::OwnerSignIn::PrimedSession
    };
    if json {
        // The JSON surface (`JsonApi`) has no upload endpoint — an
        // attachment column would just sit there, settable by nothing (`gen`
        // already excludes it from the request/response schema; see
        // `field_is_form_input`). Warn loudly rather than silently generating a
        // column no client can ever populate.
        if fields.iter().any(|f| f.attachment) {
            eprintln!(
                "note: `:attachment` fields get no upload endpoint with --json; wire \
                 onrush_web::attachments manually"
            );
        }
        return gen_json_resource(&root, name, &fields, &app_crate, id, database, owner);
    }

    // Derived pages (no controller, no templates) unless the resource needs a controller
    // (`--nested`, `--controller`, or something only a controller wires).
    let blockers = if nest.is_some() {
        nested_derived_ok
    } else {
        generators::derived_blockers(&fields, id)
    };
    let derived = !controller_flag && blockers.is_empty();
    if !derived && fields.iter().any(|f| f.reference.is_some() && f.optional) {
        return Err(format!(
            "an optional reference needs the derived pages, but this resource gets a controller: {}",
            blockers.join("; ")
        ));
    }
    if let Some(note) =
        generators::open_resource_note(&fields, derived, nest.as_ref().map(|p| p.target.as_str()))
    {
        eprintln!("{note}");
    }
    if let (true, Some(parent)) = (derived, &nest) {
        generators::use_parent_attribute(&mut fields, parent);
    }
    if eject && !derived {
        // `--controller` was refused with `--eject` above, so a blocker it is.
        return Err(format!(
            "`--eject` copies the derived pages' templates, but this resource gets a \
             controller (which writes its own): {}",
            blockers.join("; ")
        ));
    }
    if !derived && !controller_flag {
        // Not the user's choice: say why the default is not what they get.
        println!(
            "note: generating a controller for {name}: {}",
            blockers.join("; ")
        );
    }
    let files = generators::for_database(
        match &nest {
            Some(parent) if derived => generators::generate_nested_derived_resource(
                name,
                &fields,
                &app_crate,
                id,
                owner,
                user == idkind::IdKind::Uuid,
                parent,
                eject,
            ),
            Some(parent) => generators::generate_nested_resource(
                name,
                &fields,
                &app_crate,
                id,
                owner,
                user == idkind::IdKind::Uuid,
                parent,
            ),
            None if derived => generators::generate_derived_resource_with_sign_in(
                name, &fields, &app_crate, id, owner, eject,
            ),
            None => {
                generators::generate_resource_with_sign_in(name, &fields, &app_crate, id, owner)
            }
        },
        id,
        database,
    );
    let singular = inflect::snake_case(name);
    let struct_name = inflect::pascal_case(name);
    let controller = generators::controller_name(name);
    let table = inflect::pluralize(&singular);
    let attachment_names: Vec<&str> = fields
        .iter()
        .filter(|f| f.attachment)
        .map(|f| f.name.as_str())
        .collect();
    let parent_paths: Vec<String> = fields
        .iter()
        .filter_map(|f| f.reference.as_ref())
        .map(|r| inflect::pluralize(&r.rel_name))
        .collect();
    let mut edits = match &nest {
        Some(parent) => {
            if derived {
                // A derived parent names the placeholder after its type: never an `as`.
                let param =
                    (!parent.parent_derived && !parent.param_derivable).then(|| parent.fk.clone());
                wiring::nested_derived_resource_edits(
                    &singular,
                    &struct_name,
                    &table,
                    &parent.table,
                    param.as_deref(),
                )
            } else {
                let param = (!parent.param_derivable).then(|| parent.fk.clone());
                wiring::nested_resource_edits(
                    &singular,
                    &controller,
                    &table,
                    &parent.table,
                    param.as_deref(),
                )
            }
        }
        None if derived => wiring::derived_resource_edits(&singular, &struct_name, &table),
        None => wiring::resource_edits(
            &singular,
            &controller,
            &table,
            &attachment_names,
            &parent_paths,
        ),
    };
    // The step whose anchor decides whether a recipe is printed.
    let routes_key = if nest.is_some() { "nest" } else { "routes" };
    wiring::mark_taken(
        &mut edits,
        "storage",
        "storage backend",
        wiring::storage_taken(&root, &singular),
    );
    write_files(&root, &files)?;
    ensure_test_helper(&root, database, &app_crate)?;

    // Register the new modules so the generated files compile in without manual
    // editing (best-effort: only when the scaffold's mod roots exist).
    let registered_modules = register_module(
        &root.join("src/resources/mod.rs"),
        &format!("pub mod {singular};"),
    ) && (derived
        || register_module(
            &root.join("src/controllers/mod.rs"),
            &format!("pub mod {singular}_controller;"),
        ));
    // The routes, the parent `declare` and the attachment storage go in at the
    // anchors; each printed step below appears only when its edit could not be made.
    let report = wiring::run(&root, edits, true)?;

    println!("\x1b[32mGenerated\x1b[0m resource {struct_name}:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    if registered_modules {
        if derived {
            println!("  ~ src/resources/mod.rs (registered the module)");
        } else {
            println!("  ~ src/resources/mod.rs, src/controllers/mod.rs (registered modules)");
        }
    }
    for line in report.summary_lines() {
        println!("{line}");
    }

    // The printed recipe must compile verbatim: imports, module declarations (when the
    // scaffold roots are absent), repo registration, and the router mount.
    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    // The rest of this recipe's router step assumes an `onrush::routes! { ... }`
    // block already exists to paste `resources "/{table}" => …;` into — true for
    // every scaffold `rush new` has produced since 0.12.0, but NOT for an app
    // upgrading from an older scaffold (its router is still a chain of
    // `.merge(RouterExt::resources::<…>())` calls, no `routes!` block anywhere).
    // Pasting the printed `resources "/…" => …;` line into such an app doesn't
    // compile — there's no macro invocation for it to land inside. Detect that
    // up front and print one extra leading step instead of leaving the user to
    // discover the missing block from a confusing "macro not found" error.
    let wiring_src = fs::read_to_string(root.join(wiring_file)).unwrap_or_default();
    let has_routes_macro = wiring_src.contains("onrush::routes!");
    let attachment_fields: Vec<&generators::Field> =
        fields.iter().filter(|f| f.attachment).collect();
    // The header only when there is something under it: with every anchor in place
    // the summary line above ("~ src/lib.rs (wired: …)") already says it all.
    let any_step = !has_routes_macro
        || !registered_modules
        || !report.wired(routes_key)
        || (!attachment_fields.is_empty() && !report.wired("storage"))
        || fields.iter().any(|f| f.reference.is_some());
    if any_step {
        println!("\nNext, wire it into your app ({wiring_file}):");
    }
    if !has_routes_macro {
        println!("\n  • this app has no `onrush::routes! {{ ... }}` block yet (it predates onrush");
        println!(
            "    0.12.0's verified paths — see the CHANGELOG's 0.12.0 upgrade note) — add one"
        );
        println!("    above your `pub mod`/`mod resources`/`mod controllers` declarations in");
        println!("    {wiring_file}, replacing any existing `.resources::<…>()` / `.route(…)`");
        println!("    chain calls on the router with it:");
        println!("\n        onrush::routes! {{");
        println!("            get \"/\" => home;");
        println!("        }}");
        println!(
            "\n    …then build the router from it where the old `.resources::<…>()`/`.route(…)`"
        );
        println!(
            "    chain started — `PolicyRouter::browser(routes(), state)` — as a fresh `rush new`"
        );
        println!("    scaffold's src/lib.rs does; see that file for the exact pattern.");
    }
    if !registered_modules {
        println!("\n  • this app doesn't use the scaffold's module roots, so declare the");
        println!("    generated modules yourself (top of {wiring_file}):");
        println!("\n        mod resources {{ pub mod {singular}; }}");
        if !derived {
            println!("        mod controllers {{ pub mod {singular}_controller; }}");
        }
    }
    if let (Some(parent), false) = (&nest, report.wired("nest")) {
        // The parent is not a `resources` statement in `routes!` (or `routes!` is not where the
        // app routes): the nesting goes inside the parent's own block.
        let (pt, pc) = (&parent.table, &parent.controller);
        let pm = &parent.rel;
        // The child names the parent's model and its relation: with no parent file, the app
        // does not compile and nothing is nested. Say the order first, before the recipe.
        if parent_missing(&root, pm) {
            println!(
                "\n  ! {} does not exist yet (no src/resources/{pm}.rs), so {struct_name} is not \
                 wired and the app does not compile until it does. Next:",
                parent.target
            );
            println!(
                "      1. run `rush gen resource {} …` (the parent comes first, then its children)",
                parent.target
            );
            println!(
                "      2. nest {struct_name} in the block of that parent, as the step below shows"
            );
        }
        let as_part = if parent.param_derivable || parent.parent_derived {
            String::new()
        } else {
            format!(" as {}", parent.fk)
        };
        let parent_mount = parent_mount_recipe(
            parent.parent_derived,
            root.join(format!("src/controllers/{pm}_controller.rs"))
                .exists(),
            pm,
            &parent.target,
            pc,
        );
        let child_mount = if derived {
            format!("derived crate::resources::{singular}::{struct_name}")
        } else {
            format!("crate::controllers::{singular}_controller::{controller}")
        };
        println!(
            "\n  • nest it under {} in `onrush::routes! {{ ... }}`: the parent must be a",
            parent.target
        );
        println!(
            "    `resources` statement there — replace its line with a block holding the child:"
        );
        println!("\n        resources \"/{pt}\" => {parent_mount}{as_part} {{");
        println!("            resources \"/{table}\" => {child_mount};");
        println!("        }}");
        println!(
            "\n    (`{}` not generated or routed yet? `rush gen resource {} …` first. This serves",
            parent.target, parent.target
        );
        if derived {
            // No handlers to write: the derived pages load and check the parent themselves.
            println!(
                "    `/{pt}/{{{}}}/{table}`; the derived pages load and check the parent. Keep",
                parent.fk
            );
            println!("    anything the parent's `{{ }}` block already holds, e.g. `actions …;`.)");
        } else {
            println!(
                "    `/{pt}/{{{}}}/{table}` — read the parent in handlers with `conn.parent()`.)",
                parent.fk
            );
        }
    } else if nest.is_none() && !report.wired("routes") && derived {
        println!("\n  • paste this line inside `onrush::routes! {{ ... }}` (near the top of");
        println!("    {wiring_file} — see docs/src/controllers-routing.md's \"Derived pages\"):");
        println!(
            "\n        resources \"/{table}\" => derived crate::resources::{singular}::{struct_name};"
        );
    } else if !report.wired("routes") && nest.is_none() {
        println!("\n  • import the generated types:");
        println!("\n        use crate::controllers::{singular}_controller::{controller};");
        // Aliased per resource (`upload_cover as post_upload_cover`, not a bare
        // `use ... upload_cover;`): two resources with the same attachment field
        // name (e.g. `Post cover:attachment` and `Image cover:attachment`) would
        // otherwise both bring an `upload_cover` into scope and collide (E0252) the
        // moment both are wired into the same router module.
        for f in &attachment_fields {
            println!(
                "        use crate::controllers::{singular}_controller::upload_{n} as {singular}_upload_{n};",
                n = f.name
            );
        }
        println!("\n  • paste these lines inside `onrush::routes! {{ ... }}` (near the top of");
        println!("    {wiring_file} — see docs/src/controllers-routing.md's \"Verified paths\"");
        println!(
            "    section): this wires the router AND makes `path!`/`path()` verify every link"
        );
        println!("    to {table}, in generated code and your own:");
        println!("\n        resources \"/{table}\" => {controller};");
        // Attachment fields each get their own dedicated multipart route, declared
        // the same way (not a bare `.route(...)` off to the side) — so a link to it,
        // like the upload form's `path!(...)` action in the generated controller, is
        // verified too. A `Conn` could carry the upload on `create`/`update`, but a
        // browser can't re-populate a file input, so an upload folded into the main
        // form is lost on every validation re-render — `rush gen resource` wires the
        // file through a standalone route instead; see the generated `upload_{field}` fn.
        for f in &attachment_fields {
            println!(
                "        post \"/{table}/{{id}}/{n}\" => {singular}_upload_{n};",
                n = f.name
            );
        }
    }

    if !attachment_fields.is_empty() && report.conflict_note("storage").is_some() {
        // The app already manages its own storage backend: say where, and add nothing.
        print_conflict_note(&report, "storage");
    } else if !attachment_fields.is_empty() && report.applied("storage") {
        println!(
            "\n  ! a LocalStorage backend was added at `// rush:manage`. If the app already manages"
        );
        println!(
            "    a SharedStorage built elsewhere (a helper), remove the added lines: the state keeps"
        );
        println!("    the last value of a type, so this one would replace it.");
    } else if !attachment_fields.is_empty() && !report.wired("storage") {
        println!(
            "\n  • this resource uploads files — manage a storage backend where the app is built:"
        );
        println!(
            "\n        // dev/single-node: LocalStorage; production: onrush-storage-cloud (experimental)."
        );
        if database.is_postgres() {
            println!(
                "        // `build_app` also boots every generated test (via common::test_config()),"
            );
        } else {
            println!(
                "        // `build_app` also boots every generated test (via Config::for_test()),"
            );
        }
        println!(
            "        // so branch on the environment — otherwise every `cargo test` run writes"
        );
        println!("        // uploads into the real ./storage dir in your working tree:");
        println!("        let storage = if config.environment.is_test() {{");
        println!(
            "            LocalStorage::new(std::env::temp_dir().join(format!(\"onrush-test-storage-{{}}\", std::process::id())))"
        );
        println!("        }} else {{");
        println!("            LocalStorage::from_env()");
        println!("        }};");
        println!("        let app = Onrush::new(config, repo)");
        println!("            .manage::<SharedStorage>(std::sync::Arc::new(storage));");
    }

    // A `references` child: print the parent-side wiring. Toasty does NOT require it
    // for the belongs_to to work, but it's what gives parent destroy its defined
    // semantics (cascade for a non-nullable FK) and enables `.preload(...)`.
    for (field, reference) in fields.iter().filter_map(|f| {
        let r = f.reference.as_ref()?;
        Some((f, r))
    }) {
        let target = &reference.target;
        let rel = &reference.rel_name;
        let fk = &field.name;
        // The show page's "back to parent" link (generators::resource_templates)
        // goes through `path("/{parent_path}/{id}", …)`, not a bare `href` — same
        // verified-path treatment as every other generated link. That only
        // resolves if the parent's own route is declared: an undeclared parent
        // route used to mean a dead link (harmless until clicked); now it's a
        // dev-mode `path()` render error (HTTP 500) the moment this show page
        // renders at all, so call it out up front rather than let it surprise
        // whoever pastes this recipe in.
        let parent_path = inflect::pluralize(rel);
        let parent_mount = parent_mount_recipe(
            false,
            root.join(format!("src/controllers/{rel}_controller.rs"))
                .exists(),
            rel,
            target,
            &generators::controller_name(rel),
        );
        if nest.is_none() && report.missing("parent-route") {
            println!(
                "\n  • required: `{target}`'s show page links back through `path(\"/{parent_path}/{{id}}\", …)`,"
            );
            println!(
                "    so `{target}`'s own route must be declared in `onrush::routes! {{ ... }}` —"
            );
            println!(
                "    `resources \"/{parent_path}\" => {parent_mount};` (or a `declare` naming"
            );
            println!(
                "    `/{parent_path}/{{id}}`) — or rendering this show page fails with a dev-mode"
            );
            println!("    `path()` render error (HTTP 500) instead of a dead link.");
        }
        println!(
            "\n  • recommended: declare the inverse side on `{target}` (src/resources/{rel}.rs),"
        );
        if field.optional {
            // A nullable key is `ON DELETE SET NULL`: the children detach with or without
            // the `#[has_many]`.
            println!(
                "    so `{target}::{rel_const}` preloads work. `{fk}` is nullable: a delete of",
                rel_const = inflect::pluralize(&inflect::snake_case(name)).to_uppercase()
            );
            println!(
                "    {target_a} detaches its {table} (the key becomes NULL), with or without the",
                target_a = inflect::with_article(target)
            );
            println!("    #[has_many]:");
        } else {
            println!(
                "    so `{target}::{rel_const}` preloads work and destroying {target_a} also",
                target_a = inflect::with_article(target),
                rel_const = inflect::pluralize(&inflect::snake_case(name)).to_uppercase()
            );
            println!("    deletes its {table} (a soft-delete parent keeps them). Cascade needs a");
            println!(
                "    declared #[has_many]. Without it, a delete of {target_a} that still has",
                target_a = inflect::with_article(target)
            );
            println!(
                "    {table} is a 409 that names the blocker (`{fk}` is a database FOREIGN KEY):"
            );
        }
        println!("\n        use crate::resources::{singular}::{struct_name};");
        println!("\n        #[has_many]");
        println!(
            "        pub {children}: HasMany<{struct_name}>,",
            children = inflect::pluralize(&singular)
        );
        // Only when the target is missing: a note about a file that exists is noise.
        if !root
            .join(format!("src/resources/{}.rs", inflect::snake_case(target)))
            .exists()
        {
            println!("\n    (`{target}` not generated yet? `rush gen resource {target} …` first.)");
        }
    }
    print_migration_reminder(&root, &table, &table);
    println!("\nThen:");
    if generators::nothing_to_create(&fields) {
        println!("  cargo test    # tests/{table}_crud.rs checks that a form cannot create it");
    } else {
        println!("  cargo test    # tests/{table}_crud.rs drives create → show → update → delete");
    }
    println!(
        "                # through the real router, {}",
        if database.is_postgres() {
            "on a fresh PostgreSQL database"
        } else {
            "in-memory"
        }
    );
    match &nest {
        Some(parent) => println!(
            "  cargo run     # then open http://localhost:4321/{}/<{} id>/{table}",
            parent.table,
            inflect::with_article(&parent.rel)
        ),
        None => println!("  cargo run     # then open http://localhost:4321/{table}"),
    }
    if derived && !eject {
        println!(
            "\nThe pages are the framework's (no controller, no templates). To own them: \
             `rush eject {struct_name}` copies the templates, `--pages` adds an override skeleton."
        );
    }
    Ok(())
}

/// `rush eject <Name> [--pages] [--missing] [--dry-run]`: take ownership of a derived resource's pages.
fn cmd_eject(args: &[String]) -> Result<(), String> {
    cmd_eject_at(args, find_app_root)
}

/// [`cmd_eject`] with the app root supplied (tests pass a temp dir).
fn cmd_eject_at(
    args: &[String],
    find_root: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<(), String> {
    if wants_help(args) {
        println!("usage: rush eject <Name> [--pages] [--missing] [--dry-run]");
        println!("       rush eject auth [--missing] [--dry-run]");
        println!("       rush eject auth --controller [--dry-run]");
        println!("       rush eject css [--dry-run]");
        println!();
        println!("Take ownership of the pages of a resource mounted `derived` in `routes!` (what");
        println!("`rush gen resource` writes by default). Writes templates/<table>_index.html,");
        println!("_show.html and _form.html: copies of the built-in templates, which render the");
        println!(
            "same pages until you edit them (the app's own template of that name always wins)."
        );
        println!("Each opens with a comment naming the context it reads.");
        println!();
        println!("It refuses to overwrite: if any target exists, nothing is written and every");
        println!("existing one is named. A generated controller already has its own templates.");
        println!("A JSON-only resource has no pages. The names follow the mount:");
        println!("`resources \"/journal\" => derived …Post` ejects templates/journal_*.html.");
        println!();
        println!("--pages also writes src/controllers/<name>_pages.rs, a `ResourcePages` skeleton");
        println!("whose every override is commented out, registers the module, and rewrites the");
        println!("resource's `resources \"/<table>\" => derived …;` line in src/lib.rs to add");
        println!(
            "`with <Name>Pages` (the line is printed instead when it cannot be found). When all"
        );
        println!(
            "three templates already exist (`gen resource --eject`), only the skeleton is added."
        );
        println!(
            "--missing writes only the templates that do not exist yet (never overwriting the"
        );
        println!("ones you have), for a resource that has some of its pages ejected already.");
        println!("--dry-run writes nothing and prints the files as JSON.");
        println!();
        println!("`rush eject auth` copies the pages of the auth router (`onrush::auth::routes`)");
        println!("to templates/auth/<page>.html: register, login, forgot, reset, confirm,");
        println!("change_password, the invitation pages and mail, and the two-factor pages.");
        println!("The same refusal, `--missing` and `--dry-run` apply.");
        println!();
        println!(
            "`rush eject auth --controller` writes the handlers of that router into the app as"
        );
        println!("src/controllers/<name>_auth.rs: register, log in, log out, forgot and reset,");
        println!("confirm, change password and \"log out everywhere\". They call the same actions");
        println!(
            "and keep every rate limit and token check. It registers the module and swaps the"
        );
        println!(
            "`onrush::auth::routes::<Model>()` mount in src/lib.rs for `<Model>Auth::routes()`."
        );
        println!("The file is yours: a later fix in the library router does not reach it. The");
        println!("two-factor and passkey routes stay in the library. It refuses to overwrite.");
        println!();
        println!(
            "`rush eject css` writes the built-in stylesheet to static/app.css and points the"
        );
        println!("layout at it (`Assets::stylesheet_href`, at `// rush:manage` in src/lib.rs), so");
        println!("you can edit the default look. It refuses to overwrite static/app.css, and it");
        println!("refuses a Tailwind app (the build overwrites that file).");
        println!();
        println!("EXAMPLES:");
        println!("    rush eject Post");
        println!("    rush eject Post --missing");
        println!("    rush eject Post --pages");
        println!("    rush eject auth");
        return Ok(());
    }
    reject_json_flag(args, "eject")?;
    let (dry, args) = wiring::take_flag(args, "--dry-run");
    if dry {
        return dry_run("eject", find_root, |root| cmd_eject_at(&args, root));
    }
    let (pages, args) = wiring::take_flag(&args, "--pages");
    let (missing, args) = wiring::take_flag(&args, "--missing");
    let (controller, args) = wiring::take_flag(&args, "--controller");
    let usage = "usage: rush eject <Name> [--pages] [--missing] [--dry-run]\n       rush eject auth [--missing | --controller] [--dry-run]\n       rush eject css [--dry-run]";
    let name = args.first().ok_or(usage)?;
    if args.len() > 1 {
        return Err(format!("unexpected argument {:?}. {usage}", args[1]));
    }
    if controller && name != "auth" {
        return Err(
            "`--controller` belongs to `rush eject auth`. For a resource, `rush gen resource \
             <Name> --controller` writes a controller, and `rush eject <Name>` copies its pages"
                .to_string(),
        );
    }
    if name == "css" {
        if pages || missing {
            return Err("`rush eject css` takes no `--pages` or `--missing`".to_string());
        }
        return eject_css(&find_root()?);
    }
    if name == "auth" {
        if pages {
            return Err(
                "`rush eject auth` has no `--pages`: the auth router has no pages type \
                        to override. It copies the page templates only. To own the handlers, \
                        use `rush eject auth --controller`"
                    .to_string(),
            );
        }
        if controller {
            if missing {
                return Err(
                    "`--missing` applies to the page templates, not to `--controller`: the \
                     handler file is written whole or not at all"
                        .to_string(),
                );
            }
            return eject_auth_controller(&find_root()?);
        }
        return eject_auth_pages(&find_root()?, missing);
    }
    if !inflect::is_valid_name(name) {
        return Err(format!(
            "invalid resource name {name:?}: use letters, digits, '_' or '-', starting with a letter"
        ));
    }
    let root = find_root()?;
    let singular = inflect::snake_case(name);
    let struct_name = inflect::pascal_case(name);
    if !root.join(format!("src/resources/{singular}.rs")).exists() {
        return Err(format!(
            "no resource {struct_name}: src/resources/{singular}.rs does not exist. \
             Generate it first with `rush gen resource {struct_name} …`"
        ));
    }
    if root
        .join(format!("src/controllers/{singular}_controller.rs"))
        .exists()
    {
        return Err(format!(
            "{struct_name} has a controller (src/controllers/{singular}_controller.rs), so its \
             templates and pages are already yours: there is nothing derived to eject"
        ));
    }
    // The pages look their templates up by the mount's path, so eject under the names of the
    // `derived` statement that mounts this resource, wherever it is mounted; a resource with no
    // such statement (`--json`, or routed some other way) has no derived pages to copy.
    let routes_file = ["src/lib.rs", "src/main.rs"].into_iter().find_map(|f| {
        let src = fs::read_to_string(root.join(f)).ok()?;
        wiring::find_derived_mount(&src, &struct_name).map(|pattern| (f, pattern))
    });
    let Some((routes_file, pattern)) = routes_file else {
        return Err(format!(
            "{struct_name} is not mounted with derived pages: no `resources \"/…\" => derived \
             …{struct_name}` statement in src/lib.rs or src/main.rs. `rush eject` copies the \
             pages of a derived mount (a `--json` resource, or one routed another way, has none)"
        ));
    };
    let table = wiring::mount_table(&pattern);
    let path = pattern.trim_start_matches('/').to_string();
    let mut files = generators::eject_templates_for(&table);
    // `--pages` on a resource whose three templates are all ejected already (`gen resource
    // --eject`, or an earlier `rush eject`) adds only the skeleton; a partial set is refused
    // below like any other overwrite.
    let templates_done = pages && files.iter().all(|(p, _)| path_taken(&root.join(p)));
    // `--missing` fills in only the templates that are not there (it never overwrites), so a
    // partial set is not a refusal; the ones kept are named below.
    let mut kept: Vec<String> = Vec::new();
    if templates_done || missing {
        files.retain(|(p, _)| {
            let there = path_taken(&root.join(p));
            if there {
                kept.push(p.clone());
            }
            !there
        });
    }
    let skeleton = pages.then(|| generators::pages_skeleton(name));
    if let Some((path, src, _)) = &skeleton {
        files.push((path.clone(), src.clone()));
    }
    let existing: Vec<&str> = files
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| path_taken(&root.join(p)))
        .collect();
    if !existing.is_empty() {
        return Err(format!(
            "refusing to overwrite existing file{}: {}. Nothing was written; move or delete \
             {} first",
            if existing.len() == 1 { "" } else { "s" },
            existing.join(", "),
            if existing.len() == 1 { "it" } else { "them" },
        ));
    }
    write_files(&root, &files)?;
    println!("\x1b[32mEjected\x1b[0m {struct_name}'s pages:");
    for path in &kept {
        println!("  = {path} (already there; left as it is)");
    }
    if files.is_empty() {
        println!("  (nothing to write: every page template already exists)");
    }
    for (path, _) in &files {
        println!("  + {path}");
    }
    if let Some((_, _, pages_type)) = &skeleton {
        let registered = register_module(
            &root.join("src/controllers/mod.rs"),
            &format!("pub mod {singular}_pages;"),
        );
        if registered {
            println!("  ~ src/controllers/mod.rs (registered the module)");
        }
        let lib = root.join(routes_file);
        let mount = fs::read_to_string(&lib)
            .map(|src| wiring::mount_pages(&src, &path, pages_type))
            .unwrap_or(wiring::PagesMount::NoDerivedStatement);
        match mount {
            wiring::PagesMount::Rewritten(src) => {
                fs::write(&lib, src).map_err(|e| format!("could not edit {routes_file}: {e}"))?;
                println!("  ~ {routes_file} (the `/{path}` route now names `with {pages_type}`)");
            }
            wiring::PagesMount::AlreadyHasPages => {
                println!(
                    "\n  ! the `resources \"/{path}\" => derived …` line in {routes_file} already \
                     names a `with` pages type; left as it is. Make it `with {pages_type}` \
                     yourself, or implement the overrides on the type it names."
                );
            }
            wiring::PagesMount::NoDerivedStatement => {
                println!(
                    "\n  • the `resources \"/{path}\" => derived …{struct_name}` statement in \
                     {routes_file} is not on one line, so it was left as it is; mount the pages by \
                     hand (`with {pages_type}` after the resource path):\n\n        \
                     resources \"/{path}\" => derived crate::resources::{singular}::{struct_name} \
                     with {pages_type};"
                );
            }
        }
        if !registered {
            println!(
                "\n  • this app does not use the scaffold's module roots; declare the module \
                 yourself:\n\n        mod controllers {{ pub mod {singular}_pages; }}"
            );
        }
    }
    println!(
        "\nThe templates are looked up by the mount's name (`/{path}` -> `{table}_index.html`)."
    );
    println!("Edit them freely; `rush routes --check-templates` lints their links.");
    Ok(())
}

/// `rush eject css`: write the built-in stylesheet to `static/app.css` and point the layout at
/// it. The edit is the one `gen tailwind` makes. It refuses an app whose layout already links
/// another stylesheet, and a Tailwind app, whose build would overwrite the file.
fn eject_css(root: &Path) -> Result<(), String> {
    let path = "static/app.css";
    if path_taken(&root.join(path)) {
        return Err(format!(
            "refusing to overwrite existing file: {path}. Nothing was written; move or delete \
             it first"
        ));
    }
    if path_taken(&root.join("assets/tailwind.css")) {
        return Err(format!(
            "refusing to eject: this app builds {path} with Tailwind (assets/tailwind.css), and \
             the next build would overwrite it. Nothing was written; edit assets/tailwind.css \
             instead"
        ));
    }
    let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap_or_default();
    if lib.contains("stylesheet_href(") && !lib.contains("stylesheet_href(\"/static/app.css\")") {
        return Err(format!(
            "refusing to eject: src/lib.rs already points the layout at another stylesheet \
             (`stylesheet_href`), so {path} would not load. Nothing was written"
        ));
    }
    let files = vec![(
        path.to_string(),
        onrush_view::layout::DEFAULT_CSS.to_string(),
    )];
    write_files(root, &files)?;
    let report = wiring::run(root, wiring::tailwind_edits(), true)?;
    println!("\x1b[32mEjected\x1b[0m the built-in stylesheet:");
    println!("  + {path}");
    for line in report.summary_lines() {
        println!("{line}");
    }
    if !report.wired("assets") {
        println!("\nThen, in build_app, point the layout at it:");
        println!("  let app = app.assets(Assets::default().stylesheet_href(\"/static/app.css\"));");
    }
    println!(
        "\nThe scaffold serves static/ with `static_assets`, so the layout links the \
         hashed URL. Edit {path}; delete it and the `stylesheet_href` line to return to the built-in one."
    );
    Ok(())
}

/// `rush eject auth [--missing]`: copy the built-in pages of the auth router to
/// `templates/auth/<page>.html`, where the router finds them first.
fn eject_auth_pages(root: &Path, missing: bool) -> Result<(), String> {
    let mut files = generators::eject_auth_templates();
    let mut kept: Vec<String> = Vec::new();
    if missing {
        files.retain(|(p, _)| {
            let there = path_taken(&root.join(p));
            if there {
                kept.push(p.clone());
            }
            !there
        });
    }
    let existing: Vec<&str> = files
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| path_taken(&root.join(p)))
        .collect();
    if !existing.is_empty() {
        return Err(format!(
            "refusing to overwrite existing file{}: {}. Nothing was written; move or delete \
             {} first, or add `--missing` to write only the absent pages",
            if existing.len() == 1 { "" } else { "s" },
            existing.join(", "),
            if existing.len() == 1 { "it" } else { "them" },
        ));
    }
    write_files(root, &files)?;
    println!("\x1b[32mEjected\x1b[0m the auth router's pages:");
    for path in &kept {
        println!("  = {path} (already there; left as it is)");
    }
    if files.is_empty() {
        println!("  (nothing to write: every page template already exists)");
    }
    for (path, _) in &files {
        println!("  + {path}");
    }
    println!(
        "\nThe router `onrush::auth::routes` renders templates/auth/<page>.html before its \
         built-in page."
    );
    println!("Each page gets `title` and `form`. Delete a copy to go back to the built-in page.");
    Ok(())
}

/// `rush eject auth --controller`: write the handlers of the auth router into the app as
/// `src/controllers/<name>_auth.rs`, register the module and point the router mount at them.
///
/// The model comes from the app's own mount: `onrush::auth::routes::<Model>()` in `src/lib.rs`.
/// With no such mount nothing is written (there is no model to write for). A mount with
/// `routes_with::<Model>(config)` gets the file but not the edit: the config does not carry over.
fn eject_auth_controller(root: &Path) -> Result<(), String> {
    let lib_path = root.join("src/lib.rs");
    let lib = fs::read_to_string(&lib_path).unwrap_or_default();
    let mounts = wiring::find_auth_mounts(&lib);
    if mounts.len() > 1 {
        let models: Vec<&str> = mounts.iter().map(|m| m.model.as_str()).collect();
        return Err(format!(
            "src/lib.rs mounts the auth router {} times (models: {}). The command swaps one \
             mount, and two mounts of the same paths panic at boot. Nothing was written. Keep \
             one mount, then run this again",
            mounts.len(),
            models.join(", ")
        ));
    }
    let site = mounts.into_iter().next().ok_or_else(|| {
        let ejected: Vec<String> = fs::read_dir(root.join("src/controllers"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with("_auth.rs"))
            .collect();
        if !ejected.is_empty() {
            return format!(
                "the auth handlers look ejected already (src/controllers/{}), and src/lib.rs no \
                 longer mounts `onrush::auth::routes::<Model>()`. Nothing was written. Edit the \
                 file; to start over, move it away and mount the router again",
                ejected.join(", src/controllers/")
            );
        }
        "found no `onrush::auth::routes::<Model>()` in src/lib.rs, so there is no model to write \
         handlers for. Nothing was written. Run `rush gen auth` first, or mount the router yourself \
         (`browser.merge(onrush::auth::routes::<crate::resources::user::User>())`), then run this \
         again. Or copy crates/onrush-auth/src/router.rs by hand"
            .to_string()
    })?;
    let struct_name = site
        .model
        .rsplit("::")
        .next()
        .unwrap_or(&site.model)
        .trim()
        .to_string();
    if !inflect::is_valid_name(&struct_name) {
        return Err(format!(
            "the mount names the model {:?}, which is not a plain type name. Nothing was written",
            site.model
        ));
    }
    let singular = inflect::snake_case(&struct_name);
    let handlers = gen_auth::auth_handlers_name(&struct_name);
    let controller = gen_auth::auth_controller_name(&struct_name);
    let path = format!("src/controllers/{singular}_auth.rs");
    if path_taken(&root.join(&path)) {
        return Err(format!(
            "refusing to overwrite existing file: {path}. Nothing was written; move or delete it first"
        ));
    }
    // Import the model from where the mount names it. A bare name (after a `use` in
    // src/lib.rs) means the module that `rush gen auth` writes.
    let model_path = if site.model.starts_with("crate::") {
        site.model.clone()
    } else {
        format!("crate::resources::{singular}::{struct_name}")
    };
    // A closed or invite-only app keeps `/register` closed in the copy.
    let closed = wiring::closes_registration(&lib);
    let files = vec![(
        path.clone(),
        gen_auth::auth_handlers_source_with(&struct_name, &model_path, !closed),
    )];
    write_files(root, &files)?;
    println!("\x1b[32mEjected\x1b[0m the auth router's handlers:");
    println!("  + {path}");
    if closed {
        println!(
            "  (registration is closed in src/lib.rs: the copy has no /register; \
             `OPEN_REGISTRATION` in it decides)"
        );
    }
    let registered = register_module(
        &root.join("src/controllers/mod.rs"),
        &format!("pub mod {singular}_auth;"),
    );
    if registered {
        println!("  ~ src/controllers/mod.rs (registered the module)");
    }
    let new_mount = format!("crate::controllers::{singular}_auth::{handlers}::routes()");
    match site.kind {
        wiring::AuthMountKind::Routes => {
            let src = wiring::replace_span(&lib, site.start, site.end, &new_mount);
            fs::write(&lib_path, src).map_err(|e| format!("could not edit src/lib.rs: {e}"))?;
            println!("  ~ src/lib.rs (the auth mount is now `{handlers}::routes()`)");
        }
        wiring::AuthMountKind::RoutesWith => {
            println!(
                "\n  ! src/lib.rs mounts `onrush::auth::routes_with::<{}>(config)`, and its config \
                 does not carry over, so the mount is left as it is. Replace it with \
                 `{new_mount}` (settings: `{handlers}::routes_with(AuthSettings::new()…)`), \
                 then move your limiters and redirects into `AuthSettings`.",
                site.model
            );
        }
    }
    if !registered {
        println!(
            "\n  • this app does not use the scaffold's module roots; declare the module \
             yourself:\n\n        mod controllers {{ pub mod {singular}_auth; }}"
        );
    }
    println!(
        "\nThe handlers keep every rate limit, token check and session cycle of the router, and \
         render the same `auth/*.html` pages."
    );
    println!(
        "The two-factor and passkey routes stay in the library (`{controller}::routes()` mounts them)."
    );
    println!(
        "A fix in the library router no longer reaches this file: read the onrush release notes \
         when you update."
    );
    Ok(())
}

/// The `--json` branch of `gen resource`: same model, but the surface is
/// `JsonApi` (one router line) instead of a controller + templates — so
/// the generation is the model + an end-to-end API test, and the recipe wires
/// the JSON extension.
fn gen_json_resource(
    root: &Path,
    name: &str,
    fields: &[generators::Field],
    app_crate: &str,
    id: idkind::IdKind,
    database: idkind::Database,
    owner: generators::OwnerSignIn,
) -> Result<(), String> {
    let singular = inflect::snake_case(name);
    let struct_name = inflect::pascal_case(name);
    let table = inflect::pluralize(&singular);

    let files = generators::for_database(
        generators::generate_json_resource_with_sign_in(name, fields, app_crate, id, owner),
        id,
        database,
    );
    let edits = wiring::json_resource_edits(&singular, &struct_name, &table);
    write_files(root, &files)?;
    ensure_test_helper(root, database, app_crate)?;
    let registered = register_module(
        &root.join("src/resources/mod.rs"),
        &format!("pub mod {singular};"),
    );
    // The generated wiring uses `onrush::json` (the umbrella's `json` feature), and
    // the emitted test builds request bodies with `serde_json::json!` — turn on /
    // add both when missing.
    let dep = gen_auth::ensure_umbrella_feature(root, "json");
    let json_dep = gen_auth::ensure_dependency(root, "serde_json", r#"serde_json = "1""#);
    let report = wiring::run(root, edits, true)?;

    println!("\x1b[32mGenerated\x1b[0m JSON resource {struct_name}:");
    for (path, _) in &files {
        println!("  + {path}");
    }
    if registered {
        println!("  ~ src/resources/mod.rs (registered the module)");
    }
    if dep == gen_auth::AuthDep::Added || json_dep == gen_auth::AuthDep::Added {
        println!("  ~ Cargo.toml (enabled onrush's `json` feature / added missing dependencies)");
    }
    for line in report.summary_lines() {
        println!("{line}");
    }

    let wiring_file = if root.join("src/lib.rs").exists() {
        "src/lib.rs"
    } else {
        "src/main.rs"
    };
    if !registered
        || dep == gen_auth::AuthDep::Manual
        || json_dep == gen_auth::AuthDep::Manual
        || !report.wired("router")
    {
        println!("\nNext, wire it into your app ({wiring_file}):");
    }
    if !registered {
        println!("\n  • declare the generated module (top of {wiring_file}):");
        println!("\n        mod resources {{ pub mod {singular}; }}");
    }
    if dep == gen_auth::AuthDep::Manual || json_dep == gen_auth::AuthDep::Manual {
        println!("\n  • fix up Cargo.toml — the JSON API is the `json` feature of the one");
        println!("    `onrush` dependency, and the generated test needs serde_json:");
        if dep == gen_auth::AuthDep::Manual {
            println!("\n        {}", gen_auth::umbrella_feature_line("json"));
        }
        println!("        serde_json = \"1\"");
    }
    if !report.wired("router") {
        println!("\n  • import the type:");
        println!("\n        use crate::resources::{singular}::{struct_name};");
        print!("{}", json_mount_recipe(&struct_name, &table));
    }
    print_migration_reminder(root, &table, &table);
    println!("\nThen:");
    if generators::nothing_to_create(fields) {
        println!(
            "  cargo test    # tests/{table}_api.rs checks that a create is refused (422) + list"
        );
    } else {
        println!("  cargo test    # tests/{table}_api.rs drives create (201) + list + 422");
    }
    println!("  curl -s localhost:4321/api/{table}   # once `cargo run` is up");
    Ok(())
}

/// Locate the enclosing onrush application: walk up from the current directory
/// looking for a `Cargo.toml` that depends on `onrush`. File-writing generators write
/// relative to this root — so they work from any subdirectory of an app, and refuse
/// to run outside one instead of silently scaffolding stray `src/` trees.
fn find_app_root() -> Result<PathBuf, String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("could not read the current directory: {e}"))?;
    find_app_root_from(&cwd).ok_or_else(|| {
        "not inside an onrush app: no Cargo.toml with an `onrush` dependency found here or in any parent directory.\n       Create one with `rush new <name>`, or cd into an existing app first.".to_string()
    })
}

/// The nearest ancestor of `start` (inclusive) whose `Cargo.toml` depends on `onrush`.
fn find_app_root_from(start: &Path) -> Option<PathBuf> {
    let mut dir = start.to_path_buf();
    loop {
        if let Ok(manifest) = fs::read_to_string(dir.join("Cargo.toml"))
            && manifest_depends_on_onrush(&manifest)
        {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Whether a Cargo.toml declares a dependency on the framework. A line-based check
/// (`onrush = …`, `onrush.workspace = true`, or a `[dependencies.onrush]` table)
/// keeps the CLI free of a TOML parser while covering the layouts cargo accepts.
fn manifest_depends_on_onrush(manifest: &str) -> bool {
    manifest.lines().any(|line| {
        let t = line.trim();
        t.starts_with("onrush =")
            || t.starts_with("onrush=")
            || t.starts_with("onrush.")
            || t.starts_with("[dependencies.onrush]")
            || t.starts_with("[dev-dependencies.onrush]")
    })
}

/// Whether `rush <cmd>` works on an existing project, and so checks its onrush pin.
/// `new` creates the project (with this CLI's pin), so it never warns.
fn checks_project_pin(cmd: Option<&str>) -> bool {
    matches!(
        cmd,
        Some(
            "dev"
                | "gen"
                | "generate"
                | "g"
                | "eject"
                | "db"
                | "routes"
                | "schema"
                | "seed"
                | "console"
        )
    )
}

/// The tag this CLI's version names (`v0.18.0`), the spelling a project's `tag = "…"`
/// pin uses.
fn release_tag() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Compare only explicit pins. Leave version ranges and local overrides alone.
fn manifest_onrush_pin(manifest: &str) -> Option<(&'static str, String)> {
    let doc = manifest.parse::<toml::Table>().ok()?;
    for table in [
        doc.get("dependencies"),
        doc.get("dev-dependencies"),
        doc.get("workspace").and_then(|ws| ws.get("dependencies")),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(dep) = table.get("onrush") {
            if dep.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                continue;
            }
            let (kind, value) = readiness::pin(dep)?;
            return (kind != "branch").then(|| (kind, value.to_owned()));
        }
    }
    None
}

/// The mismatch message when the project's pinned onrush is not the release this CLI
/// was built from. A `rev` pin is compared with the CLI's commit (either may be an
/// abbreviation of the other), a `tag` pin with [`release_tag`].
fn pin_mismatch(manifest: &str, cli_tag: &str, cli_rev: &str) -> Option<String> {
    let (kind, value) = manifest_onrush_pin(manifest)?;
    let matches = match kind {
        "tag" => value == cli_tag,
        "version" => value == cli_tag.trim_start_matches('v'),
        // git accepts any unambiguous abbreviation of 4+ hex digits, in either case.
        _ => {
            let rev = value.to_ascii_lowercase();
            rev.len() >= 4
                && rev.bytes().all(|b| b.is_ascii_hexdigit())
                && (cli_rev.starts_with(&rev) || rev.starts_with(cli_rev))
        }
    };
    if matches {
        return None;
    }
    // A `rev` that is empty or not hex names no commit a CLI could be installed at, so
    // the install hint would be nonsense; the pin itself is what needs fixing.
    let installable =
        kind == "tag" || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit()));
    let install = if kind == "version" {
        format!(
            " Install the matching CLI with `cargo install --locked onrush-cli --version ={value}`."
        )
    } else if installable {
        format!(
            " Install the matching CLI (`cargo install --locked --git \
             https://github.com/onrush-rs/onrush onrush-cli --{kind} {value}`) or move the pin."
        )
    } else {
        " Fix the pin.".to_string()
    };
    Some(format!(
        "this rush is {cli_tag} (commit {short}), but the project pins onrush at {kind} \
         \"{value}\": generated code and printed wiring follow the CLI's release, not the \
         project's.{install}",
        short = &cli_rev[..cli_rev.len().min(12)],
    ))
}

/// [`pin_mismatch`] for the project around the current directory, if there is one.
fn project_pin_warning() -> Option<String> {
    let root = find_app_root_from(&std::env::current_dir().ok()?)?;
    let manifest = pin_manifest(&root)?;
    pin_mismatch(&manifest, &release_tag(), &generators::release_revision())
}

/// The manifest that carries the app's onrush pin: the app's own, or, for a workspace
/// member that inherits onrush (`onrush.workspace = true`), the nearest ancestor
/// declaring `[workspace]` (a bare table or `[workspace.dependencies]`, any of which can
/// carry the pin).
fn pin_manifest(root: &Path) -> Option<String> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let inherits = manifest.lines().any(|l| {
        let t = l.trim();
        t.starts_with("onrush.workspace")
            || ((t.starts_with("onrush =") || t.starts_with("onrush=")) && t.contains("workspace"))
    });
    if !inherits {
        return Some(manifest);
    }
    root.ancestors().find_map(|dir| {
        let m = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
        m.lines()
            .any(|l| l.trim_start().starts_with("[workspace"))
            .then_some(m)
    })
}

/// Append a `pub mod …;` line to a module root if the file exists and doesn't
/// already contain it. Returns whether the module is now registered.
fn register_module(mod_file: &Path, line: &str) -> bool {
    let Ok(existing) = fs::read_to_string(mod_file) else {
        return false;
    };
    if existing.lines().any(|l| l.trim() == line) {
        return true;
    }
    let Some(out) = wiring::insert_mod_sorted(&existing, line, None) else {
        return false;
    };
    fs::write(mod_file, out).is_ok()
}

/// Generate a cryptographically-random 64-byte secret, base64url-encoded.
fn generate_secret() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 64];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Formats generated Rust source with `rustfmt`, run in `root` so the app's own `rustfmt.toml`
/// applies, with the edition of the app (see [`app_edition`]), as `cargo fmt` does. Templates
/// cannot keep every wrapped call stable for every name, so one pass here makes
/// `cargo fmt --check` clean right after a generator. Returns the source unchanged where
/// [`wiring::rustfmt`] gives no output.
fn rustfmt_source(root: &Path, src: &str) -> String {
    wiring::rustfmt(src, Some(root), &app_edition(root)).unwrap_or_else(|| src.to_string())
}

/// The `edition` of `[package]` in `root/Cargo.toml`: `cargo fmt` formats with it, and the
/// style edition follows it. `2024` (what `rush new` writes) where the manifest has no
/// edition that this reads, such as `edition.workspace = true`.
fn app_edition(root: &Path) -> String {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && in_package
            && key.trim() == "edition"
        {
            let value = value.trim().trim_matches('"');
            if value.len() == 4 && value.bytes().all(|b| b.is_ascii_digit()) {
                return value.to_string();
            }
        }
    }
    "2024".to_string()
}

/// Write `(path, contents)` pairs (paths relative to `root`) to disk, creating parent
/// directories. Refuses to overwrite an existing file, so re-running a generator
/// never clobbers your edits. A `.rs` file goes through [`rustfmt_source`] first.
fn write_files(root: &Path, files: &[(String, String)]) -> Result<(), String> {
    // Pre-flight: bail before writing anything if a target already exists.
    for (path, _) in files {
        if path_taken(&root.join(path)) {
            return Err(format!("refusing to overwrite existing file: {path}"));
        }
    }
    for (path, contents) in files {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        // `create_new` (O_EXCL): a file that appeared since the pre-flight, or a symlink at the
        // target, is refused rather than overwritten or written through.
        use std::io::Write as _;
        let formatted;
        let contents = if path.ends_with(".rs") {
            formatted = rustfmt_source(root, contents);
            &formatted
        } else {
            contents
        };
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .and_then(|mut f| f.write_all(contents.as_bytes()))
            .map_err(|e| format!("could not write {path}: {e}"))?;
    }
    Ok(())
}

/// Whether something is at `path` already: a file, a directory, or a symlink, **dangling ones
/// included** (`Path::exists` follows a link and calls a dangling one absent, and writing to
/// it would create the file wherever it points).
fn path_taken(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// A generator writes tests that call the shared helper `tests/common/mod.rs` (`test_config`,
/// `pooled_test_config`, `app`, `client`, `signed_in_client`). Write the file when the app has none. Append the
/// helpers that an existing file lacks (an app from before the helper, or one that kept only
/// its own `client()`). A helper that exists stays as the app wrote it, so a sign-in that
/// the app added to `signed_in_client()` survives every later generator.
fn ensure_test_helper(
    root: &Path,
    database: idkind::Database,
    app_crate: &str,
) -> Result<(), String> {
    let path = root.join(generators::TEST_HELPER_PATH);
    if !path_taken(&path) {
        write_files(
            root,
            &[(
                generators::TEST_HELPER_PATH.to_string(),
                generators::test_helper(database, app_crate),
            )],
        )?;
        println!(
            "  + {} (the one place that boots the app for tests)",
            generators::TEST_HELPER_PATH
        );
        return Ok(());
    }
    let existing = fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", generators::TEST_HELPER_PATH))?;
    let Some(missing) = generators::missing_test_helpers(&existing, database, app_crate) else {
        return Ok(());
    };
    let mut updated = existing;
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&missing);
    fs::write(&path, rustfmt_source(root, &updated))
        .map_err(|e| format!("could not update {}: {e}", generators::TEST_HELPER_PATH))?;
    println!(
        "  ~ {} (added the helpers the generated tests call)",
        generators::TEST_HELPER_PATH
    );
    Ok(())
}

/// `rush gen auth` fills the signed-in browser of the test helper: `signed_in_client()` signs in
/// as a user made in code. It does so only while the body is still the default one (it holds
/// [`generators::SIGNED_IN_DEFAULT_MARKER`]); a body that the app wrote stays as it is.
fn fill_signed_in_client(root: &Path, app_crate: &str, user_module: &str, user: &str) {
    let path = root.join(generators::TEST_HELPER_PATH);
    let Ok(existing) = fs::read_to_string(&path) else {
        return;
    };
    let Some(updated) = signed_in_client_filled(&existing, app_crate, user_module, user) else {
        return;
    };
    if fs::write(&path, rustfmt_source(root, &updated)).is_ok() {
        println!(
            "  ~ {} (signed_in_client() signs in as a user made in code)",
            generators::TEST_HELPER_PATH
        );
    }
}

/// The helper text with the default `signed_in_client` body replaced by a sign-in, or `None`
/// when the body is not the default one.
fn signed_in_client_filled(
    existing: &str,
    app_crate: &str,
    user_module: &str,
    user: &str,
) -> Option<String> {
    let default = format!(
        "    {}\n    client().await\n",
        generators::SIGNED_IN_DEFAULT_MARKER
    );
    if !existing.contains(&default) {
        return None;
    }
    let signed_in = format!(
        "    // A user made in code, so it works in every registration mode. The app checks each\n    \
         // session against a real account.\n    \
         type User = {app_crate}::resources::{user_module}::{user};\n    \
         let client = client().await;\n    \
         client\n        \
         .log_in_new(\n            \
         onrush::prelude::Changeset::<User>::new()\n                \
         .put(User::EMAIL, \"member@example.test\")\n                \
         .put(User::PASSWORD_HASH, \"not-a-real-hash\".to_string()),\n        \
         )\n        \
         .await;\n    \
         client\n"
    );
    Some(existing.replacen(&default, &signed_in, 1))
}

fn print_help() {
    print!("{}", help_text());
}

/// The `rush help` text. Field types and constraint keys are rendered from the
/// generators' own tables so the help can't drift from what `parse_field` accepts.
fn help_text() -> String {
    format!(
        r#"rush {version} — onrush: Rust + Ash, in the shape of Phoenix.

USAGE:
    rush <command> [args]

COMMANDS:
    new <name> [--id uuid|i64] [--database sqlite|postgres]  Scaffold a new application (with tests + agent tooling)
    dev                                 Build, serve, and watch: rebuild/restart on a Rust change,
                                         reload the browser on a template change (r + Enter to rebuild)
    gen resource <Name> [field:type]    Generate a resource (model + derived pages + CRUD tests; --controller: a controller + templates)
    gen resource <Name> --model-only    Generate and register a model without routes
    gen resource <Name> --draft         Private owner-scoped form progress without routes
    gen resource <Name> --from-db <table>  Import a private model from a live table
    gen resource <Name> --join          Link two generated resources through a unique pair
    doctor [--production] [--database]  Check an app, optionally including the live schema
    upgrade [--out <new-directory>]      Preview dependency and scaffold changes
    upgrade --patch-from <directory>     Print a three-way scaffold patch
    upgrade --apply-pins                 Update exact Onrush pins in Cargo.toml
    gen deployment [--dry-run]          Generate host deployment, backup and health scripts
    gen i18n <default> [languages...]   Set up Fluent and translation files
    i18n audit [--strict]               Find literal text and attributes in templates
    i18n init|add|extract|check|stats|accept  Manage translations (see `rush i18n --help`)
    gen form <Name> field:type ...      Typed form + HTML + parsing test
    gen form <Name> --editor [--lines <Child>]  New or existing resource editor
    gen resource <Name> --json [field]  The JSON-API variant (model + JsonApi wiring + API tests)
    eject <Name> [--pages] [--missing]  Copy a derived resource's page templates into the app (--pages: a ResourcePages override skeleton too; --missing: only the absent ones)
    eject auth [--missing]              Copy the auth router's page templates to templates/auth/
    eject auth --controller             Write the auth router's handlers into the app (src/controllers/<name>_auth.rs)
    eject css                           Write the built-in stylesheet to static/app.css and switch the layout to it
    gen auth [User]                     Generate password authentication (resource + actions + router mount + 2FA controller + tests)
    gen auth --registration invite      Same, with no /register: a user invites by mail and the link creates the account (`closed`: no sign-up route)
    gen mcp [name]                      Generate an MCP server module (tools + OAuth-ready) at /mcp
    gen live <Name>                     Generate a template-first live view + LiveSession tests
    gen job <Name>                      Generate a background job + inline drain test
    gen mailer <Name>                   Generate a mailer module (Email builders + MIME test)
    gen migration <name>                Create empty timestamped up + down migrations (hand-written SQL)
    gen tailwind                        Scaffold a no-Node Tailwind v4 (standalone CLI) setup
    gen secret                          Print a fresh SECRET_KEY_BASE
    assets check                        Check references, vendor pins and digest contents
    assets digest                       Build physical versioned assets and compressed copies
    assets clean [--dry-run]            Retire previous versions
    assets vendor [--file <path>]       Download + checksum-verify assets declared in rush-assets.json
    assets checksum <url>               Print the sha256: pin for a URL to declare
    assets fingerprint <mount> <dir>    Write a content-hash manifest offline (see `rush assets`)
    db diff [name]                      Derive a migration + its .down.sql from the models (via `cargo run -- db diff`)
    db baseline [name] [--catch-up]     Adopt migrations: first migration from the models, recorded if the tables exist
    db mark-applied <version>           Record a migration as applied without running it (checks the shape; --force, --catch-up)
    db rehash <version>                 Record the checksum of an edited applied migration as it is now
    db migrate                          Apply pending migrations/*.sql against DATABASE_URL
    db rollback [n]                     Undo the newest n applied migrations via their *.down.sql files
    db status                           List migrations and whether each is applied
    db backup <file>                    Write a verified SQLite snapshot
    db verify <file>                    Check SQLite integrity and foreign keys
    db rehearse <backup> [--to <new>]    Test migrations on a SQLite backup
    db restore <file> --to <new>         Restore SQLite into a new file
    db maintenance <operation>          SQLite optimize, checkpoint or vacuum
    db copy --from <url> --to <url>     Copy every table into another database (SQLite or PostgreSQL; --truncate, --table, --skip)
    routes [--json]                     Print the app's routes (via `cargo run -- routes`)
    routes --check-templates [DIR]      Lint templates for links to undeclared routes
    schema [--json]                     Print every resource schema (via `cargo run -- schema`)
    seed [-- args]                      Populate dev data via src/bin/seed.rs (`cargo run --bin seed`)
    console [-- args]                   Open a REPL over the app's database (`cargo run --bin console`)
    version                             Print the version
    help                                Show this help

FIELD TYPES:
{field_types}
FIELD CONSTRAINTS (optional {{…}} suffix, replaces the default `required` except for `index` alone):
    title:string{{required,min_length=3,max_length=100}}   price:float{{min=0}}   bio:text{{private}}
    Keys: {constraint_keys}
    Optional: `note:string?` (an Option<String>, never required), `count:int?` and `paid_at:datetime?` (Option<i64>), `customer:references?` (a nullable key).
    Use `status:string{{index}}` or repeat --index venue_id,status for ordinary indexes.
    Use `slot:int{{required,unique(scope=room)}}` to make a slot unique per room.
    Sequence: `number:int{{sequence}}` or `number:int{{sequence(scope=shop_id)}}` (the server numbers each row).
    Lifecycle: a bare `created_at` or `updated_at` is the epoch-seconds column that the server stamps.

ID TYPE (`new`, `gen resource`, `gen auth`, `gen job`):
    --id uuid|i64   the key type of generated records and users: the flag, then
                    `[package.metadata.onrush] id` in Cargo.toml (`rush new` writes it),
                    then uuid. A `references` FK follows its parent's key. `i64` runs on
                    SQLite and PostgreSQL.

DRY RUN (`gen resource|auth|mcp|live|job|mailer|tailwind`):
    --dry-run       write nothing; print a JSON report of every path the run would create or
                    modify (with its kind) and each edit it makes at a `// rush:` anchor.
                    `--json` is only `gen resource`'s option (the JSON-API variant), so
                    `gen resource Post --json --dry-run` previews that one; elsewhere it is an error.

EXAMPLES:
    rush new my_blog
    rush new my_shop --id i64          # an app with i64 keys
    rush gen resource Post 'title:string{{required,max_length=100}}' body:text published:bool
    rush gen resource Comment body:text post:references
    rush gen resource Order total:money
    rush db diff add_subtitle && rush db migrate
    rush routes --json
    SECRET_KEY_BASE=$(rush gen secret)
"#,
        version = env!("CARGO_PKG_VERSION"),
        field_types = generators::field_types_help("    "),
        constraint_keys = generators::constraint_keys_help(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The standalone `rush db migrate` reads the pool variables: a bad one is plain advice,
    /// and on PostgreSQL (`TEST_DATABASE_URL`) a pool of one is refused before any SQL runs.
    #[test]
    fn standalone_db_commands_read_the_pool_variables() {
        let vars = |size: &str| {
            std::collections::HashMap::from([("DATABASE_POOL_SIZE".to_string(), size.to_string())])
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let err = runtime
            .block_on(connect_standalone(
                "db migrate",
                "sqlite::memory:",
                &vars("many"),
            ))
            .err()
            .expect("a bad pool size is refused");
        assert!(err.starts_with("DATABASE_POOL_SIZE must be"), "{err}");

        let Ok(base) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        if !base.starts_with("postgres") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rush-cli-pool1-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        runtime.block_on(async {
            let repo = connect_standalone("db migrate", &base, &vars("1"))
                .await
                .unwrap();
            let err = onrush_orm::migrations::migrate(&repo, &dir)
                .await
                .expect_err("a pool of one is refused on PostgreSQL");
            let text = onrush_orm::migrations::cli_message(&err);
            assert!(text.contains("pool of at least 2"), "{text}");
            assert!(text.contains("DATABASE_POOL_SIZE"), "{text}");
        });
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parent_mount_recipe_names_only_what_exists() {
        // A parent with no controller file is a derived mount: `PostsController` does not exist.
        assert_eq!(
            parent_mount_recipe(false, false, "post", "Post", "PostsController"),
            "derived crate::resources::post::Post"
        );
        assert_eq!(
            parent_mount_recipe(true, true, "post", "Post", "PostsController"),
            "derived crate::resources::post::Post"
        );
        assert_eq!(
            parent_mount_recipe(false, true, "post", "Post", "PostsController"),
            "crate::controllers::post_controller::PostsController"
        );
    }

    #[test]
    fn the_printed_enqueue_example_uses_a_subject_of_the_apps_id_type() {
        // i64: the bytes the example has always had.
        assert_eq!(
            job_enqueue_example("SendWelcomeEmail", idkind::IdKind::I64),
            "\n        onrush::jobs::enqueue(state.repo(), SendWelcomeEmail { subject_id: 7 }).await?;"
        );
        let uuid = job_enqueue_example("SendWelcomeEmail", idkind::IdKind::Uuid);
        assert!(
            uuid.contains("subject_id: onrush::uuid::Uuid::from_u128("),
            "{uuid}"
        );
        assert!(!uuid.contains("subject_id: 7"), "{uuid}");
    }

    #[test]
    fn job_recipe_lists_the_jobs_once_in_lib_and_serves_the_runner_from_main() {
        let r = job_wiring_recipe("my_app", "send_welcome_email", "SendWelcomeEmail");
        let at = |needle: &str| {
            r.find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?}"))
        };
        assert!(r.contains("testing::drain"));
        // the table is created in build_app, not main
        assert!(r.contains("onrush::jobs::sync_schema(&repo).await?;"));
        assert!(!r.contains("sync_schema(app.repo())"));
        // the one list of jobs is a function in src/lib.rs
        assert!(r.contains("pub fn job_runner(app: &Onrush) -> onrush::jobs::JobRunner"));
        assert!(r.contains("JobRunner::new(app.repo().clone())"));
        assert!(r.contains(".register::<crate::jobs::send_welcome_email::SendWelcomeEmail>()"));
        // main names no job: it calls the function and serves the runner
        assert!(r.contains("let runner = my_app::job_runner(&app);"));
        assert!(
            !r.contains("use my_app::jobs::"),
            "main does not name a job"
        );
        // order: table, the function (src/lib.rs), then main: build_app -> runner -> serve
        let order = [
            at("sync_schema(&repo)"),
            at("pub fn job_runner"),
            at("build_app(config)"),
            at("job_runner(&app)"),
            at("app.service(runner).serve(router)"),
        ];
        assert!(!r.contains(".start()"), "serve starts the runner now");
        assert!(
            !r.contains("shutdown().await"),
            "serve drains the runner now"
        );
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    }

    #[test]
    fn legacy_job_recipe_keeps_the_runner_in_main() {
        let r = legacy_job_runner_recipe("my_app", "send_welcome_email", "SendWelcomeEmail");
        assert!(r.contains("use my_app::jobs::send_welcome_email::SendWelcomeEmail;"));
        assert!(r.contains("JobRunner::new(app.repo().clone())"));
        assert!(r.contains(".register::<SendWelcomeEmail>()"));
        assert!(r.contains("app.service(runner).serve(router)"));
    }

    /// The `Some("…") =>` arm names of `cmd_gen`, read from this file's source.
    fn gen_arm_names() -> Vec<String> {
        let src = include_str!("main.rs");
        let start = src.find("fn cmd_gen(args").expect("cmd_gen");
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").expect("end of cmd_gen")];
        let mut names = Vec::new();
        for line in body.lines() {
            let t = line.trim_start();
            if !t.starts_with("Some(\"") || t.starts_with("Some(\"-h\")") {
                continue;
            }
            // `Some("resource") | Some("res") =>` — keep the first (canonical) name.
            if let Some(rest) = t.strip_prefix("Some(\"")
                && let Some(end) = rest.find('"')
            {
                names.push(rest[..end].to_string());
            }
        }
        names
    }

    #[test]
    fn help_texts_name_every_generator_type_and_constraint_key() {
        let main = help_text();
        let arms = gen_arm_names();
        assert!(arms.len() >= 9, "arms not found: {arms:?}");
        for arm in &arms {
            assert!(
                main.contains(&format!("gen {arm}")),
                "`rush help` is missing `gen {arm}`"
            );
        }
        let keys = generators::constraint_keys_help();
        let types = generators::field_types_help("");
        for (names, _) in generators::FIELD_TYPES {
            for n in *names {
                assert!(main.contains(n), "`rush help` is missing field type {n}");
                assert!(types.contains(n));
            }
        }
        assert!(main.contains(&keys), "`rush help` is missing the key list");
        for key in ["unique", "soft_delete", "created_at", "min_length=N"] {
            assert!(keys.contains(key), "{key} not in {keys}");
        }
        // `skip` and `attachment` are derive-only: gen always rejects them.
        assert!(!keys.contains("skip") && !keys.contains("attachment"));
    }

    #[test]
    fn cli_docs_quick_reference_matches_help_text() {
        let doc = include_str!("../../../docs/src/cli.md");
        let after = doc
            .split("## Quick reference\n")
            .nth(1)
            .expect("Quick reference");
        // The fence is tagged `text` (rustdoc compiles an untagged fence as Rust).
        let block = after
            .split("```text\n")
            .nth(1)
            .and_then(|b| b.split("\n```").next())
            .expect("fenced block");
        let help = help_text();
        let expected = help.split("USAGE:\n    ").nth(1).expect("USAGE");
        assert_eq!(
            block.trim_end(),
            expected.trim_end(),
            "docs/src/cli.md Quick reference drifted from `rush help`; paste the new output"
        );
    }

    #[test]
    fn secret_is_long_and_unique() {
        let a = generate_secret();
        let b = generate_secret();
        assert!(a.len() >= 80); // 64 bytes base64url ≈ 86 chars
        assert_ne!(a, b);
    }

    #[test]
    fn unknown_command_errors() {
        assert!(run(&["frobnicate".to_string()]).is_err());
    }

    #[test]
    fn help_and_version_succeed() {
        assert!(run(&["help".to_string()]).is_ok());
        assert!(run(&["version".to_string()]).is_ok());
        assert!(run(&[]).is_ok());
    }

    #[test]
    fn subcommand_help_flags_show_help_not_name_errors() {
        // `--help` after a subcommand is a help request, never a name/generator.
        let s = String::from;
        assert!(run(&[s("new"), s("--help")]).is_ok());
        assert!(run(&[s("new"), s("-h")]).is_ok());
        assert!(run(&[s("dev"), s("--help")]).is_ok());
        assert!(run(&[s("dev"), s("-h")]).is_ok());
        assert!(run(&[s("gen"), s("--help")]).is_ok());
        assert!(run(&[s("gen"), s("resource"), s("--help")]).is_ok());
        assert!(run(&[s("gen"), s("resource"), s("Post"), s("--help")]).is_ok());
        assert!(run(&[s("gen"), s("tailwind"), s("--help")]).is_ok());
        assert!(run(&[s("gen"), s("secret"), s("--help")]).is_ok());
        assert!(run(&[s("gen"), s("migration"), s("--help")]).is_ok());
        assert!(run(&[s("db"), s("--help")]).is_ok());
        assert!(run(&[s("db")]).is_ok()); // bare `db` shows the help too
    }

    #[test]
    fn db_rejects_unknown_subcommands() {
        let s = String::from;
        let err = run(&[s("db"), s("nuke")]).unwrap_err();
        assert!(err.contains("unknown db command"), "got: {err}");
    }

    #[test]
    fn assets_help_flags_show_help_not_name_errors() {
        let s = String::from;
        assert!(run(&[s("assets")]).is_ok()); // bare `assets` shows the help too
        assert!(run(&[s("assets"), s("--help")]).is_ok());
        assert!(run(&[s("assets"), s("vendor"), s("--help")]).is_ok());
        assert!(run(&[s("assets"), s("checksum"), s("--help")]).is_ok());
        assert!(run(&[s("assets"), s("fingerprint"), s("--help")]).is_ok());
    }

    #[test]
    fn assets_rejects_unknown_subcommands() {
        let s = String::from;
        let err = run(&[s("assets"), s("nuke")]).unwrap_err();
        assert!(err.contains("unknown assets command"), "got: {err}");
    }

    #[test]
    fn assets_checksum_requires_exactly_one_url() {
        let s = String::from;
        assert!(run(&[s("assets"), s("checksum")]).is_err());
        assert!(run(&[s("assets"), s("checksum"), s("a"), s("b")]).is_err());
    }

    #[test]
    fn assets_fingerprint_requires_out_and_two_positionals() {
        let s = String::from;
        // Missing --out.
        let err = run(&[s("assets"), s("fingerprint"), s("/static"), s("public")]).unwrap_err();
        assert!(err.contains("--out"), "got: {err}");
        // --out with no value.
        let err = run(&[
            s("assets"),
            s("fingerprint"),
            s("/static"),
            s("public"),
            s("--out"),
        ])
        .unwrap_err();
        assert!(err.contains("--out requires a path"), "got: {err}");
        // Wrong positional count, --out present.
        let err = run(&[
            s("assets"),
            s("fingerprint"),
            s("/static"),
            s("--out"),
            s("manifest.json"),
        ])
        .unwrap_err();
        assert!(err.contains("usage:"), "got: {err}");
    }

    #[test]
    fn parse_file_flag_defaults_and_reads_the_flag() {
        let s = String::from;
        assert_eq!(
            parse_file_flag(&[], "rush-assets.json").unwrap(),
            "rush-assets.json"
        );
        assert_eq!(
            parse_file_flag(&[s("--file"), s("other.json")], "rush-assets.json").unwrap(),
            "other.json"
        );
        assert!(parse_file_flag(&[s("--file")], "rush-assets.json").is_err());
    }

    #[test]
    fn gen_migration_requires_name_and_project() {
        let s = String::from;
        assert!(run(&[s("gen"), s("migration")]).is_err());
        // With a name but outside an onrush app, project detection refuses
        // (same guard as `gen resource`; skip when an ancestor is a real app).
        if find_app_root().is_err() {
            let err = run(&[s("gen"), s("migration"), s("add_x")]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
    }

    #[test]
    fn database_url_resolves_relative_sqlite_against_the_root() {
        let root = Path::new("/srv/app");
        // No DATABASE_URL in the test environment → the dev default, rooted.
        // (Tests must not set env vars — parallel-unsafe — so only exercise the
        // default path when the variable is genuinely absent.)
        if std::env::var("DATABASE_URL").is_err() {
            assert_eq!(database_url(root), "sqlite:/srv/app/rush.db");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_of_the_app_binary_is_not_wrapped_in_a_second_failure_line() {
        let exit = |code: i32| {
            std::process::Command::new("sh")
                .args(["-c", &format!("exit {code}")])
                .status()
                .unwrap()
        };
        // The app printed its refusal and exited 1, or its usage line and exited 2.
        assert_eq!(delegate_failure("db baseline", exit(1)), "");
        assert_eq!(delegate_failure("db baseline", exit(2)), "");
        // A crash or a failed build keeps the line that names the command.
        let crash = delegate_failure("db baseline", exit(101));
        assert!(
            crash.starts_with("`cargo run -- db baseline` failed"),
            "{crash}"
        );
    }

    #[test]
    fn an_inspection_command_gets_a_memory_database_only_when_none_is_set() {
        assert_eq!(
            inspection_env_for(None),
            [("DATABASE_URL", "sqlite::memory:")]
        );
        assert_eq!(
            inspection_env_for(Some("  ")),
            [("DATABASE_URL", "sqlite::memory:")]
        );
        assert!(inspection_env_for(Some("sqlite:app.db")).is_empty());
    }

    #[test]
    fn rush_routes_runs_the_app_on_a_memory_database_when_none_is_set() {
        let root = Path::new(".");
        let env_of = |url: Option<&str>| -> Vec<(String, Option<String>)> {
            routes_command(root, &[], url)
                .unwrap()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        };
        assert_eq!(
            env_of(None),
            [(
                "DATABASE_URL".to_string(),
                Some("sqlite::memory:".to_string())
            )]
        );
        assert!(env_of(Some("postgres://h/db")).is_empty());
        let args: Vec<String> = routes_command(root, &[], None)
            .unwrap()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.last().map(String::as_str), Some("routes"), "{args:?}");
    }

    #[test]
    fn delegate_args_name_the_app_binary() {
        let base = std::env::temp_dir().join(format!("rush-cli-delegate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // The scaffold ships two binaries (the app + src/bin/seed.rs), so the app's
        // must be named — `--bin` takes the `[package] name` verbatim (hyphens intact).
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"my-app\"\n[dependencies]\nonrush = { git = \"x\" }\n",
        )
        .unwrap();
        assert_eq!(
            delegate_args(&base, &["db", "diff"], &[], &["add_x".to_string()]),
            [
                "run", "--quiet", "--bin", "my-app", "--", "db", "diff", "add_x"
            ]
        );
        // No readable package name → a bare `cargo run` (single-binary apps still work).
        fs::write(
            base.join("Cargo.toml"),
            "[dependencies]\nonrush = { git = \"x\" }\n",
        )
        .unwrap();
        // `rush routes --check-templates DIR` forwards verbatim — `cmd_routes`
        // has no special-cased handling of `--check-templates`, it just
        // delegates every argument after `routes` to the app binary, whose own
        // `routes::run_cli` (onrush-web) understands the flag.
        assert_eq!(
            delegate_args(
                &base,
                &["routes"],
                &[],
                &["--check-templates".to_string(), "templates".to_string()]
            ),
            [
                "run",
                "--quiet",
                "--",
                "routes",
                "--check-templates",
                "templates"
            ]
        );
        assert_eq!(
            delegate_args(&base, &["routes"], &[], &[]),
            ["run", "--quiet", "--", "routes"]
        );
        // Feature flags go before `--bin`/`--`, i.e. to cargo, not the app.
        let (flags, rest) = split_cargo_feature_flags(&[
            "--features".to_string(),
            "postgres".to_string(),
            "add_x".to_string(),
        ])
        .unwrap();
        assert_eq!(
            delegate_args(&base, &["db", "diff"], &flags, &rest),
            [
                "run",
                "--quiet",
                "--features",
                "postgres",
                "--",
                "db",
                "diff",
                "add_x"
            ]
        );
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn cargo_feature_flags_are_split_out_before_the_double_dash_only() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (flags, rest) = split_cargo_feature_flags(&s(&[
            "-F",
            "a,b",
            "--no-default-features",
            "--features=postgres",
            "name",
            "--",
            "--features",
            "x",
        ]))
        .unwrap();
        assert_eq!(
            flags,
            s(&[
                "--features",
                "a,b",
                "--no-default-features",
                "--features",
                "postgres"
            ])
        );
        assert_eq!(rest, s(&["name", "--", "--features", "x"]));
        assert!(split_cargo_feature_flags(&s(&["--features"])).is_err());
        assert!(split_cargo_feature_flags(&s(&["--features", "--json"])).is_err());
        assert!(split_cargo_feature_flags(&s(&["--features="])).is_err());
    }

    #[test]
    fn mcp_recipe_names_the_umbrella_feature_and_the_independent_policy_mount() {
        use gen_auth::AuthDep;
        // Cargo.toml was auto-edited → no dependency step; the placement is anchored
        // as its own independently-authenticated policy group (merged into the browser
        // group, CSRF 403s every MCP call).
        let recipe = mcp_recipe("acme", "src/lib.rs", AuthDep::Added);
        assert!(!recipe.contains("Cargo.toml"), "got: {recipe}");
        assert!(!recipe.contains("browser_pipeline"), "got: {recipe}");
        assert!(
            recipe.contains(
                "router = router.merge(PolicyRouter::independently_authenticated(crate::mcp::routes()));"
            ),
            "got: {recipe}"
        );
        assert!(recipe.contains("403"), "got: {recipe}");
        assert!(recipe.contains("mod mcp;"), "got: {recipe}");
        assert!(
            recipe.contains("\"url\": \"http://localhost:4321/mcp\""),
            "got: {recipe}"
        );
        assert!(recipe.contains("\"acme\""), "got: {recipe}");
        // A manifest we couldn't edit → the manifest step, naming the umbrella's
        // MCP feature on the same dependency the scaffold uses.
        let recipe = mcp_recipe("acme", "src/main.rs", AuthDep::Manual);
        let line = gen_auth::umbrella_feature_line("mcp");
        assert!(recipe.contains(&line), "got: {recipe}");
        assert!(!recipe.contains("onrush-mcp = "), "got: {recipe}");
        assert!(!recipe.contains("onrush = \"0.1\""), "got: {recipe}");
        assert!(recipe.contains("src/main.rs"), "got: {recipe}");
        assert!(line.contains(&generators::dependency_source()));
        assert!(line.contains("features = [\"mcp\"]"));
    }

    #[test]
    fn json_mount_recipe_prints_a_policy_router_api_group() {
        let r = json_mount_recipe("Article", "articles");
        assert!(
            r.contains("router = PolicyRouter::api(") && r.contains(".merge(router);"),
            "the API group is merged under the browser router: {r}"
        );
        assert!(!r.contains("router.merge(PolicyRouter::api("), "got: {r}");
        assert!(
            r.contains(".resource::<Article>(\"/api/articles\")"),
            "got: {r}"
        );
        assert!(r.contains("app.state().clone(),"), "got: {r}");
        assert!(!r.contains("api_pipeline"), "got: {r}");
    }

    #[test]
    fn gen_mcp_enables_the_umbrella_feature_on_the_scaffolds_onrush_line() {
        let base = std::env::temp_dir().join(format!("rush-cli-mcp-dep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        // The scaffold ships ONE `onrush` dependency with a features list; `gen mcp`
        // extends that list in place rather than adding a second git dependency.
        let manifest =
            generators::scaffold_app("demo", idkind::IdKind::Uuid, idkind::Database::Sqlite)
                .into_iter()
                .find(|(p, _)| p == "demo/Cargo.toml")
                .unwrap()
                .1;
        fs::write(base.join("Cargo.toml"), manifest).unwrap();
        assert_eq!(
            gen_auth::ensure_umbrella_feature(&base, "mcp"),
            gen_auth::AuthDep::Added
        );
        let out = fs::read_to_string(base.join("Cargo.toml")).unwrap();
        assert!(
            out.contains("features = [\"introspect\", \"dev-agent\", \"mcp\"]"),
            "got: {out}"
        );
        // Idempotent: a re-run finds it and leaves the line alone.
        assert_eq!(
            gen_auth::ensure_umbrella_feature(&base, "mcp"),
            gen_auth::AuthDep::Present
        );
        // And no stray second dependency line was ever introduced.
        assert!(!out.contains("onrush-mcp = "), "got: {out}");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn connect_failure_hints_the_postgres_fallback() {
        // The driver's missing-feature refusal gains both fixes by name: reinstall
        // the CLI (it now carries the driver unconditionally), or run through the app binary.
        let msg = connect_failure(
            "db migrate",
            "could not connect to database: unsupported feature: `postgresql` feature not enabled"
                .to_string(),
        );
        assert!(
            msg.contains("cargo run --features postgres -- db migrate"),
            "got: {msg}"
        );
        assert!(
            msg.contains(&format!(
                "cargo install --locked onrush-cli --version ={}",
                env!("CARGO_PKG_VERSION")
            )),
            "got: {msg}"
        );
        // …keeping the driver's own message first.
        assert!(msg.starts_with("could not connect"), "got: {msg}");
        // The hint names the command that was actually run.
        let msg = connect_failure(
            "db rollback",
            "`postgresql` feature not enabled".to_string(),
        );
        assert!(
            msg.contains("cargo run --features postgres -- db rollback"),
            "got: {msg}"
        );
        // Any other connect failure (bad host, refused socket) passes through untouched.
        let msg = connect_failure(
            "db status",
            "could not connect to database: connection refused".to_string(),
        );
        assert_eq!(msg, "could not connect to database: connection refused");
    }

    #[test]
    fn baseline_switches_the_marked_schema_line() {
        let base = std::env::temp_dir().join(format!("rush-cli-baseline-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        let lib = base.join("src/lib.rs");
        // The scaffold's own template carries the marker the switch looks for.
        let template = include_str!("../templates/app_lib.rs.in");
        assert!(
            template.contains(SYNC_MODE_LINE),
            "scaffold lost its marker"
        );
        fs::write(&lib, template).unwrap();
        assert!(!app_uses_migrations(&base));
        assert_eq!(switch_to_migrations(&lib).unwrap(), SchemaSwitch::Switched);
        let after = fs::read_to_string(&lib).unwrap();
        assert!(
            !after.contains("repo.sync_schema().await //"),
            "got: {after}"
        );
        assert!(after.contains("migrations::migrate(repo"), "got: {after}");
        assert!(
            after.contains("// rush:schema-mode"),
            "marker stays: {after}"
        );
        // The switched app counts as managed, and a second switch (another dialect's
        // baseline) changes nothing and says so, rather than printing the recipe.
        assert!(app_uses_migrations(&base));
        assert_eq!(
            switch_to_migrations(&lib).unwrap(),
            SchemaSwitch::AlreadyMigrations
        );
        assert_eq!(fs::read_to_string(&lib).unwrap(), after);
        // An app without the marker (older scaffold) gets the printed recipe instead.
        fs::write(&lib, "fn build() { repo.sync_schema().await?; }\n").unwrap();
        assert_eq!(switch_to_migrations(&lib).unwrap(), SchemaSwitch::NoMarker);
        // A migration file alone also marks the app as managed.
        fs::write(&lib, "").unwrap();
        fs::create_dir_all(base.join("migrations")).unwrap();
        fs::write(base.join("migrations/20260101000000_baseline.sql"), "").unwrap();
        assert!(app_uses_migrations(&base));
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_second_baseline_upgrades_the_old_migrate_line() {
        let base = std::env::temp_dir().join(format!("rush-cli-upgrade-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        let lib = base.join("src/lib.rs");
        // A pre-0.30 app: its marked line reads `migrations_dir()`, which ignores the dialect.
        let template = include_str!("../templates/app_lib.rs.in");
        let old_app = template.replacen(SYNC_MODE_LINE, OLD_MIGRATE_MODE_LINE, 1);
        assert_ne!(old_app, template, "the scaffold lost its marker");
        fs::write(&lib, &old_app).unwrap();
        // The old line already applies migrations: the switch says so and changes nothing.
        assert!(app_uses_migrations(&base));
        assert_eq!(
            switch_to_migrations(&lib).unwrap(),
            SchemaSwitch::AlreadyMigrations
        );
        assert_eq!(fs::read_to_string(&lib).unwrap(), old_app);
        // Then the upgrade rewrites it to the dialect-aware form, once.
        assert!(upgrade_migrate_line(&lib).unwrap());
        let after = fs::read_to_string(&lib).unwrap();
        assert!(after.contains(MIGRATE_MODE_LINE), "{after}");
        assert!(!after.contains("migrations_dir()"), "{after}");
        assert!(
            !upgrade_migrate_line(&lib).unwrap(),
            "a second run changes nothing"
        );
        assert_eq!(
            switch_to_migrations(&lib).unwrap(),
            SchemaSwitch::AlreadyMigrations
        );
        // A new line is not touched, and a missing file is not an error.
        assert!(!upgrade_migrate_line(&base.join("src/none.rs")).unwrap());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_dialect_subdirectory_marks_the_app_as_managed() {
        let base = std::env::temp_dir().join(format!("rush-cli-subdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("migrations/postgres")).unwrap();
        assert!(
            !app_uses_migrations(&base),
            "an empty subdirectory is not adoption"
        );
        fs::write(
            base.join("migrations/postgres/20260101000000_baseline.sql"),
            "-- dialect: postgres\n",
        )
        .unwrap();
        assert!(app_uses_migrations(&base));
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn the_sqlite_test_helper_follows_test_database_url() {
        let helper = generators::sqlite_test_helper();
        // The logic lives in `onrush-test`: the helper is one call.
        assert!(
            helper.contains("onrush_test::test_config().await"),
            "{helper}"
        );
        assert!(helper.contains("TEST_DATABASE_URL"), "{helper}");
        assert!(helper.contains("--features postgres"), "{helper}");
        assert!(!helper.contains("fn fresh_postgres_config"), "{helper}");
        // The PostgreSQL helper demands the variable; the SQLite one falls back to memory.
        let pg = generators::pg_test_helper();
        assert!(pg.contains("onrush_test::postgres_test_config().await"));
        assert!(!helper.contains("postgres_test_config"));
    }

    #[test]
    fn seed_template_follows_prepare_schema() {
        let seed = include_str!("../templates/app_seed.rs.in");
        assert!(
            seed.contains("prepare_schema(&repo)"),
            "the seed must follow the app"
        );
        assert!(
            !seed.contains("repo.sync_schema()"),
            "the seed must not pick its own mode"
        );
    }

    #[test]
    fn db_hook_detection_reads_main_rs() {
        let base = std::env::temp_dir().join(format!("rush-cli-hook-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        // No main.rs at all → not wired.
        let err = ensure_db_hook(&base, "db diff").unwrap_err();
        assert!(err.contains("maybe_run_cli"), "got: {err}");
        // The refusal names the command that would have started the server.
        assert!(err.contains("cargo run -- db diff"), "got: {err}");
        assert!(
            ensure_db_hook(&base, "schema")
                .unwrap_err()
                .contains("cargo run -- schema")
        );
        // A main.rs without the hook → not wired (neither hook).
        fs::write(base.join("src/main.rs"), "fn main() {}\n").unwrap();
        assert!(ensure_db_hook(&base, "db diff").is_err());
        assert!(ensure_routes_hook(&base).is_err());
        // The scaffold's db hook line → the db/schema hook is wired, but `routes`
        // needs its own (post-build) hook, so that detection still refuses.
        fs::write(
            base.join("src/main.rs"),
            "fn main() { /* onrush::orm::migrations::maybe_run_cli */ }\n",
        )
        .unwrap();
        assert!(ensure_db_hook(&base, "db diff").is_ok());
        let err = ensure_routes_hook(&base).unwrap_err();
        assert!(
            err.contains("onrush::web::routes::maybe_run_cli"),
            "got: {err}"
        );
        // Both scaffold hooks → everything wired.
        fs::write(
            base.join("src/main.rs"),
            "fn main() { /* onrush::orm::migrations::maybe_run_cli */ /* onrush::web::routes::maybe_run_cli */ }\n",
        )
        .unwrap();
        assert!(ensure_db_hook(&base, "db diff").is_ok());
        assert!(ensure_routes_hook(&base).is_ok());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn routes_and_schema_outside_a_project_are_refused() {
        // Same guard as the other app-bound commands (skip when an ancestor is a
        // real onrush app — running there would compile it).
        if find_app_root().is_err() {
            let err = run(&["routes".to_string()]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
            let err = run(&["schema".to_string(), "--json".to_string()]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
        // Help works anywhere.
        let s = String::from;
        assert!(run(&[s("routes"), s("--help")]).is_ok());
        assert!(run(&[s("schema"), s("-h")]).is_ok());
    }

    #[test]
    fn dev_is_a_known_command_with_help() {
        // `dev` is recognized (its help works anywhere), never an unknown command.
        let s = String::from;
        assert!(run(&[s("dev"), s("--help")]).is_ok());
        assert!(run(&[s("dev"), s("-h")]).is_ok());
        // And the top-level help advertises it.
        assert!(run(&[s("help")]).is_ok());
    }

    #[test]
    fn dev_outside_a_project_is_refused() {
        // Same app-bound guard as seed/routes/schema: `rush dev` needs a real app
        // to build and run.
        if find_app_root().is_err() {
            let err = run(&["dev".to_string()]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
    }

    #[test]
    fn dev_rejects_unexpected_arguments() {
        let s = String::from;
        // Only checked once project detection would otherwise pass or fail — the
        // argument check runs first, before `find_app_root`, so this holds
        // regardless of the test environment.
        let err = run(&[s("dev"), s("frobnicate")]).unwrap_err();
        assert!(err.contains("usage: rush dev"), "got: {err}");
        assert!(err.contains("frobnicate"), "got: {err}");
    }

    #[test]
    fn seed_is_a_known_command_with_help() {
        // `seed` is recognized (its help works anywhere), never an unknown command.
        let s = String::from;
        assert!(run(&[s("seed"), s("--help")]).is_ok());
        assert!(run(&[s("seed"), s("-h")]).is_ok());
        // And the top-level help advertises it.
        assert!(run(&[s("help")]).is_ok());
    }

    #[test]
    fn seed_outside_a_project_is_refused() {
        // Same app-bound guard as routes/schema (skip when an ancestor is a real app —
        // running there would compile and seed it).
        if find_app_root().is_err() {
            let err = run(&["seed".to_string()]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
    }

    #[test]
    fn seed_bin_detection_reads_the_app_tree() {
        let base = std::env::temp_dir().join(format!("rush-cli-seed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        // No src/bin/seed.rs → refuse with the recipe (naming the file + `rush new`).
        let err = ensure_seed_bin(&base).unwrap_err();
        assert!(err.contains("src/bin/seed.rs"), "got: {err}");
        assert!(err.contains("repo.create"), "got: {err}");
        // Once the seed binary exists, detection passes.
        fs::create_dir_all(base.join("src/bin")).unwrap();
        fs::write(base.join("src/bin/seed.rs"), "fn main() {}\n").unwrap();
        assert!(ensure_seed_bin(&base).is_ok());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn console_is_a_known_command_with_help() {
        // `console` is recognized (its help works anywhere), never an unknown command.
        let s = String::from;
        assert!(run(&[s("console"), s("--help")]).is_ok());
        assert!(run(&[s("console"), s("-h")]).is_ok());
        // And the top-level help advertises it.
        assert!(run(&[s("help")]).is_ok());
    }

    #[test]
    fn console_outside_a_project_is_refused() {
        // Same app-bound guard as seed/routes/schema.
        if find_app_root().is_err() {
            let err = run(&["console".to_string()]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
    }

    #[test]
    fn console_bin_detection_reads_the_app_tree() {
        let base = std::env::temp_dir().join(format!("rush-cli-console-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        // No src/bin/console.rs → refuse with the recipe (naming the file + `rush new`).
        let err = ensure_console_bin(&base).unwrap_err();
        assert!(err.contains("src/bin/console.rs"), "got: {err}");
        assert!(err.contains("connect_repo"), "got: {err}");
        // Once the console binary exists, detection passes.
        fs::create_dir_all(base.join("src/bin")).unwrap();
        fs::write(base.join("src/bin/console.rs"), "fn main() {}\n").unwrap();
        assert!(ensure_console_bin(&base).is_ok());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn gen_secret_succeeds() {
        assert!(run(&["gen".to_string(), "secret".to_string()]).is_ok());
    }

    #[test]
    fn model_only_registers_storage_without_touching_the_router() {
        let root = scaffolded("model-only");
        let at = || Ok(root.clone());
        let args = [
            "AuditEntry",
            "--model-only",
            "--id",
            "i64",
            "staff_id:int?{readonly}",
            "status:string",
        ]
        .map(String::from);
        let before = snapshot(&root);
        for flag in [
            "--json",
            "--controller",
            "--nested",
            "--eject",
            "--join",
            "--draft",
            "--from-db",
            "--editable",
            "--dry-run",
        ] {
            let mut input = args.to_vec();
            input.push(flag.into());
            assert_eq!(
                cmd_gen_resource_at(&input, at).is_ok(),
                flag == "--dry-run",
                "{flag}"
            );
            assert_eq!(snapshot(&root), before);
        }
        cmd_gen_resource_at(&args, at).unwrap();
        let mut after = snapshot(&root);
        let body =
            String::from_utf8(after.remove("src/resources/audit_entry.rs").unwrap()).unwrap();
        assert!(
            body.contains("pub id: i64,") && body.contains("pub staff_id: Option<i64>,"),
            "{body}"
        );
        let modules = String::from_utf8(after.remove("src/resources/mod.rs").unwrap()).unwrap();
        assert!(modules.contains("pub mod audit_entry;"));
        let mut expected = before;
        expected.remove("src/resources/mod.rs");
        assert_eq!(after, expected);
        assert!(cmd_gen_resource_at(&args, at).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn draft_has_an_owner_and_no_public_surface() {
        let root = scaffolded("draft");
        let at = || Ok(root.clone());
        let before = snapshot(&root);
        cmd_gen_resource_at(
            &["OrderDraft".into(), "--draft".into(), "--dry-run".into()],
            at,
        )
        .unwrap();
        assert_eq!(snapshot(&root), before);
        assert!(
            cmd_gen_resource_at(
                &["OrderDraft".into(), "--draft".into(), "--json".into()],
                at
            )
            .is_err()
        );
        let args = ["OrderDraft".into(), "--draft".into()];
        cmd_gen_resource_at(&args, at).unwrap();
        let body = fs::read_to_string(root.join("src/resources/order_draft.rs")).unwrap();
        for marker in [
            "rush(actor)",
            "rush(private)",
            "rush(lock_version)",
            "rush(sign_in_required)",
            "impl onrush::orm::StoredDraft for OrderDraft",
        ] {
            assert!(body.contains(marker));
        }
        assert!(
            fs::read_to_string(root.join("src/resources/mod.rs"))
                .unwrap()
                .contains("pub mod order_draft;")
        );
        assert!(
            !fs::read_to_string(root.join("src/lib.rs"))
                .unwrap()
                .contains("OrderDraft")
        );
        assert!(cmd_gen_resource_at(&args, at).is_err());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn gen_resource_requires_name() {
        assert!(run(&["gen".to_string(), "resource".to_string()]).is_err());
    }

    #[test]
    fn gen_resource_rejects_keywords_and_collisions() {
        let s = String::from;
        // Rust keywords would generate non-compiling `pub mod type;`.
        let err = run(&[s("gen"), s("resource"), s("type")]).unwrap_err();
        assert!(err.contains("Rust keyword"), "got: {err}");
        assert!(run(&[s("gen"), s("resource"), s("match")]).is_err());
        // Prelude collisions shadow framework types in the generated controller.
        let err = run(&[s("gen"), s("resource"), s("session")]).unwrap_err();
        assert!(err.contains("onrush::prelude::Session"), "got: {err}");
        assert!(run(&[s("gen"), s("resource"), s("Form")]).is_err());
        // App names hit the keyword guard too (cargo rejects keyword package names).
        assert!(run(&[s("new"), s("type")]).is_err());
    }

    #[test]
    fn gen_resource_refuses_plural_names_with_a_did_you_mean() {
        let s = String::from;
        // A plural name would silently mangle every derived form; the refusal shows
        // both the mangling and the fix.
        let err = run(&[s("gen"), s("resource"), s("Posts")]).unwrap_err();
        assert!(err.contains("looks plural"), "got: {err}");
        assert!(err.contains("/postses"), "got: {err}");
        assert!(err.contains("PostsesController"), "got: {err}");
        assert!(
            err.contains("Did you mean `rush gen resource Post`?"),
            "got: {err}"
        );
        // Multi-word names singularize the last word only.
        let err = run(&[s("gen"), s("resource"), s("BlogPosts")]).unwrap_err();
        assert!(
            err.contains("Did you mean `rush gen resource BlogPost`?"),
            "got: {err}"
        );
        // An s-final singular is NOT flagged (the heuristic is conservative) — it
        // sails past the plural guard to the project-detection error.
        if find_app_root().is_err() {
            let err = run(&[s("gen"), s("resource"), s("Status")]).unwrap_err();
            assert!(err.contains("not inside an onrush app"), "got: {err}");
        }
    }

    #[test]
    fn manifest_detection_requires_an_onrush_dependency() {
        assert!(manifest_depends_on_onrush(
            "[dependencies]\nonrush = { git = \"https://github.com/onrush-rs/onrush\" }\n"
        ));
        assert!(manifest_depends_on_onrush(
            "[dependencies]\nonrush.workspace = true\n"
        ));
        assert!(manifest_depends_on_onrush(
            "[dependencies.onrush]\ngit = \"https://github.com/onrush-rs/onrush\"\n"
        ));
        // An unrelated manifest — or one that merely mentions onrush in a comment —
        // is not an onrush app.
        assert!(!manifest_depends_on_onrush(
            "[dependencies]\nserde = \"1\"\n# onrush is cool\n"
        ));
        assert!(!manifest_depends_on_onrush(
            "[workspace]\nmembers = [\"crates/onrush\"]\n"
        ));
    }

    #[test]
    fn exact_registry_pins_check_the_version_without_a_git_hint() {
        for dep in ["'=0.63.1'", "{ version = '=0.63.1', features = ['auth'] }"] {
            let manifest = format!("[dependencies]\nonrush = {dep}");
            assert_eq!(pin_mismatch(&manifest, "v0.63.1", "abcde"), None);
            let msg = pin_mismatch(&manifest, "v0.64.0", "abcde").unwrap();
            assert!(msg.contains("onrush-cli --version =0.63.1"), "{msg}");
        }
        assert_eq!(manifest_onrush_pin("[dependencies]\nonrush = '0.63'"), None);
    }

    #[test]
    fn a_pin_that_differs_from_the_cli_release_warns() {
        let rev = "304c22f99551fb530c75167f3e5c5b1341a0cb4f";
        let git = "https://github.com/onrush-rs/onrush";

        // rev pin: same commit (full or abbreviated) is quiet, another commit warns.
        let same = format!("[dependencies]\nonrush = {{ git = \"{git}\", rev = \"{rev}\" }}\n");
        assert_eq!(pin_mismatch(&same, "v0.18.0", rev), None);
        let short = format!("[dependencies]\nonrush = {{ git = \"{git}\", rev = \"304c22f\" }}\n");
        assert_eq!(pin_mismatch(&short, "v0.18.0", rev), None);
        let other = format!(
            "[dependencies]\nonrush = {{ git = \"{git}\", rev = \"0f0d06c1111111111111111111111111111111aa\" }}\n"
        );
        let msg = pin_mismatch(&other, "v0.18.0", rev).expect("a different rev warns");
        assert!(msg.contains("v0.18.0") && msg.contains("0f0d06c"), "{msg}");

        // tag pin, inline and table spellings.
        let tag = format!(
            "[dependencies]\nonrush = {{ git = \"{git}\", tag = \"v0.17.0\", features = [\"mcp\"] }}\n"
        );
        assert_eq!(pin_mismatch(&tag, "v0.17.0", rev), None);
        let msg = pin_mismatch(&tag, "v0.18.0", rev).expect("a different tag warns");
        assert!(msg.contains("tag \"v0.17.0\""), "{msg}");
        let table = format!(
            "[dependencies.onrush]\ngit = \"{git}\"\ntag = \"v0.10.0\"\n\n[dependencies.serde]\nversion = \"1\"\n"
        );
        assert!(pin_mismatch(&table, "v0.18.0", rev).is_some());

        // No pin to compare: path, workspace, branch-only and unrelated manifests stay quiet,
        // and `onrush-test`'s own tag is not mistaken for the app's.
        for quiet in [
            "[dependencies]\nonrush = { path = \"../onrush\" }\n".to_string(),
            "[dependencies]\nonrush.workspace = true\n".to_string(),
            format!("[dependencies]\nonrush = {{ git = \"{git}\", branch = \"main\" }}\n"),
            format!("[dependencies]\nonrush-test = {{ git = \"{git}\", tag = \"v0.1.0\" }}\n"),
        ] {
            assert_eq!(pin_mismatch(&quiet, "v0.18.0", rev), None, "{quiet}");
        }
        assert_eq!(release_tag(), format!("v{}", env!("CARGO_PKG_VERSION")));

        // Short (4+) and upper-case abbreviations of the CLI's commit are the same commit;
        // a too-short or non-hex value is never taken for a match.
        for same in ["304c", "304C22F99551"] {
            let m = format!("[dependencies]\nonrush = {{ git = \"{git}\", rev = \"{same}\" }}\n");
            assert_eq!(pin_mismatch(&m, "v0.18.0", rev), None, "{m}");
        }
        for other in ["304", "", "304c22g"] {
            let m = format!("[dependencies]\nonrush = {{ git = \"{git}\", rev = \"{other}\" }}\n");
            assert!(pin_mismatch(&m, "v0.18.0", rev).is_some(), "{m}");
        }
    }

    #[test]
    fn only_commands_on_an_existing_project_check_the_pin() {
        for cmd in [
            "dev", "gen", "g", "db", "routes", "schema", "seed", "console",
        ] {
            assert!(checks_project_pin(Some(cmd)), "{cmd}");
        }
        for cmd in [
            Some("new"),
            Some("help"),
            Some("version"),
            Some("assets"),
            None,
        ] {
            assert!(!checks_project_pin(cmd), "{cmd:?}");
        }
    }

    #[test]
    fn a_workspace_member_is_checked_against_the_workspace_pin() {
        let base = std::env::temp_dir().join(format!("rush-pin-ws-{}", std::process::id()));
        let member = base.join("app");
        fs::create_dir_all(&member).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\n\
             onrush = { git = \"https://github.com/onrush-rs/onrush\", tag = \"v0.10.0\" }\n",
        )
        .unwrap();
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[dependencies]\nonrush.workspace = true\n",
        )
        .unwrap();
        let manifest = pin_manifest(&member).expect("the workspace manifest");
        assert!(pin_mismatch(&manifest, "v0.18.0", "304c22f").is_some());
        // Its own pin, when it has one, is the one compared.
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[dependencies]\n\
             onrush = { git = \"https://github.com/onrush-rs/onrush\", tag = \"v0.18.0\" }\n",
        )
        .unwrap();
        let manifest = pin_manifest(&member).unwrap();
        assert_eq!(pin_mismatch(&manifest, "v0.18.0", "304c22f"), None);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_root_package_that_is_its_own_workspace_is_checked_against_its_own_manifest() {
        let base = std::env::temp_dir().join(format!("rush-pin-self-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"app\"\n\n[dependencies]\nonrush.workspace = true\n\n\
             [workspace.dependencies]\n\
             onrush = { git = \"https://github.com/onrush-rs/onrush\", tag = \"v0.10.0\" }\n",
        )
        .unwrap();
        let manifest = pin_manifest(&base).expect("the app's own manifest");
        assert!(pin_mismatch(&manifest, "v0.18.0", "304c22f").is_some());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn pin_parsing_skips_comments_and_drops_a_nonsense_install_hint() {
        let git = "https://github.com/onrush-rs/onrush";
        // A commented-out `rev` line in the table form is not the pin.
        let m = format!(
            "[dependencies.onrush]\ngit = \"{git}\"\n# rev = \"0f0d06c\"\ntag = \"v0.18.0\"\n"
        );
        assert_eq!(
            manifest_onrush_pin(&m),
            Some(("tag", "v0.18.0".to_string()))
        );
        // A real mismatch says how to install the matching CLI; an empty or non-hex rev
        // names no commit, so it only says the pin is wrong.
        let real = format!("[dependencies]\nonrush = {{ git = \"{git}\", rev = \"0f0d06c1\" }}\n");
        let msg = pin_mismatch(&real, "v0.18.0", "304c22f").unwrap();
        assert!(msg.contains("cargo install"), "{msg}");
        for bad in ["", "main", "304c22g"] {
            let m = format!("[dependencies]\nonrush = {{ git = \"{git}\", rev = \"{bad}\" }}\n");
            let msg = pin_mismatch(&m, "v0.18.0", "304c22f").unwrap();
            assert!(!msg.contains("cargo install"), "{msg}");
        }
    }

    #[test]
    fn app_root_is_found_from_a_subdirectory() {
        let base = std::env::temp_dir().join(format!("rush-cli-test-{}", std::process::id()));
        let nested = base.join("app/src/controllers");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            base.join("app/Cargo.toml"),
            "[package]\nname = \"app\"\n[dependencies]\nonrush = { git = \"x\" }\n",
        )
        .unwrap();
        assert_eq!(find_app_root_from(&nested), Some(base.join("app")));
        // Outside the app there is no root.
        assert_eq!(find_app_root_from(&base), None);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn gen_resource_outside_a_project_is_refused() {
        // The keyword/collision guards run first, but a valid name in a non-project
        // cwd must hit the detection error, not write files. The test process runs
        // inside the framework workspace, whose root Cargo.toml declares no `onrush`
        // dependency — only workspace members — so detection correctly fails.
        if find_app_root().is_ok() {
            // Unusual environment: some ancestor actually is an onrush app. Running
            // the command would write into it, so bail — the refusal logic itself is
            // covered by the find_app_root_from tests above.
            return;
        }
        let err = run(&[
            "gen".to_string(),
            "resource".to_string(),
            "widget".to_string(),
            "name:string".to_string(),
        ])
        .unwrap_err();
        assert!(err.contains("not inside an onrush app"), "got: {err}");
    }

    /// A bare SQLite app in a fresh temp dir (`Cargo.toml` only), and every path under it.
    fn bare_app(tag: &str, extra_manifest: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("rush-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            format!(
                "[package]\nname = \"demo\"\n[dependencies]\nonrush = {{ git = \"x\" }}\n{extra_manifest}"
            ),
        )
        .unwrap();
        base
    }

    /// Every path under `root` with a hash of its contents (directories hash to 0), so
    /// a "writes nothing" assertion catches a changed file, not only a new or removed one.
    fn tree_contents(root: &Path) -> Vec<(PathBuf, u64)> {
        use std::hash::{Hash, Hasher};
        tree(root)
            .into_iter()
            .map(|path| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                if path.is_file() {
                    fs::read(&path).unwrap().hash(&mut hasher);
                }
                let hash = hasher.finish();
                (path, hash)
            })
            .collect()
    }

    fn tree(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.push(path);
            }
        }
        out.sort();
        out
    }

    #[test]
    fn id_i64_is_accepted_by_every_generator_in_a_sqlite_app() {
        let s = String::from;
        let base = bare_app("i64-accepted", "");
        let at = || Ok(base.clone());
        let runs: Vec<(&str, Result<(), String>)> = vec![
            (
                "gen resource",
                cmd_gen_resource_at(&[s("Post"), s("--id"), s("i64"), s("title:string")], at),
            ),
            (
                "gen job",
                cmd_gen_job_at(&[s("SendWelcome"), s("--id"), s("i64")], at),
            ),
        ];
        for (what, result) in runs {
            result.unwrap_or_else(|e| panic!("{what}: {e}"));
        }
        // `id = "i64"` in a SQLite app's manifest is accepted the same way.
        fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"demo\"\n[dependencies]\nonrush = { git = \"x\" }\n[package.metadata.onrush]\nid = \"i64\"\n",
        )
        .unwrap();
        cmd_gen_job_at(&[s("SendDigest")], at).unwrap();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rush_new_database_flag_is_independent_of_id() {
        let base = std::env::temp_dir().join(format!("rush-new-db-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let s = String::from;
        // (name, extra args, id, database)
        let cases: [(&str, Vec<String>, &str, bool); 4] = [
            (
                "pg_uuid",
                vec![s("--database"), s("postgres")],
                "uuid",
                true,
            ),
            (
                "pg_i64",
                vec![s("--id"), s("i64"), s("--database=postgres")],
                "i64",
                true,
            ),
            ("sq_i64", vec![s("--id"), s("i64")], "i64", false),
            ("sq_uuid", vec![s("--database"), s("sqlite")], "uuid", false),
        ];
        for (name, extra, id, pg) in cases {
            let mut args = vec![s(name)];
            args.extend(extra);
            quiet::capture(|| cmd_new_in(&args, &base)).0.unwrap();
            let app = base.join(name);
            let manifest = fs::read_to_string(app.join("Cargo.toml")).unwrap();
            assert!(
                manifest.contains(&format!("\nid = \"{id}\"\n")),
                "{name}: {manifest}"
            );
            assert_eq!(
                manifest.contains("\ndatabase = \"postgres\"\n"),
                pg,
                "{name}: {manifest}"
            );
            assert_eq!(app.join(".env.example").exists(), pg, "{name}");
            // Both helpers follow `TEST_DATABASE_URL`; only the PostgreSQL one demands it.
            let helper = fs::read_to_string(app.join("tests/common/mod.rs")).unwrap();
            assert!(helper.contains("TEST_DATABASE_URL"), "{name}");
            assert_eq!(helper.contains("postgres_test_config"), pg, "{name}");
        }
        assert!(
            cmd_new_in(&[s("bad"), s("--database"), s("mysql")], &base)
                .unwrap_err()
                .contains("--database")
        );
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn rush_new_scaffolds_a_sqlite_app_for_either_key_type() {
        let manifest = |id| {
            generators::scaffold_app("demo", id, idkind::Database::Sqlite)
                .into_iter()
                .find(|(path, _)| path == "demo/Cargo.toml")
                .expect("scaffold writes Cargo.toml")
                .1
        };
        // i64 keys run on SQLite since toasty 0.12: the manifest records the key, not a database.
        let i64_app = manifest(idkind::IdKind::I64);
        assert!(!i64_app.contains("\ndatabase ="), "{i64_app}");
        assert_eq!(idkind::manifest_database(&i64_app), Ok(None));
        assert_eq!(idkind::manifest_id(&i64_app), Ok(Some(idkind::IdKind::I64)));
        let uuid_app = manifest(idkind::IdKind::Uuid);
        assert!(!uuid_app.contains("\ndatabase ="), "{uuid_app}");
    }

    #[test]
    fn the_test_helper_is_written_on_demand_and_only_added_to() {
        let helper = |root: &Path| root.join(generators::TEST_HELPER_PATH);
        // An app without one gets the helper of its database.
        let sqlite = bare_app("helper-sqlite", "");
        ensure_test_helper(&sqlite, idkind::Database::Sqlite, "demo").unwrap();
        assert_eq!(
            fs::read_to_string(helper(&sqlite)).unwrap(),
            rustfmt_source(
                &sqlite,
                &generators::test_helper(idkind::Database::Sqlite, "demo")
            )
        );
        let pg = bare_app(
            "helper-pg",
            "[package.metadata.onrush]\ndatabase = \"postgres\"\n",
        );
        ensure_test_helper(&pg, idkind::Database::Postgres, "demo").unwrap();
        assert_eq!(
            fs::read_to_string(helper(&pg)).unwrap(),
            rustfmt_source(
                &pg,
                &generators::test_helper(idkind::Database::Postgres, "demo")
            )
        );
        // A complete helper is the app's own and stays byte for byte, whatever its `client()` does.
        let mine = "pub async fn test_config() {}\npub async fn pooled_test_config() {}\n\
                    pub async fn app() {}\npub async fn client() { /* login gate */ }\n\
                    pub async fn signed_in_client() { /* my sign-in */ }\n";
        fs::write(helper(&pg), mine).unwrap();
        ensure_test_helper(&pg, idkind::Database::Postgres, "demo").unwrap();
        assert_eq!(fs::read_to_string(helper(&pg)).unwrap(), mine);
        // A helper from before `signed_in_client` gets it, and `client()` stays the app's own.
        let older = "pub async fn test_config() {}\npub async fn pooled_test_config() {}\n\
                     pub async fn app() {}\npub async fn client() { /* login gate */ }\n";
        fs::write(helper(&pg), older).unwrap();
        ensure_test_helper(&pg, idkind::Database::Postgres, "demo").unwrap();
        let added = fs::read_to_string(helper(&pg)).unwrap();
        assert!(added.contains("/* login gate */"), "{added}");
        assert_eq!(added.matches("fn signed_in_client(").count(), 1, "{added}");
        assert!(
            added.contains(generators::SIGNED_IN_DEFAULT_MARKER),
            "{added}"
        );
        // An incomplete one gets the missing functions only, and a second run adds nothing.
        let partial = "use onrush::prelude::*;\npub async fn client() -> onrush_test::TestClient { todo!() }\n";
        fs::write(helper(&sqlite), partial).unwrap();
        ensure_test_helper(&sqlite, idkind::Database::Sqlite, "demo").unwrap();
        let grown = fs::read_to_string(helper(&sqlite)).unwrap();
        for name in ["test_config", "pooled_test_config", "app"] {
            assert_eq!(grown.matches(&format!("fn {name}(")).count(), 1, "{grown}");
        }
        assert_eq!(grown.matches("fn client(").count(), 1, "{grown}");
        assert!(grown.contains("demo::build_app"), "{grown}");
        ensure_test_helper(&sqlite, idkind::Database::Sqlite, "demo").unwrap();
        assert_eq!(fs::read_to_string(helper(&sqlite)).unwrap(), grown);
        // A generator run in that app finds the helper and writes the tests on it.
        fs::write(helper(&pg), mine).unwrap();
        cmd_gen_job_at(&["SendWelcome".to_string()], || Ok(pg.clone())).unwrap();
        let test = fs::read_to_string(pg.join("tests/send_welcome_job.rs")).unwrap();
        assert!(test.contains("mod common;") && test.contains("common::test_config().await"));
        assert_eq!(fs::read_to_string(helper(&pg)).unwrap(), mine);
        fs::remove_dir_all(&sqlite).ok();
        fs::remove_dir_all(&pg).ok();
    }

    /// A real scaffold (the files `rush new demo` writes) in a temp dir, as an app root.
    fn scaffolded(tag: &str) -> PathBuf {
        scaffolded_with(tag, idkind::IdKind::Uuid, idkind::Database::Sqlite)
    }

    fn scaffolded_with(tag: &str, id: idkind::IdKind, database: idkind::Database) -> PathBuf {
        let base = std::env::temp_dir().join(format!("rush-x4-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for (path, body) in generators::scaffold_app("demo", id, database) {
            let rel = path
                .strip_prefix("demo/")
                .expect("scaffold paths are under demo/");
            let dest = base.join(rel);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            // `rush new` writes through `write_files`, which formats Rust sources.
            let body = if path.ends_with(".rs") {
                rustfmt_source(&base, &body)
            } else {
                body
            };
            fs::write(dest, body).unwrap();
        }
        base
    }

    /// The scaffold with its `// rush:…` anchors removed: an app generated before X4.
    fn strip_anchors(root: &Path) {
        for file in ["src/lib.rs", "src/main.rs"] {
            let src = fs::read_to_string(root.join(file)).unwrap();
            let kept: Vec<&str> = src
                .lines()
                .filter(|l| !l.trim_start().starts_with("// rush:"))
                .collect();
            fs::write(root.join(file), kept.join("\n") + "\n").unwrap();
        }
    }

    /// Run every wiring generator once, in the order the CI lane does.
    fn generate_everything(root: &Path) {
        let s = String::from;
        let at = || Ok(root.to_path_buf());
        cmd_gen_resource_at(&[s("Post"), s("title:string"), s("cover:attachment")], at).unwrap();
        cmd_gen_resource_at(
            &[
                s("Comment"),
                s("--controller"),
                s("body:text"),
                s("post:references"),
            ],
            at,
        )
        .unwrap();
        gen_auth::cmd_gen_auth_at(&[], at).unwrap();
        cmd_gen_resource_at(
            &[
                s("Article"),
                s("--json"),
                s("title:string"),
                s("post:references"),
            ],
            at,
        )
        .unwrap();
        cmd_gen_job_at(&[s("SyncAccount")], at).unwrap();
        cmd_gen_job_at(&[s("SendDigest")], at).unwrap();
        cmd_gen_mcp_at(&[s("demo")], at).unwrap();
        cmd_gen_live_at(&[s("Ticker")], at).unwrap();
        cmd_gen_mailer_at(&[s("UserMailer")], at).unwrap();
        cmd_gen_tailwind_at(&[], at).unwrap();
    }

    #[test]
    fn actor_resource_tests_register_an_owner_once_auth_checks_sessions() {
        // H1: a primed `log_in` names no account. That passes until `gen auth` wires
        // `SessionRevocationVerifier`, which rejects it (401), so from then on the
        // generated tests register a real owner through the auth flow.
        let root = scaffolded("actor-owner");
        let s = String::from;
        let at = || Ok(root.to_path_buf());
        cmd_gen_resource_at(&[s("Memo"), s("title:string"), s("owner:uuid{actor}")], at).unwrap();
        let before = fs::read_to_string(root.join("tests/memos_crud.rs")).unwrap();
        assert!(
            before.contains("client.log_in(Uuid::from_u128(u128::from(n)));"),
            "{before}"
        );
        assert!(!before.contains("\"/register\""), "{before}");

        gen_auth::cmd_gen_auth_at(&[], at).unwrap();
        cmd_gen_resource_at(
            &[s("Note"), s("title:string"), s("user:references{actor}")],
            at,
        )
        .unwrap();
        let after = fs::read_to_string(root.join("tests/notes_crud.rs")).unwrap();
        assert!(after.contains(".log_in_new("), "{after}");
        assert!(
            !after.contains("/register") && !after.contains("client.log_in("),
            "{after}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn gen_auth_names_the_crud_tests_that_still_sign_in_with_a_primed_session() {
        let root = scaffolded("primed-note");
        let s = String::from;
        let at = || Ok(root.to_path_buf());
        assert_eq!(gen_auth::primed_sign_in_note(&root), None);
        cmd_gen_resource_at(&[s("Memo"), s("title:string"), s("owner:uuid{actor}")], at).unwrap();
        cmd_gen_resource_at(&[s("Tag"), s("name:string")], at).unwrap();
        // `--json` actor tests sign in the same primed way, and the JSON edge checks the
        // session against an account just the same once the verifier is wired.
        cmd_gen_resource_at(
            &[
                s("--json"),
                s("Pad"),
                s("title:string"),
                s("owner:uuid{actor}"),
            ],
            at,
        )
        .unwrap();
        let note = gen_auth::primed_sign_in_note(&root).expect("a note");
        // The recipe is the helper that `gen resource` writes for an app with accounts.
        let recipe = gen_auth::primed_sign_in_recipe("demo", "user", "User");
        let registered = generators::generate_resource_with_sign_in(
            "Memo",
            &generators::parse_fields(&[s("title:string"), s("owner:uuid{actor}")]).unwrap(),
            "demo",
            idkind::IdKind::Uuid,
            generators::OwnerSignIn::Registered,
        );
        let registered = &registered
            .iter()
            .find(|(p, _)| p == "tests/memos_crud.rs")
            .unwrap()
            .1;
        for line in recipe
            .lines()
            .skip_while(|l| !l.contains("async fn sign_in"))
            .take_while(|l| !l.trim().is_empty())
        {
            assert!(registered.contains(line.trim()), "{line}\n{registered}");
        }
        assert!(note.contains("tests/memos_crud.rs"), "{note}");
        assert!(note.contains("tests/pads_api.rs"), "{note}");
        assert!(!note.contains("tags_crud"), "{note}");
        assert!(note.contains("log_in_new"), "{note}");
        // Once the test registers an owner there is nothing left to name.
        let path = root.join("tests/memos_crud.rs");
        let fixed = fs::read_to_string(&path)
            .unwrap()
            .replace("client.log_in(", "client.registered(");
        fs::write(&path, fixed).unwrap();
        fs::remove_file(root.join("tests/pads_api.rs")).unwrap();
        assert_eq!(gen_auth::primed_sign_in_note(&root), None);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_auth_router_still_has_what_the_generated_register_tests_use() {
        // The generated auth tests post these exact names to these exact routes. The router
        // of the library serves them now; the controller keeps the `/dashboard` page.
        let src = gen_auth::auth_controller_source("User", "my_app", idkind::IdKind::Uuid);
        assert!(src.contains(".route(\"/dashboard\", get(Self::dashboard))"));
        let router = include_str!("../../onrush-auth/src/router.rs");
        assert!(router.contains("\"/register\""));
        assert!(router.contains("Field::password(\"password\")"));
        assert!(router.contains("after_login: \"/dashboard\".into()"));
    }

    #[test]
    fn the_scaffold_carries_each_anchor_exactly_once() {
        let root = scaffolded("anchors");
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        for anchor in [
            "routes",
            "schema",
            "manage",
            "live",
            "browser",
            "router",
            "functions",
        ] {
            let line = format!("// rush:{anchor}");
            assert_eq!(
                lib.lines().filter(|l| l.trim() == line).count(),
                1,
                "src/lib.rs needs exactly one {line}"
            );
        }
        assert_eq!(
            main.lines()
                .filter(|l| l.trim() == "// rush:services")
                .count(),
            1
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn generators_wire_the_app_at_the_anchors_and_a_second_pass_adds_nothing() {
        let root = scaffolded("wired");
        generate_everything(&root);
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        for needle in [
            "resources \"/posts\" => crate::controllers::post_controller::PostsController;",
            "post \"/posts/{id}/cover\" => crate::controllers::post_controller::upload_cover;",
            "resources \"/comments\" => crate::controllers::comment_controller::CommentsController;",
            "declare \"/register\"",
            "app.manage(onrush::auth::SessionRevocationVerifier::<\n        crate::resources::user::User,\n    >::shared());",
            "onrush::auth::login_page::<crate::resources::user::User>()",
            ".actor_model::<crate::resources::user::User>()",
            "let browser =\n        browser.merge(crate::controllers::user_auth_controller::UserAuthController::routes());",
            "SharedStorage",
            ".resource::<crate::resources::article::Article>(\"/api/articles\")",
            "onrush::jobs::sync_schema(&repo).await?;",
            "router = router.merge(PolicyRouter::independently_authenticated(\n        crate::mcp::routes(),\n    ));",
            "let live = live.register::<crate::live::ticker::Ticker>(\"ticker\");",
            "let app = app.manage(mailer);",
            "stylesheet_href(\"/static/app.css\")",
        ] {
            assert!(lib.contains(needle), "src/lib.rs lacks {needle:?}:\n{lib}");
        }
        assert!(lib.lines().any(|l| l.trim() == "pub mod mcp;"));
        // Both jobs on ONE runner, built in ONE function of src/lib.rs. `main` calls it and
        // hands the runner to `serve` as a service; it names no job.
        assert_eq!(lib.matches("JobRunner::new(").count(), 1, "{lib}");
        assert_eq!(lib.matches("pub fn job_runner(").count(), 1, "{lib}");
        assert!(lib.contains("runner.register::<crate::jobs::sync_account::SyncAccount>()"));
        assert!(lib.contains("runner.register::<crate::jobs::send_digest::SendDigest>()"));
        assert!(main.contains("let runner = demo::job_runner(&app);"));
        assert!(main.contains("let app = app.service(runner);"));
        assert!(
            !main.contains("JobRunner") && !main.contains("register::<"),
            "{main}"
        );
        // The JSON group merges UNDER the browser router, which keeps the 404 fallback.
        assert!(lib.contains(".merge(router);"), "{lib}");
        // The anchors survive for the next generator.
        assert!(lib.contains("// rush:routes") && main.contains("// rush:services"));

        // Idempotence: every edit now reads as present, and applying them changes nothing.
        let again = [
            wiring::resource_edits("post", "PostsController", "posts", &["cover"], &[]),
            wiring::resource_edits(
                "comment",
                "CommentsController",
                "comments",
                &[],
                &["posts".into()],
            ),
            wiring::json_resource_edits("article", "Article", "articles"),
            wiring::auth_edits("user", "User", "UserAuthController"),
            wiring::job_edits("demo", "sync_account", "SyncAccount"),
            wiring::job_edits("demo", "send_digest", "SendDigest"),
            wiring::mcp_edits(),
            wiring::live_edits("ticker", "Ticker"),
            wiring::mailer_edits(),
            wiring::tailwind_edits(),
        ];
        for edits in again {
            let report = wiring::run(&root, edits, true).unwrap();
            assert!(
                report
                    .outcomes
                    .iter()
                    .all(|o| *o == wiring::Outcome::Present),
                "{:?}",
                report.outcomes
            );
        }
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), lib);
        assert_eq!(fs::read_to_string(root.join("src/main.rs")).unwrap(), main);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn without_the_anchors_generators_still_generate_and_leave_the_wiring_files_alone() {
        let root = scaffolded("old");
        strip_anchors(&root);
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        let s = String::from;
        let at = || Ok(root.clone());
        cmd_gen_resource_at(&[s("Post"), s("title:string")], at).unwrap();
        cmd_gen_job_at(&[s("SyncAccount")], at).unwrap();
        cmd_gen_live_at(&[s("Ticker")], at).unwrap();
        cmd_gen_mailer_at(&[s("UserMailer")], at).unwrap();
        cmd_gen_tailwind_at(&[], at).unwrap();
        // Files were written …
        assert!(root.join("src/resources/post.rs").exists());
        assert!(root.join("src/jobs/sync_account.rs").exists());
        // … but with no anchor nothing was inserted (the recipe is printed instead).
        let report = wiring::run(
            &root,
            wiring::resource_edits("post", "PostsController", "posts", &[], &[]),
            false,
        )
        .unwrap();
        assert_eq!(report.outcomes, vec![wiring::Outcome::MissingAnchor]);
        assert!(!report.wired("routes"));
        // The module declarations are not wiring edits (they never needed an anchor);
        // everything else in lib.rs is byte-for-byte what it was.
        let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let without_mods: String = after
            .lines()
            .filter(|l| {
                !matches!(
                    l.trim(),
                    "pub mod mailers;" | "pub mod live;" | "pub mod jobs;"
                )
            })
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(without_mods, lib);
        assert_eq!(fs::read_to_string(root.join("src/main.rs")).unwrap(), main);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_commented_scaffold_mailer_line_is_not_wiring_and_the_recipe_stays() {
        // Fresh scaffold: the commented dev-mailbox line must not read as "present".
        let root = scaffolded("mailer-comment");
        let report = wiring::run(&root, wiring::mailer_edits(), false).unwrap();
        assert_eq!(report.outcomes, vec![wiring::Outcome::Applied]);
        // An app without the anchor: still MissingAnchor, so the recipe is printed.
        strip_anchors(&root);
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("Mailer::new("),
            "the comment is in the scaffold"
        );
        let report = wiring::run(&root, wiring::mailer_edits(), true).unwrap();
        assert_eq!(report.outcomes, vec![wiring::Outcome::MissingAnchor]);
        assert!(!report.wired("manage"));
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), lib);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_refused_run_leaves_the_wiring_files_untouched() {
        let root = scaffolded("refused");
        let s = String::from;
        let at = || Ok(root.clone());
        cmd_gen_resource_at(&[s("Post"), s("title:string")], at).unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        // The model file exists, so the overwrite pre-flight refuses a second run (here: the
        // same resource again, wiring removed).
        let stripped = lib.replace(
            "    resources \"/posts\" => derived crate::resources::post::Post;\n",
            "",
        );
        assert_ne!(stripped, lib);
        fs::write(root.join("src/lib.rs"), &stripped).unwrap();
        let err = cmd_gen_resource_at(&[s("Post"), s("title:string")], at).unwrap_err();
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            stripped
        );
        assert_eq!(fs::read_to_string(root.join("src/main.rs")).unwrap(), main);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_generation_wires_the_child_into_the_parents_block() {
        let root = scaffolded("nested");
        let s = String::from;
        let at = || Ok(root.clone());
        cmd_gen_resource_at(&[s("Post"), s("title:string")], at).unwrap();
        cmd_gen_resource_at(
            &[
                s("Comment"),
                s("body:text"),
                s("post:references"),
                s("--nested"),
            ],
            at,
        )
        .unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        // Under a derived parent (the default), the child is derived inside its block.
        assert!(
            lib.contains(
                "    resources \"/posts\" => derived crate::resources::post::Post {\n        resources \"/comments\" => derived crate::resources::comment::Comment;\n    }\n"
            ),
            "{lib}"
        );
        // Not also wired flat, and no parent `declare` (the parent is a `resources` statement).
        assert_eq!(lib.matches("\"/comments\"").count(), 1, "{lib}");
        assert!(!lib.contains("declare \"/posts"), "{lib}");
        // The model's foreign key is the parent column, stamped from the URL, not a form field.
        let model = fs::read_to_string(root.join("src/resources/comment.rs")).unwrap();
        assert!(
            model.contains("#[index]\n    #[rush(parent)]\n    pub post_id: Uuid"),
            "{model}"
        );
        // No controller, no templates: the framework's pages.
        assert!(!root.join("src/controllers/comment_controller.rs").exists());
        assert!(!root.join("templates/comments_index.html").exists());
        let tests = fs::read_to_string(root.join("tests/comments_crud.rs")).unwrap();
        assert!(tests.contains("derived crate::resources::comment::Comment"));
        assert!(tests.contains("href=\\\"{show}\\\""), "{tests}");
        // The derived index links a row under the requested parent's URL, so "not listed under
        // another parent" must look for the record's id under the other parent's URL: a check for `a`'s link cannot fail.
        assert!(
            !tests.contains("!other.text().contains(&format!(\"href="),
            "{tests}"
        );
        // rustfmt may wrap the call, so compare without whitespace.
        let squeezed: String = tests.split_whitespace().collect();
        let needle: String = ".contains(&format!(\"{}/{}\", base(&b), show.rsplit('/').next().expect(\"a show path ends in the id\")))"
            .split_whitespace()
            .collect();
        assert_eq!(squeezed.matches(&needle).count(), 2, "{tests}");
        // A second run of the wiring adds nothing.
        let edits =
            wiring::nested_derived_resource_edits("comment", "Comment", "comments", "posts", None);
        let report = wiring::run(&root, edits, true).unwrap();
        assert_eq!(report.outcomes, vec![wiring::Outcome::Present]);
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), lib);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_controller_flag_keeps_the_controller_form() {
        let root = scaffolded("nested-controller");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        gen_at(
            &root,
            &[
                "Comment",
                "--nested",
                "--controller",
                "body:text",
                "post:references",
            ],
        )
        .unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains(
                "    resources \"/posts\" => derived crate::resources::post::Post {\n        resources \"/comments\" => crate::controllers::comment_controller::CommentsController;\n    }\n"
            ),
            "{lib}"
        );
        let model = fs::read_to_string(root.join("src/resources/comment.rs")).unwrap();
        assert!(
            model.contains("#[rush(readonly)]\n    pub post_id"),
            "{model}"
        );
        let controller =
            fs::read_to_string(root.join("src/controllers/comment_controller.rs")).unwrap();
        assert!(controller.contains("conn.parent()") && controller.contains("child_record"));
        // `--eject` has nothing derived to copy for it.
        let err = gen_at(
            &root,
            &[
                "Reply",
                "--nested",
                "--controller",
                "--eject",
                "post:references",
            ],
        )
        .unwrap_err();
        assert!(err.contains("do not combine"), "{err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_derived_names_the_placeholder_by_the_parents_mount() {
        let root = scaffolded("nested-param");
        // A controller parent with an irregular plural needs `as person_id`; a derived one
        // names the placeholder after its type and must not get one.
        gen_at(&root, &["Person", "--controller", "name:string"]).unwrap();
        gen_at(
            &root,
            &["Kid", "--nested", "name:string", "person:references"],
        )
        .unwrap();
        gen_at(&root, &["Cat", "name:string"]).unwrap();
        gen_at(
            &root,
            &["Kitten", "--nested", "name:string", "cat:references"],
        )
        .unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("PeopleController as person_id {\n        resources \"/kids\" => derived crate::resources::kid::Kid;"),
            "{lib}"
        );
        assert!(
            lib.contains("derived crate::resources::cat::Cat {\n        resources \"/kittens\" => derived crate::resources::kitten::Kitten;"),
            "{lib}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_with_a_second_reference_gets_a_controller_with_a_note() {
        let root = scaffolded("nested-owner");
        stub_user_resource(&root);
        gen_at(&root, &["Post", "title:string"]).unwrap();
        let out = gen_at(
            &root,
            &[
                "Comment",
                "--nested",
                "body:text",
                "post:references",
                "user:references{actor}",
            ],
        )
        .unwrap();
        assert!(out.contains("note: generating a controller"), "{out}");
        assert!(root.join("src/controllers/comment_controller.rs").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_derived_recipe_names_no_handlers() {
        // A one-line `{ actions …; }` block is not a shape the wiring edits: the lines are
        // printed, and a derived child has no handlers that would read `conn.parent()`.
        let root = scaffolded("nested-recipe");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        let lib = root.join("src/lib.rs");
        let src = fs::read_to_string(&lib).unwrap().replace(
            "resources \"/posts\" => derived crate::resources::post::Post;",
            "resources \"/posts\" => derived crate::resources::post::Post { actions publish; }",
        );
        fs::write(&lib, src).unwrap();
        let out = gen_at(
            &root,
            &["Comment", "--nested", "body:text", "post:references"],
        )
        .unwrap();
        assert!(
            out.contains("resources \"/comments\" => derived crate::resources::comment::Comment;"),
            "{out}"
        );
        assert!(
            out.contains("the derived pages load and check the parent"),
            "{out}"
        );
        assert!(!out.contains("conn.parent()"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_eject_writes_the_templates_under_the_childs_own_name() {
        let root = scaffolded("nested-eject");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        gen_at(
            &root,
            &[
                "Comment",
                "--nested",
                "--eject",
                "body:text",
                "post:references",
            ],
        )
        .unwrap();
        for page in ["index", "show", "form"] {
            assert!(
                root.join(format!("templates/comments_{page}.html"))
                    .exists()
            );
        }
        assert!(!root.join("src/controllers/comment_controller.rs").exists());
        // `rush eject` after the fact: a nested child is found inside its parent's block.
        gen_at(
            &root,
            &["Reply", "--nested", "body:text", "post:references"],
        )
        .unwrap();
        let out = eject_at(&root, &["Reply"]).unwrap();
        assert!(out.contains("templates/replies_index.html"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nested_generation_refuses_what_it_cannot_serve_and_writes_nothing() {
        let root = scaffolded("nested-refuse");
        let s = String::from;
        let at = || Ok(root.clone());
        let before = tree_contents(&root);
        // No parent to nest under.
        let err =
            cmd_gen_resource_at(&[s("Comment"), s("body:text"), s("--nested")], at).unwrap_err();
        assert!(err.contains("needs a `references` field"), "{err}");
        // The JSON API has no nested mount (yet).
        let err = cmd_gen_resource_at(
            &[
                s("Comment"),
                s("post:references"),
                s("--nested"),
                s("--json"),
            ],
            at,
        )
        .unwrap_err();
        assert!(err.contains("do not combine"), "{err}");
        // Two parents are ambiguous.
        let err = cmd_gen_resource_at(
            &[
                s("Comment"),
                s("post:references"),
                s("author:references"),
                s("--nested"),
            ],
            at,
        )
        .unwrap_err();
        assert!(err.contains("exactly one parent"), "{err}");
        assert_eq!(tree_contents(&root), before, "a refused run writes nothing");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_nested_child_of_an_unrouted_parent_prints_a_recipe_instead_of_guessing() {
        let root = scaffolded("nested-unrouted");
        let s = String::from;
        let at = || Ok(root.clone());
        let (result, out) = quiet::capture(|| {
            cmd_gen_resource_at(
                &[
                    s("Comment"),
                    s("body:text"),
                    s("post:references"),
                    s("--nested"),
                ],
                at,
            )
        });
        result.unwrap();
        // The parent has no `resources` statement to nest into: the routes block is left alone
        // (the recipe is printed), and the child is not mounted flat as a fallback.
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(!lib.contains("\"/comments\""), "{lib}");
        // The parent file is absent too: the output names the order to run.
        assert!(out.contains("Post does not exist yet"), "{out}");
        assert!(out.contains("1. run `rush gen resource Post"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    /// The parent exists (generated first) but the child came before its block was nested:
    /// no "does not exist" step, only the nest recipe.
    #[test]
    fn a_nested_child_after_its_parent_gets_no_order_step() {
        let root = scaffolded("nested-ordered");
        let s = String::from;
        let at = || Ok(root.clone());
        cmd_gen_resource_at(&[s("Post"), s("title:string")], at).unwrap();
        let (result, out) = quiet::capture(|| {
            cmd_gen_resource_at(
                &[
                    s("Comment"),
                    s("body:text"),
                    s("post:references"),
                    s("--nested"),
                ],
                at,
            )
        });
        result.unwrap();
        assert!(!out.contains("does not exist yet"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_route_wired_by_hand_is_not_added_a_second_time() {
        let root = scaffolded("hand");
        let lib = fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .replace(
                "    // rush:routes\n",
                "    resources \"/posts\" => PostsController;\n    // rush:routes\n",
            );
        fs::write(root.join("src/lib.rs"), &lib).unwrap();
        cmd_gen_resource_at(
            &[String::from("Post"), String::from("title:string")],
            || Ok(root.clone()),
        )
        .unwrap();
        let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert_eq!(after.matches("resources \"/posts\"").count(), 1, "{after}");
        assert_eq!(after, lib, "nothing else to wire for a plain resource");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_value_managed_through_a_helper_call_is_not_replaced_by_a_second_generator_run() {
        let s = String::from;
        // Mailer: the first `gen mailer` wires, the owner swaps the block for a helper
        // call that names no Mailer type, then a second `gen mailer` must not insert.
        let root = scaffolded("helper-mailer");
        let at = || Ok(root.clone());
        cmd_gen_mailer_at(&[s("UserMailer")], at).unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let start = lib.find("let mailer = ").unwrap();
        let end = lib.find("let app = app.manage(mailer);").unwrap()
            + "let app = app.manage(mailer);".len();
        let hand = format!(
            "{}let app = app.manage(crate::mail::transport()?);{}",
            &lib[..start],
            &lib[end..]
        );
        fs::write(root.join("src/lib.rs"), &hand).unwrap();
        cmd_gen_mailer_at(&[s("AdminMailer")], at).unwrap();
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), hand);
        fs::remove_dir_all(&root).ok();

        // Storage: same shape for the second attachment resource.
        let root = scaffolded("helper-storage");
        let at = || Ok(root.clone());
        cmd_gen_resource_at(&[s("Post"), s("title:string"), s("cover:attachment")], at).unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let start = lib.find("let storage = ").unwrap();
        let tail = "let app = app.manage::<SharedStorage>(std::sync::Arc::new(storage));";
        let end = lib.find(tail).unwrap() + tail.len();
        let hand = format!(
            "{}let app = app.manage(crate::uploads::backend()?);{}",
            &lib[..start],
            &lib[end..]
        );
        fs::write(root.join("src/lib.rs"), &hand).unwrap();
        cmd_gen_resource_at(&[s("Avatar"), s("title:string"), s("image:attachment")], at).unwrap();
        let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(!after.contains("LocalStorage::"), "{after}");
        assert_eq!(
            after.matches(".manage(").count(),
            hand.matches(".manage(").count()
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn typed_form_writes_a_module_fragment_and_test_once() {
        let root = scaffolded("typedform");
        let args = [
            "OrderForm",
            "title:string",
            "day:date",
            "amount:decimal?[]",
            "--locale",
            "pl-PL",
        ]
        .map(String::from);
        let at = || Ok(root.clone());
        gen_form::generate(&args, at).unwrap();
        for (path, expected) in [
            ("src/lib.rs", "pub mod forms;"),
            ("src/forms/mod.rs", "pub mod order_form;"),
            ("src/forms/order_form.rs", "Vec<Option<Decimal>>"),
            ("templates/forms/order_form.html", "{{ csrf_field() }}"),
            ("tests/order_form.rs", "parse_form::<OrderForm>"),
        ] {
            assert!(
                fs::read_to_string(root.join(path))
                    .unwrap()
                    .contains(expected),
                "{path}"
            );
        }
        let before = tree_contents(&root);
        assert!(gen_form::generate(&args, at).is_err());
        assert_eq!(tree_contents(&root), before);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dry_run_writes_nothing_for_every_generator() {
        let root = scaffolded("dry");
        let before = tree_contents(&root);
        let s = String::from;
        let at = || Ok(root.clone());
        gen_form::generate(&[s("OrderForm"), s("price:decimal"), s("--dry-run")], at).unwrap();
        cmd_gen_resource_at(&[s("Post"), s("--dry-run"), s("title:string")], at).unwrap();
        cmd_gen_resource_at(&[s("Post"), s("--json"), s("--dry-run")], at).unwrap();
        gen_auth::cmd_gen_auth_at(&[s("--dry-run")], at).unwrap();
        cmd_gen_job_at(&[s("SyncAccount"), s("--dry-run")], at).unwrap();
        cmd_gen_mcp_at(&[s("--dry-run")], at).unwrap();
        cmd_gen_live_at(&[s("Ticker"), s("--dry-run")], at).unwrap();
        cmd_gen_mailer_at(&[s("UserMailer"), s("--dry-run")], at).unwrap();
        cmd_gen_tailwind_at(&[s("--dry-run")], at).unwrap();
        cmd_gen_migration_at(&[s("add_index"), s("--dry-run")], at).unwrap();
        assert_eq!(tree_contents(&root), before);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_dry_run_of_a_job_lists_the_table_the_runner_and_the_registration() {
        let root = scaffolded("dryjob");
        let (result, json) = quiet::capture(|| {
            cmd_gen_job_at(
                &[String::from("SyncAccount"), String::from("--dry-run")],
                || Ok(root.clone()),
            )
        });
        result.unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        // The registration targets the `rush:jobs` anchor the `job_runner` edit creates, so a
        // dry run must plan every edit, not report the registration as a missing anchor.
        let edits = v["edits"].as_array().unwrap();
        assert_eq!(edits.len(), 5, "{json}");
        assert!(edits.iter().all(|e| e["status"] == "insert"), "{json}");
        assert_eq!(edits[1]["anchor"], "rush:functions");
        assert_eq!(edits[2]["anchor"], "rush:jobs");
        assert_eq!(edits[3]["anchor"], "rush:services");
        // The seed binary creates the same extra tables as `build_app`.
        assert_eq!(edits[4]["file"], "src/bin/seed.rs", "{json}");
        assert_eq!(edits[4]["anchor"], "rush:schema");
        fs::remove_dir_all(&root).ok();
    }

    /// The generators of the CI journey, as `(generator, args)`.
    fn journey() -> Vec<(&'static str, Vec<String>)> {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        vec![
            (
                "resource",
                v(&["Post", "title:string", "body:text", "cover:attachment"]),
            ),
            ("resource", v(&["Comment", "body:text", "post:references"])),
            ("auth", v(&[])),
            (
                "resource",
                v(&[
                    "Note",
                    "title:string",
                    "user:references{actor}",
                    "cover:attachment",
                ]),
            ),
            (
                "resource",
                v(&["Article", "--json", "title:string", "post:references"]),
            ),
            ("job", v(&["SyncAccount"])),
            ("job", v(&["SendDigest"])),
            ("mcp", v(&["demo"])),
            ("live", v(&["Ticker"])),
            ("mailer", v(&["UserMailer"])),
            ("tailwind", v(&[])),
        ]
    }

    fn run_generator(kind: &str, args: &[String], root: &Path) -> Result<(), String> {
        let at = || Ok(root.to_path_buf());
        match kind {
            "resource" => cmd_gen_resource_at(args, at),
            "eject" => cmd_eject_at(args, at),
            "auth" => gen_auth::cmd_gen_auth_at(args, at),
            "job" => cmd_gen_job_at(args, at),
            "mcp" => cmd_gen_mcp_at(args, at),
            "live" => cmd_gen_live_at(args, at),
            "mailer" => cmd_gen_mailer_at(args, at),
            "tailwind" => cmd_gen_tailwind_at(args, at),
            "migration" => cmd_gen_migration_at(args, at),
            other => panic!("unknown generator {other}"),
        }
    }

    fn snapshot(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        app_files(root)
            .unwrap()
            .into_iter()
            .map(|p| {
                let bytes = fs::read(root.join(&p)).unwrap();
                (p, bytes)
            })
            .collect()
    }

    /// Every generator's `--dry-run` report names exactly the paths its real run then
    /// creates or modifies, each with the right kind (Cargo.toml, mod roots and the
    /// PostgreSQL test helper included) — and the dry run itself writes nothing.
    fn dry_run_matches_the_real_run(root: &Path) {
        let mut seen_manifest = false;
        seen_manifest |= check_journey(root, journey());
        assert!(seen_manifest, "some generator changed Cargo.toml");
    }

    /// Run each step dry, then for real, and compare; whether any step changed Cargo.toml.
    fn check_journey(root: &Path, steps: Vec<(&'static str, Vec<String>)>) -> bool {
        let mut seen_manifest = false;
        for (kind, args) in steps {
            let before = snapshot(root);
            let mut dry_args = args.clone();
            dry_args.push("--dry-run".into());
            let (result, json) = quiet::capture(|| run_generator(kind, &dry_args, root));
            result.unwrap_or_else(|e| panic!("{kind} {args:?} dry run: {e}"));
            assert_eq!(snapshot(root), before, "{kind} {args:?}: a dry run wrote");
            let report: serde_json::Value = serde_json::from_str(&json)
                .unwrap_or_else(|e| panic!("{kind} {args:?}: not JSON ({e}): {json}"));
            let mut reported: Vec<(String, String)> = report["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    (
                        f["path"].as_str().unwrap().to_string(),
                        f["kind"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            reported.sort();

            run_generator(kind, &args, root).unwrap_or_else(|e| panic!("{kind} {args:?}: {e}"));
            let after = snapshot(root);
            let mut real: Vec<(String, String)> = after
                .iter()
                .filter_map(|(path, bytes)| match before.get(path) {
                    None => Some((path.clone(), "create".to_string())),
                    Some(old) if old != bytes => Some((path.clone(), "modify".to_string())),
                    Some(_) => None,
                })
                .collect();
            real.sort();
            assert_eq!(
                reported, real,
                "{kind} {args:?}: report differs from the run"
            );
            seen_manifest |= real.iter().any(|(p, _)| p == "Cargo.toml");
            // Every wiring edit the report plans is an insert the run made (none missing).
            for e in report["edits"].as_array().unwrap() {
                assert_ne!(e["status"], "missing-anchor", "{kind} {args:?}: {e}");
                assert_ne!(e["status"], "conflict", "{kind} {args:?}: {e}");
            }
        }
        seen_manifest
    }

    #[test]
    fn dry_run_reports_every_touched_path_for_derived_pages_and_eject() {
        let root = scaffolded("dry-derived");
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        check_journey(
            &root,
            vec![
                ("resource", v(&["Topic", "name:string"])),
                ("resource", v(&["Gadget", "--eject", "name:string"])),
                ("resource", v(&["Widget", "--controller", "name:string"])),
                (
                    "resource",
                    v(&["Tag", "--nested", "label:string", "topic:references"]),
                ),
                ("eject", v(&["Topic"])),
                ("eject", v(&["Gadget", "--pages"])),
            ],
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dry_run_reports_every_touched_path_in_a_uuid_sqlite_app() {
        let root = scaffolded("dry-uuid");
        dry_run_matches_the_real_run(&root);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dry_run_reports_every_touched_path_in_an_i64_postgres_app() {
        let root = scaffolded_with("dry-i64", idkind::IdKind::I64, idkind::Database::Postgres);
        // An older PostgreSQL app has no test helper yet: the first generator creates
        // tests/common/mod.rs, and the report must say so.
        fs::remove_file(root.join(generators::TEST_HELPER_PATH)).unwrap();
        let (result, json) = quiet::capture(|| {
            cmd_gen_job_at(&[String::from("Probe"), String::from("--dry-run")], || {
                Ok(root.clone())
            })
        });
        result.unwrap();
        let report: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            report["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| { f["path"] == generators::TEST_HELPER_PATH && f["kind"] == "create" }),
            "{json}"
        );
        dry_run_matches_the_real_run(&root);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dry_run_reports_the_anchor_and_the_inserted_text() {
        let root = scaffolded("dry-edits");
        let (result, json) = quiet::capture(|| {
            cmd_gen_resource_at(
                &["Post", "title:string", "--dry-run"].map(String::from),
                || Ok(root.clone()),
            )
        });
        result.unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["generator"], "resource");
        let edit = &v["edits"][0];
        assert_eq!(edit["file"], "src/lib.rs");
        assert_eq!(edit["anchor"], "rush:routes");
        assert_eq!(edit["status"], "insert");
        assert_eq!(
            edit["lines"][0],
            "resources \"/posts\" => derived crate::resources::post::Post;"
        );
        fs::remove_dir_all(&root).ok();
    }

    // --- derived pages: the default of `gen resource`, `--controller`, `--eject`, `rush eject` ---

    fn gen_at(root: &Path, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (result, out) =
            quiet::capture(|| cmd_gen_resource_at(&args, || Ok(root.to_path_buf())));
        result.map(|()| out)
    }

    #[test]
    fn generator_indexes_preserve_validation_and_cover_reference_prefixes() {
        let root = scaffolded("index-resource");
        gen_at(&root, &["Venue", "name:string"]).unwrap();
        gen_at(
            &root,
            &[
                "Report",
                "venue:references",
                "status:string{index}",
                "day:int",
                "--index",
                "venue_id, status",
                "--index=day,venue_id",
            ],
        )
        .unwrap();
        let model = fs::read_to_string(root.join("src/resources/report.rs")).unwrap();
        assert!(
            model
                .contains("#[index(venue_id, status)]\n#[index(day, venue_id)]\npub struct Report"),
            "{model}"
        );
        assert!(
            model.contains("#[index]\n    #[rush(required)]\n    pub status: String"),
            "{model}"
        );
        assert_eq!(model.matches("#[index]").count(), 1);
        gen_at(&root, &["Entry", "--model-only", "label:string?{index}"]).unwrap();
        let model = fs::read_to_string(root.join("src/resources/entry.rs")).unwrap();
        assert!(
            model.contains("#[index]\n    pub label: Option<String>"),
            "{model}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_or_redundant_indexes_fail_before_writing() {
        let root = scaffolded("invalid-index");
        for args in [
            vec!["a:int", "--index"],
            vec!["a:int", "--index", "a,missing"],
            vec!["a:int", "--index", "a,"],
            vec!["a:int", "--index", "a,a"],
            vec!["a:int{index}", "--index", "a"],
            vec!["a:int{unique,index}"],
            vec!["a:int{index}", "b:int", "--index", "a,b"],
            vec!["a:int", "b:int{unique(scope=a)}", "--index", "a,b"],
        ] {
            let args = [&["Report"][..], &args].concat();
            let err = gen_at(&root, &args).unwrap_err();
            assert!(err.contains("index"), "{args:?}: {err}");
            assert!(!root.join("src/resources/report.rs").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// A hand-placed user model, so an `{actor}` reference has a target.
    fn stub_user_resource(root: &Path) {
        fs::write(
            root.join("src/resources/user.rs"),
            "use onrush::prelude::*;\n#[onrush::resource]\npub struct User {\n    #[key]\n    #[auto]\n    pub id: Uuid,\n}\n",
        )
        .unwrap();
    }

    fn eject_at(root: &Path, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (result, out) = quiet::capture(|| cmd_eject_at(&args, || Ok(root.to_path_buf())));
        result.map(|()| out)
    }

    #[test]
    fn join_wires_both_resources_without_publishing_link_crud() {
        let root = scaffolded("join");
        let read =
            |file: &str| fs::read_to_string(root.join(format!("src/resources/{file}.rs"))).unwrap();
        gen_at(&root, &["Post", "title:string"]).unwrap();
        let args = [
            "PostTag",
            "post:references",
            "tag:references",
            "--join",
            "--editable",
        ];
        assert!(gen_at(&root, &args).is_err());
        gen_at(&root, &["Tag", "name:string", "--id", "i64"]).unwrap();
        let before = read("post");
        assert!(
            gen_at(
                &root,
                &["PostTag", "post:references?", "tag:references", "--join"]
            )
            .is_err()
        );
        let mut dry = args.to_vec();
        dry.push("--dry-run");
        gen_at(&root, &dry).unwrap();
        assert_eq!(before, read("post"));
        assert!(!root.join("src/resources/post_tag.rs").exists());
        gen_at(&root, &args).unwrap();
        let join = read("post_tag");
        assert!(join.contains("#[unique(post_id, tag_id)]"));
        assert!(join.contains("pub post_id: Uuid") && join.contains("pub tag_id: i64"));
        assert!(read("post").contains("PostTag, editable)"));
        assert!(read("tag").contains("pub posts: ManyToMany"));
        assert!(
            !fs::read_to_string(root.join("src/lib.rs"))
                .unwrap()
                .contains("post_tag")
        );
        assert!(gen_at(&root, &args).is_err());
        assert_eq!(join, read("post_tag"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_resource_is_derived_by_default_with_no_controller_or_templates() {
        let root = scaffolded("derived-default");
        gen_at(&root, &["Post", "title:string", "body:text"]).unwrap();
        assert!(root.join("src/resources/post.rs").exists());
        assert!(root.join("tests/posts_crud.rs").exists());
        assert!(!root.join("src/controllers/post_controller.rs").exists());
        assert!(!root.join("templates/posts_index.html").exists());
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("    resources \"/posts\" => derived crate::resources::post::Post;\n"),
            "{lib}"
        );
        // Only the resources root is registered: there is no controller module.
        let controllers = fs::read_to_string(root.join("src/controllers/mod.rs")).unwrap();
        assert!(!controllers.contains("post"), "{controllers}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn controller_writes_exactly_the_older_shape() {
        let root = scaffolded("controller-flag");
        gen_at(
            &root,
            &["Post", "--controller", "title:string", "body:text"],
        )
        .unwrap();
        let fields =
            generators::parse_fields(&["title:string".into(), "body:text".into()]).unwrap();
        let expected = generators::for_database(
            generators::generate_resource("Post", &fields, "demo", idkind::IdKind::Uuid),
            idkind::IdKind::Uuid,
            idkind::Database::Sqlite,
        );
        assert!(
            expected
                .iter()
                .any(|(p, _)| p == "src/controllers/post_controller.rs")
        );
        for (path, body) in &expected {
            assert_eq!(
                &fs::read_to_string(root.join(path)).unwrap(),
                &rustfmt_source(&root, body),
                "{path}"
            );
        }
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains(
                "resources \"/posts\" => crate::controllers::post_controller::PostsController;"
            ),
            "{lib}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn what_only_a_controller_wires_falls_back_to_one_and_says_why() {
        let root = scaffolded("derived-fallback");
        let out = gen_at(&root, &["Post", "title:string", "cover:attachment"]).unwrap();
        assert!(
            out.contains("note: generating a controller for Post"),
            "{out}"
        );
        assert!(out.contains("attachment"), "{out}");
        assert!(root.join("src/controllers/post_controller.rs").exists());
        // An `{actor}` reference is the owner column, which the derived form leaves out.
        stub_user_resource(&root);
        let out = gen_at(&root, &["Memo", "body:text", "user:references{actor}"]).unwrap();
        assert!(!out.contains("generating a controller"), "{out}");
        assert!(!root.join("src/controllers/memo_controller.rs").exists());
        let tests = fs::read_to_string(root.join("tests/memos_crud.rs")).unwrap();
        assert!(tests.contains("another_owner_cannot_see_or_change_it"));
        // An attachment still needs its upload controller.
        let before = tree_contents(&root);
        let err = gen_at(
            &root,
            &["Note", "--eject", "title:string", "cover:attachment"],
        )
        .unwrap_err();
        assert!(
            err.contains("gets a controller") && err.contains("attachment"),
            "{err}"
        );
        assert_eq!(tree_contents(&root), before);
        fs::remove_dir_all(&root).ok();
    }

    /// R9-11: in an app with migrations, every generator that adds a table says that the table
    /// needs `rush db diff` and `rush db migrate`.
    #[test]
    fn gen_resource_in_a_migrations_app_prints_the_next_step() {
        let root = scaffolded("migrations-hint");
        let plain = gen_at(&root, &["Tag", "label:string"]).unwrap();
        assert!(!plain.contains("rush db diff"), "{plain}");
        fs::create_dir_all(root.join("migrations")).unwrap();
        fs::write(
            root.join("migrations/20270101000000_baseline.sql"),
            "SELECT 1;\n",
        )
        .unwrap();
        for args in [
            vec!["Note", "title:string"],
            vec!["Item", "--json", "title:string"],
            vec!["Memo", "--controller", "body:text"],
        ] {
            let out = gen_at(&root, &args).unwrap();
            assert!(
                out.contains("rush db diff add_") && out.contains("rush db migrate"),
                "{args:?}: {out}"
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    /// R9-14: an `{actor}` reference to a model that does not exist is just the owner column.
    /// The module compiles with no `use` of the missing model and no `belongs_to`.
    #[test]
    fn an_actor_reference_with_no_target_resource_is_a_plain_owner_column() {
        let root = scaffolded("actor-no-target");
        gen_at(&root, &["Note", "title:string", "owner:references{actor}"]).unwrap();
        let src = fs::read_to_string(root.join("src/resources/note.rs")).unwrap();
        assert!(!src.contains("resources::owner"), "{src}");
        assert!(!src.contains("belongs_to"), "{src}");
        assert!(!src.contains("#[index]"), "{src}");
        assert!(
            src.contains("#[rush(actor)]\n    pub owner_id: Uuid,"),
            "{src}"
        );
        assert!(!root.join("src/controllers/note_controller.rs").exists());
        // With the target in place the relation is written as before.
        stub_user_resource(&root);
        gen_at(&root, &["Memo", "body:text", "user:references{actor}"]).unwrap();
        let src = fs::read_to_string(root.join("src/resources/memo.rs")).unwrap();
        assert!(src.contains("use crate::resources::user::User;"), "{src}");
        assert!(src.contains("pub user: BelongsTo<User>,"), "{src}");
        fs::remove_dir_all(&root).ok();
    }

    /// R7-3: an optional reference is a nullable key on the derived pages, the generated tests
    /// leave it blank, and the parent-side hint no longer says that children are orphaned.
    #[test]
    fn an_optional_reference_generates_a_nullable_key_and_a_true_hint() {
        let root = scaffolded("optional-reference");
        gen_at(&root, &["Customer", "name:string"]).unwrap();
        let out = gen_at(&root, &["Order", "total:int", "customer:references?"]).unwrap();
        assert!(!out.contains("generating a controller"), "{out}");
        assert!(!out.contains("silently orphaned"), "{out}");
        // The optional key detaches; only a required key blocks the delete.
        assert!(out.contains("detaches its orders"), "{out}");
        assert!(!out.contains("is a 409"), "{out}");
        let model = fs::read_to_string(root.join("src/resources/order.rs")).unwrap();
        assert!(model.contains("pub customer_id: Option<Uuid>,"), "{model}");
        assert!(model.contains("BelongsTo<Option<Customer>>"), "{model}");
        let tests = fs::read_to_string(root.join("tests/orders_crud.rs")).unwrap();
        assert!(!tests.contains("customer_id"), "{tests}");
        for flag in ["--controller", "--json"] {
            let err = gen_at(&root, &["Line", flag, "customer:references?"]).unwrap_err();
            assert!(err.contains("optional reference"), "{flag}: {err}");
        }
        fs::remove_dir_all(&root).ok();
    }

    /// R5-12: a `sequence` column generates the attribute and its unique index.
    #[test]
    fn a_sequence_field_generates_the_attribute_and_the_index() {
        let root = scaffolded("sequence-field");
        gen_at(&root, &["Ticket", "title:string", "number:int{sequence}"]).unwrap();
        let model = fs::read_to_string(root.join("src/resources/ticket.rs")).unwrap();
        assert!(
            model.contains("#[unique]\n    #[rush(sequence)]\n    pub number: i64,"),
            "{model}"
        );
        let err = gen_at(
            &root,
            &[
                "Order",
                "customer:string",
                "number:int{sequence(scope=shop_id)}",
            ],
        )
        .unwrap_err();
        assert!(err.contains("names no field"), "{err}");
        fs::remove_dir_all(&root).ok();
    }

    /// ADR 0020: a plain `references` field is a writable key, so the resource gets derived
    /// pages, a refusal test for an unknown parent, and a hint when the target has no label.
    #[test]
    fn a_flat_references_field_gets_derived_pages() {
        let root = scaffolded("flat-references");
        let out = gen_at(&root, &["Post", "title:string"]).unwrap();
        assert!(!out.contains("generating a controller"), "{out}");
        assert_eq!(idkind::target_has_label(&root, "post", "Post"), Some(false));
        let out = gen_at(&root, &["Comment", "body:text", "post:references"]).unwrap();
        assert!(!out.contains("generating a controller"), "{out}");
        assert!(!root.join("src/controllers/comment_controller.rs").exists());
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("resources \"/comments\" => derived crate::resources::comment::Comment;"),
            "{lib}"
        );
        let tests = fs::read_to_string(root.join("tests/comments_crud.rs")).unwrap();
        assert!(
            tests.contains("async fn create_refuses_an_unknown_parent_and_lists")
                && tests.contains("is not a valid choice")
                && !tests.contains("fn updated_params"),
            "{tests}"
        );
        let model = fs::read_to_string(root.join("src/resources/comment.rs")).unwrap();
        assert!(
            model.contains("#[rush(required)]\n    pub post_id: Uuid,"),
            "{model}"
        );
        // Once the target carries a label, the hint is gone.
        let post = root.join("src/resources/post.rs");
        let src = fs::read_to_string(&post).unwrap().replace(
            "#[rush(required)]\n    pub title",
            "#[rush(required, label)]\n    pub title",
        );
        fs::write(&post, src).unwrap();
        let out = gen_at(&root, &["Reply", "body:text", "post:references"]).unwrap();
        assert!(!out.contains("has no `#[rush(label)]`"), "{out}");
        // `--controller` and `--json` print no hint: they have no derived form.
        let out = gen_at(
            &root,
            &["Tag", "--controller", "body:text", "post:references"],
        )
        .unwrap();
        assert!(!out.contains("has no `#[rush(label)]`"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_i64_app_keeps_the_pinned_controller_output() {
        let root = scaffolded_with(
            "derived-i64",
            idkind::IdKind::I64,
            idkind::Database::Postgres,
        );
        let out = gen_at(&root, &["Post", "title:string"]).unwrap();
        assert!(
            out.contains("note: generating a controller for Post"),
            "{out}"
        );
        assert!(out.contains("--id i64"), "{out}");
        assert!(root.join("src/controllers/post_controller.rs").exists());
        assert!(root.join("tests/posts_crud.rs").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn eject_flag_writes_the_templates_and_its_conflicts_are_refused() {
        let root = scaffolded("gen-eject");
        gen_at(&root, &["Post", "--eject", "title:string"]).unwrap();
        for page in ["index", "show", "form"] {
            let t = fs::read_to_string(root.join(format!("templates/posts_{page}.html"))).unwrap();
            assert!(t.contains("{% extends \"onrush:layout\" %}"), "{t}");
            assert!(t.starts_with("{#"), "{t}");
        }
        assert!(!root.join("src/controllers/post_controller.rs").exists());
        let err = gen_at(&root, &["Other", "--eject", "--controller", "title:string"]).unwrap_err();
        assert!(err.contains("do not combine"), "{err}");
        let err = gen_at(&root, &["Other", "--eject", "--json", "title:string"]).unwrap_err();
        assert!(err.contains("--json"), "{err}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_nested_child_under_a_derived_parent_nests_in_its_block() {
        let root = scaffolded("derived-parent");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        gen_at(
            &root,
            &["Comment", "--nested", "body:text", "post:references"],
        )
        .unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains(
                "derived crate::resources::post::Post {\n        resources \"/comments\" =>"
            ),
            "{lib}"
        );
        // A second child keeps the one block.
        gen_at(
            &root,
            &["Reply", "--nested", "body:text", "post:references"],
        )
        .unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert_eq!(
            lib.matches("derived crate::resources::post::Post").count(),
            1,
            "{lib}"
        );
        assert!(lib.contains("\"/replies\""), "{lib}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_copies_the_templates_and_refuses_to_overwrite() {
        let root = scaffolded("eject-cmd");
        gen_at(&root, &["BlogPost", "title:string"]).unwrap();
        let out = eject_at(&root, &["BlogPost"]).unwrap();
        assert!(out.contains("templates/blog_posts_index.html"), "{out}");
        let index = fs::read_to_string(root.join("templates/blog_posts_index.html")).unwrap();
        // The built-in's own bytes follow the header comment.
        let builtin = onrush_view::templating::RESOURCE_TEMPLATES[0].1;
        assert!(index.ends_with(builtin), "{index}");
        // A second run writes nothing and names every file in the way.
        fs::write(root.join("templates/blog_posts_show.html"), "mine").unwrap();
        fs::remove_file(root.join("templates/blog_posts_form.html")).unwrap();
        let err = eject_at(&root, &["BlogPost"]).unwrap_err();
        assert!(
            err.contains("blog_posts_index.html") && err.contains("blog_posts_show.html"),
            "{err}"
        );
        assert!(!root.join("templates/blog_posts_form.html").exists());
        assert_eq!(
            fs::read_to_string(root.join("templates/blog_posts_show.html")).unwrap(),
            "mine"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_auth_copies_the_router_pages_and_refuses_to_overwrite() {
        let root = scaffolded("eject-auth");
        // The dry run names every built-in page and writes nothing.
        let before = tree_contents(&root);
        let dry = eject_at(&root, &["auth", "--dry-run"]).unwrap();
        assert_eq!(tree_contents(&root), before);
        let v: serde_json::Value = serde_json::from_str(&dry).unwrap();
        assert_eq!(v["generator"], "eject");
        assert_eq!(
            v["files"].as_array().unwrap().len(),
            onrush_view::templating::AUTH_TEMPLATES.len(),
            "{dry}"
        );
        let out = eject_at(&root, &["auth"]).unwrap();
        for (builtin, source) in onrush_view::templating::AUTH_TEMPLATES {
            let page = builtin.trim_start_matches("onrush:auth/");
            let path = format!("templates/auth/{page}");
            assert!(out.contains(&path), "{out}");
            let copy = fs::read_to_string(root.join(&path)).unwrap();
            // The built-in's own bytes follow the header comment, and the header is a comment.
            assert!(copy.ends_with(source), "{copy}");
            assert!(copy.starts_with("{#") && copy.contains("-#}"), "{copy}");
        }
        // The invitation mail is text with its own context, not a page with a form.
        let mail = fs::read_to_string(root.join("templates/auth/invite_email.html")).unwrap();
        let header = &mail[..mail.find("-#}").unwrap()];
        assert!(header.contains("expires_in"), "{header}");
        assert!(!header.contains("form"), "{header}");
        // A second run writes nothing and names the files in the way.
        fs::write(root.join("templates/auth/login.html"), "mine").unwrap();
        fs::remove_file(root.join("templates/auth/reset.html")).unwrap();
        let err = eject_at(&root, &["auth"]).unwrap_err();
        assert!(
            err.contains("templates/auth/login.html") && err.contains("--missing"),
            "{err}"
        );
        assert!(!root.join("templates/auth/reset.html").exists());
        // `--missing` fills the gap and keeps the app's own page.
        let out = eject_at(&root, &["auth", "--missing"]).unwrap();
        assert!(out.contains("left as it is"), "{out}");
        assert!(root.join("templates/auth/reset.html").exists());
        assert_eq!(
            fs::read_to_string(root.join("templates/auth/login.html")).unwrap(),
            "mine"
        );
        // There is no pages type to override.
        assert!(eject_at(&root, &["auth", "--pages"]).is_err());
        fs::remove_dir_all(&root).ok();
    }

    /// The generated live test calls `common::app()`: an app without the shared helper gets
    /// it, and an existing helper is kept as it is.
    #[test]
    fn gen_live_adds_the_shared_test_helper_when_it_is_missing() {
        let root = scaffolded("live-helper");
        let helper = root.join(generators::TEST_HELPER_PATH);
        fs::remove_file(&helper).unwrap();
        quiet::capture(|| cmd_gen_live_at(&["Ticker".to_string()], || Ok(root.to_path_buf())))
            .0
            .unwrap();
        let src = fs::read_to_string(&helper).unwrap();
        assert!(src.contains("pub async fn app()"), "{src}");
        let test = fs::read_to_string(root.join("tests/ticker_live.rs")).unwrap();
        assert!(test.contains("common::app().await"), "{test}");
        // A second view leaves the helper alone.
        quiet::capture(|| cmd_gen_live_at(&["Clock".to_string()], || Ok(root.to_path_buf())))
            .0
            .unwrap();
        assert_eq!(fs::read_to_string(&helper).unwrap(), src);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_css_writes_the_builtin_stylesheet_and_switches_the_assets() {
        let root = scaffolded("eject-css");
        // The dry run writes nothing and reports the file and the edit.
        let tree = tree_contents(&root);
        let dry = eject_at(&root, &["css", "--dry-run"]).unwrap();
        assert_eq!(tree_contents(&root), tree);
        let v: serde_json::Value = serde_json::from_str(&dry).unwrap();
        assert_eq!(v["generator"], "eject");
        assert!(dry.contains("static/app.css"), "{dry}");
        // The real run writes the built-in bytes and points the layout at them.
        eject_at(&root, &["css"]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("static/app.css")).unwrap(),
            onrush_view::layout::DEFAULT_CSS
        );
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert_eq!(
            lib.matches("stylesheet_href(\"/static/app.css\")").count(),
            1,
            "{lib}"
        );
        // A second run refuses and leaves the (edited) file alone.
        fs::write(root.join("static/app.css"), "mine").unwrap();
        let err = eject_at(&root, &["css"]).unwrap_err();
        assert!(
            err.contains("static/app.css") && err.contains("refusing"),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(root.join("static/app.css")).unwrap(),
            "mine"
        );
        assert!(eject_at(&root, &["css", "--pages"]).is_err());
        fs::remove_dir_all(&root).ok();

        // A Tailwind app builds static/app.css: the next build would overwrite the copy.
        let root = scaffolded("eject-css-tailwind");
        quiet::capture(|| cmd_gen_tailwind_at(&[], || Ok(root.to_path_buf())))
            .0
            .unwrap();
        let tree = tree_contents(&root);
        let err = eject_at(&root, &["css"]).unwrap_err();
        assert!(err.contains("Tailwind"), "{err}");
        assert_eq!(tree_contents(&root), tree);
        fs::remove_dir_all(&root).ok();

        // A layout that links another stylesheet would never load the copy.
        let root = scaffolded("eject-css-other-sheet");
        let lib_path = root.join("src/lib.rs");
        let lib = fs::read_to_string(&lib_path).unwrap().replace(
            "// rush:manage",
            "let app = app.assets(Assets::default().stylesheet_href(\"/static/site.css\"));\n    // rush:manage",
        );
        fs::write(&lib_path, lib).unwrap();
        let tree = tree_contents(&root);
        let err = eject_at(&root, &["css"]).unwrap_err();
        assert!(err.contains("another stylesheet"), "{err}");
        assert_eq!(tree_contents(&root), tree);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn gen_job_in_an_app_that_runs_migrations_adds_no_sync_schema_call() {
        let s = String::from;
        // An app on `sync_schema` gets the jobs table call in `build_app` and the seed.
        let plain = scaffolded("job-sync");
        quiet::capture(|| cmd_gen_job_at(&[s("SendMail")], || Ok(plain.clone())))
            .0
            .unwrap();
        for file in ["src/lib.rs", "src/bin/seed.rs"] {
            let src = fs::read_to_string(plain.join(file)).unwrap();
            assert!(src.contains("onrush::jobs::sync_schema(&repo)"), "{file}");
        }
        // After `rush db baseline` (`prepare_schema` applies migrations) it adds none: the
        // `onrush_jobs` table comes from `rush db diff`.
        let migrated = scaffolded("job-migrate");
        assert_eq!(
            switch_to_migrations(&migrated.join("src/lib.rs")).unwrap(),
            SchemaSwitch::Switched
        );
        assert!(app_runs_migrations(&migrated));
        let (out, printed) =
            quiet::capture(|| cmd_gen_job_at(&[s("SendMail")], || Ok(migrated.clone())));
        out.unwrap();
        for file in ["src/lib.rs", "src/bin/seed.rs"] {
            let src = fs::read_to_string(migrated.join(file)).unwrap();
            assert!(!src.contains("jobs::sync_schema("), "{file}:\n{src}");
        }
        let lib = fs::read_to_string(migrated.join("src/lib.rs")).unwrap();
        assert!(lib.contains("pub fn job_runner("), "{lib}");
        assert!(printed.contains("rush db diff"), "{printed}");
        fs::remove_dir_all(&plain).ok();
        fs::remove_dir_all(&migrated).ok();
    }

    #[test]
    fn gen_auth_fills_the_default_signed_in_client_and_keeps_an_edited_one() {
        let root = scaffolded_with_auth("signed-in");
        let helper = fs::read_to_string(root.join(generators::TEST_HELPER_PATH)).unwrap();
        assert!(
            !helper.contains(generators::SIGNED_IN_DEFAULT_MARKER),
            "{helper}"
        );
        assert!(helper.contains("fn signed_in_client("), "{helper}");
        assert!(
            helper.contains("log_in_new") && helper.contains("demo::resources::user::User"),
            "{helper}"
        );
        // A body that the app wrote (no marker) is never rewritten.
        let mine = "pub async fn signed_in_client() { /* mine */ }\n";
        assert_eq!(signed_in_client_filled(mine, "demo", "user", "User"), None);
        fs::remove_dir_all(&root).ok();
    }

    /// A scaffolded app with `rush gen auth` applied, so `src/lib.rs` mounts the auth router.
    fn scaffolded_with_auth(tag: &str) -> PathBuf {
        let root = scaffolded(tag);
        let at = || Ok(root.clone());
        quiet::capture(|| gen_auth::cmd_gen_auth_at(&[], at))
            .0
            .unwrap();
        root
    }

    /// R10-s5-1: a fresh scaffold has no `[profile.dev.package.argon2]`/`blake2` tables (cargo
    /// warns on a profile for a package that is not in the graph). `rush gen auth` adds them
    /// once, with its note; a re-run adds nothing.
    #[test]
    fn gen_auth_adds_the_hash_opt_level_tables_once() {
        let root = scaffolded("hash-opt");
        let manifest = root.join("Cargo.toml");
        let fresh = fs::read_to_string(&manifest).unwrap();
        assert!(!fresh.contains("[profile.dev.package"), "{fresh}");
        let at = || Ok(root.clone());
        let (result, out) = quiet::capture(|| gen_auth::cmd_gen_auth_at(&[], at));
        result.unwrap();
        assert!(out.contains("[profile.dev.package.argon2]"), "{out}");
        let after = fs::read_to_string(&manifest).unwrap();
        for krate in ["argon2", "blake2"] {
            let table = format!("[profile.dev.package.{krate}]\nopt-level = 3");
            assert_eq!(after.matches(&table).count(), 1, "{after}");
        }
        let (result, out) = quiet::capture(|| gen_auth::cmd_gen_auth_at(&[], at));
        let _ = result;
        assert!(
            !out.contains("added `[profile.dev.package.argon2]`"),
            "{out}"
        );
        assert_eq!(
            fs::read_to_string(&manifest)
                .unwrap()
                .matches("[profile.dev.package.argon2]")
                .count(),
            1
        );
        fs::remove_dir_all(&root).ok();
    }

    /// An ejected copy keeps the registration mode of the mount: a closed or invite-only app
    /// gets no `/register` route back, and an open app keeps it.
    #[test]
    fn rush_eject_auth_controller_keeps_a_closed_registration_closed() {
        for (mode, open) in [("closed", false), ("invite", false), ("open", true)] {
            let root = scaffolded(&format!("eject-auth-registration-{mode}"));
            quiet::capture(|| {
                gen_auth::cmd_gen_auth_at(&[format!("--registration={mode}")], || Ok(root.clone()))
            })
            .0
            .unwrap();
            let out = eject_at(&root, &["auth", "--controller"]).unwrap();
            let handlers = fs::read_to_string(root.join("src/controllers/user_auth.rs")).unwrap();
            assert!(
                handlers.contains(&format!("const OPEN_REGISTRATION: bool = {open};")),
                "{mode}: {handlers}"
            );
            assert_eq!(
                out.contains("the copy has no /register"),
                !open,
                "{mode}: {out}"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn rush_eject_auth_controller_writes_the_handlers_and_swaps_the_mount() {
        let root = scaffolded_with_auth("eject-auth-controller");
        let before = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(before.contains("onrush::auth::routes::<"), "{before}");
        // The dry run reports the new file and the edited files, and writes nothing.
        let tree = tree_contents(&root);
        let dry = eject_at(&root, &["auth", "--controller", "--dry-run"]).unwrap();
        assert_eq!(tree_contents(&root), tree);
        let v: serde_json::Value = serde_json::from_str(&dry).unwrap();
        assert_eq!(v["generator"], "eject");
        let files: Vec<(String, String)> = v["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().to_string(),
                    f["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert!(
            files.contains(&("src/controllers/user_auth.rs".into(), "create".into())),
            "{dry}"
        );
        assert!(
            files.contains(&("src/lib.rs".into(), "modify".into())),
            "{dry}"
        );
        // The real run writes the file, registers it and swaps the mount in place.
        let out = eject_at(&root, &["auth", "--controller"]).unwrap();
        assert!(out.contains("src/controllers/user_auth.rs"), "{out}");
        let handlers = fs::read_to_string(root.join("src/controllers/user_auth.rs")).unwrap();
        assert!(handlers.contains("pub struct UserAuth;"), "{handlers}");
        assert!(handlers.contains("use crate::resources::user::User;"));
        assert!(!handlers.contains("__"), "an unreplaced placeholder");
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("crate::controllers::user_auth::UserAuth::routes()"),
            "{lib}"
        );
        assert!(!lib.contains("onrush::auth::routes::<"), "{lib}");
        // The two-factor controller and the `declare` list stay as they were.
        assert!(lib.contains("UserAuthController::routes()"), "{lib}");
        assert!(lib.contains("declare \"/register\""), "{lib}");
        let controllers = fs::read_to_string(root.join("src/controllers/mod.rs")).unwrap();
        assert!(controllers.contains("pub mod user_auth;"), "{controllers}");
        // A second run refuses and changes nothing.
        let tree = tree_contents(&root);
        let err = eject_at(&root, &["auth", "--controller"]).unwrap_err();
        assert!(err.contains("src/controllers/user_auth.rs"), "{err}");
        assert!(err.contains("ejected already"), "{err}");
        assert_eq!(tree_contents(&root), tree);
        // With the mount back and the file still there, the overwrite itself is refused.
        fs::write(root.join("src/lib.rs"), &before).unwrap();
        fs::write(root.join("src/controllers/user_auth.rs"), "mine").unwrap();
        let err = eject_at(&root, &["auth", "--controller"]).unwrap_err();
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(fs::read_to_string(root.join("src/lib.rs")).unwrap(), before);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_auth_controller_refuses_with_no_mount_and_keeps_a_configured_one() {
        // No auth mount: nothing is written, and the message says what to do.
        let bare = scaffolded("eject-auth-controller-bare");
        let tree = tree_contents(&bare);
        let err = eject_at(&bare, &["auth", "--controller"]).unwrap_err();
        assert!(
            err.contains("onrush::auth::routes::<Model>()") && err.contains("rush gen auth"),
            "{err}"
        );
        assert_eq!(tree_contents(&bare), tree);
        // A commented-out mount does not count.
        let lib = fs::read_to_string(bare.join("src/lib.rs")).unwrap();
        fs::write(
            bare.join("src/lib.rs"),
            format!(
                "// browser.merge(onrush::auth::routes::<crate::resources::user::User>());\n{lib}"
            ),
        )
        .unwrap();
        assert!(eject_at(&bare, &["auth", "--controller"]).is_err());
        fs::remove_dir_all(&bare).ok();
        // A mount with a config: the file is written, the mount is left, a recipe is printed.
        let root = scaffolded_with_auth("eject-auth-controller-config");
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            lib.replace(
                "onrush::auth::routes::<crate::resources::user::User>()",
                "onrush::auth::routes_with::<crate::resources::user::User>(onrush::auth::AuthConfig::new())",
            ),
        )
        .unwrap();
        let out = eject_at(&root, &["auth", "--controller"]).unwrap();
        assert!(root.join("src/controllers/user_auth.rs").exists());
        assert!(
            out.contains("routes_with") && out.contains("UserAuth::routes()"),
            "{out}"
        );
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(lib.contains("onrush::auth::routes_with::<"), "{lib}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_auth_controller_flag_conflicts_are_refused() {
        let root = scaffolded_with_auth("eject-auth-controller-flags");
        let err = eject_at(&root, &["auth", "--pages"]).unwrap_err();
        assert!(err.contains("--controller"), "{err}");
        let err = eject_at(&root, &["auth", "--controller", "--missing"]).unwrap_err();
        assert!(err.contains("--missing"), "{err}");
        let err = eject_at(&root, &["Post", "--controller"]).unwrap_err();
        assert!(err.contains("rush eject auth"), "{err}");
        // The pages and the handlers compose: either order.
        eject_at(&root, &["auth"]).unwrap();
        eject_at(&root, &["auth", "--controller"]).unwrap();
        assert!(root.join("templates/auth/login.html").exists());
        assert!(root.join("src/controllers/user_auth.rs").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_auth_controller_refuses_two_mounts_and_imports_the_mounted_path() {
        let root = scaffolded_with_auth("eject-auth-controller-two");
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let mount = "onrush::auth::routes::<crate::resources::user::User>()";
        assert_eq!(lib.matches(mount).count(), 1, "{lib}");
        // Two mounts: nothing is written, and the message says why.
        let twice = lib.replace(mount, &format!("{mount}).merge({mount}"));
        fs::write(root.join("src/lib.rs"), &twice).unwrap();
        let tree = tree_contents(&root);
        let err = eject_at(&root, &["auth", "--controller"]).unwrap_err();
        assert!(err.contains("2 times"), "{err}");
        assert_eq!(tree_contents(&root), tree);
        // The file imports the model from the path that the mount names.
        let moved = lib.replace(mount, "onrush::auth::routes::<crate::accounts::Member>()");
        fs::write(root.join("src/lib.rs"), &moved).unwrap();
        eject_at(&root, &["auth", "--controller"]).unwrap();
        let handlers = fs::read_to_string(root.join("src/controllers/member_auth.rs")).unwrap();
        assert!(
            handlers.contains("\nuse crate::accounts::Member;\n"),
            "{handlers}"
        );
        assert!(handlers.contains("pub struct MemberAuth;"), "{handlers}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_gen_auth_upgrade_reads_an_ejected_app_as_mounted() {
        let root = scaffolded_with_auth("eject-auth-controller-upgrade");
        let upgrade = |root: &Path| {
            let args = vec!["--upgrade".to_string()];
            let at = || Ok(root.to_path_buf());
            quiet::capture(|| gen_auth::cmd_gen_auth_at(&args, at))
        };
        let (result, before) = upgrade(&root);
        result.unwrap();
        assert!(before.contains("nothing to change"), "{before}");
        eject_at(&root, &["auth", "--controller"]).unwrap();
        // The ejected handlers serve the router's paths: a second mount would panic at boot.
        let (result, after) = upgrade(&root);
        result.unwrap();
        assert!(after.contains("nothing to change"), "{after}");
        assert!(!after.contains("onrush::auth::routes::<"), "{after}");
        fs::remove_dir_all(&root).ok();
    }

    /// `cargo fmt --check` right after `rush eject auth --controller` finds nothing to change,
    /// for the default model and for longer names. Skipped where `rustfmt` is not installed.
    #[test]
    fn the_ejected_auth_handlers_are_rustfmt_clean() {
        if rustfmt_output("").is_none() {
            eprintln!("rustfmt not installed; skipping");
            return;
        }
        for name in [
            "User",
            "Account",
            "Member",
            "AdminUser",
            "RUser",
            "CustomerAccount",
        ] {
            let singular = inflect::snake_case(name);
            let src = gen_auth::auth_handlers_source(
                name,
                &format!("crate::resources::{singular}::{name}"),
            );
            assert_eq!(
                rustfmt_output(&src).as_deref(),
                Some(src.as_str()),
                "rustfmt would change the handlers of {name}"
            );
        }
    }

    #[test]
    fn rush_eject_refuses_what_is_not_a_derived_resource() {
        let root = scaffolded("eject-refuse");
        let err = eject_at(&root, &["Ghost"]).unwrap_err();
        assert!(err.contains("no resource Ghost"), "{err}");
        gen_at(&root, &["Post", "--controller", "title:string"]).unwrap();
        let err = eject_at(&root, &["Post"]).unwrap_err();
        assert!(err.contains("has a controller"), "{err}");
        assert!(eject_at(&root, &[]).is_err());
        assert!(eject_at(&root, &["Post", "extra"]).is_err());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_pages_writes_the_skeleton_and_rewrites_the_mount() {
        let root = scaffolded("eject-pages");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        eject_at(&root, &["Post", "--pages"]).unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains(
                "resources \"/posts\" => derived crate::resources::post::Post with crate::controllers::post_pages::PostPages;"
            ),
            "{lib}"
        );
        assert!(root.join("src/controllers/post_pages.rs").exists());
        let controllers = fs::read_to_string(root.join("src/controllers/mod.rs")).unwrap();
        assert!(controllers.contains("pub mod post_pages;"), "{controllers}");
        // Pages for an app whose route is not a single derived line: the line is printed.
        let other = scaffolded("eject-pages-recipe");
        gen_at(&other, &["Post", "title:string"]).unwrap();
        let lib = fs::read_to_string(other.join("src/lib.rs")).unwrap();
        fs::write(
            other.join("src/lib.rs"),
            lib.replace(
                "derived crate::resources::post::Post;",
                "derived\n        crate::resources::post::Post;",
            ),
        )
        .unwrap();
        let out = eject_at(&other, &["Post", "--pages"]).unwrap();
        assert!(out.contains("mount the pages by hand"), "{out}");
        assert!(
            out.contains("with crate::controllers::post_pages::PostPages;"),
            "{out}"
        );
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&other).ok();
    }

    #[test]
    fn rush_eject_follows_the_mount_and_refuses_what_has_no_derived_pages() {
        let root = scaffolded("eject-mount");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        // Mounted elsewhere: the templates are named for that mount, and `--pages` rewrites
        // that line (not a recipe for a second `/posts` route).
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            lib.replace(
                "resources \"/posts\" => derived",
                "resources \"/blog-posts\" => derived",
            ),
        )
        .unwrap();
        let out = eject_at(&root, &["Post", "--pages"]).unwrap();
        assert!(out.contains("templates/blog_posts_index.html"), "{out}");
        assert!(!root.join("templates/posts_index.html").exists());
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains(
                "resources \"/blog-posts\" => derived crate::resources::post::Post with crate::controllers::post_pages::PostPages;"
            ),
            "{lib}"
        );
        assert!(!lib.contains("\"/posts\""), "{lib}");
        // A `--json` resource has no pages: refused, nothing written.
        let json: Vec<String> = ["Item", "--json", "title:string"]
            .map(String::from)
            .to_vec();
        quiet::capture(|| cmd_gen_resource_at(&json, || Ok(root.clone())))
            .0
            .unwrap();
        let before = tree_contents(&root);
        let err = eject_at(&root, &["Item"]).unwrap_err();
        assert!(err.contains("not mounted with derived pages"), "{err}");
        assert_eq!(tree_contents(&root), before);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_missing_writes_only_the_templates_that_are_not_there() {
        let root = scaffolded("eject-missing");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        fs::create_dir_all(root.join("templates")).unwrap();
        fs::write(root.join("templates/posts_show.html"), "mine").unwrap();
        // Without the flag the partial set is still refused (nothing written).
        assert!(eject_at(&root, &["Post"]).is_err());
        assert!(!root.join("templates/posts_index.html").exists());
        // The dry run reports only the two missing files.
        let before = tree_contents(&root);
        let dry = eject_at(&root, &["Post", "--missing", "--dry-run"]).unwrap();
        assert_eq!(tree_contents(&root), before);
        assert!(
            dry.contains("posts_index.html") && dry.contains("posts_form.html"),
            "{dry}"
        );
        assert!(!dry.contains("posts_show.html"), "{dry}");
        // The flag writes them and leaves the one the app has untouched.
        let out = eject_at(&root, &["Post", "--missing"]).unwrap();
        assert!(
            out.contains("posts_show.html") && out.contains("left as it is"),
            "{out}"
        );
        assert!(root.join("templates/posts_index.html").exists());
        assert!(root.join("templates/posts_form.html").exists());
        assert_eq!(
            fs::read_to_string(root.join("templates/posts_show.html")).unwrap(),
            "mine"
        );
        // Everything there: a no-op, not an error; `--pages` still adds the skeleton.
        let out = eject_at(&root, &["Post", "--missing"]).unwrap();
        assert!(out.contains("nothing to write"), "{out}");
        eject_at(&root, &["Post", "--missing", "--pages"]).unwrap();
        assert!(root.join("src/controllers/post_pages.rs").exists());
        fs::remove_dir_all(&root).ok();
    }

    /// A target that is a symlink, even a dangling one, is a file the app has: `--missing`
    /// keeps it, and neither form of `eject` writes through it (to wherever it points).
    #[cfg(unix)]
    #[test]
    fn rush_eject_never_writes_through_a_dangling_symlink() {
        let root = scaffolded("eject-symlink");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        fs::create_dir_all(root.join("templates")).unwrap();
        let outside = root.with_extension("outside-target.html");
        let _ = fs::remove_file(&outside);
        std::os::unix::fs::symlink(&outside, root.join("templates/posts_index.html")).unwrap();
        let refused = eject_at(&root, &["Post"]).unwrap_err();
        assert!(refused.contains("posts_index.html"), "{refused}");
        assert!(!outside.exists(), "plain eject wrote through the symlink");
        let out = eject_at(&root, &["Post", "--missing"]).unwrap();
        assert!(out.contains("posts_index.html (already there"), "{out}");
        assert!(!outside.exists(), "--missing wrote through the symlink");
        assert!(root.join("templates/posts_show.html").exists());
        let _ = fs::remove_file(&outside);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rush_eject_dry_run_reports_the_files_and_writes_nothing() {
        let root = scaffolded("eject-dry");
        gen_at(&root, &["Post", "title:string"]).unwrap();
        let before = tree_contents(&root);
        let out = eject_at(&root, &["Post", "--pages", "--dry-run"]).unwrap();
        assert_eq!(tree_contents(&root), before);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["generator"], "eject");
        let files: Vec<(String, String)> = v["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["path"].as_str().unwrap().into(),
                    f["kind"].as_str().unwrap().into(),
                )
            })
            .collect();
        for path in [
            "templates/posts_index.html",
            "src/controllers/post_pages.rs",
        ] {
            assert!(
                files.contains(&(path.to_string(), "create".to_string())),
                "{files:?}"
            );
        }
        assert!(
            files.contains(&("src/lib.rs".to_string(), "modify".to_string())),
            "{files:?}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dry_run_alone_is_the_json_report_and_json_keeps_meaning_the_json_api_on_resource() {
        let root = scaffolded("dry-json");
        let at = || Ok(root.clone());
        let (r, html) = quiet::capture(|| {
            cmd_gen_resource_at(&["Post", "title:string", "--dry-run"].map(String::from), at)
        });
        r.unwrap();
        let (r, api) = quiet::capture(|| {
            cmd_gen_resource_at(
                &["Post", "title:string", "--json", "--dry-run"].map(String::from),
                at,
            )
        });
        r.unwrap();
        let html: serde_json::Value = serde_json::from_str(&html).unwrap();
        let api: serde_json::Value = serde_json::from_str(&api).unwrap();
        let paths = |v: &serde_json::Value| -> Vec<String> {
            v["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["path"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(html["generator"], "resource");
        // The default is derived pages: the model and the tests, no controller or templates.
        assert!(paths(&html).contains(&"src/resources/post.rs".to_string()));
        assert!(!paths(&html).iter().any(|p| p.contains("controller")));
        assert!(!paths(&html).iter().any(|p| p.starts_with("templates/")));
        assert_eq!(api["generator"], "resource --json");
        assert!(paths(&api).contains(&"tests/posts_api.rs".to_string()));
        assert!(!paths(&api).iter().any(|p| p.contains("controller")));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn gen_migration_records_the_dialect_and_follows_the_directory() {
        let root = scaffolded("migration-dialect");
        let names = |files: &[(String, String)]| {
            files
                .iter()
                .map(|(p, _)| p.rsplit_once('_').map_or(p.clone(), |(_, n)| n.to_string()))
                .collect::<Vec<_>>()
        };
        // SQLite: the flat directory, and the header that `rush db baseline` reads.
        let files = migration_files_for(&root, "fix_it", "sqlite:rush.db").unwrap();
        assert!(files[0].0.starts_with("migrations/"), "{}", files[0].0);
        assert!(files[0].1.contains("-- dialect: sqlite"), "{}", files[0].1);
        assert_eq!(names(&files), ["it.sql", "it.down.sql"]);
        // PostgreSQL, with no `migrations/postgres`: the flat directory, headed postgres.
        let files = migration_files_for(&root, "fix_it", "postgres://u@h/db").unwrap();
        assert!(files[0].0.starts_with("migrations/2"), "{}", files[0].0);
        assert!(
            files[0].1.contains("-- dialect: postgres"),
            "{}",
            files[0].1
        );
        // With `migrations/postgres` the file goes there, where `rush db migrate` reads.
        fs::create_dir_all(root.join("migrations/postgres")).unwrap();
        let files = migration_files_for(&root, "fix_it", "postgresql://u@h/db").unwrap();
        assert!(
            files[0].0.starts_with("migrations/postgres/"),
            "{}",
            files[0].0
        );
        assert!(
            files[1].0.starts_with("migrations/postgres/"),
            "{}",
            files[1].0
        );
        // A database that onrush does not know: no header.
        let files = migration_files_for(&root, "fix_it", "mysql://h/db").unwrap();
        assert!(!files[0].1.contains("-- dialect:"), "{}", files[0].1);
        assert_eq!(dialect_of_url("sqlite::memory:"), Some("sqlite"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_migration_dry_run_reports_the_two_files_and_writes_nothing() {
        let root = scaffolded("migration-dry");
        let before = tree_contents(&root);
        let (r, json) = quiet::capture(|| {
            cmd_gen_migration_at(&["add_index", "--dry-run"].map(String::from), || {
                Ok(root.clone())
            })
        });
        r.unwrap();
        assert_eq!(tree_contents(&root), before, "no file, no directory");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["generator"], "migration");
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 2, "{json}");
        assert!(files.iter().all(|f| f["kind"] == "create"));
        let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert!(
            paths.iter().any(|p| p.ends_with("_add_index.sql")),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("_add_index.down.sql")),
            "{paths:?}"
        );
        // The real run then creates exactly those two.
        cmd_gen_migration_at(&[String::from("add_index")], || Ok(root.clone())).unwrap();
        assert_eq!(fs::read_dir(root.join("migrations")).unwrap().count(), 2);
        fs::remove_dir_all(&root).ok();
    }

    /// Replace the scaffold's `// rush:manage` anchor line by `wired` plus the anchor.
    fn hand_wire(root: &Path, wired: &str) -> String {
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let lib = lib.replace(
            "    // rush:manage\n",
            &format!("    {wired}\n    // rush:manage\n"),
        );
        fs::write(root.join("src/lib.rs"), &lib).unwrap();
        lib
    }

    #[test]
    fn gen_mailer_leaves_a_mailer_the_owner_wired_under_another_name_alone() {
        let root = scaffolded("mailer-foreign");
        let lib = hand_wire(
            &root,
            "let smtp = onrush::mailer::Mailer::new(onrush::mailer::SendmailAdapter::new());\n    let app = app.manage(smtp);",
        );
        let (r, json) = quiet::capture(|| {
            cmd_gen_mailer_at(&["UserMailer", "--dry-run"].map(String::from), || {
                Ok(root.clone())
            })
        });
        r.unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["edits"][0]["status"], "conflict", "{json}");
        assert!(
            v["edits"][0]["note"]
                .as_str()
                .unwrap()
                .starts_with("an existing Mailer was found at src/lib.rs:"),
            "{json}"
        );
        let (r, out) = quiet::capture(|| {
            cmd_gen_mailer_at(&[String::from("UserMailer")], || Ok(root.clone()))
        });
        r.unwrap();
        // Only the module root changed; the wiring is exactly the owner's.
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs"))
                .unwrap()
                .replace("pub mod mailers;\n", ""),
            lib
        );
        assert!(
            out.contains("an existing Mailer was found at src/lib.rs:"),
            "{out}"
        );
        assert!(out.contains("not adding another"), "{out}");
        assert!(
            !out.contains("build the Mailer once at boot"),
            "no recipe that would add a second Mailer: {out}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn gen_resource_leaves_storage_the_owner_wired_under_another_name_alone() {
        let root = scaffolded("storage-foreign");
        let lib = hand_wire(
            &root,
            "let storage: SharedStorage = std::sync::Arc::new(LocalStorage::new(\"/srv/uploads\"));\n    let app = app.manage(storage);",
        );
        let (r, out) = quiet::capture(|| {
            cmd_gen_resource_at(&["Photo", "image:attachment"].map(String::from), || {
                Ok(root.clone())
            })
        });
        r.unwrap();
        let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(!after.contains("LocalStorage::from_env"), "{after}");
        assert_eq!(after.matches("manage(storage)").count(), 1);
        // Only the routes were wired; the storage step reports the existing backend and
        // prints no recipe that would add a second one.
        assert!(after.contains("resources \"/photos\""), "{after}");
        assert!(after.len() > lib.len());
        assert!(
            out.contains("an existing storage backend was found at src/lib.rs:"),
            "{out}"
        );
        assert!(!out.contains("manage a storage backend where"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_stray_json_flag_is_a_clear_error_on_every_generator_without_the_option() {
        let root = scaffolded("stray-json");
        let before = snapshot(&root);
        for (kind, args) in [
            ("auth", vec!["--json"]),
            ("auth", vec!["--dry-run", "--json"]),
            ("mcp", vec!["--json", "--dry-run"]),
            ("live", vec!["Ticker", "--json"]),
            ("job", vec!["--json", "Sync", "--dry-run"]),
            ("mailer", vec!["--json", "UserMailer"]),
            ("tailwind", vec!["--dry-run", "--json"]),
            ("migration", vec!["--dry-run", "--json", "add_index"]),
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            let err = run_generator(kind, &args, &root).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "`--json` is not an option of `rush gen {kind}`; `--dry-run` already prints JSON"
                ),
                "{kind} {args:?}"
            );
        }
        assert_eq!(snapshot(&root), before);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_dry_run_of_an_already_generated_resource_says_the_run_would_be_refused() {
        let root = scaffolded("dry-refused");
        let s = String::from;
        cmd_gen_resource_at(&[s("Post"), s("title:string")], || Ok(root.clone())).unwrap();
        let before = snapshot(&root);
        let (result, json) = quiet::capture(|| {
            cmd_gen_resource_at(&[s("Post"), s("title:string"), s("--dry-run")], || {
                Ok(root.clone())
            })
        });
        let err = result.unwrap_err();
        assert!(err.contains("refusing to overwrite existing file"), "{err}");
        assert!(json.is_empty(), "no report for a refused run: {json}");
        // `gen auth --dry-run` says the same once its files exist.
        gen_auth::cmd_gen_auth_at(&[], || Ok(root.clone())).unwrap();
        let err = gen_auth::cmd_gen_auth_at(&[s("--dry-run")], || Ok(root.clone())).unwrap_err();
        assert!(err.contains("already"), "{err}");
        assert_ne!(snapshot(&root), before);
        fs::remove_dir_all(&root).ok();
    }

    /// An app generated with L5 but before X4: the job runner is wired in `main` and
    /// there is no `// rush:services` / `// rush:jobs` anchor in it.
    fn l5_era_app(tag: &str) -> PathBuf {
        let root = scaffolded(tag);
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        let main = main
            .lines()
            .filter(|l| l.trim() != "// rush:services")
            .map(|l| {
                if l.trim() == "app.serve(router).await" {
                    "    let runner = onrush::jobs::JobRunner::new(app.repo().clone())\n        \
                     .register::<demo::jobs::sync_account::SyncAccount>();\n    \
                     app.service(runner).serve(router).await"
                        .replace("\\n", "\n")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(root.join("src/main.rs"), main).unwrap();
        root
    }

    #[test]
    fn a_job_in_an_l5_era_app_prints_only_its_register_line() {
        let root = l5_era_app("l5-job");
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        assert!(
            main.contains("app.service(runner).serve(router).await"),
            "{main}"
        );
        assert!(!main.contains("app.serve(router).await"));
        let (result, out) =
            quiet::capture(|| cmd_gen_job_at(&[String::from("SendDigest")], || Ok(root.clone())));
        result.unwrap();
        assert!(out.contains(".register::<SendDigest>()"), "{out}");
        assert!(
            out.contains("use demo::jobs::send_digest::SendDigest;"),
            "{out}"
        );
        assert!(
            !out.contains("JobRunner::new("),
            "no second runner in the recipe:\n{out}"
        );
        assert!(!out.contains("app.service(runner).serve"), "{out}");
        // main.rs is left alone (no anchor to put the call at).
        assert_eq!(fs::read_to_string(root.join("src/main.rs")).unwrap(), main);
        fs::remove_dir_all(&root).ok();
    }

    /// An app wired by the previous release: the runner is built in `main` at `// rush:jobs`
    /// and there is no `job_runner` in `src/lib.rs`.
    #[test]
    fn a_job_in_an_app_with_the_runner_in_main_keeps_that_wiring() {
        let root = scaffolded("runner-in-main");
        wiring::run(
            &root,
            wiring::legacy_job_edits("demo", "sync_account", "SyncAccount"),
            true,
        )
        .unwrap();
        let (result, out) =
            quiet::capture(|| cmd_gen_job_at(&[String::from("SendDigest")], || Ok(root.clone())));
        result.unwrap();
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        // The second job joins the runner that `main` builds, and no second one appears.
        assert_eq!(main.matches("JobRunner::new(").count(), 1, "{main}");
        assert!(main.contains("runner.register::<demo::jobs::send_digest::SendDigest>()"));
        assert!(!lib.contains("job_runner"), "{lib}");
        // Its test builds its own runner, because there is no `job_runner` to call.
        let test = fs::read_to_string(root.join("tests/send_digest_job.rs")).unwrap();
        assert!(test.contains(".register::<SendDigest>()"), "{test}");
        assert!(!test.contains("job_runner("), "{test}");
        // Its comment says why, and does not claim the list lives once.
        assert!(test.contains("`main` builds its own runner"), "{test}");
        assert!(!test.contains("lives in one place"), "{test}");
        // The generator says how to move to the single list.
        assert!(out.contains("builds its JobRunner in src/main.rs"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    /// R3-13: a new app keeps the list of jobs once, in `job_runner` (src/lib.rs). `main` and
    /// the generated test both call it.
    #[test]
    fn jobs_are_listed_once_in_lib_and_main_and_the_test_call_it() {
        let root = scaffolded("job-list");
        for name in ["SyncAccount", "SendDigest"] {
            cmd_gen_job_at(&[String::from(name)], || Ok(root.clone())).unwrap();
        }
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
        assert_eq!(lib.matches("pub fn job_runner(").count(), 1, "{lib}");
        assert_eq!(lib.matches("register::<crate::jobs::").count(), 2, "{lib}");
        assert!(!main.contains(".register::<"), "{main}");
        for test in ["sync_account", "send_digest"] {
            let src = fs::read_to_string(root.join(format!("tests/{test}_job.rs"))).unwrap();
            assert!(src.contains("demo::job_runner(&app)"), "{src}");
            assert!(!src.contains(".register::<"), "{src}");
        }
        fs::remove_dir_all(&root).ok();
    }

    /// An app generated before the `// rush:functions` anchor: the generator cannot add the
    /// function, so it prints the whole function and the `main` step.
    #[test]
    fn a_job_in_an_app_without_the_functions_anchor_prints_the_function() {
        let root = scaffolded("job-fn-recipe");
        strip_anchors(&root);
        let (result, out) =
            quiet::capture(|| cmd_gen_job_at(&[String::from("SyncAccount")], || Ok(root.clone())));
        result.unwrap();
        assert!(
            out.contains("pub fn job_runner(app: &Onrush) -> onrush::jobs::JobRunner"),
            "{out}"
        );
        assert!(
            out.contains(".register::<crate::jobs::sync_account::SyncAccount>()"),
            "{out}"
        );
        assert!(out.contains("demo::job_runner(&app)"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    /// R3-19: a derived resource with a `references` field asks for no parent route, so the
    /// generator must not say that the parent's route "must be declared".
    #[test]
    fn a_derived_resource_with_a_reference_prints_no_parent_route_alarm() {
        let root = scaffolded("no-parent-alarm");
        let s = String::from;
        cmd_gen_resource_at(&[s("Customer"), s("name:string")], || Ok(root.clone())).unwrap();
        let (result, out) = quiet::capture(|| {
            cmd_gen_resource_at(
                &[s("Order"), s("total:money"), s("customer:references")],
                || Ok(root.clone()),
            )
        });
        result.unwrap();
        assert!(
            !out.contains("own route must be declared"),
            "false alarm:\n{out}"
        );
        // The recommended `has_many` step still prints.
        assert!(out.contains("#[has_many]"), "{out}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_mailer_deliver_snippet_imports_mailer_in_both_branches() {
        for strip in [false, true] {
            let root = scaffolded(if strip {
                "mailer-fallback"
            } else {
                "mailer-wired"
            });
            if strip {
                strip_anchors(&root);
            }
            let (result, out) = quiet::capture(|| {
                cmd_gen_mailer_at(&[String::from("UserMailer")], || Ok(root.clone()))
            });
            result.unwrap();
            let deliver = out
                .split("deliver anywhere you hold the state")
                .nth(1)
                .unwrap_or_else(|| panic!("no deliver snippet:\n{out}"));
            assert!(
                deliver.contains("use onrush::mailer::Mailer;"),
                "strip={strip}:\n{out}"
            );
            assert_eq!(
                out.contains("use onrush::mailer::{Mailer, LoggerAdapter};"),
                strip,
                "the build recipe appears only on the fallback:\n{out}"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn no_empty_next_header_when_the_anchors_did_the_wiring() {
        let root = scaffolded("no-header");
        let s = String::from;
        let (r, out) = quiet::capture(|| {
            cmd_gen_resource_at(&[s("Post"), s("title:string")], || Ok(root.clone()))
        });
        r.unwrap();
        assert!(out.contains("~ src/lib.rs (wired: routes)"), "{out}");
        assert!(!out.contains("Next, wire it into your app"), "{out}");
        let (r, out) = quiet::capture(|| {
            cmd_gen_resource_at(&[s("Item"), s("--json"), s("name:string")], || {
                Ok(root.clone())
            })
        });
        r.unwrap();
        assert!(out.contains("(wired: router)"), "{out}");
        assert!(!out.contains("Next, wire it into your app"), "{out}");
        // Without the anchors the header is back, with the recipe under it.
        let old = scaffolded("no-header-old");
        strip_anchors(&old);
        let (r, out) = quiet::capture(|| {
            cmd_gen_resource_at(&[s("Post"), s("title:string")], || Ok(old.clone()))
        });
        r.unwrap();
        assert!(out.contains("Next, wire it into your app"), "{out}");
        assert!(
            out.contains("resources \"/posts\" => derived crate::resources::post::Post;"),
            "{out}"
        );
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&old).ok();
    }

    #[test]
    fn the_usage_lines_and_help_name_dry_run() {
        assert!(help_text().contains("--dry-run"));
        let (_, out) = quiet::capture(|| {
            gen_auth::cmd_gen_auth_at(&[String::from("--help")], || Err("unused".into()))
        });
        assert!(
            out.contains("usage: rush gen auth [Name] [--id uuid|i64] [--registration open|closed|invite] [--dry-run]"),
            "{out}"
        );
        let (_, out) = quiet::capture(print_gen_help);
        assert!(out.contains("--dry-run") && out.contains("`--json` is only `resource`'s option"));
    }

    #[test]
    fn module_roots_stay_in_the_order_cargo_fmt_keeps() {
        let root = scaffolded("mod-order");
        for (kind, args) in [
            ("job", vec!["Zeta"]),
            ("job", vec!["Alpha"]),
            ("mailer", vec!["UserMailer"]),
            ("live", vec!["Ticker"]),
            ("mcp", vec![]),
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            run_generator(kind, &args, &root).unwrap();
        }
        let jobs = fs::read_to_string(root.join("src/jobs/mod.rs")).unwrap();
        let mods: Vec<&str> = jobs.lines().filter(|l| l.starts_with("pub mod")).collect();
        assert_eq!(mods, ["pub mod alpha;", "pub mod zeta;"]);
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        let mods: Vec<&str> = lib.lines().filter(|l| l.starts_with("pub mod")).collect();
        assert_eq!(
            mods,
            [
                "pub mod controllers;",
                "pub mod jobs;",
                "pub mod live;",
                "pub mod mailers;",
                "pub mod mcp;",
                "pub mod resources;"
            ]
        );
        fs::remove_dir_all(&root).ok();
    }

    /// Formats `src` the way `rustfmt` would (edition 2024, stdin to stdout). `None` where
    /// `rustfmt` is not installed.
    fn rustfmt_output(src: &str) -> Option<String> {
        wiring::rustfmt(src, None, "2024")
    }

    /// A new file follows the edition of the app, as `cargo fmt` does: the 2021 style edition
    /// sorts `use` lists differently from 2024. Skipped without `rustfmt`.
    #[test]
    fn write_files_formats_with_the_edition_of_the_app() {
        if rustfmt_output("").is_none() {
            eprintln!("rustfmt not installed; skipping");
            return;
        }
        let src = "use onrush::mcp::{Mcp, mcp_tool};\n";
        for (edition, want) in [
            ("2021", "use onrush::mcp::{mcp_tool, Mcp};\n"),
            ("2024", "use onrush::mcp::{Mcp, mcp_tool};\n"),
        ] {
            let root = std::env::temp_dir()
                .join(format!("rush-cli-edition-{edition}-{}", std::process::id()));
            fs::remove_dir_all(&root).ok();
            fs::create_dir_all(&root).unwrap();
            fs::write(
                root.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"x\"\nedition = \"{edition}\" # pinned\n\n[dependencies]\n"
                ),
            )
            .unwrap();
            write_files(&root, &[("src/lib.rs".to_string(), src.to_string())]).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("src/lib.rs")).unwrap(),
                want,
                "{edition}"
            );
            fs::remove_dir_all(&root).ok();
        }
        // No readable edition (a workspace-inherited one, or no manifest) is the scaffold's 2024.
        let root = std::env::temp_dir().join(format!("rush-cli-edition-ws-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nedition.workspace = true\n",
        )
        .unwrap();
        assert_eq!(app_edition(&root), "2024");
        fs::remove_file(root.join("Cargo.toml")).unwrap();
        assert_eq!(app_edition(&root), "2024");
        fs::remove_dir_all(&root).ok();
    }

    /// `--registration` takes three modes and refuses the rest.
    #[test]
    fn gen_auth_registration_flag_is_parsed_and_checked() {
        let root = scaffolded("registration-flag");
        for bad in [
            vec!["--registration".to_string()],
            vec!["--registration=sometimes".to_string()],
            vec![
                "--registration=open".to_string(),
                "--registration=closed".to_string(),
            ],
        ] {
            let err = gen_auth::cmd_gen_auth_at(&bad, || Ok(root.clone())).unwrap_err();
            assert!(err.contains("--registration"), "{err}");
        }
        assert!(
            !root.join("src/resources/user.rs").exists(),
            "a refusal writes nothing"
        );
        fs::remove_dir_all(&root).ok();
    }

    /// `--registration invite` writes the invite model, its tests and the mount of the
    /// invitation routes, and declares no `/register`. `closed` writes only the mount.
    #[test]
    fn gen_auth_registration_invite_and_closed_wire_the_modes() {
        let root = scaffolded("registration-invite");
        let (res, _) = quiet::capture(|| {
            gen_auth::cmd_gen_auth_at(
                &["--registration".to_string(), "invite".to_string()],
                || Ok(root.clone()),
            )
        });
        res.unwrap();
        let read = |p: &str| fs::read_to_string(root.join(p)).unwrap();
        let lib = read("src/lib.rs");
        assert!(lib.contains("Registration::InviteOnly"), "{lib}");
        assert!(lib.contains("invite_routes_with"), "{lib}");
        assert!(
            lib.contains("\"/invite\", \"/invite/{token}\", \"/invite/accept\";"),
            "{lib}"
        );
        assert!(
            !lib.contains("\"/register\""),
            "no /register is declared: {lib}"
        );
        assert!(read("src/resources/mod.rs").contains("pub mod invite;"));
        let invite = read("src/resources/invite.rs");
        assert!(invite.contains("impl InviteRecord for Invite"), "{invite}");
        assert!(invite.contains("#[policy(action = invite)]"), "{invite}");
        assert!(invite.contains("#[rush(actor)]"), "{invite}");
        let user = read("src/resources/user.rs");
        assert!(user.contains("async fn accept_invite"), "{user}");
        assert!(
            user.contains("auth::accept_invite::<crate::resources::invite::Invite>"),
            "{user}"
        );
        let tests = read("tests/user_auth.rs");
        assert!(tests.contains("async fn register_as"), "the closed helper");
        assert!(
            !tests.contains("rush:open-registration-only"),
            "no marker is left"
        );
        assert!(!tests.contains("async fn registration_validates_email_and_password"));
        assert!(read("tests/user_invites.rs").contains("there_is_no_sign_up_page"));
        fs::remove_dir_all(&root).ok();

        // Closed: the mount, no invite files, no `accept_invite`.
        let root = scaffolded("registration-closed");
        let (res, _) = quiet::capture(|| {
            gen_auth::cmd_gen_auth_at(&["--registration=closed".to_string()], || Ok(root.clone()))
        });
        res.unwrap();
        let lib = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(lib.contains("Registration::Closed"), "{lib}");
        assert!(!lib.contains("invite_routes_with"), "{lib}");
        assert!(!root.join("src/resources/invite.rs").exists());
        assert!(
            !fs::read_to_string(root.join("src/resources/user.rs"))
                .unwrap()
                .contains("accept_invite")
        );
        let tests = fs::read_to_string(root.join("tests/user_auth.rs")).unwrap();
        assert!(
            tests.contains("async fn there_is_no_sign_up_page"),
            "{tests}"
        );
        assert!(!tests.contains("__STRUCT_NAME__"), "{tests}");
        // The confirmation tests are gone, and so is their helper (no dead code warning).
        assert!(!tests.contains("fn confirm_token"), "{tests}");
        fs::remove_dir_all(&root).ok();
    }

    /// The default mode keeps the sign-up tests and leaves no marker comment in them.
    #[test]
    fn gen_auth_open_registration_keeps_the_sign_up_tests() {
        let root = scaffolded_with_auth("registration-open");
        let tests = fs::read_to_string(root.join("tests/user_auth.rs")).unwrap();
        assert!(tests.contains("async fn registration_validates_email_and_password"));
        assert!(!tests.contains("rush:open-registration-only"));
        assert!(!tests.contains("async fn register_as"));
        assert!(!root.join("src/resources/invite.rs").exists());
        fs::remove_dir_all(&root).ok();
    }

    /// `rush gen auth` is rustfmt-clean for the default model and for other names, whose
    /// length changes how rustfmt wraps the generated lines. Skipped without `rustfmt`.
    #[test]
    fn the_generated_auth_files_are_rustfmt_clean_for_several_names() {
        if rustfmt_output("").is_none() {
            eprintln!("rustfmt not installed; skipping");
            return;
        }
        for (name, mode) in [
            ("User", "open"),
            ("Account", "open"),
            ("Member", "open"),
            ("AdminUser", "open"),
            ("CustomerAccount", "open"),
            ("User", "invite"),
            ("StaffMember", "invite"),
            ("User", "closed"),
        ] {
            let root = scaffolded(&format!("rustfmt-auth-{name}-{mode}"));
            gen_auth::cmd_gen_auth_at(
                &[name.to_string(), format!("--registration={mode}")],
                || Ok(root.clone()),
            )
            .unwrap();
            let mut dirty = Vec::new();
            for file in app_files(&root).unwrap() {
                if !file.ends_with(".rs") {
                    continue;
                }
                let src = fs::read_to_string(root.join(&file)).unwrap();
                if rustfmt_output(&src).as_deref() != Some(src.as_str()) {
                    dirty.push(file);
                }
            }
            assert!(dirty.is_empty(), "{name}: rustfmt would change {dirty:?}");
            fs::remove_dir_all(&root).ok();
        }
    }

    /// `cargo fmt --check` right after generating finds nothing to change in any Rust file
    /// that the generators write: the wired files, the mod roots, the controllers, the
    /// resources and the tests. Skipped where `rustfmt` is not installed.
    #[test]
    fn the_generated_files_are_rustfmt_clean() {
        if rustfmt_output("").is_none() {
            eprintln!("rustfmt not installed; skipping");
            return;
        }
        let root = scaffolded("rustfmt");
        for (kind, args) in journey() {
            run_generator(kind, &args, &root).unwrap();
        }
        let mut dirty = Vec::new();
        for file in app_files(&root).unwrap() {
            if !file.ends_with(".rs") {
                continue;
            }
            let src = fs::read_to_string(root.join(&file)).unwrap();
            if rustfmt_output(&src).as_deref() != Some(src.as_str()) {
                dirty.push(file);
            }
        }
        assert!(dirty.is_empty(), "rustfmt would change: {dirty:?}");
        fs::remove_dir_all(&root).ok();
    }
}
