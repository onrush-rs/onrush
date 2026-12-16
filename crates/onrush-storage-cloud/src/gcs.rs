//! Google Cloud Storage builder for [`CloudStorage`] (feature `gcs`). Thin
//! wrapper over `object_store::gcp::{GoogleCloudStorageBuilder, GoogleConfigKey}`. Presigning is
//! not wired this cycle — `presigned_url` returns `None` for GCS-backed storage;
//! use `with_public_base_url` for public objects.

use std::sync::Arc;

use object_store::gcp::{GoogleCloudStorageBuilder, GoogleConfigKey};
use onrush_core::{Context, Error, Result};

use std::time::Duration;

use crate::{CloudStorage, RequestPolicy};

/// Fluent builder for a GCS-backed [`CloudStorage`].
#[derive(Default)]
pub struct GcsBuilder {
    bucket: Option<String>,
    service_account_path: Option<String>,
    public_base_url: Option<String>,
    pub(crate) policy: RequestPolicy,
}

impl CloudStorage {
    /// Start building a GCS backend.
    pub fn gcs() -> GcsBuilder {
        GcsBuilder::default()
    }
}

impl GcsBuilder {
    pub fn bucket(mut self, v: impl Into<String>) -> Self {
        self.bucket = Some(v.into());
        self
    }
    pub fn service_account_path(mut self, v: impl Into<String>) -> Self {
        self.service_account_path = Some(v.into());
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
            Error::internal("onrush-storage-cloud: GCS bucket is required".to_string())
        })?;
        let mut b = GoogleCloudStorageBuilder::from_env().with_bucket_name(bucket);
        if let Some(p) = self.service_account_path {
            b = b.with_service_account_path(p);
        }
        for (k, v) in self.policy.client_config() {
            b = b.with_config(GoogleConfigKey::Client(k), v);
        }
        let store = b
            .with_retry(self.policy.retry_config())
            .build()
            .context("onrush-storage-cloud: GCS build failed")?;
        let mut cloud = CloudStorage::from_object_store(Arc::new(store));
        if let Some(base) = self.public_base_url {
            cloud = cloud.with_public_base_url(base);
        }
        Ok(cloud)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gcs_requires_a_bucket() {
        assert!(CloudStorage::gcs().build().is_err());
    }
    #[test]
    fn gcs_builds_with_bucket_and_no_creds_is_ok_or_err_but_typed() {
        // Construction with just a bucket (no service-account path, no other
        // credentials) exercises the wrapper; we only assert it returns a typed
        // Result (no panic) — build() may succeed or fail depending on the
        // ambient environment (e.g. GOOGLE_APPLICATION_CREDENTIALS), and both
        // are fine here.
        let _ = CloudStorage::gcs().bucket("b").build();
    }
}
