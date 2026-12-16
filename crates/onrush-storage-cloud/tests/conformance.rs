//! CloudStorage over object_store's in-memory backend — exercises the Storage
//! trait impl without any network.
use std::sync::Arc;

use onrush_storage_cloud::CloudStorage;
use onrush_web::Storage;
use onrush_web::axum::body::Bytes;

fn mem_store() -> CloudStorage {
    CloudStorage::from_object_store(Arc::new(object_store::memory::InMemory::new()))
}

#[tokio::test]
async fn buffered_round_trip_delete_exists() {
    let s = mem_store();
    let key = s
        .store(
            "a/b.txt",
            Bytes::from_static(b"hi"),
            Some("text/plain".into()),
        )
        .await
        .unwrap();
    assert_eq!(key, "a/b.txt");
    assert!(s.exists("a/b.txt").await.unwrap());
    assert_eq!(
        s.load("a/b.txt").await.unwrap().as_deref(),
        Some(&b"hi"[..])
    );
    assert!(s.delete("a/b.txt").await.unwrap());
    assert!(!s.delete("a/b.txt").await.unwrap());
    assert!(!s.exists("a/b.txt").await.unwrap());
    assert!(s.load("a/b.txt").await.unwrap().is_none());
}

#[tokio::test]
async fn traversal_keys_are_sanitized() {
    let s = mem_store();
    let key = s
        .store("../../etc/passwd", Bytes::from_static(b"x"), None)
        .await
        .unwrap();
    assert_eq!(key, "etc/passwd");
    assert!(s.exists("etc/passwd").await.unwrap());
}

#[tokio::test]
async fn public_base_url_when_configured() {
    let s = mem_store().with_public_base_url("https://cdn.example.com/u/");
    assert_eq!(
        s.url("a/b.txt").as_deref(),
        Some("https://cdn.example.com/u/a/b.txt")
    );
    assert_eq!(mem_store().url("a/b.txt"), None);
}

#[tokio::test]
async fn store_stream_uses_multipart_over_threshold() {
    use std::pin::Pin;
    // Force the multipart path with a tiny threshold.
    let s = CloudStorage::from_object_store(Arc::new(object_store::memory::InMemory::new()))
        .with_multipart_threshold(4);
    let data = vec![b'm'; 100];
    let reader: Pin<Box<dyn tokio::io::AsyncRead + Send>> =
        Box::pin(std::io::Cursor::new(data.clone()));
    let stream = onrush_web::StoreStream {
        reader,
        len: Some(100),
        content_type: None,
    };
    let key = s.store_stream("big/obj.bin", stream).await.unwrap();
    assert_eq!(key, "big/obj.bin");
    assert_eq!(s.load("big/obj.bin").await.unwrap().unwrap().len(), 100);
}

#[tokio::test]
async fn presigned_url_none_without_signer() {
    // InMemory has no Signer -> presigned_url returns Ok(None).
    let s = mem_store();
    assert_eq!(
        s.presigned_url("k", std::time::Duration::from_secs(60))
            .await
            .unwrap(),
        None
    );
}

// --- Fix A: `store_stream`'s `content_type` must reach object_store's
// `Attribute::ContentType`, on both the small-put and multipart paths.
//
// `object_store::ObjectStore::head` returns only `ObjectMeta`, which — per
// `Attributes`' own doc comment ("Unlike ObjectMeta, Attributes are not
// returned by listing APIs") — has no attributes field at all; this is true
// of the trait generally, not an InMemory quirk. So attributes can only be
// observed here through `get`/`get_opts`'s `GetResult::attributes`. These
// tests keep a direct `Arc<InMemory>` handle (rather than going through
// `Storage::load`, which only returns `Bytes`) so they can inspect that.

#[tokio::test]
async fn store_stream_small_put_sets_content_type_attribute() {
    use object_store::{Attribute, ObjectStoreExt as _};
    use std::pin::Pin;

    let mem = Arc::new(object_store::memory::InMemory::new());
    let s = CloudStorage::from_object_store(mem.clone());
    let data = b"tiny png bytes".to_vec();
    let reader: Pin<Box<dyn tokio::io::AsyncRead + Send>> =
        Box::pin(std::io::Cursor::new(data.clone()));
    let stream = onrush_web::StoreStream {
        reader,
        len: Some(data.len() as u64),
        content_type: Some("image/png".into()),
    };
    // `data.len()` is far below the default 8 MiB multipart threshold, so this
    // takes the single-`put_opts` branch of `store_stream`.
    let key = s.store_stream("img/small.png", stream).await.unwrap();

    let path = object_store::path::Path::from(key.as_str());
    let res = mem.get(&path).await.unwrap();
    assert_eq!(
        res.attributes
            .get(&Attribute::ContentType)
            .map(|v| v.as_ref()),
        Some("image/png")
    );
}

#[tokio::test]
async fn store_stream_multipart_sets_content_type_attribute() {
    use object_store::{Attribute, ObjectStoreExt as _};
    use std::pin::Pin;

    let mem = Arc::new(object_store::memory::InMemory::new());
    // Tiny threshold forces the multipart (`put_multipart_opts`) branch.
    let s = CloudStorage::from_object_store(mem.clone()).with_multipart_threshold(4);
    let data = vec![b'm'; 100];
    let reader: Pin<Box<dyn tokio::io::AsyncRead + Send>> =
        Box::pin(std::io::Cursor::new(data.clone()));
    let stream = onrush_web::StoreStream {
        reader,
        len: Some(100),
        content_type: Some("image/png".into()),
    };
    let key = s.store_stream("img/big.png", stream).await.unwrap();

    let path = object_store::path::Path::from(key.as_str());
    let res = mem.get(&path).await.unwrap();
    assert_eq!(
        res.attributes
            .get(&Attribute::ContentType)
            .map(|v| v.as_ref()),
        Some("image/png")
    );
}

#[tokio::test]
async fn buffered_store_sets_content_type_attribute() {
    use object_store::{Attribute, ObjectStoreExt as _};

    let mem = Arc::new(object_store::memory::InMemory::new());
    let s = CloudStorage::from_object_store(mem.clone());
    let key = s
        .store(
            "docs/buffered.pdf",
            Bytes::from_static(b"%PDF"),
            Some("application/pdf".into()),
        )
        .await
        .unwrap();

    let res = mem
        .get(&object_store::path::Path::from(key.as_str()))
        .await
        .unwrap();
    assert_eq!(
        res.attributes
            .get(&Attribute::ContentType)
            .map(|v| v.as_ref()),
        Some("application/pdf")
    );
}

#[tokio::test]
async fn buffered_store_downgrades_disallowed_content_type() {
    use object_store::{Attribute, ObjectStoreExt as _};

    let mem = Arc::new(object_store::memory::InMemory::new());
    let s = CloudStorage::from_object_store(mem.clone());
    let key = s
        .store(
            "uploads/evil",
            Bytes::from_static(b"<html>"),
            Some("text/html".into()),
        )
        .await
        .unwrap();

    let res = mem
        .get(&object_store::path::Path::from(key.as_str()))
        .await
        .unwrap();
    assert_eq!(
        res.attributes
            .get(&Attribute::ContentType)
            .map(|v| v.as_ref()),
        Some("application/octet-stream")
    );
    assert_eq!(
        res.attributes
            .get(&Attribute::ContentDisposition)
            .map(|v| v.as_ref()),
        Some("attachment")
    );
}

// --- Fix B: `url()` must percent-encode each path segment of the key.

#[tokio::test]
async fn url_percent_encodes_path_segments() {
    let s = mem_store().with_public_base_url("https://cdn.example.com/u");
    assert_eq!(
        s.url("a b/c#d.png").as_deref(),
        Some("https://cdn.example.com/u/a%20b/c%23d.png")
    );
}

// --- Stored-XSS fix: `StoreStream::content_type` is client-asserted, so it may
// only become the object's served `Content-Type` when it is on the inline
// allowlist. Anything else is stored as `application/octet-stream` with
// `Content-Disposition: attachment` (a downloaded resource is never rendered or
// sniffed into a document, which is what `X-Content-Type-Options: nosniff`
// would otherwise have to cover — `object_store` cannot set that header).

/// Run one `store_stream` through a fresh in-memory backend and report the
/// `Content-Type` / `Content-Disposition` attributes the object was written
/// with. `configure` can adjust the store (allowlist, multipart threshold);
/// `size` picks the branch (below the default 8 MiB threshold => single put).
async fn stored_attributes(
    configure: impl FnOnce(CloudStorage) -> CloudStorage,
    content_type: Option<&str>,
    size: usize,
) -> (Option<String>, Option<String>) {
    use object_store::{Attribute, ObjectStoreExt as _};
    use std::pin::Pin;

    let mem = Arc::new(object_store::memory::InMemory::new());
    let s = configure(CloudStorage::from_object_store(mem.clone()));
    let reader: Pin<Box<dyn tokio::io::AsyncRead + Send>> =
        Box::pin(std::io::Cursor::new(vec![b'x'; size]));
    let stream = onrush_web::StoreStream {
        reader,
        len: Some(size as u64),
        content_type: content_type.map(str::to_string),
    };
    let key = s.store_stream("uploads/obj", stream).await.unwrap();
    let res = mem
        .get(&object_store::path::Path::from(key.as_str()))
        .await
        .unwrap();
    let attr = |a| res.attributes.get(&a).map(|v| v.as_ref().to_string());
    (
        attr(Attribute::ContentType),
        attr(Attribute::ContentDisposition),
    )
}

/// Every value here is one an uploader can put in a multipart part's
/// `Content-Type` header and have a browser render as a document — directly
/// (`text/html`, SVG, XML via an `<?xml-stylesheet?>` XSLT, `multipart/*`'s
/// inner parts) or through MIME sniffing (`unknown/unknown`,
/// `application/unknown` and `*/*` are sniffed with sniff-scriptable on, so an
/// HTML body under them computes to `text/html`).
const HOSTILE_CONTENT_TYPES: &[&str] = &[
    "text/html",
    "text/html; charset=utf-8",
    "TEXT/HTML",
    "  text/html  ",
    "image/svg+xml",
    "application/xhtml+xml",
    "unknown/unknown",
    "application/unknown",
    "*/*",
    "multipart/x-mixed-replace; boundary=xyz",
    "application/xml",
    "text/xml",
    "application/rss+xml",
    "text/javascript",
];

#[tokio::test]
async fn hostile_content_types_are_stored_as_octet_stream_attachments() {
    for raw in HOSTILE_CONTENT_TYPES {
        let (ct, disposition) = stored_attributes(|s| s, Some(raw), 16).await;
        assert_eq!(
            ct.as_deref(),
            Some("application/octet-stream"),
            "{raw} must not survive as the served Content-Type"
        );
        assert_eq!(
            disposition.as_deref(),
            Some("attachment"),
            "{raw} must be served as a download"
        );
    }
}

#[tokio::test]
async fn hostile_content_types_are_stored_as_attachments_on_the_multipart_path() {
    // Tiny threshold + 100 bytes forces the `put_multipart_opts` branch.
    for raw in HOSTILE_CONTENT_TYPES {
        let (ct, disposition) =
            stored_attributes(|s| s.with_multipart_threshold(4), Some(raw), 100).await;
        assert_eq!(ct.as_deref(), Some("application/octet-stream"), "{raw}");
        assert_eq!(disposition.as_deref(), Some("attachment"), "{raw}");
    }
}

#[tokio::test]
async fn allowlisted_content_types_are_served_inline() {
    // Matching is on the lowercased `type/subtype` essence; parameters are
    // dropped and the *allowlist's* own entry is what gets served, so no byte
    // of the client's string reaches the response header.
    for (raw, served) in [
        ("image/png", "image/png"),
        ("IMAGE/PNG", "image/png"),
        ("image/png; foo=bar", "image/png"),
        ("application/pdf", "application/pdf"),
        ("video/mp4", "video/mp4"),
        ("application/json", "application/json"),
    ] {
        let (ct, disposition) = stored_attributes(|s| s, Some(raw), 16).await;
        assert_eq!(ct.as_deref(), Some(served), "{raw}");
        assert_eq!(disposition, None, "{raw} is inline-safe, not a download");
    }
}

#[tokio::test]
async fn utf8_charset_is_kept_on_text_types_and_nothing_else_is() {
    for (raw, served) in [
        ("text/plain; charset=utf-8", "text/plain; charset=utf-8"),
        ("text/plain; charset=UTF-8", "text/plain; charset=utf-8"),
        ("text/plain; charset=\"utf-8\"", "text/plain; charset=utf-8"),
        // Any other charset is dropped rather than echoed back.
        ("text/plain; charset=iso-8859-1", "text/plain"),
        // Not a text type -> no charset even when one is asserted.
        ("image/png; charset=utf-8", "image/png"),
    ] {
        let (ct, disposition) = stored_attributes(|s| s, Some(raw), 16).await;
        assert_eq!(ct.as_deref(), Some(served), "{raw}");
        assert_eq!(disposition, None, "{raw}");
    }
}

#[tokio::test]
async fn no_asserted_content_type_writes_no_attributes() {
    // Unchanged behaviour: the backends' own `application/octet-stream` default
    // applies, and that is not one of the sniff-scriptable values.
    let (ct, disposition) = stored_attributes(|s| s, None, 16).await;
    assert_eq!(ct, None);
    assert_eq!(disposition, None);
}

#[tokio::test]
async fn allowlist_can_be_widened_per_store() {
    // Escape hatch for an app that genuinely needs a non-default type served
    // with its own Content-Type (entries normalize like the defaults do).
    let (ct, disposition) = stored_attributes(
        |s| s.allow_inline_content_type("Application/RSS+XML"),
        Some("application/rss+xml"),
        16,
    )
    .await;
    assert_eq!(ct.as_deref(), Some("application/rss+xml"));
    assert_eq!(disposition, None);
    // …and the defaults are still in place alongside it.
    let (ct, _) = stored_attributes(
        |s| s.allow_inline_content_type("application/rss+xml"),
        Some("image/png"),
        16,
    )
    .await;
    assert_eq!(ct.as_deref(), Some("image/png"));
}

#[tokio::test]
async fn allowlist_can_be_narrowed_per_store() {
    let narrow = |s: CloudStorage| s.with_inline_content_types(["image/png"]);
    let (ct, disposition) = stored_attributes(narrow, Some("application/pdf"), 16).await;
    assert_eq!(ct.as_deref(), Some("application/octet-stream"));
    assert_eq!(disposition.as_deref(), Some("attachment"));
    let (ct, _) = stored_attributes(narrow, Some("image/png"), 16).await;
    assert_eq!(ct.as_deref(), Some("image/png"));
}

#[tokio::test]
async fn wildcard_and_sniffable_optins_are_ignored() {
    // Not even an explicit opt-in may hand the browser back the sniff-scriptable
    // path: these entries are dropped, so the values stay attachments.
    for raw in ["*/*", "unknown/unknown", "application/unknown"] {
        let (ct, disposition) =
            stored_attributes(|s| s.allow_inline_content_type(raw), Some(raw), 16).await;
        assert_eq!(ct.as_deref(), Some("application/octet-stream"), "{raw}");
        assert_eq!(disposition.as_deref(), Some("attachment"), "{raw}");
    }
    // A replacement list made only of such entries leaves nothing inline.
    let (ct, _) = stored_attributes(
        |s| s.with_inline_content_types(["*/*", "text/html; charset=utf-8"]),
        Some("text/html"),
        16,
    )
    .await;
    assert_eq!(ct.as_deref(), Some("application/octet-stream"));
}
