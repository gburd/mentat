use crate::config::Config;
use crate::metrics;
use crate::ops;
use crate::pool::DbPool;
use crate::protocol::{parser::parse_operation, Format, Response};
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response as AxumResponse},
    routing::{get, post},
    Router,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{debug, warn};

// ============================================================================
// Circuit Breaker
// ============================================================================

/// Circuit breaker that counts failures to reach the database (not requests the
/// database refused) and rejects requests when there are too many. Protects the database from cascading failures
/// when it is overloaded or unresponsive.
///
/// State transitions:
///   Closed (normal) -> Open (rejecting) when errors exceed threshold in window
///   Open -> Closed when the window resets
///
/// Configurable via `[circuit_breaker]` section in config or env vars:
///   MENTATD_CB_THRESHOLD (default 50), MENTATD_CB_WINDOW_SECS (default 60)
pub struct CircuitBreaker {
    error_count: AtomicU64,
    last_reset: Mutex<Instant>,
    /// Error threshold before the circuit breaker opens.
    threshold: u64,
    /// Time window for the error counter (seconds).
    window_secs: u64,
}

impl CircuitBreaker {
    pub fn new(threshold: u64, window_secs: u64) -> Self {
        Self {
            error_count: AtomicU64::new(0),
            last_reset: Mutex::new(Instant::now()),
            threshold,
            window_secs,
        }
    }

    pub async fn record_error(&self) {
        self.maybe_reset().await;
        self.error_count.fetch_add(1, Ordering::Relaxed);
    }

    /// The error count and the window, if there were too many errors in it.
    pub async fn open(&self) -> Option<(u64, u64)> {
        self.maybe_reset().await;
        let count = self.error_count.load(Ordering::Relaxed);
        (count > self.threshold).then_some((count, self.window_secs))
    }

    /// Reset the error counter if the time window has elapsed.
    async fn maybe_reset(&self) {
        let mut last = self.last_reset.lock().await;
        if last.elapsed() > Duration::from_secs(self.window_secs) {
            self.error_count.store(0, Ordering::Relaxed);
            *last = Instant::now();
        }
    }
}

// ============================================================================
// Application State
// ============================================================================

#[derive(Clone)]
pub struct AppState {
    pool: DbPool,
    config: Arc<Config>,
    circuit_breaker: Arc<CircuitBreaker>,
}

impl AppState {
    pub fn new(pool: DbPool, config: Config) -> Self {
        let breaker = &config.circuit_breaker;
        let circuit_breaker = CircuitBreaker::new(breaker.error_threshold, breaker.window_secs);
        Self {
            pool,
            config: Arc::new(config),
            circuit_breaker: Arc::new(circuit_breaker),
        }
    }

    pub fn pool(&self) -> &DbPool {
        &self.pool
    }

    pub fn circuit_breaker(&self) -> &CircuitBreaker {
        &self.circuit_breaker
    }

    /// The configured limit on one request's time in the database.
    pub fn timeout_ms(&self) -> u64 {
        self.config.server.timeout * 1000
    }
}

/// Maximum request body size (16 MiB).
///
/// Prevents denial-of-service via oversized payloads.
pub(crate) const MAX_BODY_SIZE: usize = 16 * 1024 * 1024;

/// The whole HTTP and WebSocket API. Every route that can reach the database
/// goes in `api_routes`, behind the API key and the origin check; only
/// `/health` and `/metrics` are public.
pub fn create_router(state: AppState) -> Router {
    // Authenticated routes: require API key when configured.
    // Datomic-compatible endpoint aliases route through the same handler;
    // the operation is determined by the request body, not the path.
    let api_routes = Router::new()
        .route("/", post(handle_request))
        .route("/api/query", post(handle_request))
        .route("/api/transact", post(handle_request))
        .route("/api/pull", post(handle_request))
        .route("/api/db-stats", post(handle_request))
        .route("/api/datoms", post(handle_request))
        .route("/api/list-dbs", post(handle_request))
        .route("/api/create-db", post(handle_request))
        .route("/api/delete-db", post(handle_request))
        .route("/stream/query", post(crate::stream::handle_stream_query))
        .route("/ws", get(crate::websocket::ws_upgrade));

    // Public routes: health and metrics are always accessible
    let public_routes = Router::new()
        .route("/health", get(health_check))
        .route("/metrics", get(metrics_endpoint));

    let api_routes = if state.config.server.api_key.is_some() {
        api_routes.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
    } else {
        api_routes
    };

    // CORS answers a browser's preflight request, which carries no API key, so
    // it has to sit outside the key check.
    let api_routes = api_routes
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            origin_middleware,
        ))
        .layer(cors_layer(&state.config.server.allowed_origins));

    api_routes
        .merge(public_routes)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_SIZE))
        .with_state(state)
}

/// CORS headers for the configured origins ("*" for any); none by default.
fn cors_layer(allowed: &[String]) -> tower_http::cors::CorsLayer {
    use tower_http::cors::{AllowOrigin, CorsLayer};
    let origins = if allowed.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(allowed.iter().filter_map(|o| o.parse().ok()))
    };
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([axum::http::Method::GET, axum::http::Method::POST])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT])
}

/// Refuse requests a web page sends from an origin that isn't configured.
///
/// CORS alone doesn't stop them: a browser sends a cross-origin POST with a
/// "simple" content type, and opens a cross-origin WebSocket, without asking
/// first. Clients that aren't browsers send no `Origin` header.
async fn origin_middleware(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<AxumResponse, StatusCode> {
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let allowed = &state.config.server.allowed_origins;
        if !allowed
            .iter()
            .any(|o| o == "*" || o.as_bytes() == origin.as_bytes())
        {
            warn!("Refused a request from origin {:?}", origin);
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(next.run(request).await)
}

/// Authentication middleware that validates Bearer tokens against the configured API key.
///
/// When `MENTATD_API_KEY` is set, all requests to protected endpoints must include
/// an `Authorization: Bearer <key>` header. Returns 401 Unauthorized if the key
/// is missing or incorrect.
async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<AxumResponse, StatusCode> {
    let expected_key = state
        .config
        .server
        .api_key
        .as_deref()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if let Some(token) = auth_header.strip_prefix("Bearer ") {
        // Use constant-time comparison to prevent timing attacks
        if constant_time_eq(token.as_bytes(), expected_key.as_bytes()) {
            Ok(next.run(request).await)
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// Constant-time byte comparison to prevent timing side-channel attacks.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut result = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        result |= x ^ y;
    }
    result == 0
}

/// Ready when a query gets through to PostgreSQL, within two seconds.
async fn health_check(State(state): State<AppState>) -> impl IntoResponse {
    let probe = async {
        let client = state.pool.get().await.ok()?;
        client.query_one("SELECT 1", &[]).await.ok()
    };
    match tokio::time::timeout(Duration::from_secs(2), probe).await {
        Ok(Some(_)) => (StatusCode::OK, "mentatd ready"),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "database unavailable"),
    }
}

async fn metrics_endpoint(State(state): State<AppState>) -> impl IntoResponse {
    let pool = state.pool.status();
    metrics::CONNECTION_POOL_SIZE.set(pool.size as f64);
    metrics::CONNECTION_POOL_AVAILABLE.set(pool.available as i64);
    metrics::CONNECTION_POOL_WAITING.set(pool.waiting as i64);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics::render_metrics(),
    )
}

/// Decode a request, run it, and encode the reply. Shared by HTTP and the
/// WebSocket; the reply repeats the request's `:request-id`.
pub(crate) async fn answer(
    body: &[u8],
    format: Format,
    reply_format: Format,
    state: &AppState,
) -> Vec<u8> {
    metrics::REQUEST_COUNT.inc();
    let (request_id, result) = match format.read(body) {
        Ok(request) => {
            let result = match parse_operation(&request) {
                Ok(op) => ops::execute(op, state).await.map_err(Into::into),
                Err(e) => Err(e.into()),
            };
            (crate::protocol::parser::request_id(&request), result)
        }
        Err(e) => (None, Err(e.into())),
    };
    let response = match result {
        Ok(result) => Response::Success { result },
        Err(anomaly) => {
            debug!("Request refused: {:?}", anomaly);
            Response::Error { anomaly }
        }
    };
    reply_format.write(&response, request_id.as_deref())
}

/// The format comes from `Content-Type`; the reply uses the one `Accept`
/// prefers, else the request's.
async fn handle_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let format = header(header::CONTENT_TYPE).map_or(Format::TransitJson, Format::of_content_type);
    let reply_format = header(header::ACCEPT)
        .and_then(Format::accepted)
        .unwrap_or(format);
    let reply = answer(&body, format, reply_format, &state).await;
    ([(header::CONTENT_TYPE, reply_format.content_type())], reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }

    #[tokio::test]
    async fn test_circuit_breaker_opens_above_the_threshold_and_resets() {
        let breaker = CircuitBreaker::new(1, 0);
        breaker.record_error().await;
        assert!(breaker.open().await.is_none());

        let breaker = CircuitBreaker::new(1, 60);
        breaker.record_error().await;
        breaker.record_error().await;
        assert_eq!(breaker.open().await, Some((2, 60)));
    }
}
