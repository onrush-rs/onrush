//! The two fixtures every suite in the workspace was hand-rolling: an in-memory
//! [`AppState`] and a scratch directory nothing else in the process can collide with.
//!
//! Both were copy-pasted a couple of dozen times before living here. Neither changes
//! what a test *asserts* — they only remove the boilerplate that stood between the
//! test name and the behaviour it pins.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use onrush_core::Config;
use onrush_orm::{Repo, RepoBuilder};
use onrush_pubsub::PubSub;
use onrush_web::AppState;

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

/// Start building the [`AppState`] a test runs against: a **private** in-memory
/// SQLite database, a [`Config::for_test`] config, and a fresh [`PubSub`].
///
/// Every call connects its own `sqlite::memory:` database, so two tests — even two
/// running in parallel in the same binary — never share a row. That per-test
/// isolation is the whole reason the fixture connects rather than caching.
///
/// ```
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let state = onrush_test::app_state().build().await;
/// # let _ = state;
/// # }
/// ```
///
/// Register the models the test touches — the repo rejects calls for a model that
/// was never registered, so this is not optional bookkeeping:
///
/// ```ignore
/// let state = onrush_test::app_state()
///     .register::<Post>()
///     .register::<Comment>()
///     .build()
///     .await;
/// ```
pub fn app_state() -> AppStateBuilder {
    AppStateBuilder::default()
}

/// Accumulates the models (and any config tweak) for [`app_state`], then connects.
pub struct AppStateBuilder {
    repo: RepoBuilder,
    config: Config,
}

impl Default for AppStateBuilder {
    fn default() -> Self {
        AppStateBuilder {
            repo: Repo::builder(),
            config: Config::for_test(),
        }
    }
}

impl AppStateBuilder {
    /// Register a model on the test repo — the same `.register::<M>()` a real
    /// `Repo::builder()` chain takes, callable any number of times (including zero,
    /// for a suite that only needs a connected repo).
    pub fn register<M: onrush_orm::toasty::schema::Model + 'static>(mut self) -> Self {
        self.repo = self.repo.register::<M>();
        self
    }

    /// Give actors roles on the test repo, as `Repo::builder().claims_from::<U>(read)` does for the
    /// app. A `TestClient::log_in(id)` actor then holds the roles that `read` builds from the
    /// stored user row.
    pub fn claims_from<U: onrush_orm::Resource>(
        mut self,
        read: fn(&U) -> onrush_core::Claims,
    ) -> Self {
        self.repo = self.repo.claims_from::<U>(read);
        self
    }

    /// Adjust the [`Config::for_test`] baseline before the state is built — e.g.
    /// `.config(|c| c.environment = Environment::Production)` for a suite that needs
    /// the hardened-cookie behaviour.
    pub fn config(mut self, edit: impl FnOnce(&mut Config)) -> Self {
        edit(&mut self.config);
        self
    }

    /// Connect the in-memory database, create the registered models' tables, and
    /// assemble the state.
    ///
    /// `sync_schema` runs unconditionally: it is idempotent, it is a no-op for a
    /// builder with no models registered, and forgetting it is the one way this
    /// fixture could hand back a state whose first query dies on a missing table.
    pub async fn build(self) -> AppState {
        let repo = self
            .repo
            .connect("sqlite::memory:")
            .await
            .expect("test repo could not connect to sqlite::memory:");
        repo.sync_schema()
            .await
            .expect("test repo could not sync its schema");
        AppState::new(&self.config, repo, PubSub::new())
    }
}

// ---------------------------------------------------------------------------
// Scratch directories
// ---------------------------------------------------------------------------

/// A path under the system temp dir that no other test — in this process or a
/// concurrent one — will pick.
///
/// The name carries `tag` (so a leftover directory names the test that made it), the
/// process id, a nanosecond timestamp, and a per-process counter; the last two are
/// what keep two calls with the *same* tag apart, whether they come from one test
/// looping or two threads racing.
///
/// The directory is **not** created. Callers differ on what they want there — a
/// tree, a single SQLite file, or a path that deliberately does not exist (the
/// "configured template dir is missing" tests) — so creation stays at the call site.
///
/// ```
/// let a = onrush_test::unique_temp_dir("scratch");
/// let b = onrush_test::unique_temp_dir("scratch");
/// assert_ne!(a, b);
/// ```
pub fn unique_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("onrush-{tag}-{}-{nanos}-{seq}", std::process::id()))
}

/// A scratch path under the system temp dir that **removes itself** when it drops, also when
/// the test panics.
///
/// It names the path like [`unique_temp_dir`] and does not create it either. Call
/// [`create`](Self::create) for a directory. On drop it removes the directory with everything in
/// it, or the file, and the `-wal`, `-shm` and `-journal` files that SQLite writes beside a
/// database file (also the `-rush-migrate.lock` of a migration). A path that does not exist is not an error.
///
/// Keep the guard alive as long as the test uses the path. A `static` never drops its value:
/// for a fixture of a `static`, use [`remove_at_exit`](Self::remove_at_exit).
///
/// ```
/// let dir = onrush_test::ScratchDir::create("scratch-guard").unwrap();
/// std::fs::write(dir.join("a.txt"), "x").unwrap();
/// let path = dir.to_path_buf();
/// drop(dir);
/// assert!(!path.exists());
/// ```
#[derive(Debug)]
pub struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    /// A guard for a new unique path. Nothing is created.
    pub fn new(tag: &str) -> Self {
        Self {
            path: unique_temp_dir(tag),
        }
    }

    /// A guard for a new unique path with the extension `ext`, for a database file such as
    /// `ScratchDir::file("orm-test", "sqlite")`. Nothing is created.
    pub fn file(tag: &str, ext: &str) -> Self {
        Self {
            path: unique_temp_dir(tag).with_extension(ext),
        }
    }

    /// A guard for a new unique directory, created with its parents.
    pub fn create(tag: &str) -> std::io::Result<Self> {
        let dir = Self::new(tag);
        std::fs::create_dir_all(&dir.path)?;
        Ok(dir)
    }

    /// The path that the guard owns.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keep the path until the test process exits, then remove it. Use it for a fixture that a
    /// `static` holds, such as the template directory of a `OnceLock`: a `static` never drops
    /// its value, so the guard alone would leave the path behind.
    ///
    /// The process removes the path when it ends normally (`exit` runs the hook). A process
    /// that a signal kills leaves it. Each process has its own path, so test processes that run
    /// at the same time (`cargo nextest`) never share a fixture.
    ///
    /// ```
    /// use std::sync::OnceLock;
    /// fn templates() -> &'static std::path::Path {
    ///     static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    ///     DIR.get_or_init(|| {
    ///         let dir = onrush_test::ScratchDir::create("my-templates").unwrap().remove_at_exit();
    ///         std::fs::write(dir.join("page.html"), "<p>{{ body }}</p>").unwrap();
    ///         dir
    ///     })
    /// }
    /// assert!(templates().join("page.html").exists());
    /// ```
    pub fn remove_at_exit(self) -> PathBuf {
        let path = self.path.clone();
        std::mem::forget(self);
        at_exit::register(path.clone());
        path
    }
}

/// Remove a scratch path: a directory with its files, or a file and the files that SQLite
/// (and the migration lock of `onrush-orm`) keep beside a database. Best effort: a path that
/// does not exist is not an error.
fn remove_scratch(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm", "-journal", "-rush-migrate.lock"] {
        let mut side = path.as_os_str().to_os_string();
        side.push(suffix);
        let _ = std::fs::remove_file(side);
    }
}

/// The paths of [`ScratchDir::remove_at_exit`], removed by a C `atexit` hook. Rust runs no
/// destructor for a `static`, but `exit` (also the one at the end of `main`) runs this hook.
mod at_exit {
    use std::path::PathBuf;
    use std::sync::{Mutex, Once, TryLockError};

    static PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static HOOK: Once = Once::new();

    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
    }

    extern "C" fn remove_all() {
        // `try_lock`: a thread that still holds the lock at exit must not hang the process.
        let paths = match PATHS.try_lock() {
            Ok(mut paths) => std::mem::take(&mut *paths),
            Err(TryLockError::Poisoned(poisoned)) => std::mem::take(&mut *poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => return,
        };
        for path in &paths {
            super::remove_scratch(path);
        }
    }

    pub(super) fn register(path: PathBuf) {
        HOOK.call_once(|| {
            // SAFETY: `atexit` is the C standard library function. It stores a plain function
            // pointer, and `remove_all` does not unwind: it only removes files.
            unsafe {
                atexit(remove_all);
            }
        });
        PATHS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(path);
    }
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        remove_scratch(&self.path);
    }
}

#[cfg(test)]
mod scratch_dir_tests {
    use super::ScratchDir;

    #[test]
    fn the_guard_removes_a_directory_with_its_files() {
        let dir = ScratchDir::create("guard-dir").unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        let path = dir.path().to_path_buf();
        assert!(path.exists());
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn the_guard_removes_a_database_file_and_its_side_files() {
        let db = ScratchDir::file("guard-file", "sqlite");
        std::fs::write(db.path(), "x").unwrap();
        let wal = db.path().with_extension("sqlite-wal");
        std::fs::write(&wal, "x").unwrap();
        let path = db.path().to_path_buf();
        drop(db);
        assert!(!path.exists());
        assert!(!wal.exists());
    }

    #[test]
    fn the_guard_removes_the_path_when_the_test_panics() {
        let dir = ScratchDir::create("guard-panic").unwrap();
        let path = dir.path().to_path_buf();
        let result = std::panic::catch_unwind(move || {
            let _held = dir;
            panic!("a failing test");
        });
        assert!(result.is_err());
        assert!(!path.exists());
    }

    /// A child process (this test binary, this test) makes a `remove_at_exit` directory and
    /// prints its path. The path must be gone once the child has exited.
    #[test]
    fn remove_at_exit_removes_the_path_when_the_process_exits() {
        const CHILD: &str = "ONRUSH_TEST_REMOVE_AT_EXIT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let dir = ScratchDir::create("guard-exit").unwrap().remove_at_exit();
            std::fs::write(dir.join("a.txt"), "x").unwrap();
            println!("SCRATCH={}", dir.display());
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fixtures::scratch_dir_tests::remove_at_exit_removes_the_path_when_the_process_exits",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let path = stdout
            .lines()
            .find_map(|l| l.split_once("SCRATCH=").map(|(_, path)| path))
            .unwrap_or_else(|| panic!("the child printed no path: {stdout}"));
        assert!(
            !std::path::Path::new(path).exists(),
            "{path} is left behind"
        );
    }

    #[test]
    fn a_missing_path_is_not_an_error() {
        let dir = ScratchDir::new("guard-missing");
        assert!(!dir.path().exists());
        drop(dir);
    }
}
