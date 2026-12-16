//! Property-based conformance tests: does onrush's **wire output** satisfy what the MCP spec
//! requires of it, for **both eras** — rather than "does onrush's own type serialize the way
//! onrush's own type serializes."
//!
//! ## Why this file exists
//!
//! Three MCP bugs shipped in one week, and every one of them passed the whole existing test
//! suite:
//!
//! - **#157**: the era test asked "does `_meta` exist" instead of "does `_meta` name a modern
//!   key." A legacy client's first real request after `initialize` got `400`.
//! - **#170/#171**: `structuredContent` carried a bare string for a legacy client, whose schema
//!   validator requires an object. Roughly 15 write tools failed client-side *after the write
//!   had landed* — the model was told a change failed when it had, in fact, happened.
//! - **#172**: an object-shaped tool parameter got the empty schema `{}`. A client that infers a
//!   form field's shape from its schema had nothing telling it "object" and serialized the
//!   argument as a string instead. `#[derive(ArgSchema)]` closed that; the residue is #178.
//!
//! Every existing test that would have caught these asserts on a serialized `ToolResult`/`Tool`
//! in isolation — never on the full `tools/list`/`tools/call` envelope the way a real client
//! reads it. This file closes that gap with one reusable check
//! ([`assert_tool_result_satisfies_the_spec`]) applied to *every* tool a fixture server exposes,
//! plus one schema check ([`assert_input_schema_is_spec_valid`]) applied to `tools/list` itself.
//! Each assertion below is commented with the spec sentence it enforces — verbatim quotes from
//! <https://modelcontextprotocol.io/specification/2025-11-25/server/tools>,
//! <https://modelcontextprotocol.io/specification/2026-07-28/server/tools>,
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/index> (the `_meta` and
//! error-code rules a refusal must satisfy), and <https://www.jsonrpc.org/specification> (the
//! envelope every JSON-RPC response, success or failure, must satisfy), fetched while writing
//! this file, not restated from memory.
//!
//! ## The rule of the file
//!
//! Every assertion here must rest on a sentence a client can rely on: a spec **MUST**, or a
//! field the schema declares required. The spec's worked examples are illustrations, not
//! requirements — an assertion justified only by "every example on the page does it" pins
//! onrush's current output rather than the contract, and goes red the day a conformant change
//! lands. (The schema says `isError?: boolean`, "If not set, this is assumed to be false" — so
//! this file reads `isError` the way a client does, absent-means-false, instead of requiring it
//! to be present.) If you cannot cite the sentence, the assertion belongs in a unit test of
//! onrush's own types, not here.
//!
//! ## No known-live gap
//!
//! This file used to pin one, and it is now closed:
//!
//! - **#178** — #172's residue, and a narrower thing than #172 was. #172 itself was fixed by
//!   `#[derive(ArgSchema)]`: a parameter whose shape you know gets a real schema. What was left
//!   was that there was no spelling for "any JSON *object*" as distinct from "any JSON value",
//!   so a genuinely free-form object parameter had only `serde_json::Value`, whose schema is
//!   `{}`. `impl ArgSchema for Map<String, Value>` (`crates/onrush-mcp/src/schema.rs`) is that
//!   spelling; `create_note`'s `filters` uses it, and the test at the bottom of this file
//!   asserts the `{"type": "object"}` a client now reads. A bare `Value` still says `{}` — it
//!   still honestly means "any value" — and `ToolDef` still warns at registration for it.
//!
//! One bug this file *found* is already closed: **#175** — a `requestState`-only MRTR result
//! reached a legacy client with no `content`, so the client rejected a tool that had actually
//! run. The merged fix refuses the call outright instead: a legacy request declares no
//! `clientCapabilities` at all, so it gets a `MissingRequiredClientCapabilityError` (`-32021`,
//! the same error the base spec already requires for *any* capability a caller didn't declare)
//! rather than the malformed result. `export_notes`'s legacy case (`Expect::Refused`) asserts
//! that refusal and passes. There is no deliberately-red assertion left in this file.
//!
//! Reuses `tests/legacy.rs`'s real-transport harness (the same `send`/`post` shape, POSTing
//! through the actual `axum::Router` rather than calling internal functions directly) — every
//! test file in this crate's `tests/` duplicates that small harness rather than sharing one
//! (see `tests/dispatch.rs`, `tests/macro_tool.rs`), and this file follows the same pattern.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use onrush_core::Result;
use onrush_orm::{Resource, toasty};
use onrush_web::AppState;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use onrush_mcp::{ArgSchema, InputRequiredResult, Mcp, ToolDef, ToolOutcome, mcp_tool, protocol};

// --- fixture tools -----------------------------------------------------------------------
//
// One tool per return shape a real app actually produces (see `tests/legacy.rs`'s `value_tool`
// for the previous, narrower version of this idea — bare scalars only, hand-built with
// `ToolDef::from_handler`). These are authored with `#[mcp_tool]` instead, so both their
// results *and* their `inputSchema`s go through onrush's real authoring path — the path #172
// lived in, and where its residue #178 still does.

/// The shape that broke #170/#171: a write tool's natural return is a confirmation string, not
/// a structured object. Also #178's fixture: `filters` is a free-form JSON *object* (a query
/// filter document) whose members are not known ahead of time, spelled with the
/// `serde_json::Map<String, Value>` escape hatch #178 added — see the #178 test at the bottom
/// of this file for the schema a client is served for it.
#[mcp_tool]
async fn create_note(title: String, filters: Map<String, Value>) -> Result<String> {
    let _ = filters;
    Ok(format!("created note {title:?}"))
}

/// A struct/object return — the ordinary shape for a "get" tool.
#[derive(Debug, Serialize)]
struct NoteView {
    id: i64,
    title: String,
}

#[mcp_tool]
async fn get_note(id: i64) -> Result<NoteView> {
    Ok(NoteView {
        id,
        title: "sample".to_string(),
    })
}

/// A `Vec<T>` return.
#[mcp_tool]
async fn list_note_ids() -> Result<Vec<i64>> {
    Ok(vec![1, 2, 3])
}

/// An integer return.
#[mcp_tool]
async fn count_notes() -> Result<i64> {
    Ok(3)
}

/// A bool return.
#[mcp_tool]
async fn notes_enabled() -> Result<bool> {
    Ok(true)
}

/// A tool that always fails — the `isError: true` shape. `bad_request` is a *public*
/// `onrush_core::Error`, so its message reaches the client verbatim (see
/// `macro_support::tool_error_text`); that's what a client's error-content text is supposed to
/// look like, not the generic "internal error" an unclassified failure gets redacted to.
#[mcp_tool]
async fn always_fails() -> Result<String> {
    Err(onrush_core::Error::bad_request("always fails, on purpose"))
}

/// **#175's shape — the regression fixture for a bug this file found, now fixed.** A
/// `requestState`-only MRTR interim result ("call me again with this token", no
/// `inputRequests`) is the one MRTR result that clears capability gating for *every* caller,
/// because gating (MRTR Server Requirement #7) inspects only `inputRequests`. So it used to
/// reach a legacy client too — carrying no `content`, which 2025-11-25's `CallToolResult`
/// requires — and the client rejected a tool that ran. The merged fix refuses the call
/// outright instead (`Expect::Refused` below); the legacy-era call of this fixture in
/// [`every_fixture_tool_result_satisfies_its_eras_envelope_rules`] asserts that refusal and
/// keeps the fix from regressing.
///
/// Built with [`ToolDef::from_handler`] rather than `#[mcp_tool]` because the macro has no
/// MRTR spelling — `from_handler` is the real authoring path for MRTR tools (see
/// `tests/mrtr.rs`).
fn export_notes() -> ToolDef {
    ToolDef::from_handler(
        "export_notes",
        "Start a notes export; call again with the returned requestState to collect it",
        json!({ "type": "object", "additionalProperties": false }),
        |ctx, _args| async move {
            let request_state = ctx.mint_request_state(json!({ "step": "collect" }))?;
            Ok(ToolOutcome::InputRequired(
                InputRequiredResult::new().request_state(request_state),
            ))
        },
    )
}

fn fixture_app(state: AppState) -> axum::Router {
    Mcp::new("client-contract-test")
        .tool(create_note)
        .tool(get_note)
        .tool(list_note_ids)
        .tool(count_notes)
        .tool(notes_enabled)
        .tool(always_fails)
        .tool(export_notes)
        .routes("/mcp")
        .with_state(state)
}

/// What kind of result envelope a fixture call should produce.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Completed successfully (`isError` false or absent).
    Success,
    /// Completed as a tool execution error (`isError: true`).
    ToolError,
    /// An MRTR interim result (`resultType: "input_required"`). Modern-only: 2025-11-25 has no
    /// interim results and no `resultType` at all, so a tool whose modern-era result is
    /// `InputRequired` gets a different outcome under legacy — see [`Refused`](Expect::Refused).
    InputRequired,
    /// Refused outright: the call never produces a `result` at all — a JSON-RPC **error**
    /// response instead. Carries the expected `error.code`.
    ///
    /// This is what a legacy call gets in place of `InputRequired`. 2026-07-28's base spec,
    /// `_meta`'s Per-request protocol fields: "A server MUST NOT rely on capabilities the
    /// client has not declared. If processing a request requires a capability the client did
    /// not include in `clientCapabilities`, the server MUST return a
    /// `MissingRequiredClientCapabilityError` (`-32021`) ... On HTTP, the response status MUST
    /// be `400 Bad Request`." A legacy request declares no `clientCapabilities` at all (see
    /// `params_for_era`) — including, implicitly, no support for MRTR's `resultType:
    /// "input_required"` — so this is that same rule, not a special case invented for MRTR.
    Refused(i64),
}

/// Valid `arguments` for each fixture tool above, and the result shape calling it should
/// produce under `legacy`. Centralized so the property test's tool loop stays a loop instead of
/// a hand-unrolled call per tool. Ordering convention: any fixture pinning a known-live red
/// goes **last** — the loop's assertions abort the test at the first failure, so a deliberate
/// red anywhere else would mask every fixture after it. Nothing is red today (`export_notes`
/// sat in that slot while #175 was live, and simply stays there as the standing slot for the
/// next known-red).
///
/// Every entry is the same for both eras except `export_notes`: modern gets `InputRequired`,
/// legacy gets `Refused` — the same tool, the same call, two different spec-mandated outcomes
/// depending only on what `_meta.clientCapabilities` the caller declared.
fn call_fixtures(legacy: bool) -> Vec<(&'static str, Value, Expect)> {
    vec![
        (
            "create_note",
            json!({ "title": "Groceries", "filters": { "status": "open" } }),
            Expect::Success,
        ),
        ("get_note", json!({ "id": 1 }), Expect::Success),
        ("list_note_ids", json!({}), Expect::Success),
        ("count_notes", json!({}), Expect::Success),
        ("notes_enabled", json!({}), Expect::Success),
        ("always_fails", json!({}), Expect::ToolError),
        (
            "export_notes",
            json!({}),
            if legacy {
                Expect::Refused(protocol::MISSING_REQUIRED_CLIENT_CAPABILITY)
            } else {
                Expect::InputRequired
            },
        ),
    ]
}

// --- harness (mirrors tests/legacy.rs's send/post) ----------------------------------------

#[derive(toasty::Model, Resource)]
struct Note {
    #[key]
    #[auto]
    id: onrush_orm::uuid::Uuid,
    #[rush(required)]
    body: String,
}

async fn test_state() -> AppState {
    onrush_test::app_state().register::<Note>().build().await
}

/// POST a body the way each era's client does: a legacy client (`version: None` in this suite —
/// every call here targets the newest legacy revision, 2025-11-25) sends no `_meta`, a modern
/// client sends `_meta` plus the `MCP-Protocol-Version` header. Mirrors `tests/legacy.rs::post`.
async fn post(app: &axum::Router, body: &Value, version: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(v) = version {
        req = req.header("mcp-protocol-version", v);
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    if bytes.is_empty() {
        return (status, Value::Null);
    }
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Build `params` for one era: legacy carries no `_meta` at all (its era predates it having any
/// *required* keys — see `protocol::RequestMeta`'s docs); modern carries `_meta` naming the
/// current protocol version and empty `clientCapabilities`.
fn params_for_era(mut params: Value, legacy: bool) -> (Value, &'static str) {
    if legacy {
        (params, "2025-11-25")
    } else {
        params["_meta"] = onrush_mcp::request_meta();
        (params, "2026-07-28")
    }
}

async fn list_tools(app: &axum::Router, legacy: bool) -> Vec<Value> {
    let (params, version) = params_for_era(json!({}), legacy);
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params });
    let (status, resp) = post(app, &body, Some(version)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "tools/list (legacy={legacy}): {resp}"
    );
    resp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// POST a `tools/call` and hand back the raw `(status, response)` — unlike `list_tools`, a
/// caller here cannot assume `200`: `Expect::Refused` means the call is answered with a
/// JSON-RPC error instead, so the status assertion belongs with the rest of that shape's rules,
/// not baked into the harness.
async fn call_tool(
    app: &axum::Router,
    name: &str,
    arguments: Value,
    legacy: bool,
) -> (StatusCode, Value) {
    let (params, version) = params_for_era(json!({ "name": name, "arguments": arguments }), legacy);
    let body = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": params });
    post(app, &body, Some(version)).await
}

// --- the reusable checks -------------------------------------------------------------------

/// Validate one `tools/call` **response** — the full JSON-RPC envelope, `status` included —
/// against the rules the spec states for `expect`. `Expect::Refused` is a different shape from
/// the other three: there is no `result` at all, so none of `content`/`isError`/
/// `structuredContent` apply, and this handles it directly. Every other `expect` still names a
/// `result` shape, so this delegates to [`assert_tool_result_satisfies_the_spec`] exactly as
/// before.
fn assert_tool_call_satisfies_the_spec(
    tool_name: &str,
    status: StatusCode,
    response: &Value,
    legacy: bool,
    expect: Expect,
) {
    let era = if legacy { "2025-11-25" } else { "2026-07-28" };

    let Expect::Refused(code) = expect else {
        assert_eq!(
            status,
            StatusCode::OK,
            "tool `{tool_name}` ({era}): {response}"
        );
        assert_tool_result_satisfies_the_spec(tool_name, &response["result"], legacy, expect);
        return;
    };

    // 2026-07-28 base spec, `_meta`'s Per-request protocol fields: "... the server MUST return
    // a MissingRequiredClientCapabilityError (-32021) ... On HTTP, the response status MUST be
    // 400 Bad Request." (See `Expect::Refused`'s docs for why a legacy call falls under this
    // same rule.)
    //
    // This is #175's fixed behavior: before the fix, `export_notes` under 2025-11-25 was served
    // the malformed `input_required` result at `200`. A tool failing this assertion now is a
    // regression of that fix, or a new bug.
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "tool `{tool_name}` ({era}): a MissingRequiredClientCapabilityError MUST be served with \
         HTTP 400: {response}"
    );

    // JSON-RPC 2.0 §5 (Response object): "Either the result member or error member MUST be
    // included, but both members MUST NOT be included" — and, of `result` specifically, "This
    // member MUST NOT exist if there was an error invoking the method." A refusal is exactly
    // that case.
    assert!(
        response.get("result").is_none(),
        "tool `{tool_name}` ({era}): a JSON-RPC error response MUST NOT carry a `result` \
         member: {response}"
    );

    // JSON-RPC 2.0 §5.1 (Error object): "When a rpc call encounters an error, the Response
    // Object MUST contain the error member with a value that is an Object with the following
    // members: code ... message". Both are required, so both get checked here — not just
    // presence of `error`.
    let error = response.get("error").unwrap_or_else(|| {
        panic!(
            "tool `{tool_name}` ({era}): a JSON-RPC error response MUST include an `error` \
             member (JSON-RPC 2.0 §5.1): {response}"
        )
    });
    assert_eq!(
        error.get("code"),
        Some(&json!(code)),
        "tool `{tool_name}` ({era}): expected error.code {code} \
         (MissingRequiredClientCapabilityError): {response}"
    );
    assert!(
        error.get("message").is_some_and(Value::is_string),
        "tool `{tool_name}` ({era}): the error object MUST contain `message` \
         (JSON-RPC 2.0 §5.1): {response}"
    );
}

/// Validate one `tools/call` **result envelope** against the rules the spec states for `era`.
/// This is the check the bug list above needed and didn't have: every assertion here is cited
/// to a sentence on the linked spec page, not to what `protocol::ToolResult` happens to emit.
///
/// `expect` names the result shape this call should produce — the success and tool-error
/// shapes, plus the MRTR-interim shape a *modern* call may produce. `Expect::Refused` — what a
/// legacy call gets instead — never reaches this function; see
/// `assert_tool_call_satisfies_the_spec`, which handles it before calling in here.
fn assert_tool_result_satisfies_the_spec(
    tool_name: &str,
    result: &Value,
    legacy: bool,
    expect: Expect,
) {
    let era = if legacy { "2025-11-25" } else { "2026-07-28" };

    // A modern client that sees `resultType: "input_required"` reads the result as an MRTR
    // `InputRequiredResult`, not a `CallToolResult` — a different type with its own rule:
    // it "MUST include at least one of" `inputRequests`/`requestState` (MRTR Server
    // Requirement #6), and no `content` is involved. `call_fixtures` never pairs
    // `InputRequired` with a legacy call (it pairs legacy with `Expect::Refused` instead — see
    // that variant's docs), so the `debug_assert!` below is a self-check on that invariant, not
    // a live branch.
    if expect == Expect::InputRequired {
        debug_assert!(
            !legacy,
            "tool `{tool_name}`: `Expect::InputRequired` reached this function under legacy — \
             `call_fixtures` should have paired legacy with `Expect::Refused` instead"
        );
        assert_eq!(
            result.get("resultType"),
            Some(&json!("input_required")),
            "tool `{tool_name}` ({era}): an MRTR interim result must carry \
             resultType \"input_required\": {result}"
        );
        assert!(
            result.get("inputRequests").is_some() || result.get("requestState").is_some(),
            "tool `{tool_name}` ({era}): an input_required result MUST include at least one of \
             `inputRequests`/`requestState` (MRTR Server Requirement #6): {result}"
        );
        return;
    }

    // "Unstructured content is returned in the `content` field of a result" (both eras,
    // identical wording), and both eras' schemas declare `CallToolResult.content` as required
    // — no `?`, unlike `structuredContent?` and `isError?`. A result without it is one a
    // client has nothing to show the model at all.
    let content = result.get("content").unwrap_or_else(|| {
        panic!(
            "tool `{tool_name}` ({era}): result has no `content` field — the schema requires \
             `CallToolResult.content`: {result}"
        )
    });
    let blocks = content.as_array().unwrap_or_else(|| {
        panic!("tool `{tool_name}` ({era}): `content` is not an array: {content}")
    });
    for block in blocks {
        // Every content block's spec-defined shapes (TextContent, ImageContent, ...) carry a
        // `type` discriminant — a client dispatches on it before touching anything else.
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                panic!("tool `{tool_name}` ({era}): a content block has no string `type`: {block}")
            });
        if block_type == "text" {
            assert!(
                block.get("text").is_some_and(Value::is_string),
                "tool `{tool_name}` ({era}): a `text` block's `text` must be a string: {block}"
            );
        }
    }

    // "[Tool Execution Errors] are reported in tool results with `isError: true`." The schema
    // declares `isError?: boolean` — optional in both eras, "If not set, this is assumed to be
    // false." So read it exactly the way a conformant client does — absent means false — and
    // assert on the *meaning*, never on the field's presence. (Requiring presence would go red
    // for a legitimate payload-shrinking `skip_serializing_if` on a success result.)
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expect_error = expect == Expect::ToolError;
    assert_eq!(
        is_error, expect_error,
        "tool `{tool_name}` ({era}): expected isError={expect_error} (absent reads as false), \
         got {result}"
    );

    // The era-specific rule this whole file exists for (#170/#171):
    // 2025-11-25: "Structured content is returned as a JSON **object** in the
    //   `structuredContent` field of a result."
    // 2026-07-28: "This can be **any JSON value** (object, array, string, number, boolean, or
    //   null)."
    // `structuredContent` is optional in both eras (a tool error carries none), so the check is
    // conditional on presence, not on requiring the field.
    if let Some(structured) = result.get("structuredContent")
        && legacy
    {
        assert!(
            structured.is_object(),
            "tool `{tool_name}` (2025-11-25): `structuredContent` must be a JSON object per the \
             spec, got {structured} — this is exactly #170/#171: a legacy client's schema \
             validator rejects a non-object `structuredContent` after the tool has already run"
        );
    }

    // `resultType` is a 2026-07-28 field with no 2025-11-25 counterpart — the modern page's
    // every worked `tools/call` response includes `"resultType": "complete"` (or
    // `"input_required"`), the legacy page's equivalent responses include no such key at all.
    //
    // Modern-era presence is checked below. Legacy-era is checked for **nothing** here, on
    // purpose, not by oversight: onrush ships `resultType` (and `ttlMs`/`cacheScope`) on legacy
    // responses too, and that is a *documented, deliberate* choice, not a gap this file
    // discovered — `Mcp::modern_only`'s own doc comment names it outright: "Results carry
    // modern-only fields (`resultType`, `ttlMs`, `cacheScope`). Additive, and JSON-RPC clients
    // ignore members they don't know, but they are not part of the legacy wire shape." Asserting
    // their absence here would fail against onrush's own stated design, not against a real
    // interop bug — see "The rule of the file" in the module doc for why that's a materially
    // different thing from #170/#171, which broke on a *type* mismatch a strict client schema
    // rejects, not an *extra* field a client ignores.
    match result.get("resultType") {
        Some(rt) if !legacy => {
            assert_eq!(
                rt, "complete",
                "tool `{tool_name}` (2026-07-28): expected resultType \"complete\" for a \
                 non-MRTR result, got {result}"
            );
        }
        // 2026-07-28 basic/index, "Result Responses": "The `result` **MUST** include a
        // `resultType` field to indicate the type of the result." A citable MUST — which is
        // what this needed, because the panic below used to argue from the worked examples,
        // the one thing "the rule of the file" forbids.
        None if !legacy => panic!(
            "tool `{tool_name}` (2026-07-28): `resultType` is missing — basic/index's Result \
             Responses requires it: \"The `result` MUST include a `resultType` field\": {result}"
        ),
        _ => {}
    }
}

/// Validate one `tools/list` entry's `inputSchema` against the spec's `Tool` data type section
/// (identical wording on both era pages): "**MUST** be a valid JSON Schema object (not `null`)."
/// The two blessed shapes the spec itself gives for a no-parameter tool —
/// `{ "type": "object", "additionalProperties": false }` and `{ "type": "object" }` — and every
/// other `inputSchema` example on either page, set `"type": "object"` at the top level; a tool's
/// `arguments` is always a JSON object (`tools/call`'s own worked example:
/// `"arguments": { "location": "New York" }`), so an `inputSchema` that doesn't describe an
/// object is describing something a `tools/call` request can never actually send.
fn assert_input_schema_is_spec_valid(tool_name: &str, schema: &Value) {
    assert!(
        schema.is_object(),
        "tool `{tool_name}`: inputSchema MUST be a valid JSON Schema object (not null), got \
         {schema}"
    );
    assert_eq!(
        schema.get("type"),
        Some(&json!("object")),
        "tool `{tool_name}`: inputSchema's top-level `type` must be \"object\" — a tool's \
         `arguments` are always a JSON object, and every inputSchema example in the spec \
         (including both blessed no-parameter shapes) sets this. Got {schema}"
    );
    assert_subschemas_are_objects(tool_name, "inputSchema", schema);
}

/// Walk every subschema a client dereferences — nested `properties` values and array `items` —
/// and hold each to the same "valid JSON Schema object (not `null`)" MUST the spec states for
/// `inputSchema` itself. A client inferring a form field's shape reads a nested property's
/// subschema exactly the way it reads the top level; a `null` or scalar there gives it nothing
/// — #172's failure mode one level down, which the top-level checks above would never see.
///
/// Two things this walk deliberately does NOT require of a subschema:
/// - a `type` key: `{}` is valid JSON Schema meaning "any value", and only the tool's author
///   knows whether "any value" was meant or an object was. That dishonesty is not
///   wire-detectable in general — it is #178, pinned by name in the tests at the bottom of
///   this file.
/// - not being JSON Schema's boolean-schema spelling (`true`/`false` are technically valid
///   schemas): onrush has no path that emits one, so a non-object node today is a
///   serialization bug, not a style choice. If onrush ever adopts boolean subschemas
///   deliberately, loosen this to reject only `null`.
fn assert_subschemas_are_objects(tool_name: &str, path: &str, schema: &Value) {
    let Some(node) = schema.as_object() else {
        panic!("tool `{tool_name}`: subschema at `{path}` is not a JSON Schema object: {schema}");
    };
    if let Some(props) = node.get("properties") {
        let props = props.as_object().unwrap_or_else(|| {
            panic!("tool `{tool_name}`: `{path}.properties` is not an object: {props}")
        });
        for (name, sub) in props {
            assert_subschemas_are_objects(tool_name, &format!("{path}.properties.{name}"), sub);
        }
    }
    if let Some(items) = node.get("items") {
        assert_subschemas_are_objects(tool_name, &format!("{path}.items"), items);
    }
}

// --- the tests ---------------------------------------------------------------------------

/// The property test: every fixture tool, called under both eras, produces a result envelope
/// that satisfies its era's rules. This is the check that would have caught #170/#171 — before
/// that fix, `create_note`'s string return carried `structuredContent: "created note ..."` under
/// the legacy header, which `assert_tool_result_satisfies_the_spec` rejects outright.
///
/// It would **not** have caught #157: that bug was a request-*classification* fault (deciding
/// whether an inbound request is legacy or modern), orthogonal to response-*shape* validation —
/// `tests/legacy.rs` owns that ground, this file starts from a request already correctly routed
/// to its era.
#[tokio::test]
async fn every_fixture_tool_result_satisfies_its_eras_envelope_rules() {
    let app = fixture_app(test_state().await);
    // Fixture order comes from `call_fixtures` — see its doc for the known-red-goes-last
    // convention. Everything here is green today; the convention only matters again when the
    // next known-live bug earns a fixture.
    for legacy in [false, true] {
        for (name, arguments, expect) in call_fixtures(legacy) {
            let (status, response) = call_tool(&app, name, arguments, legacy).await;
            assert_tool_call_satisfies_the_spec(name, status, &response, legacy, expect);
        }
    }
}

/// `tools/list` itself, under both eras (the registry's `inputSchema`s don't vary by era — this
/// just confirms that holds and checks the one result both eras actually serve identically).
#[tokio::test]
async fn every_fixture_tools_input_schema_is_spec_valid() {
    for legacy in [true, false] {
        let app = fixture_app(test_state().await);
        let tools = list_tools(&app, legacy).await;
        assert!(!tools.is_empty(), "fixture server should list its tools");
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            assert_input_schema_is_spec_valid(name, &tool["inputSchema"]);
        }
    }
}

/// The schema `create_note`'s `filters` parameter is served with.
async fn filters_parameter_schema() -> Value {
    let app = fixture_app(test_state().await);
    let tools = list_tools(&app, false).await;
    let create_note = tools
        .iter()
        .find(|t| t["name"] == "create_note")
        .expect("create_note is registered");
    create_note["inputSchema"]["properties"]["filters"].clone()
}

/// **#178, fixed: what `filters`'s schema says, so a client treats it as an object.**
///
/// The gap this closes — and how it differed from #172, which was fixed first:
/// `#[derive(ArgSchema)]` closed #172 for every parameter whose shape is *known*; those get
/// real schemas. But `filters` is a *free-form* JSON object (a filter document), and
/// `#[mcp_tool]`'s argument surface had no spelling for "any object" as distinct from "any
/// value". `serde_json::Value` emits the fully empty schema `{}` — legitimate JSON Schema for
/// "any value", and exactly wrong for a parameter that means "an object": a client inferring
/// the field's shape has no `"type"` to read, which reproduces #172's original symptom (real
/// clients serialized the argument as a string). `serde_json::Map<String, Value>` is the
/// spelling that says `object` while accepting just as much.
#[tokio::test]
async fn an_object_shaped_parameter_gets_an_object_schema() {
    let filters_schema = filters_parameter_schema().await;
    assert_eq!(
        filters_schema.get("type"),
        Some(&json!("object")),
        "a client can't tell `filters` is meant to be an object — got {filters_schema}"
    );
}

// --- outputSchema conformance (B2) ---------------------------------------------------------
//
// 2026-07-28 / 2025-11-25 tools, Output Schema: "Servers MUST provide structured results that
// conform to this schema." A validating client (the Python SDK uses jsonschema) turns a
// mismatch into a client-side failure *after the tool ran*, which is the #170/#171 failure
// again. So every tool that advertises an `outputSchema` is called for real and its
// `structuredContent` is checked against the schema it advertised.

/// An output with the three ordinary shapes that do not match their deserialize schema.
#[derive(Debug, Serialize, ArgSchema)]
struct PostOut {
    id: i64,
    /// Serializes to `null` when `None`.
    subtitle: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing)]
    #[allow(dead_code)]
    internal: String,
    #[serde(default)]
    note: Option<Vec<Option<u8>>>,
}

#[mcp_tool(output_schema)]
async fn post_empty() -> Result<PostOut> {
    Ok(PostOut {
        id: 7,
        subtitle: None,
        tags: vec![],
        internal: "x".into(),
        note: None,
    })
}

#[mcp_tool(output_schema)]
async fn post_full() -> Result<PostOut> {
    Ok(PostOut {
        id: 8,
        subtitle: Some("s".into()),
        tags: vec!["a".into()],
        internal: "x".into(),
        note: Some(vec![Some(1), None]),
    })
}

#[mcp_tool(output_schema)]
async fn maybe_post_none() -> Result<Option<PostOut>> {
    Ok(None)
}

#[mcp_tool(output_schema)]
async fn maybe_post_some() -> Result<Option<PostOut>> {
    Ok(Some(PostOut {
        id: 9,
        subtitle: None,
        tags: vec![],
        internal: String::new(),
        note: None,
    }))
}

#[mcp_tool(output_schema)]
async fn bad_post() -> Result<PostOut> {
    let mut errs = onrush_core::error::ValidationErrors::new();
    errs.add("title", "can't be blank");
    Err(onrush_core::Error::Validation(errs))
}

/// A tool without an outputSchema keeps the field-level `errors` payload on failure.
#[mcp_tool]
async fn bad_post_no_schema() -> Result<PostOut> {
    let mut errs = onrush_core::error::ValidationErrors::new();
    errs.add("title", "can't be blank");
    Err(onrush_core::Error::Validation(errs))
}

/// A deliberately small JSON Schema checker covering the keywords onrush emits (`type`,
/// `properties`, `required`, `items`, `additionalProperties`, `anyOf`). Returns the first
/// violation as a path-prefixed message.
fn violation(schema: &Value, v: &Value, path: &str) -> Option<String> {
    if let Some(any) = schema.get("anyOf").and_then(Value::as_array) {
        return any
            .iter()
            .all(|s| violation(s, v, path).is_some())
            .then(|| format!("{path}: {v} matches no anyOf branch"));
    }
    if let Some(t) = schema.get("type").and_then(Value::as_str) {
        let ok = match t {
            "string" => v.is_string(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            "null" => v.is_null(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            other => panic!("checker does not know type {other}"),
        };
        if !ok {
            return Some(format!("{path}: {v} is not a {t}"));
        }
    }
    if let (Some(obj), Some(props)) = (v.as_object(), schema.get("properties")) {
        for r in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let r = r.as_str().unwrap();
            if !obj.contains_key(r) {
                return Some(format!("{path}: required `{r}` is missing from {v}"));
            }
        }
        for (k, val) in obj {
            if let Some(sub) = props.get(k) {
                if let Some(m) = violation(sub, val, &format!("{path}/{k}")) {
                    return Some(m);
                }
            } else if schema.get("additionalProperties") == Some(&json!(false)) {
                return Some(format!("{path}: unexpected `{k}`"));
            }
        }
    }
    if let (Some(arr), Some(items)) = (v.as_array(), schema.get("items")) {
        for (i, e) in arr.iter().enumerate() {
            if let Some(m) = violation(items, e, &format!("{path}/{i}")) {
                return Some(m);
            }
        }
    }
    None
}

#[test]
fn the_checker_itself_rejects_the_shapes_that_broke() {
    // Guard against a vacuous checker: the OLD (deserialize) schema must fail on these.
    let old = json!({"type":"object","properties":{"id":{"type":"integer"},
        "subtitle":{"type":"string"}},"required":["id","tags"]});
    assert!(violation(&old, &json!({"id":7,"subtitle":null}), "").is_some());
    assert!(violation(&old, &json!({"id":7,"subtitle":"x","tags":[]}), "").is_none());
}

#[tokio::test]
async fn structured_content_conforms_to_the_output_schema_the_tool_advertised() {
    let app = Mcp::new("output-schema-test")
        .tool(post_empty)
        .tool(post_full)
        .tool(maybe_post_none)
        .tool(maybe_post_some)
        .tool(bad_post)
        .tool(bad_post_no_schema)
        .routes("/mcp")
        .with_state(test_state().await);
    let tools = list_tools(&app, false).await;
    let schema_of = |n: &str| {
        tools
            .iter()
            .find(|t| t["name"] == n)
            .unwrap_or_else(|| panic!("{n} not listed"))
            .get("outputSchema")
            .cloned()
    };
    // The serialization-aware schema, pinned: nullable subtitle, tags optional, internal gone.
    let post = schema_of("post_empty").expect("post_empty advertises an outputSchema");
    assert_eq!(post["required"], json!(["id", "subtitle", "note"]));
    assert!(post["properties"].get("internal").is_none());
    assert_eq!(
        post["properties"]["subtitle"],
        json!({ "anyOf": [{ "type": "string" }, { "type": "null" }],
                "description": "Serializes to `null` when `None`." })
    );

    for name in [
        "post_empty",
        "post_full",
        "maybe_post_none",
        "maybe_post_some",
    ] {
        let schema = schema_of(name).unwrap();
        let (status, resp) = call_tool(&app, name, json!({}), false).await;
        assert_eq!(status, StatusCode::OK, "{name}: {resp}");
        let result = &resp["result"];
        assert_ne!(result["isError"], json!(true), "{name}: {result}");
        let structured = result
            .get("structuredContent")
            .unwrap_or_else(|| panic!("{name}: no structuredContent in {result}"));
        if let Some(m) = violation(&schema, structured, "") {
            panic!("{name}: structuredContent {structured} violates {schema}: {m}");
        }
    }

    // An error result of a tool that declares an outputSchema must not carry structuredContent
    // that the schema rejects: the message is in `content`, the payload is left out.
    let (_, resp) = call_tool(&app, "bad_post", json!({}), false).await;
    let result = &resp["result"];
    assert_eq!(result["isError"], json!(true));
    assert!(result.get("structuredContent").is_none(), "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("title can't be blank"),
        "{result}"
    );

    // Without an outputSchema nothing contradicts the field-error payload, so it stays.
    let (_, resp) = call_tool(&app, "bad_post_no_schema", json!({}), false).await;
    assert_eq!(
        resp["result"]["structuredContent"],
        json!({ "errors": { "title": ["can't be blank"] } })
    );
}
