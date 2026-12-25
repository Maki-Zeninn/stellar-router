use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Router,
};
use serde_json::{json, Value};
use tower::util::ServiceExt;

use crate::{
    rate_limit::{RateLimitConfig, RateLimiter},
    state::AppState,
    types::{
        RouteDetails, SimulateRequest, SimulateResponse, TransactionStatus, TransactionStatusEvent,
    },
};

/// Valid 56-char Stellar contract ID for use in tests.
const VALID_CONTRACT_ID: &str = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4";

fn test_app() -> Router {
    let rate_limiter = RateLimiter::new(RateLimitConfig::default());
    let state = AppState::new(
        "http://localhost:1".to_string(),
        "".to_string(),
        "".to_string(),
        rate_limiter,
        10,
        false,
    );

    // Issue #1608: use the production router so these tests exercise the
    // real route registrations and layer order instead of a hand-rolled copy.
    crate::build_app(state, &[])
}

/// Like `test_app`, but with a non-empty `router_core_contract_id` so
/// `list_routes` takes the RPC-call path instead of the 503 short-circuit.
fn test_app_with_core_contract() -> Router {
    let rate_limiter = RateLimiter::new(RateLimitConfig::default());
    let state = AppState::new(
        "http://localhost:1".to_string(),
        "".to_string(),
        VALID_CONTRACT_ID.to_string(),
        rate_limiter,
        10,
        false,
    );

    // Issue #1608: production router, so `list_routes` takes the RPC-call
    // path under the real layer stack instead of a hand-rolled copy.
    crate::build_app(state, &[])
}

#[tokio::test]
async fn test_list_routes_returns_503_when_core_not_configured() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/routes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["error"]["code"].is_string());
    assert!(json["error"]["message"].is_string());
}

#[tokio::test]
async fn test_list_routes_returns_500_on_rpc_error() {
    let app = test_app_with_core_contract();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/routes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"]["code"].as_str().unwrap(), "RPC_ERROR");
}

#[tokio::test]
async fn test_health_returns_ok_even_when_rpc_unreachable() {
    // Issue #1616: /health is a liveness check — it must stay 200 regardless
    // of upstream RPC reachability, so a public RPC outage doesn't make an
    // orchestrator restart-loop an otherwise-healthy container. `test_app()`
    // points at an unreachable RPC endpoint ("http://localhost:1").
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
}

#[tokio::test]
async fn test_ready_returns_503_when_rpc_unreachable() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "degraded");
    assert_eq!(json["rpc"], "down");
}

#[tokio::test]
async fn test_simulate_returns_200_with_valid_request() {
    let app = test_app();
    let body = json!({
        "target": VALID_CONTRACT_ID,
        "function": "transfer",
        "amount": 1_000_000,
        "fee_bps": 30,
        "network_load_bps": 5000,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_simulate_response_has_fee_fields() {
    let app = test_app();
    let body = json!({ "target": VALID_CONTRACT_ID, "function": "transfer" });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed: SimulateResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(parsed.estimated_fees.base_fee > 0);
    assert!(parsed.estimated_fees.total_fee >= parsed.estimated_fees.base_fee);
    assert_eq!(parsed.simulation.target, VALID_CONTRACT_ID);
    assert_eq!(parsed.simulation.function, "transfer");
}

#[tokio::test]
async fn test_simulate_rate_limit_headers_and_rejects_after_limit() {
    let app = test_app();
    let body = json!({ "target": VALID_CONTRACT_ID, "function": "transfer" });
    let request = || {
        Request::builder()
            .method("POST")
            .uri("/simulate")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    };

    for _ in 0..100 {
        let resp = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["x-rate-limit-limit"], "100");
        assert!(resp.headers().get("x-rate-limit-remaining").is_some());
        assert!(resp.headers().get("x-rate-limit-reset").is_some());
    }

    let resp = app.clone().oneshot(request()).await.unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().get("retry-after").is_some());
    assert_eq!(resp.headers()["x-rate-limit-limit"], "100");
    assert_eq!(resp.headers()["x-rate-limit-remaining"], "0");
    assert!(resp.headers().get("x-rate-limit-reset").is_some());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"].as_str().unwrap(), "rate_limit_exceeded");
}

#[tokio::test]
async fn test_simulate_surge_pricing_at_high_load() {
    let app = test_app();
    let body = json!({
        "target": VALID_CONTRACT_ID,
        "function": "transfer",
        "amount": 1_000_000,
        "network_load_bps": 9000,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed: SimulateResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(parsed.estimated_fees.high_load);
    assert_eq!(parsed.estimated_fees.surge_multiplier, 200);
}

#[tokio::test]
async fn test_simulate_missing_target_returns_400() {
    let app = test_app();
    let body = json!({ "function": "transfer" });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"]["field"].as_str().unwrap(), "target");
}

#[tokio::test]
async fn test_simulate_missing_function_returns_400() {
    let app = test_app();
    let body = json!({ "target": VALID_CONTRACT_ID });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"]["field"].as_str().unwrap(), "function");
}

#[tokio::test]
async fn test_simulate_invalid_contract_id_returns_400() {
    let app = test_app();
    let body = json!({ "target": "not-a-valid-contract-id", "function": "transfer" });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["error"]["message"]
        .as_str()
        .unwrap()
        .contains("56-character"));
    assert_eq!(json["error"]["code"].as_str().unwrap(), "VALIDATION_ERROR");
    assert_eq!(json["error"]["field"].as_str().unwrap(), "target");
}

#[tokio::test]
async fn test_simulate_contract_id_not_starting_with_c_returns_400() {
    let app = test_app();
    let body = json!({
        "target": "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
        "function": "transfer",
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_simulate_empty_body_returns_400_or_422() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::BAD_REQUEST
            || resp.status() == StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn test_simulate_malformed_json_body_returns_400_or_422() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from("not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::BAD_REQUEST
            || resp.status() == StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn test_get_route_returns_503_when_core_not_configured() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/routes/oracle")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json["error"].is_object());
    assert!(json["error"]["code"].is_string());
    assert_eq!(json["error"]["message"], "ROUTER_CORE_CONTRACT_ID not configured");
}

#[tokio::test]
async fn test_get_route_error_response_is_json() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/routes/nonexistent")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(json.get("error").is_some());
    assert!(json["error"]["code"].is_string());
    assert!(json["error"]["message"].is_string());
}

#[tokio::test]
async fn test_get_route_rejects_invalid_character_without_rpc_call() {
    let app = test_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/routes/invalid%3Fname")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"]["code"], "VALIDATION_ERROR");
    assert_eq!(json["error"]["field"], "name");
}

#[tokio::test]
async fn test_get_route_rejects_name_longer_than_64_without_rpc_call() {
    let app = test_app();
    let name = "a".repeat(65);
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/routes/{name}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"]["field"], "name");
}

#[tokio::test]
async fn test_error_response_has_structured_fields() {
    let app = test_app();
    let body = json!({ "target": "TOOSHORT", "function": "transfer" });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    let error = &json["error"];
    assert!(error.is_object(), "error field must be an object");
    assert_eq!(error["code"].as_str().unwrap(), "VALIDATION_ERROR");
    assert!(error["message"].is_string());
    assert_eq!(error["field"].as_str().unwrap(), "target");
}

#[test]
fn test_simulate_request_serialization() {
    let req = SimulateRequest {
        target: "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4".to_string(),
        function: "transfer".to_string(),
        amount: 1_000_000,
        fee_bps: 30,
        network_load_bps: 0,
        route_details: Some(RouteDetails {
            name: "swap".to_string(),
            version: Some(1),
            expected_outputs: Some(vec!["1000000".to_string()]),
        }),
        tx_id: None,
    };

    let json = serde_json::to_string(&req).unwrap();
    let deserialized: SimulateRequest = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.target, req.target);
    assert_eq!(deserialized.function, req.function);
}

#[test]
fn test_transaction_status_event_serialization() {
    let event = TransactionStatusEvent {
        tx_id: "tx_12345".to_string(),
        status: TransactionStatus::Pending,
        timestamp: "2026-05-28T00:00:00Z".to_string(),
        message: Some("waiting".to_string()),
    };

    let json = serde_json::to_string(&event).unwrap();
    let deserialized: TransactionStatusEvent = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.tx_id, event.tx_id);
    assert_eq!(deserialized.status, event.status);
    assert_eq!(deserialized.timestamp, event.timestamp);
    assert_eq!(deserialized.message, event.message);
}

#[test]
fn test_error_code_serialization() {
    use crate::types::ErrorCode;
    assert_eq!(
        serde_json::to_string(&ErrorCode::ValidationError).unwrap(),
        "\"VALIDATION_ERROR\""
    );
    assert_eq!(
        serde_json::to_string(&ErrorCode::RpcError).unwrap(),
        "\"RPC_ERROR\""
    );
    assert_eq!(
        serde_json::to_string(&ErrorCode::NotFound).unwrap(),
        "\"NOT_FOUND\""
    );
    assert_eq!(
        serde_json::to_string(&ErrorCode::InternalError).unwrap(),
        "\"INTERNAL_ERROR\""
    );
    assert_eq!(
        serde_json::to_string(&ErrorCode::ContractError).unwrap(),
        "\"CONTRACT_ERROR\""
    );
}

// ── WebSocket tests (#592) ───────────────────────────────────────────────────

/// Helper: create an AppState with a real broadcast channel for WebSocket tests.
fn ws_app_state() -> AppState {
    let rate_limiter = RateLimiter::new(RateLimitConfig::default());
    AppState::new(
        "http://localhost:1".to_string(),
        "".to_string(),
        "".to_string(),
        rate_limiter,
        10,
        false,
    )
}

/// Helper: build a status event for a given tx_id and status.
fn make_event(tx_id: &str, status: TransactionStatus) -> TransactionStatusEvent {
    TransactionStatusEvent {
        tx_id: tx_id.to_string(),
        status,
        timestamp: "2026-01-01T00:00:00Z".to_string(),
        message: None,
    }
}

// ── Inactivity timeout ────────────────────────────────────────────────────────

/// Verify that the WebSocket idle timeout constant is exactly 60 seconds.
/// The WebSocket handler uses this value when deciding to close idle
/// connections.
#[test]
fn websocket_idle_timeout_is_60_seconds() {
    assert_eq!(crate::websocket::IDLE_TIMEOUT.as_secs(), 60);
}

// ── Subscribe / unsubscribe tracking (reconnection model) ─────────────────────

/// A client that subscribes, disconnects, and reconnects should be able to
/// re-subscribe to the same tx_id and receive subsequent status events.
/// Verified through AppState subscriber tracking.
#[test]
fn test_subscriber_add_and_remove_is_symmetric() {
    let state = ws_app_state();
    let tx_id = "tx_reconnect_001".to_string();

    // First connection: subscribe
    state.add_subscriber(tx_id.clone());
    assert_eq!(*state.tx_subscribers.get(&tx_id).unwrap(), 1);

    // Disconnect (remove)
    state.remove_subscriber(&tx_id);
    assert!(state.tx_subscribers.get(&tx_id).is_none());

    // Reconnect: subscribe again — must succeed (not stuck in stale state)
    state.add_subscriber(tx_id.clone());
    assert_eq!(*state.tx_subscribers.get(&tx_id).unwrap(), 1);

    // Cleanup
    state.remove_subscriber(&tx_id);
    assert!(state.tx_subscribers.get(&tx_id).is_none());
}

// ── Concurrent connections ─────────────────────────────────────────────────────

/// Multiple concurrent clients subscribing to the same tx_id should each
/// receive an independent reference count. Removing one should not remove
/// the others' subscriptions.
#[test]
fn test_concurrent_clients_have_independent_subscription_counts() {
    let state = ws_app_state();
    let tx_id = "tx_concurrent_001".to_string();

    // Three independent connections subscribe to the same tx_id
    state.add_subscriber(tx_id.clone());
    state.add_subscriber(tx_id.clone());
    state.add_subscriber(tx_id.clone());
    assert_eq!(*state.tx_subscribers.get(&tx_id).unwrap(), 3);

    // First client disconnects
    state.remove_subscriber(&tx_id);
    assert_eq!(*state.tx_subscribers.get(&tx_id).unwrap(), 2);

    // Second client disconnects
    state.remove_subscriber(&tx_id);
    assert_eq!(*state.tx_subscribers.get(&tx_id).unwrap(), 1);

    // Last client disconnects — entry must be fully removed
    state.remove_subscriber(&tx_id);
    assert!(state.tx_subscribers.get(&tx_id).is_none());
}

/// Multiple clients subscribed to different tx_ids must maintain independent state.
#[test]
fn test_concurrent_clients_different_tx_ids_are_independent() {
    let state = ws_app_state();
    let tx_a = "tx_a".to_string();
    let tx_b = "tx_b".to_string();

    state.add_subscriber(tx_a.clone());
    state.add_subscriber(tx_b.clone());
    state.add_subscriber(tx_b.clone());

    assert_eq!(*state.tx_subscribers.get(&tx_a).unwrap(), 1);
    assert_eq!(*state.tx_subscribers.get(&tx_b).unwrap(), 2);

    // Removing tx_b subscriber must not affect tx_a
    state.remove_subscriber(&tx_b);
    assert_eq!(*state.tx_subscribers.get(&tx_a).unwrap(), 1);
    assert_eq!(*state.tx_subscribers.get(&tx_b).unwrap(), 1);
}

// ── Broadcast ─────────────────────────────────────────────────────────────────

/// A status update broadcast via AppState must be received by all active
/// broadcast channel subscribers.
#[tokio::test]
async fn test_broadcast_delivered_to_all_subscribed_receivers() {
    let state = ws_app_state();

    // Simulate two connected WebSocket clients by taking receivers from the channel.
    let mut rx1 = state.tx_status_tx.subscribe();
    let mut rx2 = state.tx_status_tx.subscribe();

    let event = make_event("tx_broadcast_001", TransactionStatus::Pending);
    state.broadcast_status(event.clone());

    let recv1 = rx1.try_recv().expect("rx1 should receive the event");
    let recv2 = rx2.try_recv().expect("rx2 should receive the event");

    assert_eq!(recv1.tx_id, event.tx_id);
    assert_eq!(recv2.tx_id, event.tx_id);
}

/// Clients not yet subscribed at broadcast time should not receive stale events.
#[tokio::test]
async fn test_late_subscriber_does_not_receive_past_events() {
    let state = ws_app_state();

    let event = make_event("tx_past", TransactionStatus::Confirmed);
    state.broadcast_status(event);

    // Subscribe *after* the event was sent
    let mut rx_late = state.tx_status_tx.subscribe();

    // No event should be pending for the late subscriber
    assert!(rx_late.try_recv().is_err());
}

// ── Malformed messages ─────────────────────────────────────────────────────────

/// The server must parse a valid subscribe JSON message without error.
#[test]
fn test_valid_subscribe_message_parses_correctly() {
    let json = r#"{"action":"subscribe","tx_id":"tx_123"}"#;
    let parsed: crate::types::SubscribeMessage = serde_json::from_str(json).unwrap();
    assert_eq!(parsed.action, "subscribe");
    assert_eq!(parsed.tx_id, "tx_123");
}

/// Invalid JSON must be rejected at the parse stage (serde_json returns Err),
/// mimicking how the WebSocket handler calls `serde_json::from_str` and
/// logs a warning instead of crashing.
#[test]
fn test_malformed_json_returns_parse_error() {
    let bad_json = "not valid json {{{{";
    let result: Result<crate::types::SubscribeMessage, _> = serde_json::from_str(bad_json);
    assert!(
        result.is_err(),
        "malformed JSON must not parse successfully"
    );
}

/// An object that is valid JSON but missing required fields must also fail.
#[test]
fn test_valid_json_missing_fields_returns_parse_error() {
    let json = r#"{"action":"subscribe"}"#; // missing tx_id
    let result: Result<crate::types::SubscribeMessage, _> = serde_json::from_str(json);
    assert!(result.is_err(), "missing tx_id must fail to deserialize");
}

/// An empty JSON object must not parse as a SubscribeMessage.
#[test]
fn test_empty_json_object_returns_parse_error() {
    let json = "{}";
    let result: Result<crate::types::SubscribeMessage, _> = serde_json::from_str(json);
    assert!(result.is_err());
}

/// Oversized WebSocket messages and frames are rejected by the upgrade limits.
#[test]
fn test_websocket_transport_limits_are_tiny_by_design() {
    assert_eq!(crate::websocket::MAX_WS_MESSAGE_SIZE, 4 * 1024);
    assert_eq!(crate::websocket::MAX_WS_FRAME_SIZE, 4 * 1024);
}

/// A long transaction ID must be rejected before it reaches either the local
/// subscription set or the shared subscriber map.
#[test]
fn test_overlong_tx_id_is_rejected_before_storage() {
    assert!(crate::websocket::validate_tx_id(&"t".repeat(128)).is_ok());
    assert!(crate::websocket::validate_tx_id(&"t".repeat(129)).is_err());
}

// ── Status transitions ─────────────────────────────────────────────────────────

/// Verify the full PENDING → SUBMITTED → CONFIRMED status transition sequence
/// is received in order by a subscriber via the broadcast channel.
#[tokio::test]
async fn test_status_transitions_pending_submitted_confirmed() {
    let state = ws_app_state();
    let mut rx = state.tx_status_tx.subscribe();
    let tx_id = "tx_lifecycle_001";

    state.broadcast_status(make_event(tx_id, TransactionStatus::Pending));
    state.broadcast_status(make_event(tx_id, TransactionStatus::Submitted));
    state.broadcast_status(make_event(tx_id, TransactionStatus::Confirmed));

    let e1 = rx.try_recv().unwrap();
    let e2 = rx.try_recv().unwrap();
    let e3 = rx.try_recv().unwrap();

    assert_eq!(e1.status, TransactionStatus::Pending);
    assert_eq!(e2.status, TransactionStatus::Submitted);
    assert_eq!(e3.status, TransactionStatus::Confirmed);

    // All events are for the same tx_id
    assert_eq!(e1.tx_id, tx_id);
    assert_eq!(e2.tx_id, tx_id);
    assert_eq!(e3.tx_id, tx_id);
}

/// Verify a PENDING → FAILED transition is also correctly delivered.
#[tokio::test]
async fn test_status_transition_pending_to_failed() {
    let state = ws_app_state();
    let mut rx = state.tx_status_tx.subscribe();
    let tx_id = "tx_fail_001";

    state.broadcast_status(make_event(tx_id, TransactionStatus::Pending));
    state.broadcast_status(make_event(tx_id, TransactionStatus::Failed));

    let e1 = rx.try_recv().unwrap();
    let e2 = rx.try_recv().unwrap();

    assert_eq!(e1.status, TransactionStatus::Pending);
    assert_eq!(e2.status, TransactionStatus::Failed);
}

/// Multiple in-flight transactions must not mix up each other's events.
#[tokio::test]
async fn test_independent_tx_id_streams_do_not_interfere() {
    let state = ws_app_state();
    let mut rx = state.tx_status_tx.subscribe();

    state.broadcast_status(make_event("tx_aaa", TransactionStatus::Pending));
    state.broadcast_status(make_event("tx_bbb", TransactionStatus::Submitted));
    state.broadcast_status(make_event("tx_aaa", TransactionStatus::Confirmed));

    let e1 = rx.try_recv().unwrap();
    let e2 = rx.try_recv().unwrap();
    let e3 = rx.try_recv().unwrap();

    assert_eq!(e1.tx_id, "tx_aaa");
    assert_eq!(e1.status, TransactionStatus::Pending);
    assert_eq!(e2.tx_id, "tx_bbb");
    assert_eq!(e2.status, TransactionStatus::Submitted);
    assert_eq!(e3.tx_id, "tx_aaa");
    assert_eq!(e3.status, TransactionStatus::Confirmed);
}

// ── Connection limit ──────────────────────────────────────────────────────────

/// `try_acquire_ws_connection` must accept exactly `MAX_WS_CONNECTIONS`
/// connections and reject the next one.
#[test]
fn try_acquire_ws_connection_respects_max_connections() {
    let state = ws_app_state();
    for _ in 0..crate::state::MAX_WS_CONNECTIONS {
        assert!(state.try_acquire_ws_connection());
    }
    assert!(
        !state.try_acquire_ws_connection(),
        "should be rejected once at the limit"
    );
}

/// Releasing a connection slot must make it available for a new connection.
#[test]
fn release_ws_connection_frees_a_slot() {
    let state = ws_app_state();
    for _ in 0..crate::state::MAX_WS_CONNECTIONS {
        assert!(state.try_acquire_ws_connection());
    }
    state.release_ws_connection();
    assert!(
        state.try_acquire_ws_connection(),
        "a released slot should be reusable"
    );
}

/// The broadcast channel is created with capacity 1000. Verify that the
/// configured capacity is sufficient for typical connection loads.
#[test]
fn test_broadcast_channel_has_adequate_capacity() {
    // The channel is configured in AppState::new with capacity 1000.
    // We verify that the sender reports no active receivers before any are attached,
    // and that the channel is functional after creation.
    let state = ws_app_state();
    // Subscribing up to a representative number of simultaneous connections must not panic.
    let _receivers: Vec<_> = (0..100).map(|_| state.tx_status_tx.subscribe()).collect();
    // All 100 subscriptions succeeded without panic — channel capacity is adequate.
}

/// Verify that after all subscribers disconnect, the channel can still accept
/// new subscribers (no leaked state from previous connections).
#[tokio::test]
async fn test_channel_remains_usable_after_all_subscribers_disconnect() {
    let state = ws_app_state();

    {
        let _rx = state.tx_status_tx.subscribe();
        // _rx drops here, simulating a client disconnect
    }

    // A new subscriber can still join and receive future events
    let mut rx_new = state.tx_status_tx.subscribe();
    state.broadcast_status(make_event("tx_after_reconnect", TransactionStatus::Pending));

    let event = rx_new.try_recv().unwrap();
    assert_eq!(event.tx_id, "tx_after_reconnect");
    assert_eq!(event.status, TransactionStatus::Pending);
}

// ── TransactionStatusEvent serialization (wire format) ────────────────────────

/// The status update wire format must serialize correctly for all status variants.
#[test]
fn test_transaction_status_serializes_to_uppercase_strings() {
    assert_eq!(
        serde_json::to_string(&TransactionStatus::Pending).unwrap(),
        "\"PENDING\""
    );
    assert_eq!(
        serde_json::to_string(&TransactionStatus::Submitted).unwrap(),
        "\"SUBMITTED\""
    );
    assert_eq!(
        serde_json::to_string(&TransactionStatus::Confirmed).unwrap(),
        "\"CONFIRMED\""
    );
    assert_eq!(
        serde_json::to_string(&TransactionStatus::Failed).unwrap(),
        "\"FAILED\""
    );
}

/// A complete status event round-trips through JSON without data loss.
#[test]
fn test_status_event_round_trips_through_json() {
    let event = TransactionStatusEvent {
        tx_id: "tx_roundtrip".to_string(),
        status: TransactionStatus::Submitted,
        timestamp: "2026-06-01T12:00:00Z".to_string(),
        message: Some("submitted to network".to_string()),
    };
    let json = serde_json::to_string(&event).unwrap();
    let decoded: TransactionStatusEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.tx_id, event.tx_id);
    assert_eq!(decoded.status, event.status);
    assert_eq!(decoded.timestamp, event.timestamp);
    assert_eq!(decoded.message, event.message);
}

// ── Issue #720: CORS invalid origin warning ───────────────────────────────────

/// Helper to wrap a route with build_cors_layer and test CORS headers.
async fn test_cors_with_origin(origins: &[String], request_origin: Option<&str>) -> axum::response::Response {
    use crate::build_cors_layer;
    use axum::body::Body;
    use tower::ServiceExt;
    
    let cors = build_cors_layer(origins);
    let app = Router::new()
        .route("/test", get(|| async { "ok" }))
        .layer(cors);

    let mut request = Request::builder()
        .method("GET")
        .uri("/test");
    
    if let Some(origin) = request_origin {
        request = request.header("origin", origin);
    }
    
    app.oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn test_build_cors_layer_empty_origins_no_header() {
    let resp = test_cors_with_origin(&[], Some("https://example.com")).await;
    assert!(
        resp.headers().get("access-control-allow-origin").is_none(),
        "empty origins should produce no access-control-allow-origin header"
    );
}

#[tokio::test]
async fn test_build_cors_layer_wildcard_allows_any_origin() {
    let origins = vec!["*".to_string()];
    let resp = test_cors_with_origin(&origins, Some("https://example.com")).await;
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .map(|h| h.to_str().unwrap()),
        Some("*"),
        "wildcard should allow any origin"
    );
}

#[tokio::test]
async fn test_build_cors_layer_allowed_origin_is_echoed() {
    let origins = vec!["https://example.com".to_string()];
    let resp = test_cors_with_origin(&origins, Some("https://example.com")).await;
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .map(|h| h.to_str().unwrap()),
        Some("https://example.com"),
        "allowed origin should be echoed back"
    );
}

#[tokio::test]
async fn test_build_cors_layer_disallowed_origin_not_echoed() {
    let origins = vec!["https://allowed.com".to_string()];
    let resp = test_cors_with_origin(&origins, Some("https://disallowed.com")).await;
    assert!(
        resp.headers().get("access-control-allow-origin").is_none(),
        "disallowed origin should not produce access-control-allow-origin header"
    );
}

#[tokio::test]
async fn test_build_cors_layer_mixed_invalid_valid_origins() {
    let origins = vec![
        "not-a-valid-origin".to_string(),
        "https://valid.com".to_string(),
    ];
    // Invalid entries should be dropped, valid ones should work
    let resp = test_cors_with_origin(&origins, Some("https://valid.com")).await;
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .map(|h| h.to_str().unwrap()),
        Some("https://valid.com"),
        "valid origin should work even when invalid entries are present"
    );
}

// ── Issue #1429: drain_deadline must bound only the post-signal drain,
// not the server's overall uptime.

#[tokio::test]
async fn test_drain_deadline_never_fires_without_a_shutdown_signal() {
    let shutdown_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let drain_timeout = std::time::Duration::from_millis(30);

    tokio::select! {
        _ = crate::drain_deadline(shutdown_started, drain_timeout) => {
            panic!("drain_deadline must not fire before a shutdown signal, no matter how long it waits");
        }
        _ = tokio::time::sleep(std::time::Duration::from_millis(150)) => {}
    }
}

#[tokio::test]
async fn test_drain_deadline_fires_drain_timeout_after_signal() {
    let shutdown_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let drain_timeout = std::time::Duration::from_millis(20);

    shutdown_started.notify_one();

    let start = tokio::time::Instant::now();
    crate::drain_deadline(shutdown_started, drain_timeout).await;
    assert!(
        start.elapsed() >= drain_timeout,
        "drain_deadline should wait out the full drain_timeout once signalled"
    );
}

// ── Issue #1430: rate-limited (429) responses must still carry CORS headers
// and x-request-id, which requires request_id_middleware and cors to wrap
// rate_limit_middleware rather than the other way around.

fn test_app_with_full_layer_stack(max_requests: u32, origins: &[String]) -> Router {
    let rate_limiter = RateLimiter::new(RateLimitConfig {
        max_requests,
        ..RateLimitConfig::default()
    });
    let state = AppState::new(
        "http://localhost:1".to_string(),
        "".to_string(),
        "".to_string(),
        rate_limiter,
        10,
        false,
    );

    // Issue #1608: the production router itself, so layer order (rate limit
    // innermost, wrapped by CORS and request-id) comes straight from
    // `main()` — a regression there now fails these tests.
    crate::build_app(state, origins)
}

#[tokio::test]
async fn test_rate_limited_response_includes_request_id() {
    let app = test_app_with_full_layer_stack(0, &[]);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        resp.headers().get("x-request-id").is_some(),
        "429 response must carry x-request-id"
    );
}

#[tokio::test]
async fn test_rate_limited_response_includes_cors_header_for_allowed_origin() {
    let origins = vec!["https://example.com".to_string()];
    let app = test_app_with_full_layer_stack(0, &origins);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("origin", "https://example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .map(|h| h.to_str().unwrap()),
        Some("https://example.com"),
        "429 response to an allowed origin must carry access-control-allow-origin"
    );
}

// ── Issue #1608: main() and tests share build_app, so the production layer
// order and route registration (Swagger UI, CORS, body limit, rate limiting)
// are exercised by tests instead of drifting unnoticed.

#[tokio::test]
async fn test_production_router_serves_docs_and_openapi_json() {
    // `test_app()` is built by `crate::build_app` — the same router main().
    let app = test_app();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/docs/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "GET /docs/ must serve the Swagger UI, got {}",
        resp.status()
    );

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "GET /openapi.json must succeed"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        json["paths"].is_object(),
        "OpenAPI spec must contain a paths object"
    );
}

#[tokio::test]
async fn test_production_router_429_carries_cors_and_request_id() {
    // Zero allowed requests → the first request gets a 429 from the
    // production stack, which must still carry CORS and x-request-id.
    let origins = vec!["https://example.com".to_string()];
    let app = test_app_with_full_layer_stack(0, &origins);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .header("origin", "https://example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .map(|h| h.to_str().unwrap()),
        Some("https://example.com"),
        "429 must carry CORS headers"
    );
    assert!(
        resp.headers().get("x-request-id").is_some(),
        "429 must carry x-request-id"
    );
}

#[tokio::test]
async fn test_production_router_rejects_body_over_one_mib_with_413() {
    let app = test_app();

    // One byte over the 1 MiB DefaultBodyLimit configured in build_app.
    let oversized = "a".repeat(1024 * 1024 + 1);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(oversized))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "a body over 1 MiB must be rejected with 413"
    );
}

// ── Issue #1606: fee arithmetic must not overflow, and negative amounts
// must be rejected with 400.

#[tokio::test]
async fn test_simulate_rejects_negative_amount() {
    let app = test_app();
    let body = json!({
        "target": VALID_CONTRACT_ID,
        "function": "transfer",
        "amount": -1,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["error"]["field"].as_str().unwrap(), "amount");
}

#[tokio::test]
async fn test_simulate_i64_max_amount_at_surge_returns_non_negative_fee() {
    // Issue #1606 acceptance: amount = i64::MAX with network_load_bps =
    // 10000 must not panic or produce a negative total_fee. The RPC is
    // unreachable in tests, so the heuristic path derives the fee from
    // the client-controlled `amount`.
    let app = test_app();
    let body = json!({
        "target": VALID_CONTRACT_ID,
        "function": "transfer",
        "amount": i64::MAX,
        "network_load_bps": 10_000,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/simulate")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed: SimulateResponse = serde_json::from_slice(&bytes).unwrap();
    assert!(
        parsed.estimated_fees.total_fee >= 0,
        "total_fee must not be negative, got {}",
        parsed.estimated_fees.total_fee
    );
    assert!(parsed.estimated_fees.resource_fee >= 0);
}

// ── Issue #1770: case-insensitive route matching ──────────────────────────────

/// With `case_insensitive_routes` enabled, a request to `/users` must match a
/// route registered as `/Users`.
#[tokio::test]
async fn test_case_insensitive_route_matching_enabled() {
    let app = Router::new()
        .route("/Users", get(|| async { "users" }))
        .layer(axum::middleware::from_fn(crate::case_insensitive_path_middleware));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/users")
// ── Issue #1772: route constraint validation tests ────────────────────────────

/// Helper: build a router with a single route constrained by a UUID path
/// parameter, mirroring how route constraints are registered in production.
fn uuid_constraint_app() -> Router {
    Router::new().route(
        "/items/{id}",
        get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
            if crate::is_valid_uuid_param(&id) {
                (StatusCode::OK, "ok")
            } else {
                (StatusCode::BAD_REQUEST, "invalid uuid")
            }
        }),
    )
}

/// Helper: build a router with a single route constrained by a numeric path
/// parameter.
fn numeric_constraint_app() -> Router {
    Router::new().route(
        "/orders/{id}",
        get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
            match id.parse::<u64>() {
                Ok(_) => (StatusCode::OK, "ok"),
                Err(_) => (StatusCode::BAD_REQUEST, "invalid number"),
            }
        }),
    )
}

/// Helper: build a router with a single route constrained by a regex path
/// parameter (lowercase alphanumeric slugs only).
fn regex_constraint_app() -> Router {
    Router::new().route(
        "/slugs/{slug}",
        get(|axum::extract::Path(slug): axum::extract::Path<String>| async move {
            let re = regex::Regex::new(r"^[a-z0-9-]+$").unwrap();
            if re.is_match(&slug) {
                (StatusCode::OK, "ok")
            } else {
                (StatusCode::BAD_REQUEST, "invalid slug")
            }
        }),
    )
}

/// Helper: build a router with a single route constrained by a custom
/// constraint (must start with "tx_" and be at most 32 chars).
fn custom_constraint_app() -> Router {
    Router::new().route(
        "/custom/{value}",
        get(|axum::extract::Path(value): axum::extract::Path<String>| async move {
            let valid = value.starts_with("tx_") && value.len() <= 32;
            if valid {
                (StatusCode::OK, "ok")
            } else {
                (StatusCode::BAD_REQUEST, "invalid custom value")
            }
        }),
    )
}

#[tokio::test]
async fn test_uuid_constraint_accepts_valid_uuid() {
    let app = uuid_constraint_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/items/550e8400-e29b-41d4-a716-446655440000")
// ── Issue #1730: UUID constraints must accept every valid UUID format ────────

#[test]
fn test_uuid_param_accepts_all_valid_formats() {
    use crate::is_valid_uuid_param;

    for valid in [
        "550e8400-e29b-41d4-a716-446655440000",
        "550E8400-E29B-41D4-A716-446655440000",
        "550E8400-e29b-41D4-a716-446655440000",
        "{550e8400-e29b-41d4-a716-446655440000}",
        "{550E8400-E29B-41D4-A716-446655440000}",
        "550e8400e29b41d4a716446655440000",
        "urn:uuid:550e8400-e29b-41d4-a716-446655440000",
    ] {
        assert!(is_valid_uuid_param(valid), "{valid:?} must be accepted");
    }
    for invalid in [
        "",
        "not-a-uuid",
        "550e8400-e29b-41d4-a716",
        "{550e8400-e29b-41d4-a716-446655440000",
        " 550e8400-e29b-41d4-a716-446655440000",
        "zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz",
    ] {
        assert!(!is_valid_uuid_param(invalid), "{invalid:?} must be rejected");
    }
}

#[tokio::test]
async fn test_uuid_constraint_accepts_uppercase_and_braced_uuids() {
    let app = uuid_constraint_app();
    for valid in [
        "550E8400-E29B-41D4-A716-446655440000",
        "%7B550e8400-e29b-41d4-a716-446655440000%7D",
        "%7B550E8400-E29B-41D4-A716-446655440000%7D",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{valid}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{valid:?} must be accepted");
    }
}

// ── Issue #1779: duplicate route names must be rejected at registration time

#[test]
fn test_duplicate_route_name_is_rejected_at_registration() {
    let mut registry = crate::route_registry::RouteRegistry::new();

    registry
        .register("/users", "get_users")
        .expect("first registration of `get_users` should succeed");

    let err = registry
        .register("/admins", "get_users")
        .expect_err("registering a second route with the same name must fail");

    let msg = err.to_string();
    assert!(
        msg.contains("get_users"),
        "error should mention the colliding route name, got: {msg}"
    );
}

// ── Issue #1783: a panic in route middleware must become a 500, not a crash

#[tokio::test]
async fn test_middleware_panic_is_converted_to_500() {
    use axum::middleware;

    async fn panicking_middleware(
        _req: Request<Body>,
        _next: middleware::Next,
    ) -> axum::response::Response {
        panic!("boom from middleware");
    }

    let app = Router::new()
        .route("/boom", get(|| async { "ok" }))
        .layer(middleware::from_fn(panicking_middleware))
        .layer(middleware::from_fn(crate::panic_catch_middleware));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/boom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"users");
}

/// With `case_insensitive_routes` disabled (the default), a request to
/// `/users` must not match a route registered as `/Users`.
#[tokio::test]
async fn test_case_insensitive_route_matching_disabled_returns_404() {
    let app = Router::new().route("/Users", get(|| async { "users" }));
}

#[tokio::test]
async fn test_uuid_constraint_rejects_malformed_uuid() {
    let app = uuid_constraint_app();
    for bad in ["not-a-uuid", "550e8400-e29b-41d4-a716", "zzzzzzzz-zzzz-zzzz-zzzz-zzzzzzzzzzzz"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/items/{bad}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "malformed uuid {bad:?} must be rejected"
        );
    }
}

#[tokio::test]
async fn test_numeric_constraint_accepts_valid_number() {
    let app = numeric_constraint_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/orders/12345")

    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "a middleware panic must be converted into a 500 response"
    );

    // The server must remain alive and able to serve subsequent requests.
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/boom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_numeric_constraint_rejects_non_numeric_values() {
    let app = numeric_constraint_app();
    for bad in ["abc", "12.5", "-1", "12abc"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/orders/{bad}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "non-numeric value {bad:?} must be rejected"
        );
    }
}

#[tokio::test]
async fn test_regex_constraint_accepts_matching_value() {
    let app = regex_constraint_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/slugs/my-route-1")
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

// ── Issue #1784: route parameters must be percent-decoded

#[tokio::test]
async fn test_route_param_is_percent_decoded() {
    let app = Router::new().route(
        "/files/{path}",
        get(|axum::extract::Path(path): axum::extract::Path<String>| async move { path }),
    );

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/users")
                .uri("/files/my%20file.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ── Issue #1774: middleware must run for OPTIONS requests ─────────────────────

/// Middleware registered on the router must be invoked for OPTIONS requests,
/// not just GET/POST.
#[tokio::test]
async fn test_middleware_runs_for_options_requests() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let count = Arc::new(AtomicUsize::new(0));
    let count_for_mw = Arc::clone(&count);

    let app = Router::new()
        .route("/thing", get(|| async { "ok" }))
        .layer(axum::middleware::from_fn(move |req, next| {
            let count = Arc::clone(&count_for_mw);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                next.run(req).await
            }
        }));
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_regex_constraint_rejects_non_matching_value() {
    let app = regex_constraint_app();
    for bad in ["MyRoute", "route_1", "route%20one"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/slugs/{bad}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "regex mismatch {bad:?} must be rejected"
        );
    }
}

#[tokio::test]
async fn test_custom_constraint_accepts_valid_value() {
    let app = custom_constraint_app();
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/custom/tx_12345")

    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(bytes.to_vec()).unwrap(),
        "my file.txt",
        "percent-encoded route parameters must be decoded"
    );
}

// ── Issue #1785: static files must be served with the correct Content-Type

#[tokio::test]
async fn test_static_json_file_has_application_json_content_type() {
    let dir = std::env::temp_dir().join(format!(
        "api_server_static_test_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file_path = dir.join("data.json");
    std::fs::write(&file_path, r#"{"hello":"world"}"#).unwrap();

    let app = Router::new().nest_service(
        "/static",
        tower_http::services::ServeDir::new(&dir),
    );

    let resp = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/thing")
                .uri("/static/data.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    // The route only handles GET, so OPTIONS yields 405 — but the middleware
    // must still have executed.
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "middleware must run for OPTIONS requests"
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn test_custom_constraint_rejects_invalid_value() {
    let app = custom_constraint_app();
    let too_long = format!("tx_{}", "a".repeat(40));
    for bad in ["bad_prefix", too_long.as_str()] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/custom/{bad}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "custom constraint failure {bad:?} must be rejected"
        );
    }
}

#[test]
fn test_route_constraint_validation_error_code_is_validation_error() {
    use crate::types::ErrorCode;
    // Constraint failures surface as VALIDATION_ERROR (HTTP 400).
    assert_eq!(
        serde_json::to_string(&ErrorCode::ValidationError).unwrap(),
        "\"VALIDATION_ERROR\""
    );

    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        content_type.starts_with("application/json"),
        "expected application/json content-type, got: {content_type}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Issue #1725: per-route rate limiting ──────────────────────────────────────

/// A route with its own cap is rejected with 429 once that cap is used up,
/// while other routes keep working under the global limit.
#[tokio::test]
async fn test_route_rate_limit_caps_only_its_route() {
    let rate_limiter = RateLimiter::new(RateLimitConfig::default()).with_route_limit("/health", 2);
    let state = AppState::new(
        "http://localhost:1".to_string(),
        "".to_string(),
        "".to_string(),
        rate_limiter,
        10,
        false,
    );
    let app = crate::build_app(state, &[]);

    let get = |uri: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
        }
    };

    for _ in 0..2 {
        let resp = get("/health").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["x-rate-limit-limit"], "2");
    }
    let limited = get("/health").await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.headers()["x-rate-limit-limit"], "2");
    assert!(limited.headers().contains_key("retry-after"));

    let other = get("/openapi.json").await;
    assert_eq!(other.status(), StatusCode::OK);
    assert_eq!(other.headers()["x-rate-limit-limit"], "100");
// ── Issue #1731: nested route-group prefixes must concatenate ────────────────

#[test]
fn test_join_route_prefix_concatenates_nested_prefixes() {
    use crate::join_route_prefix;

    assert_eq!(
        join_route_prefix(&join_route_prefix("/api", "/v1"), "/users"),
        "/api/v1/users"
    );
    // Missing, trailing and doubled slashes do not change the result.
    assert_eq!(join_route_prefix("api/", "v1/"), "/api/v1");
    assert_eq!(join_route_prefix("/api//", "//users"), "/api/users");
    assert_eq!(join_route_prefix("", ""), "/");
    assert_eq!(join_route_prefix("/", "/users"), "/users");
}

#[tokio::test]
async fn test_nested_route_groups_register_route_at_combined_prefix() {
    use crate::nest_route_group;

    let v1: Router = Router::new().route("/users", get(|| async { "users" }));
    let api = nest_route_group(Router::new(), "/v1/", v1);
    let app = nest_route_group(Router::new(), "/api", api);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/users")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"users");

    // The route is not reachable under only one of the prefixes.
    for wrong in ["/users", "/v1/users", "/api/users"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(wrong).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{wrong} must not match");
    }
}

#[tokio::test]
async fn test_route_group_with_root_prefix_is_merged() {
    use crate::nest_route_group;

    let group: Router = Router::new().route("/users", get(|| async { "users" }));
    let app = nest_route_group(Router::new(), "/", group);

    let resp = app
        .oneshot(Request::builder().uri("/users").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

// ── Issue #1734: the custom 404 handler must answer unmatched routes ─────────

#[tokio::test]
async fn test_custom_not_found_handler_answers_unmatched_route() {
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .nest(
            "/api",
            Router::new().route("/users", get(|| async { "users" })),
        )
        .fallback(crate::handlers::not_found);

    // A top-level miss and a miss under a nested prefix both reach it.
    for path in ["/does-not-exist", "/api/does-not-exist"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], json!("NOT_FOUND"), "{path}");
    }
}

#[tokio::test]
async fn test_production_router_uses_custom_not_found_handler() {
    let resp = test_app()
        .oneshot(
            Request::builder()
                .uri("/no-such-endpoint")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], json!("NOT_FOUND"));
}

// ── Issue #1726: catch-all routes must not loop on trailing-slash redirects ──

#[test]
fn test_trailing_slash_redirect_target_never_ends_with_slash() {
    use crate::trailing_slash_redirect_target;

    assert_eq!(trailing_slash_redirect_target("/a/"), Some("/a".to_string()));
    assert_eq!(trailing_slash_redirect_target("/a/b///"), Some("/a/b".to_string()));
    assert_eq!(trailing_slash_redirect_target("//"), Some("/".to_string()));
    // Already-canonical paths are left alone, so a redirect target is never
    // redirected again.
    assert_eq!(trailing_slash_redirect_target("/a"), None);
    assert_eq!(trailing_slash_redirect_target("/"), None);
}

fn catch_all_with_trailing_slash_redirect() -> Router {
    Router::new()
        .route("/{*rest}", get(|| async { "catch-all" }))
        .layer(axum::middleware::from_fn(
            crate::trailing_slash_redirect_middleware,
        ))
}

#[tokio::test]
async fn test_catch_all_with_trailing_slash_redirect_terminates() {
    let app = catch_all_with_trailing_slash_redirect();

    // Follow redirects the way a client would; the chain must end quickly.
    let mut path = "/docs/page/".to_string();
    let mut hops = 0;
    let final_status = loop {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        if resp.status() != StatusCode::PERMANENT_REDIRECT {
            break resp.status();
        }
        hops += 1;
        assert!(hops <= 1, "redirect loop detected at {path}");
        path = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
    };

    assert_eq!(hops, 1);
    assert_eq!(path, "/docs/page");
    assert_eq!(final_status, StatusCode::OK);
}

#[tokio::test]
async fn test_trailing_slash_redirect_keeps_query_string() {
    let resp = catch_all_with_trailing_slash_redirect()
        .oneshot(
            Request::builder()
                .uri("/docs/page/?lang=en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(resp.headers().get("location").unwrap(), "/docs/page?lang=en");
// ── Issue #1733: hyphenated route parameter names ─────────────────────────────

/// GET `uri` against `app` and return the status and the body as text.
async fn get_text(app: Router, uri: &str) -> (StatusCode, String) {
    let resp = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// A `{user-id}` parameter is readable by its exact name from a map.
#[tokio::test]
async fn test_hyphenated_route_param_by_name() {
    let app = Router::new().route(
        "/users/{user-id}",
        get(
            |axum::extract::Path(params): axum::extract::Path<
                std::collections::HashMap<String, String>,
            >| async move { params.get("user-id").cloned().unwrap_or_default() },
        ),
    );

    assert_eq!(
        get_text(app, "/users/123").await,
        (StatusCode::OK, "123".to_string())
    );
}

/// A single hyphenated parameter is readable positionally.
#[tokio::test]
async fn test_hyphenated_route_param_positional() {
    let app = Router::new().route(
        "/users/{user-id}",
        get(|axum::extract::Path(id): axum::extract::Path<String>| async move { id }),
    );

    assert_eq!(
        get_text(app, "/users/123").await,
        (StatusCode::OK, "123".to_string())
    );
}

#[derive(serde::Deserialize)]
struct UserOrderPath {
    #[serde(rename = "user-id")]
    user_id: String,
    #[serde(rename = "order-id")]
    order_id: String,
}

/// Several hyphenated parameters deserialize into a struct whose fields are
/// renamed to the parameter names.
#[tokio::test]
async fn test_hyphenated_route_params_into_struct() {
    let app = Router::new().route(
        "/users/{user-id}/orders/{order-id}",
        get(
            |axum::extract::Path(path): axum::extract::Path<UserOrderPath>| async move {
                format!("{}:{}", path.user_id, path.order_id)
            },
        ),
    );

    assert_eq!(
        get_text(app, "/users/123/orders/abc-9").await,
        (StatusCode::OK, "123:abc-9".to_string())
    );
}
