//! Run a browser against a test client's router and its isolated database.

use std::{io, net::Ipv4Addr, time::Duration};

use tokio::{net::TcpListener, process::Command, sync::oneshot, task::JoinHandle};

use crate::TestClient;

/// A test server bound to a private, ephemeral IPv4 loopback port.
///
/// Obtain one with [`Self::start`] or [`TestClient::serve_browser`]. Call [`Self::shutdown`] to wait for
/// shutdown. Dropping the handle also asks the listener to stop.
#[must_use = "keep the server alive for the lifetime of the browser"]
pub struct BrowserServer {
    url: String,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl TestClient {
    /// Serve this router on an OS-assigned port for a real browser. The browser
    /// shares application state with the client and starts with its own cookies.
    /// The listener is bound before this returns. For WebSockets and other origin
    /// checks, use [`BrowserServer::start`] so the app knows its origin at boot.
    pub async fn serve_browser(&self) -> io::Result<BrowserServer> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        BrowserServer::serve(listener, self.router.clone())
    }
}

impl BrowserServer {
    /// Bind first and pass the exact loopback origin to the app's `build_app`.
    /// Uses the final router, just like the generated request tests.
    pub async fn start<F>(
        mut config: onrush_core::Config,
        build_app: impl FnOnce(onrush_core::Config) -> F,
    ) -> io::Result<Self>
    where
        F: std::future::Future<
                Output = onrush_core::Result<(onrush_web::Onrush, onrush_web::PolicyRouter)>,
            >,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        config.bind_addr = listener.local_addr()?;
        config.host = format!("http://{}", config.bind_addr);
        let (app, routes) = build_app(config).await.map_err(io::Error::other)?;
        let router = app.final_router(routes).await.map_err(io::Error::other)?;
        Self::serve(listener, router)
    }

    fn serve(listener: TcpListener, router: axum::Router) -> io::Result<Self> {
        let url = format!("http://{}", listener.local_addr()?);
        let (stop, closed) = oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async {
                let _ = closed.await;
            })
            .await
        });
        Ok(BrowserServer { url, stop, task })
    }

    /// The origin to visit, e.g. `http://127.0.0.1:43927`, without a trailing slash.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Run a test program with `ONRUSH_TEST_URL` set in the child process.
    /// Inherits its output by default. A failed exit status fails this call.
    /// Start the runner directly so cancellation and the timeout kill that process.
    pub async fn run(&self, mut command: Command, timeout: Duration) -> io::Result<()> {
        let mut child = command
            .env("ONRUSH_TEST_URL", self.url())
            .kill_on_drop(true)
            .spawn()?;
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(result) => {
                let status = result?;
                if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "browser test failed with {status}"
                    )))
                }
            }
            Err(_) => {
                child.kill().await?;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("browser test exceeded {timeout:?}"),
                ))
            }
        }
    }

    /// Stop accepting requests and wait for open connections to drain.
    pub async fn shutdown(self) -> io::Result<()> {
        let _ = self.stop.send(());
        self.task.await.map_err(io::Error::other)?
    }
}
