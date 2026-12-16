use onrush_core::{Error, Result, Secret};

/// A fixed JSON destination. No redirects, ambient proxies or credentials in URLs.
/// The caller controls retries and provides the delivery ID in the payload.
pub struct Webhook {
    url: reqwest::Url,
    client: reqwest::Client,
    bearer: Option<Secret>,
}

impl Webhook {
    /// Require HTTPS except for a numeric loopback address in a test.
    pub fn new(endpoint: &str, bearer: Option<Secret>) -> Result<Self> {
        let invalid = || Error::internal("invalid webhook URL");
        let url = reqwest::Url::parse(endpoint).map_err(|_| invalid())?;
        let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (local && url.scheme() == "http"))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|_| Error::internal("cannot build webhook client"))?;
        Ok(Self {
            url,
            client,
            bearer,
        })
    }

    /// Accept only a successful HTTP response. Never include a URL, response
    /// body, or token in a job error.
    pub async fn send(&self, body: &impl serde::Serialize) -> Result<()> {
        let mut req = self.client.post(self.url.clone()).json(body);
        if let Some(token) = &self.bearer {
            req = req.bearer_auth(token.expose());
        }
        if req.send().await.is_ok_and(|r| r.status().is_success()) {
            Ok(())
        } else {
            Err(Error::internal("webhook failed"))
        }
    }
}
