//! The `db` commands of the built blog binary (`blog db migrate`), as a deploy script runs
//! them: `RUSH_ENV=production`, no cookie secret, the pool variables of the environment.
//!
//! The commands connect through `blog::connect_repo` (the repo of the server), and they read
//! only `DATABASE_URL`: a migration serves no page, so it needs no `SECRET_KEY_BASE`.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Run the blog binary with `args` in an empty directory, with a clean environment.
fn blog(args: &[&str], env: &[(&str, &str)]) -> Output {
    let dir = onrush_test::unique_temp_dir("blog-db-cli");
    std::fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_blog"));
    cmd.args(args).current_dir(&dir);
    for key in [
        "RUSH_ENV",
        "SECRET_KEY_BASE",
        "SECRET_KEY_BASE_PREVIOUS",
        "DATABASE_URL",
        "DATABASE_POOL_SIZE",
        "DATABASE_POOL_TIMEOUT",
        "CARGO",
    ] {
        cmd.env_remove(key);
    }
    cmd.envs(env.iter().copied());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Every case here must stop on its own. A binary that serves instead would run
    // forever: kill it after a minute, so the assertion fails and the run does not hang.
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A migration command needs no cookie secret, also in production.
#[test]
fn db_status_in_production_needs_no_secret() {
    let out = blog(
        &["db", "status"],
        &[
            ("RUSH_ENV", "production"),
            ("DATABASE_URL", "sqlite:blog-db-cli.db"),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        !stderr(&out).contains("SECRET_KEY_BASE"),
        "{}",
        stderr(&out)
    );
}

/// Serving keeps the secret check: the same environment refuses to serve.
#[test]
fn serving_in_production_still_needs_the_secret() {
    let out = blog(
        &[],
        &[
            ("RUSH_ENV", "production"),
            ("DATABASE_URL", "sqlite:blog-db-cli.db"),
        ],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("SECRET_KEY_BASE"), "{}", stderr(&out));
}

/// A refusal before the command runs is one plain line, never `Internal(..)`.
#[test]
fn a_refusal_is_one_plain_line() {
    // Production with no `DATABASE_URL`: the throwaway default is refused.
    let out = blog(&["db", "migrate"], &[("RUSH_ENV", "production")]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(text.starts_with("error: "), "{text}");
    assert!(text.contains("DATABASE_URL"), "{text}");
    assert!(!text.contains("Internal"), "{text}");
    assert!(!text.contains("internal error"), "{text}");
    assert_eq!(text.trim_end().lines().count(), 1, "{text}");
}

/// The command reads the pool variables of the app: a bad one is named, in plain text.
#[test]
fn the_pool_variables_reach_the_db_commands() {
    let out = blog(
        &["db", "status"],
        &[
            ("DATABASE_URL", "sqlite:blog-db-cli.db"),
            ("DATABASE_POOL_SIZE", "many"),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stderr(&out);
    assert!(
        text.starts_with("error: DATABASE_POOL_SIZE must be a positive integer"),
        "{text}"
    );
    assert!(
        !text.contains("Internal") && !text.contains("internal error"),
        "{text}"
    );
    assert!(!text.contains("bad request"), "{text}");
}

/// The server reads the pool variables through `connect_repo` too: a bad one stops the boot
/// with the plain advice, not `BadRequest(..)`.
#[test]
fn a_bad_pool_variable_stops_the_server_with_plain_advice() {
    let out = blog(
        &[],
        &[
            ("RUSH_ENV", "development"),
            ("DATABASE_URL", "sqlite:blog-db-cli.db"),
            ("DATABASE_POOL_TIMEOUT", "5s"),
        ],
    );
    assert_refusal(
        &out,
        "DATABASE_POOL_TIMEOUT must be a whole number of seconds",
    );
    assert!(!stderr(&out).contains("BadRequest"), "{}", stderr(&out));
}

/// On PostgreSQL, a pool of one is refused by `db migrate` of the binary, as the docs say.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn db_migrate_refuses_a_pool_of_one_on_postgres() {
    let Ok(base) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping: TEST_DATABASE_URL is not set");
        return;
    };
    if !base.starts_with("postgres") {
        return;
    }
    let db = onrush_test::TestDatabase::create(&base).await;
    let url = db.url().to_string();
    let out = blog(
        &["db", "migrate"],
        &[
            ("RUSH_ENV", "production"),
            ("DATABASE_URL", &url),
            ("DATABASE_POOL_SIZE", "1"),
        ],
    );
    let text = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.starts_with("error: "), "{text}");
    assert!(text.contains("pool of at least 2"), "{text}");
    assert!(text.contains("DATABASE_POOL_SIZE"), "{text}");
    assert!(
        !text.contains("Internal") && !text.contains("internal error"),
        "{text}"
    );
    // A pool of two migrates (nothing to apply: the directory is empty).
    let ok = blog(
        &["db", "migrate"],
        &[
            ("RUSH_ENV", "production"),
            ("DATABASE_URL", &url),
            ("DATABASE_POOL_SIZE", "2"),
        ],
    );
    assert!(ok.status.success(), "{}", stderr(&ok));
}

/// A boot refusal prints one plain `error: <advice>` line and exits `1`, like a `db` refusal.
/// It shows no `Error: Internal(..)` report: that label means "report this".
fn assert_refusal(out: &Output, advice: &str) {
    let text = stderr(out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    // A boot that got as far as logging has log lines before it. The refusal is the last line.
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let last = lines.last().copied().unwrap_or_default();
    assert!(last.starts_with("error: "), "{text}");
    assert!(last.contains(advice), "{text}");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("error: ")).count(),
        1,
        "one refusal line: {text}"
    );
    assert!(
        !text.contains("Internal(")
            && !text.contains("internal error")
            && !text.contains("Error: "),
        "{text}"
    );
}

const GOOD_SECRET: &str = "k3j9f8s7d6a5q4w3e2r1t0y9u8i7o6p5a4s3d2f1";

#[test]
fn production_without_secret_is_one_error_line() {
    let out = blog(
        &[],
        &[
            ("RUSH_ENV", "production"),
            ("DATABASE_URL", "sqlite:blog-boot.db"),
        ],
    );
    assert_refusal(&out, "SECRET_KEY_BASE must be set in production");
}

#[test]
fn placeholder_secret_is_one_error_line() {
    let out = blog(
        &[],
        &[
            ("RUSH_ENV", "production"),
            ("DATABASE_URL", "sqlite:blog-boot.db"),
            ("SECRET_KEY_BASE", "changeme-changeme-changeme-changeme"),
        ],
    );
    assert_refusal(&out, "SECRET_KEY_BASE must be a non-placeholder secret");
}

#[test]
fn unknown_environment_is_one_error_line() {
    let out = blog(&[], &[("RUSH_ENV", "staging")]);
    assert_refusal(&out, "invalid RUSH_ENV");
}

#[test]
fn unknown_time_zone_is_one_error_line() {
    let out = blog(&[], &[("RUSH_TIME_ZONE", "Mars/Olympus")]);
    assert_refusal(&out, "RUSH_TIME_ZONE");
}

#[test]
fn bad_port_is_one_error_line() {
    let out = blog(&[], &[("PORT", "http")]);
    assert_refusal(&out, "invalid PORT");
}

#[test]
fn production_without_database_url_is_one_error_line() {
    let out = blog(
        &[],
        &[("RUSH_ENV", "production"), ("SECRET_KEY_BASE", GOOD_SECRET)],
    );
    assert_refusal(&out, "DATABASE_URL");
}

#[test]
fn a_bad_request_timeout_is_one_error_line() {
    let out = blog(
        &[],
        &[
            ("RUSH_ENV", "development"),
            ("DATABASE_URL", "sqlite:blog-boot.db"),
            ("RUSH_REQUEST_TIMEOUT", "soon"),
        ],
    );
    assert_refusal(&out, "RUSH_REQUEST_TIMEOUT");
}

#[test]
fn a_port_in_use_is_one_error_line() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port().to_string();
    let out = blog(
        &[],
        &[
            ("RUSH_ENV", "development"),
            ("DATABASE_URL", "sqlite:blog-boot.db"),
            ("BIND_IP", "127.0.0.1"),
            ("PORT", &port),
        ],
    );
    assert_refusal(&out, "could not bind 127.0.0.1");
}

/// A database that the app cannot open is the operator's to fix, not a bug of onrush: the
/// server and the `db` commands print one `error: could not connect to database: ..` line.
#[test]
fn an_unreachable_database_is_one_error_line() {
    let url = "sqlite:/nonexistent-onrush-dir/blog.db";
    let out = blog(&[], &[("RUSH_ENV", "development"), ("DATABASE_URL", url)]);
    assert_refusal(&out, "could not connect to database");
    let out = blog(
        &["db", "status"],
        &[("RUSH_ENV", "development"), ("DATABASE_URL", url)],
    );
    assert_refusal(&out, "could not connect to database");
}
