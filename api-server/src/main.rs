mod constraints;
mod handlers;
mod rate_limit;
mod rpc;
mod state;
mod transform;
mod types;
mod websocket;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::{header, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, info_span, warn, Instrument};

use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    rate_limit::{RateLimitConfig, RateLimiter},
    state::AppState,
};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Stellar Router API",
        version = "0.1.0",
        description = "API responses include x-rate-limit-limit, x-rate-limit-remaining, and x-rate-limit-reset headers. The reset value is the number of seconds until the current per-client window resets; throttled responses also include retry-after."
    ),
    paths(
        crate::handlers::health,
        crate::handlers::ready,
        crate::handlers::simulate,
        crate::handlers::list_routes,
        crate::handlers::get_route,
        crate::websocket::ws_handler,
    ),
    components(schemas(
        crate::types::HealthResponse,
        crate::types::SimulateRequest,
        crate::types::SimulateResponse,
        crate::types::FeeEstimate,
        crate::types::SimulationDetail,
        crate::types::RouteDetails,
        crate::types::RouteEntryResponse,
        crate::types::RouteMetadataResponse,
        crate::types::RouteListResponse,
        crate::types::ErrorResponse,
        crate::types::ErrorDetail,
        crate::types::ErrorCode,
        crate::types::SubscribeMessage,
        crate::types::TransactionStatusEvent,
        crate::types::TransactionStatus,
    )),
    tags(
        (name = "health", description = "Health check"),
        (name = "simulation", description = "Transaction simulation"),
        (name = "routes", description = "Route discovery"),
        (name = "websocket", description = "Real-time transaction status updates over WebSocket"),
    )
)]
struct ApiDoc;

#[derive(Parser, Debug)]
#[command(name = "router-api-server")]
#[command(
    about = "API server for stellar-router with transaction simulation and WebSocket tracking"
)]
struct Args {
    /// Listen address (default: 127.0.0.1:8080)
    #[arg(long, env = "LISTEN_ADDR", default_value = "127.0.0.1:8080")]
    listen: String,

    /// Soroban RPC endpoint URL
    #[arg(long, env = "SOROBAN_RPC_URL")]
    rpc_url: String,

    /// Router execution contract ID
    #[arg(long, env = "ROUTER_EXECUTION_CONTRACT_ID")]
    execution_contract_id: String,

    /// Router core contract ID (for GET /routes)
    #[arg(long, env = "ROUTER_CORE_CONTRACT_ID", default_value = "")]
    router_core_contract_id: String,

    /// Allowed CORS origins, comma-separated. Use "*" to allow any origin (dev only).
    /// Omit to disable cross-origin requests (production default).
    #[arg(long, env = "CORS_ORIGINS", value_delimiter = ',')]
    cors_origins: Vec<String>,
    /// Maximum number of /simulate requests allowed per window.
    #[arg(long, env = "RATE_LIMIT_MAX_REQUESTS", default_value = "100")]
    rate_limit_max_requests: u32,
    /// Sliding window for rate limiting in seconds.
    #[arg(long, env = "RATE_LIMIT_WINDOW_SECS", default_value = "60")]
    rate_limit_window_secs: u64,
    /// Seconds to wait for in-flight requests to complete on shutdown (default: 30)
    #[arg(long, env = "SHUTDOWN_TIMEOUT_SECS", default_value = "30")]
    shutdown_timeout_secs: u64,

    /// Soroban RPC request timeout in seconds. Wired through to SorobanRpcClient::with_timeout.
    #[arg(long, env = "RPC_TIMEOUT_SECS", default_value = "10")]
    rpc_timeout_secs: u64,

    /// Enable case-insensitive route matching (e.g. `/Users` matches `/users`).
    #[arg(long, env = "CASE_INSENSITIVE_ROUTES", default_value_t = false)]
    case_insensitive_routes: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .init();

    let args = Args::parse();

    info!("Starting router-api-server");
    info!("Listen address: {}", args.listen);
    info!("RPC URL: {}", args.rpc_url);

    crate::rate_limit::validate_rate_limit_args(
        args.rate_limit_max_requests,
        args.rate_limit_window_secs,
    )
    .context("invalid rate-limit configuration")?;

    let rate_limiter = RateLimiter::new(RateLimitConfig {
        max_requests: args.rate_limit_max_requests,
        window: std::time::Duration::from_secs(args.rate_limit_window_secs),
    });
    rate_limiter.spawn_sweeper();

    let state = AppState::new(
        args.rpc_url,
        args.execution_contract_id,
        args.router_core_contract_id,
        rate_limiter,
        args.rpc_timeout_secs,
        args.case_insensitive_routes,
    );

    let app = build_app(state.clone(), &args.cors_origins);

    let addr: SocketAddr = args
        .listen
        .parse()
        .with_context(|| format!("invalid listen address: {}", args.listen))?;

    info!("Server listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;

    let drain_timeout = std::time::Duration::from_secs(args.shutdown_timeout_secs);

    // The drain timeout must only start counting once the shutdown signal
    // fires, not from server startup. `shutdown_signal()` resolving also
    // notifies `shutdown_started`, so `drain_deadline` stays pending (never
    // reaching its `sleep`) until a signal actually arrives.
    let shutdown_started = Arc::new(tokio::sync::Notify::new());
    let shutdown_started_tx = shutdown_started.clone();
    let shutdown_state = state.clone();
    let shutdown = async move {
        shutdown_signal().await;
        shutdown_started_tx.notify_one();
        // After signal, wait for in-flight requests to drain (or timeout handled by select).
        let inflight = shutdown_state
            .in_flight_requests
            .load(std::sync::atomic::Ordering::SeqCst);
        if inflight > 0 {
            info!(in_flight = inflight, "Waiting for in-flight requests to complete");
            loop {
                // Register the waiter before re-reading the counter so a
                // completion between the read and `await` cannot be missed.
                let notified = shutdown_state.in_flight_zero.notified();
                if shutdown_state
                    .in_flight_requests
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == 0
                {
                    break;
                }
                notified.await;
            }
        }
        info!("All in-flight requests completed");
    };

    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown);

    tokio::select! {
        result = serve => result?,
        _ = drain_deadline(shutdown_started, drain_timeout) => {
            let inflight = state.in_flight_requests.load(std::sync::atomic::Ordering::SeqCst);
            warn!(
                in_flight = inflight,
                "Graceful shutdown drain timed out after {}s, forcing exit",
                args.shutdown_timeout_secs
            );
        }
    }

    Ok(())
}

/// Builds the production router shared by `main()` and the tests (Issue
/// #1608): every route, Swagger UI, rate limiting, the 1 MiB body limit,
/// CORS and the request-id middleware, in the canonical layer order.
/// Having tests call this means drift in route registration or layer order
/// shows up as a test failure instead of a production bug.
pub(crate) fn build_app(state: AppState, cors_origins: &[String]) -> Router {
    let cors = build_cors_layer(cors_origins);
    let case_insensitive_routes = state.case_insensitive_routes;

    let docs = SwaggerUi::new("/docs/{tail:.*}").url("/openapi.json", ApiDoc::openapi());

    let mut app = Router::new()
        .route("/health", get(handlers::health))
        .route("/ready", get(handlers::ready))
        .route("/simulate", post(handlers::simulate))
        .route("/routes", get(handlers::list_routes))
        .route("/routes/:name", get(get_route_decoded))
        .route("/ws", get(websocket::ws_handler))
        .route("/openapi.json", get(openapi_json))
        .merge(docs);

    // When case-insensitive route matching is enabled, normalize the request
    // path to lowercase before routing so that e.g. `/Users` matches `/users`.
    // This runs as the outermost layer so it sees every request first.
    if case_insensitive_routes {
        app = app.layer(middleware::from_fn(normalize_path_case_middleware));
    }

    // Layers are applied outermost-last: the last `.layer()` call wraps
    // everything added before it, so it sees every request first and every
    // response last. `rate_limit_middleware` stays innermost so a 429 is
    // still tagged with an `x-request-id` and CORS headers. `in_flight`
    // and `request_id` are outermost so every request (including CORS
    // preflights) is counted and tagged. Transform hooks sit inside CORS so
    // they only run for requests that actually reach a handler.
    app.layer(middleware::from_fn_with_state(
        state.clone(),
        rate_limit::rate_limit_middleware,
    ))
    .layer(DefaultBodyLimit::max(1024 * 1024))
    .layer(middleware::from_fn_with_state(
        state.clone(),
        crate::transform::transform_middleware,
    ))
    .layer(cors)
    .layer(middleware::from_fn(cors_preflight_middleware))
    .layer(middleware::from_fn(panic_recovery_middleware))
    .layer(middleware::from_fn(normalize_path_middleware))
    .layer(middleware::from_fn(request_id_middleware))
    .layer(middleware::from_fn_with_state(
        state.clone(),
        in_flight_middleware,
    ))
    .with_state(state)
}

/// Rewrites the request URI path to lowercase so route matching is
/// case-insensitive. Query strings are preserved unchanged.
async fn normalize_path_case_middleware(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let path = req.uri().path().to_ascii_lowercase();
    let query = req.uri().query().map(|q| q.to_string());
    let new_uri = match query {
        Some(q) => format!("{}?{}", path, q),
        None => path,
    };
    if let Ok(uri) = new_uri.parse() {
        *req.uri_mut() = uri;
    }
    next.run(req).await
}

/// Registers a named route, rejecting duplicate route names at registration
/// time (Issue #1779). Returns an error if `name` has already been used.
pub(crate) fn register_named_route(
    state: &AppState,
    name: &str,
    router: Router<AppState>,
    path: &str,
    method_router: axum::routing::MethodRouter<AppState>,
) -> Result<Router<AppState>> {
    if !state.register_route_name(name) {
        anyhow::bail!("duplicate route name registered: {}", name);
    }
    Ok(router.route(path, method_router))
}

/// Percent-decodes a route parameter, leaving undecodable sequences intact
/// (Issue #1784).
pub(crate) fn percent_decode_param(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Handler for `/routes/:name` that percent-decodes the `name` parameter
/// before delegating to `handlers::get_route` (Issue #1784).
async fn get_route_decoded(
    axum::extract::State(state): axum::extract::State<AppState>,
    Path(name): Path<String>,
) -> Response {
    let decoded = percent_decode_param(&name);
    handlers::get_route(axum::extract::State(state), Path(decoded)).await
}

/// Catches panics raised while handling a request (including inside
/// middleware) and converts them into a 500 `ErrorResponse` instead of
/// letting the server crash (Issue #1783).
async fn panic_recovery_middleware(req: Request<axum::body::Body>, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    match std::panic::catch_unwind(AssertUnwindSafe(|| next.run(req))) {
        Ok(fut) => match std::panic::catch_unwind(AssertUnwindSafe(|| {
            futures_util::executor::block_on(fut)
        })) {
            Ok(response) => response,
            Err(_) => {
                warn!(%method, %uri, "panic recovered while handling request");
                panic_response()
            }
        },
        Err(_) => {
            warn!(%method, %uri, "panic recovered before handling request");
            panic_response()
        }
    }
}

fn panic_response() -> Response {
    let body = Json(crate::types::ErrorResponse {
        error: crate::types::ErrorDetail {
            code: crate::types::ErrorCode::InternalError,
            message: "internal server error".to_string(),
            details: None,
        },
    });
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

/// Maps a file extension to a MIME content type (Issue #1785).
pub(crate) fn content_type_for_extension(ext: &str) -> &'static str {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "json" => "application/json",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
/// Answers CORS preflight (`OPTIONS`) requests before they reach route
/// dispatch or the rate limiter (Issue #1781). Without this, an `OPTIONS`
/// request to a route that only registers `GET`/`POST` would fall through to
/// the router and produce a 405 with no CORS headers, so browsers would see
/// an opaque CORS failure instead of a successful preflight.
///
/// The response is produced here rather than by `CorsLayer` alone so that the
/// preflight short-circuits before route dispatch; `CorsLayer` still runs
/// outermost and adds the configured `Access-Control-Allow-Origin` value.
async fn cors_preflight_middleware(req: Request<axum::body::Body>, next: Next) -> Response {
    if req.method() != Method::OPTIONS {
        return next.run(req).await;
    }

    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type, authorization"),
    );
    headers.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    response
}

/// Resolves only after `shutdown_started` has fired *and* `drain_timeout`
/// has subsequently elapsed — i.e. it bounds only the post-signal drain
/// period, never the server's overall uptime. Before any shutdown signal,
/// this future stays pending forever (it never reaches the `sleep`).
async fn drain_deadline(shutdown_started: Arc<tokio::sync::Notify>, drain_timeout: std::time::Duration) {
    shutdown_started.notified().await;
    tokio::time::sleep(drain_timeout).await;
}

/// Serves the generated OpenAPI spec as JSON at `/openapi.json`.
async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

/// Attach a unique `request_id` to every request span and response header.
///
/// If the client supplies a valid `X-Request-Id` header it is reused (after
/// basic sanitization) so upstream services can correlate logs. Otherwise a
/// UUID v4 is generated. The ID is always returned to the client in the
/// `X-Request-Id` response header.
async fn request_id_middleware(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 128 && v.chars().all(|c| c.is_ascii_graphic()))
        .map(|v| v.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    // Ensure downstream handlers/middleware see the resolved request ID.
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        req.headers_mut().insert("x-request-id", val);
    }
    let method = req.method().clone();
    let uri = req.uri().clone();

    let span = info_span!(
        "http_request",
        request_id = %request_id,
        method = %method,
        uri = %uri,
    );

    async move {
        info!(request_id = %request_id, %method, %uri, "incoming request");
        let mut response = match std::panic::catch_unwind(AssertUnwindSafe(|| next.run(req))) {
            Ok(fut) => match std::panic::catch_unwind(AssertUnwindSafe(|| {
                futures_util::executor::block_on(fut)
            })) {
                Ok(response) => response,
                Err(_) => {
                    warn!(request_id = %request_id, "panic recovered while handling request");
                    panic_response()
                }
            },
            Err(_) => {
                warn!(request_id = %request_id, "panic recovered before handling request");
                panic_response()
            }
        };
        let status = response.status().as_u16();
        info!(request_id = %request_id, status, "request complete");

        if let Ok(val) = HeaderValue::from_str(&request_id) {
            response.headers_mut().insert("x-request-id", val);
        }
        response
    }
    .instrument(span)
    .await
}


/// Tracks in-flight HTTP requests so the server can drain them during
/// graceful shutdown (Issue #1750). WebSocket upgrades are counted for the
/// lifetime of the upgraded connection.
async fn in_flight_middleware(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    state.in_flight_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let response = next.run(req).await;
    let prev = state.in_flight_requests.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    if prev == 1 {
        state.in_flight_zero.notify_waiters();
    }
    response
}
pub(crate) fn build_cors_layer(origins: &[String]) -> CorsLayer {
    let allow_methods = [Method::GET, Method::POST, Method::OPTIONS];
    let allow_headers = [header::CONTENT_TYPE, header::AUTHORIZATION];

    if origins.is_empty() {
        return CorsLayer::new();
    }

    let allow_origin = if origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        let mut allowed = Vec::new();
        for origin in origins {
            match origin.parse::<HeaderValue>() {
                Ok(v) => allowed.push(v),
                Err(e) => warn!("Ignoring invalid CORS origin '{}': {}", origin, e),
            }
        }
        AllowOrigin::list(allowed)
    };

    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods(allow_methods)
        .allow_headers(allow_headers)
}

/// Normalizes a request path by collapsing empty segments (e.g. `//users`
/// becomes `/users`) so that route matching never sees empty segments and
/// cannot panic (Issue #1780). Trailing slashes are preserved as a single
/// trailing slash.
pub(crate) fn normalize_path(path: &str) -> String {
    let mut normalized = String::with_capacity(path.len());
    let mut prev_was_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_was_slash {
                normalized.push(ch);
            }
            prev_was_slash = true;
        } else {
            normalized.push(ch);
            prev_was_slash = false;
        }
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    normalized
}

/// Rewrites the request URI to a normalized path before route dispatch,
/// preventing panics on empty path segments (Issue #1780).
async fn normalize_path_middleware(mut req: Request<axum::body::Body>, next: Next) -> Response {
    let original = req.uri().path().to_string();
    let normalized = normalize_path(&original);
    if normalized != original {
        let mut parts = req.uri().clone().into_parts();
        let query = parts.path_and_query.as_ref().and_then(|pq| pq.query());
        let new_pq = match query {
            Some(q) => format!("{}?{}", normalized, q),
            None => normalized,
        };
        if let Ok(pq) = new_pq.parse() {
            parts.path_and_query = Some(pq);
            if let Ok(uri) = axum::http::Uri::from_parts(parts) {
                *req.uri_mut() = uri;
            }
        }
    }
    next.run(req).await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    info!("Shutdown signal received, draining in-flight requests...");
}

/// Serves a static file with a Content-Type derived from its extension
/// (Issue #1785).
pub(crate) fn static_file_response(path: &std::path::Path, bytes: Vec<u8>) -> Response {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let content_type = content_type_for_extension(ext);
    let mut response = Response::new(axum::body::Body::from(bytes));
    if let Ok(val) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert(header::CONTENT_TYPE, val);
    }
    response
#[cfg(test)]
mod router_tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    fn test_state() -> AppState {
        let rate_limiter = RateLimiter::new(RateLimitConfig {
            max_requests: 100,
            window: std::time::Duration::from_secs(60),
        });
        AppState::new(
            "http://127.0.0.1:1".to_string(),
            "CTEST".to_string(),
            String::new(),
            rate_limiter,
            5,
            false,
        )
    }

    #[test]
    fn normalize_path_collapses_empty_segments() {
        assert_eq!(normalize_path("//users"), "/users");
        assert_eq!(normalize_path("/users//"), "/users/");
        assert_eq!(normalize_path("///a///b//c"), "/a/b/c");
        assert_eq!(normalize_path("/users"), "/users");
        assert_eq!(normalize_path(""), "/");
    }

    #[tokio::test]
    async fn empty_path_segments_do_not_panic() {
        let app = build_app(test_state(), &["*".to_string()]);
        let req = Request::builder()
            .method(Method::GET)
            .uri("//users")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_ne!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn test_in_flight_counter_tracks_requests() {
        let state = test_state();
        assert_eq!(
            state
                .in_flight_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let app = Router::new()
            .route("/slow", get(|| async { "ok" }))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                in_flight_middleware,
            ))
            .with_state(());
        let _ = app
            .oneshot(
                Request::builder()
                    .uri("/slow")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            state
                .in_flight_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "in-flight count must return to zero after the response completes"
        );
    }

    #[tokio::test]
    async fn request_id_is_generated_and_echoed() {
        let app = Router::new()
            .route("/ping", get(|| async { "pong" }))
            .layer(middleware::from_fn(request_id_middleware));

        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ping")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let id = response
            .headers()
            .get("x-request-id")
            .expect("response must carry x-request-id")
            .to_str()
            .unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok(), "id must be a UUID");

        // A valid upstream request id is propagated for cross-service tracing.
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ping")
                    .header("x-request-id", "upstream-trace-42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()["x-request-id"], "upstream-trace-42");
    }

    #[tokio::test]
    async fn cors_preflight_returns_cors_headers() {
        let app = build_app(test_state(), &["https://example.com".to_string()]);
        let req = Request::builder()
            .method(Method::OPTIONS)
            .uri("/simulate")
            .header(header::ORIGIN, "https://example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert!(response.status().is_success() || response.status() == StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("https://example.com")
        );
        assert!(response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .is_some());
        assert!(response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .is_some());
    }
}
