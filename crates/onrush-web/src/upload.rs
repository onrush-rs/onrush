//! Multipart forms and file uploads: the [`FormData`] extractor,
//! [`UploadedFile`], and [`UploadLimits`].
//!
//! [`Params`](crate::extract::Params) parses url-encoded form bodies — which is
//! everything a form can say until it contains `<input type="file">`. File inputs
//! need `multipart/form-data`, and that's what [`FormData`] handles:
//!
//! ```ignore
//! async fn create(
//!     State(state): State<AppState>,
//!     session: Session,
//!     form: FormData,
//! ) -> Result<Response> {
//!     // The text fields are the same BTreeMap<String, String> `Params` carries,
//!     // so changesets and validation work unchanged:
//!     let post: Post = state.repo().create::<Post>(&form.params).await?;
//!     // …and the files are right next to them:
//!     if let Some(avatar) = form.file("avatar") {
//!         avatar.persist_as(format!("uploads/avatars/{}.bin", post.id)).await?;
//!     }
//!     Ok(redirect(&format!("/posts/{}", post.id)))
//! }
//! ```
//!
//! Parsing is axum's [`Multipart`] (multer underneath) — rush does not hand-roll
//! MIME parsing. Every part — file or text field — is read chunk-by-chunk and
//! held in memory only up to [`UploadLimits::spool_threshold`] (default 1 MiB); a
//! file part that grows past that spills to a temp file instead of continuing to
//! buffer (text fields are never spilled — they're small by construction, capped
//! below). Four composable limits bound the whole thing:
//!
//! 1. The app-wide body cap (`MAX_BODY_BYTES`, default 8 MiB) applied by
//!    [`Onrush::harden`](crate::Onrush::harden) — the outer wall nothing gets past.
//! 2. [`UploadLimits::total`] — all multipart parts together (default 8 MiB,
//!    matching the body cap).
//! 3. [`UploadLimits::per_file`] — each file part (default 5 MiB).
//! 4. [`UploadLimits::per_text_field`] — each text field (default 64 KiB).
//!
//! All four are enforced incrementally as each part is read, so an oversized part
//! is rejected the moment it crosses the line — never buffered whole first.
//!
//! Override 2–4 per route or per router with an extension layer:
//! `.layer(Extension(UploadLimits::new().per_file(16 * 1024 * 1024)))` (raise
//! `MAX_BODY_BYTES` to match, or the outer wall still wins). Over any limit →
//! `413 Payload Too Large`.
//!
//! ## What the client asserts vs. what you can trust
//!
//! The `filename` and `content_type` of an [`UploadedFile`] are **client-asserted**
//! — any HTTP client can claim `innocent.png` / `image/png` while sending a shell
//! script. Rush therefore:
//!
//! - never uses the raw filename for a path: [`UploadedFile::persist_to`] uses the
//!   [sanitized](UploadedFile::sanitized_filename) name (no separators, traversal,
//!   NULs, or leading dots), and [`UploadedFile::persist_as`] lets the app pick the
//!   final name outright (e.g. by record id — the recommended pattern);
//! - offers [`UploadedFile::is_image`]/[`image_format`](UploadedFile::image_format),
//!   which sniff the **content** (magic bytes) instead of believing the header.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::{StatusCode, header};
use axum::response::Response;
use onrush_core::Error;
use onrush_core::error::{ErrorKind, PendingErrorPage};

use crate::spool::{Payload, TempPath};
use crate::storage::StoreStream;

/// In-memory size limits for multipart uploads, enforced by [`FormData`].
///
/// Defaults: 5 MiB per file, 64 KiB per text field, 8 MiB total — chosen to sit
/// inside the app-wide `MAX_BODY_BYTES` cap (also 8 MiB by default), so the
/// limits compose instead of fighting. Override per route/router via an
/// extension layer:
///
/// ```ignore
/// router.layer(Extension(UploadLimits::new().per_file(16 * MIB).total(32 * MIB)))
/// ```
///
/// Remember the outer body cap still applies: raising `UploadLimits` past
/// `MAX_BODY_BYTES` has no effect until you raise that too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadLimits {
    per_file: usize,
    total: usize,
    spool_threshold: usize,
    spool_dir: Option<PathBuf>,
    per_text_field: usize,
}

impl UploadLimits {
    /// Default per-file cap: 5 MiB.
    pub const DEFAULT_PER_FILE_BYTES: usize = 5 * 1024 * 1024;
    /// Default whole-form cap: 8 MiB (matches `Config::DEFAULT_MAX_BODY_BYTES`).
    pub const DEFAULT_TOTAL_BYTES: usize = 8 * 1024 * 1024;
    /// Default spool threshold: 1 MiB buffered in memory before a file part
    /// spills to a temp file.
    pub const DEFAULT_SPOOL_THRESHOLD_BYTES: usize = 1024 * 1024;
    /// Default per-text-field cap: 64 KiB. Text fields are never spooled to
    /// disk, so this is what stands between a hostile client and an unbounded
    /// in-memory buffer for a single field.
    pub const DEFAULT_PER_TEXT_FIELD_BYTES: usize = 64 * 1024;

    /// The default limits (5 MiB per file, 64 KiB per text field, 8 MiB total).
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap each individual file part at `bytes`.
    pub fn per_file(mut self, bytes: usize) -> Self {
        self.per_file = bytes;
        self
    }

    /// Cap each individual text (non-file) field at `bytes`.
    pub fn per_text_field(mut self, bytes: usize) -> Self {
        self.per_text_field = bytes;
        self
    }

    /// Cap all parts together (files + text fields) at `bytes`.
    pub fn total(mut self, bytes: usize) -> Self {
        self.total = bytes;
        self
    }

    /// Bytes buffered in memory before a file part spills to a temp file.
    pub fn spool_threshold(mut self, bytes: usize) -> Self {
        self.spool_threshold = bytes;
        self
    }

    /// Directory for spilled temp files (default: the OS temp dir).
    pub fn with_spool_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.spool_dir = Some(dir.into());
        self
    }

    /// The per-file cap in bytes.
    pub fn per_file_bytes(&self) -> usize {
        self.per_file
    }

    /// The per-text-field cap in bytes.
    pub fn per_text_field_bytes(&self) -> usize {
        self.per_text_field
    }

    /// The whole-form cap in bytes.
    pub fn total_bytes(&self) -> usize {
        self.total
    }

    /// The spool threshold in bytes.
    pub fn spool_threshold_bytes(&self) -> usize {
        self.spool_threshold
    }

    /// The directory spilled temp files are written under: the app-configured
    /// [`with_spool_dir`](Self::with_spool_dir) if set, otherwise the OS temp dir.
    pub fn spool_dir(&self) -> PathBuf {
        self.spool_dir.clone().unwrap_or_else(std::env::temp_dir)
    }
}

impl Default for UploadLimits {
    fn default() -> Self {
        UploadLimits {
            per_file: Self::DEFAULT_PER_FILE_BYTES,
            total: Self::DEFAULT_TOTAL_BYTES,
            spool_threshold: Self::DEFAULT_SPOOL_THRESHOLD_BYTES,
            spool_dir: None,
            per_text_field: Self::DEFAULT_PER_TEXT_FIELD_BYTES,
        }
    }
}

pub(crate) const HEADER_PEEK: usize = 8 * 1024;

/// One uploaded file from a multipart form. Small files are held in memory;
/// large ones are spilled to a temp file (see [`UploadLimits::spool_threshold`]).
/// `filename`/`content_type` are client-asserted; the bytes are real.
pub struct UploadedFile {
    name: String,
    filename: String,
    content_type: Option<String>,
    payload: Payload,
    header: Bytes, // first HEADER_PEEK bytes, always resident, for sniffing
}

impl std::fmt::Debug for UploadedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadedFile")
            .field("name", &self.name)
            .field("filename", &self.filename)
            .field("content_type", &self.content_type)
            .field("size", &self.payload.len())
            .finish()
    }
}

impl UploadedFile {
    pub(crate) fn from_parts(
        name: String,
        filename: String,
        content_type: Option<String>,
        payload: Payload,
        header: Bytes,
    ) -> Self {
        UploadedFile {
            name,
            filename,
            content_type,
            payload,
            header,
        }
    }

    /// Construct an in-memory `UploadedFile` from bytes — for tests and for apps
    /// that synthesize an upload to persist through [`store_in`](Self::store_in).
    /// (The multipart extractor uses `from_parts` directly so
    /// it can supply a spooled payload + a chunk-accumulated header.)
    pub fn from_bytes(
        name: impl Into<String>,
        filename: impl Into<String>,
        content_type: Option<String>,
        bytes: Bytes,
    ) -> Self {
        let header = bytes.slice(0..bytes.len().min(HEADER_PEEK));
        UploadedFile::from_parts(
            name.into(),
            filename.into(),
            content_type,
            Payload::Memory(bytes),
            header,
        )
    }

    /// The form field this file was submitted under (e.g. `"avatar"`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The filename the **client** claimed, verbatim. Never use this to build a
    /// filesystem path — use [`sanitized_filename`](Self::sanitized_filename) or,
    /// better, pick the name yourself and call [`persist_as`](Self::persist_as).
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// The client filename reduced to a single safe path component: everything up
    /// to the last `/` or `\` is dropped, NUL and control characters are removed,
    /// leading dots are stripped (no surprise `.htaccess`/hidden files), the result
    /// is length-capped, and an empty result becomes `"upload"`.
    pub fn sanitized_filename(&self) -> String {
        sanitize_filename(&self.filename)
    }

    /// The `Content-Type` the **client** asserted for this part, if any. It is not
    /// verified — for images, prefer [`is_image`](Self::is_image), which sniffs
    /// the actual bytes.
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// The file's contents **only when buffered in memory**; `None` when the
    /// upload was spilled to a temp file. Use [`read`](Self::read) to get the
    /// bytes regardless of payload.
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.payload {
            Payload::Memory(b) => Some(b),
            Payload::Spooled { .. } => None,
        }
    }

    /// The file's size in bytes.
    pub fn size(&self) -> usize {
        self.payload.len() as usize
    }

    /// `true` for a zero-byte file.
    pub fn is_empty(&self) -> bool {
        self.payload.len() == 0
    }

    /// Sniff the content's image format from its magic bytes: `"png"`, `"jpeg"`,
    /// `"gif"`, or `"webp"`. Returns `None` for anything else — including images
    /// in other formats, so don't use this to *reject* exotic-but-legitimate
    /// uploads unless those four are genuinely all you accept.
    ///
    /// Reads only the resident header (first `HEADER_PEEK` bytes), so this is
    /// cheap even for a spilled upload.
    pub fn image_format(&self) -> Option<&'static str> {
        let b: &[u8] = &self.header;
        if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            Some("png")
        } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some("jpeg")
        } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
            Some("gif")
        } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
            Some("webp")
        } else {
            None
        }
    }

    /// `true` when the **content** is a PNG, JPEG, GIF, or WebP image (magic-byte
    /// sniffing — the client's `Content-Type` header is not consulted).
    pub fn is_image(&self) -> bool {
        self.image_format().is_some()
    }

    /// The first bytes of the content — up to 8 KiB — kept resident even when the
    /// rest of the upload spilled to a temp file. This is what
    /// [`image_format`](Self::image_format) sniffs; it's exposed so a caller that
    /// needs to recognize content *this* crate doesn't know about can sniff it
    /// without reading (or re-buffering) the whole upload. Shorter than 8 KiB for
    /// a shorter file, and empty for an empty one.
    pub fn header_bytes(&self) -> &[u8] {
        &self.header
    }

    /// The whole content as `Bytes`, reading the temp file if spilled.
    pub async fn read(&self) -> crate::Result<Bytes> {
        match &self.payload {
            Payload::Memory(b) => Ok(b.clone()),
            Payload::Spooled { path, .. } => {
                let bytes = tokio::fs::read(path.path()).await.map_err(|e| {
                    Error::internal(format!("upload: reading spooled file failed: {e}"))
                })?;
                Ok(Bytes::from(bytes))
            }
        }
    }

    /// A streaming source over this file's content (memory → cursor; spooled →
    /// open file), for handing to [`Storage::store_stream`](crate::storage::Storage::store_stream).
    pub async fn into_reader(self) -> crate::Result<StoreStream> {
        let content_type = self.content_type.clone();
        let len = Some(self.payload.len());
        let reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> = match self.payload {
            Payload::Memory(b) => Box::pin(std::io::Cursor::new(b)),
            Payload::Spooled { path, .. } => {
                let file = tokio::fs::File::open(path.path()).await.map_err(|e| {
                    Error::internal(format!("upload: opening spooled file failed: {e}"))
                })?;
                // Keep the TempPath alive for the reader's lifetime by leaking it into
                // the reader via a wrapper that owns both.
                Box::pin(SpooledReader { file, _path: path })
            }
        };
        Ok(StoreStream {
            reader,
            len,
            content_type,
        })
    }

    /// Write the file into `dir` (created if missing) under its
    /// [sanitized filename](Self::sanitized_filename), atomically (write to a
    /// temporary file in the same directory, fsync, then rename). Returns the
    /// final path. Streams from the payload.
    ///
    /// Two uploads claiming the same filename overwrite each other — when that
    /// matters (it usually does), pick the name yourself with
    /// [`persist_as`](Self::persist_as), e.g. keyed by record id.
    pub async fn persist_to(&self, dir: impl AsRef<Path>) -> io::Result<PathBuf> {
        let dir = dir.as_ref();
        tokio::fs::create_dir_all(dir).await?;
        let path = dir.join(self.sanitized_filename());
        self.persist_as(&path).await?;
        Ok(path)
    }

    /// Write the file to exactly `path` (parent directories created if missing),
    /// atomically. The client's filename plays no part — the app chooses the name,
    /// which is the recommended pattern. Streams from the payload.
    ///
    /// ```ignore
    /// avatar.persist_as(format!("uploads/avatars/{}.bin", post.id)).await?;
    /// ```
    pub async fn persist_as(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        match &self.payload {
            Payload::Memory(b) => write_atomic(path, b).await,
            Payload::Spooled { path: tmp, .. } => {
                // stream-copy the temp file to a sibling of the destination, then rename
                write_atomic_from_file(path, tmp.path()).await
            }
        }
    }

    /// Persist this file through a pluggable [`Storage`](crate::storage::Storage)
    /// backend under `key`, instead of straight to local disk. The same uploaded
    /// bytes can thus land on local disk, in memory, or (via an app-supplied
    /// adapter) an object store — without changing the call site or the existing
    /// [`persist_to`](Self::persist_to)/[`persist_as`](Self::persist_as) helpers.
    ///
    /// The client's [`content_type`](Self::content_type) is forwarded to the
    /// backend; the `key` is sanitized by the adapter (so a hostile key can't
    /// escape the storage root). Streams (no full re-buffer for spooled uploads).
    ///
    /// ```ignore
    /// avatar.store_in(&*storage, format!("avatars/{}.bin", post.id)).await?;
    /// ```
    pub async fn store_in(
        &self,
        storage: &dyn crate::storage::Storage,
        key: impl Into<String>,
    ) -> crate::Result<String> {
        let content_type = self.content_type.clone();
        let len = Some(self.payload.len());
        let reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> = match &self.payload {
            Payload::Memory(b) => Box::pin(std::io::Cursor::new(b.clone())),
            Payload::Spooled { path, .. } => {
                let file = tokio::fs::File::open(path.path()).await.map_err(|e| {
                    Error::internal(format!("upload: opening spooled file failed: {e}"))
                })?;
                Box::pin(file)
            }
        };
        storage
            .store_stream(
                &key.into(),
                StoreStream {
                    reader,
                    len,
                    content_type,
                },
            )
            .await
    }
}

/// A reader that owns both the open file and its `TempPath`, so the temp file
/// outlives the stream even after the `UploadedFile` is consumed.
struct SpooledReader {
    file: tokio::fs::File,
    _path: TempPath,
}
impl tokio::io::AsyncRead for SpooledReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.file).poll_read(cx, buf)
    }
}

/// The atomic write [`UploadedFile`] and [`LocalStorage`](crate::storage::LocalStorage)
/// share: a uniquely-named temp file alongside the destination, fully written and
/// fsynced, then renamed over the final path — so a reader (or a crash) never
/// observes a half-written file. The temp file is removed if anything fails.
pub(crate) async fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let tmp = path.with_file_name(format!(".{file_name}.{:016x}.part", rand::random::<u64>()));

    let result = async {
        let mut f = tokio::fs::File::create(&tmp).await?;
        f.write_all(bytes).await?;
        f.sync_all().await?;
        drop(f);
        tokio::fs::rename(&tmp, path).await
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// Like [`write_atomic`] but the source is an existing file (the spooled temp
/// file): copy it to a temp sibling of `dest`, fsync, rename. Kept separate so a
/// cross-filesystem spool still lands atomically at the destination.
pub(crate) async fn write_atomic_from_file(dest: &Path, src: &Path) -> io::Result<()> {
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let tmp = dest.with_file_name(format!(".{file_name}.{:016x}.part", rand::random::<u64>()));
    let result = async {
        let mut r = tokio::fs::File::open(src).await?;
        let mut w = tokio::fs::File::create(&tmp).await?;
        tokio::io::copy(&mut r, &mut w).await?;
        w.sync_all().await?;
        drop(w);
        tokio::fs::rename(&tmp, dest).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// A parsed form body: text fields in the same `BTreeMap<String, String>` shape
/// [`Params`](crate::extract::Params) carries (so changesets and validation work
/// unchanged), plus the uploaded files.
///
/// Accepts `multipart/form-data` (the point) and, transparently,
/// `application/x-www-form-urlencoded` (yielding no files) — so a form that
/// happens to have no file input still reaches the same handler. Any other
/// content type is a `415`.
///
/// An unselected `<input type="file">` (the browser submits an empty filename
/// with zero bytes) is dropped entirely: [`file`](Self::file) returns `None`,
/// which is the signal for "the user didn't pick a file".
///
/// Like all body extractors, `FormData` must be the **last** extractor in a
/// handler's argument list.
#[derive(Debug, Default)]
pub struct FormData {
    /// The text fields — the same shape and repeated-key handling as
    /// [`Params`](crate::extract::Params): the bare key holds the last value
    /// (exactly what `repo.create::<Resource>(&form.params)` expects), and
    /// repeated / `name[]` keys are additionally indexed for
    /// [`get_all`](Self::get_all).
    pub params: BTreeMap<String, String>,
    /// The uploaded files, in submission order.
    pub files: Vec<UploadedFile>,
}

impl FormData {
    /// The value submitted for text field `name`, if any (the last one for a
    /// repeated key — see [`get_all`](Self::get_all)).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(String::as_str)
    }

    /// Every value submitted for text field `name`, in submission order — the
    /// multipart counterpart of [`Params::get_all`](crate::extract::Params::get_all).
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        crate::extract::get_all_in(&self.params, name)
    }

    /// The first file submitted under field `name`, if the user picked one.
    pub fn file(&self, name: &str) -> Option<&UploadedFile> {
        self.files.iter().find(|f| f.name == name)
    }

    /// All files submitted under field `name` (for `<input type="file" multiple>`).
    pub fn files(&self, name: &str) -> Vec<&UploadedFile> {
        self.files.iter().filter(|f| f.name == name).collect()
    }

    /// Take the pieces apart.
    pub fn into_parts(self) -> (BTreeMap<String, String>, Vec<UploadedFile>) {
        (self.params, self.files)
    }
}

impl<S: Send + Sync> FromRequest<S> for FormData {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if content_type.starts_with("application/x-www-form-urlencoded") {
            // Transparent url-encoded fallback: same fields, no files.
            let body = String::from_request(req, state)
                .await
                .map_err(|e| crate::error::body_rejection(e.status()))?;
            let pairs: Vec<(String, String)> =
                serde_urlencoded::from_str(&body).map_err(|_| crate::error::malformed_form())?;
            return Ok(FormData {
                params: crate::extract::collect_params(pairs),
                files: Vec::new(),
            });
        }

        if !content_type.starts_with("multipart/form-data") {
            return Err(crate::error::pending_response(PendingErrorPage::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                ErrorKind::UnsupportedMediaType,
                "unsupported_media_type",
                "Unsupported form encoding: send multipart/form-data for uploads or \
                 application/x-www-form-urlencoded.",
            )));
        }

        let limits = req
            .extensions()
            .get::<UploadLimits>()
            .cloned()
            .unwrap_or_default();

        // axum's Multipart (multer underneath) does the MIME parsing; it also
        // honors the request's `DefaultBodyLimit`, so the app-wide body cap is the
        // outer wall here too.
        let mut multipart = Multipart::from_request(req, state)
            .await
            .map_err(|rej| crate::error::body_rejection(rej.status()))?;

        let mut text_pairs: Vec<(String, String)> = Vec::new();
        let mut files = Vec::new();
        let mut total: usize = 0;

        loop {
            let mut field = match multipart.next_field().await {
                Ok(Some(field)) => field,
                Ok(None) => break,
                Err(e) => return Err(multipart_error(&e)),
            };
            let name = field.name().unwrap_or_default().to_string();
            let filename = field.file_name().map(|s| s.to_string());
            let content_type = field.content_type().map(|s| s.to_string());

            match filename {
                Some(filename) => {
                    // Stream the part chunk-by-chunk into a Spool: bounded memory,
                    // spilling to a temp file past `limits.spool_threshold`. Limits
                    // are enforced incrementally, so an oversized part is rejected
                    // as soon as it crosses the line instead of after buffering it
                    // whole.
                    let mut spool = crate::spool::Spool::new(
                        limits.spool_threshold_bytes(),
                        limits.spool_dir(),
                    );
                    let mut header: Vec<u8> = Vec::new();
                    let mut per_file: usize = 0;
                    while let Some(chunk) = field.chunk().await.map_err(|e| multipart_error(&e))? {
                        total = total.saturating_add(chunk.len());
                        if total > limits.total_bytes() {
                            return Err(payload_too_large(limits.total_bytes()));
                        }
                        per_file = per_file.saturating_add(chunk.len());
                        if per_file > limits.per_file_bytes() {
                            return Err(payload_too_large(limits.per_file_bytes()));
                        }
                        if header.len() < HEADER_PEEK {
                            let want = HEADER_PEEK - header.len();
                            header.extend_from_slice(&chunk[..chunk.len().min(want)]);
                        }
                        spool.write(&chunk).await.map_err(|e| spool_failed(&e))?;
                    }
                    // An unselected file input: the browser submits the field with an
                    // empty filename and an empty body. That's "no file", not a file.
                    if filename.is_empty() && per_file == 0 {
                        continue;
                    }
                    let payload = spool.finish().await.map_err(|e| spool_failed(&e))?;
                    files.push(UploadedFile::from_parts(
                        name,
                        filename,
                        content_type,
                        payload,
                        Bytes::from(header),
                    ));
                }
                None => {
                    // A text field. Lossy UTF-8 mirrors what url-encoded parsing
                    // tolerates; repeated keys are folded exactly like `Params`
                    // (bare key = last value, plus indexed entries for get_all).
                    //
                    // Read chunk-by-chunk (not `field.bytes()`, which buffers the
                    // whole part before any check runs) so limits are enforced
                    // incrementally here too, same as the file-part loop above:
                    // bounded by the per-text-field cap and the running total.
                    let mut data: Vec<u8> = Vec::new();
                    let mut per_field: usize = 0;
                    while let Some(chunk) = field.chunk().await.map_err(|e| multipart_error(&e))? {
                        total = total.saturating_add(chunk.len());
                        if total > limits.total_bytes() {
                            return Err(payload_too_large(limits.total_bytes()));
                        }
                        per_field = per_field.saturating_add(chunk.len());
                        if per_field > limits.per_text_field_bytes() {
                            return Err(payload_too_large(limits.per_text_field_bytes()));
                        }
                        data.extend_from_slice(&chunk);
                    }
                    text_pairs.push((name, String::from_utf8_lossy(&data).into_owned()));
                }
            }
        }

        Ok(FormData {
            params: crate::extract::collect_params(text_pairs),
            files,
        })
    }
}

/// A multipart parse failure, preserving the meaningful statuses (`413` for a
/// body-limit hit, `400` for malformed data). The parser's own text stays out of
/// the page.
fn multipart_error(e: &axum::extract::multipart::MultipartError) -> Response {
    crate::error::body_rejection(e.status())
}

/// A `413` for a multipart part or the whole form exceeding a configured
/// [`UploadLimits`] cap; the message names the limit that was hit.
fn payload_too_large(limit: usize) -> Response {
    crate::error::pending_response(
        PendingErrorPage::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorKind::PayloadTooLarge,
            "file_too_large",
            "The upload is too large (limit: {limit}).",
        )
        .arg("limit", crate::error::human_bytes(limit)),
    )
}

/// A spool I/O failure: the detail is logged, never sent (an `io::Error` can
/// carry paths).
fn spool_failed(e: &io::Error) -> Response {
    tracing::error!(error = %e, "upload spooling failed");
    crate::error::pending_response(PendingErrorPage::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        ErrorKind::Internal,
        "upload_processing_failed",
        "upload processing failed",
    ))
}

/// Reduce a client-supplied filename to one safe path component. See
/// [`UploadedFile::sanitized_filename`] for the rules.
pub(crate) fn sanitize_filename(raw: &str) -> String {
    // Keep only the last path segment — handles both `/` and `\` (Windows clients
    // send full `C:\Users\…` paths in some configurations).
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    clean_component(last).unwrap_or_else(|| "upload".to_string())
}

/// Clean one path component to a safe form, or `None` if nothing legitimate
/// survives (so callers can drop the segment or fall back). Strips NUL/control
/// characters outright, then leading dots and whitespace — so a client can't plant
/// `.htaccess`-style hidden files, and `.`/`..` reduce to nothing — and caps the
/// length on a char boundary so a hostile name can't blow filesystem limits.
fn clean_component(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();

    // Strip leading dots and whitespace to a fixpoint. A single
    // `trim().trim_start_matches('.').trim()` pass only peels one alternation, so
    // an interleaved segment like `". .."` came out as `".."` — re-introducing the
    // traversal component this function exists to remove.
    let mut cleaned = cleaned.trim();
    loop {
        let stripped = cleaned.trim_start_matches('.').trim_start();
        if stripped.len() == cleaned.len() {
            break;
        }
        cleaned = stripped;
    }

    const MAX_LEN: usize = 128;
    let capped: String = cleaned.chars().take(MAX_LEN).collect();

    // Belt and braces: never emit a component that is empty or nothing but dots
    // (`.`, `..`), whatever the stripping above left behind.
    if capped.is_empty() || capped.chars().all(|c| c == '.') {
        None
    } else {
        Some(capped)
    }
}

/// Sanitize a storage key into a safe, slash-separated relative path. Used by the
/// [`Storage`](crate::storage::Storage) adapters so a hostile key
/// (`../../etc/passwd`, `C:\\…`, a NUL-laced name) can never escape the storage
/// root, while a legitimate hierarchical key (`avatars/42.png`) is preserved.
///
/// Each `/`- or `\`-separated segment is cleaned with the same rules as
/// [`sanitize_filename`] (control characters and leading dots stripped, length
/// capped); segments that reduce to nothing — `.`, `..`, empty, all-dots — are
/// **dropped**, which is what makes traversal impossible. A key that sanitizes
/// away entirely becomes `"upload"`.
pub(crate) fn sanitize_key(raw: &str) -> String {
    let parts: Vec<String> = raw.split(['/', '\\']).filter_map(clean_component).collect();
    if parts.is_empty() {
        "upload".to_string()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(filename: &str, bytes: &[u8]) -> UploadedFile {
        let b = Bytes::copy_from_slice(bytes);
        let header = b.slice(0..b.len().min(HEADER_PEEK));
        UploadedFile::from_parts(
            "f".into(),
            filename.into(),
            None,
            Payload::Memory(b),
            header,
        )
    }

    #[tokio::test]
    async fn read_works_for_memory_and_spooled() {
        // Memory payload
        let f = file("a.txt", b"in-memory");
        assert_eq!(f.bytes(), Some(&b"in-memory"[..]));
        assert_eq!(&f.read().await.unwrap()[..], b"in-memory");

        // Spooled payload
        let dir = onrush_test::unique_temp_dir("uf");
        std::fs::create_dir_all(&dir).unwrap();
        let mut spool = crate::spool::Spool::new(2, dir.clone());
        spool.write(b"spilled-bytes").await.unwrap();
        let payload = spool.finish().await.unwrap();
        let header = Bytes::from_static(b"spilled-bytes").slice(0..8);
        let f2 = UploadedFile::from_parts("f".into(), "b.bin".into(), None, payload, header);
        assert_eq!(f2.bytes(), None, "spooled payload has no in-memory slice");
        assert_eq!(&f2.read().await.unwrap()[..], b"spilled-bytes");
        assert_eq!(f2.size(), 13);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn store_in_streams_through_store_stream() {
        use crate::storage::{MemoryStorage, Storage};
        let store = MemoryStorage::new();
        let f = file("client.png", b"avatar-bytes");
        let key = f.store_in(&store, "avatars/7.png").await.unwrap();
        assert_eq!(key, "avatars/7.png");
        assert_eq!(
            (&store as &dyn Storage)
                .load("avatars/7.png")
                .await
                .unwrap()
                .as_deref(),
            Some(&b"avatar-bytes"[..])
        );
    }

    #[tokio::test]
    async fn spooled_round_trips_through_reader_store_and_persist() {
        use crate::storage::{MemoryStorage, Storage};
        use tokio::io::AsyncReadExt;

        const PAYLOAD: &[u8] = b"spilled-payload-bytes-past-the-threshold";

        let dir = onrush_test::unique_temp_dir("uf-spooled");
        std::fs::create_dir_all(&dir).unwrap();

        // Build a *spooled* UploadedFile: a tiny threshold forces the spill to a temp
        // file, so every path under test exercises the `Payload::Spooled` branch.
        async fn spooled(dir: &std::path::Path) -> UploadedFile {
            let mut spool = crate::spool::Spool::new(4, dir.to_path_buf());
            spool.write(PAYLOAD).await.unwrap();
            let payload = spool.finish().await.unwrap();
            assert!(
                matches!(payload, Payload::Spooled { .. }),
                "test setup must produce a spooled payload"
            );
            let header = Bytes::copy_from_slice(PAYLOAD).slice(0..PAYLOAD.len().min(HEADER_PEEK));
            UploadedFile::from_parts("f".into(), "big.bin".into(), None, payload, header)
        }

        // 1. into_reader() -> exercises SpooledReader::poll_read.
        let mut reader = spooled(&dir).await.into_reader().await.unwrap().reader;
        let mut streamed = Vec::new();
        reader.read_to_end(&mut streamed).await.unwrap();
        assert_eq!(
            streamed, PAYLOAD,
            "into_reader must stream the spooled bytes"
        );

        // 2. store_in() -> exercises the spooled file-open path in store_in.
        let store = MemoryStorage::new();
        let key = spooled(&dir).await.store_in(&store, "k").await.unwrap();
        assert_eq!(key, "k");
        assert_eq!(
            (&store as &dyn Storage).load("k").await.unwrap().as_deref(),
            Some(PAYLOAD),
            "store_in must persist the spooled bytes"
        );

        // 3. persist_as() -> exercises write_atomic_from_file (temp-copy then rename).
        let dest_dir = dir.join("out");
        let dest = dest_dir.join("saved.bin");
        spooled(&dir).await.persist_as(&dest).await.unwrap();
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            PAYLOAD,
            "persist_as must write the spooled bytes"
        );
        // No leftover `.part` temp file beside the destination.
        let leftovers: Vec<_> = std::fs::read_dir(&dest_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().ends_with(".part"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "write_atomic_from_file left a temp file behind: {leftovers:?}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sanitize_strips_traversal_and_separators() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("..\\..\\boot.ini"), "boot.ini");
        assert_eq!(sanitize_filename("/absolute/path/cat.png"), "cat.png");
        assert_eq!(sanitize_filename("C:\\Users\\bob\\cv.pdf"), "cv.pdf");
        assert_eq!(sanitize_filename("plain.txt"), "plain.txt");
    }

    #[test]
    fn sanitize_handles_dots_nuls_and_empties() {
        // `.` / `..` / dotfiles lose their leading dots; empty results fall back.
        assert_eq!(sanitize_filename(".."), "upload");
        assert_eq!(sanitize_filename("."), "upload");
        assert_eq!(sanitize_filename(".htaccess"), "htaccess");
        assert_eq!(sanitize_filename(""), "upload");
        assert_eq!(sanitize_filename("   "), "upload");
        // NUL and control characters are removed, not kept.
        assert_eq!(sanitize_filename("evil\0.sh"), "evil.sh");
        assert_eq!(sanitize_filename("a\r\nb.txt"), "ab.txt");
    }

    #[test]
    fn sanitize_drops_dot_segments_interleaved_with_whitespace() {
        // `". .."` must not survive as `".."`: a single strip/trim pass peeled
        // only the first dot, handing the traversal segment back to the caller.
        assert_eq!(sanitize_filename(". .."), "upload");
        assert_eq!(sanitize_filename(". . ."), "upload");
        assert_eq!(sanitize_key(". ../. ../etc/passwd"), "etc/passwd");
        assert_eq!(sanitize_key(". .\\. .\\secret"), "secret");
        assert_eq!(sanitize_key(". .."), "upload");
        // Legitimate hierarchical keys are still preserved verbatim.
        assert_eq!(sanitize_key("avatars/42.png"), "avatars/42.png");
    }

    #[test]
    fn sanitize_caps_length() {
        let long = "x".repeat(1000) + ".png";
        let out = sanitize_filename(&long);
        assert_eq!(out.chars().count(), 128);
    }

    #[test]
    fn image_sniffing_reads_magic_bytes_not_headers() {
        let png = file("x", &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2]);
        assert_eq!(png.image_format(), Some("png"));
        let jpeg = file("x", &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]);
        assert_eq!(jpeg.image_format(), Some("jpeg"));
        let gif = file("x", b"GIF89a-and-the-rest");
        assert_eq!(gif.image_format(), Some("gif"));
        let webp = file("x", b"RIFF\x10\x00\x00\x00WEBPVP8 ");
        assert_eq!(webp.image_format(), Some("webp"));

        // A shell script claiming image/png is still not an image.
        let liar = UploadedFile::from_bytes(
            "f",
            "innocent.png",
            Some("image/png".into()),
            Bytes::from_static(b"#!/bin/sh\nrm -rf /"),
        );
        assert!(!liar.is_image());
        // Truncated/empty content isn't an image either.
        assert!(!file("x", b"RIFF1234WEB").is_image());
        assert!(!file("x", b"").is_image());
    }

    #[tokio::test]
    async fn persist_to_writes_under_the_sanitized_name() {
        let dir = onrush_test::unique_temp_dir("upload-to");
        let f = file("../../sneaky/../evil.png", b"data");
        let path = f.persist_to(&dir).await.unwrap();
        assert_eq!(path, dir.join("evil.png"));
        assert_eq!(std::fs::read(&path).unwrap(), b"data");
        // Nothing escaped the directory, and no temp files were left behind.
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("evil.png")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn persist_as_uses_the_apps_path_and_creates_parents() {
        let dir = onrush_test::unique_temp_dir("upload-as");
        let f = file("whatever-the-client-said.exe", b"avatar-bytes");
        let target = dir.join("avatars").join("42.bin");
        f.persist_as(&target).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"avatar-bytes");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn form_data_lookups() {
        let second = {
            let b = Bytes::copy_from_slice(b"b");
            let header = b.slice(0..b.len().min(HEADER_PEEK));
            UploadedFile::from_parts(
                "gallery".into(),
                "b.png".into(),
                None,
                Payload::Memory(b),
                header,
            )
        };
        let form = FormData {
            params: [("title".to_string(), "hi".to_string())].into(),
            files: vec![file("a.png", b"a"), second],
        };
        assert_eq!(form.get("title"), Some("hi"));
        assert_eq!(form.get("missing"), None);
        assert_eq!(form.file("f").unwrap().filename(), "a.png");
        assert!(form.file("nope").is_none());
        assert_eq!(form.files("gallery").len(), 1);
    }

    #[tokio::test]
    async fn store_in_persists_through_a_storage_backend() {
        use crate::storage::{MemoryStorage, Storage};

        let store = MemoryStorage::new();
        let f = UploadedFile::from_bytes(
            "f",
            "client-said-this.png",
            Some("image/png".into()),
            Bytes::from_static(b"avatar-bytes"),
        );

        // The app picks the key; the upload's bytes (and content type) flow through.
        let key = f.store_in(&store, "avatars/42.png").await.unwrap();
        assert_eq!(key, "avatars/42.png");
        assert_eq!(
            (&store as &dyn Storage)
                .load("avatars/42.png")
                .await
                .unwrap()
                .as_deref(),
            Some(&b"avatar-bytes"[..])
        );
        // The existing local-disk helpers are untouched: this didn't write any file.
    }

    #[test]
    fn upload_limits_spool_config() {
        let l = UploadLimits::new().spool_threshold(4096);
        assert_eq!(l.spool_threshold_bytes(), 4096);
        assert_eq!(
            UploadLimits::default().spool_threshold_bytes(),
            UploadLimits::DEFAULT_SPOOL_THRESHOLD_BYTES
        );
    }

    #[test]
    fn upload_limits_builder() {
        let limits = UploadLimits::new().per_file(10).total(20);
        assert_eq!(limits.per_file_bytes(), 10);
        assert_eq!(limits.total_bytes(), 20);
        let defaults = UploadLimits::default();
        assert_eq!(
            defaults.per_file_bytes(),
            UploadLimits::DEFAULT_PER_FILE_BYTES
        );
        assert_eq!(defaults.total_bytes(), UploadLimits::DEFAULT_TOTAL_BYTES);
    }

    #[test]
    fn upload_limits_per_text_field() {
        let limits = UploadLimits::new().per_text_field(128);
        assert_eq!(limits.per_text_field_bytes(), 128);
        let defaults = UploadLimits::default();
        assert_eq!(
            defaults.per_text_field_bytes(),
            UploadLimits::DEFAULT_PER_TEXT_FIELD_BYTES
        );
    }
}
