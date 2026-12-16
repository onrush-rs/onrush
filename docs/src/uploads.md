# File Uploads

HTML forms carry files only as `multipart/form-data`. A url-encoded form submits the
*name* of a file input, never its contents. The upload feature of rush has three parts.
They follow shapes that you already know:

- **`Field::file("avatar")`** in the form builder. You must also set the `Form` to
  multipart with `.multipart(true)`.
- **The `FormData` extractor.** It holds the same `BTreeMap<String, String>` of text
  fields that `Params` carries, so changesets and validation work unchanged. It also holds
  the uploaded files.
- **`UploadedFile`.** It has helpers for sanitized names and atomic persist. The
  framework enforces size limits. Small parts stay in memory. Large parts stream to a
  spooled temp file. Memory use stays bounded, regardless of file size.

CSRF keeps working throughout. The pipeline reads the hidden `_csrf_token` field out of
multipart bodies in the same way as for url-encoded bodies. An upload form is never
exempt from CSRF protection. The pipeline scans the body incrementally as it streams. It
never buffers the body. The memory use is therefore flat through the CSRF check also.

> Live views also have their own upload feature. See
> [File uploads](live-views-pubsub.md#file-uploads) in the live views chapter. It uses
> the `FormData` and `Storage` machinery that this page describes. The upload slot that a
> live view declares ends in a POST to a plain multipart route, as everything on this
> page does. It starts from `mount` and `rush-upload`, not from a controller and form.
> The live feature does not yet have a progress percentage, chunked or resumable uploads,
> or cancel during an upload.

## The form

A file field is one builder call. Mark the `Form` as multipart with `.multipart(true)`.
This adds `enctype="multipart/form-data"`. If you forget the enctype, you receive a
filename and not a file. This is the classic mistake.

```rust
# use onrush::prelude::*;
async fn new(session: Session) -> Result<Response> {
    let form = Form::new("/posts")
        .csrf(session.csrf_token())
        .multipart(true)   // required: this form has a file input
        .field(Field::text("title").label("Title"))
        .field(Field::file("avatar").label("Avatar").accept("image/*"))
        .submit("Create");
    Ok(page_template(&session, "posts/new.html", context! {
        title => "New post",
        form => form,
    }))
}
```

- `.accept("image/*")` is a **browser-side UX hint**. It filters the file picker and does
  nothing more. Any client can submit anything. Validate on the server.
- `.multipart(true)` is required for **any** form with a file input. There is no
  auto-detection. A form that forgets it submits the filename, not the file.
- The hidden CSRF and `_method` fields travel inside the multipart body like any other
  text field. `Form::method("put")` edit forms therefore work unchanged.

## The `FormData` extractor

`FormData`, `UploadedFile` and `UploadLimits` all come from `use onrush::prelude::*;`.
An app needs no extra imports.

> **In a `Controller`, uploads arrive on the `Conn`.** A controller action takes one
> `Conn`. The `Conn` parses the body itself. A multipart submission therefore reaches
> `create` and `update` with its files intact. Use `conn.file("avatar")` and
> `conn.files()`. The text fields are in `conn.params()` as always (same parser, same
> `UploadLimits`).
>
> A **hand-wired** route extracts `FormData`. An example is a dedicated upload endpoint
> next to your `resources::<C>()` wiring:
> `.route("/profiles/{id}/avatar", post(upload_avatar))`. This is also the better shape
> for a *separate* upload form. A browser cannot fill a file input again when the main
> form re-renders after a validation failure.

```rust
# use onrush::prelude::*;
async fn upload_avatar(
    State(state): State<AppState>,
    session: Session,
    form: FormData,            // body extractor — keep it last
) -> Result<Response> {
    let params = &form.params;            // BTreeMap<String, String> — the Params shape
    let all_files = &form.files;          // Vec<UploadedFile>, in submission order
    let title = form.get("title");        // Option<&str>
    let avatar = form.file("avatar");     // Option<&UploadedFile> — None if none picked
    let gallery = form.files("gallery");  // Vec<&UploadedFile> for <input … multiple>
# Ok(redirect("/"))
}
```

`form.params` is the exact map that `Params` carries, so everything downstream is
unchanged. `state.repo().create::<Post>(&form.params)` runs the same changeset.
`Field::value_from(&form.params)` fills a re-rendered form again.

The extractor handles content types with no silent surprises:

- `multipart/form-data`: axum's `Multipart` parses it (multer underneath).
- `application/x-www-form-urlencoded`: the extractor accepts it transparently (text
  fields, no files). The handler also serves forms that have no file input.
- Anything else: the extractor returns `415` with a message that says what to send.

An **unselected** file input is treated as *no file*. The browser submits an empty
filename with zero bytes. `form.file("avatar")` returns `None`. The extractor keeps a real
zero-byte file that has a name. Check `file.is_empty()` if that matters.

The reverse direction is also safe. If you extract plain `Params` from a multipart
request, you get the same text fields. This keeps `_method` overrides and text-only
handlers working when a form gains a file input. The extractor drops any files. In
development mode it logs a warning, so the mismatch does not go unnoticed.

## `UploadedFile`

| Method | What it is |
| --- | --- |
| `name()` | the form field it was submitted under (`"avatar"`) |
| `filename()` | the filename the **client claimed**, verbatim — display only |
| `sanitized_filename()` | the claim reduced to one safe path component |
| `content_type()` | the content type the **client asserted** — unverified |
| `bytes()` | the contents **only when the upload is still in memory** — `Option<&[u8]>`, `None` once it's spooled to disk |
| `read().await` | the contents either way — reads the spooled file if needed — as `Bytes` |
| `into_reader().await` | a streaming `AsyncRead` source (memory → cursor, spooled → open file), for [`Storage::store_stream`](#pluggable-storage-the-storage-trait) |
| `size()` / `is_empty()` | always available, no I/O |
| `is_image()` / `image_format()` | magic-byte sniffing of the **content** (PNG/JPEG/GIF/WebP) — reads only the resident header, cheap even when spooled |
| `persist_to(dir).await` | write into `dir` under the sanitized name; returns the path |
| `persist_as(path).await` | write to exactly `path` — the app picks the name |

Both persist helpers write **atomically**. They write a uniquely-named temp file in the
destination directory. They write it fully and fsync it. Then they rename it. A reader
(or a crash) never sees a half-written file. The helpers create missing parent
directories. They return `std::io::Result`. `onrush::core::Error` converts from
`io::Error`, so `?` works in handlers. Both helpers stream from the payload and never
buffer it again in memory. To persist a spooled upload is a file-to-file copy. It is not
a load followed by a write.

### Streaming and the spool threshold

A part is buffered in memory only up to `UploadLimits::spool_threshold`. The default is
1 MiB, applied to each file part. Past that size, the part spills to a temp file, one
chunk at a time. A large upload never holds its whole body in RAM. The framework enforces
this incrementally as the body streams in, together with `per_file` and `total`. It
rejects an oversized part when the part crosses the line. It does not buffer the part
whole first.

```rust
# use onrush::prelude::*;
# fn demo(router: Router) {
use onrush::prelude::*;

router.layer(Extension(
    UploadLimits::new()
        .spool_threshold(256 * 1024)    // spill past 256 KiB instead of 1 MiB
        .with_spool_dir("/var/lib/myapp/tmp"),  // default: the OS temp dir
));
# }
# fn main() {
#     demo(Router::new());
# }
```

**Spooling bounds memory. It does not bound the size caps.** `spool_threshold` decides
only when a file moves from a memory buffer to a temp file. It does not raise the maximum
size of an upload. To accept bigger files, raise these together:

- `MAX_BODY_BYTES` (the app-wide `DefaultBodyLimit`, see [Limits](#limits)),
- `UploadLimits::per_file`,
- `UploadLimits::total`.

The smallest of the three still wins.

### The `bytes()` migration

**Breaking:** `bytes()` used to return `&[u8]` unconditionally. It now returns
`Option<&[u8]>`. It returns `None` when the upload has spooled to disk. Existing code
that called `file.bytes()` and used the result directly needs one of these changes:

- `file.read().await?` returns the bytes regardless of the payload. It works exactly like
  the old `bytes()`. If the upload was spooled, it buffers the whole file. `read` takes
  `&self`, so it works on the `&UploadedFile` that `form.file(...)` gives you. This is
  the drop-in replacement for the common case.
- `file.into_reader().await?` returns a streaming source. Give it straight to
  [`Storage::store_stream`](#pluggable-storage-the-storage-trait) to avoid buffering.
  `store_in` (below) already does this internally. Use `store_in` or `persist_as` and do
  not call `into_reader` directly. Both take `&self` and stream. `into_reader`
  **consumes** the file (`self`, not `&self`). It compiles only on an *owned*
  `UploadedFile`, for example one that you take out of `form.into_parts()`. It does not
  compile on the `&UploadedFile` that `form.file(...)` returns.

The rename did not affect `persist_to`, `persist_as` and `store_in`. They already take
`&self`. They stream from the payload, in-memory or spooled.

### Trust boundaries, plainly

- **`filename()` is attacker-controlled.** Never build a path from it.
  `sanitized_filename()` strips directories, traversal (`../`), NUL and control
  characters, and leading dots. It also caps the length. Even then, two users who upload
  `cat.png` collide. The recommended pattern is `persist_as` with a name that *you*
  choose, for example keyed by record id: `uploads.join(format!("{}.img", post.id))`.
- **`content_type()` is attacker-controlled.** A shell script can claim `image/png`.
  `is_image()` sniffs the actual bytes for the four common web formats instead. Use it
  (or full decoding) before you treat an upload as an image. It recognizes only
  PNG/JPEG/GIF/WebP. Do not use it to *reject* other formats that you would accept.
- **Where files live.** Store uploads outside any directory that `static_files` serves,
  unless they are meant to be public. If they are public, serve them under names that the
  app chooses (by id). A hostile filename then never becomes a URL. `ServeDir` follows
  symlinks. An uploads directory should contain only uploaded files.

## Limits

Four composable limits cap the size of an upload. The framework checks them as the body
streams in. See [Streaming and the spool threshold](#streaming-and-the-spool-threshold)
for how that streaming bounds memory and not size:

| Limit | Default | Where |
| --- | --- | --- |
| `MAX_BODY_BYTES` (app-wide body cap) | 8 MiB | `Onrush::harden` / env var |
| `UploadLimits::total` (all parts together) | 8 MiB | `FormData` |
| `UploadLimits::per_file` (each file part) | 5 MiB | `FormData` |
| `UploadLimits::per_text_field` (each text field) | 64 KiB | `FormData` |

Exceeding any limit gives a `413 Payload Too Large`. The body cap is the outer wall. The
CSRF middleware scans multipart bodies under it as they stream (see
[CSRF over multipart](#csrf-over-multipart)). The framework rejects an oversized body at
the moment the capped stream trips. Nothing larger reaches parsing. To accept genuinely
large files, raise **every cap that applies**: the body cap, `total` and `per_file`.
Streaming keeps memory flat everywhere, the CSRF check included. It does not relax any of
these caps by itself.

Override the upload limits for each router or each route with an extension layer:

```rust
# use onrush::prelude::*;
# fn demo(router: Router) {
// Both come through the prelude: `UploadLimits` and axum's `Extension`.
use onrush::prelude::*;

router.layer(Extension(
    UploadLimits::new()
        .per_file(16 * 1024 * 1024)
        .total(32 * 1024 * 1024),
));
# }
# fn main() {
#     demo(Router::new());
# }
```

If you raise `UploadLimits` past `MAX_BODY_BYTES`, it has no effect until you raise
`MAX_BODY_BYTES` also. Set the `MAX_BODY_BYTES` environment variable, or
`config.max_body_bytes`.

## The blessed create pattern

Files are not changeset columns, so required-file checks live in the handler. But the
user must still see *all* errors in one round trip. Follow these steps:

1. Validate the text fields through the changeset, without an insert.
2. Check the file.
3. Re-render once with both sets of errors.
4. Insert and persist only when everything passes.

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
// `Resource` (for `Post::changeset`) is already in scope via the prelude.

async fn upload_avatar(
    State(state): State<AppState>,
    session: Session,
    form: FormData,
) -> Result<Response> {
    // 1. Text fields through the changeset — validation only, no insert yet.
    let mut errors = Post::changeset(&form.params).errors().clone();

    // 2. The file is checked here, in the handler.
    let avatar = form.file("avatar");
    match avatar {
        None => {
            errors.add("avatar", "can't be blank");
        }
        Some(file) if !file.is_image() => {
            errors.add("avatar", "must be a PNG, JPEG, GIF, or WebP image");
        }
        _ => {}
    }

    // 3. One re-render carrying both error sets.
    if !errors.is_empty() {
        let rendered = Form::new("/posts")
            .csrf(session.csrf_token())
            .multipart(true)   // still a file form on re-render
            .field(
                Field::text("title")
                    .value_from(&form.params)        // keep what the user typed
                    .errors(errors.get(&Post::TITLE)),
            )
            .field(
                Field::file("avatar").accept("image/*")
                    .errors(errors.get("avatar")),   // file inputs can't be refilled
            )
            .submit("Create");
        return Ok(page_template(&session, "posts/new.html", context! {
            title => "New post",
            form => rendered,
        }));
    }

    // 4. All valid: insert, then persist under a name *we* choose.
    let post: Post = state.repo().create::<Post>(&form.params).await?;
    avatar
        .expect("validated above")
        .persist_as(format!("uploads/avatars/{}.img", post.id))
        .await?;
    Ok(redirect_with_flash(
        &session, &format!("/posts/{}", post.id), Flash::Success, "Created!",
    ))
}
```

Notes:

- `Post::changeset(&form.params).errors()` runs the same validations that `repo.create`
  runs. It does not touch the database. The create in step 4 therefore cannot fail
  validation. Browsers cannot submit a file input again on a re-rendered form. The user
  picks the file again. Every other framework does the same.
- `errors.add("avatar", …)` is the `ValidationErrors` API. On a `Changeset`, the
  equivalent chainable method is `add_error`.
- Persist **after** the insert, so that the filename can use `post.id` as its key.

## Showing what was uploaded

`persist_to` is the end of the upload. But a show page cannot receive the same
`Extension`s that your upload route uses. A show page is a `Controller` action, which
takes one `Conn` and nothing else. Use this pattern:

1. In the upload handler, record the **sanitized stored filename** on the resource.
2. Use a `#[rush(private)] avatar_filename: Option<String>` column. Set it with
   `Changeset::put`. A private column is never mass-assignable. You can still render it
   from the record.
3. Render from the record like any other field.

## Pluggable storage: the `Storage` trait

`persist_to` and `persist_as` write to the **local disk**. This is correct for a single
node. To put uploads somewhere else, persist them through the `Storage` trait. Examples
are an object store in production and nothing on disk in tests. You do not rewrite
handlers. `Storage` is to *files* what the mailer adapter is to *email*. It is one async
seam. You swap it for each environment, and the call site does not change. The local
helpers are untouched. This is an additional path, not a replacement.

`Storage`, `LocalStorage`, `MemoryStorage` and `SharedStorage` all come from
`use onrush::prelude::*;`. `shared(backend)` is the `Arc`-wrap helper that
[below](#adapters) uses. It is **not** re-exported from the prelude or from the
`onrush_web` or `onrush::web` crate root. Reach it at `onrush::web::storage::shared`. Or
build the `Arc` yourself, as the example below does.

```rust
use onrush::prelude::*;
use onrush::web::axum::body::Bytes;
use std::sync::Arc;

# #[tokio::main(flavor = "current_thread")]
# async fn main() -> onrush::Result<()> {
// Pick a backend once; the rest of the app holds `Arc<dyn Storage>`.
let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());

// store returns the *sanitized locator* — what load/delete/exists expect back.
let key = storage
    .store("avatars/42.png", Bytes::from_static(b"png bytes"), Some("image/png".into()))
    .await?;
assert_eq!(key, "avatars/42.png");          // a legitimate hierarchy is preserved
assert!(storage.exists("avatars/42.png").await?);
let bytes = storage.load("avatars/42.png").await?;          // Option<Bytes>
assert!(storage.delete("avatars/42.png").await?);           // true if removed…
assert!(!storage.delete("avatars/42.png").await?);          // …and idempotent after
# Ok(())
# }
```

The full trait:

| Method | What it does |
| --- | --- |
| `store(key, bytes, content_type) -> Result<String>` | persist `bytes`; returns the **sanitized locator** (overwrites an existing key) |
| `load(key) -> Result<Option<Bytes>>` | the bytes, or `None` if nothing is there |
| `delete(key) -> Result<bool>` | `true` if something was removed, `false` if not — **idempotent**, never an error |
| `exists(key) -> Result<bool>` | whether an object is stored under `key` |
| `url(key) -> Option<String>` | a public URL when the backend can produce one (else `None`) |
| `store_stream(key, StoreStream) -> Result<String>` | like `store`, but from an `AsyncRead` source instead of buffered `Bytes` — default drains the reader and delegates to `store`; `LocalStorage` and `onrush-storage-cloud` override it to stream without a full re-buffer |
| `presigned_url(key, ttl) -> Result<Option<String>>` | a time-limited GET URL for backends that can presign (an object store); default `Ok(None)` |

The trait is object-safe. You always hold it behind an `Arc` (`SharedStorage` is the
alias, and `shared(backend)` is the wrap helper). Every method takes `&self`.
`store_stream` and `presigned_url` both have default implementations. An existing
hand-written `Storage` impl keeps compiling unchanged. It does not stream or presign
until you override those methods.

### Keys are sanitized — there is no traversal

The framework sanitizes every key **for each path segment** before it touches a backend.
It drops `..`, `.`, empty segments and segments with control characters. It strips
leading dots. A hostile key stays confined under the root. A legitimate hierarchy
survives. `../../etc/passwd` becomes `etc/passwd` *inside* the root, never above it. A
nested `avatars/42.png` stays verbatim. The store call returns the sanitized form.
Persist what the call returned, not the raw input.

### Adapters

`LocalStorage` persists objects as files under a root directory. On Unix it uses
directory-relative no-follow operations: an exclusive temp file, fsync, and an atomic
rename within a pinned directory:

```rust
# fn main() {
use onrush::prelude::*;

// Explicit root.
let storage = LocalStorage::new("/var/lib/myapp/uploads");

// Or from the environment: reads `RUSH_STORAGE_DIR`, default "storage".
let storage = LocalStorage::from_env();

// A base URL makes `url(key)` yield `{base_url}/{key}` (handy when the root is
// served as static files); trailing slashes are trimmed.
let storage = LocalStorage::new("/var/lib/myapp/uploads")
    .with_base_url("https://cdn.example.com/uploads");
# let _ = storage;
# }
```

Without a base URL, `LocalStorage::url` returns `None`. `MemoryStorage::new()` is the
in-memory store for tests and development. Clones share one backing map. Build it once and
keep the handle. Assert on the same instance that the app writes through. It never
produces a `url`.

### Persisting an upload through any backend

`UploadedFile::store_in(&dyn Storage, key)` sends an upload through the backend that you
hold. It is the `Storage` counterpart to `persist_as`. It streams through `store_stream`
internally. An in-memory upload uses a cursor. A spooled upload uses an open file
handle. The framework never buffers a large upload again just to give it to storage:

```rust
# use onrush::prelude::*;
# #[onrush::resource]
# struct Post {
#     #[key] #[auto] id: Uuid,
#     #[rush(required)] title: String,
# }
async fn upload_avatar(
    State(state): State<AppState>,
    session: Session,
    form: FormData,
) -> Result<Response> {
    let post: Post = state.repo().create::<Post>(&form.params).await?;
    if let Some(avatar) = form.file("avatar") {
        // The app's `SharedStorage` — local disk, an object store, … — comes off
        // `AppState` via `get::<T>()`, the same lookup every `manage`d value uses;
        // `AppState` has no dedicated `storage` field.
        let storage = state
            .get::<SharedStorage>()
            .expect("storage backend is managed on the AppState in main/test bootstrap");
        avatar
            .store_in(storage.as_ref(), &format!("avatars/{}.img", post.id))
            .await?;
    }
    Ok(redirect_with_flash(
        &session, &format!("/posts/{}", post.id), Flash::Success, "Created!",
    ))
}
```

The same trust rules from above apply. Choose the key yourself (by id). Do not build it
from `filename()`.

### Cloud / S3 backends: the `storage-cloud` feature

> Experimental: this extension is outside the release's compatibility policy. See [Experimental extensions](experimental.md).

The framework crate deliberately vendors no network or TLS stack. But a built-in adapter
exists for one: **`onrush-storage-cloud`**. It is an opt-in crate over
[`object_store`](https://docs.rs/object_store). It implements the same `Storage` trait for
S3, GCS and Azure Blob (all three built in). It provides:

- streaming multipart uploads through `store_stream`,
- presigned GET URLs through `presigned_url` (S3 only),
- a public-base-URL mode for `url`.

It is off unless you name it. An app that does not enable the feature never pulls in
`object_store` or a cloud SDK:

```toml
onrush = { git = "https://github.com/onrush-rs/onrush", tag = "v0.63.0", features = ["storage-cloud"] }
```

```rust
# use onrush::prelude::*;
# fn main() {}
# #[cfg(feature = "storage-cloud")]
# async fn demo(config: Config, repo: Repo) -> Result<()> {
use onrush::storage_cloud::CloudStorage;
use onrush::web::SharedStorage;

let storage = CloudStorage::s3_from_env()?;   // RUSH_S3_BUCKET + the AWS credential chain
let app = Onrush::new(config, repo)
    .manage::<SharedStorage>(std::sync::Arc::new(storage));
# Ok(())
# }
```

The crate's own README (`crates/onrush-storage-cloud/README.md`) documents the full
setup. This guide only points there, so that the two do not drift out of sync. The README
covers these topics:

- the builder API (`CloudStorage::s3()` / `gcs()` / `azure()`),
- S3-compatible endpoints (R2, MinIO, Spaces),
- the `RUSH_S3_*` environment variables,
- public and presigned URLs,
- the multipart-upload cleanup that an operator must configure.

### Rolling your own adapter

For a backend that `onrush-storage-cloud` does not cover, implement `Storage` directly
for your client. Pass it around as an `Arc<dyn Storage>`. A skeleton that you can copy is
in the module docs of `crates/onrush-web/src/storage.rs`:

```rust
use onrush::web::{async_trait, Storage};
use onrush::web::axum::body::Bytes;
use onrush::Result;

struct S3Storage { bucket: String /* + a client */ }

#[async_trait]
impl Storage for S3Storage {
    async fn store(&self, key: &str, bytes: Bytes, content_type: Option<String>) -> Result<String> {
        // PutObject { bucket, key, body: bytes, content_type } → return the key/locator.
        let _ = (&self.bucket, &bytes, &content_type);
        Ok(key.to_string())
    }
    async fn load(&self, key: &str) -> Result<Option<Bytes>> { let _ = key; Ok(None) }
    async fn delete(&self, key: &str) -> Result<bool> { let _ = key; Ok(false) }
    async fn exists(&self, key: &str) -> Result<bool> { let _ = key; Ok(false) }
    fn url(&self, key: &str) -> Option<String> {
        Some(format!("https://{}.s3.amazonaws.com/{key}", self.bucket))
    }
}
```

Your adapter **must** sanitize keys in the same way. The built-in adapters route every
key through the shared sanitizer. A hostile value then cannot escape the namespace of
your backend.

## First-class attachments: `#[rush(attachment)]`

[Showing what was uploaded](#showing-what-was-uploaded) described the manual pattern: a
`#[rush(private)]` filename column that you set by hand in the upload handler.
`#[rush(attachment)]` is that pattern as a first-class field kind. The framework does the
bookkeeping once, not once for each app. The bookkeeping is key generation, purge of the
old blob on replace, and purge of every blob on delete.

Mark a storage-key column on the model. It **must** be `Option<String>` (otherwise a
compile error). It starts unset:

```rust
# use onrush::prelude::*;
#[onrush::resource]
struct Doc {
    #[key]
    #[auto]
    id: Uuid,
    title: String,
    #[rush(attachment)]
    cover: Option<String>,
}
```

- It cannot combine with `#[key]`, `#[rush(actor)]`, `#[rush(private)]`,
  `#[rush(datetime)]` or `#[rush(decimal)]`. A validation constraint (`required`,
  `min_length`, …) on it is also a compile error. The upload helper sets the key after it
  streams the file to storage. The column is never client input to validate.
- Like `#[rush(private)]` and `#[rush(actor)]`, it is dropped from mass assignment
  (`permitted()`, the generated `changeset`). A client cannot set or clear it by posting
  the field. Its handle (`Doc::COVER`) has the class `ServerSet`: `cast(&params, Doc::COVER)` does
  not compile. The write paths also drop it from a hand-built `Changeset::cast`. A `put` writes it,
  on create and on update. Unlike `private`, it stays in serialized output. Usually you want to render
  the stored key or URL back to the client.
- The derive adds `Doc::attachment_fields() -> &'static [&'static str]` (the name of every
  attachment field). It also adds `doc.attachment_key(field) -> Option<&str>` (the stored
  key for one field). The helpers below use them.

### The `attachments` helpers

The helpers are `onrush::web::attachments::{store, url, presigned, purge}`. Reach them as
`onrush::web::attachments::…`. It is a plain module. The prelude does not re-export it.
An app writes the path out or adds its own `use`:

| Helper | What it does |
| --- | --- |
| `store::<R>(repo, storage, id, field, file).await -> Result<String>` | streams `file` to `storage` under a fresh, unguessable key, points the column at it, and purges the field's previous blob (best-effort) |
| `url::<R>(storage, record, field) -> Option<String>` | `storage.url(key)` for the field's stored key, or `None` if unset/unsupported |
| `presigned::<R>(storage, record, field, ttl).await -> Result<Option<String>>` | a time-limited GET URL (object-store backends); `Ok(None)` if unset/unsupported |
| `purge::<R>(repo, storage, id).await -> Result<u64>` | deletes every attachment blob on the record (best-effort per field); returns how many were actually removed |

`store` gives each blob the key `"{resource}/{id}/{field}/{128-bit-random}.bin"`. The
random segment keeps the key unguessable when a bucket or CDN is public. The rest of the
path is not a secret. `store` fetches the record *before* it streams any bytes. A bad `id`
fails loudly before anything is written. Suppose the row is destroyed concurrently
between that fetch and the write. Then `store` removes the orphaned blob and reports
not-found. It does not report a false success.

`purge` exists because **the ORM has no delete hooks**. Nothing runs automatically when
the app destroys a row. A `destroy` action that owns attachments must call
`attachments::purge` itself, before (or instead of) `repo.destroy`. Otherwise the blobs
leak. `rush gen resource` wires this in for you (below). A hand-written `destroy` must
include it.

### Uploads and the request timeout

Every route group has a 30 s request timeout by default. The clock includes the time
that the body takes to arrive. A 50 MB file on a 10 Mbit/s link would get a `503`. Upload
routes therefore exempt themselves. Use one of two options:

- Put `onrush::web::timeout::Exempt` **before** the body extractor
  (`async fn upload(_: Exempt, conn: Conn)`). An extractor runs before the handler body,
  so `timeout::opt_out` there would be too late.
- Mount the route in its own `PolicyRouter` group with `.timeout(..)` or `.no_timeout()`.

Only its body limit bounds an exempt route, so set that limit. The generated attachment
routes use `Exempt`. The built-in `POST /live/uploads` is exempt, like the MCP endpoint.
See [Request timeout](deployment-configuration.md#request-timeout).

### Generated: `rush gen resource Doc cover:attachment`

An `attachment` field type on the generator creates the marker and the whole upload path:

- The model gets `#[rush(attachment)] pub cover: Option<String>`.
- The show template gets a dedicated upload form: `Field::file("cover")` inside a
  `Form::new(...).multipart(true)` that posts to `/docs/{id}/cover`.
- A **freestanding route handler** `upload_cover` takes a `Conn`. It reads the file with
  `conn.file("cover")`. It calls
  `attachments::store::<Doc>(conn.repo(), &**storage, id, "cover", file)`. The storage
  handle comes from the state with `conn.expect_service::<SharedStorage>()`. The handler
  is a separate route and not a field on the main form, because a browser cannot fill a
  file input again. An upload that is part of `create` or `update` would be lost on every
  validation re-render. The trait does not forbid it: a `Conn` carries uploaded files
  without problems.
- The generated `destroy` action calls `attachments::purge::<Doc>` before `repo.destroy`.
  Deleting a `Doc` then cannot orphan its cover blob.
- An end-to-end test exercises the upload route through `post_multipart`.

The generator adds the route (`post "/docs/{id}/cover" => doc_upload_cover;` at
`rush:routes`). Where the app has the anchors, the generator also manages a storage
backend itself at `rush:manage`. Otherwise it prints both steps. This is necessary
because `state.get::<SharedStorage>()` panics if nothing was registered. If the app
already manages a storage backend in `src/lib.rs`, the generator leaves it alone. It does
not detect a backend that a helper elsewhere builds. The generator says when it adds one:

```rust
# use onrush::prelude::*;
# fn demo(config: Config, repo: Repo) {
// dev/single-node: LocalStorage; production: onrush-storage-cloud (experimental)
let app = Onrush::new(config, repo)
    .manage::<SharedStorage>(std::sync::Arc::new(LocalStorage::from_env()));
# }
```

## CSRF over multipart

You do nothing here, but it is useful to know how it works. For a state-changing
multipart request, the pipeline does these steps:

1. It accepts a valid `X-CSRF-Token` header outright (htmx and fetch clients), without
   touching the body. Otherwise:
2. It **streams** the body (bounded by the app-wide body cap) through the same multipart
   engine that the extractor uses. It streams only until it has read the hidden
   `_csrf_token` text field. It verifies the token against the session. It gives the
   handler a byte-identical body. The pipeline keeps whatever the scan consumed. It keeps
   it in memory up to a small threshold (256 KiB). Past that, it keeps it in a
   self-deleting spool temp file. It replays the kept bytes before the untouched
   remainder of the stream.

The pipeline never buffers the body whole. Memory stays flat, however large the upload
is. This includes the case where you raise `MAX_BODY_BYTES` for big files.

Forms that the rush `Form` builder creates emit the hidden token field **first**. The
scan normally ends within the first few hundred bytes. The file parts stream straight
through untouched. A hand-written form can put the token after a file part. The pipeline
still verifies it correctly. The scan must then walk the file to reach the token. It
spools the prefix that it walked to disk (not to RAM). The token field itself has a small
hard cap (4 KiB). Real tokens are about 43 bytes. The pipeline rejects a hostile
multi-megabyte "token" as malformed at the moment it crosses the cap. It does not buffer
it.

A missing or wrong token gives the same `403` as for url-encoded forms. In development,
the same actionable diagnosis appears.

## Testing uploads

`TestClient::post_multipart` submits an upload form as a browser would. It handles the
session, the CSRF token and the multipart encoding (see [Testing](testing.md)):

```rust
# async fn demo(client: onrush_test::TestClient, png_bytes: Vec<u8>) {
let resp = client
    .post_multipart(
        "/posts",
        &[("title", "Hello")],
        &[("avatar", "cat.png", "image/png", &png_bytes)],
    )
    .await;
assert!(resp.redirect_target().is_some_and(|to| to.starts_with("/posts/")));
# }
```

Files are `(field, filename, content_type, bytes)`.

- Pass an explicit `("_csrf_token", "forged")` field to drive the rejection path.
- Pass a `("_method", "PUT")` field to drive a multipart edit form.

The own suite of the framework is `crates/onrush-web/tests/uploads.rs`. It covers the
full matrix: limits, sanitization, CSRF and validation re-renders. You can copy its
patterns.

### Local storage directories

`LocalStorage` requires real directories at the root and at every nested component. It
pins the opened root. It resolves each key through directory descriptors with no-follow
checks. If someone replaces a pathname with a symlink, the symlink cannot redirect
reads, writes, temporary-file cleanup, rename or deletion. The storage can replace or
unlink a final symlink as an entry. It never follows its target. Streaming writes remove
their temporary file on error or cancellation.

On Unix, use real directories and an absolute root or a relative root without `..`.
On other platforms, `LocalStorage` returns `Unsupported`. Use a cloud storage adapter there.

Clones share the pinned root. If you change the root pathname after first access,
construct a new `LocalStorage`. The storage directory must not be writable by untrusted
local users. Descriptor confinement does not prevent a local administrator from moving an
already opened directory elsewhere, inserting hard links, or altering file contents
directly. The upload `persist_*` helpers accept paths that the caller owns. They do not
provide this `LocalStorage` capability contract.

### Actor-owned attachments

For an actor-aware resource, use
`attachments::store_as_actor::<Doc>(repo, storage, actor, id, "cover", file)` and
`attachments::purge_as_actor::<Doc>(repo, storage, actor, id)`. Resolve the actor with
`actor_from_session_checked` at the request boundary. The helpers authorize Update and
Destroy before they touch storage. A record that the actor does not own gives a 404 for
`store_as_actor` and `Ok(0)` for `purge_as_actor` (as for a missing row). The unscoped
helpers reject actor-aware resources. Trusted jobs can explicitly pass `Actor::System`.

New attachment keys use an opaque `.bin` suffix. An uploaded filename therefore cannot
make the static server of the application serve attacker HTML. Existing stored files keep
their old keys. When you upgrade, migrate them or stop serving executable file types
publicly from existing uploads.
