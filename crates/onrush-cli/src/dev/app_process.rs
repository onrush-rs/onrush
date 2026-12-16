//! The running application process `rush dev` supervises.

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};

use tokio::process::{Child, Command};

/// A running instance of the app under development.
///
/// Killing this process reliably — on a rebuild, and on `rush dev`'s own
/// shutdown — is what keeps a `rush dev` restart (or Ctrl-C) from leaking a
/// server that's still holding the port. [`shutdown`](Self::shutdown) is the
/// normal path; `kill_on_drop` is the safety net for anything that skips it (a
/// panic unwinding past this value, an aborted task).
pub struct AppProcess {
    child: Child,
}

impl AppProcess {
    /// Launch the built executable, inheriting this process's environment (so
    /// `PORT`/`BIND_IP`/`RUSH_HOST`/`RUSH_PORT`/`DATABASE_URL`/… — whatever the
    /// developer set before running `rush dev` — reach the app exactly as a
    /// plain `cargo run` would pass them) and stdout/stderr (so the app's own
    /// logs print to the same terminal `rush dev` is running in). Stdin is
    /// deliberately *not* inherited — see [`build_command`].
    /// Launch the app, optionally lending it the listening socket `rush dev` holds across
    /// restarts (see [`super::listener`]). With a listener, the app adopts the *same* socket
    /// its predecessor was serving on, so the port is never closed and a connection arriving
    /// mid-restart waits in the accept backlog instead of being refused. `None` binds the way
    /// a plain `cargo run` would.
    pub fn spawn_with_listener(
        exe: &Path,
        root: &Path,
        listener: Option<&super::listener::DevListener>,
    ) -> io::Result<Self> {
        let ambient_rush_env = std::env::var("RUSH_ENV").ok();
        let mut cmd = build_command(exe, root, ambient_rush_env.as_deref());
        #[cfg(unix)]
        if let Some(listener) = listener {
            install_listener(&mut cmd, listener.raw_fd());
        }
        let child = cmd.spawn()?;
        Ok(Self { child })
    }

    /// Resolve when the app exits on its own (a crash, a bug making it panic on
    /// boot, …). Cancel-safe: cancelling loses no state, and a later call
    /// resolves with the same status.
    pub async fn exited(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    /// Kill the app **and everything it spawned**, then wait for it to be reaped.
    ///
    /// The new process this precedes binds the *same* address, so the old one
    /// must be fully gone — not just signaled — before it starts, or the bind
    /// fails with "address already in use". `kill` alone can return success
    /// without the OS having reaped the process yet, so an explicit `wait`
    /// follows it either way.
    ///
    /// # Why the whole process group
    ///
    /// `Child::kill` sends SIGKILL to one pid, and a SIGKILLed process runs no
    /// destructors — so every child the app started outlives it. That is not
    /// hypothetical: the in-page dev agent spawns the developer's `claude` CLI
    /// per message, and its headline workflow is *the agent edits a Rust file*,
    /// which fires the watcher and brings us here **while the turn is still
    /// running**. `tokio`'s `kill_on_drop` cannot help — nothing in a
    /// SIGKILLed process drops anything — so without a group signal each
    /// rebuild-during-a-turn leaks a `claude` that is still authorized to write
    /// files in the project root, with no server left supervising it.
    ///
    /// [`build_command`] therefore puts the app in its own process group, which
    /// makes its pid the group id, and this signals `-pid`. Anything the app
    /// spawned that did not deliberately leave the group goes with it.
    pub async fn shutdown(mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            // SAFETY: a plain `kill(2)`. The target is negative, i.e. the
            // process *group* whose id is this child's pid — which is this
            // child's own group and nothing else, because `build_command` made
            // it a group leader. A pid we do not own, or one already reaped,
            // costs an `ESRCH` we ignore.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

/// Build the `Command` `AppProcess::spawn_with_listener` runs, given `ambient_rush_env` (the
/// parent `rush dev` process's own `RUSH_ENV`, if any) — split out so the
/// environment decision is unit-testable without touching the real process
/// environment (a global, and so unsafe to mutate from parallel tests).
///
/// `onrush_web::Onrush::serve` only accepts its built-in development
/// `SECRET_KEY_BASE` from a process it can prove is a genuine local dev run:
/// either started by `cargo run` (which sets `CARGO` in the child's
/// environment) or with `RUSH_ENV` explicitly `development`/`dev`/`test` (see
/// `Config::local_dev_run` in onrush-core). `rush dev` spawns the built
/// executable directly — neither signal is present on its own — so without
/// this, a fresh `rush new` app's documented defaults (no `RUSH_ENV`, no
/// `SECRET_KEY_BASE`) build and boot successfully under `rush dev` and then
/// immediately refuse to serve. Setting `RUSH_ENV=development` supplies the
/// same signal `cargo run` gives implicitly — but only when the developer
/// hasn't already said something else (`RUSH_ENV=test`, say, to dev against a
/// test-shaped config), which an unconditional override would clobber.
///
/// Stdin is `Stdio::null()`, not inherited: `Keyboard` (see the `keyboard`
/// module) reads raw lines off `rush dev`'s own stdin for the manual rebuild
/// shortcut, and a child that also read from the same terminal would compete
/// with it for whatever the developer types.
///
/// On unix the app is also put in **its own process group**, which is what lets
/// [`AppProcess::shutdown`] take the app's own children down with it — see that
/// method for why anything else leaks a `claude` per rebuild. The trade is that
/// a terminal Ctrl-C no longer reaches the app directly, only `rush dev`; that
/// is already the supported path (`dev::shutdown_signal` handles both SIGINT and
/// SIGTERM and then calls `shutdown`), and it was always going to SIGKILL the
/// app a moment later anyway. Stdin is already `/dev/null`, so leaving the
/// foreground group costs the child nothing else.
fn build_command(exe: &Path, root: &Path, ambient_rush_env: Option<&str>) -> Command {
    let mut cmd = Command::new(exe);
    // The app resolves `templates/`, `static/` and the default `sqlite:rush.db`
    // relative to its cwd. `rush dev` finds the app root from any subdirectory,
    // so spawn from the root (as the build does) rather than inheriting ours.
    cmd.current_dir(root)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // 0 means "a new group whose id is the child's pid" — so `shutdown` can
    // signal `-pid` and reach every descendant.
    #[cfg(unix)]
    cmd.process_group(0);
    if ambient_rush_env.is_none() {
        cmd.env("RUSH_ENV", "development");
    }
    cmd
}

/// Arrange for `fd` to arrive in the child as descriptor 3, the number systemd's
/// socket-activation protocol reserves for the first passed socket.
///
/// `LISTEN_FDS=1` is the announcement the app reads. `LISTEN_PID` is deliberately **not**
/// set: it must name the child's pid, which cannot be known before `spawn`, and setting it
/// from inside `pre_exec` would mean allocating in the fragile window between `fork` and
/// `exec`. `systemfd` hit the same wall and grew `--no-pid` for it; `onrush_web`'s reader
/// treats an absent `LISTEN_PID` as "unchecked" for exactly this case.
#[cfg(unix)]
fn install_listener(cmd: &mut Command, fd: std::os::fd::RawFd) {
    use std::os::fd::RawFd;

    const LISTEN_FDS_START: RawFd = 3;
    cmd.env("LISTEN_FDS", "1");
    // SAFETY: `pre_exec` runs in the forked child, between `fork` and `exec`, where only
    // async-signal-safe work is permitted. `dup2` and `fcntl` are both on that list, and
    // neither allocates. `fd` is valid in the child because the parent cleared `FD_CLOEXEC`
    // on it before spawning (see `listener::clear_cloexec`).
    unsafe {
        cmd.pre_exec(move || {
            if fd != LISTEN_FDS_START && libc::dup2(fd, LISTEN_FDS_START) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // `dup2` clears CLOEXEC on the new descriptor, but if the socket already *was*
            // fd 3 there was no dup to clear it — make it explicit either way.
            let flags = libc::fcntl(LISTEN_FDS_START, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(LISTEN_FDS_START, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;
    use std::ffi::OsStr;

    /// The out-of-the-box case: a fresh `rush new` app, no `RUSH_ENV` exported
    /// anywhere. Without this, `rush dev` boots the app and it immediately
    /// refuses to serve (`Config::local_dev_run` in onrush-core is
    /// `false`) — reproduced against a real scaffolded app before this fix.
    #[test]
    fn injects_rush_env_development_when_the_parent_has_none() {
        let cmd = build_command(Path::new("/bin/true"), Path::new("/"), None);
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            envs.contains(&(OsStr::new("RUSH_ENV"), Some(OsStr::new("development")))),
            "expected RUSH_ENV=development in the child's environment, got {envs:?}"
        );
    }

    /// `rush dev` run from `my_app/src` must still start the app in `my_app/`.
    #[test]
    fn runs_the_app_from_the_app_root() {
        let cmd = build_command(Path::new("/bin/true"), Path::new("/srv/my_app"), None);
        assert_eq!(
            cmd.as_std().get_current_dir(),
            Some(Path::new("/srv/my_app"))
        );
    }

    /// A developer who explicitly set `RUSH_ENV` (e.g. `test`, to dev against a
    /// test-shaped config) must have that value reach the child unchanged —
    /// `rush dev` only fills the gap, it never overrides.
    #[test]
    fn does_not_override_an_explicit_rush_env() {
        let cmd = build_command(Path::new("/bin/true"), Path::new("/"), Some("test"));
        let envs: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            !envs.iter().any(|(k, _)| *k == OsStr::new("RUSH_ENV")),
            "build_command must not add its own RUSH_ENV override, got {envs:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod stdin_tests {
    //! `build_command`'s child must never be able to read a keypress the
    //! developer meant for `Keyboard`'s `r` + Enter shortcut — see
    //! `build_command`'s doc and the `keyboard` module. Proving that
    //! black-box is harder than it sounds: `Stdio::null()` and
    //! `Stdio::inherit()` are indistinguishable by observing the child's
    //! behavior *unless* the parent's own stdin is something an inherited
    //! read could actually block on — and this test's own process's stdin,
    //! under a typical CI runner, is usually already closed, which would make
    //! a reintroduced `Stdio::inherit()` look exactly like `Stdio::null()` by
    //! accident. So this re-execs the test binary as an isolated "probe"
    //! process whose stdin *we* fully control (`Stdio::piped()`, deliberately
    //! held open and never written to) — no `unsafe` needed, since it's a
    //! freshly spawned child's stdio, never this process's own fd 0 — and lets
    //! `build_command`'s real child inherit from *that* if it ever regresses.

    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use tokio::process::Command as TokioCommand;

    /// Set only on the re-exec'd probe process — see the module doc.
    const PROBE_ENV: &str = "ONRUSH_APP_PROCESS_STDIN_PROBE";

    /// This test's own fully-qualified name, for the `--exact` re-exec below —
    /// kept as one named constant so the two spellings (the `#[tokio::test]`
    /// item itself and this string) can't quietly drift apart.
    const TEST_PATH: &str =
        "dev::app_process::stdin_tests::the_child_never_inherits_stdin_from_a_process_that_has_one";

    /// A tiny helper script: reports on stdout whether a read off its own stdin
    /// hit EOF (`GOT_EOF` — `Stdio::null()`, correct) or blocked until the
    /// timeout (`GOT_TIMEOUT` — an *open* stdin it could have read from,
    /// meaning something upstream inherited rather than nulled it). `bash`, not
    /// `sh`: this environment's `/bin/sh` is `dash`, whose `read` has no `-t`
    /// (timeout) option at all.
    ///
    /// The two outcomes are told apart by `read`'s **exit status**, which bash
    /// documents: greater than 128 on timeout, and a plain 1 on EOF. An earlier
    /// version of this probe collapsed both into one token and had the Rust
    /// side infer the difference from how long the whole thing took, which made
    /// a correctness test depend on a wall-clock threshold — and fail on a
    /// loaded machine, where re-execing the test binary alone can outlast it.
    fn write_probe_script(dir: &Path) -> PathBuf {
        let path = dir.join("probe.sh");
        std::fs::write(
            &path,
            "#!/usr/bin/env bash\n\
             read -t 2 line\n\
             status=$?\n\
             if [ \"$status\" -eq 0 ]; then echo GOT_DATA\n\
             elif [ \"$status\" -gt 128 ]; then echo GOT_TIMEOUT\n\
             else echo GOT_EOF\n\
             fi\n",
        )
        .expect("can write the probe script");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&path, perms).expect("can chmod the probe script");
        path
    }

    /// Runs when [`PROBE_ENV`] is set: spawn `build_command`'s real child
    /// (pointed at the probe script above) and print whatever it reports,
    /// then terminate immediately — this process never returns control to the
    /// ordinary test harness. Explicit `flush` before `exit`: `process::exit`
    /// skips the normal Rust runtime teardown that would otherwise flush
    /// stdout for us.
    async fn run_as_probe() {
        let dir = std::env::temp_dir().join(format!(
            "onrush-app-process-stdin-probe-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("can create a scratch dir");
        let script = write_probe_script(&dir);

        let mut cmd = build_command(&script, Path::new("/"), None);
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn().expect("the probe script spawns");
        let mut stdout = child.stdout.take().expect("stdout is piped above");
        let mut collected = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut collected)
            .await
            .expect("can read the probe script's stdout");
        let _ = child.wait().await;
        let _ = std::fs::remove_dir_all(&dir);

        print!("{collected}");
        std::io::stdout().flush().ok();
        std::process::exit(0);
    }

    /// See the module doc for the whole approach.
    #[tokio::test]
    async fn the_child_never_inherits_stdin_from_a_process_that_has_one() {
        if std::env::var_os(PROBE_ENV).is_some() {
            run_as_probe().await;
            unreachable!("run_as_probe always exits the process");
        }

        let exe = std::env::current_exe().expect("current_exe is available under `cargo test`");
        let mut child = TokioCommand::new(exe)
            .args([TEST_PATH, "--exact", "--nocapture", "--test-threads=1"])
            .env(PROBE_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("can re-exec this test binary");

        // Hold the write end open — never written to, never dropped until
        // after the probe finishes — so a child that inherited from *this*
        // process would see an open pipe with no data, never an EOF.
        let held_open_stdin = child.stdin.take().expect("stdin is piped above");

        let output =
            tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
                .await
                .expect("the probe completes within 10s")
                .expect("the probe process runs to completion");
        drop(held_open_stdin);

        // The probe distinguishes the two cases itself, from `read`'s exit
        // status, so this asserts on the outcome rather than on elapsed time.
        // `Stdio::null()` gives the child an immediate EOF; a child that had
        // inherited stdin would be holding this test's own open-but-silent pipe
        // and could only time out. The outer 10s timeout above stays as a hang
        // guard — it is not the signal.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("GOT_EOF"),
            "the spawned app's stdin must hit EOF immediately (`Stdio::null()`); the probe \
             reported {stdout:?} instead. `GOT_TIMEOUT` means it inherited an open stdin — the \
             regression this test exists to catch. `GOT_DATA` would mean something wrote to it."
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    /// A stand-in for `AppProcess::spawn`'s built executable — real command,
    /// same shape, so the tests exercise the actual `tokio::process::Child`
    /// machinery `spawn`/`exited`/`shutdown` wrap.
    fn spawn_shell(script: &str) -> AppProcess {
        let child = Command::new("sh")
            .args(["-c", script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("sh is available in the test environment");
        AppProcess { child }
    }

    #[tokio::test]
    async fn exited_reports_the_real_exit_status() {
        let mut app = spawn_shell("exit 7");
        let status = timeout(Duration::from_secs(5), app.exited())
            .await
            .expect("the shell exits promptly")
            .expect("wait succeeds");
        assert_eq!(status.code(), Some(7));
    }

    #[tokio::test]
    async fn shutdown_kills_a_long_running_process() {
        let app = spawn_shell("sleep 30");
        let start = std::time::Instant::now();
        timeout(Duration::from_secs(5), app.shutdown())
            .await
            .expect("shutdown does not hang");
        // Genuinely killed, not merely detached: a `sleep 30` left running
        // would still be there long after this assertion's own budget.
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// Shutdown must take the app's **own children** with it.
    ///
    /// This is the leak the dev agent walks into on its headline workflow: the
    /// agent edits a Rust file, the watcher fires, and we SIGKILL the app *while
    /// a `claude` subprocess is mid-turn. A SIGKILLed process runs no
    /// destructors, so `tokio`'s `kill_on_drop` never fires and the grandchild
    /// is orphaned — still running, still authorized to write files in the
    /// project root, with no server left supervising it, one per rebuild.
    ///
    /// Goes through `build_command` rather than the `spawn_shell` helper on
    /// purpose: putting the app in its own process group is half the mechanism,
    /// and a test that skipped it would pass while the shipped path leaked.
    #[tokio::test]
    async fn shutdown_takes_the_apps_own_children_with_it() {
        let dir = std::env::temp_dir().join(format!(
            "onrush-app-process-group-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("can create a scratch dir");
        let pid_file = dir.join("grandchild.pid");
        let script = dir.join("app.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 60 &\necho $! > '{pid}'\nsleep 60\n",
                pid = pid_file.display()
            ),
        )
        .expect("can write the stand-in app");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("can chmod the stand-in app");
        }

        let mut cmd = build_command(&script, Path::new("/"), None);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        let app = AppProcess {
            child: cmd.spawn().expect("the stand-in app spawns"),
        };

        // Wait for the grandchild to exist and report itself.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let grandchild: i32 = loop {
            if let Ok(raw) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = raw.trim().parse::<i32>()
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the stand-in app never reported a grandchild pid"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(alive(grandchild), "the grandchild should be running");

        timeout(Duration::from_secs(5), app.shutdown())
            .await
            .expect("shutdown does not hang");

        // The signal is asynchronous, so poll rather than assert instantly.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(grandchild) {
            assert!(
                std::time::Instant::now() < deadline,
                "the app's grandchild ({grandchild}) outlived the app — every rebuild during a \
                 dev-agent turn leaks a `claude` that is still writing to the project"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Is this pid still a live process we could signal? `kill(pid, 0)` performs
    /// the permission and existence checks and sends nothing.
    fn alive(pid: i32) -> bool {
        // SAFETY: a plain `kill(2)` with signal 0 — the documented existence
        // probe. It sends no signal and cannot affect the target.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[tokio::test]
    async fn shutdown_after_the_process_already_exited_does_not_hang_or_panic() {
        let app = spawn_shell("exit 0");
        // Give it a moment to actually exit before we ask to kill it — the
        // realistic "old process already died on its own" case `kill` must
        // tolerate (its own doc note: can return an error without reaping).
        tokio::time::sleep(Duration::from_millis(100)).await;
        timeout(Duration::from_secs(5), app.shutdown())
            .await
            .expect("shutdown does not hang on an already-exited process");
    }
}
