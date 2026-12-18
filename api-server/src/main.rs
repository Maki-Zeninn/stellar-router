#![allow(dead_code)]

mod body_limit;
mod circuit_breaker;
mod deprecation;
mod handlers;
mod rate_limit;
mod route_registry;
mod route_tracing;
mod rpc;
mod state;
mod types;
mod websocket;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use axum::{
    extract::Path,
    http::{header, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use futures_util::FutureExt;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, info_span, warn, Instrument};

use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    circuit_breaker::CircuitBreakerConfig,
    rate_limit::{RateLimitConfig, RateLimiter},
    state::AppState,
};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Stellar Router API",
        version = "0.1.0",
        description = "API responses include x-rate-limit-limit, x-rate-limit-remaining, and x-rate-limit-reset headers. The reset value is the number of seconds until the current per-client window resets; throttled responses also include retry-after. Deprecated routes return Deprecation, Sunset, and Link headers."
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

    /// Per-route body limits as comma-separated `path=size` pairs, e.g.
    /// `/upload=10mb,/simulate=2mb`.
    #[arg(long, env = "ROUTE_BODY_LIMITS", value_delimiter = ',')]
    route_body_limits: Vec<String>,

    /// Deprecated routes as semicolon-separated `path=sunset` pairs, e.g.
    /// `/v1/routes=Wed, 21 Oct 2026 07:28:00 GMT`.
    #[arg(long, env = "DEPRECATED_ROUTES", value_delimiter = ';')]
    deprecated_routes: Vec<String>,

    /// Consecutive downstream failures before a route's circuit breaker opens.
    #[arg(long, env = "CIRCUIT_BREAKER_FAILURE_THRESHOLD", default_value = "5")]
    circuit_breaker_failure_threshold: u32,

    /// Seconds a route's circuit breaker stays open before probing again.
    #[arg(long, env = "CIRCUIT_BREAKER_OPEN_SECS", default_value = "30")]
    circuit_breaker_open_secs: u64,

    /// Disable route circuit breakers.
    #[arg(long, env = "CIRCUIT_BREAKER_DISABLED", default_value_t = false)]
    circuit_breaker_disabled: bool,

    /// Disable route-match tracing spans.
    #[arg(long, env = "ROUTE_TRACING_DISABLED", default_value_t = false)]
    route_tracing_disabled: bool,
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

    let mut state = AppState::new(
        args.rpc_url,
        args.execution_contract_id,
        args.router_core_contract_id,
        rate_limiter,
        args.rpc_timeout_secs,
        args.case_insensitive_routes,
    );

    for spec in &args.route_body_limits {
        let (path, size) = spec
            .split_once('=')
            .with_context(|| format!("invalid ROUTE_BODY_LIMITS entry: {spec}"))?;
        state
            .set_body_limit(path.trim(), size.trim())
            .with_context(|| format!("invalid body limit for route {path}"))?;
    }

    for spec in &args.deprecated_routes {
        let (path, sunset) = spec
            .split_once('=')
            .with_context(|| format!("invalid DEPRECATED_ROUTES entry: {spec}"))?;
        state = state.deprecate_route(path.trim(), sunset.trim());
    }

    if args.circuit_breaker_disabled {
        state = state.without_circuit_breaker();
    } else {
        let config = CircuitBreakerConfig {
            failure_threshold: args.circuit_breaker_failure_threshold,
            success_threshold: 2,
            open_timeout: std::time::Duration::from_secs(args.circuit_breaker_open_secs),
            half_open_max_requests: 1,
        };
        config
            .validate()
            .context("invalid circuit-breaker configuration")?;
        state = state.with_circuit_breaker_config(config);
    }
    state = state.with_route_tracing(!args.route_tracing_disabled);

    let app = build_app(state, &args.cors_origins);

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
    let shutdown = async move {
        shutdown_signal().await;
        shutdown_started_tx.notify_one();
    };

    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown);

    tokio::select! {
        result = serve => result?,
        _ = drain_deadline(shutdown_started, drain_timeout) => {
            warn!(
                "Graceful shutdown drain timed out after {}s, forcing exit",
                args.shutdown_timeout_secs
            );
        }
    }

    Ok(())
}

/// Builds the production router shared by `main()` and the tests (Issue
/// #1608): every route, Swagger UI, rate limiting, per-route body limits,
/// circuit breakers, deprecation headers, tracing, CORS and the request-id
/// middleware, in the canonical layer order.
///
/// Having tests call this means drift in route registration or layer order
/// shows up as a test failure instead of a production bug.
pub(crate) fn build_app(state: AppState, cors_origins: &[String]) -> Router {
    let cors = build_cors_layer(cors_origins);
    let case_insensitive_routes = state.case_insensitive_routes;
    let route_tracing_enabled = state.route_tracing;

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
    if case_insensitive_routes {
        app = app.layer(middleware::from_fn(normalize_path_case_middleware));
    }

    // Layers are applied outermost-last. The request-id middleware is applied
    // last so every response, including CORS preflights and circuit-breaker
    // rejections, carries `x-request-id`. Body limits and circuit breakers sit
    // close to the route handlers so they only see requests that passed the
    // shared middleware.
    let mut app = app
        .layer(middleware::from_fn_with_state(
            state.clone(),
            circuit_breaker::circuit_breaker_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            body_limit::body_limit_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            deprecation::deprecation_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rate_limit::rate_limit_middleware,
        ))
        .layer(middleware::from_fn(cors_preflight_middleware))
        .layer(cors)
        .layer(middleware::from_fn(panic_recovery_middleware))
        .layer(middleware::from_fn(normalize_path_middleware))
        .layer(middleware::from_fn(request_id_middleware));

    if route_tracing_enabled {
        app = app.layer(middleware::from_fn(route_tracing::route_tracing_middleware));
    }

    app.with_state(state)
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

/// Alias kept for callers/tests that refer to the case-insensitive middleware
/// by its original name.
#[allow(dead_code)]
async fn case_insensitive_path_middleware(
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    normalize_path_case_middleware(req, next).await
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
    if state.register_route_name(name).is_err() {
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
    match AssertUnwindSafe(next.run(req)).catch_unwind().await {
        Ok(response) => response,
        Err(_) => {
            warn!(%method, %uri, "panic recovered while handling request");
            panic_response()
        }
    }
}

/// Alias kept for callers/tests that refer to the panic-catching middleware
/// by its original name.
#[allow(dead_code)]
async fn panic_catch_middleware(req: Request<axum::body::Body>, next: Next) -> Response {
    panic_recovery_middleware(req, next).await
}

fn panic_response() -> Response {
    let body = Json(crate::types::ErrorResponse {
        error: crate::types::ErrorDetail {
            code: crate::types::ErrorCode::InternalError,
            message: "internal server error".to_string(),
            field: None,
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
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
    response
}

/// Resolves only after `shutdown_started` has fired *and* `drain_timeout`
/// has subsequently elapsed — i.e. it bounds only the post-signal drain
/// period, never the server's overall uptime. Before any shutdown signal,
/// this future stays pending forever (it never reaches the `sleep`).
async fn drain_deadline(
    shutdown_started: Arc<tokio::sync::Notify>,
    drain_timeout: std::time::Duration,
) {
    shutdown_started.notified().await;
    tokio::time::sleep(drain_timeout).await;
}

/// Serves the generated OpenAPI spec as JSON at `/openapi.json`.
async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

/// Attach a unique `request_id` (UUID v4) to every request span and response header.
///
/// All logs emitted while handling the request inherit the `request_id` field
/// from the enclosing span, enabling correlation across log lines for a single
/// request. The ID is also returned to the client in the `X-Request-Id` header.
async fn request_id_middleware(req: Request<axum::body::Body>, next: Next) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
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
        let mut response = match AssertUnwindSafe(next.run(req)).catch_unwind().await {
            Ok(response) => response,
            Err(_) => {
                warn!(request_id = %request_id, "panic recovered while handling request");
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
}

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
