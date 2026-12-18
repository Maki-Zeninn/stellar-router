# router-api-server

Off-chain API server for stellar-router providing transaction simulation and real-time status tracking via WebSocket.

## Features

### Transaction Simulation Endpoint (`/simulate`)

Allows developers to preview transaction outcomes before execution.

**Request:**
```json
POST /simulate
{
  "target": "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
  "function": "transfer",
  "route_details": {
    "name": "swap_route",
    "version": 1,
    "expected_outputs": ["1000000"]
  }
}
```

**Response:**
```json
{
  "success": true,
  "estimated_fees": {
    "base_fee": 100,
    "resource_fee": 1000,
    "total_fee": 1100,
    "surge_multiplier": 100,
    "high_load": false
  },
  "expected_outputs": ["1000000"],
  "route_breakdown": {
    "route_name": "swap_route",
    "version": 1,
    "target_contract": "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
    "function": "transfer"
  },
  "message": "Simulation successful"
}
```

### WebSocket Transaction Status Tracking (`/ws`)

Real-time transaction status updates via WebSocket.

**Subscribe to transaction:**
```json
{
  "action": "subscribe",
  "tx_id": "tx_12345"
}
```

**Status events:**
```json
{
  "msg_type": "status_update",
  "data": {
    "tx_id": "tx_12345",
    "status": "PENDING",
    "timestamp": "2026-04-28T02:38:56Z",
    "message": "Transaction queued"
  }
}
```

**Supported statuses:**
- `PENDING` - Transaction is pending
- `SUBMITTED` - Transaction submitted to network
- `CONFIRMED` - Transaction confirmed on-chain
- `FAILED` - Transaction failed

**Unsubscribe from transaction:**
```json
{
  "action": "unsubscribe",
  "tx_id": "tx_12345"
}
```

## Running

### Prerequisites

- Rust 1.78+
- Soroban RPC endpoint URL
- Router execution contract ID

### Environment Variables

```bash
export LISTEN_ADDR="127.0.0.1:8080"
export SOROBAN_RPC_URL="https://soroban-testnet.stellar.org"
export ROUTER_EXECUTION_CONTRACT_ID="CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4"
```

### Start Server

```bash
cargo run --release -p router-api-server
```

### Docker

```bash
docker build -t router-api-server -f Dockerfile.api .
docker run -p 8080:8080 \
  -e SOROBAN_RPC_URL="https://soroban-testnet.stellar.org" \
  -e ROUTER_EXECUTION_CONTRACT_ID="CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4" \
  router-api-server
```

## API Endpoints

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/health` | GET | Liveness check — always 200 once the process is up; does not depend on the upstream RPC. This is what the Docker/Compose `HEALTHCHECK` probes. |
| `/ready` | GET | Readiness check — 200 if the upstream Soroban RPC is reachable, 503 otherwise. Use this for traffic-admission decisions. |
| `/simulate` | POST | Simulate transaction |
| `/ws` | GET | WebSocket connection for status tracking |

## Route Protection and Observability

### Per-route body limits

The default request body limit is 1 MiB. Override it per path with
`--route-body-limits` / `ROUTE_BODY_LIMITS` (comma-separated `path=size`
entries):

```bash
ROUTE_BODY_LIMITS='/upload=10mb,/simulate=2mb' cargo run -p router-api-server
```

Sizes accept `b`, `kb`/`kib`, `mb`/`mib`, and `gb`/`gib`. Requests over the
configured limit receive `413 Payload Too Large` with a structured JSON error
whose code is `PAYLOAD_TOO_LARGE`.

### Route circuit breakers

Each route gets a circuit breaker with `closed`, `open`, and `half-open`
states. After five consecutive 5xx responses the breaker opens for 30 seconds
and rejects requests with `503 Service Unavailable`, `Retry-After`, and an
error code of `CIRCUIT_OPEN`. Responses include `x-circuit-breaker-state`.
Tune the breaker with `CIRCUIT_BREAKER_FAILURE_THRESHOLD` and
`CIRCUIT_BREAKER_OPEN_SECS`, or disable it with `CIRCUIT_BREAKER_DISABLED=true`.

### Route tracing

Every request emits a `route_match` tracing span with the matched route
pattern, HTTP method, and response status. Incoming W3C `traceparent` headers
are propagated into the span, and `x-trace-id` is returned when present.
Disable spans with `ROUTE_TRACING_DISABLED=true`.

### Deprecated route headers

Configure deprecated routes with `--deprecated-routes` / `DEPRECATED_ROUTES`
(semicolon-separated `path=sunset` entries). Matching responses carry the
standard headers:

```
Deprecation: true
Sunset: Wed, 21 Oct 2026 07:28:00 GMT
Link: <https://docs.example.com/migrate>; rel="deprecation"
Warning: 299 - "This route is deprecated"
```

Routes can also be marked deprecated programmatically with
`AppState::deprecate_route(path, sunset)` or by adding a `DeprecationInfo` to
`AppState::deprecations`.

## Reconnection Handling

The WebSocket client should implement automatic reconnection with exponential backoff:

1. Initial connection attempt
2. On disconnect, wait 1 second before retry
3. Double wait time on each subsequent failure (max 30 seconds)
4. Re-subscribe to previous transaction IDs after reconnection

## Error Handling

### Simulation Errors

- `400 Bad Request` - Missing or invalid parameters
- `500 Internal Server Error` - RPC or contract call failure

### WebSocket Errors

- Invalid JSON in message
- Unknown action type
- Connection timeout (server-side: 5 minutes of inactivity)

## Development

Run tests:
```bash
cargo test -p router-api-server
```

Build release:
```bash
cargo build --release -p router-api-server
```
