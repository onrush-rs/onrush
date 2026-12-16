//! Pluggable file storage: the [`Storage`] trait every backend implements, a
//! [`LocalStorage`] adapter that persists under a directory, and a
//! [`MemoryStorage`] adapter for tests and dev.
//!
//! Storage is to *files* what `MailerAdapter` (of `onrush-mailer`) is to
//! *email*: one async seam, swapped per environment without touching the call site.
//! [`MemoryStorage`] in tests, [`LocalStorage`] in dev/single-node, and — via an
//! app-supplied adapter — an object store (S3, GCS, …) in production. An
//! [`UploadedFile`](crate::upload::UploadedFile) can be persisted through any of
//! them with [`store_in`](crate::upload::UploadedFile::store_in), leaving the
//! existing local-disk helpers ([`persist_to`](crate::upload::UploadedFile::persist_to)
//! / [`persist_as`](crate::upload::UploadedFile::persist_as)) untouched.
//!
//! ```
//! use onrush_web::{MemoryStorage, Storage};
//! use onrush_web::axum::body::Bytes;
//! use std::sync::Arc;
//!
//! # async fn run() -> onrush_web::Result<()> {
//! // Pick a backend once; the rest of the app holds `Arc<dyn Storage>`.
//! let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
//!
//! storage.store("avatars/42.png", Bytes::from_static(b"bytes"), Some("image/png".into())).await?;
//! assert!(storage.exists("avatars/42.png").await?);
//! assert_eq!(storage.load("avatars/42.png").await?.as_deref(), Some(&b"bytes"[..]));
//! assert!(storage.delete("avatars/42.png").await?);
//! # Ok(())
//! # }
//! ```
//!
//! ## Cloud / external backends
//!
//! Production object stores that need a network/TLS stack (S3, GCS, Azure Blob, …)
//! are intentionally **not** vendored here — they plug in via [`Storage`], so the
//! framework stays dependency-light. Implement the trait for your client and hand
//! it round as an `Arc<dyn Storage>`:
//!
//! ```
//! use onrush_web::{async_trait, Storage};
//! use onrush_web::axum::body::Bytes;
//! use onrush_core::Result;
//!
//! struct S3Storage { bucket: String /* + a client */ }
//!
//! #[async_trait]
//! impl Storage for S3Storage {
//!     async fn store(&self, key: &str, bytes: Bytes, content_type: Option<String>) -> Result<String> {
//!         // PutObject { bucket, key, body: bytes, content_type } → return the key/locator.
//!         let _ = (&self.bucket, &bytes, &content_type);
//!         Ok(key.to_string())
//!     }
//!     async fn load(&self, key: &str) -> Result<Option<Bytes>> { let _ = key; Ok(None) }
//!     async fn delete(&self, key: &str) -> Result<bool> { let _ = key; Ok(false) }
//!     async fn exists(&self, key: &str) -> Result<bool> { let _ = key; Ok(false) }
//!     fn url(&self, key: &str) -> Option<String> {
//!         Some(format!("https://{}.s3.amazonaws.com/{key}", self.bucket))
//!     }
//! }
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use onrush_core::{Context, Error, Result};
use tokio::io::AsyncReadExt;

use crate::upload::sanitize_key;

/// A streaming byte source for a store operation: the object's bytes as a boxed
/// async reader, the total length when known (lets an adapter pick a single PUT
/// vs. a multipart upload), and the client-asserted content type.
pub struct StoreStream {
    pub reader: Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    pub len: Option<u64>,
    pub content_type: Option<String>,
}

impl StoreStream {
    /// A `StoreStream` over an already-buffered `Bytes` (length known).
    pub fn from_bytes(bytes: Bytes, content_type: Option<String>) -> Self {
        let len = bytes.len() as u64;
        StoreStream {
            reader: Box::pin(std::io::Cursor::new(bytes)),
            len: Some(len),
            content_type,
        }
    }
}

/// A pluggable file-storage backend: the one seam every adapter (local disk,
/// in-memory, an object store, …) implements so uploads can be persisted, fetched,
/// and removed without the call site knowing where the bytes live.
///
/// The trait is object-safe and always held behind an `Arc` ([`SharedStorage`]),
/// so every method takes `&self`; keep per-call state in the arguments, not the
/// adapter. Implementations **must** sanitize/validate `key` so a hostile value
/// (e.g. `../../etc/passwd`) cannot escape the backend's namespace — the built-in
/// adapters route every key through the same `sanitize_key` the upload layer uses.
///
/// To wire rush up to a service it doesn't ship an adapter for, implement this
/// trait — see the [module docs](self) for a copy-pasteable object-store skeleton.
#[async_trait]
pub trait Storage: Send + Sync + 'static {
    /// Persist `bytes` under `key`, recording the (client-asserted) `content_type`
    /// where the backend can carry it. Overwrites any existing object at the same
    /// (sanitized) key. Returns a backend locator for the stored object — for the
    /// built-in adapters this is the sanitized key, which is also what
    /// [`load`](Self::load)/[`delete`](Self::delete)/[`exists`](Self::exists) expect.
    async fn store(&self, key: &str, bytes: Bytes, content_type: Option<String>) -> Result<String>;

    /// Fetch the bytes stored under `key`, or `None` if nothing is stored there.
    async fn load(&self, key: &str) -> Result<Option<Bytes>>;

    /// Remove the object at `key`. Returns `true` if something was removed, `false`
    /// if the key held nothing (idempotent — deleting a missing key is not an error).
    async fn delete(&self, key: &str) -> Result<bool>;

    /// Whether an object is stored under `key`.
    async fn exists(&self, key: &str) -> Result<bool>;

    /// A public URL for `key`, when the backend can produce one (e.g. an object
    /// store's HTTPS URL). Adapters that can't — [`MemoryStorage`], and
    /// [`LocalStorage`] unless given a base URL — return `None`. Defaults to `None`.
    fn url(&self, key: &str) -> Option<String> {
        let _ = key;
        None
    }

    /// Persist a streaming source under `key`. Default: drain `stream.reader`
    /// to `Bytes` and delegate to [`store`](Self::store), so an adapter opts
    /// into real streaming only by overriding this. Backends that can stream
    /// (`LocalStorage`, `onrush-storage-cloud`) override it.
    async fn store_stream(&self, key: &str, mut stream: StoreStream) -> Result<String> {
        let mut buf = Vec::with_capacity(stream.len.unwrap_or(0) as usize);
        stream
            .reader
            .read_to_end(&mut buf)
            .await
            .context("storage: reading upload stream failed")?;
        self.store(key, Bytes::from(buf), stream.content_type).await
    }

    /// A time-limited GET URL for `key`, for backends that can presign (an
    /// object store). Default `Ok(None)`; kept separate from the sync
    /// [`url`](Self::url) because presigning is async.
    async fn presigned_url(&self, key: &str, ttl: std::time::Duration) -> Result<Option<String>> {
        let _ = (key, ttl);
        Ok(None)
    }
}

/// A thread-safe, shareable [`Storage`] — what an app holds and clones into
/// handlers, jobs, and live views (mirrors [`SharedPolicy`](crate::authz::SharedPolicy)).
pub type SharedStorage = Arc<dyn Storage>;

/// Wrap a storage backend as a [`SharedStorage`].
pub fn shared<S: Storage>(storage: S) -> SharedStorage {
    Arc::new(storage)
}

/// Sanitize a storage key into a safe, slash-separated relative path (drops
/// `..`/`.`/empty segments, strips control chars & leading dots). Re-exported so
/// out-of-crate `Storage` adapters (e.g. `onrush-storage-cloud`) sanitize keys
/// identically to the built-in adapters.
pub fn sanitize_storage_key(key: &str) -> String {
    crate::upload::sanitize_key(key)
}

/// Persists objects as files under a configurable root directory.
///
/// Writes are atomic — a uniquely-named temp file alongside the destination, fully
/// written and fsynced, then renamed over the final path — using
/// directory-relative no-follow operations on Unix. Other platforms fail closed.
/// The root and every nested directory must be real directories (no symlinks). Each
/// key is sanitized per segment (`..`/`.`/empty/control-laced segments dropped,
/// leading dots stripped), preserving a legitimate hierarchy like `avatars/42.png`
/// while making it impossible for a hostile key to escape the root.
///
/// Optionally carries a `base_url`, in which case [`url`](Storage::url) returns
/// `{base_url}/{key}` (handy when the root is served as static files).
///
/// ```
/// use onrush_web::LocalStorage;
/// let storage = LocalStorage::new("/var/lib/myapp/uploads")
///     .with_base_url("https://cdn.example.com/uploads");
/// ```
#[derive(Debug, Clone)]
pub struct LocalStorage {
    root: PathBuf,
    base_url: Option<String>,
    directory: Arc<Mutex<Option<Arc<std::fs::File>>>>,
}

impl LocalStorage {
    /// The environment variable read by [`from_env`](Self::from_env): the root
    /// directory objects are stored under (default [`DEFAULT_DIR`](Self::DEFAULT_DIR)).
    pub const ENV: &'static str = "RUSH_STORAGE_DIR";

    /// The root used by [`from_env`](Self::from_env) when [`ENV`](Self::ENV) is unset.
    pub const DEFAULT_DIR: &'static str = "storage";

    /// Store objects under `root` (created lazily on the first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalStorage {
            root: root.into(),
            directory: Arc::new(Mutex::new(None)),
            base_url: None,
        }
    }

    /// Read the root from [`RUSH_STORAGE_DIR`](Self::ENV), falling back to
    /// [`DEFAULT_DIR`](Self::DEFAULT_DIR) when it is unset or blank (mirrors
    /// [`Cors::from_env`](crate::cors::Cors::from_env)).
    pub fn from_env() -> Self {
        let root = match std::env::var(Self::ENV) {
            Ok(value) if !value.trim().is_empty() => PathBuf::from(value.trim()),
            _ => PathBuf::from(Self::DEFAULT_DIR),
        };
        LocalStorage::new(root)
    }

    /// Serve stored objects under `base_url`, so [`url`](Storage::url) yields
    /// `{base_url}/{key}` (the trailing slash on `base_url`, if any, is trimmed).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// The configured root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn parent(&self, key: &str, create: bool) -> std::io::Result<(std::fs::File, String)> {
        let mut root = self.directory.lock().unwrap();
        if root.is_none() {
            *root = Some(Arc::new(confined::root(&self.root, create)?));
        }
        confined::parent(root.as_ref().unwrap(), key, create)
    }
}

#[async_trait]
impl Storage for LocalStorage {
    async fn store(&self, key: &str, bytes: Bytes, content_type: Option<String>) -> Result<String> {
        self.store_stream(key, StoreStream::from_bytes(bytes, content_type))
            .await
    }

    async fn store_stream(&self, key: &str, mut stream: StoreStream) -> Result<String> {
        let sanitized = sanitize_key(key);
        let (parent, name) = self
            .parent(&sanitized, true)
            .context("storage: opening confined parent")?;
        // The temp is exclusive and no-follow; all rename/cleanup operations use
        // this same pinned directory descriptor, including during cancellation.
        let mut temp = confined::Temp::new(parent, name)
            .context("storage: creating confined temporary file")?;
        let mut writer = tokio::fs::File::from_std(temp.file.take().unwrap());
        tokio::io::copy(&mut stream.reader, &mut writer)
            .await
            .context("storage: streaming write")?;
        writer
            .sync_all()
            .await
            .context("storage: syncing temporary file")?;
        drop(writer);
        temp.commit().context("storage: atomic replacement")?;
        Ok(sanitized)
    }

    async fn load(&self, key: &str) -> Result<Option<Bytes>> {
        let result = self
            .parent(&sanitize_key(key), false)
            .and_then(|(parent, name)| confined::read(&parent, &name));
        match result {
            Ok(file) => {
                let mut file = tokio::fs::File::from_std(file);
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .await
                    .context("storage: reading object")?;
                Ok(Some(Bytes::from(bytes)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::internal(format!(
                "storage: confined read failed: {e}"
            ))),
        }
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        match self
            .parent(&sanitize_key(key), false)
            .and_then(|(parent, name)| confined::delete(&parent, &name))
        {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::internal(format!(
                "storage: confined delete failed: {e}"
            ))),
        }
    }

    async fn exists(&self, key: &str) -> Result<bool> {
        match self
            .parent(&sanitize_key(key), false)
            .and_then(|(parent, name)| confined::read(&parent, &name))
        {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::internal(format!(
                "storage: confined exists failed: {e}"
            ))),
        }
    }

    fn url(&self, key: &str) -> Option<String> {
        self.base_url
            .as_deref()
            .map(|base| format!("{}/{}", base.trim_end_matches('/'), sanitize_key(key)))
    }
}

// Every path below is one component relative to an owned directory descriptor.
// O_NOFOLLOW applies at each traversal and the final read/create. No raw fd is
// borrowed across an await and every successful open transfers exactly one fd.
#[cfg(unix)]
mod confined {
    use std::{
        ffi::CString,
        fs::File,
        io,
        os::fd::{AsRawFd, FromRawFd},
        path::{Component, Path},
    };
    fn c(name: &str) -> io::Result<CString> {
        CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
    }
    fn open(parent: &File, name: &str, flags: i32) -> io::Result<File> {
        let name = c(name)?;
        // SAFETY: parent remains owned, name is NUL terminated, mode supplied
        // for O_CREAT; successful descriptors are immediately owned by File.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }
    fn directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
        if create {
            let name = c(name)?;
            // SAFETY: owned parent fd and valid C string.
            let ret = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
            if ret < 0 && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists {
                return Err(io::Error::last_os_error());
            }
        }
        open(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
    }
    pub fn root(path: &Path, create: bool) -> io::Result<File> {
        let mut dir = File::open(if path.is_absolute() { "/" } else { "." })?;
        for part in path.components() {
            match part {
                Component::Normal(name) => {
                    dir = directory(
                        &dir,
                        name.to_str().ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 storage root")
                        })?,
                        create,
                    )?;
                }
                Component::RootDir | Component::CurDir => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "storage root must not contain parent traversal",
                    ));
                }
            }
        }
        Ok(dir)
    }
    pub fn parent(root: &File, key: &str, create: bool) -> io::Result<(File, String)> {
        let mut parts: Vec<_> = key.split('/').collect();
        let name = parts
            .pop()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty storage key"))?
            .to_owned();
        let mut dir = root.try_clone()?;
        for part in parts {
            dir = directory(&dir, part, create)?;
        }
        Ok((dir, name))
    }
    pub fn read(parent: &File, name: &str) -> io::Result<File> {
        let file = open(parent, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "storage object is not a regular file",
            ));
        }
        Ok(file)
    }
    pub fn delete(parent: &File, name: &str) -> io::Result<()> {
        let name = c(name)?;
        // unlinkat never follows the final component; a replacement symlink is
        // removed itself, and cannot delete its target.
        let ret = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub struct Temp {
        parent: File,
        name: String,
        dest: String,
        pub file: Option<File>,
        committed: bool,
    }
    impl Temp {
        pub fn new(parent: File, dest: String) -> io::Result<Self> {
            let name = format!(".{}.part", uuid::Uuid::new_v4());
            let file = open(
                &parent,
                &name,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            )?;
            Ok(Self {
                parent,
                name,
                dest,
                file: Some(file),
                committed: false,
            })
        }
        pub fn commit(&mut self) -> io::Result<()> {
            let src = c(&self.name)?;
            let dst = c(&self.dest)?;
            // renameat replaces the entry itself, never follows a destination
            // symlink, and both names remain relative to the pinned parent.
            let ret = unsafe {
                libc::renameat(
                    self.parent.as_raw_fd(),
                    src.as_ptr(),
                    self.parent.as_raw_fd(),
                    dst.as_ptr(),
                )
            };
            if ret < 0 {
                return Err(io::Error::last_os_error());
            }
            self.committed = true;
            self.parent.sync_all()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            if !self.committed {
                let _ = delete(&self.parent, &self.name);
            }
        }
    }
}

#[cfg(not(unix))]
mod confined {
    use std::{fs::File, io, path::Path};
    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "LocalStorage confinement requires Unix; use an object-storage adapter on this platform",
        ))
    }
    pub fn root(_: &Path, _: bool) -> io::Result<File> {
        unsupported()
    }
    pub fn parent(_: &File, _: &str, _: bool) -> io::Result<(File, String)> {
        unsupported()
    }
    pub fn read(_: &File, _: &str) -> io::Result<File> {
        unsupported()
    }
    pub fn delete(_: &File, _: &str) -> io::Result<()> {
        unsupported()
    }
    pub struct Temp {
        pub file: Option<File>,
    }
    impl Temp {
        pub fn new(_: File, _: String) -> io::Result<Self> {
            unsupported()
        }
        pub fn commit(&mut self) -> io::Result<()> {
            unsupported()
        }
    }
}

/// An in-memory store: a shared `Arc<Mutex<…>>` map of key → bytes, for tests and
/// dev (mirrors `MemoryAdapter` of `onrush-mailer`). Clones share the
/// same backing store, so keep a handle when you build it and assert on the same
/// instance the app writes through.
///
/// ```
/// # use onrush_web::{MemoryStorage, Storage};
/// # use onrush_web::axum::body::Bytes;
/// # async fn run() -> onrush_web::Result<()> {
/// let store = MemoryStorage::new();
/// store.store("k", Bytes::from_static(b"v"), None).await?;
/// assert_eq!(store.len(), 1);
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Default)]
pub struct MemoryStorage {
    objects: Arc<Mutex<BTreeMap<String, Bytes>>>,
}

impl MemoryStorage {
    /// A fresh, empty in-memory store.
    pub fn new() -> Self {
        MemoryStorage::default()
    }

    /// How many objects are stored.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether nothing is stored yet.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Forget every stored object (e.g. between test cases).
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Lock the map, recovering the inner value even if a previous holder panicked
    /// — a poisoned test store shouldn't cascade into unrelated failures (mirrors
    /// `MemoryAdapter` of `onrush-mailer`).
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Bytes>> {
        self.objects.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for MemoryStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStorage")
            .field("objects", &self.len())
            .finish()
    }
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn store(
        &self,
        key: &str,
        bytes: Bytes,
        _content_type: Option<String>,
    ) -> Result<String> {
        let sanitized = sanitize_key(key);
        self.lock().insert(sanitized.clone(), bytes);
        Ok(sanitized)
    }

    async fn load(&self, key: &str) -> Result<Option<Bytes>> {
        Ok(self.lock().get(&sanitize_key(key)).cloned())
    }

    async fn delete(&self, key: &str) -> Result<bool> {
        Ok(self.lock().remove(&sanitize_key(key)).is_some())
    }

    async fn exists(&self, key: &str) -> Result<bool> {
        Ok(self.lock().contains_key(&sanitize_key(key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp directory removed on drop, so a panicking assertion still cleans up.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = onrush_test::unique_temp_dir(&format!("storage-{label}"));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_components_and_replacement_races_cannot_escape() {
        use std::os::unix::fs::symlink;
        let root = TempDir::new("confined");
        let outside = TempDir::new("outside");
        std::fs::write(outside.0.join("secret"), b"outside").unwrap();
        symlink(&outside.0, root.0.join("link")).unwrap();
        let store = LocalStorage::new(&root.0);
        assert!(store.load("link/secret").await.is_err());
        assert!(store.delete("link/secret").await.is_err());
        assert!(
            store
                .store("link/secret", Bytes::from_static(b"bad"), None)
                .await
                .is_err()
        );
        symlink(outside.0.join("secret"), root.0.join("file")).unwrap();
        assert!(store.load("file").await.is_err());
        store
            .store("file", Bytes::from_static(b"inside"), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(outside.0.join("secret")).unwrap(), b"outside");
        assert_eq!(store.load("file").await.unwrap().unwrap(), b"inside"[..]);

        // Pause a real streaming write after its parent and temp are opened.
        std::fs::create_dir(root.0.join("nested")).unwrap();
        let (mut sender, receiver) = tokio::io::duplex(8);
        let writer_store = store.clone();
        let task = tokio::spawn(async move {
            writer_store
                .store_stream(
                    "nested/secret",
                    StoreStream {
                        reader: Box::pin(receiver),
                        len: None,
                        content_type: None,
                    },
                )
                .await
        });
        for _ in 0..100 {
            if std::fs::read_dir(root.0.join("nested"))
                .unwrap()
                .next()
                .is_some()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            std::fs::read_dir(root.0.join("nested"))
                .unwrap()
                .next()
                .is_some()
        );
        std::fs::rename(root.0.join("nested"), root.0.join("pinned")).unwrap();
        symlink(&outside.0, root.0.join("nested")).unwrap();
        use tokio::io::AsyncWriteExt;
        sender.write_all(b"inside").await.unwrap();
        drop(sender);
        task.await.unwrap().unwrap();
        assert_eq!(std::fs::read(outside.0.join("secret")).unwrap(), b"outside");
        assert_eq!(
            std::fs::read(root.0.join("pinned/secret")).unwrap(),
            b"inside"
        );
        assert!(store.load("nested/secret").await.is_err());
        assert!(store.delete("nested/secret").await.is_err());
    }

    #[tokio::test]
    async fn memory_round_trip_delete_and_exists() {
        let store = MemoryStorage::new();
        assert!(store.is_empty());

        let key = store
            .store("notes/hello.txt", Bytes::from_static(b"hi"), None)
            .await
            .unwrap();
        assert_eq!(key, "notes/hello.txt");
        assert_eq!(store.len(), 1);
        assert!(store.exists("notes/hello.txt").await.unwrap());
        assert_eq!(
            store.load("notes/hello.txt").await.unwrap().as_deref(),
            Some(&b"hi"[..])
        );

        // Deleting once removes it; deleting again is a no-op (idempotent).
        assert!(store.delete("notes/hello.txt").await.unwrap());
        assert!(!store.delete("notes/hello.txt").await.unwrap());
        assert!(!store.exists("notes/hello.txt").await.unwrap());
        assert!(store.load("notes/hello.txt").await.unwrap().is_none());
        // Memory has no public URL.
        assert_eq!(store.url("notes/hello.txt"), None);
    }

    #[tokio::test]
    async fn local_round_trip_delete_and_exists() {
        let dir = TempDir::new("round-trip");
        let store = LocalStorage::new(&dir.0);

        let key = store
            .store("a/b/file.bin", Bytes::from_static(b"payload"), None)
            .await
            .unwrap();
        // A legitimate hierarchical key is preserved; sub-dirs are created.
        assert_eq!(key, "a/b/file.bin");
        assert!(dir.0.join("a").join("b").join("file.bin").exists());
        assert!(store.exists("a/b/file.bin").await.unwrap());
        assert_eq!(
            store.load("a/b/file.bin").await.unwrap().as_deref(),
            Some(&b"payload"[..])
        );

        assert!(store.delete("a/b/file.bin").await.unwrap());
        assert!(!store.delete("a/b/file.bin").await.unwrap());
        assert!(!store.exists("a/b/file.bin").await.unwrap());
        assert!(store.load("a/b/file.bin").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn keys_with_traversal_cannot_escape_the_root() {
        let dir = TempDir::new("traversal");
        let store = LocalStorage::new(&dir.0);

        // The `..` segments are dropped, so the key lands *inside* the root: the
        // would-be `../../etc/passwd` becomes `etc/passwd` under the root, never above.
        let key = store
            .store("../../etc/passwd", Bytes::from_static(b"x"), None)
            .await
            .unwrap();
        assert_eq!(key, "etc/passwd");
        assert!(dir.0.join("etc").join("passwd").exists());
        // Nothing escaped: the parent dir gained no `etc`/`passwd` of its own.
        let parent = dir.0.parent().unwrap();
        assert!(!parent.join("etc").join("passwd").exists());
        assert!(!parent.join("passwd").exists());

        // Memory sanitizes identically (and handles Windows `\` separators).
        let mem = MemoryStorage::new();
        let key = mem
            .store("..\\..\\boot.ini", Bytes::from_static(b"x"), None)
            .await
            .unwrap();
        assert_eq!(key, "boot.ini");
        // A bare `..` segment in front normalizes away to the same key every time.
        assert!(mem.exists("../boot.ini").await.unwrap());
    }

    #[test]
    fn local_url_is_present_only_with_a_base_url() {
        let plain = LocalStorage::new("/srv/uploads");
        assert_eq!(plain.url("avatars/1.png"), None);
        assert_eq!(plain.root(), Path::new("/srv/uploads"));

        let with_url =
            LocalStorage::new("/srv/uploads").with_base_url("https://cdn.example.com/u/");
        // Trailing slash trimmed; the (hierarchical) key sanitized into the URL.
        assert_eq!(
            with_url.url("avatars/1.png").as_deref(),
            Some("https://cdn.example.com/u/avatars/1.png")
        );
    }

    #[test]
    fn from_env_falls_back_to_the_default_dir() {
        // Unset → default. (We don't mutate the process env here to stay
        // parallel-test-safe; `new` covers the explicit-root path.)
        let store = LocalStorage::from_env();
        let expected = std::env::var(LocalStorage::ENV)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| PathBuf::from(v.trim()))
            .unwrap_or_else(|| PathBuf::from(LocalStorage::DEFAULT_DIR));
        assert_eq!(store.root(), expected);
    }

    #[test]
    fn shared_wraps_as_a_trait_object() {
        let store: SharedStorage = shared(MemoryStorage::new());
        assert_eq!(store.url("k"), None);
    }

    #[tokio::test]
    async fn store_stream_default_delegates_to_store() {
        let store = MemoryStorage::new();
        let s = StoreStream::from_bytes(Bytes::from_static(b"streamed"), Some("text/plain".into()));
        let key = (&store as &dyn Storage)
            .store_stream("notes/s.txt", s)
            .await
            .unwrap();
        assert_eq!(key, "notes/s.txt");
        assert_eq!(
            store.load("notes/s.txt").await.unwrap().as_deref(),
            Some(&b"streamed"[..])
        );
    }

    #[tokio::test]
    async fn presigned_url_defaults_to_none() {
        let store = MemoryStorage::new();
        let out = (&store as &dyn Storage)
            .presigned_url("k", std::time::Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(out, None);
    }

    #[tokio::test]
    async fn local_store_stream_writes_without_buffering() {
        let dir = TempDir::new("stream");
        let store = LocalStorage::new(&dir.0);
        // Bigger than a single `tokio::io::copy` buffer and non-uniform, so a
        // truncated or corrupted copy is actually caught by the content check
        // below (not just the length).
        let data: Vec<u8> = (0..200_000usize).map(|i| (i % 251) as u8).collect();
        let s = StoreStream {
            reader: Box::pin(std::io::Cursor::new(data.clone())),
            len: Some(data.len() as u64),
            content_type: Some("application/octet-stream".into()),
        };
        let key = store.store_stream("blobs/big.bin", s).await.unwrap();
        assert_eq!(key, "blobs/big.bin");
        assert_eq!(
            store.load("blobs/big.bin").await.unwrap().unwrap(),
            Bytes::from(data)
        );
        // No leftover temp files in the target dir.
        let entries: Vec<_> = std::fs::read_dir(dir.0.join("blobs"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("big.bin")]);
    }
}
