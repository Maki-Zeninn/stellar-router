use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    extract::{Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, info};

use crate::{
    state::AppState,
    types::{
        ErrorCode, ErrorResponse, FeeEstimate, HealthResponse, RouteEntryResponse,
        RouteListResponse, SimulateRequest, SimulateResponse, SimulationDetail,
        TransactionStatus, TransactionStatusEvent,
    },
};

#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "Process is alive", body = HealthResponse),
    )
)]
/// GET /health
///
/// Liveness check only: always returns 200 once the process is up, with no
/// dependency on the upstream Soroban RPC. This is what `Dockerfile`'s
/// `HEALTHCHECK` and `docker-compose.yml`'s `healthcheck` probe — a public
/// RPC outage must not make an orchestrator restart-loop an otherwise-healthy
/// container (restarting it cannot fix an upstream outage). For RPC
/// reachability, see `/ready`.
pub async fn health(State(_state): State<AppState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(HealthResponse {
            status: "ok".to_string(),
            rpc: "unknown".to_string(),
        }),
    )
}

#[utoipa::path(
    get,
    path = "/ready",
    responses(
        (status = 200, description = "Upstream RPC is reachable", body = HealthResponse),
        (status = 503, description = "Upstream RPC is unavailable", body = HealthResponse),
    )
)]
/// GET /ready
///
/// Readiness check: reports whether the upstream Soroban RPC is reachable.
/// Use this for traffic-admission/load-balancer decisions; use `/health`
/// (which never depends on RPC reachability) for container liveness.
pub async fn ready(State(state): State<AppState>) -> impl IntoResponse {
    match state.rpc.health_check().await {
        Ok(()) => (
            StatusCode::OK,
            Json(HealthResponse {
                status: "ok".to_string(),
                rpc: "up".to_string(),
            }),
        ),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(HealthResponse {
                status: "degraded".to_string(),
                rpc: "down".to_string(),
            }),
        ),
    }
}

#[utoipa::path(
    post,
    path = "/simulate",
    request_body = SimulateRequest,
    responses(
        (status = 200, description = "Simulation completed", body = SimulateResponse),
        (status = 400, description = "Validation failed", body = ErrorResponse),
        (status = 500, description = "RPC or simulation error", body = ErrorResponse),
    )
)]
/// POST /simulate
///
/// Calls the Soroban RPC `simulateTransaction` endpoint to get real fee
/// estimates. Falls back to heuristic estimates if the RPC is unavailable.
pub async fn simulate(
    State(state): State<AppState>,
    Json(req): Json<SimulateRequest>,
) -> Result<Json<SimulateResponse>, (StatusCode, Json<ErrorResponse>)> {
    if req.target.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::with_field(
                ErrorCode::ValidationError,
                "target and function are required",
                "target",
            )),
        ));
    }

    if req.function.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::with_field(
                ErrorCode::ValidationError,
                "target and function are required",
                "function",
            )),
        ));
    }

    if req.target.len() != 56 || !req.target.starts_with('C') {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::with_field(
                ErrorCode::ValidationError,
                "target must be a 56-character Stellar contract ID starting with C",
                "target",
            )),
        ));
    }

    if req.amount < 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::with_field(
                ErrorCode::ValidationError,
                "amount must be a non-negative integer",
                "amount",
            )),
        ));
    }

    info!(target = %req.target, function = %req.function, "simulating transaction");

    let tx_id = req.tx_id.clone().filter(|id| !id.is_empty());
    if let Some(id) = &tx_id {
        state.broadcast_status(status_event(id, TransactionStatus::Pending, "simulation started"));
    }

    let breakdown = match state
        .rpc
        .simulate(&req.target, &req.function, req.amount, req.network_load_bps)
        .await
    {
        Ok(b) => b,
        Err(e) => {
            if let Some(id) = &tx_id {
                state.broadcast_status(status_event(
                    id,
                    TransactionStatus::Failed,
                    &format!("simulation error: {e}"),
                ));
            }
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(ErrorCode::RpcError, e.to_string())),
            ));
        }
    };

    let mut message = if breakdown.would_succeed {
        "Simulation successful".to_string()
    } else {
        "Simulation indicates transaction would fail".to_string()
    };

    // Consume `route_details` when supplied: if the caller provided
    // `expected_outputs`, sanity-check them against the simulated result and
    // surface any mismatch in the response message.
    if let Some(details) = &req.route_details {
        if let Some(expected_outputs) = &details.expected_outputs {
            let actual_outputs = breakdown
                .diagnostics
                .as_ref()
                .map(|d| d.to_string())
                .unwrap_or_default();
            let expected = expected_outputs.join(", ");
            if !expected_outputs.is_empty() && expected != actual_outputs {
                message = format!(
                    "{message} (route_details mismatch: expected [{expected}], got [{actual_outputs}])"
                );
            }
        }
    }

    if let Some(id) = &tx_id {
        let (status, status_message) = if breakdown.would_succeed {
            (TransactionStatus::Confirmed, "simulation successful")
        } else {
            (TransactionStatus::Failed, "simulation indicates transaction would fail")
        };
        state.broadcast_status(status_event(id, status, status_message));
    }

    Ok(Json(SimulateResponse {
        success: breakdown.would_succeed,
        estimated_fees: FeeEstimate {
            base_fee: breakdown.base_fee,
            resource_fee: breakdown.resource_fee,
            total_fee: breakdown.total_fee,
            surge_multiplier: breakdown.surge_multiplier,
            high_load: breakdown.high_load,
            fee_estimated: breakdown.fee_estimated,
            simulated: breakdown.simulated,
        },
        simulation: SimulationDetail {
            target: req.target,
            function: req.function,
            would_succeed: breakdown.would_succeed,
            diagnostics: breakdown.diagnostics,
        },
        message,
    }))
}

/// Builds a `TransactionStatusEvent` stamped with the current Unix time (seconds).
fn status_event(tx_id: &str, status: TransactionStatus, message: &str) -> TransactionStatusEvent {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .to_string();
    TransactionStatusEvent {
        tx_id: tx_id.to_string(),
        status,
        timestamp,
        message: Some(message.to_string()),
    }
}

#[utoipa::path(
    get,
    path = "/routes/{name}",
    params(("name" = String, Path, description = "Route name")),
    responses(
        (status = 200, description = "Route entry returned", body = RouteEntryResponse),
        (status = 400, description = "Route name validation failed", body = ErrorResponse),
        (status = 404, description = "Route not found", body = ErrorResponse),
        (status = 503, description = "Router core contract not configured", body = ErrorResponse),
        (status = 500, description = "RPC or contract simulation error", body = ErrorResponse),
    )
)]
/// GET /routes/:name
///
/// Calls router-core::get_route(name) via the Soroban RPC and returns the
/// full RouteEntry as JSON. Returns 404 only if the route does not exist;
/// RPC or contract simulation errors return 500.
pub async fn get_route(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, Json<ErrorResponse>)> {
    let name = match percent_decode(&name) {
        Ok(decoded) => decoded,
        Err(message) => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::with_field(
                    ErrorCode::ValidationError,
                    message,
                    "name",
                )),
            ));
        }
    };

    let name = normalize_route_name(&name);
    if let Err(message) = validate_route_name(&name) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::with_field(
                ErrorCode::ValidationError,
                message,
                "name",
            )),
        ));
    }
    info!(route = %name, "fetching route");

    // Same guard as `list_routes`: fail fast with a clear 503 instead of
    // sending a pointless RPC request with an empty contract ID and mapping
    // the resulting failure to a misleading 500.
    if state.router_core_contract_id.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new(
                ErrorCode::InternalError,
                "ROUTER_CORE_CONTRACT_ID not configured",
            )),
        ));
    }

    let lookup_name = if state.case_insensitive_routes {
        name.to_ascii_lowercase()
    } else {
        name.clone()
    };

    match state.rpc.get_route(&lookup_name).await {
        Ok(Some(entry)) => Ok((StatusCode::OK, Json(entry))),
        Ok(None) => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new(
                ErrorCode::NotFound,
                format!("route '{name}' not found"),
            )),
        )),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new(ErrorCode::RpcError, e.to_string())),
        )),
    }
}

/// Percent-decodes a route parameter value (e.g. `my%20file.txt` -> `my file.txt`).
///
/// Returns an error message when the input contains a malformed escape
/// sequence (a `%` not followed by two hex digits) or when the decoded bytes
/// are not valid UTF-8.
pub fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("invalid percent-encoding in route parameter".to_string());
            }
            let hi = hex_value(bytes[i + 1]);
            let lo = hex_value(bytes[i + 2]);
            match (hi, lo) {
                (Some(hi), Some(lo)) => {
                    out.push((hi << 4) | lo);
                    i += 3;
                }
                _ => return Err("invalid percent-encoding in route parameter".to_string()),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in route parameter".to_string())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Maps a file extension (without the leading dot, case-insensitive) to a
/// MIME type suitable for the `Content-Type` response header.
#[allow(dead_code)]
pub fn mime_type_for_extension(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "txt" => "text/plain",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

/// Serves a static file's contents with a `Content-Type` header derived from
/// the file extension (e.g. `.json` -> `application/json`).
#[allow(dead_code)]
pub fn static_file_response(path: &str, contents: Vec<u8>) -> impl IntoResponse {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let mime = mime_type_for_extension(ext);
    let mut response = (StatusCode::OK, contents).into_response();
    if let Ok(value) = HeaderValue::from_str(mime) {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response
}

/// Converts a caught panic payload into a 500 `ErrorResponse` so middleware
/// panics surface as a JSON error instead of crashing the server.
#[allow(dead_code)]
pub fn panic_response(payload: &(dyn std::any::Any + Send)) -> (StatusCode, Json<ErrorResponse>) {
    let detail = if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic".to_string()
    };
    error!("Caught panic while handling request: {}", detail);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse::new(
            ErrorCode::InternalError,
            "internal server error",
        )),
    )
}

/// Keep API route lookup validation aligned with router-core's route-name
/// policy. The contract accepts 1–64 ASCII alphanumeric, '-' or '/' bytes.
/// A slash must be percent-encoded by HTTP clients when it appears inside the
/// path parameter so the router still receives it as one name segment.
fn validate_route_name(name: &str) -> Result<(), String> {
    // Tolerate empty path segments (e.g. `//users`) by normalizing them away
    // instead of panicking or rejecting the request outright.
    let normalized = normalize_route_name(name);
    if normalized.is_empty() {
        return Err("route name must not be empty".to_string());
    }
    if normalized.len() > 64 {
        return Err("route name must be at most 64 characters".to_string());
    }
    if normalized
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'/'))
    {
        Ok(())
    } else {
        Err("route name may contain only letters, numbers, '-' and '/'".to_string())
    }
}

/// Collapses repeated slashes and trims leading/trailing slashes so that
/// requests containing empty path segments (e.g. `//users`) are handled
/// gracefully rather than causing a panic during route matching.
fn normalize_route_name(name: &str) -> String {
    name.split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Custom 404 handler, registered as the router fallback (Issue #1734).
///
/// Every request that matches no route, including paths under a nested
/// group, gets a structured `NOT_FOUND` error body instead of axum's empty
/// default 404.
pub async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse::new(
            ErrorCode::NotFound,
            "No route matches the request path",
        )),
    )
}

/// Handles CORS preflight (`OPTIONS`) requests for API routes.
///
/// Returns the appropriate CORS headers so browsers can complete preflight
/// checks without the request falling through to an unhandled route.
#[allow(dead_code)]
pub async fn cors_preflight() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(
        "access-control-allow-origin",
        HeaderValue::from_static("*"),
    );
    headers.insert(
        "access-control-allow-methods",
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        "access-control-allow-headers",
        HeaderValue::from_static("content-type, authorization"),
    );
    headers.insert(
        "access-control-max-age",
        HeaderValue::from_static("86400"),
    );
    (StatusCode::NO_CONTENT, headers)
}

/// Returns whether the given HTTP method is a CORS preflight request.
#[allow(dead_code)]
pub fn is_preflight(method: &Method) -> bool {
    method == Method::OPTIONS
}

#[cfg(test)]
mod route_name_tests {
    use super::{
        is_preflight, mime_type_for_extension, normalize_route_name, percent_decode,
        validate_route_name,
    };
    use axum::http::Method;

    #[test]
    fn percent_decodes_route_parameter() {
        assert_eq!(percent_decode("my%20file.txt").unwrap(), "my file.txt");
        assert_eq!(percent_decode("dex%2Fv1").unwrap(), "dex/v1");
        assert_eq!(percent_decode("plain").unwrap(), "plain");
    }

    #[test]
    fn rejects_invalid_percent_encoding() {
        assert!(percent_decode("bad%2").is_err());
        assert!(percent_decode("bad%zz").is_err());
    }

    #[test]
    fn maps_common_extensions_to_mime_types() {
        assert_eq!(mime_type_for_extension("json"), "application/json");
        assert_eq!(mime_type_for_extension("JSON"), "application/json");
        assert_eq!(mime_type_for_extension("html"), "text/html");
        assert_eq!(mime_type_for_extension("css"), "text/css");
        assert_eq!(mime_type_for_extension("js"), "application/javascript");
        assert_eq!(mime_type_for_extension("txt"), "text/plain");
        assert_eq!(mime_type_for_extension("png"), "image/png");
        assert_eq!(mime_type_for_extension("unknown"), "application/octet-stream");
    }

    #[test]
    fn rejects_empty_route_name() {
        assert!(validate_route_name("").is_err());
    }

    #[test]
    fn rejects_route_name_longer_than_64_bytes() {
        assert!(validate_route_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn rejects_route_name_with_bad_characters() {
        assert!(validate_route_name("oracle?admin").is_err());
    }

    #[test]
    fn accepts_router_core_route_name_characters() {
        assert!(validate_route_name("dex/v1-quote").is_ok());
    }

    #[test]
    fn tolerates_empty_path_segments() {
        assert_eq!(normalize_route_name("//users"), "users");
        assert_eq!(normalize_route_name("/users//"), "users");
        assert_eq!(normalize_route_name("dex//v1-quote"), "dex/v1-quote");
        assert!(validate_route_name("//users").is_ok());
    }

    #[test]
    fn normalizes_trailing_slash_in_route_name() {
        // Trailing slashes are treated as empty segments and trimmed.
        assert_eq!(normalize_route_name("users/"), "users");
        assert_eq!(normalize_route_name("users///"), "users");
        assert_eq!(normalize_route_name("/dex/v1/"), "dex/v1");
        assert!(validate_route_name("users/").is_ok());
    }

    #[test]
    fn rejects_route_names_with_special_characters() {
        // Only ASCII alphanumerics, '-' and '/' are allowed.
        for bad in ["users?admin=1", "users name", "users%20name", "users*", "users#1", "users@v1", "users.v1"] {
            assert!(validate_route_name(bad).is_err(), "expected rejection for {bad}");
        }
    }

    #[test]
    fn rejects_unicode_route_names() {
        // Route names are ASCII-only; Unicode must be rejected rather than
        // silently accepted or mis-matched.
        assert!(validate_route_name("usérs").is_err());
        assert!(validate_route_name("route-🚀").is_err());
        assert!(validate_route_name("路径").is_err());
    }

    #[test]
    fn percent_decode_rejects_invalid_utf8() {
        // %FF is not valid UTF-8 on its own.
        assert!(percent_decode("%ff").is_err());
    }

    #[test]
    fn detects_cors_preflight_requests() {
        assert!(is_preflight(&Method::OPTIONS));
        assert!(!is_preflight(&Method::GET));
        assert!(!is_preflight(&Method::POST));
    }
}

/// Query parameters accepted by `GET /routes` (Issue #1729).
///
/// Parsed with axum's `Query` extractor, which follows
/// `application/x-www-form-urlencoded`: the string is split on `&` and `=`
/// first, then each name and value is percent-decoded and `+` is read as a
/// space. So `q=hello%20world` is `hello world`, and an encoded `%26`, `%3D`
/// or `%25` stays part of the value as `&`, `=` or `%`.
#[derive(Debug, Default, Deserialize)]
pub struct RouteListQuery {
    /// Only return routes whose name contains this text.
    pub q: Option<String>,
}

/// Keeps the routes whose name contains `q` (all routes when `q` is absent
/// or empty). With case-insensitive routing, `q` is lowercased to match the
/// lowercased route names.
fn filter_routes(routes: Vec<String>, q: Option<&str>, case_insensitive: bool) -> Vec<String> {
    match q {
        None | Some("") => routes,
        Some(q) => {
            let q = if case_insensitive {
                q.to_ascii_lowercase()
            } else {
                q.to_string()
            };
            routes
                .into_iter()
                .filter(|route| route.contains(&q))
                .collect()
        }
    }
}

#[utoipa::path(
    get,
    path = "/routes",
    params(
        ("q" = Option<String>, Query, description = "Only return routes whose name contains this text (percent-decoded)"),
    ),
    responses(
        (status = 200, description = "List of routes", body = RouteListResponse),
        (status = 503, description = "Router core contract not configured", body = ErrorResponse),
        (status = 500, description = "RPC error", body = ErrorResponse),
    )
)]
/// GET /routes
///
/// Calls `get_all_routes` on the router-core contract via Soroban RPC and
/// returns the list of registered route names as JSON, optionally filtered
/// by `?q=` (see [`RouteListQuery`]).
pub async fn list_routes(
    State(state): State<AppState>,
    Query(query): Query<RouteListQuery>,
) -> Result<Json<RouteListResponse>, (StatusCode, Json<ErrorResponse>)> {
    if state.router_core_contract_id.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new(
                ErrorCode::InternalError,
                "ROUTER_CORE_CONTRACT_ID not configured",
            )),
        ));
    }

    let routes = state
        .rpc
        .get_all_routes(&state.router_core_contract_id)
        .await
        .map_err(|e| {
            error!("Failed to fetch routes: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(ErrorCode::RpcError, e.to_string())),
            )
        })?;

    let routes = if state.case_insensitive_routes {
        routes
            .into_iter()
            .map(|route| route.to_ascii_lowercase())
            .collect()
    } else {
        routes
    };
    let routes = filter_routes(routes, query.q.as_deref(), state.case_insensitive_routes);

    info!("Returning {} routes", routes.len());
    Ok(Json(RouteListResponse { routes }))
}

#[cfg(test)]
mod query_param_tests {
    use super::{filter_routes, RouteListQuery};
    use axum::{extract::Query, http::Uri};

    fn q(uri: &str) -> Option<String> {
        let uri: Uri = uri.parse().unwrap();
        Query::<RouteListQuery>::try_from_uri(&uri).unwrap().0.q
    }

    #[test]
    fn query_values_are_percent_decoded() {
        assert_eq!(
            q("/routes?q=hello%20world&filter=active").as_deref(),
            Some("hello world")
        );
        assert_eq!(q("/routes?q=hello+world").as_deref(), Some("hello world"));
        assert_eq!(q("/routes?q=a%2Bb").as_deref(), Some("a+b"));
    }

    #[test]
    fn encoded_separators_stay_in_the_value() {
        assert_eq!(q("/routes?q=a%26b%3Dc%25d&x=1").as_deref(), Some("a&b=c%d"));
        assert_eq!(
            q("/routes?filter=active&q=dex%2Fv1").as_deref(),
            Some("dex/v1")
        );
        assert_eq!(q("/routes?q=caf%C3%A9").as_deref(), Some("caf\u{e9}"));
    }

    #[test]
    fn missing_query_means_no_filter() {
        assert_eq!(q("/routes"), None);
        assert_eq!(q("/routes?filter=active"), None);
    }

    #[test]
    fn filter_routes_matches_substrings() {
        let routes = vec![
            "dex/v1".to_string(),
            "dex/v2".to_string(),
            "bridge".to_string(),
        ];
        assert_eq!(filter_routes(routes.clone(), None, false), routes);
        assert_eq!(filter_routes(routes.clone(), Some(""), false), routes);
        assert_eq!(
            filter_routes(routes.clone(), Some("dex"), false),
            vec!["dex/v1", "dex/v2"]
        );
        assert_eq!(
            filter_routes(routes.clone(), Some("DEX"), true),
            vec!["dex/v1", "dex/v2"]
        );
        assert!(filter_routes(routes, Some("DEX"), false).is_empty());
    }
}
