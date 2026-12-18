use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::{error, info};

use crate::{
    state::AppState,
    types::{
        ErrorCode, ErrorResponse, FeeEstimate, HealthResponse, RouteEntryResponse,
        RouteListResponse, SimulateRequest, SimulateResponse, SimulationDetail, TransactionStatus,
        TransactionStatusEvent,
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
/// dependency on the upstream Soroban RPC. For RPC reachability, see
/// `/ready`.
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
/// for container liveness.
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

/// Builds a 400 `ErrorResponse` for a request validation failure.
fn bad_request(message: impl Into<String>, field: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::with_field(
            ErrorCode::ValidationError,
            message,
            field,
        )),
    )
}

/// Validates the `/simulate` request fields.
///
/// Split out of `simulate` so the handler stays small: each rule is
/// checked in its own `if`, and every failure maps to a 400 with a
/// field-specific message.
fn validate_simulate_request(
    req: &SimulateRequest,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    if req.target.is_empty() || req.function.is_empty() {
        return Err(bad_request("target and function are required", "target"));
    }
    if req.target.len() != 56 || !req.target.starts_with('C') {
        return Err(bad_request(
            "target must be a 56-character Stellar contract ID starting with C",
            "target",
        ));
    }
    if req.amount < 0 {
        return Err(bad_request(
            "amount must be a non-negative integer",
            "amount",
        ));
    }
    Ok(())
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
    if let Err(err) = validate_simulate_request(&req) {
        return Err(err);
    }

    info!(target = %req.target, function = %req.function, "simulating transaction");

    // The optional `tx_id` lets the caller watch the simulation outcome
    // through the `/ws` status stream.
    let tx_id = req.tx_id.clone().filter(|id| !id.is_empty());
    if let Some(id) = &tx_id {
        state.broadcast_status(status_event(
            id,
            TransactionStatus::Pending,
            "simulation started",
        ));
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

    if let Some(id) = &tx_id {
        let (status, message) = if breakdown.would_succeed {
            (TransactionStatus::Confirmed, "simulation successful")
        } else {
            (
                TransactionStatus::Failed,
                "simulation indicates transaction would fail",
            )
        };
        state.broadcast_status(status_event(id, status, message));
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
        },
        simulation: SimulationDetail {
            target: req.target,
            function: req.function,
            would_succeed: breakdown.would_succeed,
            diagnostics: breakdown.diagnostics,
        },
        message: if breakdown.would_succeed {
            "Simulation successful".to_string()
        } else {
            "Simulation indicates transaction would fail".to_string()
        },
    }))
}

/// Builds a `TransactionStatusEvent` stamped with the current Unix time.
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
    // Route name resolution is split into small steps: percent-decode,
    // normalize, then validate. Each step reports its own failure.
    let name = match resolve_route_name(&name) {
        Ok(name) => name,
        Err(message) => {
            return Err(bad_request(message, "name"));
        }
    };

    // Same guard as `list_routes`: fail fast with a clear 503 instead of
    // sending a pointless RPC request with an empty contract ID.
    if state.router_core_contract_id.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new(
                ErrorCode::InternalError,
                "ROUTER_CORE_CONTRACT_ID not configured",
            )),
        ));
    }

    match state.rpc.get_route(&name).await {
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

/// Percent-decodes a route parameter value (e.g. `my%20file.txt` ->
/// `my file.txt`).
///
/// Returns an error message when the input contains a malformed escape
/// sequence (a `%` not followed by two hex digits) or when the decoded
/// bytes are not valid UTF-8.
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

/// Collapses repeated slashes and trims leading/trailing slashes so that
/// requests containing empty path segments are handled gracefully.
fn normalize_route_name(name: &str) -> String {
    name.split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Validates a route name against router-core's policy: 1–64 ASCII
/// alphanumeric, '-' or '/' bytes.
fn validate_route_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("route name must not be empty".to_string());
    }
    if name.len() > 64 {
        return Err("route name must be at most 64 characters".to_string());
    }
    if name
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'/'))
    {
        Ok(())
    } else {
        Err("route name may contain only letters, numbers, '-' and '/'".to_string())
    }
}

/// Resolves a raw route parameter into a validated route name.
fn resolve_route_name(raw: &str) -> Result<String, String> {
    let decoded = percent_decode(raw)?;
    let normalized = normalize_route_name(&decoded);
    validate_route_name(&normalized)?;
    Ok(normalized)
}

#[utoipa::path(
    get,
    path = "/routes",
    responses(
        (status = 200, description = "List of routes", body = RouteListResponse),
        (status = 503, description = "Router core contract not configured", body = ErrorResponse),
        (status = 500, description = "RPC error", body = ErrorResponse),
    )
)]
/// GET /routes
///
/// Calls `get_all_routes` on the router-core contract via Soroban RPC and
/// returns the list of registered route names as JSON.
pub async fn list_routes(
    State(state): State<AppState>,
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

    let routes = match state
        .rpc
        .get_all_routes(&state.router_core_contract_id)
        .await
    {
        Ok(routes) => routes,
        Err(e) => {
            error!("Failed to fetch routes: {}", e);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(ErrorCode::RpcError, e.to_string())),
            ));
        }
    };

    info!("Returning {} routes", routes.len());
    Ok(Json(RouteListResponse { routes }))
}
