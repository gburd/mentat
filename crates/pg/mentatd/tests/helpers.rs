#![allow(dead_code)] // each test binary uses its own part

use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::sleep;

pub struct TestServer {
    pub client: TestClient,
    _shutdown_tx: tokio::sync::oneshot::Sender<()>,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(|_| ()).await
    }

    /// A server whose configuration `adjust` has changed from the environment's.
    pub async fn start_with(adjust: impl FnOnce(&mut mentatd::config::Config)) -> Self {
        let mut config = mentatd::config::Config::from_env();
        adjust(&mut config);

        let timeout = Duration::from_secs(config.server.timeout);
        let pool = mentatd::pool::create_pool(&config.database, timeout)
        .unwrap_or_else(|e| {
            panic!("Failed to create connection pool: {}. Make sure PostgreSQL is running and DATABASE_URL is set correctly.", e);
        });

        let state = mentatd::server::AppState::new(pool, config.clone());
        let app = mentatd::server::create_router(state);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind to random port");

        let addr = listener.local_addr().expect("Failed to get local addr");

        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    shutdown_rx.await.ok();
                })
                .await
                .expect("Server failed");
        });

        // Wait for server to be ready
        sleep(Duration::from_millis(100)).await;

        let client = TestClient::new(addr);

        Self {
            client,
            _shutdown_tx: shutdown_tx,
        }
    }
}

#[derive(Clone)]
pub struct TestClient {
    addr: SocketAddr,
    client: reqwest::Client,
}

impl TestClient {
    fn new(addr: SocketAddr) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("Failed to create HTTP client");
        Self { addr, client }
    }

    /// Get the WebSocket URL for the given path.
    pub fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }

    /// A request to add headers and a body to.
    pub fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("http://{}{}", self.addr, path);
        self.client.request(method, url)
    }
}
