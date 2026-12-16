//! Upload spooling: a byte sink that stays in memory until it crosses a
//! threshold, then spills to a RAII temp file so a large upload never sits
//! whole in RAM. Used by the multipart extractor ([`crate::upload`]) and by the
//! CSRF middleware's streaming multipart scan ([`crate::middleware`]), which
//! retains the scanned prefix of a request body here and replays it via
//! [`SpoolStream`].

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use tokio::io::AsyncWriteExt;

/// A temp file that unlinks itself on drop.
pub(crate) struct TempPath(Option<PathBuf>);

impl TempPath {
    /// Create a uniquely-named temp file under `dir`, returning the RAII path and
    /// an open write handle. The name is `.rush-upload.{pid}.{rand}.part`.
    pub(crate) fn new(dir: &Path) -> std::io::Result<(TempPath, tokio::fs::File)> {
        let name = format!(
            ".rush-upload.{}.{:016x}.part",
            std::process::id(),
            rand::random::<u64>()
        );
        let path = dir.join(name);
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        // A spooled upload holds user file content in a possibly-shared temp dir;
        // create it owner-only so another local user can't read it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path)?;
        Ok((TempPath(Some(path)), tokio::fs::File::from_std(file)))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.as_deref().expect("TempPath used after drop")
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The bytes of one uploaded part: either fully in memory, or spilled to a temp
/// file that unlinks on drop.
pub(crate) enum Payload {
    Memory(Bytes),
    Spooled { path: TempPath, len: u64 },
}

impl Payload {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Payload::Memory(b) => b.len() as u64,
            Payload::Spooled { len, .. } => *len,
        }
    }
}

/// A write sink that buffers in memory until `threshold` bytes, then spills to a
/// temp file under `dir`. Not a general temp-file — single-writer, then `finish`.
pub(crate) struct Spool {
    threshold: usize,
    dir: PathBuf,
    buf: Vec<u8>,
    spilled: Option<(TempPath, tokio::fs::File)>,
    len: u64,
}

impl Spool {
    pub(crate) fn new(threshold: usize, dir: PathBuf) -> Self {
        Spool {
            threshold,
            dir,
            buf: Vec::new(),
            spilled: None,
            len: 0,
        }
    }

    pub(crate) async fn write(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        self.len += chunk.len() as u64;
        if let Some((_, file)) = &mut self.spilled {
            file.write_all(chunk).await?;
            return Ok(());
        }
        self.buf.extend_from_slice(chunk);
        if self.buf.len() > self.threshold {
            // Spill: create the temp file, flush the in-memory buffer into it.
            std::fs::create_dir_all(&self.dir)?;
            let (tp, mut file) = TempPath::new(&self.dir)?;
            file.write_all(&self.buf).await?;
            self.buf = Vec::new();
            self.spilled = Some((tp, file));
        }
        Ok(())
    }

    pub(crate) async fn finish(self) -> std::io::Result<Payload> {
        if let Some((tp, mut file)) = self.spilled {
            file.flush().await?;
            file.sync_all().await?;
            drop(file);
            Ok(Payload::Spooled {
                path: tp,
                len: self.len,
            })
        } else {
            Ok(Payload::Memory(Bytes::from(self.buf)))
        }
    }
}

/// How many bytes [`SpoolStream`] reads back per poll. 64 KiB matches typical
/// transport frame sizes; the buffer lives in the stream, not on the stack.
const SPOOL_STREAM_CHUNK: usize = 64 * 1024;

/// Streams a spilled spool file back out in [`SPOOL_STREAM_CHUNK`]-sized
/// `Bytes`, owning the [`TempPath`] so the temp file outlives the stream and is
/// unlinked when the stream is dropped. Used by the CSRF middleware to replay
/// the retained prefix of a multipart body without re-buffering it in memory.
pub(crate) struct SpoolStream {
    file: tokio::fs::File,
    _path: TempPath,
    buf: Vec<u8>,
}

impl SpoolStream {
    /// Open the spilled file for streaming, taking ownership of its `TempPath`.
    pub(crate) async fn open(path: TempPath) -> std::io::Result<SpoolStream> {
        let file = tokio::fs::File::open(path.path()).await?;
        Ok(SpoolStream {
            file,
            _path: path,
            buf: vec![0u8; SPOOL_STREAM_CHUNK],
        })
    }
}

impl tokio_stream::Stream for SpoolStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        use tokio::io::AsyncRead;

        let me = self.get_mut();
        let mut read_buf = tokio::io::ReadBuf::new(&mut me.buf);
        match std::pin::Pin::new(&mut me.file).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled();
                if filled.is_empty() {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(Bytes::copy_from_slice(filled))))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        onrush_test::unique_temp_dir("spool-test")
    }

    #[tokio::test]
    async fn stays_in_memory_below_threshold() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Spool::new(1024, dir.clone());
        s.write(b"hello ").await.unwrap();
        s.write(b"world").await.unwrap();
        match s.finish().await.unwrap() {
            Payload::Memory(b) => assert_eq!(&b[..], b"hello world"),
            Payload::Spooled { .. } => panic!("should not have spilled"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    // Pins the exact in-memory/spooled boundary documented on `Spool::write`
    // (spill triggers on `> threshold`, not `>= threshold`): writing exactly
    // `threshold` bytes must stay in memory, and one byte past it must spool.
    // Regression coverage for the line moving silently.
    #[tokio::test]
    async fn boundary_exactly_threshold_bytes_stays_in_memory() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let threshold = 8;
        let payload = vec![b'x'; threshold];
        let mut s = Spool::new(threshold, dir.clone());
        s.write(&payload).await.unwrap();
        match s.finish().await.unwrap() {
            Payload::Memory(b) => assert_eq!(b.len(), threshold),
            Payload::Spooled { .. } => panic!("exactly `threshold` bytes must not spill"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn boundary_one_byte_over_threshold_spills() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let threshold = 8;
        let payload = vec![b'x'; threshold + 1];
        let mut s = Spool::new(threshold, dir.clone());
        s.write(&payload).await.unwrap();
        match s.finish().await.unwrap() {
            Payload::Spooled { len, .. } => assert_eq!(len, (threshold + 1) as u64),
            Payload::Memory(_) => panic!("`threshold + 1` bytes must spill"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn spills_to_disk_above_threshold_and_unlinks_on_drop() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Spool::new(4, dir.clone()); // tiny threshold
        s.write(b"aaaa").await.unwrap();
        s.write(b"bbbb").await.unwrap(); // now 8 > 4 -> spilled
        let spooled_path = match s.finish().await.unwrap() {
            Payload::Spooled { path, len } => {
                assert_eq!(len, 8);
                assert!(path.path().exists());
                assert_eq!(std::fs::read(path.path()).unwrap(), b"aaaabbbb");
                path.path().to_path_buf()
                // dropping `path` (end of match arm) unlinks the temp file
            }
            Payload::Memory(_) => panic!("should have spilled"),
        };
        assert!(!spooled_path.exists(), "temp file must be unlinked on drop");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn spool_stream_replays_a_spilled_file_and_unlinks_on_drop() {
        use tokio_stream::StreamExt;

        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        // Spill a payload larger than the stream's chunk size so the stream has
        // to yield more than one chunk.
        let payload: Vec<u8> = (0..(SPOOL_STREAM_CHUNK + 100)).map(|i| i as u8).collect();
        let mut s = Spool::new(4, dir.clone());
        s.write(&payload).await.unwrap();
        let (path, spooled_path) = match s.finish().await.unwrap() {
            Payload::Spooled { path, .. } => {
                let p = path.path().to_path_buf();
                (path, p)
            }
            Payload::Memory(_) => panic!("should have spilled"),
        };

        let mut stream = SpoolStream::open(path).await.unwrap();
        let mut replayed = Vec::new();
        let mut chunks = 0;
        while let Some(chunk) = stream.next().await {
            replayed.extend_from_slice(&chunk.unwrap());
            chunks += 1;
        }
        assert_eq!(replayed, payload, "stream must replay the exact bytes");
        assert!(chunks >= 2, "payload larger than one chunk yields several");
        assert!(spooled_path.exists(), "alive while the stream is");
        drop(stream);
        assert!(!spooled_path.exists(), "unlinked when the stream drops");
        std::fs::remove_dir_all(&dir).ok();
    }
}
