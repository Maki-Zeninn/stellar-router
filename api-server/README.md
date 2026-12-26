# router-api-server

Off-chain API server for stellar-router providing transaction simulation and real-time status tracking via WebSocket.

## Features

### Response compression middleware

HTTP responses are served through `tower-http` `CompressionLayer` with
content-negotiation based on the client's `Accept-Encoding` header. Supported
encodings are **gzip**, **br** (Brotli), and **deflate**. The layer only
compresses compressible content types and skips small/already-compressed
payloads, reducing bandwidth for JSON route/simulation responses without
changing response bodies.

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
export IP_ALLOWED_IPS="127.0.0.1,10.0.0.1"   # optional allow list (empty = allow all)
export IP_DENIED_IPS="192.168.0.1"          # optional deny list (empty = none)
```

### IP Access Control

Set `IP_ALLOWED_IPS` / `--ip-allowed` to restrict access to specific client
IPs. Set `IP_DENIED_IPS` / `--ip-denied` to always deny specific IPs (the
deny list wins). Requests from non-allowed IPs are rejected with `403
Forbidden`. With neither list configured, every client is allowed.

### Custom Error Pages

Custom error pages can be registered for any HTTP status code (for
example 404 or 500) via `CustomErrorPages::set`. A middleware then serves
the registered page for every response with that status. The standard
JSON `ErrorResponse` pages for 404 and 500 are installed by default.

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

### Route parameters

Parameter names may contain hyphens, e.g. `/users/{user-id}` (Issue #1733).
`Path<String>` reads a single parameter by position, and
`Path<HashMap<String, String>>` keys each value by its exact name
(`params["user-id"]`). To read hyphenated names into a struct, rename the
field, because a Rust field `user_id` does not match the name `user-id`:

```rust
#[derive(serde::Deserialize)]
struct UserPath {
    #[serde(rename = "user-id")]
    user_id: String,
}
```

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
