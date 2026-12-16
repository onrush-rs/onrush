//! Compiling the app in the background for `rush dev`.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A `cargo build` that failed. Cargo's own diagnostics already printed to the
/// terminal as they streamed in (see [`run`]), so there is nothing left to
/// carry here.
#[derive(Debug, PartialEq, Eq)]
pub struct BuildFailed;

/// An in-flight build, running as a background task.
///
/// A rebuild triggered while one is already running must not spawn a second
/// `cargo build` alongside it, nor leave the stale one compiling in the
/// background — [`cancel`](Self::cancel) is how `dev::rebuild` guarantees that:
/// it signals [`run`] to kill and *actually reap* the underlying `cargo` child
/// (not merely start a kill and move on — see `cancel`'s own doc) before a
/// fresh [`BuildTask::spawn`] replaces it.
pub struct BuildTask {
    handle: JoinHandle<Result<PathBuf, BuildFailed>>,
    /// Tells [`run`] to stop cooperatively — see [`cancel`](Self::cancel).
    /// `None` once [`cancel`](Self::cancel) has already taken and used it (it
    /// consumes `self`, so this only ever happens once).
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl BuildTask {
    /// Start a build in the background.
    pub fn spawn(root: PathBuf, package: Option<String>, cargo_flags: Vec<String>) -> Self {
        Self::spawn_command(build_command(&root, package.as_deref(), &cargo_flags))
    }

    /// [`spawn`](Self::spawn), parameterized on the `Command` to run — the test
    /// seam: a test substitutes a stand-in process for `cargo build` to check
    /// [`cancel`](Self::cancel)'s process-killing behavior without a real
    /// (slow) compile.
    fn spawn_command(cmd: Command) -> Self {
        Self::spawn_command_inner(cmd, None)
    }

    /// [`spawn_command`](Self::spawn_command), additionally wired to report
    /// over `reaped` the instant [`run`]'s own cancel branch finishes its
    /// `child.wait().await` — see
    /// `tests::cancel_does_not_return_before_runs_own_reap_completes` for why
    /// this exists: it lets that test observe the reap deterministically,
    /// instead of racing a background process reaper by polling `/proc`.
    #[cfg(test)]
    fn spawn_command_with_reap_signal(cmd: Command, reaped: oneshot::Sender<()>) -> Self {
        Self::spawn_command_inner(cmd, Some(reaped))
    }

    fn spawn_command_inner(cmd: Command, reaped: Option<oneshot::Sender<()>>) -> Self {
        let (cancel_tx, cancel_rx) = oneshot::channel();
        Self {
            handle: tokio::spawn(run(cmd, cancel_rx, reaped)),
            cancel_tx: Some(cancel_tx),
        }
    }

    /// Wait for the build to finish.
    ///
    /// Cancel-safe: if cancelled, the build keeps running in the background and
    /// its result is returned by the next call.
    pub async fn finished(&mut self) -> Result<PathBuf, BuildFailed> {
        // The task can only panic if `run` itself panics (a bug, not a build
        // failure) or was aborted — `finished` is never called after `cancel`
        // consumed `self`, so a `JoinError` here is always the panic case.
        (&mut self.handle).await.unwrap_or(Err(BuildFailed))
    }

    /// Cancel the build and wait for the underlying `cargo` process to actually
    /// exit — not merely for something to stop *asking* it to — before
    /// returning.
    ///
    /// This signals [`run`] over `cancel_tx` rather than `handle.abort()`-ing
    /// the task from out here: an abort tears the task down by dropping its
    /// future wherever it's currently suspended, which drops its local `Child`
    /// and relies on that `Child`'s `kill_on_drop` — and `kill_on_drop` only
    /// *starts* a kill (`Child::start_kill`, non-blocking) on drop, it never
    /// waits for the OS to actually reap the process. Awaiting the aborted
    /// handle only proves the *task* unwound, not that `cargo` is gone — so the
    /// caller here (`dev::rebuild`) could start a replacement build while the
    /// old `cargo` was still alive, mid-teardown, contradicting this type's own
    /// "never more than one in flight" guarantee. Signaling `run` instead means
    /// it kills and `.wait()`s the child *itself*, on its own task, before its
    /// future ever resolves — so by the time the `handle.await` below returns,
    /// the process is actually gone, not just asked to leave.
    pub async fn cancel(mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            // An error here means `run` already finished on its own (the build
            // raced cancellation and won) — nothing left to cancel, and the
            // `await` below returns immediately with whatever it produced.
            let _ = tx.send(());
        }
        // `&mut self.handle`, not `self.handle`: `BuildTask` implements `Drop`,
        // so its fields can't be partially moved out even at the end of `self`'s
        // owned lifetime here — polling through the mutable reference doesn't
        // need to.
        let _ = (&mut self.handle).await;
    }
}

impl Drop for BuildTask {
    /// The safety net for anything that skips [`cancel`](Self::cancel) (a
    /// panic unwinding past this value, a `BuildTask` simply dropped) —
    /// `handle.abort()` here can't be the primary teardown path (`Drop` can't
    /// `.await`, so it can't wait for `run`'s cooperative shutdown), but
    /// `kill_on_drop` on the `Command` (see [`build_command`]) still reaches
    /// the process once the aborted task's local `Child` is dropped, same as
    /// before this type existed.
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// The `cargo build` invocation [`BuildTask::spawn`]/[`run`] run.
///
/// Under any `--message-format=json*`, cargo puts *everything* machine-readable
/// on stdout — both `compiler-artifact` lines (the built executable's path) and
/// `compiler-message` lines (rustc's diagnostics) — and reserves stderr for its
/// own progress/summary text (`Compiling …`, `error: could not compile …`).
/// `-diagnostic-rendered-ansi` only changes what's *inside* each
/// `compiler-message`'s `rendered` field: the same ANSI-colored text a plain
/// `cargo build` would print, pre-rendered instead of structured spans. [`run`]
/// captures stdout, parses each line, and re-prints every diagnostic's
/// `rendered` field to stderr as it arrives — that's how a build failure's
/// actual error (file, line, message) reaches the terminal; the inherited
/// stderr alone carries only cargo's own summary line, never the diagnostic
/// itself. `kill_on_drop` is what makes [`BuildTask::cancel`] actually stop the
/// compiler instead of merely detaching from it.
fn build_command(root: &Path, package: Option<&str>, cargo_flags: &[String]) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .args(["build", "--message-format=json-diagnostic-rendered-ansi"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd.args(cargo_flags);
    if let Some(package) = package {
        cmd.args(["--bin", package]);
    }
    cmd
}

/// Run `cmd` (a prepared `cargo build`, or — in tests — a stand-in process) and
/// return the executable path its stdout's `compiler-artifact` messages named.
///
/// `cancel` is [`BuildTask::cancel`]'s cooperative signal: when it fires, `run`
/// kills and **waits for** the child itself — a single `child.kill().await`
/// does both, since tokio documents `Child::kill` as `start_kill` followed by
/// `wait` — before returning. The reap happens on `run`'s own task, so
/// `BuildTask::cancel`'s `handle.await` genuinely can't resolve before the
/// process is gone. See `BuildTask::cancel`'s doc for why that's the property
/// that matters (and why relying on `kill_on_drop` alone, from outside this
/// task, doesn't have it).
///
/// `reaped` is a test-only hook (always `None` in production, via
/// [`BuildTask::spawn_command`]): when the cancel branch fires, it's signaled
/// right after `child.kill().await` returns, so a test can observe "the reap
/// genuinely happened" without racing a background process reaper — see
/// `BuildTask::spawn_command_with_reap_signal` (test-only, so not linkable
/// from this doc build).
async fn run(
    mut cmd: Command,
    mut cancel: oneshot::Receiver<()>,
    reaped: Option<oneshot::Sender<()>>,
) -> Result<PathBuf, BuildFailed> {
    let mut child = cmd.spawn().map_err(|e| {
        eprintln!("could not run `cargo build`: {e}");
        BuildFailed
    })?;
    let stdout = child
        .stdout
        .take()
        .expect("stdout is piped by build_command");
    let mut lines = BufReader::new(stdout).lines();
    let mut executable: Option<PathBuf> = None;
    // Keep reading to EOF even after finding an executable: draining the pipe is
    // what lets cargo's own process exit (an unread, full pipe would block it),
    // and a later compiler-artifact line can supersede an earlier one (a build
    // script's own throwaway binary, then the real target).
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => handle_line(&line, &mut executable, &mut |rendered| {
                        eprint!("{rendered}")
                    }),
                    // EOF or a read error — either way, cargo's stdout is done.
                    _ => break,
                }
            }
            _ = &mut cancel => {
                // `Child::kill` is `start_kill` + `wait` (tokio's own doc), so
                // this one call both kills and reaps — no separate `.wait()`
                // needed.
                let _ = child.kill().await;
                if let Some(tx) = reaped {
                    let _ = tx.send(());
                }
                return Err(BuildFailed);
            }
        }
    }

    let status = child.wait().await.map_err(|e| {
        eprintln!("could not wait for `cargo build`: {e}");
        BuildFailed
    })?;
    if !status.success() {
        return Err(BuildFailed);
    }
    executable.ok_or_else(|| {
        eprintln!(
            "cargo build produced no executable — is this crate's Cargo.toml missing a \
             `[[bin]]` (or a default library-only crate type)?"
        );
        BuildFailed
    })
}

/// One parsed line of cargo's `--message-format=json` stdout stream, restricted
/// to the two message kinds [`run`] cares about.
enum ParsedMessage {
    /// A `compiler-artifact` naming a linked binary (`executable` is set, as
    /// opposed to an rlib or another crate's intermediate artifact).
    Artifact(PathBuf),
    /// A `compiler-message`'s pre-rendered, ANSI-colored diagnostic text — see
    /// [`build_command`] for why this, and not the inherited stderr, is where a
    /// build failure's actual error comes from.
    Diagnostic(String),
}

/// Parse one line of cargo's JSON stream. Malformed or irrelevant lines (any
/// `reason` other than the two above, an artifact with no `executable`, a
/// diagnostic with no `rendered` text) parse as `None`, never an error —
/// cargo's stream mixes in message kinds this command doesn't care about.
fn parse_message(line: &str) -> Option<ParsedMessage> {
    #[derive(Deserialize)]
    struct Message {
        reason: String,
        executable: Option<PathBuf>,
        message: Option<CompilerMessage>,
    }
    #[derive(Deserialize)]
    struct CompilerMessage {
        rendered: Option<String>,
    }
    let msg: Message = serde_json::from_str(line).ok()?;
    match msg.reason.as_str() {
        "compiler-artifact" => msg.executable.map(ParsedMessage::Artifact),
        "compiler-message" => msg
            .message
            .and_then(|m| m.rendered)
            .map(ParsedMessage::Diagnostic),
        _ => None,
    }
}

/// Apply one parsed line to `run`'s state: track the latest artifact executable,
/// and hand any diagnostic's rendered text to `emit` (in production, `eprint!`;
/// in tests, a closure that records what it was called with — the seam that
/// makes diagnostic surfacing testable without a real `cargo` failure).
fn handle_line(line: &str, executable: &mut Option<PathBuf>, emit: &mut impl FnMut(&str)) {
    match parse_message(line) {
        Some(ParsedMessage::Artifact(exe)) => *executable = Some(exe),
        Some(ParsedMessage::Diagnostic(rendered)) => emit(&rendered),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_executable_from_a_compiler_artifact_line() {
        let line = r#"{"reason":"compiler-artifact","executable":"/t/debug/app","package_id":"x"}"#;
        let mut executable = None;
        handle_line(line, &mut executable, &mut |_| {
            panic!("an artifact line must not emit a diagnostic")
        });
        assert_eq!(executable, Some(PathBuf::from("/t/debug/app")));
    }

    #[test]
    fn ignores_artifacts_without_an_executable() {
        // Every dependency crate (an rlib) reports a compiler-artifact too, with
        // `executable: null` — only the linked binary target sets it.
        let line = r#"{"reason":"compiler-artifact","executable":null,"package_id":"x"}"#;
        assert!(parse_message(line).is_none());
    }

    #[test]
    fn ignores_non_artifact_non_message_lines() {
        let line = r#"{"reason":"build-finished","success":true}"#;
        assert!(parse_message(line).is_none());
    }

    #[test]
    fn ignores_malformed_lines() {
        assert!(parse_message("not json").is_none());
        assert!(parse_message("").is_none());
    }

    #[test]
    fn a_later_artifact_supersedes_an_earlier_one() {
        // Mirrors `run`'s loop, which keeps the last `Some` seen — the real
        // target is emitted after its dependencies.
        let mut executable = None;
        for line in [
            r#"{"reason":"compiler-artifact","executable":null,"package_id":"dep"}"#,
            r#"{"reason":"compiler-artifact","executable":"/t/debug/app","package_id":"app"}"#,
        ] {
            handle_line(line, &mut executable, &mut |_| {});
        }
        assert_eq!(executable, Some(PathBuf::from("/t/debug/app")));
    }

    /// The blocker this guards: cargo's rustc diagnostics arrive as
    /// `compiler-message` lines on stdout, not on the inherited stderr — a
    /// build failure's actual file/line/message must be surfaced from here or
    /// it never reaches the terminal at all.
    #[test]
    fn surfaces_a_compiler_messages_rendered_diagnostic() {
        let line = r#"{"reason":"compiler-message","package_id":"x","message":{"rendered":"error: this file contains an unclosed delimiter\n --> src/main.rs:420:31\n"}}"#;
        let mut executable = None;
        let mut emitted = Vec::new();
        handle_line(line, &mut executable, &mut |rendered| {
            emitted.push(rendered.to_string())
        });
        assert_eq!(executable, None, "a diagnostic line names no executable");
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0].contains("unclosed delimiter"));
        assert!(emitted[0].contains("src/main.rs:420:31"));
    }

    #[test]
    fn a_compiler_message_with_no_rendered_text_emits_nothing() {
        let line = r#"{"reason":"compiler-message","package_id":"x","message":{"rendered":null}}"#;
        let mut executable = None;
        handle_line(line, &mut executable, &mut |_| {
            panic!("nothing to render — emit must not be called")
        });
        assert_eq!(executable, None);
    }

    #[test]
    fn build_command_targets_the_named_bin_when_given() {
        let cmd = build_command(Path::new("/app"), Some("my-app"), &[]);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--bin".to_string()));
        assert!(args.contains(&"my-app".to_string()));
    }

    #[test]
    fn build_command_omits_bin_when_the_package_name_is_unknown() {
        let cmd = build_command(Path::new("/app"), None, &[]);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.contains(&"--bin".to_string()));
    }

    #[test]
    fn build_command_forwards_cargo_feature_flags() {
        let flags = ["--features".to_string(), "postgres".to_string()];
        let cmd = build_command(Path::new("/app"), Some("my-app"), &flags);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--features").unwrap();
        assert_eq!(args[at + 1], "postgres");
    }

    /// `BuildTask::cancel` must actually stop the underlying process, not just
    /// stop polling a future — otherwise a rebuild triggered while one is in
    /// flight would leave the stale `cargo` (or, here, its stand-in) running
    /// forever in the background. Exercises the real `tokio::process::Child` +
    /// `kill_on_drop` path, standing in a fast `sleep` for the slow `cargo`.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_kills_the_underlying_process_promptly() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let task = BuildTask::spawn_command(cmd);
        // Let the process actually start before cancelling it.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let start = std::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_secs(5), task.cancel())
            .await
            .expect("cancel does not hang");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "cancel took suspiciously long — did it actually kill the child?"
        );
    }

    /// The overlap this guards: `kill_on_drop`'s own `Drop` impl only *starts*
    /// a kill (`Child::start_kill`, non-blocking) — it never waits for the OS
    /// to actually reap the process. A `cancel` that relied on that alone
    /// (aborting the task and awaiting only the task handle, as this used to)
    /// could return while the old `cargo` was still a zombie, and
    /// `dev::rebuild`'s very next line (a fresh `BuildTask::spawn`) would start
    /// a second `cargo build` before the first one was actually gone —
    /// contradicting this type's own "never more than one in flight" doc claim.
    ///
    /// An earlier version of this guard polled `/proc/<pid>` after `cancel()`
    /// returned, expecting the entry to be gone. That's a real race, not a
    /// reliable check: `kill_on_drop`'s actual reap is performed by tokio's
    /// own background process reaper, which can win the race against a
    /// reverted, buggy `cancel` purely by luck — under `cargo test -p
    /// onrush-cli dev::build` (siblings running concurrently give that
    /// background reaper more chances to run before the assertion fires) the
    /// old version of this test passed on 1 of 3 runs even with `cancel`
    /// reverted to a bare `self.handle.abort()`. So instead of inferring the
    /// reap indirectly from OS process state, this asks [`run`]'s own cancel
    /// branch to report — over `reaped_tx`, via
    /// [`BuildTask::spawn_command_with_reap_signal`] — the instant its own
    /// `child.kill().await` (which reaps as part of killing — tokio documents
    /// `Child::kill` as `start_kill` + `wait`) completes. `BuildTask::cancel`
    /// only returns once `run`'s task has finished (see its own doc), so
    /// under the *correct* implementation the channel is guaranteed to
    /// already hold a value by the time `cancel()` returns — no race, no
    /// timing dependency, no reliance on winning against a background reaper.
    /// Reverting `cancel` to a bare `self.handle.abort()` forcibly drops
    /// `run`'s task wherever it's suspended (mid-`select!`, waiting on
    /// `cancel_rx` or the next `stdout` line) — `run` never reaches its own
    /// `child.kill().await` at all, so the channel is left empty forever.
    #[tokio::test]
    async fn cancel_does_not_return_before_runs_own_reap_completes() {
        let (reaped_tx, mut reaped_rx) = oneshot::channel();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let task = BuildTask::spawn_command_with_reap_signal(cmd, reaped_tx);
        // Let the process actually start before cancelling it.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        tokio::time::timeout(std::time::Duration::from_secs(5), task.cancel())
            .await
            .expect("cancel does not hang");

        assert!(
            reaped_rx.try_recv().is_ok(),
            "cancel() returned before run's own child.wait().await reported completion — \
             cancel is no longer waiting for run's task to actually reap the process before \
             returning, which would let dev::rebuild start a second `cargo build` while the \
             first one is still alive"
        );
    }
}
