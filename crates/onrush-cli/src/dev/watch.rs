//! File watching for `rush dev`: turns filesystem events into debounced,
//! classified [`Change`]s.
//!
//! Scoped to a single onrush app (unlike a generic cargo-workspace watcher): the
//! app root plus everything under it, except `target/` and other hidden
//! entries — never watched at all, not merely filtered out afterward, see
//! [`watch_root_entries`] — plus, filtered from what *is* watched, common
//! editor temp files and the dev SQLite database. The scaffold's default
//! `DATABASE_URL` (`sqlite:rush.db`) resolves to a file that sits right in the
//! watched root, and SQLite writes to it on essentially every request, so
//! leaving it watched would rebuild the app the moment a single request came
//! in. That's enough for the scaffold's layout (`src/`, `templates/`,
//! `migrations/`, `Cargo.toml`) without a `.gitignore` parser.

use std::path::{Path, PathBuf};
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher, recommended_watcher};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

/// How long a burst of filesystem events must stay quiet before it's reported as
/// one [`Change`] — editors routinely fire more than one event per save (a
/// write, a rename, a metadata touch), and `cargo fmt`/a branch switch touches
/// many files at once.
const DEBOUNCE: Duration = Duration::from_millis(150);

/// What kind of change was observed — `rush dev`'s fork in the road: a template
/// edit needs no rebuild (minijinja's `AutoReloader` already re-reads it on the
/// next render — see `onrush_view::templating`), a Rust/manifest edit does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    /// Every changed path in the burst was under the templates directory.
    TemplateOnly,
    /// At least one path outside the templates directory changed — a rebuild is
    /// due, whether or not template files changed alongside it (this variant
    /// wins over `TemplateOnly` so a save touching both isn't mistaken for the
    /// fast path).
    Source,
}

/// Watches an onrush app's source tree and reports debounced, classified
/// changes.
pub struct SourceWatcher {
    // Kept alive only to keep the OS-level watch alive; dropping it stops
    // watching. Never read again after `start`.
    _watcher: RecommendedWatcher,
    debouncer: Debouncer,
}

impl SourceWatcher {
    /// Start watching `root` (the app's directory).
    pub fn start(root: &Path) -> notify::Result<Self> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let templates_dir = root.join("templates");
        let storage_dir = storage_dir(&root, std::env::var("RUSH_STORAGE_DIR").ok().as_deref());
        let (tx, rx) = mpsc::unbounded_channel();
        let mut watcher = recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            // Access events fire on mere reads (an editor or tool scanning the
            // tree) and never indicate a change worth rebuilding for.
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            for path in event.paths {
                let _ = tx.send(path);
            }
        })?;
        watch_root_entries(&mut watcher, &root)?;
        Ok(Self {
            _watcher: watcher,
            debouncer: Debouncer::new(rx, root, templates_dir).with_storage_dir(storage_dir),
        })
    }

    /// Wait for the next debounced, classified change. Cancel-safe.
    pub async fn changed(&mut self) -> Change {
        self.debouncer.changed().await
    }

    /// Point the template/source split at `dir`, replacing the `templates/`
    /// default [`start`](Self::start) begins with.
    ///
    /// The default is a guess — the scaffold's layout — and an app is free to
    /// render from anywhere. The running app knows the real answer, so `rush dev`
    /// asks it (`GET /__rush/dev/meta`) once it is up and calls this. Returns
    /// whether the directory actually changed, so the caller can report a
    /// correction once instead of on every restart.
    ///
    /// Deliberately a plain `&mut self` setter rather than a shared handle: the
    /// debouncer is owned by this struct and polled from `dev::run`'s `select!`,
    /// all on one task, so there is nothing here to lock against.
    pub fn set_templates_dir(&mut self, dir: PathBuf) -> bool {
        if self.debouncer.templates_dir == dir {
            return false;
        }
        self.debouncer.templates_dir = dir;
        true
    }

    /// The directory currently treated as the template root — the `templates/`
    /// default until [`set_templates_dir`](Self::set_templates_dir) says otherwise.
    pub fn templates_dir(&self) -> &Path {
        &self.debouncer.templates_dir
    }
}

/// Watch every direct child of `root` individually — recursively for
/// directories, as a single file otherwise — skipping `target/` and hidden
/// entries entirely, rather than watching `root` recursively and filtering
/// their events out afterward.
///
/// Cargo writes to `target/` constantly while a build runs (object files,
/// fingerprints, the very executable `build::BuildTask` waits for), and a
/// recursive watch on the whole root would keep resetting [`Debouncer`]'s
/// quiet window on every one of those writes — exactly while a build is in
/// flight, i.e. exactly when a concurrent source save most needs its own
/// debounce window to close cleanly rather than being kept open by unrelated
/// churn it was never meant to observe.
fn watch_root_entries(watcher: &mut RecommendedWatcher, root: &Path) -> notify::Result<()> {
    for (path, mode) in entries_to_watch(root) {
        watcher.watch(&path, mode)?;
    }
    Ok(())
}

/// The pure decision behind [`watch_root_entries`]: which of `root`'s direct
/// entries to watch, and recursively or not. Split out so it's unit-testable
/// against a real directory listing without registering (or, on failure,
/// half-registering) any actual OS-level watch — `watch_root_entries` is a
/// thin loop over this.
///
/// If `root` itself can't be listed, falls back to naming `root` itself
/// (recursively) so the caller's `watcher.watch` gets the same chance to fail
/// — and report why — that it always did before this split.
fn entries_to_watch(root: &Path) -> Vec<(PathBuf, RecursiveMode)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return vec![(root.to_path_buf(), RecursiveMode::Recursive)];
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            if name == "target" || name.to_string_lossy().starts_with('.') {
                return None;
            }
            let path = entry.path();
            let mode = if path.is_dir() {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            Some((path, mode))
        })
        .collect()
}

/// Debounces a stream of raw path-change events into classified [`Change`]s.
///
/// Split out from [`SourceWatcher`] (which feeds it from a real OS file watcher)
/// so the timing and classification are unit-testable with
/// `tokio::time::pause`/a synthetic sender, with no real filesystem or debounce
/// delay involved.
struct Debouncer {
    events: mpsc::UnboundedReceiver<PathBuf>,
    root: PathBuf,
    templates_dir: PathBuf,
    /// Where the app's `LocalStorage` writes uploads. Every upload would
    /// otherwise look like a source edit and rebuild-and-restart the app.
    storage_dir: PathBuf,
    /// Paths collected so far for the burst currently being debounced, or empty
    /// between bursts. Living here rather than as a local in [`changed`](Self::changed)
    /// is what makes that method cancel-safe: `changed`'s caller is `dev::run`'s
    /// `tokio::select!`, which drops this future's every poll that loses to
    /// another ready branch — including, routinely, the build-finished branch
    /// while a burst's debounce window is still open. `mpsc::Receiver::recv` is
    /// itself cancel-safe (a message is never removed from the channel by a
    /// poll that doesn't complete), but that guarantee only covers messages
    /// still *in* the channel — it says nothing about ones already `recv`'d
    /// into a local `Vec` that then gets dropped along with the cancelled
    /// future. Keeping the accumulator on `self` instead means a save collected
    /// moments before cancellation is still sitting right here on the next
    /// call, not lost.
    pending: Vec<PathBuf>,
    /// When the debounce window currently open for `pending` closes, or `None`
    /// between bursts. Stored as an absolute [`Instant`] on `self` for the same
    /// cancel-safety reason as `pending`: a `changed()` poll that loses
    /// `select!` to another ready branch gets dropped mid-window, and if the
    /// *next* call re-armed a fresh `DEBOUNCE`-long timeout from its own start
    /// instead of resuming this deadline, a `select!` loop that cancels
    /// `changed()` more often than every `DEBOUNCE` (e.g. a build streaming
    /// output while a save lands) could keep pushing the deadline out
    /// indefinitely and never report the burst at all.
    deadline: Option<Instant>,
}

impl Debouncer {
    fn new(
        events: mpsc::UnboundedReceiver<PathBuf>,
        root: PathBuf,
        templates_dir: PathBuf,
    ) -> Self {
        Self {
            events,
            storage_dir: storage_dir(&root, None),
            root,
            templates_dir,
            pending: Vec::new(),
            deadline: None,
        }
    }

    fn with_storage_dir(mut self, dir: PathBuf) -> Self {
        self.storage_dir = dir;
        self
    }

    /// Cancel-safe: see the [`pending`](Self::pending)/[`deadline`](Self::deadline)
    /// field docs for why.
    async fn changed(&mut self) -> Change {
        loop {
            if self.pending.is_empty() {
                match self.events.recv().await {
                    Some(path) => {
                        self.pending.push(path);
                        // A fresh burst starts a fresh window.
                        self.deadline = Some(Instant::now() + DEBOUNCE);
                    }
                    // The sender lives in the watcher's callback, so this can
                    // only happen once the watcher itself has been dropped —
                    // nothing left to report, ever.
                    None => std::future::pending().await,
                }
            }
            // Keep collecting until the burst goes quiet for `DEBOUNCE` — each
            // new path re-arms the window `DEBOUNCE` out from now, so a steady
            // trickle of events (an editor's several-events-per-save, `cargo
            // fmt` touching many files at once) keeps extending it rather than
            // splitting into several reported changes. The deadline itself
            // lives on `self` (not a local re-computed from `DEBOUNCE` on every
            // call), so a `changed()` cancelled and resumed mid-window resumes
            // this same deadline instead of getting a fresh `DEBOUNCE` from the
            // resume point.
            loop {
                let deadline = self
                    .deadline
                    .expect("set above whenever pending is non-empty");
                match timeout_at(deadline, self.events.recv()).await {
                    Ok(Some(path)) => {
                        self.pending.push(path);
                        self.deadline = Some(Instant::now() + DEBOUNCE);
                    }
                    Ok(None) => break, // watcher dropped — report what we have
                    Err(_) => break,   // window closed quietly
                }
            }
            self.deadline = None;
            let mut paths = std::mem::take(&mut self.pending);
            paths.retain(|p| !in_storage(p, &self.storage_dir, &self.root));
            // Read `.gitignore` for each burst: it may have changed since the last one.
            let gitignore = gitignore_matcher(&self.root);
            paths.retain(|p| !is_gitignored(&gitignore, p));
            if let Some(change) = classify(&paths, &self.root, &self.templates_dir) {
                return change;
            }
            // Every path in this burst was ignored (e.g. only `.git`/`target`
            // churn) — loop back and wait for the next one instead of reporting
            // a change nobody should rebuild for. `pending` is already empty
            // (taken above), so this restarts a fresh burst.
        }
    }
}

/// The directory the app's `LocalStorage` writes to: `RUSH_STORAGE_DIR` (`env`)
/// when set and non-blank, else `storage/`. A relative value resolves against the
/// app root, which is the app's working directory under `rush dev`.
fn storage_dir(root: &Path, env: Option<&str>) -> PathBuf {
    match env.map(str::trim) {
        Some(dir) if !dir.is_empty() => root.join(dir), // absolute `dir` replaces root
        _ => root.join("storage"),
    }
}

/// Whether `path` is an upload under `storage`. A storage dir that is the app
/// root or one of its ancestors (`RUSH_STORAGE_DIR=.`) would swallow every
/// source edit, so it filters nothing: restarting on uploads is noisy, a dev
/// loop that never rebuilds is broken.
fn in_storage(path: &Path, storage: &Path, root: &Path) -> bool {
    path.starts_with(storage) && !root.starts_with(storage)
}

/// Classify a debounced burst of paths, or `None` if every one of them was
/// [`ignored`]. [`Change::Source`] wins the moment any relevant path isn't under
/// `templates_dir`.
fn classify(paths: &[PathBuf], root: &Path, templates_dir: &Path) -> Option<Change> {
    let mut saw_relevant = false;
    for path in paths {
        if ignored(path, root) {
            continue;
        }
        saw_relevant = true;
        if !path.starts_with(templates_dir) {
            return Some(Change::Source);
        }
    }
    saw_relevant.then_some(Change::TemplateOnly)
}

/// Whether a changed `path` under `root` should be ignored: the cargo target
/// directory, `.git` and other hidden entries, `*.log` files, and common editor temp files.
fn ignored(path: &Path, root: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return true; // outside the watched root — shouldn't happen, but not ours
    };
    if rel.as_os_str().is_empty() {
        return true; // the root directory itself
    }
    for component in rel.components() {
        let name = component.as_os_str().to_string_lossy();
        if name == "target" {
            return true; // cargo writes here throughout a build — don't feed on it
        }
        if name.starts_with('.') {
            return true; // .git, .idea, .DS_Store, editor swap directories, …
        }
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            is_editor_temp(name) || is_database_file(name) || is_runtime_lock_file(name)
        })
}

/// The `.gitignore` of the app root (and `.git/info/exclude`) as a matcher.
/// A missing or unreadable file gives an empty matcher that ignores nothing.
fn gitignore_matcher(root: &Path) -> ignore::gitignore::Gitignore {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(root);
    // `add` returns the error of a bad line; a partly bad file still applies.
    let _ = builder.add(root.join(".gitignore"));
    let _ = builder.add(root.join(".git").join("info").join("exclude"));
    builder
        .build()
        .unwrap_or_else(|_| ignore::gitignore::Gitignore::empty())
}

/// Whether the app's `.gitignore` excludes `path` or one of its parent directories.
/// A file that git ignores is not a build input, so it must not restart the app.
fn is_gitignored(matcher: &ignore::gitignore::Gitignore, path: &Path) -> bool {
    path.starts_with(matcher.path())
        && matcher
            .matched_path_or_any_parents(path, path.is_dir())
            .is_ignore()
}

/// Editor write patterns that land next to the file being edited, outside any
/// dotfile/dotdir convention.
fn is_editor_temp(name: &str) -> bool {
    name.ends_with('~') // backup copies (vim, emacs)
        || name == "4913" // vim's write-permission probe
        || (name.starts_with('#') && name.ends_with('#')) // emacs autosave
        || name.contains("___jb_") // JetBrains safe-write temps
        || name.ends_with(".log") // `rush dev > dev.log` inside the app dir
}

/// The default `DATABASE_URL` (`sqlite:rush.db`) resolves to a file sitting
/// right in the app root — i.e. inside the watched tree — and SQLite writes to
/// it (plus its `-wal`/`-shm`/`-journal` sidecar files) on essentially every
/// request once the app is up. Without this exclusion `rush dev` would rebuild
/// itself the moment a single request hit the running app; caught by hand
/// against a real scaffolded app, not guessed.
fn is_database_file(name: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".db",
        ".db-wal",
        ".db-shm",
        ".db-journal",
        ".sqlite",
        ".sqlite-wal",
        ".sqlite-shm",
        ".sqlite-journal",
        ".sqlite3",
        ".sqlite3-wal",
        ".sqlite3-shm",
        ".sqlite3-journal",
    ];
    SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// Runtime lock files — an app's own mutual-exclusion sidecars, not build inputs.
///
/// Same class of problem as [`is_database_file`], and the reason that list alone
/// wasn't enough: an app that guards its SQLite file against a second writer
/// takes the lock on a *separate* path beside the database (one app writes a
/// `writer.lock` sibling), and creates and writes it on **every boot**. Under
/// the default `DATABASE_URL` that file lands in the app root, so watching it
/// means the app's own startup retriggers the build that started it: `rush dev`
/// rebuilds forever, at whatever rate a debounced build-and-restart cycle
/// allows, without a single source edit. Measured at 232 restarts in 90 seconds
/// against a real app before this exclusion; a `touch` of the lock alone is
/// enough to reproduce one rebuild.
///
/// The suffix is matched rather than the exact name because the lock's name is
/// the app's choice, not the framework's — nothing in onrush puts it there.
///
/// **`Cargo.lock` is deliberately still watched.** It is the one `.lock` in a
/// Rust app that is a genuine build input: a dependency change has to rebuild,
/// and ignoring it would trade this bug for a staler and much more confusing one
/// (an edit that visibly does nothing).
fn is_runtime_lock_file(name: &str) -> bool {
    name != "Cargo.lock" && name.ends_with(".lock")
}

#[cfg(test)]
mod entries_to_watch_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fresh, uniquely-named scratch directory under the OS temp dir — real
    /// filesystem, no new dev-dependency, unique per call so parallel test
    /// threads don't collide.
    fn scratch_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "rush-dev-watch-test-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("can create a scratch dir under the OS temp dir");
        dir
    }

    /// The blocker this guards: `target/` (and hidden entries) must never be
    /// *named as something to watch* in the first place — not merely filtered
    /// out of events after the fact — because cargo's constant writes there
    /// during a build were resetting `Debouncer`'s quiet window for the whole
    /// watched tree, including unrelated source saves made while a build was
    /// running.
    #[test]
    fn skips_target_and_hidden_entries_watches_the_rest() {
        let root = scratch_dir("filter");
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();

        let names: Vec<String> = entries_to_watch(&root)
            .iter()
            .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert!(
            !names.contains(&"target".to_string()),
            "target/ must not be watched at all: {names:?}"
        );
        assert!(
            !names.contains(&".git".to_string()),
            "hidden entries must not be watched: {names:?}"
        );
        assert!(names.contains(&"src".to_string()));
        assert!(names.contains(&"Cargo.toml".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn directories_are_recursive_files_are_not() {
        let root = scratch_dir("modes");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();

        let watched = entries_to_watch(&root);
        let mode_of = |suffix: &str| {
            watched
                .iter()
                .find(|(path, _)| path.ends_with(suffix))
                .unwrap_or_else(|| panic!("expected {suffix} to be watched, got {watched:?}"))
                .1
        };
        assert_eq!(mode_of("src"), RecursiveMode::Recursive);
        assert_eq!(mode_of("Cargo.toml"), RecursiveMode::NonRecursive);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_root_falls_back_to_naming_the_root_itself() {
        // A root that doesn't exist can't be `read_dir`'d — the caller's
        // `watcher.watch` should still get a path to try (and fail on, with a
        // real error naming it) rather than `entries_to_watch` silently
        // returning nothing.
        let scratch = scratch_dir("missing");
        let root = scratch.join("does-not-exist");
        assert_eq!(
            entries_to_watch(&root),
            vec![(root.clone(), RecursiveMode::Recursive)]
        );
        std::fs::remove_dir_all(&scratch).ok();
    }
}

#[cfg(test)]
mod ignored_tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn ignores_the_target_directory() {
        assert!(ignored(&p("/app/target/debug/app"), &p("/app")));
    }

    #[test]
    fn ignores_hidden_entries() {
        assert!(ignored(&p("/app/.git/HEAD"), &p("/app")));
        assert!(ignored(&p("/app/.DS_Store"), &p("/app")));
        assert!(ignored(&p("/app/src/.main.rs.swp"), &p("/app")));
    }

    #[test]
    fn ignores_log_files() {
        assert!(ignored(&p("/app/dev.log"), &p("/app")));
        assert!(ignored(&p("/app/logs/server.log"), &p("/app")));
    }

    #[test]
    fn gitignored_paths_are_not_build_inputs() {
        let dir = std::env::temp_dir().join(format!("rush-watch-gi-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        std::fs::write(dir.join(".gitignore"), "/tmp/\n*.out\n").unwrap();
        let matcher = gitignore_matcher(&dir);
        assert!(is_gitignored(&matcher, &dir.join("tmp/x.rs")));
        assert!(is_gitignored(&matcher, &dir.join("src/run.out")));
        assert!(!is_gitignored(&matcher, &dir.join("src/main.rs")));
        assert!(!is_gitignored(&matcher, Path::new("/elsewhere/x.out")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ignores_editor_temp_files() {
        assert!(ignored(&p("/app/src/main.rs~"), &p("/app")));
        assert!(ignored(&p("/app/src/4913"), &p("/app")));
        assert!(ignored(&p("/app/src/#main.rs#"), &p("/app")));
        assert!(ignored(&p("/app/src/main.rs.___jb_tmp___"), &p("/app")));
    }

    /// Regression: the default `DATABASE_URL` (`sqlite:rush.db`) sits right in
    /// the app root, so without this exclusion the very first request served
    /// after `rush dev` started (SQLite touching the file) rebuilds the app —
    /// reproduced by hand against a real scaffolded app before this fix.
    #[test]
    fn ignores_the_dev_sqlite_database_and_its_sidecar_files() {
        assert!(ignored(&p("/app/rush.db"), &p("/app")));
        assert!(ignored(&p("/app/rush.db-wal"), &p("/app")));
        assert!(ignored(&p("/app/rush.db-shm"), &p("/app")));
        assert!(ignored(&p("/app/rush.db-journal"), &p("/app")));
        assert!(ignored(&p("/app/dev.sqlite3"), &p("/app")));
        assert!(ignored(&p("/app/dev.sqlite3-wal"), &p("/app")));
    }

    /// Regression: an app's writer-lock sidecar is written on every boot, so
    /// watching it makes `rush dev` rebuild in a loop with nothing edited —
    /// the app's own startup retriggering the build that started it. See
    /// [`is_runtime_lock_file`].
    #[test]
    fn ignores_an_apps_runtime_lock_file() {
        assert!(ignored(&p("/app/writer.lock"), &p("/app")));
        assert!(ignored(&p("/app/db/writer.lock"), &p("/app")));
        assert!(ignored(
            &p("/app/whatever-the-app-called-it.lock"),
            &p("/app")
        ));
    }

    /// ...but NOT `Cargo.lock`, which is a real build input: a dependency change
    /// must still rebuild. Ignoring it would trade a rebuild loop for an edit
    /// that silently does nothing.
    #[test]
    fn still_watches_cargo_lock() {
        assert!(!ignored(&p("/app/Cargo.lock"), &p("/app")));
    }

    #[test]
    fn ignores_the_root_itself() {
        assert!(ignored(&p("/app"), &p("/app")));
    }

    #[test]
    fn watches_ordinary_source_and_template_files() {
        assert!(!ignored(&p("/app/src/main.rs"), &p("/app")));
        assert!(!ignored(&p("/app/Cargo.toml"), &p("/app")));
        assert!(!ignored(&p("/app/templates/home.html"), &p("/app")));
        assert!(!ignored(
            &p("/app/migrations/20240101_init.sql"),
            &p("/app")
        ));
    }
}

#[cfg(test)]
mod storage_dir_tests {
    use super::*;

    #[test]
    fn defaults_to_storage_under_the_root() {
        assert_eq!(
            storage_dir(Path::new("/app"), None),
            Path::new("/app/storage")
        );
        assert_eq!(
            storage_dir(Path::new("/app"), Some("  ")),
            Path::new("/app/storage")
        );
    }

    #[test]
    fn honours_a_relative_or_absolute_env_value() {
        assert_eq!(
            storage_dir(Path::new("/app"), Some("data/up")),
            Path::new("/app/data/up")
        );
        assert_eq!(
            storage_dir(Path::new("/app"), Some("/var/up")),
            Path::new("/var/up")
        );
    }

    #[test]
    fn a_storage_dir_at_or_above_the_root_filters_nothing() {
        let root = Path::new("/srv/app");
        let src = Path::new("/srv/app/src/main.rs");
        for env in [".", "./", "/srv/app", "/srv", ".."] {
            let storage = storage_dir(root, Some(env));
            assert!(!in_storage(src, &storage, root), "env {env:?}");
        }
        let inside = storage_dir(root, None);
        assert!(in_storage(
            Path::new("/srv/app/storage/a.png"),
            &inside,
            root
        ));
        assert!(!in_storage(src, &inside, root));
    }

    #[tokio::test(start_paused = true)]
    async fn uploads_under_the_storage_dir_report_no_change() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut d = Debouncer::new(rx, PathBuf::from("/app"), PathBuf::from("/app/templates"));
        tx.send(PathBuf::from("/app/storage/ab/cover.png")).unwrap();
        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();
        assert_eq!(d.changed().await, Change::Source);
        // Storage alone never resolves: nothing else arrives, so `changed` stays pending.
        tx.send(PathBuf::from("/app/storage/cover.png")).unwrap();
        let waited = tokio::time::timeout(Duration::from_secs(5), d.changed()).await;
        assert!(waited.is_err(), "a storage write must not be reported");
    }
}

#[cfg(test)]
mod templates_dir_tests {
    use super::*;

    /// A watcher without touching the filesystem — `SourceWatcher::start` binds a
    /// real OS watch, which this has no use for: the template/source split is a
    /// pure property of the debouncer's configured directory.
    fn debouncer_for(root: &str, templates: &str) -> Debouncer {
        let (_tx, rx) = mpsc::unbounded_channel();
        Debouncer::new(rx, PathBuf::from(root), PathBuf::from(templates))
    }

    /// The point of asking the running app: an app that renders from somewhere
    /// other than `templates/` must get the no-rebuild path for its own
    /// directory, and the stale default must stop claiming it.
    #[test]
    fn retargeting_moves_the_fast_path_to_the_new_directory() {
        let mut d = debouncer_for("/app", "/app/templates");
        d.templates_dir = PathBuf::from("/app/tpl");

        assert_eq!(
            classify(
                &[PathBuf::from("/app/tpl/home.html")],
                &PathBuf::from("/app"),
                &d.templates_dir
            ),
            Some(Change::TemplateOnly),
            "an edit under the app's real templates dir must not rebuild"
        );
        assert_eq!(
            classify(
                &[PathBuf::from("/app/templates/home.html")],
                &PathBuf::from("/app"),
                &d.templates_dir
            ),
            Some(Change::Source),
            "the abandoned default is just another directory now"
        );
    }

    /// `set_templates_dir` reports whether it moved anything, so `dev::run` can
    /// print the correction once instead of on every restart — the probe re-runs
    /// each time the app comes up.
    #[test]
    fn setting_the_same_directory_twice_reports_no_change_the_second_time() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut w = SourceWatcher {
            _watcher: recommended_watcher(|_| {}).expect("watcher"),
            debouncer: Debouncer::new(rx, PathBuf::from("/app"), PathBuf::from("/app/templates")),
        };
        assert!(
            w.set_templates_dir(PathBuf::from("/app/tpl")),
            "first call moves it"
        );
        assert!(
            !w.set_templates_dir(PathBuf::from("/app/tpl")),
            "second call is a no-op"
        );
        assert_eq!(w.templates_dir(), Path::new("/app/tpl"));
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    fn root() -> PathBuf {
        PathBuf::from("/app")
    }

    fn templates() -> PathBuf {
        PathBuf::from("/app/templates")
    }

    #[test]
    fn all_template_paths_classify_as_template_only() {
        let paths = [
            PathBuf::from("/app/templates/home.html"),
            PathBuf::from("/app/templates/posts/index.html"),
        ];
        assert_eq!(
            classify(&paths, &root(), &templates()),
            Some(Change::TemplateOnly)
        );
    }

    #[test]
    fn any_non_template_path_classifies_as_source() {
        let paths = [PathBuf::from("/app/src/main.rs")];
        assert_eq!(
            classify(&paths, &root(), &templates()),
            Some(Change::Source)
        );
    }

    #[test]
    fn a_mixed_burst_is_source_even_with_a_template_change_alongside() {
        let paths = [
            PathBuf::from("/app/templates/home.html"),
            PathBuf::from("/app/src/main.rs"),
        ];
        assert_eq!(
            classify(&paths, &root(), &templates()),
            Some(Change::Source)
        );
    }

    #[test]
    fn an_all_ignored_burst_classifies_as_nothing() {
        let paths = [
            PathBuf::from("/app/target/debug/app"),
            PathBuf::from("/app/.git/HEAD"),
        ];
        assert_eq!(classify(&paths, &root(), &templates()), None);
    }

    #[test]
    fn ignored_paths_in_an_otherwise_relevant_burst_dont_change_the_verdict() {
        let paths = [
            PathBuf::from("/app/target/debug/app"),
            PathBuf::from("/app/templates/home.html"),
        ];
        assert_eq!(
            classify(&paths, &root(), &templates()),
            Some(Change::TemplateOnly)
        );
    }
}

#[cfg(test)]
mod debouncer_tests {
    use super::*;

    fn debouncer() -> (mpsc::UnboundedSender<PathBuf>, Debouncer) {
        let (tx, rx) = mpsc::unbounded_channel();
        let root = PathBuf::from("/app");
        let templates_dir = root.join("templates");
        (tx, Debouncer::new(rx, root, templates_dir))
    }

    /// Editors routinely fire several events for one save; they must collapse
    /// into a single reported change, not one per event.
    #[tokio::test(start_paused = true)]
    async fn a_burst_of_events_collapses_into_one_change() {
        let (tx, mut deb) = debouncer();
        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();
        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();
        tx.send(PathBuf::from("/app/src/lib.rs")).unwrap();
        assert_eq!(deb.changed().await, Change::Source);
    }

    /// Once a burst's debounce window has closed (proven by `changed` actually
    /// returning), a fresh send starts a fresh burst rather than staying merged
    /// with the first one forever.
    #[tokio::test(start_paused = true)]
    async fn separate_calls_after_the_window_closes_are_separate_bursts() {
        let (tx, mut deb) = debouncer();
        tx.send(PathBuf::from("/app/templates/home.html")).unwrap();
        assert_eq!(deb.changed().await, Change::TemplateOnly);

        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();
        assert_eq!(deb.changed().await, Change::Source);
    }

    /// A burst that's entirely ignored paths must not be reported at all — the
    /// call keeps waiting until a real change arrives.
    #[tokio::test(start_paused = true)]
    async fn an_all_ignored_burst_is_skipped_for_the_next_real_one() {
        let (tx, mut deb) = debouncer();
        tx.send(PathBuf::from("/app/target/debug/app")).unwrap();
        tx.send(PathBuf::from("/app/.git/HEAD")).unwrap();
        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();
        // All three arrive in one debounce window (nothing paced them apart),
        // so this also proves the ignored paths don't affect the verdict once a
        // relevant one shows up in the same burst.
        assert_eq!(deb.changed().await, Change::Source);
    }

    /// The blocker this guards: `changed()` is `dev::run`'s `select!` arm, so
    /// every poll that loses to another ready branch drops its future —
    /// routinely, since the build-finished arm is checked every iteration too.
    /// A path already pulled off the channel during that poll must not vanish
    /// with it. Mirrors `dev::run`'s actual `select!` shape (a `changed()` arm
    /// alongside another that's already ready) rather than reasoning about the
    /// property in the abstract.
    #[tokio::test(start_paused = true)]
    async fn a_save_survives_the_select_loop_choosing_another_branch() {
        let (tx, mut deb) = debouncer();
        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();

        // `biased` makes the poll order deterministic: `deb.changed()` (branch
        // 0) is always polled first. It pulls the one path sent above into its
        // `pending` field and then blocks on the (still-open) debounce window,
        // returning `Pending` — at which point the already-ready `async {}`
        // wins and `deb.changed()`'s future is dropped mid-window, exactly as
        // it would be if the build-finished arm had resolved instead.
        tokio::select! {
            biased;
            _ = deb.changed() => panic!("the debounce window should still be open"),
            _ = async {} => {}
        }

        // The save must not have been lost: the next call still reports it,
        // rather than hanging forever or reporting `TemplateOnly`/nothing.
        assert_eq!(deb.changed().await, Change::Source);
    }

    /// The same cancellation can happen more than once in a row before the
    /// window ever gets a clear run to close — every dropped poll must still
    /// leave the collected paths intact for the next one.
    #[tokio::test(start_paused = true)]
    async fn a_save_survives_several_cancellations_in_a_row() {
        let (tx, mut deb) = debouncer();
        tx.send(PathBuf::from("/app/templates/home.html")).unwrap();

        for _ in 0..3 {
            tokio::select! {
                biased;
                _ = deb.changed() => panic!("the debounce window should still be open"),
                _ = async {} => {}
            }
        }

        assert_eq!(deb.changed().await, Change::TemplateOnly);
    }

    /// The `deadline` field's whole reason for existing: a `changed()` call
    /// cancelled and resumed must pick up the *same* debounce deadline, not
    /// arm a fresh `DEBOUNCE`-long one from wherever it happened to resume.
    /// Without this, a `select!` loop that cancels `changed()` more often than
    /// every `DEBOUNCE` (a build streaming its own output while a save lands,
    /// say) could keep pushing the window out indefinitely and never report
    /// the burst.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_call_resumes_the_same_deadline_instead_of_arming_a_fresh_window() {
        let (tx, mut deb) = debouncer();
        tx.send(PathBuf::from("/app/src/main.rs")).unwrap();

        // Poll once — cancelled immediately, at virtual time 0 — which is
        // what pulls the path off the channel and sets the deadline to
        // `0 + DEBOUNCE`.
        tokio::select! {
            biased;
            _ = deb.changed() => panic!("window should still be open"),
            _ = async {} => {}
        }

        // Advance to just short of that deadline, cancelling again partway
        // through — a second dropped poll, well inside the original window.
        tokio::time::advance(DEBOUNCE - Duration::from_millis(10)).await;
        tokio::select! {
            biased;
            _ = deb.changed() => panic!("window should still be open"),
            _ = async {} => {}
        }

        // Advance past the *original* deadline. If either call above had
        // reset the window to a fresh DEBOUNCE from its own resume point
        // instead of resuming the one deadline set on the very first path,
        // the window would still be open here.
        tokio::time::advance(Duration::from_millis(20)).await;
        let resolved = tokio::time::timeout(Duration::from_millis(1), deb.changed()).await;
        assert_eq!(
            resolved.expect("the window should already be closed"),
            Change::Source
        );
    }
}
