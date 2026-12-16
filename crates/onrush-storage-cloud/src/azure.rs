//! Azure Blob Storage builder for [`CloudStorage`] (feature `azure`). Thin
//! wrapper over `object_store::azure::{MicrosoftAzureBuilder, AzureConfigKey}`. Presigning is
//! not wired this cycle — `presigned_url` returns `None` for Azure-backed
//! storage; use `with_public_base_url` for public objects.

use std::sync::Arc;

use object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
use onrush_core::{Error, Result};

use std::time::Duration;

use crate::{CloudStorage, RequestPolicy};

/// Fluent builder for an Azure-Blob-backed [`CloudStorage`]. Azure's "bucket"
/// is a *container*, scoped under a storage *account* (there is no single
/// combined bucket name like S3/GCS).
#[derive(Default)]
pub struct AzureBuilder {
    container: Option<String>,
    account: Option<String>,
    access_key: Option<String>,
    public_base_url: Option<String>,
    pub(crate) policy: RequestPolicy,
}

impl CloudStorage {
    /// Start building an Azure Blob Storage backend.
    pub fn azure() -> AzureBuilder {
        AzureBuilder::default()
    }
}

impl AzureBuilder {
    pub fn container(mut self, v: impl Into<String>) -> Self {
        self.container = Some(v.into());
        self
    }
    pub fn account(mut self, v: impl Into<String>) -> Self {
        self.account = Some(v.into());
        self
    }
    pub fn access_key(mut self, v: impl Into<String>) -> Self {
        self.access_key = Some(v.into());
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
        let container = self.container.ok_or_else(|| {
            Error::internal("onrush-storage-cloud: Azure container is required".to_string())
        })?;
        let mut b = MicrosoftAzureBuilder::from_env().with_container_name(container);
        if let Some(a) = self.account {
            b = b.with_account(a);
        }
        if let Some(k) = self.access_key {
            b = b.with_access_key(k);
        }
        for (k, v) in self.policy.client_config() {
            b = b.with_config(AzureConfigKey::Client(k), v);
        }
        let store = b
            .with_retry(self.policy.retry_config())
            .build()
            .map_err(|e| {
                Error::internal(format!("onrush-storage-cloud: Azure build failed: {e}"))
            })?;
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
    fn azure_requires_a_container() {
        assert!(CloudStorage::azure().build().is_err());
    }
    #[test]
    fn azure_builds_with_container_and_no_creds_is_ok_or_err_but_typed() {
        // Construction with a container + account exercises the wrapper; we
        // only assert it returns a typed Result (no panic).
        let _ = CloudStorage::azure()
            .container("c")
            .account("fakeaccount")
            .build();
    }
}
