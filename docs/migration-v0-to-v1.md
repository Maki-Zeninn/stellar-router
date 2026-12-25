# Migration Guide: v0.x to v1.0

This guide helps you upgrade from `stellar-router` v0.x to v1.0. It covers breaking
changes, before/after examples, and the main features introduced in v1.0.

> Scope: this guide focuses on the on-chain router contracts and the `api-server`
> (router-api-server) that ships with this repository.

## Breaking Changes

### 1. Explicit initialization and admin-gated mutations
- **v0.x:** Contracts were often used with implicit admin assumptions or ad-hoc setup.
- **v1.0:** Every contract must be initialized once. Mutating operations require the
  configured admin (or authorized role where applicable).

**Impact:** calls will fail with `NotInitialized` / `Unauthorized` until you initialize
and pass the correct caller.

### 2. Route registration API shape (router-core)
- **v0.x:** route registration was loosely typed around `(name, address)`.
- **v1.0:** `register_route` is admin-gated and validates route names/addresses.
  Routes are stored as structured entries (address, name, paused, metadata, TTL).

**Impact:** client code must pass the caller/admin and handle validation errors.

### 3. Route name validation and normalization rules
- **v1.0:** route names are validated (non-empty, length-limited, allowed characters).
  The API server normalizes paths (collapses empty segments) and can optionally match
  route names case-insensitively.

**Impact:** names that previously "worked by accident" (empty segments, invalid chars)
are rejected or normalized.

### 4. Versioned registry entries (router-registry)
- **v0.x:** a single address per name was common.
- **v1.0:** registry entries are versioned `(name, version)` with deprecation support and
  `get_latest` / constrained lookup helpers.

**Impact:** registration requires a version; lookups should use `get_latest` or an explicit
version.

### 5. Error handling is structured
- **v1.0:** contracts use typed error enums; the API server returns structured JSON errors:

```json
{ "error": { "code": "VALIDATION_ERROR", "message": "...", "field": "target" } }
```

**Impact:** update clients to read `error.code` instead of matching raw strings.

### 6. API server configuration via CLI/env
- **v1.0:** the API server is configured with explicit flags/env vars (RPC URL, contract
  IDs, rate limits, timeouts, CORS). Defaults are safe (CORS off, rate limiting on).

**Impact:** deployments must set required env vars (notably `SOROBAN_RPC_URL` and
`ROUTER_CORE_CONTRACT_ID` for route endpoints).

## Before / After Examples

### Registering and resolving a route (router-core)

**v0.x (conceptual):**
```rust
// Pseudocode / v0.x style
router.register_route("swap", swap_contract_address);
let addr = router.resolve("swap");
```

**v1.0:**
```rust
// Soroban contract call (CLI example)
stellar contract invoke --id <ROUTER_CORE_ID> --network testnet --source admin -- \
  initialize --admin <ADMIN_ADDRESS>

stellar contract invoke --id <ROUTER_CORE_ID> --network testnet --source admin -- \
  register_route --caller <ADMIN_ADDRESS> --name swap --address <SWAP_CONTRACT_ID>

stellar contract invoke --id <ROUTER_CORE_ID> --network testnet -- \
  resolve --name swap
```

### Fetching a route via the API server

**v0.x:** no standardized route-lookup HTTP endpoint.

**v1.0:**
```bash
# List routes (requires ROUTER_CORE_CONTRACT_ID)
curl -s http://localhost:8080/routes

# Get a single route (name is percent-decoded and validated)
curl -s http://localhost:8080/routes/swap
```

Example response:
```json
{
  "address": "C...",
  "name": "swap",
  "paused": false,
  "updated_by": "G..."
}
```

### Simulating a transaction via the API server

**v0.x:** ad-hoc simulation calls.

**v1.0:**
```bash
curl -s -X POST http://localhost:8080/simulate \
  -H 'content-type: application/json' \
  -d '{
    "target": "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
    "function": "transfer",
    "amount": 1000000,
    "network_load_bps": 5000
  }'
```

**v1.0 response (shape):**
```json
{
  "success": true,
  "estimated_fees": {
    "base_fee": 100,
    "resource_fee": 1000,
    "total_fee": 1100,
    "surge_multiplier": 100,
    "high_load": false,
    "fee_estimated": true
  },
  "simulation": { "target": "C...", "function": "transfer", "would_succeed": true },
  "message": "Simulation successful"
}
```

### Handling errors

**v0.x:**
```text
"route not found"
```

**v1.0:**
```json
{
  "error": {
    "code": "NOT_FOUND",
    "message": "route 'swap' not found"
  }
}
```

## New Features in v1.0

- **Versioned route registry** with deprecation metadata and constrained lookups.
- **Access control** (roles/blacklist) and **timelocked** admin operations.
- **Route metadata & tags** for discovery (`/routes`, `/routes/{name}`).
- **Middleware support** (rate limiting, logging/call tracking) and pause controls.
- **Quote / multicall / execution** helper contracts for batched and estimated calls.
- **API server** with:
  - `POST /simulate` (real RPC simulation with heuristic fallback),
  - `GET /routes` and `GET /routes/{name}` (percent-decoded names),
  - WebSocket `/ws` for tx status updates,
  - rate limiting, CORS controls, request IDs, and configurable timeouts.
- **Observability**: Prometheus metrics exporter and Grafana dashboards.
- **Operational docs**: deployment, troubleshooting, security, and runbooks.

## Migration Checklist

1. Upgrade contract WASMs and (re)deploy in dependency order (see `docs/deployment.md`).
2. Call `initialize` for each contract with the correct admin/parameters.
3. Re-register routes using the v1.0 `register_route` signature and naming rules.
4. Update clients to:
   - pass admin/authorized caller addresses,
   - use versioned registry lookups,
   - parse structured JSON errors from the API server.
5. Configure the API server env vars (`SOROBAN_RPC_URL`, `ROUTER_EXECUTION_CONTRACT_ID`,
   `ROUTER_CORE_CONTRACT_ID`, rate limits/CORS/timeouts as needed).
6. Verify with a smoke test: `GET /health`, `GET /ready`, `GET /routes`, `POST /simulate`.

## See Also

- [Architecture](architecture.md)
- [Deployment](deployment.md)
- [API Reference](api-reference.md)
- [Troubleshooting](troubleshooting.md)
- [Error Codes](error-codes.md)
