# Webhooks

A webhook is an HTTP request that another service sends to your app. A payment provider
sends one when a charge succeeds. A repository host sends one for each push. The sender is not
a signed-in user, so it has no session and no CSRF token.

A safe receiver does four things:

1. It reads the **raw body** of the request.
2. It checks the **signature** of that body with a shared secret.
3. It records the **event id** in a unique column, so a retry changes nothing.
4. It **enqueues a job** and answers fast. The job does the slow work.

This chapter builds that receiver. It uses [Background Jobs](jobs.md) for step 4.

## Verify the signature

Most senders sign the body with HMAC-SHA256 and send the result as hex in a header. The header
is often `sha256=<hex>`. `verify_hmac_sha256` decodes the hex and compares it in constant time:

```rust
use onrush::core::crypto::{sign_hmac_sha256, verify_hmac_sha256};

let secret = b"whsec_example";
let body = br#"{"id":"evt_1","type":"charge.succeeded"}"#;

// What the sender computes and puts in the header.
let tag: String = sign_hmac_sha256(secret, body)
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect();

assert!(verify_hmac_sha256(secret, body, &tag));
assert!(!verify_hmac_sha256(secret, b"another body", &tag));
assert!(!verify_hmac_sha256(secret, body, "not hex"));
```

The function returns `false` for a wrong tag, a tag of the wrong length and a tag that is not
hex. It also returns `false` for an empty secret, so an unset environment variable cannot accept
a forged tag. Never compare the two strings with `==`: that leaks timing. If you need another encoding,
use `sign_hmac_sha256` with `constant_time_eq` from the same module.

Some senders sign more than the body. A timestamp prefix is common (`"{timestamp}.{body}"`).
Build that exact byte string first, then verify it. Reject a timestamp that is too old, or an
attacker can replay a captured request.

## The receiver

The example needs no `serde_json` dependency: `onrush::serde_json` is the one that onrush re-exports. It does need `serde` with the `derive` feature for `Deserialize` and `Serialize` (the job payload is a serde type, as the [jobs chapter](jobs.md) says): add `serde = { version = "1", features = ["derive"] }` to `Cargo.toml`.

Read the body as `Bytes`. Do not use `Json<T>`: it parses the body first, and the signature
covers the bytes that the sender wrote, not the bytes that your parser would write back.

```rust
use onrush::prelude::*;
use onrush::core::crypto::verify_hmac_sha256;
use onrush::jobs::{Job, JobContext};
use onrush::web::axum::body::Bytes;
use onrush::web::axum::http::HeaderMap;
use serde::{Deserialize, Serialize};

/// The shared secret of the sender. A newtype, because `manage` keeps one value for each type.
struct WebhookSecret(String);

/// One event that the sender delivered. The unique column makes a retry harmless.
#[onrush::resource]
struct WebhookEvent {
    #[key] #[auto] id: Uuid,
    #[unique] #[rush(required)] event_id: String,
}

#[derive(Serialize, Deserialize)]
struct HandleEvent { event_id: String }

impl Job for HandleEvent {
    const NAME: &'static str = "handle_event";

    async fn perform(self, ctx: &JobContext) -> Result<()> {
        // Load the event with `ctx.repo()` and do the slow work here.
        let _ = (self.event_id, ctx.repo());
        Ok(())
    }
}

#[derive(Deserialize)]
struct Event { id: String }

async fn receive(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Result<StatusCode> {
    let secret = state.get::<WebhookSecret>().ok_or_else(|| Error::internal("no webhook secret"))?;
    let signature = headers
        .get("x-signature")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("sha256="))
        .unwrap_or_default();
    if !verify_hmac_sha256(secret.0.as_bytes(), &body, signature) {
        return Err(Error::unauthorized("bad signature"));
    }
    // Parse only after the signature holds.
    let event: Event = onrush::serde_json::from_slice(&body).map_err(|e| Error::bad_request(e))?;
    // `required` is the only other rule of `WebhookEvent`. Check it here, so that below
    // a validation error can only mean "this event id is taken".
    if event.id.trim().is_empty() {
        return Err(Error::bad_request("the event has no id"));
    }

    let stored = state.repo().transaction(async |tx| {
        tx.create_with::<WebhookEvent>(Changeset::new().put(WebhookEvent::EVENT_ID, event.id.clone())).await?;
        // The job commits with the event row. A rolled-back write drops it.
        tx.enqueue(HandleEvent { event_id: event.id.clone() }).await?;
        Ok(())
    }).await;
    match stored {
        Ok(()) => Ok(StatusCode::ACCEPTED),
        // The sender retried an event that we already stored. Say "fine" so that it stops.
        Err(Error::Validation(_)) => Ok(StatusCode::OK),
        Err(other) => Err(other),
    }
}

let router = Router::new().route("/webhooks/payments", post(receive));
let router = PolicyRouter::independently_authenticated(router);
```

Mount the router with `PolicyRouter::independently_authenticated`. The signature is the
authentication, so the browser pipeline must not wrap it: its CSRF check would refuse every
delivery, because a server-to-server request has no CSRF token. Outside that pipeline there is
no CSRF and no origin check, so the signature check is the only gate. Register the secret at boot with `Onrush::manage(WebhookSecret(...))`.

The app body limit applies to the raw body too. If a sender posts larger events, write
`.body_limit(bytes)` on this router before you merge it.

Five details make the receiver safe:

- **Answer with a status code the sender understands.** Use `2xx` when you stored the event.
  Use `401` for a bad signature. Use `5xx` for a failure that a retry can fix.
- **Dedupe on the event id, not on the body.** A sender can re-serialize a body on a retry.
- **The unique column is the lock.** The database refuses the second insert, so two parallel
  retries cannot both insert. The loser gets `Error::Validation` (key `taken`), its
  transaction rolls back with its job, and it answers `200`.
- **Enqueue inside the transaction.** A crash cannot store the event and lose the job, and a
  duplicate cannot enqueue a second job.
- **Keep the handler short.** Senders time out and retry. Do the work in the job.

Test the receiver with `onrush-test`: sign a body with `sign_hmac_sha256`, post it twice with
`client.request(..)`, and assert that one `WebhookEvent` row and one job exist.
