mod error_pages;
mod handlers;
mod ip_filter;
mod rate_limit;
mod rpc;
mod state;
mod types;
mod websocket;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use axum::{
    extract::{DefaultBodyLimit, Request},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::{info, info_span, warn, Instrument};

use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    error_pages::{json_error_page, CustomErrorPages},
    ip_filter::IpFilter,
    rate_limit::{RateLimitConfig, RateLimiter},
    state::AppState,
    types::ErrorCode,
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

    /// Comma-separated client IPs allowed to access the API (empty = allow all).
    #[arg(long, env = "IP_ALLOWED_IPS", value_delimiter = ',')]
    ip_allowed: Vec<String>,

    /// Comma-separated client IPs denied access to the API (empty = none).
    #[arg(long, env = "IP_DENIED_IPS", value_delimiter = ',')]
    ip_denied: Vec<String>,

    /// Maximum number of /simulate requests allowed per window.
    #[arg(long, env = "RATE_LIMIT_MAX_REQUESTS", default_value = "100")]
    rate_limit_max_requests: u32,

    /// Sliding window for rate limiting in seconds.
    #[arg(long, env = "RATE_LIMIT_WINDOW_SECS", default_value = "60")]
    rate_limit_window_secs: u64,

    /// Seconds to wait for in-flight requests on shutdown (default: 30)
    #[arg(long, env = "SHUTDOWN_TIMEOUT_SECS", default_value = "30")]
    shutdown_timeout_secs: u64,

    /// Soroban RPC request timeout in seconds.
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

    let ip_filter = IpFilter::new(
        IpFilter::parse_list(&args.ip_allowed),
        IpFilter::parse_list(&args.ip_denied),
    );
    let custom_error_pages = Arc::new(CustomErrorPages::new());
    // Install the standard branded JSON pages for the common error
    // statuses; handlers keep working unchanged because the bodies match.
    custom_error_pages.set(
        StatusCode::NOT_FOUND,
        json_error_page(StatusCode::NOT_FOUND, ErrorCode::NotFound, "not found"),
    );
    custom_error_pages.set(
        StatusCode::INTERNAL_SERVER_ERROR,
        json_error_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::InternalError,
            "internal server error",
        ),
    );

    let state = AppState::new(
        args.rpc_url,
        args.execution_contract_id,
        args.router_core_contract_id,
        rate_limiter,
        args.rpc_timeout_secs,
    )
    .with_ip_filter(ip_filter)
    .with_custom_error_pages(custom_error_pages);

    let app = build_app(state, &args.cors_origins);

    let addr: SocketAddr = args
        .listen
        .parse()
        .with_context(|| format!("invalid listen address: {}", args.listen))?;

    info!("Server listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;

    let drain_timeout = std::time::Duration::from_secs(args.shutdown_timeout_secs);

    // The drain timeout only bounds the post-signal drain period.
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());

    match tokio::time::timeout(drain_timeout, serve).await {
        Ok(result) => result?,
        Err(_) => {
            warn!(
                "Graceful shutdown drain timed out after {}s, forcing exit",
                args.shutdown_timeout_secs
            );
        }
    }

    Ok(())
}

/// Builds the production router shared by `main()` and the tests: every
/// route, Swagger UI, rate limiting, the 1 MiB body limit, CORS, request-id
/// tagging, IP allow/deny filtering and custom error pages, in the
/// canonical layer order.
pub(crate) fn build_app(state: AppState, cors_origins: &[String]) -> Router {
    let cors = build_cors_layer(cors_origins);
    let docs = SwaggerUi::new("/docs/{tail:.*}").url("/openapi.json", ApiDoc::openapi());

    let app = Router::new()
        .route("/health", get(handlers::health))
        .route("/ready", get(handlers::ready))
        .route("/simulate", post(handlers::simulate))
        .route("/routes", get(handlers::list_routes))
        .route("/routes/:name", get(handlers::get_route))
        .route("/ws", get(websocket::ws_handler))
        .route("/openapi.json", get(openapi_json))
        .merge(docs);

    // Layers are applied outermost-last: the last `.layer()` call wraps
    // everything added before it, so it sees every request first and
    // every response last.
    //
    // `rate_limit_middleware` must be innermost (added first here) so that
    // `request_id_middleware` and `cors` wrap it — otherwise a 429 it
    // returns bypasses CORS entirely (browsers see an opaque CORS
    // failure instead of the 429 body) and never gets an `x-request-id`.
    // `request_id_middleware` is applied outermost so that it observes
    // and tags every request, including OPTIONS/CORS preflight requests,
    // before `cors` can short-circuit them.
    app.layer(middleware::from_fn_with_state(
        state.clone(),
        rate_limit::rate_limit_middleware,
    ))
    .layer(DefaultBodyLimit::max(1024 * 1024))
    .layer(cors)
    .layer(middleware::from_fn_with_state(
        state.clone(),
        ip_filter::ip_filter_middleware,
    ))
    .layer(middleware::from_fn_with_state(
        state.clone(),
        error_pages::custom_error_page_middleware,
    ))
    .layer(middleware::from_fn(request_id_middleware))
    .with_state(state)
}

/// Serves the generated OpenAPI spec as JSON at `/openapi.json`.
async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

/// Attach a unique `request_id` (UUID v4) to every request span and
/// response header.
///
/// All logs emitted while handling the request inherit the `request_id`
/// field from the enclosing span, enabling correlation across log lines
/// for a single request. The ID is also returned to the client in the
/// `X-Request-Id` header.
async fn request_id_middleware(req: Request, next: Next) -> Response {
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
