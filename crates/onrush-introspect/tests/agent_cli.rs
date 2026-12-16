//! The dev agent driven end to end against a **fake `claude` binary**.
//!
//! Everything else in this crate's agent tests stops at a seam: `argv()` is asserted without
//! spawning, the decoder is fed lines from a string, the bridge is driven over a router. This
//! binary is the one place where a real child process is started, really given a prompt on
//! stdin, and really decoded onto a turn's SSE stream — so it is the only test that would catch
//! the invocation and the decoder disagreeing with each other.
//!
//! **CI has no Claude Code installed and no test may require it**, so the child is a shell
//! script that replays `stream-json` captured from the real CLI 2.1.220. That is not a
//! compromise so much as the only honest option: a test that shelled out to the developer's own
//! Claude Code would spend their money, need a network, and produce different output every run.
//!
//! # Why this target sets `harness = false`
//!
//! The fake has to be found through `PATH`, because `PATH` is how the shipped code finds the
//! real one — an override hook would test a code path production never takes. Mutating `PATH`
//! means `std::env::set_var`, which is `unsafe` in edition 2024 and genuinely racy: any other
//! thread reading the environment at that moment is undefined behaviour, and libtest runs tests
//! on a thread pool. (`onrush-storage-cloud`'s `s3.rs` refuses to use it in tests for exactly
//! this reason.)
//!
//! With `harness = false` this file owns `fn main`, so the write happens while the process is
//! still single-threaded and before any runtime exists — the one arrangement in which it is
//! sound. The cost is hand-rolled test running, which is the block of scaffolding at the bottom.
//!
//! Everything here is `cfg`-gated to unix: the fake is a `/bin/sh` script. On other platforms
//! the binary compiles to a `main` that reports itself skipped rather than failing.

#[cfg(not(all(feature = "agent", unix)))]
fn main() {
    eprintln!(
        "agent_cli: skipped (needs the `agent` feature on a unix host; the fake CLI is a shell \
         script)"
    );
}

#[cfg(all(feature = "agent", unix))]
fn main() {
    imp::main()
}

#[cfg(all(feature = "agent", unix))]
mod imp {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use futures_util::StreamExt;
    use onrush_core::{Config, Environment};
    use onrush_introspect::AgentServer;
    use onrush_orm::Repo;
    use onrush_pubsub::PubSub;
    use onrush_web::AppState;
    use serde_json::Value;
    use tower::ServiceExt;

    const PATH: &str = "/__rush/dev/agent";

    /// How the fake records one argument. The onrush system prompt is multi-line prose, so a
    /// line-per-argument file could not be split back apart; this separator can appear in no
    /// flag we pass.
    const ARG_SEP: &str = "\n--%ONRUSH-ARG%--\n";

    /// The turn deadline this binary runs with, in seconds — the shipped default is ten
    /// minutes and no test can wait for that. Set once from `install_fake_cli`.
    const TEST_TURN_DEADLINE_SECS: u64 = 5;

    // ---------------------------------------------------------------- the fake CLI

    /// Write the fake `claude` into `dir` and put `dir` at the front of `PATH`.
    ///
    /// # Safety
    ///
    /// Called from `main` before the tokio runtime is built and before any test runs, so the
    /// process is single-threaded and nothing can be reading the environment concurrently.
    fn install_fake_cli(dir: &Path) {
        std::fs::create_dir_all(dir).expect("the fake CLI needs a directory");
        // SAFETY: same as `PATH` below — single-threaded, before any runtime exists.
        //
        // The shipped deadline is ten minutes, which no test can wait for. It is read from the
        // environment per turn precisely so it can be shortened here; every other test in this
        // binary finishes in a few hundred milliseconds, so this leaves a wide margin even on a
        // loaded CI runner.
        unsafe {
            std::env::set_var(
                "ONRUSH_AGENT_TIMEOUT_SECS",
                TEST_TURN_DEADLINE_SECS.to_string(),
            )
        };
        let script = FAKE_CLI.replace("@DIR@", &dir.display().to_string());
        let program = dir.join("claude");
        std::fs::write(&program, script).expect("writing the fake CLI");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("the fake CLI must be executable");
        }

        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.to_path_buf()];
        paths.extend(std::env::split_paths(&existing));
        let joined = std::env::join_paths(paths).expect("PATH is joinable");
        // SAFETY: see this function's doc — single-threaded, before any runtime exists.
        unsafe { std::env::set_var("PATH", joined) };
    }

    /// The fake, verbatim. `@DIR@` is substituted with its scratch directory.
    ///
    /// It is deliberately a poor imitation of Claude Code: it records what it was invoked with,
    /// swallows the prompt, waits for the test to say go, and replays a canned transcript. What
    /// it faithfully reproduces is the *interface* — `--version` on demand, a prompt on stdin, a
    /// JSONL stream on stdout, an exit code, and diagnostics on stderr.
    ///
    /// The `go` file is what removes the race the alternative design has: the driver reads the
    /// terminal `result` and then asks whether the MCP bridge was ever dialled, so a fake that
    /// dumped its transcript immediately would finish the turn before the test could stand in
    /// for the CLI's MCP handshake. Waiting for a file makes the ordering explicit instead of
    /// hoping a sleep is long enough on a loaded CI runner.
    const FAKE_CLI: &str = r#"#!/bin/sh
# A fake `claude`, written by onrush's dev-agent tests. Not a real agent.
DIR='@DIR@'

# The readiness probe. Answered without any of the rest, exactly as the real CLI does.
if [ "$1" = "--version" ]; then
  echo '9.9.9 (Fake Claude Code)'
  exit 0
fi

# Record the invocation for the argv assertions, one argument per record.
: > "$DIR/argv"
for a in "$@"; do
  printf '%s\n--%%ONRUSH-ARG%%--\n' "$a" >> "$DIR/argv"
done

# The prompt arrives on stdin and the pipe closing is what ends it.
cat > "$DIR/stdin"

# Wait for the test to finish standing in for the MCP handshake (bounded, so a broken test
# fails rather than hangs).
i=0
while [ ! -f "$DIR/go" ]; do
  i=$((i + 1))
  if [ "$i" -gt 400 ]; then
    echo 'fake claude: the test never said go' >&2
    exit 2
  fi
  sleep 0.05
done

# A run that dies without answering, for the stderr-reporting path.
if [ -f "$DIR/stderr" ]; then
  cat "$DIR/stderr" >&2
  exit 1
fi

cat "$DIR/stream.jsonl"
exit 0
"#;

    // ------------------------------------------------------------- canned transcripts

    /// A healthy turn: text, a `Read`, an `Edit` with the CLI's own patch, more text, success.
    /// Interleaved with the hook/rate-limit noise a real developer's environment produces, so
    /// the end-to-end path exercises the skip-unknown rule too.
    fn happy_transcript() -> String {
        [
            r#"{"type":"system","subtype":"hook_started","hook_name":"SessionStart:startup","uuid":"u1","session_id":"s"}"#,
            r#"{"type":"system","subtype":"init","cwd":"/p","session_id":"s","tools":["Edit","Glob","Grep","Read","Write"],"mcp_servers":[{"name":"onrush","status":"pending"}],"model":"claude-sonnet-4-5","permissionMode":"acceptEdits","claude_code_version":"2.1.220","uuid":"u2"}"#,
            r#"{"type":"system","subtype":"thinking_tokens","estimated_tokens":1,"uuid":"u3","session_id":"s"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"secret reasoning"}},"session_id":"s","uuid":"u4"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Retitling "}},"session_id":"s","uuid":"u5"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"the index."}},"session_id":"s","uuid":"u6"}"#,
            r#"{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"tool_use","id":"toolu_01","name":"Read","input":{"file_path":"/p/templates/posts/index.html"},"caller":{"type":"direct"}}]},"session_id":"s","uuid":"u7"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"1\t<h1>Posts</h1>","tool_use_id":"toolu_01"}]},"session_id":"s","uuid":"u8"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour"},"uuid":"u9","session_id":"s"}"#,
            r#"{"type":"assistant","message":{"id":"msg_2","role":"assistant","content":[{"type":"tool_use","id":"toolu_02","name":"Edit","input":{"replace_all":false,"file_path":"/p/templates/posts/index.html","old_string":"<h1>Posts</h1>","new_string":"<h1>All posts</h1>"},"caller":{"type":"direct"}}]},"session_id":"s","uuid":"u10"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"The file has been updated successfully.","tool_use_id":"toolu_02"}]},"tool_use_result":{"filePath":"/p/templates/posts/index.html","oldString":"<h1>Posts</h1>","newString":"<h1>All posts</h1>","originalFile":"<h1>Posts</h1>\n","structuredPatch":[{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-<h1>Posts</h1>","+<h1>All posts</h1>"]}],"userModified":false,"replaceAll":false},"session_id":"s","uuid":"u11"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Done."}},"session_id":"s","uuid":"u12"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2882,"num_turns":2,"stop_reason":"end_turn","session_id":"s","total_cost_usd":0.0123,"permission_denials":[],"terminal_reason":"completed","result":"Done.","uuid":"u13"}"#,
            // Arrives after the terminal event on a real machine; the driver must drain to EOF.
            r#"{"type":"system","subtype":"hook_response","hook_name":"Stop","exit_code":0,"outcome":"success","uuid":"u14","session_id":"s"}"#,
        ]
        .join("\n")
            + "\n"
    }

    /// A turn the CLI itself failed: the budget guard tripped. `stop_reason` is still
    /// `end_turn`, which is why the decoder keys off `subtype`.
    fn budget_transcript() -> String {
        [
            r#"{"type":"system","subtype":"init","cwd":"/p","session_id":"s","tools":["Edit","Glob","Grep","Read","Write"],"mcp_servers":[{"name":"onrush","status":"pending"}],"uuid":"u1"}"#,
            r#"{"type":"result","subtype":"error_max_budget_usd","is_error":true,"duration_ms":9299,"num_turns":1,"stop_reason":"end_turn","session_id":"s","total_cost_usd":0.03,"terminal_reason":"budget_exhausted","errors":["Reached maximum budget ($0.001)"],"uuid":"u2"}"#,
        ]
        .join("\n")
            + "\n"
    }

    // ------------------------------------------------------------------ test harness bits

    async fn dev_app() -> Router {
        let repo = Repo::builder().connect("sqlite::memory:").await.unwrap();
        let config = Config {
            environment: Environment::Development,
            host: "http://localhost:4321".into(),
            ..Config::for_test()
        };
        // This fixture runs only a canned CLI transcript, never a provider.
        let state = AppState::new(&config, repo, PubSub::new()).manage(
            onrush_introspect::agent::AgentApproval(std::sync::Arc::new(|_| true)),
        );
        AgentServer::new().routes(PATH).with_state(state)
    }

    fn agent_post(path: &str, body: String) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("x-rush-agent", "1")
            // Fail-closed: the gate refuses a request with no `Host` at all, so every request
            // this binary makes has to look like the loopback one a real client sends.
            .header("host", "localhost:4321")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    async fn json_body(resp: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).expect("a JSON body")
    }

    /// Everything one fake run needs staged on disk.
    struct Fake {
        dir: PathBuf,
    }

    impl Fake {
        fn stage(&self, transcript: &str) {
            self.stage_bytes(transcript.as_bytes());
        }

        /// Stage a transcript that is not necessarily valid UTF-8 — the one thing `stage`
        /// cannot express, and the input the driver used to hang on.
        fn stage_bytes(&self, transcript: &[u8]) {
            let _ = std::fs::remove_file(self.dir.join("go"));
            let _ = std::fs::remove_file(self.dir.join("stderr"));
            let _ = std::fs::remove_file(self.dir.join("argv"));
            let _ = std::fs::remove_file(self.dir.join("stdin"));
            std::fs::write(self.dir.join("stream.jsonl"), transcript).unwrap();
        }

        /// Make the next run die without answering, printing `message` on stderr.
        fn die_with(&self, message: &str) {
            std::fs::write(self.dir.join("stderr"), message).unwrap();
        }

        fn go(&self) {
            std::fs::write(self.dir.join("go"), "").unwrap();
        }

        fn stdin(&self) -> String {
            std::fs::read_to_string(self.dir.join("stdin")).unwrap_or_default()
        }

        /// The invocation the child actually received, as the shipped code built it.
        fn argv(&self) -> Vec<String> {
            let raw = std::fs::read_to_string(self.dir.join("argv")).unwrap_or_default();
            raw.split(ARG_SEP)
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .collect()
        }
    }

    /// Read the turn id out of a `POST /turns` body.
    ///
    /// Deliberately goes through the **string** form rather than `as_u64`. The wire type is a
    /// string because turn ids are random `u64`s that overflow JavaScript's safe integer range,
    /// and a bare number is silently rounded by the browser's `JSON.parse` — see the comment on
    /// the response in `agent/mod.rs`. Parsing it the way the overlay does keeps these tests
    /// honest: `as_u64` would happily accept a number again and the regression would return
    /// with every Rust test still green.
    fn turn_id_of(started: &Value) -> u64 {
        started["turn_id"]
            .as_str()
            .expect("the turn id must be a STRING on the wire — a JSON number loses precision in the browser")
            .parse()
            .expect("the turn id string must parse back to the u64 the server issued")
    }

    /// Stand in for the CLI's MCP handshake: dial this turn's bridge and ask for the tool list.
    ///
    /// This is the exchange `mcp_bridge::was_contacted` records, and the driver refuses to let a
    /// turn report success without it. Issuing it over the same router the CLI would have dialled
    /// means the health signal is exercised rather than bypassed.
    async fn handshake_bridge(app: &Router, turn_id: u64) {
        let resp = app
            .clone()
            .oneshot(agent_post(
                &format!("{PATH}/mcp/{turn_id}"),
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the bridge must answer the CLI's tool list"
        );
    }

    /// Read a turn's SSE stream until it ends, returning the decoded `data:` payloads.
    ///
    /// Read incrementally rather than collected: a turn still in flight has an open stream, so
    /// buffering the whole body would park forever. After a terminal event there is a short
    /// grace read, because the driver can emit `Error` immediately followed by `Done` and
    /// stopping at the first terminal event would hide the pair.
    async fn read_events(app: &Router, turn_id: u64) -> Vec<Value> {
        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("{PATH}/turns/{turn_id}/events"))
                    .header("host", "localhost:4321")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let mut stream = resp.into_body().into_data_stream();
        let mut buffered = String::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut grace: Option<Instant> = None;

        loop {
            let budget = match grace {
                Some(until) => until.saturating_duration_since(Instant::now()),
                None => deadline.saturating_duration_since(Instant::now()),
            };
            if budget.is_zero() {
                break;
            }
            match tokio::time::timeout(budget, stream.next()).await {
                Ok(Some(Ok(chunk))) => buffered.push_str(&String::from_utf8_lossy(&chunk)),
                // EOF, an I/O error, or the grace window closing: nothing more is coming.
                Ok(_) | Err(_) => break,
            }
            if grace.is_none() && has_terminal_event(&buffered) {
                grace = Some(Instant::now() + Duration::from_millis(300));
            }
        }

        assert!(
            has_terminal_event(&buffered),
            "the turn never finished within the deadline; stream so far:\n{buffered}"
        );
        parse_sse(&buffered)
    }

    fn parse_sse(body: &str) -> Vec<Value> {
        body.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str(data).ok())
            .collect()
    }

    fn has_terminal_event(body: &str) -> bool {
        parse_sse(body)
            .iter()
            .any(|e| matches!(e["type"].as_str(), Some("done" | "error")))
    }

    fn kinds(events: &[Value]) -> Vec<&str> {
        events.iter().filter_map(|e| e["type"].as_str()).collect()
    }

    /// `POST /turns`, returning the whole response body.
    async fn start_turn(app: &Router, message: &str, session_id: Option<&str>) -> Value {
        let body = match session_id {
            Some(id) => serde_json::json!({ "message": message, "session_id": id }),
            None => serde_json::json!({ "message": message }),
        };
        let resp = app
            .clone()
            .oneshot(agent_post(&format!("{PATH}/turns"), body.to_string()))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::ACCEPTED,
            "a well-formed turn must be accepted"
        );
        json_body(resp).await
    }

    // ------------------------------------------------------------------------- the tests

    /// The probe finds the fake through `PATH` and reports it — the same code path that finds a
    /// developer's real Claude Code, exercised without one.
    async fn the_probe_finds_the_cli_on_path(_fake: &Fake) {
        let app = dev_app().await;
        let resp = app
            .oneshot(
                Request::get(format!("{PATH}/status"))
                    .header("x-rush-agent", "1")
                    .header("host", "localhost:4321")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let json = json_body(resp).await;
        assert_eq!(json["configured"], serde_json::json!(true), "got {json}");
        assert!(
            json["version"].as_str().is_some_and(|v| v.contains("Fake")),
            "the probe must report what `claude --version` said: {json}"
        );
        assert!(
            json["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("/claude")),
            "the probe must report where it found the binary: {json}"
        );
    }

    /// The turn id must survive the trip through a browser.
    ///
    /// Found in a live run, not by this suite: the panel subscribed to
    /// `…482000/events` for a turn the server had issued as `…482462` and got a 404, so a turn
    /// that was running perfectly well was reported to the developer as lost. Turn ids are
    /// random `u64`s, so they sit far above `Number.MAX_SAFE_INTEGER`, and a JSON *number* is
    /// rounded to the nearest double by `JSON.parse` before any overlay code runs.
    ///
    /// Every other test in this file was blind to it: they read the body with `serde_json`,
    /// which round-trips `u64` exactly. So this test does what the browser does — forces the id
    /// through `f64` — and asserts that doing so would *change* it. That is what makes the
    /// string form load-bearing rather than stylistic: if someone converts it back to a number
    /// and the id no longer overflows a double, this test fails and says why.
    async fn the_turn_id_survives_a_browser(fake: &Fake) {
        fake.stage(&happy_transcript());
        let app = dev_app().await;

        let started = start_turn(&app, "hello", None).await;
        let raw = started["turn_id"]
            .as_str()
            .expect("the turn id must be a string on the wire");
        let id = turn_id_of(&started);

        assert_eq!(
            raw.parse::<u64>().ok(),
            Some(id),
            "the string must be the exact id, not a truncated or formatted rendering"
        );

        // The hazard, stated against a FIXED id rather than the one this run happened to draw.
        // `turns::create` samples the whole `u64` range, so an issued id is only above the
        // double's exact range about 2047 times out of 2048 — asserting on the sampled value
        // would hand the suite a ~0.05% flake, which is worse than no assertion at all. What is
        // deterministic is that the id *space* extends past 2^53, so a JSON number cannot carry
        // every id this endpoint can issue. (Observed in the wild at 7789977362480482462, which
        // reaches the browser as …482000.)
        const OBSERVED: u64 = 7_789_977_362_480_482_462;
        assert_ne!(
            OBSERVED as f64 as u64, OBSERVED,
            "a JSON number rounds this id to {} — the string form is what prevents it",
            OBSERVED as f64 as u64
        );

        // And the id as sent is the id the stream answers to — the hop that 404'd in the wild.
        handshake_bridge(&app, id).await;
        fake.go();
        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("{PATH}/turns/{raw}/events"))
                    // The events route is the one exempt from `X-Rush-Agent` (EventSource cannot
                    // set headers); `Host` is what guards it, and it is fail-closed.
                    .header("host", "localhost:4321")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the event stream must accept the id exactly as it was handed to the browser"
        );

        // Drain the turn before returning. The fake records every child's prompt to one shared
        // `$DIR/stdin`, so a test that leaves its child alive races the next test's child on that
        // file: the prompts interleave and the *other* test fails, reporting a corrupted prompt
        // ("hellole the posts index") that says nothing about the test that actually caused it.
        // Measured at a 25% failure rate across eight runs before this drain was added.
        read_events(&app, id).await;
    }

    /// **The end-to-end test.** One user message becomes a real child process, whose canned
    /// stdout becomes exactly the documented event sequence on the turn's SSE stream.
    async fn a_turn_runs_the_cli_and_streams_the_documented_events(fake: &Fake) {
        fake.stage(&happy_transcript());
        let app = dev_app().await;

        let started = start_turn(&app, "retitle the posts index", None).await;
        let turn_id = turn_id_of(&started);
        let session_id = started["session_id"]
            .as_str()
            .expect("a session id comes back with the turn id")
            .to_string();
        assert_eq!(
            session_id.len(),
            36,
            "the server mints the session UUID so the overlay can store it before any output \
             arrives: {session_id}"
        );

        handshake_bridge(&app, turn_id).await;
        fake.go();

        let events = read_events(&app, turn_id).await;
        assert_eq!(
            kinds(&events),
            [
                "text",       // "Retitling "
                "text",       // "the index."
                "tool_start", // Read
                "tool_end",
                "tool_start", // Edit
                "diff",       // …built from the CLI's own structuredPatch
                "tool_end",
                "text", // "Done."
                "done",
            ],
            "the stream the panel receives must match the documented mapping: {events:#?}"
        );

        // The prompt travelled on stdin, not argv — no escaping, no length limit.
        assert_eq!(fake.stdin().trim(), "retitle the posts index");

        // Chain-of-thought rode the same channel as the visible text and must not have reached
        // the panel.
        let rendered = serde_json::to_string(&events).unwrap();
        assert!(
            !rendered.contains("secret reasoning"),
            "thinking deltas must never be rendered as assistant text: {rendered}"
        );

        // The diff is the CLI's patch, addressed to the file it edited.
        let diff = events.iter().find(|e| e["type"] == "diff").unwrap();
        assert!(
            diff["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("index.html")),
            "got {diff}"
        );
        assert!(
            diff["diff"]
                .as_str()
                .is_some_and(|d| d.contains("+<h1>All posts</h1>")),
            "got {diff}"
        );
    }

    /// The invocation a real spawn produces, read back off the child itself.
    ///
    /// The unit-level argv snapshot asserts what `argv()` returns; this asserts what a process
    /// was actually started with, which is the thing the security review was about. A refactor
    /// that built the right vector and then dropped it on the floor would pass the former.
    async fn the_spawned_process_receives_the_reviewed_flags(fake: &Fake) {
        fake.stage(&happy_transcript());
        let app = dev_app().await;
        let started = start_turn(&app, "look around", None).await;
        let turn_id = turn_id_of(&started);
        handshake_bridge(&app, turn_id).await;
        fake.go();
        read_events(&app, turn_id).await;

        let argv = fake.argv();
        let joined = argv.join(" ");
        let pair = |flag: &str| -> String {
            let i = argv
                .iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("`{flag}` never reached the child: {joined}"));
            argv[i + 1].clone()
        };

        assert_eq!(
            pair("--permission-mode"),
            "acceptEdits",
            "the child was started with a different permission posture than the reviewed one"
        );
        assert_eq!(
            pair("--tools"),
            "Read,Grep,Glob",
            "the child's capability grant changed. `Edit`/`Write` must stay out: writes go \
             through onrush's own MCP tools so project-root containment is enforced by this \
             repo's code rather than by the CLI's workspace default"
        );
        assert!(
            !joined.contains("Bash"),
            "a shell tool reached the child — a loopback HTTP endpoint that can run commands is \
             not the feature that was reviewed: {joined}"
        );
        assert!(
            argv.iter().any(|a| a == "--strict-mcp-config"),
            "without this the developer's personal MCP servers joined the turn: {joined}"
        );

        // The deny-list has to arrive intact: a settings object that fails schema validation is
        // discarded silently by the CLI in `-p` mode, so "the flag was present" is not enough.
        let settings: Value =
            serde_json::from_str(&pair("--settings")).expect("--settings carries inline JSON");
        let deny: Vec<&str> = settings["permissions"]["deny"]
            .as_array()
            .expect("`deny` must be an array or the CLI ignores the whole object")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for path in ["./**/.env*", "./**/.git/**", "./**/target/**", "./**/*.db"] {
            assert!(
                deny.contains(&format!("Read({path})").as_str()),
                "`{path}` reached the child readable: {deny:?}"
            );
            assert!(
                deny.contains(&format!("Edit({path})").as_str()),
                "`{path}` reached the child writable — a Read rule alone does not block Write: \
                 {deny:?}"
            );
        }

        // And the bridge the child was pointed at is ours, and only ours.
        let mcp: Value =
            serde_json::from_str(&pair("--mcp-config")).expect("--mcp-config carries inline JSON");
        let servers = mcp["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 1, "exactly one MCP server: {mcp}");
        assert!(
            servers["onrush"]["url"]
                .as_str()
                .is_some_and(|u| u.ends_with(&format!("/mcp/{turn_id}"))),
            "the child must be pointed at THIS turn's bridge: {mcp}"
        );
    }

    /// The first message opens a session; the second resumes it. Asserted on the child's own
    /// argv, because this is what makes the conversation survive a `rush dev` rebuild.
    async fn the_second_message_resumes_the_session_the_first_opened(fake: &Fake) {
        let app = dev_app().await;

        fake.stage(&happy_transcript());
        let first = start_turn(&app, "hello", None).await;
        let first_turn = turn_id_of(&first);
        let session = first["session_id"].as_str().unwrap().to_string();
        handshake_bridge(&app, first_turn).await;
        fake.go();
        read_events(&app, first_turn).await;

        let argv = fake.argv();
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--session-id" && w[1] == session),
            "the first message must open the session under the id handed to the overlay: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "--resume"),
            "there is nothing to resume on the first message: {argv:?}"
        );

        fake.stage(&happy_transcript());
        let second = start_turn(&app, "and again", Some(&session)).await;
        let second_turn = turn_id_of(&second);
        assert_eq!(
            second["session_id"].as_str(),
            Some(session.as_str()),
            "the conversation id must survive the turn: {second}"
        );
        handshake_bridge(&app, second_turn).await;
        fake.go();
        read_events(&app, second_turn).await;

        let argv = fake.argv();
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--resume" && w[1] == session),
            "the second message must resume, not re-open: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "--session-id"),
            "`--session-id` on an existing conversation is refused by the CLI outright: {argv:?}"
        );
    }

    /// A turn whose CLI never dialled the bridge is reported, not quietly allowed to succeed.
    ///
    /// This is the failure the whole health signal exists for: the run exits 0 and the model
    /// answers confidently, having had neither introspection nor browser tools. Here the fake
    /// genuinely never contacts the bridge — the test simply skips the handshake — so nothing
    /// is stubbed to make the check fire.
    async fn a_turn_whose_bridge_was_never_dialled_says_so(fake: &Fake) {
        fake.stage(&happy_transcript());
        let app = dev_app().await;
        let started = start_turn(&app, "what routes exist?", None).await;
        let turn_id = turn_id_of(&started);
        // No handshake_bridge: this CLI answered without ever asking us for a tool.
        fake.go();

        let events = read_events(&app, turn_id).await;
        let kinds = kinds(&events);
        let error_at = kinds.iter().position(|k| *k == "error");
        let done_at = kinds.iter().position(|k| *k == "done");
        assert!(
            matches!((error_at, done_at), (Some(e), Some(d)) if e < d),
            "an unreachable bridge must be reported BEFORE the turn reports success: {kinds:?}"
        );
        let message = events
            .iter()
            .find(|e| e["type"] == "error")
            .and_then(|e| e["message"].as_str())
            .unwrap_or_default();
        assert!(
            message.contains("MCP bridge"),
            "the developer needs to know the answer was inferred, not observed: {message}"
        );
    }

    /// A failure the CLI itself reports arrives as an `Error`, not as a silently truncated turn.
    async fn a_cli_reported_failure_becomes_an_error_event(fake: &Fake) {
        fake.stage(&budget_transcript());
        let app = dev_app().await;
        let started = start_turn(&app, "count to a million", None).await;
        let turn_id = turn_id_of(&started);
        fake.go();

        let events = read_events(&app, turn_id).await;
        assert_eq!(
            kinds(&events),
            ["error"],
            "a budget stop is a failure even though its stop_reason is `end_turn`: {events:#?}"
        );
        let message = events[0]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("Reached maximum budget"),
            "the CLI's own words beat anything we would write: {message}"
        );
        assert!(
            message.contains("ONRUSH_AGENT_MAX_USD"),
            "…and the developer needs to be told which knob raises it: {message}"
        );
    }

    /// A CLI that dies without saying anything on stdout is reported through its **stderr**,
    /// which is where "not logged in" and "unknown flag" actually appear.
    async fn a_cli_that_dies_without_answering_reports_its_stderr(fake: &Fake) {
        fake.stage("");
        fake.die_with("Invalid API key · Please run /login\n");
        let app = dev_app().await;
        let started = start_turn(&app, "hello", None).await;
        let turn_id = turn_id_of(&started);
        fake.go();

        let events = read_events(&app, turn_id).await;
        assert_eq!(kinds(&events), ["error"], "{events:#?}");
        let message = events[0]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("Please run /login"),
            "the CLI's stderr is the only useful diagnostic here: {message}"
        );
        assert!(
            message.contains("exited with"),
            "…and the developer should be told it was the child that failed: {message}"
        );
    }

    /// A line of non-UTF-8 on stdout must **end** the turn, not park the driver forever.
    ///
    /// The realistic source is a `Grep` or `Read` result carrying bytes out of a latin-1 or
    /// binary file. `read_line` answers `ErrorKind::InvalidData`, and the version of the driver
    /// that broke out of the read loop *without* killing the child then called `child.wait()`
    /// on a process that was still writing: its 64 KiB stdout pipe filled, the CLI blocked on
    /// the write that overflowed it, and `wait()` blocked with it. The turn never got a
    /// terminal event, so it was never marked done, never pruned, and the overlay sat on it
    /// with `state.turnId` set, refusing every further message until `rush dev` restarted. This
    /// test would have hung there; now it must finish with an error.
    async fn a_non_utf8_line_on_stdout_ends_the_turn_instead_of_hanging(fake: &Fake) {
        let mut transcript: Vec<u8> = Vec::new();
        transcript.extend_from_slice(
            br#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Looking."}},"session_id":"s","uuid":"u1"}"#,
        );
        transcript.push(b'\n');
        // A tool result that dragged bytes out of a non-UTF-8 file.
        transcript.extend_from_slice(br#"{"type":"user","message":{"role":"user","content":"#);
        transcript.push(0xff);
        transcript.push(b'\n');
        // Everything after it is what the child would still be trying to write.
        for i in 0..500 {
            transcript.extend_from_slice(
                format!(
                    r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"padding {i} — enough to overflow a 64 KiB pipe if nobody is reading it"}}}},"session_id":"s","uuid":"p{i}"}}"#
                )
                .as_bytes(),
            );
            transcript.push(b'\n');
        }
        transcript.extend_from_slice(
            br#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"s","uuid":"u9"}"#,
        );
        transcript.push(b'\n');
        fake.stage_bytes(&transcript);

        let app = dev_app().await;
        let started = start_turn(&app, "read that file", None).await;
        let turn_id = turn_id_of(&started);
        handshake_bridge(&app, turn_id).await;
        fake.go();

        let events = read_events(&app, turn_id).await;
        let kinds = kinds(&events);
        assert_eq!(
            kinds.last(),
            Some(&"error"),
            "an unreadable stdout must end the turn with an error, not silence: {events:#?}"
        );
        let message = events
            .iter()
            .rev()
            .find(|e| e["type"] == "error")
            .and_then(|e| e["message"].as_str())
            .unwrap_or_default();
        assert!(
            message.contains("output"),
            "the developer should be told it was the child's output that failed: {message}"
        );
    }

    /// A turn that never finishes is stopped by the wall clock rather than spinning forever.
    ///
    /// The liveness tick bounds nothing on its own: it re-checks `turns::exists`, which stays
    /// true until 32 *further* turns evict this one — and the overlay refuses to start another
    /// turn while this one is open, so the developer cannot produce them. Without the deadline
    /// the only way out of a wedged `claude` is restarting `rush dev`.
    ///
    /// The fake here simply never receives its `go` file, so it genuinely produces nothing —
    /// the stall is real rather than simulated. The harness shortens the deadline to
    /// [`TEST_TURN_DEADLINE_SECS`] before any runtime exists; see `install_fake_cli`.
    async fn a_turn_that_never_finishes_is_stopped_by_the_deadline(fake: &Fake) {
        fake.stage(&happy_transcript());
        let app = dev_app().await;
        let started = start_turn(&app, "wedge, please", None).await;
        let turn_id = turn_id_of(&started);
        // Deliberately no `fake.go()`: this child will never write a byte.

        let events = read_events(&app, turn_id).await;
        assert_eq!(
            kinds(&events),
            ["error"],
            "a wedged turn must fail rather than spin: {events:#?}"
        );
        let message = events[0]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("{TEST_TURN_DEADLINE_SECS}s")),
            "the message should say how long it waited: {message}"
        );
        assert!(
            message.contains("ONRUSH_AGENT_TIMEOUT_SECS"),
            "…and which knob raises it, since a deep refactor really can run long: {message}"
        );
        // Let the next test start from a clean fake.
        fake.go();
    }

    /// The stop button, end to end: a turn in flight can be abandoned, and abandoning it is
    /// what reaps the child.
    ///
    /// The `DELETE` removes the turn from the registry, which is the entire cancellation
    /// mechanism — the driver re-checks `turns::exists` on every liveness tick and kills the
    /// `claude` process the moment it is gone. Afterwards the turn is unaddressable, which is
    /// what releases the overlay to send its next message.
    async fn a_turn_in_flight_can_be_abandoned(fake: &Fake) {
        fake.stage(&happy_transcript());
        let app = dev_app().await;
        let started = start_turn(&app, "take your time", None).await;
        let turn_id = turn_id_of(&started);
        // No `go`: the child is alive and will not answer, which is the state a stop button
        // exists for.

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("{PATH}/turns/{turn_id}"))
                    .header("x-rush-agent", "1")
                    .header("host", "localhost:4321")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "the turn was abandoned"
        );

        // Gone from the registry, so the stream that the panel was reading it on is a 404 —
        // and the driver's next tick sees the same absence and kills the child.
        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("{PATH}/turns/{turn_id}/events"))
                    .header("host", "localhost:4321")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "an abandoned turn must not still be addressable"
        );

        // And the panel is usable again: a fresh turn runs to completion straight afterwards.
        fake.stage(&happy_transcript());
        let next = start_turn(&app, "now this one", None).await;
        let next_id = turn_id_of(&next);
        handshake_bridge(&app, next_id).await;
        fake.go();
        let events = read_events(&app, next_id).await;
        assert_eq!(
            kinds(&events).last(),
            Some(&"done"),
            "the next turn after a cancellation must work: {events:#?}"
        );
    }

    /// A `--resume` against a session Claude Code no longer has must leave the panel able to
    /// send its next message.
    ///
    /// The failure arrives here on **stderr**, not through the decoder: the CLI can reject the
    /// id before it writes any `result` event at all. Either way the answer has to be the same,
    /// because the stored session id was otherwise permanent — nothing on either side ever
    /// cleared it, so `--resume <dead uuid>` was the shape of every future message, forever.
    async fn a_resume_against_a_dead_session_tells_the_panel_to_forget_it(fake: &Fake) {
        fake.stage("");
        fake.die_with(
            "No conversation found with session ID: 8b742024-f8f6-47a1-8288-6d09df3cbe11\n",
        );
        let app = dev_app().await;
        let started = start_turn(
            &app,
            "carry on",
            Some("8b742024-f8f6-47a1-8288-6d09df3cbe11"),
        )
        .await;
        let turn_id = turn_id_of(&started);
        fake.go();

        let events = read_events(&app, turn_id).await;
        assert_eq!(
            kinds(&events),
            ["session_reset", "error"],
            "a dead session has to be cleared, and cleared BEFORE the event that ends the turn \
             in the panel: {events:#?}"
        );
    }

    // -------------------------------------------------------------------- the runner

    pub fn main() {
        let dir = onrush_test::unique_temp_dir("dev-agent-fake-cli");
        install_fake_cli(&dir);
        let fake = Fake { dir: dir.clone() };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");

        let mut failed: Vec<&str> = Vec::new();
        // Counted rather than written out, so the summary cannot drift from the list below —
        // it already had, reporting seven for nine tests.
        let mut ran = 0usize;
        macro_rules! run {
            ($test:path) => {{
                let name = stringify!($test).rsplit("::").next().unwrap_or("test");
                eprint!("test {name} ... ");
                ran += 1;
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rt.block_on($test(&fake))
                }));
                if outcome.is_ok() {
                    eprintln!("ok");
                } else {
                    eprintln!("FAILED");
                    failed.push(name);
                }
            }};
        }

        eprintln!(
            "\nrunning the dev agent against a fake `claude` at {}",
            dir.display()
        );
        run!(the_probe_finds_the_cli_on_path);
        run!(the_turn_id_survives_a_browser);
        run!(a_turn_runs_the_cli_and_streams_the_documented_events);
        run!(the_spawned_process_receives_the_reviewed_flags);
        run!(the_second_message_resumes_the_session_the_first_opened);
        run!(a_turn_whose_bridge_was_never_dialled_says_so);
        run!(a_cli_reported_failure_becomes_an_error_event);
        run!(a_cli_that_dies_without_answering_reports_its_stderr);
        run!(a_non_utf8_line_on_stdout_ends_the_turn_instead_of_hanging);
        run!(a_turn_that_never_finishes_is_stopped_by_the_deadline);
        run!(a_turn_in_flight_can_be_abandoned);
        run!(a_resume_against_a_dead_session_tells_the_panel_to_forget_it);

        let _ = std::fs::remove_dir_all(&dir);
        if failed.is_empty() {
            eprintln!("\ntest result: ok. {ran} passed; 0 failed\n");
        } else {
            eprintln!(
                "\ntest result: FAILED. {} failed: {failed:?}\n",
                failed.len()
            );
            std::process::exit(1);
        }
    }
}
