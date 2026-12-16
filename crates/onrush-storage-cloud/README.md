# onrush-storage-cloud

> Experimental: this crate is outside the compatibility policy of the release.

An `onrush_web::Storage` adapter over [`object_store`](https://docs.rs/object_store).
It supports S3, Google Cloud Storage, and Azure Blob Storage behind the same
`store`/`load`/`delete`/`exists`/`url`/`store_stream`/`presigned_url` trait that every
onrush app already uses. (`MemoryStorage` is for tests, `LocalStorage` is for
dev, and this crate is for production.)

This is an **opt-in** crate. An app that never depends on it never pulls in
`object_store` or any cloud SDK. Nothing in `onrush` or `onrush-web` references
it. A default app build (for example the `blog` example) therefore has zero `object_store` in
its dependency tree. To verify this, run `cargo tree -p blog | grep object_store`
(expect no output).

## Backends

| Builder | Backend |
|---|---|
| `CloudStorage::s3()` / `s3_from_env()` | AWS S3 and S3-compatible endpoints, plus presigned GET URLs |
| `CloudStorage::gcs()` | Google Cloud Storage |
| `CloudStorage::azure()` | Azure Blob Storage |

The crate compiles all three backends unconditionally. They used to sit behind `s3`/`gcs`/`azure`
features, which gave no benefit. The `aws`, `gcp` and `azure` features of `object_store`
share one HTTP/auth/XML stack, so enabling all three resolves to exactly the same
234 crates as `aws` alone. The flags only let the GCS and
Azure code bitrot behind a `#[cfg]` that nobody compiled.

```toml
[dependencies]
# This crate first ships in v0.5.0; any earlier tag predates it and will fail
# to resolve.
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["storage-cloud"] }
```

## S3 quickstart

```rust
use onrush::storage_cloud::CloudStorage;

let storage = CloudStorage::s3()
    .bucket("my-bucket")
    .region("us-east-1")
    .build()?;
```

Or build straight from the environment (the AWS credential chain plus the
`RUSH_S3_*` vars below):

```rust
let storage = CloudStorage::s3_from_env()?;
```

`s3_from_env()` reads:

| Env var | Required | Meaning |
|---|---|---|
| `RUSH_S3_BUCKET` | yes | bucket name |
| `RUSH_S3_ENDPOINT` | no | custom endpoint (R2 / MinIO / Spaces — see below) |
| `RUSH_S3_PATH_STYLE` | no | `1`/`true`/`yes`/`on` to force path-style addressing |
| `RUSH_S3_PUBLIC_URL` | no | base URL for `url(key)` (see "Public vs presigned URLs") |

Credentials and region beyond that come from `object_store`'s
`AmazonS3Builder::from_env()`. This is **not** the full AWS CLI/SDK credential chain.
In particular, it does **not** read `AWS_PROFILE` or `~/.aws/credentials` profile
files. It scans every `AWS_*` environment variable and keeps the ones that it
recognizes. In practice these are `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION`/`AWS_DEFAULT_REGION`,
`AWS_ENDPOINT`, `AWS_ALLOW_HTTP`, and
`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` (ECS/EKS task-role credentials). When no
explicit key is set, EC2 instance-metadata (IMDS) credentials are still tried automatically. That path does not use an env var at all. If your
deployment relies on a named `AWS_PROFILE`, resolve it to explicit
`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY` values yourself before this reads
the environment (for example with `aws configure export-credentials`).

## S3-compatible endpoints (R2, MinIO, Spaces)

`.endpoint(...)` plus `.path_style(true)` targets any S3-compatible object
store, for example Cloudflare R2, MinIO, or DigitalOcean Spaces:

```rust
let storage = CloudStorage::s3()
    .bucket("my-bucket")
    .endpoint("https://<account-id>.r2.cloudflarestorage.com")
    .path_style(true)
    .access_key(std::env::var("R2_ACCESS_KEY_ID")?)
    .secret_key(std::env::var("R2_SECRET_ACCESS_KEY")?)
    .build()?;
```

Local MinIO over plain HTTP also needs `.allow_http(true)`:

```rust
let storage = CloudStorage::s3()
    .bucket("test-bucket")
    .endpoint("http://localhost:9000")
    .path_style(true)
    .allow_http(true)
    .access_key("minioadmin")
    .secret_key("minioadmin")
    .build()?;
```

## GCS / Azure

```rust
let storage = onrush::storage_cloud::CloudStorage::gcs()
    .bucket("my-bucket")
    .build()?; // credentials from the environment (GOOGLE_APPLICATION_CREDENTIALS, …)

let storage = onrush::storage_cloud::CloudStorage::azure()
    .container("my-container")
    .account("my-storage-account")
    .build()?; // credentials from the environment
```

## Public vs presigned URLs

- **Public bucket / CDN**: use `.public_base_url("https://cdn.example.com/u")` on
  any of the `s3()`/`gcs()`/`azure()` builders (or `RUSH_S3_PUBLIC_URL` for
  `s3_from_env()`). Then `url(key)` returns `{base}/{key}`. This is a plain, unsigned,
  permanent link. Each path segment of `key` is percent-encoded.
- **Presigned, time-limited GET**: call `storage.presigned_url(key, ttl).await?`
  directly. You need no separate builder opt-in. `CloudStorage::s3()` /
  `s3_from_env()` always attach the S3 signer, so presigning works for any
  S3-backed store. It honors the `ttl` that the caller passes.
- **GCS and Azure do not presign in this cycle.** `presigned_url` returns `None`
  for a GCS- or Azure-backed `CloudStorage`, because neither builder wires a signer
  yet. Use `.public_base_url(...)` for public objects on those backends.

## Served `Content-Type`: the inline allowlist

`store_stream` takes a `StoreStream::content_type`. For an upload, the client asserts this value. It is the `Content-Type` header of the multipart part.
Whoever sent the request chooses it. If you hand it to the bucket unchecked, the
uploader chooses the type that S3/GCS/Azure use to serve the bytes back. A file
that claims `text/html` or `image/svg+xml` and contains script then executes in the
origin that serves the object (stored XSS).

This adapter therefore forwards the asserted type **only when it is on an allowlist of
types that a browser cannot be talked into treating as a document**
(`onrush::storage_cloud::DEFAULT_INLINE_CONTENT_TYPES`). The list has `text/plain`,
`text/csv`, `application/json`, `application/pdf`, the raster image types,
and the common audio/video types. These rules apply:

- Matching is case-insensitive on the `type/subtype` essence.
- The adapter drops parameters. It keeps a `charset=utf-8` on a `text/*` type.
- The value that the adapter writes to the object is the own entry of the allowlist.
  No byte of the client string reaches the response header.

**The adapter stores everything else as `application/octet-stream` with
`Content-Disposition: attachment`.** The bytes still download intact, but no
browser renders them. The attachment header is the part that closes the
hole for a type that we cannot vouch for. It does not depend on
`X-Content-Type-Options: nosniff`, which `object_store` 0.11 cannot send at all.
(Its `Attribute` enum only covers ContentDisposition, ContentEncoding,
ContentLanguage, ContentType, CacheControl and Metadata.) The adapter uses an allowlist
and not a denylist of "dangerous" types, because a denylist is easy to
evade. `unknown/unknown`, `application/unknown` and `*/*` are types that the WHATWG
MIME Sniffing rules process with *sniff-scriptable* enabled. An HTML body
that is served under any of them is computed as `text/html` and rendered.

Note what this costs, deliberately:

- **XML is not inline.** `application/xml`, `text/xml`, `application/rss+xml`,
  `application/atom+xml` and any other `*+xml` are downloaded. A browser or feed reader does not parse them.
  An XML document can carry an
  `<?xml-stylesheet?>` XSLT that emits script into the serving origin.
- **Unlisted non-rendered types lose their label.** An archive or an Office
  document is served as `application/octet-stream`. Browsers downloaded it
  either way. But a non-browser client that dispatches on `Content-Type` sees
  the generic type.

Both have the same escape hatch. Opt the type back in for each store, when you are
sure that you control or sanitize those bytes:

```rust
let storage = CloudStorage::s3_from_env()?
    .allow_inline_content_type("application/rss+xml")   // widen: defaults + this
    .allow_inline_content_type("application/vnd.openxmlformats-officedocument.wordprocessingml.document");

// …or replace the list outright to narrow it (here: images only, so even PDFs
// download):
let strict = CloudStorage::s3_from_env()?
    .with_inline_content_types(["image/png", "image/jpeg", "image/gif", "image/webp"]);
```

The adapter ignores wildcards (`*/*`), values with parameters, and the sniff-scriptable
`unknown/unknown` / `application/unknown` if you pass them to either method.
To opt them in would re-open the sniffing path that the allowlist exists to close.

The buffered `store` path applies the same allowlist to its `content_type`
argument. One thing does **not** change: a `store`/`store_stream` with no
asserted type still writes no attributes.

## Operator note: multipart upload cleanup

`store_stream` uploads large objects with `WriteMultipart` of `object_store`.
It streams chunks as parts. This crate aborts the multipart upload on any
part-upload error that it can observe. But `WriteMultipart::finish()` flushes the
final, sub-chunk-size part *inside itself*, after the writer is consumed. A
failure there (or a process crash at any point during the upload) can leave an
**incomplete multipart upload** orphaned in the bucket. It accumulates storage
cost forever. The client-side abort is best-effort and cannot cover a crash.

**Operators must configure a bucket lifecycle rule as the backstop:**

- S3: an `AbortIncompleteMultipartUpload` lifecycle rule (this is
  the own recommended mitigation of `object_store`).
- GCS: an "Abandon incomplete multipart uploads" / age-based lifecycle rule on
  the bucket.
- Azure: an uncommitted-blocks cleanup policy (lifecycle management rule for
  uncommitted blobs).

Set this up before you rely on streaming uploads in production. Do not depend
on the client-side abort alone.

## Wiring into an app

Manage the `Arc<dyn Storage>` on the app state once at boot, the same as
`MemoryStorage`/`LocalStorage`. Handlers see only the `Storage` trait, so
a switch of backends changes no call site:

```rust
use onrush_web::SharedStorage;
use onrush::storage_cloud::CloudStorage;

let app = Onrush::new(config, repo)
    .manage::<SharedStorage>(std::sync::Arc::new(CloudStorage::s3_from_env()?));
```

## Testing

The unit tests and the `tests/conformance.rs` suite run entirely against
the in-memory backend of `object_store`, with no network. One test is `#[ignore]`d by
default, because it needs a live S3-compatible endpoint:

```
cargo test -p onrush-storage-cloud -- --ignored minio_round_trip
```

It reads `RUSH_S3_TEST_ENDPOINT`, `RUSH_S3_TEST_BUCKET`, `RUSH_S3_TEST_KEY`,
and `RUSH_S3_TEST_SECRET` (point it at a local MinIO container). It does a real
`store` + `load` + `delete` round trip.
