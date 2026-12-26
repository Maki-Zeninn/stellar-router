mod constraints;
mod handlers;
mod rate_limit;
mod route_metrics;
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
    extract::{DefaultBodyLimit, Path},
    extract::DefaultBodyLimit,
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
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::normalize_path::NormalizePath;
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

    /// Router execution contract ID (reserved for a future feature; not yet
    /// consumed by the server, so it is optional and defaults to empty).
    #[arg(long, env = "ROUTER_EXECUTION_CONTRACT_ID", default_value = "")]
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
    /// Per-route caps within the same window, comma-separated
    /// `<route>=<max_requests>` pairs, e.g. `/simulate=10` (Issue #1725).
    #[arg(long, env = "ROUTE_RATE_LIMITS", value_delimiter = ',')]
    route_rate_limits: Vec<String>,
    /// Seconds to wait for in-flight requests to complete on shutdown (default: 30)
    #[arg(long, env = "SHUTDOWN_TIMEOUT_SECS", default_value = "30")]
    shutdown_timeout_secs: u64,

    /// Soroban RPC request timeout in seconds. Wired through to SorobanRpcClient::with_timeout.
    #[arg(long, env = "RPC_TIMEOUT_SECS", default_value = "10")]
    rpc_timeout_secs: u64,

    /// Enable case-insensitive route matching (e.g. `/Users` matches `/users`).
    #[arg(long, env = "CASE_INSENSITIVE_ROUTES", default_value_t = false)]
    case_insensitive_routes: bool,

    /// Default handler timeout in seconds. Requests exceeding this return 504.
    #[arg(long, env = "HANDLER_TIMEOUT_SECS", default_value = "30")]
    handler_timeout_secs: u64,

    /// Per-route timeout overrides as comma-separated `name=seconds` pairs.
    /// Example: `users=5,health=1`. Applies to `/routes/:name` requests.
    #[arg(long, env = "ROUTE_TIMEOUTS", default_value = "")]
    route_timeouts: String,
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

    let mut rate_limiter = RateLimiter::new(RateLimitConfig {
        max_requests: args.rate_limit_max_requests,
        window: std::time::Duration::from_secs(args.rate_limit_window_secs),
    });
    for entry in &args.route_rate_limits {
        let (route, max_requests) = crate::rate_limit::parse_route_rate_limit(entry)
            .context("invalid ROUTE_RATE_LIMITS entry")?;
        info!("Route rate limit: {} = {} per window", route, max_requests);
        rate_limiter = rate_limiter.with_route_limit(route, max_requests);
    }
    rate_limiter.spawn_sweeper();

    let mut route_timeouts = std::collections::HashMap::new();
    for item in args.route_timeouts.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (name, secs) = item
            .split_once('=')
            .with_context(|| format!("invalid ROUTE_TIMEOUTS entry '{item}', expected name=seconds"))?;
        let secs: u64 = secs
            .parse()
            .with_context(|| format!("invalid timeout seconds in ROUTE_TIMEOUTS entry '{item}'"))?;
        route_timeouts.insert(name.to_string(), std::time::Duration::from_secs(secs));
    }

    let state = AppState::new_with_timeouts(
        args.rpc_url,
        args.execution_contract_id,
        args.router_core_contract_id,
        rate_limiter,
        args.rpc_timeout_secs,
        args.case_insensitive_routes,
        std::time::Duration::from_secs(args.handler_timeout_secs),
        route_timeouts,
    );

    let app = build_app(state.clone(), &args.cors_origins);
    let app = with_trailing_slash_normalization(build_app(state, &args.cors_origins));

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
        axum::ServiceExt::<Request<axum::body::Body>>::into_make_service_with_connect_info::<
            SocketAddr,
        >(app),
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

    let app = Router::new()
    // Issue #1728: per-route request counts and durations, served at /metrics.
    let metrics = Arc::new(route_metrics::RouteMetrics::default());

    let mut app = Router::new()
        .route("/health", get(handlers::health))
        .route("/ready", get(handlers::ready))
        .route("/simulate", post(handlers::simulate))
        .route("/routes", get(handlers::list_routes))
        .route("/routes/:name", get(get_route_decoded))
        .route("/ws", get(websocket::ws_handler))
        .route("/openapi.json", get(openapi_json))
        .merge(docs)
        // Issue #1734: unmatched requests get the custom 404 handler instead
        // of axum's empty default 404.
        .fallback(handlers::not_found);
        .route(
            "/metrics",
            get(route_metrics::metrics_handler).with_state(metrics.clone()),
        )
        .merge(docs);

    // Issue #1742: there must be exactly one middleware stack, built here,
    // in one canonical order. Layers are applied outermost-last: the last
    // `.layer()` call wraps everything added before it, so it sees every
    // request first and every response last. Canonical order (outer → inner):
    //   request_id → path normalization → panic recovery → cors →
    //   cors preflight → body limit → rate limit
    // `rate_limit_middleware` must be innermost (added first here) so that
    // `request_id_middleware` and `cors` wrap it — otherwise a 429 it returns
    // bypasses CORS entirely (browsers see an opaque CORS failure instead of
    // the 429 body) and never gets an `x-request-id`. `request_id_middleware`
    // is applied outermost so that it observes and tags every request,
    // including OPTIONS/CORS preflight requests, before `cors` can
    // short-circuit them. Exactly one path-normalization layer is applied:
    // the case-insensitive rewriter when enabled, otherwise the
    // empty-segment collapser.
    let app = app
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rate_limit::rate_limit_middleware,
        ))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn(cors_preflight_middleware))
        .layer(cors)
        .layer(middleware::from_fn(panic_recovery_middleware));

    let app = if case_insensitive_routes {
        app.layer(middleware::from_fn(normalize_path_case_middleware))
    } else {
        app.layer(middleware::from_fn(normalize_path_middleware))
    };

    app.layer(middleware::from_fn(request_id_middleware))
        .with_state(state)
    // Layers are applied outermost-last: the last `.layer()` call wraps
    // everything added before it, so it sees every request first and every
    // response last. `rate_limit_middleware` stays innermost so a 429 is
    // still tagged with an `x-request-id` and CORS headers. `in_flight`
    // and `request_id` are outermost so every request (including CORS
    // preflights) is counted and tagged. Transform hooks sit inside CORS so
    // they only run for requests that actually reach a handler.
    // everything added before it, so it sees every request first and
    // every response last. `rate_limit_middleware` must be innermost
    // (added first here) so that `request_id_middleware` and `cors`
    // wrap it — otherwise a 429 it returns bypasses CORS entirely
    // (browsers see an opaque CORS failure instead of the 429 body) and
    // never gets an `x-request-id`. `request_id_middleware` is applied
    // outermost so that it observes and tags every request, including
    // OPTIONS/CORS preflight requests, before `cors` can short-circuit them.
    //
    // `CompressionLayer` negotiates gzip/br/deflate from the `Accept-Encoding`
    // request header and only compresses compressible content types, so small
    // or already-compressed responses are left untouched.
    // `route_metrics_middleware` wraps the rate limiter so 429s are counted
    // too.
    // `handler_timeout_middleware` is outermost so it bounds total handler
    // time (Issue #1768); per-route overrides are also enforced in handlers.
    app.layer(middleware::from_fn_with_state(
        state.clone(),
        rate_limit::rate_limit_middleware,
    ))
    .layer(middleware::from_fn_with_state(
        metrics,
        route_metrics::route_metrics_middleware,
    ))
    .layer(DefaultBodyLimit::max(1024 * 1024))
    .layer(middleware::from_fn_with_state(
        state.clone(),
        crate::transform::transform_middleware,
    ))
    .layer(cors)
    .layer(CompressionLayer::new())
    .layer(middleware::from_fn(cors_preflight_middleware))
    .layer(middleware::from_fn(panic_recovery_middleware))
    .layer(middleware::from_fn(normalize_path_middleware))
    .layer(middleware::from_fn(request_id_middleware))
    .layer(middleware::from_fn_with_state(
        state.clone(),
        in_flight_middleware,
        handler_timeout_middleware,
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

/// Wraps the router so a trailing slash is trimmed before route matching
/// (Issue #1727): `/users/` reaches the route registered as `/users`.
///
/// This has to wrap the whole `Router`: middleware added with `Router::layer`
/// runs after routing, so rewriting the path there cannot change which route
/// matches.
pub(crate) fn with_trailing_slash_normalization(app: Router) -> NormalizePath<Router> {
    NormalizePath::trim_trailing_slash(app)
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
    if let Err(duplicate) = state.register_route_name(name) {
        anyhow::bail!("{}", duplicate);
    }
    Ok(router.route(path, method_router))
}

/// Joins a route-group prefix and a child path into one path with exactly
/// one `/` between segments (Issue #1731), so nested groups concatenate:
/// `join_route_prefix(&join_route_prefix("/api", "/v1"), "/users")` is
/// `/api/v1/users`. Missing, doubled or trailing slashes on either side are
/// ignored; an empty result is `/`.
pub(crate) fn join_route_prefix(prefix: &str, path: &str) -> String {
    let segments: Vec<&str> = prefix
        .split('/')
        .chain(path.split('/'))
        .filter(|segment| !segment.is_empty())
        .collect();
    format!("/{}", segments.join("/"))
}

/// Mounts `group` under `prefix` on `router` (Issue #1731). The prefix is
/// normalized with [`join_route_prefix`] first, so `"v1"`, `"/v1"` and
/// `"/v1/"` all nest at `/v1`, and a group nested inside another group ends
/// up at the concatenation of both prefixes. An empty or `/` prefix merges
/// the group instead, since axum does not allow nesting at the root.
pub(crate) fn nest_route_group<S>(router: Router<S>, prefix: &str, group: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let prefix = join_route_prefix(prefix, "");
    if prefix == "/" {
        router.merge(group)
    } else {
        router.nest(&prefix, group)
    }
}

/// Returns the path a trailing-slash request should be redirected to, or
/// `None` when no redirect is needed (Issue #1726).
///
/// The target is the path with every trailing `/` removed (`/` itself is
/// never redirected). Because a target never ends with a slash, a request
/// that was already redirected never qualifies again: the redirect cannot
/// loop, even when a catch-all route (`/{*rest}`) matches both `/a/` and
/// `/a`.
pub(crate) fn trailing_slash_redirect_target(path: &str) -> Option<String> {
    if path == "/" || !path.ends_with('/') {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    let target = if trimmed.is_empty() { "/" } else { trimmed };
    if target == path {
        None
    } else {
        Some(target.to_string())
    }
}

/// Trailing-slash redirect (Issue #1726): answers `GET /a/` with a `308`
/// to `/a`, keeping the query string, and passes every other request
/// through. See [`trailing_slash_redirect_target`] for why this cannot
/// produce a redirect loop with catch-all routes.
pub(crate) async fn trailing_slash_redirect_middleware(
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if let Some(target) = trailing_slash_redirect_target(req.uri().path()) {
        let location = match req.uri().query() {
            Some(q) => format!("{}?{}", target, q),
            None => target,
        };
        return axum::response::Redirect::permanent(&location).into_response();
    }
    next.run(req).await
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

/// UUID route-parameter constraint (Issue #1730).
///
/// Accepts every valid textual UUID form, in any letter case: hyphenated
/// (`550e8400-e29b-41d4-a716-446655440000`), braced
/// (`{550e8400-e29b-41d4-a716-446655440000}`), simple (32 hex digits) and URN
/// (`urn:uuid:...`). Surrounding whitespace is not accepted.
pub(crate) fn is_valid_uuid_param(raw: &str) -> bool {
    uuid::Uuid::try_parse(raw).is_ok()
}

/// Handler for `/routes/:name` that percent-decodes the `name` parameter
/// before delegating to `handlers::get_route` (Issue #1784).
/// Applies a per-route timeout when configured (Issue #1768).
async fn get_route_decoded(
    axum::extract::State(state): axum::extract::State<AppState>,
    Path(name): Path<String>,
) -> Response {
    let decoded = percent_decode_param(&name);
    let key = if state.case_insensitive_routes { decoded.to_ascii_lowercase() } else { decoded.clone() };
    let timeout = state
        .route_timeouts
        .get(&key)
        .copied()
        .unwrap_or(state.handler_timeout);
    match tokio::time::timeout(timeout, handlers::get_route(axum::extract::State(state), Path(decoded))).await {
        Ok(resp) => resp.into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(crate::types::ErrorResponse::new(
                crate::types::ErrorCode::InternalError,
                "route handler timed out",
            )),
        )
            .into_response(),
    }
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
    let body = Json(crate::types::ErrorResponse::new(
        crate::types::ErrorCode::InternalError,
        "internal server error",
    ));
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

/// Enforces a global handler timeout (Issue #1768). This protects handlers
/// that do not have a per-route timeout configured (e.g. `/simulate`).
/// WebSocket upgrades are exempt because they are long-lived by design.
async fn handler_timeout_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if req.uri().path() == "/ws" {
        return next.run(req).await;
    }
    match tokio::time::timeout(state.handler_timeout, next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(crate::types::ErrorResponse::new(
                crate::types::ErrorCode::InternalError,
                "handler timed out",
            )),
        )
            .into_response(),
    }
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
                warn!(request_id = %request_id, "panic recovered while handling request");
                panic_response()
            }
        };
        // Panic recovery is handled once, by `panic_recovery_middleware`,
        // which wraps this middleware — so a panic never escapes the layer
        // stack without a 500 ErrorResponse. This middleware stays
        // responsible only for tagging the request and its response.
        let mut response = next.run(req).await;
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
    async fn trailing_slash_matches_the_route_without_it() {
        for uri in ["/health", "/health/", "/health//", "/routes/", "/health/?verbose=1"] {
            let app = with_trailing_slash_normalization(build_app(test_state(), &["*".to_string()]));
            let req = Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(req).await.unwrap();
            assert_ne!(response.status(), StatusCode::NOT_FOUND, "GET {uri}");
        }
    }

    #[tokio::test]
    async fn trimming_a_slash_does_not_match_unknown_routes() {
        let app = with_trailing_slash_normalization(build_app(test_state(), &["*".to_string()]));
        let req = Request::builder()
            .method(Method::GET)
            .uri("/does-not-exist/")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    async fn metrics_endpoint_reports_route_requests() {
        let app = build_app(test_state(), &["*".to_string()]);
        let health = Request::builder()
            .method(Method::GET)
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(health).await.unwrap().status(), StatusCode::OK);

        let req = Request::builder()
            .method(Method::GET)
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains(
            "http_requests_total{method=\"GET\",route=\"/health\",status=\"200\"} 1"
        ));
        assert!(text.contains(
            "http_request_duration_seconds_count{method=\"GET\",route=\"/health\"} 1"
        ));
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

    /// Issue #1742: `request_id_middleware` is the outermost layer, so every
    /// response — including middleware-generated ones — carries an
    /// `x-request-id` header. If layer order regresses and any inner layer
    /// ends up outside it, this fails.
    #[tokio::test]
    async fn every_response_carries_x_request_id() {
        let app = build_app(test_state(), &["*".to_string()]);
        let req = Request::builder()
            .method(Method::GET)
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert!(response.headers().get("x-request-id").is_some());
    }
}
