//! The turn driver: spawn the CLI, pump its stdout onto the turn's event stream, reap the child.
//!
//! There is no tool loop here any more. Claude Code runs it — model call, tool call, result,
//! repeat — inside the process [`super::cli::spawn`] starts, and everything this module does is
//! translate that process's output into [`AgentEvent`]s and make sure it cannot outlive the turn.
//!
//! # Four ways a turn ends, and why each needs its own handling
//!
//! 1. **The CLI finishes.** It emits a terminal `result` event, [`super::stream_json`] turns that
//!    into `Done` or `Error`, and stdout reaches EOF. Nothing left to do.
//! 2. **The CLI dies without saying anything** — not logged in, a crash, a flag the installed
//!    version doesn't have. stdout ends with no terminal event, and the only useful thing anyone
//!    has is the CLI's own stderr. That is why stderr is drained into a bounded tail rather than
//!    thrown away: its message beats anything this file could write.
//! 3. **The turn goes away underneath it** — pruned from the registry, or the process shutting
//!    down. Nobody will ever read the output, so the child is killed rather than left to spend
//!    tokens narrating into a void. `Command::kill_on_drop(true)` is the backstop for the paths
//!    that skip this one, but it is not sufficient on its own: this task is detached and nothing
//!    drops it, so liveness is checked on a timer as well as on every line.
//! 4. **Nothing happens at all.** A `claude` that wedges — a stalled MCP handshake, a rate-limit
//!    backoff, an auth path that wants a TTY — writes nothing, exits never, and spends nothing,
//!    so neither EOF nor `--max-budget-usd` nor the liveness check will ever end the turn. The
//!    registry's own cap cannot rescue it either: the overlay refuses to start a second turn
//!    while this one is open, so the 32 further turns that would evict it never happen. Hence
//!    [`DEFAULT_TURN_DEADLINE`], a wall clock that kills the child and reports why.
//!
//! **Every early exit must set `cut_short`.** Falling through to `child.wait()` while the child
//! is alive and still writing parks this task forever: its stdout pipe holds 64 KiB, the CLI
//! blocks on the write that overflows it, and `wait()` blocks with it. A parked task pushes no
//! terminal event, so the turn is never marked done, never pruned, and the overlay sits on it
//! refusing every further message — and `kill_on_drop` cannot save it, because nothing drops a
//! parked future.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};

use super::cli;
use super::mcp_bridge;
use super::stream_json;
use super::turns::{self, AgentEvent};

/// How often to check that the turn still exists while the CLI is quiet.
///
/// A turn can be pruned at any moment, including during a long model pause when no line has
/// arrived for a minute. Without a timer the check would only run on output, and a pruned turn's
/// child would keep running until it finished by itself.
const LIVENESS_TICK: Duration = Duration::from_secs(2);

/// Hard wall-clock bound on one turn.
///
/// The liveness tick alone does not bound anything: it re-checks `turns::exists`, which stays
/// true until 32 *further* turns push this one out of the registry — and the overlay refuses to
/// start another turn while this one is open, so the developer cannot produce them. A `claude`
/// that stalls without writing to stdout (a wedged MCP handshake, a rate-limit backoff, an auth
/// path that wants a TTY) would therefore spin the panel forever with no way out short of
/// restarting `rush dev`, which is precisely the interruption this feature exists to avoid.
/// `--max-budget-usd` is no help: a process blocked on I/O spends nothing and lives forever.
///
/// Ten minutes is far longer than any turn measured during development and short enough that a
/// wedged one is a nuisance rather than a dead panel. Override with `ONRUSH_AGENT_TIMEOUT_SECS`
/// — a deep refactor really can run long, and the alternative to a knob is a developer who
/// cannot raise it.
const DEFAULT_TURN_DEADLINE: Duration = Duration::from_secs(10 * 60);

/// [`DEFAULT_TURN_DEADLINE`], or `ONRUSH_AGENT_TIMEOUT_SECS` when it names a positive number of
/// seconds. Read per turn rather than cached, so raising it takes effect on the next message
/// rather than on the next `rush dev`.
fn turn_deadline() -> Duration {
    std::env::var("ONRUSH_AGENT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(DEFAULT_TURN_DEADLINE, Duration::from_secs)
}

/// How long to wait for a child that reached EOF on stdout to actually exit.
///
/// EOF normally means it is on its way out, so this is only ever reached by a child that closed
/// stdout and then hung. Bounded rather than trusted, because an unbounded `wait()` parks this
/// task forever and a parked task runs no liveness check either.
const CHILD_EXIT_GRACE: Duration = Duration::from_secs(10);

/// How many trailing stderr lines to keep for a failure report. Enough for a stack-free CLI
/// error and its context; short enough that the panel shows a message rather than a log.
const STDERR_TAIL_LINES: usize = 5;

/// Run one user message to completion, pushing events onto `turn_id` as they happen.
pub(crate) async fn run(turn_id: u64, spec: cli::TurnSpawn, message: String) {
    let mut child = match cli::spawn(&spec, &message) {
        Ok(child) => child,
        Err(e) => {
            turns::push(
                turn_id,
                AgentEvent::Error {
                    message: spawn_error(&e),
                },
            );
            return;
        }
    };

    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    // Drained concurrently, not after the fact: stderr is a pipe with a finite buffer, and a CLI
    // that filled it while we were only reading stdout would block forever on its next write.
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let stderr_tail = tail.clone();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let mut tail = stderr_tail.lock().expect("stderr tail is not poisoned");
            if tail.len() == STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut decoder = stream_json::Decoder::new();
    // Set when we stop reading early — either the turn vanished or the decoder said continuing
    // is pointless. Distinguishes "kill it" from "wait for it", which matters: waiting on a
    // process that is still thinking would park this task for as long as the model takes.
    let mut cut_short = false;
    let started = tokio::time::Instant::now();
    let deadline = turn_deadline();

    loop {
        match tokio::time::timeout(LIVENESS_TICK, lines.next_line()).await {
            // Quiet, not finished: the model is thinking. Check that anyone still cares, and
            // that this turn has not been thinking for longer than a turn is allowed to take.
            Err(_elapsed) => {
                if !turns::exists(turn_id) {
                    cut_short = true;
                    break;
                }
                if started.elapsed() >= deadline {
                    turns::push(
                        turn_id,
                        AgentEvent::Error {
                            message: format!(
                                "this turn ran for {}s without finishing, so `{}` was stopped \
                                 (raise `ONRUSH_AGENT_TIMEOUT_SECS` if that is too short). Send \
                                 again — the conversation itself is intact, it lives in Claude \
                                 Code's session store.",
                                deadline.as_secs(),
                                cli::PROGRAM
                            ),
                        },
                    );
                    cut_short = true;
                    break;
                }
            }
            Ok(Ok(Some(line))) => {
                for event in decoder.line(&line) {
                    // A turn must not report success if the model never had the tools this
                    // whole feature is for. The check happens here, immediately before the
                    // `Done`, because by then the CLI has certainly finished starting its MCP
                    // servers — and it is the *only* trustworthy signal: the `init` event's
                    // `mcp_servers[].status` was measured saying `"pending"` for a bridge that
                    // went on to work perfectly. See [`super::mcp_bridge::was_contacted`].
                    if matches!(event, AgentEvent::Done { .. })
                        && !mcp_bridge::was_contacted(turn_id)
                    {
                        turns::push(
                            turn_id,
                            AgentEvent::Error {
                                message: stream_json::bridge_unreachable(),
                            },
                        );
                    }
                    turns::push(turn_id, event);
                }
                // The decoder asks for a kill in exactly one case today: the MCP bridge did not
                // connect, so the model has neither introspection nor the browser and would
                // answer confidently without them.
                if decoder.abort || !turns::exists(turn_id) {
                    cut_short = true;
                    break;
                }
            }
            // EOF: the CLI closed stdout, which it does on the way out.
            Ok(Ok(None)) => break,
            // An I/O error on stdout — a non-UTF-8 line is the realistic one (`read_line`
            // answers `InvalidData` for bytes a `Grep`/`Read` result carried out of a latin-1
            // or binary file). This arm MUST cut short, and that is not a tidiness point: once
            // we stop reading, the child's 64 KiB stdout pipe fills on its next few writes and
            // it blocks forever, so a `wait()` here would park this task permanently — no
            // terminal event, `turn.done` never set, the turn never pruned, the overlay stuck
            // with `state.turnId` set and refusing every further message, and a `claude`
            // leaked for the life of the dev server. `kill_on_drop` cannot help: nothing drops
            // a parked future.
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "dev-agent CLI stdout ended in an I/O error");
                turns::push(
                    turn_id,
                    AgentEvent::Error {
                        message: format!(
                            "could not read `{}`'s output: {e}. The turn was stopped; send \
                             again.",
                            cli::PROGRAM
                        ),
                    },
                );
                cut_short = true;
                break;
            }
        }
    }

    let status = if cut_short {
        let _ = child.kill().await;
        None
    } else {
        // Bounded: EOF says the child is on its way out, but a child that closed stdout and
        // then hung would park this task forever, and a parked task never reaps anything.
        match tokio::time::timeout(CHILD_EXIT_GRACE, child.wait()).await {
            Ok(status) => status.ok(),
            Err(_elapsed) => {
                tracing::debug!("dev-agent CLI did not exit after closing stdout; killing it");
                let _ = child.kill().await;
                None
            }
        }
    };
    // The child is gone either way, so its stderr pipe is closed and this returns promptly.
    let _ = stderr_task.await;

    // Path 1: the CLI said how it ended. `Done`/`Error` is already on the stream.
    if decoder.finished || cut_short {
        return;
    }

    // Path 2: stdout ended with nothing conclusive on it. Report the CLI's own words.
    let tail = tail.lock().expect("stderr tail is not poisoned");
    let stderr = tail
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    // A `--resume` against an id Claude Code no longer has can fail *before* it writes any
    // `result` event, so the sentence that identifies it arrives here on stderr rather than
    // through the decoder. Same answer either way: tell the overlay to forget the session, or
    // every future message repeats this failure identically and forever.
    if stream_json::is_session_gone(&stderr) {
        turns::push(turn_id, AgentEvent::SessionReset);
        turns::push(
            turn_id,
            AgentEvent::Error {
                message: stream_json::session_gone_message(),
            },
        );
        return;
    }
    let detail = if stderr.trim().is_empty() {
        "it printed nothing on stderr".to_string()
    } else {
        stderr
    };
    let message = match status {
        Some(status) if status.success() => format!(
            "`{}` exited cleanly without answering — {detail}",
            cli::PROGRAM
        ),
        Some(status) => format!("`{}` exited with {status} — {detail}", cli::PROGRAM),
        None => format!("`{}` ended unexpectedly — {detail}", cli::PROGRAM),
    };
    turns::push(turn_id, AgentEvent::Error { message });
}

/// What to say when the CLI could not be started at all.
///
/// `NotFound` gets its own sentence because it is the state every developer who has not
/// installed Claude Code starts in, and an errno tells them nothing. `/status` reports the same
/// condition on boot, but a turn can outlive that answer — the binary can be removed, or `PATH`
/// can change — so it is said again here rather than assumed to have been read.
fn spawn_error(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!(
            "`{}` is not on PATH — the dev agent runs your local Claude Code. Install it from \
             https://claude.com/claude-code and restart `rush dev`.",
            cli::PROGRAM
        )
    } else {
        format!("could not start `{}`: {e}", cli::PROGRAM)
    }
}

/// A one-line display summary of a tool's arguments for the panel's tool chip. Not sent to the
/// model — this is only ever shown to the developer.
pub(crate) fn summarize(input: &Value) -> String {
    let Some(obj) = input.as_object() else {
        return String::new();
    };
    let mut parts: Vec<String> = obj
        .iter()
        .map(|(k, v)| {
            let rendered = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let shown: String = rendered.chars().take(60).collect();
            let ellipsis = if rendered.chars().count() > 60 {
                "…"
            } else {
                ""
            };
            format!("{k}: {shown}{ellipsis}")
        })
        .collect();
    parts.sort();
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summaries_are_truncated_and_stable() {
        let long = "x".repeat(200);
        let s = summarize(&json!({ "path": long, "a": 1 }));
        assert!(s.starts_with("a: 1, path: "), "keys should be sorted: {s}");
        assert!(s.ends_with('…'), "long values should be elided: {s}");
        assert!(s.chars().count() < 100, "summary should stay short: {s}");
    }

    #[test]
    fn a_non_object_argument_summarizes_to_nothing() {
        assert_eq!(summarize(&json!("bare string")), "");
    }

    /// A missing `claude` must produce a message that says what to do about it, not an errno —
    /// this is the state every developer who has not installed Claude Code starts in.
    #[test]
    fn a_missing_cli_is_reported_as_something_the_developer_can_fix() {
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "no such file");
        let message = spawn_error(&missing);
        assert!(message.contains("not on PATH"), "got: {message}");
        assert!(message.contains("claude-code"), "got: {message}");

        // Anything else is reported verbatim rather than mislabelled as "not installed".
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert!(!spawn_error(&denied).contains("not on PATH"));
    }
}
