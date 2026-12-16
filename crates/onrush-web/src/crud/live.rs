//! `live;` on a derived mount: pages that refresh themselves after a committed write.
//!
//! `resources "/posts" => derived Post { live; };` adds two `GET` routes: `{base}/live` and
//! `{base}/{id}/live`. Each route is a [Server-Sent Events] stream. The mount also wraps the body
//! of the index page and the show page in a live region. The region opens the stream.
//!
//! # Mechanism
//!
//! 1. **The stream carries no data.** It sends two frames only: `refresh` (get the page again) and
//!    `gone` (the viewer cannot read this record now). No record, no id and no field is in a frame.
//! 2. **The refresh is the page.** The client gets its own URL with a plain `GET`. The request has
//!    the same session cookie and the same query string. The client replaces the content of the
//!    region. The HTML comes from the same `index` or `show` code and the same template. The
//!    engine renders nothing a second time, so the first paint and the refresh cannot differ.
//! 3. **The stream decides with a read under the scope of the viewer.** The stream subscribes to
//!    the [change notices](onrush_orm::changes) of the resource. After a notice it runs the own
//!    query of the page (`index_rows` or `record_of`, through `ActorRepo`, and `under` for a
//!    nested parent). It makes a digest of what the page shows. It sends `refresh` only if the
//!    digest is different from the last one. A notice for a record that the viewer cannot read
//!    changes nothing, so the stream sends no frame.
//!
//! # Nested children
//!
//! A nested derived child can take `live;` too. The two routes are `{parent}/{post_id}/comments/live`
//! and `…/{id}/live`.
//!
//! - The stream reads the parent first, with the `under` call of the child pages. A hidden parent
//!   gives `404` at connect.
//! - The index stream subscribes to the parent topic of its own parent and to the bulk topic of the
//!   child. A write to the children of another parent does not wake it. A coarse bulk notice that
//!   names another parent does wake it. `recv_any` drops that notice with
//!   [`Changed::may_affect_parent`], so no read happens.
//! - A row that moves to another parent sends a notice to both parents. Both indexes refresh.
//!
//! # Authorization
//!
//! The stream endpoint is as open as its page, and not more open.
//!
//! - It finds the actor again for each read. The check includes revocation.
//! - A stream of a signed-in viewer checks the session again, as a live socket does: each
//!   [`ConnectionRecheckInterval`](crate::authz::ConnectionRecheckInterval), and immediately after
//!   a `rush:credential_revoked` notice. A revoked session ends the stream.
//! - A record that the viewer cannot read gives `404` before the stream opens.
//! - A `GET` changes nothing, so it needs no CSRF token.
//!
//! # Cost, coalescing and delivery
//!
//! Each viewer has one open connection. Each burst causes one scoped read.
//!
//! - After a notice, the stream waits [`SETTLE`] for the burst to end.
//! - It drains all queued notices, and then it reads one time.
//! - Notices have at-most-once delivery (see the live views guide). For this reason, the stream
//!   also compares the digest of the page at each connect.
//! - The page puts its own digest in the stream URL. If the digests are different, the stream
//!   sends `refresh` immediately. This happens after a write between the render and the connect,
//!   and after a stream that was down.
//!
//! [Server-Sent Events]: https://html.spec.whatwg.org/multipage/server-sent-events.html

use std::convert::Infallible;
use std::time::Duration;

use axum::response::Response;
use axum::response::sse::{Event, KeepAlive, Sse};
use onrush_core::AnyId;
use onrush_core::{Error, Result};
use onrush_orm::Changed;
use onrush_orm::Resource;
use onrush_orm::changes::{bulk_topic, parent_topic, record_topic, resource_topic};
use onrush_pubsub::{RecvError, Subscription};
use onrush_view::SafeHtml;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use super::{MAX_PAGE, index_rows, nested, public_value, record_of, viewer_of};
use crate::extract::Conn;

/// The time a stream waits after a notice, for the burst to end. Each notice that arrives in
/// this time joins the same single read. For this reason, a viewer causes at most `1 / SETTLE`
/// reads each second, at any write rate. The cost is this added delay for the first change
/// after a quiet period.
pub const SETTLE: Duration = Duration::from_millis(100);

/// The `id` of the element that wraps the body of a live page. A custom template uses the same
/// element through `live_open` (see `region`).
pub const REGION_ID: &str = "rush-live-region";

/// The browser script. The engine puts it after the region, with the CSP nonce of the page. The
/// script opens the stream and gets the page again on `refresh`. It replaces the content of the
/// region, keeps checked boxes, and waits while the viewer types in the region. On `gone` it
/// goes to the index.
const CLIENT_JS: &str = onrush_view::layout::LIVE_REGION_JS;

/// The digest of an index page: its records as the page renders them, the total and the page
/// number. A change in the table of the viewer changes the digest. Nothing else changes it.
pub(super) fn index_digest(records: &[Value], total: u64, page: usize) -> String {
    digest(&serde_json::json!({ "records": records, "total": total, "page": page }))
}

/// The digest of a show page: the record as the page renders it.
pub(super) fn record_digest(record: &Value) -> String {
    digest(record)
}

fn digest(value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let hash = Sha256::digest(&bytes);
    hash[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// The markup around the body of a live page: `(open, close)`. `open` is the region element. It
/// has the URL of the stream (with the `digest` of the page) and, on a show page, the URL for
/// `gone`. `close` ends the region and has the client script with the CSP nonce of the request.
/// Templates get them as `live_open` and `live_close`.
pub(super) fn region(
    conn: &Conn,
    url: &str,
    digest: String,
    gone: Option<&str>,
) -> (SafeHtml, SafeHtml) {
    let sep = if url.contains('?') { '&' } else { '?' };
    let stream = format!("{url}{sep}d={digest}");
    let mut open = format!(
        "<div id=\"{REGION_ID}\" data-rush-live-url=\"{}\"",
        onrush_view::escape_html(&stream)
    );
    if let Some(gone) = gone {
        open.push_str(&format!(
            " data-rush-live-gone=\"{}\"",
            onrush_view::escape_html(gone)
        ));
    }
    open.push('>');
    let nonce = conn
        .session()
        .csp_nonce()
        .map(|n| format!(" nonce=\"{}\"", onrush_view::escape_html(&n)))
        .unwrap_or_default();
    let close = format!("</div><script{nonce}>{CLIENT_JS}</script>");
    (SafeHtml::from_trusted(open), SafeHtml::from_trusted(close))
}

/// The number of scoped reads that the streams ran in this process. The coalescing test counts
/// them. This item is not part of the API.
#[doc(hidden)]
pub static DIGEST_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

enum Kind {
    Index { number: usize },
    Show,
}

/// A digest of what the page shows this viewer now. It reads through the code of the page: the
/// read scope of the actor (found again, with the revocation check), `under` the parent for a
/// nested mount, and `record_of` for one record.
async fn digest_now<R: Resource + Serialize>(conn: &Conn, kind: &Kind) -> Result<String> {
    DIGEST_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let under = nested::<R>(conn).await?;
    match kind {
        Kind::Index { number } => {
            let page = index_rows::<R>(conn, under.as_ref(), *number).await?;
            let viewer = viewer_of::<R>(conn).await;
            let records: Vec<Value> = page
                .items
                .iter()
                .map(|r| public_value(r, &viewer))
                .collect();
            Ok(index_digest(&records, page.total, page.page))
        }
        Kind::Show => {
            let record: R = record_of(conn, under.as_ref()).await?;
            let viewer = viewer_of::<R>(conn).await;
            Ok(record_digest(&public_value(&record, &viewer)))
        }
    }
}

/// `GET {base}/live`: the change stream of the index page (`?page=N&d=<digest>`).
///
/// A nested child reads its parent first, under the scope of the viewer (a hidden parent gives
/// `404` before the stream opens). Then it listens on the parent topic of that parent and on
/// the bulk topic, not on the whole table. A write to the children of another parent does not
/// wake it. A bulk notice that names another parent wakes it, and the filter in [`recv_any`]
/// drops it before any read.
pub(super) async fn index<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    let number = conn.input_or("page", 1usize).clamp(1, MAX_PAGE);
    let parent = match nested::<R>(&conn).await? {
        Some(under) => Some(under.parent_any_id().ok_or_else(|| {
            Error::internal("a nested live stream found no parent key on its parent handle")
        })?),
        None => None,
    };
    let subs = match parent {
        Some(parent) => vec![
            conn.pubsub().subscribe(parent_topic::<R>(parent)),
            conn.pubsub().subscribe(bulk_topic::<R>()),
        ],
        None => vec![conn.pubsub().subscribe(resource_topic::<R>())],
    };
    open::<R>(conn, Kind::Index { number }, subs, parent).await
}

/// `GET {base}/{id}/live`: the change stream of one record. If the viewer cannot read the record,
/// the answer is `404`, as for the show page.
pub(super) async fn show<R: Resource + Serialize>(conn: Conn) -> Result<Response> {
    let id = conn.id_for::<R>()?;
    let subs = vec![
        conn.pubsub().subscribe(record_topic::<R>(id)),
        conn.pubsub().subscribe(bulk_topic::<R>()),
    ];
    open::<R>(conn, Kind::Show, subs, None).await
}

async fn open<R: Resource + Serialize>(
    conn: Conn,
    kind: Kind,
    subs: Vec<Subscription>,
    parent: Option<AnyId>,
) -> Result<Response> {
    // `#[rush(operations(..))]`: a page that the resource does not expose has no stream either.
    let operation = match kind {
        Kind::Index { .. } => "list",
        Kind::Show => "show",
    };
    if !R::resource_schema().exposes(operation, onrush_orm::Edges::HTML) {
        return Err(Error::not_found(format!(
            "{} does not expose `{operation}`",
            R::resource_schema().name
        )));
    }
    // Subscribe first, then read. A write between the two is a notice in the queue, not a gap.
    // The first read is also the authorization gate. If the page refuses a request (a hidden
    // record, a hidden parent, a refused trusted read), this response refuses it too.
    let known = digest_now::<R>(&conn, &kind).await?;
    let client = conn.params().get("d").map(str::to_owned);
    let (tx, rx) = mpsc::channel::<Event>(8);
    tokio::spawn(run::<R>(conn, kind, subs, parent, known, client, tx));
    let stream = ReceiverStream::new(rx).map(Ok::<_, Infallible>);
    Ok(axum::response::IntoResponse::into_response(
        Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20))),
    ))
}

fn refresh() -> Event {
    Event::default().event("refresh").data("refresh")
}

/// Wait for a notice that can change the page. With a `parent`, a notice that names another
/// parent is dropped here (see [`Changed::may_affect_parent`]): it causes no read.
async fn recv_any<R: Resource>(
    subs: &mut [Subscription],
    parent: Option<AnyId>,
) -> std::result::Result<(), ()> {
    loop {
        let first = match &mut *subs {
            [one] => one.recv().await,
            [a, b] => tokio::select! { r = a.recv() => r, r = b.recv() => r },
            _ => return Err(()),
        };
        match first {
            Ok(message) => {
                let other = parent.is_some_and(|p| {
                    Changed::<R>::decode(&message).is_some_and(|c| !c.may_affect_parent(p))
                });
                if !other {
                    return Ok(());
                }
            }
            // A lagged subscription lost notices. This is a reason to read again.
            Err(RecvError::Lagged(_)) => return Ok(()),
            Err(RecvError::Closed) => return Err(()),
        }
    }
}

async fn run<R: Resource + Serialize>(
    conn: Conn,
    kind: Kind,
    mut subs: Vec<Subscription>,
    parent: Option<AnyId>,
    mut known: String,
    client: Option<String>,
    tx: mpsc::Sender<Event>,
) {
    let shutdown = conn.state().shutdown();
    // Revocation watch, as on a live socket: a stream outlives the request that opened it, so a
    // stream of a signed-in viewer asks the verifier again on a cadence, and at once on a
    // `rush:credential_revoked` notice. A revoked session ends the stream. The browser connects
    // again, and that request is checked like any other. (Each read also resolves the actor
    // again with the revocation check, so a revoked viewer never reads under the old scope.)
    let watched = crate::authz::actor_from_session_unchecked(conn.session()).user_any_id();
    let mut revoke_rx = watched.map(|id| {
        conn.pubsub()
            .subscribe(crate::authz::credential_revoked_topic(id))
    });
    let mut recheck = tokio::time::interval(crate::authz::ConnectionRecheckInterval::effective(
        conn.state(),
    ));
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await; // the first tick is immediate; the connect just checked
    // Opening frame: it sets the retry time of a dropped stream. If the page is already old (its
    // digest is different from the digest now), the viewer gets `refresh` immediately.
    let opening = Event::default()
        .retry(Duration::from_secs(3))
        .comment("live");
    if tx.send(opening).await.is_err() {
        return;
    }
    if client.as_deref().is_some_and(|d| d != known) && tx.send(refresh()).await.is_err() {
        return;
    }
    loop {
        let recheck_now = tokio::select! {
            biased;
            () = shutdown.requested() => return,
            () = tx.closed() => return,
            _ = recheck.tick(), if watched.is_some() => true,
            notice = async {
                match revoke_rx.as_mut() {
                    Some(rx) => rx.recv().await.map(|_| ()),
                    None => std::future::pending().await,
                }
            }, if revoke_rx.is_some() => {
                if matches!(notice, Err(RecvError::Closed)) {
                    // The cadence still checks. A closed subscription must not spin.
                    revoke_rx = None;
                    continue;
                }
                true
            }
            woke = recv_any::<R>(&mut subs, parent) => if woke.is_err() { return } else { false },
        };
        if recheck_now {
            if crate::authz::session_revoked(conn.session(), conn.state()).await {
                return;
            }
            continue;
        }
        // The burst: wait for the settle time, then drain the notices in the queue.
        tokio::select! {
            biased;
            () = shutdown.requested() => return,
            () = tx.closed() => return,
            () = tokio::time::sleep(SETTLE) => {}
        }
        for sub in subs.iter_mut() {
            while matches!(sub.try_recv(), Ok(Some(_)) | Err(RecvError::Lagged(_))) {}
        }
        match digest_now::<R>(&conn, &kind).await {
            Ok(now) if now != known => {
                known = now;
                if tx.send(refresh()).await.is_err() {
                    return;
                }
            }
            Ok(_) => {} // the viewer cannot see this change: no frame
            Err(Error::NotFound(_)) if matches!(kind, Kind::Show) => {
                // The record is destroyed, or the viewer cannot read it now: both are `gone`.
                let _ = tx.send(Event::default().event("gone").data("gone")).await;
                return;
            }
            Err(Error::NotFound(_)) if parent.is_some() => {
                // The viewer cannot read the parent now. End the stream: the browser connects
                // again, and the connect answers `404` like the page does.
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "derived live: re-read failed; waiting for the next notice");
            }
        }
    }
}
