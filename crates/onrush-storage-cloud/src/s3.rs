//! S3 / S3-compatible builder for [`CloudStorage`] (feature `s3`). Targets AWS
//! S3 and any S3-compatible endpoint (Cloudflare R2, MinIO, DigitalOcean Spaces)
//! via `endpoint` + `path_style`.
//!
//! Presigning needs no separate opt-in here: `CloudStorage::presigned_url`
//! (Task B2) signs whenever a `signer` is attached, using the caller's own
//! `ttl` — `build()` below always attaches the S3 signer, so presigned URLs
//! just work for any store built through this module.

use std::sync::Arc;

use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
use onrush_core::{Context, Error, Result};

use std::time::Duration;

use crate::{CloudStorage, RequestPolicy};

/// Fluent builder for an S3-backed [`CloudStorage`].
#[derive(Default)]
pub struct S3Builder {
    bucket: Option<String>,
    region: Option<String>,
    endpoint: Option<String>,
    path_style: bool,
    allow_http: bool,
    access_key: Option<String>,
    secret_key: Option<String>,
    public_base_url: Option<String>,
    from_env: bool,
    pub(crate) policy: RequestPolicy,
}

impl CloudStorage {
    /// Start building an S3 / S3-compatible backend.
    pub fn s3() -> S3Builder {
        S3Builder::default()
    }

    /// Build an S3 backend from the AWS credential chain + `RUSH_S3_*` env vars:
    /// `RUSH_S3_BUCKET` (required), `RUSH_S3_ENDPOINT`, `RUSH_S3_PATH_STYLE`,
    /// `RUSH_S3_PUBLIC_URL`.
    pub fn s3_from_env() -> Result<CloudStorage> {
        s3_from_env_with(|key| std::env::var(key).ok()).build()
    }
}

/// The `RUSH_S3_*`-env-parsing half of [`CloudStorage::s3_from_env`], factored
/// out behind a `get` lookup closure so it's unit-testable without touching
/// real process env (parallel-safe — `std::env::set_var` in a test would race
/// every other test in the same binary).
fn s3_from_env_with(get: impl Fn(&str) -> Option<String>) -> S3Builder {
    let mut b = S3Builder {
        from_env: true,
        ..Default::default()
    };
    if let Some(v) = get("RUSH_S3_BUCKET") {
        b.bucket = Some(v);
    }
    if let Some(v) = get("RUSH_S3_ENDPOINT") {
        b.endpoint = Some(v);
    }
    if let Some(v) = get("RUSH_S3_PATH_STYLE") {
        b.path_style = truthy(&v);
    }
    if let Some(v) = get("RUSH_S3_PUBLIC_URL") {
        b.public_base_url = Some(v);
    }
    b
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

impl S3Builder {
    pub fn bucket(mut self, v: impl Into<String>) -> Self {
        self.bucket = Some(v.into());
        self
    }
    pub fn region(mut self, v: impl Into<String>) -> Self {
        self.region = Some(v.into());
        self
    }
    pub fn endpoint(mut self, v: impl Into<String>) -> Self {
        self.endpoint = Some(v.into());
        self
    }
    pub fn path_style(mut self, v: bool) -> Self {
        self.path_style = v;
        self
    }
    pub fn allow_http(mut self, v: bool) -> Self {
        self.allow_http = v;
        self
    }
    pub fn access_key(mut self, v: impl Into<String>) -> Self {
        self.access_key = Some(v.into());
        self
    }
    pub fn secret_key(mut self, v: impl Into<String>) -> Self {
        self.secret_key = Some(v.into());
        self
    }
    pub fn public_base_url(mut self, v: impl Into<String>) -> Self {
        self.public_base_url = Some(v.into());
        self
    }

    /// Per-attempt request timeout (default 30 s, or the `*_TIMEOUT` env).
    pub fn timeout(mut self, v: Duration) -> Self {
        self.policy.timeout = Some(v);
        self
    }
    /// Connect timeout (default 5 s, or the `*_CONNECT_TIMEOUT` env).
    pub fn connect_timeout(mut self, v: Duration) -> Self {
        self.policy.connect_timeout = Some(v);
        self
    }
    /// Retry budget: at most `max_retries` retries, none started after
    /// `retry_timeout` has elapsed since the first attempt (defaults 3 / 20 s).
    pub fn retry(mut self, max_retries: usize, retry_timeout: Duration) -> Self {
        self.policy.max_retries = max_retries;
        self.policy.retry_timeout = retry_timeout;
        self
    }

    pub fn build(self) -> Result<CloudStorage> {
        let bucket = self.bucket.ok_or_else(|| {
            Error::internal("onrush-storage-cloud: S3 bucket is required".to_string())
        })?;

        let mut builder = if self.from_env {
            AmazonS3Builder::from_env()
        } else {
            AmazonS3Builder::new()
        };
        builder = builder.with_bucket_name(bucket);
        if let Some(r) = self.region {
            builder = builder.with_region(r);
        }
        if let Some(e) = self.endpoint {
            builder = builder.with_endpoint(e);
        }
        // path-style vs virtual-hosted: MinIO/local need path-style.
        builder = builder.with_virtual_hosted_style_request(!self.path_style);
        if self.allow_http {
            builder = builder.with_allow_http(true);
        }
        if let Some(k) = self.access_key {
            builder = builder.with_access_key_id(k);
        }
        if let Some(k) = self.secret_key {
            builder = builder.with_secret_access_key(k);
        }

        for (k, v) in self.policy.client_config() {
            builder = builder.with_config(AmazonS3ConfigKey::Client(k), v);
        }
        let s3 = builder
            .with_retry(self.policy.retry_config())
            .build()
            .context("onrush-storage-cloud: S3 build failed")?;
        let s3 = Arc::new(s3);

        // Attaching the signer is what makes `presigned_url` work (B2): no
        // separate "enable presigning" step needed, and presigning uses
        // whatever `ttl` the caller passes to `presigned_url`, not a
        // builder-configured default.
        let mut cloud = CloudStorage::from_object_store(s3.clone()).with_signer(s3);
        if let Some(base) = self.public_base_url {
            cloud = cloud.with_public_base_url(base);
        }
        Ok(cloud)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onrush_web::Storage;
    use std::time::Duration;

    #[tokio::test]
    async fn builder_builds_and_presigns_locally() {
        // Fixed credentials so signing is fully local (no network, no metadata).
        let storage = CloudStorage::s3()
            .bucket("my-bucket")
            .region("us-east-1")
            .access_key("AKIAEXAMPLE")
            .secret_key("secretexamplekey")
            .build()
            .expect("build");

        let url = storage
            .presigned_url("avatars/1.png", Duration::from_secs(900))
            .await
            .unwrap()
            .expect("a presigned url");
        assert!(url.contains("my-bucket"));
        assert!(url.contains("avatars/1.png"));
        assert!(url.contains("X-Amz-Signature"));
        // Assert the *exact* TTL was honored, not just that some expiry param is
        // present — object_store's signer writes the caller's `ttl` verbatim as
        // whole seconds (`Duration::as_secs()`) into this query param.
        assert!(url.contains("X-Amz-Expires=900"), "url was: {url}");
    }

    #[tokio::test]
    async fn allow_http_survives_the_timeout_policy() {
        // Regression: applying the policy must not reset the builder's other
        // client options, or plain-HTTP endpoints fail with `builder error`
        // before any connection is made. A std listener answers one HEAD 404.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = conn.read(&mut buf);
            conn.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        });
        let storage = CloudStorage::s3()
            .bucket("b")
            .endpoint(format!("http://127.0.0.1:{port}"))
            .path_style(true)
            .allow_http(true)
            .timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(2))
            .access_key("AKIAEXAMPLE")
            .secret_key("secretexamplekey")
            .region("us-east-1")
            .build()
            .unwrap();
        assert!(!storage.exists("x.txt").await.unwrap());
        server.join().unwrap();
    }

    #[test]
    fn s3_requires_a_bucket() {
        let missing = CloudStorage::s3().build();
        assert!(missing.is_err(), "no bucket -> error");
    }

    #[test]
    fn s3_from_env_with_parses_documented_rush_s3_vars() {
        // Parsing only, via the injected lookup closure — no real process env
        // touched, so this stays parallel-safe under `cargo test`'s default
        // multi-threaded runner.
        let vars: std::collections::HashMap<&str, &str> = [
            ("RUSH_S3_BUCKET", "my-bucket"),
            ("RUSH_S3_ENDPOINT", "https://example.com"),
            ("RUSH_S3_PATH_STYLE", "true"),
            ("RUSH_S3_PUBLIC_URL", "https://cdn.example.com/u"),
        ]
        .into_iter()
        .collect();
        let b = s3_from_env_with(|key| vars.get(key).map(|v| v.to_string()));
        assert_eq!(b.bucket.as_deref(), Some("my-bucket"));
        assert_eq!(b.endpoint.as_deref(), Some("https://example.com"));
        assert!(b.path_style);
        assert_eq!(
            b.public_base_url.as_deref(),
            Some("https://cdn.example.com/u")
        );
        assert!(b.from_env, "s3_from_env must use the AWS credential chain");
    }

    #[test]
    fn s3_from_env_with_leaves_fields_unset_when_vars_absent() {
        let b = s3_from_env_with(|_| None);
        assert!(b.bucket.is_none());
        assert!(b.endpoint.is_none());
        assert!(!b.path_style);
        assert!(b.public_base_url.is_none());
    }

    #[test]
    fn truthy_recognizes_its_documented_values() {
        for v in [
            "1", "true", "True", "TRUE", "yes", "Yes", "on", "ON", " on ",
        ] {
            assert!(truthy(v), "{v:?} should be truthy");
        }
        for v in ["0", "false", "no", "off", "", "banana", "2"] {
            assert!(!truthy(v), "{v:?} should not be truthy");
        }
    }

    #[tokio::test]
    #[ignore = "requires a live S3-compatible endpoint; set RUSH_S3_TEST_* to run"]
    async fn minio_round_trip() {
        // Reads RUSH_S3_TEST_ENDPOINT / _BUCKET / _KEY / _SECRET and does a real
        // store_stream + load + delete. Skipped by default (`cargo test` won't run
        // #[ignore]d tests).
        let endpoint = std::env::var("RUSH_S3_TEST_ENDPOINT").unwrap();
        let bucket = std::env::var("RUSH_S3_TEST_BUCKET").unwrap();
        let storage = CloudStorage::s3()
            .bucket(bucket)
            .endpoint(endpoint)
            .path_style(true)
            .allow_http(true)
            .access_key(std::env::var("RUSH_S3_TEST_KEY").unwrap())
            .secret_key(std::env::var("RUSH_S3_TEST_SECRET").unwrap())
            .build()
            .unwrap();
        use onrush_web::axum::body::Bytes;
        storage
            .store("it/x.txt", Bytes::from_static(b"live"), None)
            .await
            .unwrap();
        assert_eq!(
            storage.load("it/x.txt").await.unwrap().as_deref(),
            Some(&b"live"[..])
        );
        storage.delete("it/x.txt").await.unwrap();
    }
}
