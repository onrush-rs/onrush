//! Multi Round-Trip Requests (MRTR) — the 2026-07-28 replacement for server-initiated
//! requests (`roots/list`, `sampling/createMessage`, `elicitation/create`). See
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr>.
//!
//! Instead of a server pushing a request down a live connection and blocking for the answer, a
//! `tools/call` / `resources/read` / `prompts/get` handler that needs more from the client
//! returns an [`InputRequiredResult`]; the client gathers
//! the input and **retries the original request as an independent JSON-RPC call** (a different
//! `id`), carrying `inputResponses` and the echoed `requestState`.
//!
//! ## `requestState` is the security-critical part
//!
//! It is an opaque blob *the server itself minted*, but it round-trips through the client on
//! the way back — so per the spec it "MUST be treated as attacker-controlled": a malicious or
//! compromised client could hand back a tampered, stale, or plain fabricated value hoping the
//! server trusts it. This module's `mint`/`verify` give every `requestState` an
//! HMAC-protected envelope binding:
//!
//! - **integrity** — HMAC-SHA256 over the payload, keyed by the app's `secret_key_base`, reusing
//!   [`onrush_web::session::sign_domain`]/[`onrush_web::session::verify_domain`]
//!   (the exact recipe [`Session`](onrush_web::session::Session) and
//!   [`CookieStore`](onrush_web::cookie::CookieStore) already use, domain-separated under
//!   `REQUEST_STATE_DOMAIN` so a session cookie or a `CookieStore<T>` value can never be
//!   replayed as a `requestState` and vice versa — the same lesson `CookieStore` learned about
//!   binding a token's *name*/domain into its own MAC, applied here);
//! - **the authenticated principal** — [`McpCtx::actor`](crate::ctx::McpCtx::actor) at mint
//!   time, rejected if the retry arrives under a different one;
//! - **a short TTL** — [`DEFAULT_REQUEST_STATE_TTL_SECS`] by default, rejected once elapsed;
//! - **the originating request** — the method name plus a digest of its *salient* parameters
//!   (tool name + arguments / resource uri / prompt name + arguments), rejected if presented on
//!   a request that doesn't match.
//!
//! Any failure — bad MAC, expired, wrong principal, wrong request — is rejected outright (a
//! JSON-RPC `-32602 Invalid params`, chosen because from the protocol's point of view the
//! `requestState` parameter itself is what's invalid; the spec does not mandate a specific
//! code for this case). onrush does **not** attempt to distinguish the reasons on the wire —
//! that would hand a probing attacker an oracle for free — but `StateVerifyError` keeps them
//! distinct internally so tests can pin each attack independently.
//!
//! **What this module does not do:** enforce single-use redemption. The spec is explicit that
//! binding a principal/TTL/request "do not by themselves guarantee single-use" — an app whose
//! `requestState` must be consumed at most once (a one-time code redemption, say) has to track
//! that itself (e.g. a nonce table), because only the app knows what "consumed" means for it.

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use onrush_core::Actor;
use onrush_core::crypto::now_secs;
use onrush_web::session::{sign_domain, verify_domain};

use crate::ctx::McpCtx;
use crate::protocol::{self, ClientCapabilities, InputRequest, InputRequiredResult};
use crate::rpc::RpcError;

/// Domain separation for `requestState`'s MAC (see [`onrush_web::session::sign_domain`]) —
/// distinct from the session cookie, any `CookieStore<T>`, and onrush-mcp's own OAuth access
/// tokens, all of which may share the same `secret_key_base`.
const REQUEST_STATE_DOMAIN: &str = "onrush-mcp.mrtr.requestState.v1";

/// Default `requestState` TTL: long enough for a human to answer an elicitation prompt, short
/// enough to bound the replay window the spec asks servers to bound.
pub const DEFAULT_REQUEST_STATE_TTL_SECS: u64 = 10 * 60;

/// The signed envelope's payload (before base64/MAC). Field names are intentionally short —
/// this is an opaque-to-the-client blob, not a documented wire format.
#[derive(Debug, Serialize, Deserialize)]
struct StatePayload {
    /// The principal this state was minted for (see [`principal_key`]).
    principal: String,
    /// Absolute expiry, unix seconds.
    exp: u64,
    /// The method this state was minted for (`"tools/call"` / `"resources/read"` /
    /// `"prompts/get"`).
    method: String,
    /// A digest of the originating request's salient parameters.
    digest: String,
    /// The app-supplied payload — round-tripped opaquely to the handler on retry.
    data: Value,
}

/// Mint a signed `requestState` binding `data` to `actor`/`method`/`salient`, expiring in
/// `ttl_secs`. Called by [`McpCtx::mint_request_state`](crate::ctx::McpCtx::mint_request_state)
/// — handlers should go through that (it supplies `method`/`salient`/the current actor from the
/// call itself) rather than calling this directly.
pub(crate) fn mint(
    secret: &str,
    actor: Actor,
    method: &str,
    salient: &Value,
    data: Value,
    ttl_secs: u64,
) -> Result<String, RpcError> {
    let payload = StatePayload {
        principal: principal_key(actor),
        exp: now_secs().saturating_add(ttl_secs),
        method: method.to_string(),
        digest: digest_of(salient),
        data,
    };
    let json_bytes = serde_json::to_vec(&payload).map_err(|e| {
        RpcError::internal(format!("requestState payload failed to serialize: {e}"))
    })?;
    let payload_b64 = URL_SAFE_NO_PAD.encode(json_bytes);
    let mac = sign_domain(secret, REQUEST_STATE_DOMAIN, &payload_b64);
    Ok(format!("{payload_b64}.{mac}"))
}

/// Why a `requestState` failed verification — kept distinct only for tests (see this module's
/// doc): the wire-facing error at [`verify_or_reject`] collapses all of these into one generic
/// rejection so a probing client learns nothing about *why* its forgery failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateVerifyError {
    /// Not the `payload.mac` shape, invalid base64, or the JSON doesn't parse as [`StatePayload`].
    Malformed,
    /// The MAC doesn't verify against any secret in the ring.
    BadMac,
    /// `now >= exp`.
    Expired,
    /// `payload.principal` doesn't match the calling actor.
    WrongPrincipal,
    /// `payload.method`/`payload.digest` doesn't match this call's method/salient parameters.
    WrongRequest,
}

/// Verify a `requestState` token against the calling `actor`/`method`/`salient`, returning its
/// `data` payload on success. `secrets` is checked current-first, the same rotation support
/// [`Session::verify_any`](onrush_web::session::Session::verify_any) gives cookies.
pub(crate) fn verify(
    secrets: &[&str],
    actor: Actor,
    method: &str,
    salient: &Value,
    token: &str,
) -> Result<Value, StateVerifyError> {
    let (payload_b64, mac) = token.split_once('.').ok_or(StateVerifyError::Malformed)?;
    if !secrets
        .iter()
        .any(|secret| verify_domain(secret, REQUEST_STATE_DOMAIN, payload_b64, mac))
    {
        return Err(StateVerifyError::BadMac);
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| StateVerifyError::Malformed)?;
    let payload: StatePayload =
        serde_json::from_slice(&bytes).map_err(|_| StateVerifyError::Malformed)?;
    if now_secs() >= payload.exp {
        return Err(StateVerifyError::Expired);
    }
    if payload.principal != principal_key(actor) {
        return Err(StateVerifyError::WrongPrincipal);
    }
    if payload.method != method || payload.digest != digest_of(salient) {
        return Err(StateVerifyError::WrongRequest);
    }
    Ok(payload.data)
}

/// [`verify`], collapsing any failure into one generic, non-diagnostic JSON-RPC rejection (see
/// this module's doc for why the reasons aren't distinguished on the wire).
fn verify_or_reject(
    secrets: &[&str],
    actor: Actor,
    method: &str,
    salient: &Value,
    token: &str,
) -> Result<Value, RpcError> {
    verify(secrets, actor, method, salient, token).map_err(|_| {
        RpcError::invalid_params(
            "`requestState` failed verification — it may be tampered, expired, or minted for a \
             different caller or a different request. Discard it and start over with a fresh \
             `tools/call`/`resources/read`/`prompts/get` (no `requestState`) rather than \
             retrying with it",
        )
    })
}

/// Whether `params` carries `inputResponses` and/or `requestState` — i.e. whether this call is
/// an MRTR retry of a prior [`InputRequiredResult`] rather than a fresh, independent request.
/// Mirrors exactly the presence check [`attach`] itself uses for those two keys (`None` and
/// `Some(Value::Null)` both count as absent), so this and `attach` can never disagree about
/// whether a given `params` is a retry.
///
/// Used by [`McpServer::read_resource`](crate::server::McpServer::read_resource) to force
/// [`CacheableResult`] hints to the safe default on a completing retry: the caching spec's Cache
/// Key section says results produced this way "MUST NOT be cached, as they depend on inputs that
/// are not part of the cache key" — the retry's `inputResponses` is exactly such an input, and no
/// per-resource [`McpResourceDef::cache`](crate::resource::McpResourceDef::cache) override may
/// widen past that.
///
/// [`CacheableResult`]: https://modelcontextprotocol.io/specification/2026-07-28/schema#cacheableresult
pub(crate) fn is_retry(params: &Value) -> bool {
    let present = |key: &str| !matches!(params.get(key), None | Some(Value::Null));
    present("inputResponses") || present("requestState")
}

/// Attach this call's MRTR context to `ctx`: read `params.inputResponses`/`params.requestState`
/// (siblings of `_meta` at the top level of `params`, per the spec's
/// `InputResponseRequestParams`), verifying `requestState` when present. Called by
/// [`McpServer::call_tool`](crate::server::McpServer::call_tool)/`read_resource`/`get_prompt`
/// with `method` fixed to the dispatch arm and `salient` built from this call's own
/// name/uri/arguments — never trust a caller-supplied `method`/`salient` here, since those are
/// exactly what binds the retry to *this* originating request.
pub(crate) fn attach(
    ctx: McpCtx,
    method: &'static str,
    salient: Value,
    params: &Value,
) -> Result<McpCtx, RpcError> {
    let input_responses = match params.get("inputResponses") {
        None | Some(Value::Null) => None,
        Some(Value::Object(_)) => params.get("inputResponses").cloned(),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`inputResponses` must be a JSON object when present (server-assigned key → the \
                 client's result for that request)",
            ));
        }
    };
    let request_state = match params.get("requestState") {
        None | Some(Value::Null) => None,
        Some(Value::String(token)) => {
            let secrets = ctx.state().secrets();
            let envelope = verify_or_reject(&secrets, ctx.actor(), method, &salient, token)?;
            if envelope.get("credential") != Some(&serde_json::json!(ctx.credential_binding)) {
                return Err(RpcError::invalid_params("invalid requestState credential"));
            }
            Some(
                envelope
                    .get("data")
                    .cloned()
                    .ok_or_else(|| RpcError::invalid_params("invalid requestState envelope"))?,
            )
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`requestState` must be a string when present — the exact value a prior \
                 InputRequiredResult returned, echoed back unmodified",
            ));
        }
    };
    Ok(ctx.with_mrtr(method, salient, request_state, input_responses))
}

/// Reject an [`InputRequiredResult`] that asks for an `inputRequests` entry the caller did not
/// declare support for in `_meta`'s `clientCapabilities` (MRTR Server Requirement #7): a
/// [`MissingRequiredClientCapabilityError`](protocol::MISSING_REQUIRED_CLIENT_CAPABILITY)
/// (`-32021`) naming every missing capability in `data.requiredCapabilities`, `Ok(())` when
/// every requested capability was declared (including when `inputRequests` is empty).
#[allow(deprecated)] // still enforcing the deprecated-but-still-functional Sampling/Roots gates
pub(crate) fn check_capabilities(
    result: &InputRequiredResult,
    caps: &ClientCapabilities,
) -> Result<(), RpcError> {
    let mut missing: BTreeMap<&'static str, Value> = BTreeMap::new();
    for request in result.input_requests.values() {
        let declared = match request {
            InputRequest::Elicit(_) => caps.elicitation.is_some(),
            InputRequest::Sample(_) => caps.sampling.is_some(),
            InputRequest::ListRoots => caps.roots.is_some(),
        };
        if !declared {
            missing.insert(request.required_capability(), json!({}));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = missing.keys().copied().collect();
    Err(RpcError::new(
        protocol::MISSING_REQUIRED_CLIENT_CAPABILITY,
        format!(
            "this result asks for {} the caller did not declare in `_meta`'s \
             clientCapabilities — a server MUST NOT send an inputRequests entry for a \
             capability the client hasn't declared (MRTR Server Requirement #7)",
            names.join(", ")
        ),
    )
    .with_data(json!({ "requiredCapabilities": missing })))
}

/// Refuse an [`InputRequiredResult`] outright for a **legacy** (pre-2026-07-28) caller — the one
/// case [`check_capabilities`] above cannot catch on its own.
///
/// For a *populated* `inputRequests` map, `check_capabilities` already rejects a legacy caller
/// with `-32021`: `transport::legacy_request_meta` hands every legacy request an empty
/// [`ClientCapabilities`] (there is no session to have declared one into), so every entry's
/// required capability comes back missing, every time. That is real capability-gating doing its
/// job, not a special case for the era.
///
/// A `requestState`-only result (empty `inputRequests`) needs no capability at all, so that check
/// correctly returns `Ok` for it — this module's own
/// `check_capabilities_allows_an_empty_input_requests_map` test pins exactly that, and rightly so
/// for a modern client, who can retry with the echoed
/// `requestState` and nothing else. A legacy client cannot: it has no notion of `resultType`, and
/// neither `CallToolResult` nor `ReadResourceResult` in that revision has an optional
/// `content`/`contents`, so a bare `{requestState, resultType: "input_required"}` fails its own
/// schema before the client ever gets to the retry it would need to make. This closes that gap by
/// refusing the whole `InputRequiredResult`, not just the capability-shaped part of it — the
/// message doesn't claim a capability is missing (none is), it says plainly that MRTR needs a
/// modern client, and the `data` carries the one machine-readable fact that *is* missing —
/// `requiredProtocolVersion` — where `check_capabilities` carries `requiredCapabilities`. Same
/// code as `check_capabilities`, since from a caller's point of view the two failures are the
/// same complaint — "MRTR" — occasioned by the same fact, an old client — not two different
/// rules to learn (see issue #175).
pub(crate) fn refuse_legacy_input_required() -> RpcError {
    RpcError::new(
        protocol::MISSING_REQUIRED_CLIENT_CAPABILITY,
        "this result needs Multi Round-Trip Requests (MRTR), a 2026-07-28 feature — no legacy \
         result schema has a field for `resultType: \"input_required\"`, so no declared \
         capability could make it deliverable. Retry as a modern (2026-07-28) client",
    )
    .with_data(json!({ "requiredProtocolVersion": "2026-07-28" }))
}

/// A stable string identifying `actor` for `requestState` binding — `Actor` isn't `Serialize`
/// (it's a lightweight in-process principal, not a wire type), so this is the one place onrush-
/// mcp turns it into text. `#[non_exhaustive]` means a future `Actor` variant needs a new arm
/// added here explicitly (there is no safe generic fallback: bucketing every unhandled variant
/// into one shared string would let two *different* future principals replay each other's
/// state) — today's three variants are exhaustively covered.
fn principal_key(actor: Actor) -> String {
    match actor {
        Actor::Anonymous => "anonymous".to_string(),
        Actor::User { id, .. } => format!("user:{id}"),
        Actor::System => "system".to_string(),
        #[allow(unreachable_patterns)]
        _ => "unknown".to_string(),
    }
}

/// A stable digest of a request's salient parameters (tool name + arguments, resource uri,
/// prompt name + arguments) — `serde_json::Value`'s default `Map` is `BTreeMap`-backed (this
/// workspace never enables serde_json's `preserve_order` feature), so two calls that construct
/// logically-equal salient values always serialize to identical bytes regardless of the
/// client's original wire key order.
fn digest_of(salient: &Value) -> String {
    let canonical = serde_json::to_vec(salient).unwrap_or_default();
    URL_SAFE_NO_PAD.encode(Sha256::digest(&canonical))
}

#[cfg(test)]
#[allow(deprecated)] // exercises the deprecated-but-still-functional Sampling/Roots InputRequest
// variants on purpose — they must keep working during the deprecation window.
mod tests {
    use super::*;

    const SECRET: &str = "mcp-mrtr-test-secret-key-base-000000000000";

    fn salient(name: &str) -> Value {
        json!({ "name": name, "arguments": { "x": 1 } })
    }

    #[test]
    fn round_trips_and_verifies() {
        let token = mint(
            SECRET,
            Actor::user(42),
            "tools/call",
            &salient("greet"),
            json!({ "step": 1 }),
            60,
        )
        .unwrap();
        let data = verify(
            &[SECRET],
            Actor::user(42),
            "tools/call",
            &salient("greet"),
            &token,
        )
        .unwrap();
        assert_eq!(data, json!({ "step": 1 }));
    }

    #[test]
    fn tampered_state_is_rejected() {
        let token = mint(
            SECRET,
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            json!({}),
            60,
        )
        .unwrap();
        let mut bytes = token.into_bytes();
        // Flip a character in the payload half (before the `.mac`).
        let dot = bytes.iter().position(|&b| b == b'.').unwrap();
        bytes[dot / 2] = if bytes[dot / 2] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert_eq!(
            verify(
                &[SECRET],
                Actor::user(1),
                "tools/call",
                &salient("greet"),
                &tampered
            ),
            Err(StateVerifyError::BadMac)
        );
    }

    #[test]
    fn state_from_principal_a_is_rejected_for_principal_b() {
        let token = mint(
            SECRET,
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            json!({}),
            60,
        )
        .unwrap();
        assert_eq!(
            verify(
                &[SECRET],
                Actor::user(2),
                "tools/call",
                &salient("greet"),
                &token
            ),
            Err(StateVerifyError::WrongPrincipal)
        );
        // The genuine principal still verifies — proves the mismatch above is real, not a
        // token that never verifies at all.
        assert!(
            verify(
                &[SECRET],
                Actor::user(1),
                "tools/call",
                &salient("greet"),
                &token
            )
            .is_ok()
        );
    }

    #[test]
    fn expired_state_is_rejected() {
        let token = mint(
            SECRET,
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            json!({}),
            0, // already expired the instant it's minted
        )
        .unwrap();
        assert_eq!(
            verify(
                &[SECRET],
                Actor::user(1),
                "tools/call",
                &salient("greet"),
                &token
            ),
            Err(StateVerifyError::Expired)
        );
    }

    #[test]
    fn state_minted_for_one_request_is_rejected_on_another() {
        let token = mint(
            SECRET,
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            json!({}),
            60,
        )
        .unwrap();
        // Same actor, same method, but different salient parameters (a different tool name).
        assert_eq!(
            verify(
                &[SECRET],
                Actor::user(1),
                "tools/call",
                &salient("delete_everything"),
                &token
            ),
            Err(StateVerifyError::WrongRequest)
        );
        // Same salient parameters, but a different method — also rejected.
        assert_eq!(
            verify(
                &[SECRET],
                Actor::user(1),
                "resources/read",
                &salient("greet"),
                &token
            ),
            Err(StateVerifyError::WrongRequest)
        );
    }

    #[test]
    fn wrong_secret_is_rejected() {
        let token = mint(
            SECRET,
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            json!({}),
            60,
        )
        .unwrap();
        assert_eq!(
            verify(
                &["a-different-secret"],
                Actor::user(1),
                "tools/call",
                &salient("greet"),
                &token
            ),
            Err(StateVerifyError::BadMac)
        );
    }

    #[test]
    fn garbage_tokens_never_panic_and_are_rejected() {
        // No `.` separator at all: can't even split into payload/mac.
        assert_eq!(
            verify(
                &[SECRET],
                Actor::Anonymous,
                "tools/call",
                &json!({}),
                "no-dot"
            ),
            Err(StateVerifyError::Malformed)
        );
        // Has a `.`, but the MAC check runs (and fails) before base64/JSON is ever touched —
        // so this is `BadMac`, not `Malformed`. Both are rejections; neither panics.
        assert_eq!(
            verify(&[SECRET], Actor::Anonymous, "tools/call", &json!({}), "a.b"),
            Err(StateVerifyError::BadMac)
        );
    }

    #[test]
    fn secret_rotation_accepts_the_previous_secret() {
        const NEW: &str = "mcp-mrtr-new-secret-key-base-0000000000000";
        let token = mint(
            SECRET,
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            json!({ "v": 1 }),
            60,
        )
        .unwrap();
        let data = verify(
            &[NEW, SECRET],
            Actor::user(1),
            "tools/call",
            &salient("greet"),
            &token,
        )
        .unwrap();
        assert_eq!(data, json!({ "v": 1 }));
    }

    #[test]
    fn digest_is_stable_regardless_of_key_order() {
        // The framework builds `salient` itself (never from raw client JSON text), but this
        // pins the property `attach`'s round trip depends on: two logically-equal values,
        // constructed with keys in a different order, must digest identically.
        let a = json!({ "name": "x", "arguments": { "a": 1, "b": 2 } });
        let b = json!({ "arguments": { "b": 2, "a": 1 }, "name": "x" });
        assert_eq!(digest_of(&a), digest_of(&b));
    }

    #[test]
    fn different_salient_values_digest_differently() {
        assert_ne!(
            digest_of(&salient("greet")),
            digest_of(&salient("farewell"))
        );
    }

    #[tokio::test]
    async fn continuation_rejects_a_different_oauth_credential_for_same_actor() {
        let state = onrush_test::app_state().build().await;
        let original = McpCtx::for_framework_tools(state.clone())
            .with_credential_binding(Some("issuer:user:admin-token".into()));
        let original = attach(original, "tools/call", salient("greet"), &json!({})).unwrap();
        let token = original.mint_request_state(json!({"secret": 7})).unwrap();
        let retry = json!({"requestState": token});
        assert!(attach(original.clone(), "tools/call", salient("greet"), &retry).is_ok());
        let different = original.with_credential_binding(Some("issuer:user:read-token".into()));
        assert!(attach(different, "tools/call", salient("greet"), &retry).is_err());
    }

    #[test]
    fn principal_key_distinguishes_actors() {
        assert_eq!(principal_key(Actor::Anonymous), "anonymous");
        assert_eq!(principal_key(Actor::user(7)), "user:7");
        // i64 bytes are frozen (K7).
        assert_eq!(principal_key(Actor::user(42)), "user:42");
        assert_eq!(principal_key(Actor::System), "system");
        // A uuid user's principal is its canonical text, and never collides with an integer's.
        let u = "0190f3b0-7c41-7a52-8f4e-3b1c2d4e5f60";
        let id: onrush_core::uuid::Uuid = u.parse().unwrap();
        assert_eq!(principal_key(Actor::user(id)), format!("user:{u}"));
        assert_ne!(
            principal_key(Actor::user(1)),
            principal_key(Actor::user(id))
        );
        assert_ne!(
            principal_key(Actor::user(id)),
            principal_key(Actor::Anonymous)
        );
        assert_ne!(principal_key(Actor::user(1)), principal_key(Actor::user(2)));
    }

    #[test]
    fn check_capabilities_allows_declared_and_rejects_missing() {
        use crate::protocol::{ElicitParams, InputRequiredResult, SamplingParams};

        let declared = ClientCapabilities {
            elicitation: Some(json!({})),
            ..Default::default()
        };
        let ir = InputRequiredResult::new().request(
            "q",
            InputRequest::Elicit(ElicitParams::form("Name?", json!({ "type": "object" }))),
        );
        assert!(check_capabilities(&ir, &declared).is_ok());

        // Not declared: elicitation is missing from `caps`.
        let undeclared = ClientCapabilities::default();
        let err = check_capabilities(&ir, &undeclared).unwrap_err();
        assert_eq!(err.code, protocol::MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(err.code, -32021);
        assert_eq!(
            err.data.unwrap()["requiredCapabilities"]["elicitation"],
            json!({})
        );

        // A ListRoots-only request needs `roots`, not `elicitation`.
        let roots_only = InputRequiredResult::new().request("r", InputRequest::ListRoots);
        assert!(check_capabilities(&roots_only, &declared).is_err());
        let with_roots = ClientCapabilities {
            roots: Some(json!({})),
            ..Default::default()
        };
        assert!(check_capabilities(&roots_only, &with_roots).is_ok());

        // Sampling likewise.
        let sampling_only = InputRequiredResult::new()
            .request("s", InputRequest::Sample(SamplingParams::new(vec![], 10)));
        assert!(check_capabilities(&sampling_only, &declared).is_err());
    }

    #[test]
    fn check_capabilities_allows_an_empty_input_requests_map() {
        // A requestState-only InputRequiredResult (no inputRequests at all) never needs any
        // capability.
        assert!(
            check_capabilities(
                &InputRequiredResult::default(),
                &ClientCapabilities::default()
            )
            .is_ok()
        );
    }

    /// The legacy counterpart the test above needs beside it (issue #175). That the refusal is
    /// actually wired into the serving path is pinned end-to-end in `tests/legacy.rs`; what this
    /// pins is the wire contract of the error itself: the two `-32021` emitters deliberately
    /// share a code (see `refuse_legacy_input_required`'s doc) but carry *different* `data` —
    /// `check_capabilities` names the undeclared capabilities in `requiredCapabilities`, while
    /// the legacy refusal names no capability (none is missing) and carries
    /// `requiredProtocolVersion` instead. That difference is how a client, or a human reading a
    /// log, tells "declare the capability and retry" apart from "no declaration will help;
    /// upgrade the client".
    #[test]
    fn the_two_32021_refusals_share_a_code_but_carry_different_data() {
        use crate::protocol::{ElicitParams, InputRequiredResult};

        let capability_err = check_capabilities(
            &InputRequiredResult::new().request(
                "q",
                InputRequest::Elicit(ElicitParams::form("Name?", json!({ "type": "object" }))),
            ),
            &ClientCapabilities::default(),
        )
        .unwrap_err();
        let legacy_err = refuse_legacy_input_required();

        assert_eq!(
            legacy_err.code,
            protocol::MISSING_REQUIRED_CLIENT_CAPABILITY
        );
        assert_eq!(legacy_err.code, capability_err.code);

        let capability_data = capability_err.data.unwrap();
        let legacy_data = legacy_err.data.unwrap();
        assert!(capability_data.get("requiredCapabilities").is_some());
        assert!(capability_data.get("requiredProtocolVersion").is_none());
        assert_eq!(legacy_data["requiredProtocolVersion"], json!("2026-07-28"));
        assert!(legacy_data.get("requiredCapabilities").is_none());
    }
}
