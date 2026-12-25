# stellar-router [![CI](https://github.com/Maki-Zeninn/stellar-router/actions/workflows/ci.yml/badge.svg)](https://github.com/Maki-Zeninn/stellar-router/actions/workflows/ci.yml) [![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE) [![Language: Rust](https://img.shields.io/badge/language-Rust-orange.svg)](https://www.rust-lang.org/) [![Minimum Rust Version](https://img.shields.io/badge/rust-1.88%2B-blue.svg)](https://www.rust-lang.org/) <!-- [![crates.io](https://img.shields.io/crates/v/stellar-router.svg)](https://crates.io/crates/stellar-router) (not yet published) -->

A modular cross-contract routing infrastructure suite for Stellar/Soroban.

## Overview

`stellar-router` provides a complete set of infrastructure primitives for building
composable, upgradeable, and access-controlled multi-contract systems on Soroban.

### System Architecture

```mermaid
graph TD
    %% User/External Interaction
    User([User / Client Application])
    API[API Server]
    Metrics[Metrics Exporter]

    %% Core Components
    subgraph "On-Chain Infrastructure (Soroban)"
        Core[router-core]
        Registry[router-registry]
        Access[router-access]
        Middleware[router-middleware]
        Timelock[router-timelock]
        Multicall[router-multicall]
        Execution[router-execution]
        Quote[router-quote]
    end

    %% External Systems
    RPC[Stellar RPC Node]
    Prometheus[(Prometheus / Grafana)]

    %% Connections
    User --> API
    API --> RPC
    RPC <--> Core
    
    %% Internal Dependency/Flow
    Core -->|lookup address| Registry
    Core -->|verify permissions| Access
    Core -->|pre/post call hooks| Middleware
    Timelock -->|execute queued admin calls| Core
    
    Execution -->|resolve routes| Core
    Quote -->|simulate flow| Execution
    
    Multicall -->|batch resolution| Core
    
    %% Monitoring Flow
    Metrics -->|poll contract state| RPC
    Metrics -->|expose metrics| Prometheus
    API -.->|query for dashboards| Prometheus
    
    %% Styling
    style Core fill:#f9f,stroke:#333,stroke-width:4px
    style Registry fill:#dfd,stroke:#333
    style Access fill:#dfd,stroke:#333
    style Middleware fill:#ffd,stroke:#333
    style Timelock fill:#ffd,stroke:#333
    style Execution fill:#ddf,stroke:#333
    style Quote fill:#ddf,stroke:#333
```

### Route Resolution Flow

```mermaid
sequenceDiagram
    participant User as Caller
    participant Core as router-core
    participant Registry as router-registry
    participant Access as router-access
    participant MW as router-middleware
    participant Target as Target Contract

    User->>Core: resolve(route_name)
    Core->>Access: check_auth(caller, route)
    Access-->>Core: authorized
    Core->>MW: pre_call(route_name)
    MW-->>Core: ok (rate limit check)
    Core->>Registry: get_latest(route_name)
    Registry-->>Core: address: v2.1.0
    Core-->>User: address
    
    Note over User, Target: Optional Execution Flow
    User->>Target: call(params)
    Core->>MW: post_call(route_name)
    MW-->>Core: log event
```

## Contracts

| Contract | Description |
|---|---|---|
| `router-common` | Shared types, errors, events, and serialization helpers |
| `router-core` | Central dispatcher, route registration/resolution, pause controls |
| `router-registry` | Versioned contract address registry with deprecation support |
| `router-access` | Role-based access control, blacklisting, and role admins |
| `router-middleware` | Rate limiting, route enable/disable, and call event logging |
| `router-timelock` | Delayed execution queue for sensitive configuration changes |
| `router-multicall` | Batch multiple cross-contract calls in one transaction |
| `router-quote` | Configurable fee-based quote calculation and best-route selection |
| `router-execution` | Execution coordination, retry policy, and execution event tracking |

## Roadmap

See [ROADMAP.md](ROADMAP.md) for the public roadmap of planned route feature
development, including short-term goals (next 3 months), long-term goals (next
12 months), and feature prioritization.

## Architecture

### router-core
The entry point for all routing. Maintains a name → address mapping and resolves
contract addresses by route name. Supports pause controls at both the global and
per-route level. Emits events on every resolution.

#### Route registration API (router-core)

Registering a route is an admin-only operation (`caller` must be the initialized
admin). Route names must be 1–64 characters and may contain only ASCII letters,
numbers, `-`, and `/`.

```rust
// Initialize the router (once).
client.initialize(&admin, &Some(max_routes));

// Register a permanent route (no TTL).
client.register_route(
    &admin,
    &String::from_str(&env, "dex/v1-swap"),
    &swap_contract_address,
    &Some(RouteMetadata {
        description: String::from_str(&env, "Primary swap route"),
        tags: vec![&env, String::from_str(&env, "dex")],
        owner: admin.clone(),
    }),
);

// Resolve a route name to its contract address.
let target = client.resolve(&String::from_str(&env, "dex/v1-swap"));

// Register a route that expires after 10_000 ledgers.
client.register_route_with_ttl(
    &admin,
    &String::from_str(&env, "promo/swap"),
    &promo_contract_address,
    &Some(10_000),
);
```

- `register_route(caller, name, address, metadata)` — register a permanent
  route. Fails with `RouteAlreadyExists` (duplicate name/alias), `InvalidRouteName`,
  `InvalidMetadata`, `InvalidAddress` (zero address), or `TooManyRoutes`.
- `register_route_with_ttl(caller, name, address, ttl_ledgers)` — register a
  route that expires after `ttl_ledgers` (or permanent when `None`). An expired
  route makes `resolve` return `RouteExpired`.
- `update_route(caller, name, new_address)` / `remove_route(caller, name)` —
  admin-managed lifecycle; `remove_route` also clears aliases, score, and
  dependency edges (and refuses with `RouteInUse` if dependents exist).
- `register_routes_batch(caller, routes, fail_fast)` — batch registration with
  per-item success/failure reporting (`fail_fast` validates all-or-nothing
  before applying).

See `docs/api-reference.md` for the full function surface and error codes, and
`types/route-config.d.ts` for TypeScript type definitions of the route config
objects.

### router-registry
A versioned address book. Each entry is keyed by `(name, version)`. Versions must
increase monotonically. Old versions can be deprecated, and `get_latest` always
returns the newest non-deprecated entry.

### router-access
Role-based access control with three tiers:
- **Super admin** — can do everything
- **Role admin** — can grant/revoke a specific named role
- **Role members** — hold a named role

Addresses can be blacklisted to prevent them from being granted any role.

### router-middleware
Pre/post call hooks for any route. Supports:
- Per-route rate limiting (max calls per time window)
- Global enable/disable toggle
- Per-route enable/disable
- Call event logging via `pre_call` / `post_call`

### router-timelock
A delay queue for sensitive router changes (e.g. upgrading a registry entry).
Each queued operation records a target contract, the function to call on it, and
the arguments to pass. Operations must wait a configurable minimum delay before
they can be executed; `execute` performs the queued cross-contract call.
Operations can be cancelled before execution.

**Enforcement:** the delay is only enforced if the timelock contract is the
admin of the target contract. If the target's admin is a plain account, that
account can bypass the timelock by calling the target directly. To make the
timelock a real on-chain control, set the timelock contract address as the
admin of `router-core` (and any other contract whose admin functions should be
delayed), then queue admin calls through the timelock.

### router-multicall
Batches multiple cross-contract calls into a single transaction. Each call can be
marked `required` (failure aborts the batch) or optional (failure is tracked but
does not abort). Returns a `BatchSummary` with success/failure counts.

**Access Model:** `execute_batch` is a public function — any authenticated address
can call it, not just the admin. This is intentional: `router-multicall` is designed
as a public batching service where any caller can batch their own cross-contract
calls to reduce round-trips. The admin role is only used for configuration (e.g.,
setting `max_batch_size`).

### router-quote
Quote calculation and route comparison. Provides configurable fee-based quote
calculations and best-route selection for comparing multiple liquidity routes.

Key features:
- **Configurable fee_bps per route** — each route can have its own fee in basis
  points (1 bps = 0.01%). Falls back to a configurable default fee if no
  route-specific fee is set. Replaces the old hardcoded 1% fee.
- **`get_quote(request)`** — calculates a single quote with the route's configured
  `fee_bps`, returning `amount_out`, `fee_amount`, and `fee_bps` used.
- **`get_quotes(requests)`** — calculates quotes for multiple routes at once.
- **`get_best_quote(requests)`** — calls `get_quotes()` internally and returns the
  single `QuoteResponse` with the highest `amount_out`. Useful for automatic
  route comparison and selection.

## Getting Started

### Prerequisites

| Tool | Install |
|---|---|
| Rust (stable) | `curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \| sh` |
| wasm32 target | `rustup target add wasm32-unknown-unknown` |
| Stellar CLI | `cargo install --locked stellar-cli` |
| Docker (optional) | [docs.docker.com](https://docs.docker.com/get-docker/) |

### Quick Start (Docker)

The fastest way to get a working environment with no local Rust install:

```bash
git clone https://github.com/Maki-Zeninn/stellar-router.git
cd stellar-router

# Run all unit tests
docker compose run tests

# Build WASM contract artifacts (output → ./artifacts/)
docker compose run wasm

# Start metrics stack (exporter + Prometheus + Grafana)
docker compose up
```

Grafana is available at http://localhost:3000 (admin / admin).
Prometheus is available at http://localhost:9091.

### Manual Setup

```bash
git clone https://github.com/Maki-Zeninn/stellar-router.git
cd stellar-router
```

### Build

```bash
cargo build
```

### Test

Run all unit tests across the contract workspace and off-chain crates:
```bash
make test-all
```

Run integration tests on Stellar testnet:
```bash
# Quick start
./scripts/run-integration-tests.sh

# Or manually
cargo test --manifest-path integration-tests/Cargo.toml --test integration_tests -- --ignored --test-threads=1 --nocapture
```

See [integration-tests/tests/README.md](integration-tests/tests/README.md) for detailed integration test documentation.

Check formatting and linting across the root workspace and off-chain crates:
```bash
make fmt-check
make lint
```

### Build for Deployment (WASM)

```bash
cargo build --target wasm32-unknown-unknown --release
```

WASM files will be output to:
```
target/wasm32-unknown-unknown/release/router_core.wasm
target/wasm32-unknown-unknown/release/router_registry.wasm
target/wasm32-unknown-unknown/release/router_access.wasm
target/wasm32-unknown-unknown/release/router_middleware.wasm
target/wasm32-unknown-unknown/release/router_timelock.wasm
target/wasm32-unknown-unknown/release/router_multicall.wasm
```

## Deployment

Deploy contracts to testnet in dependency order:

```bash
# 1. Deploy registry
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_registry.wasm \
  --network testnet --source <your-account>

# 2. Deploy access
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_access.wasm \
  --network testnet --source <your-account>

# 3. Deploy middleware
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_middleware.wasm \
  --network testnet --source <your-account>

# 4. Deploy timelock
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_timelock.wasm \
  --network testnet --source <your-account>

# 5. Deploy multicall
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_multicall.wasm \
  --network testnet --source <your-account>

# 6. Deploy core
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_core.wasm \
  --network testnet --source <your-account>

# 7. Deploy execution (depends on router-core)
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_execution.wasm \
  --network testnet --source <your-account>

# 8. Deploy quote last (depends on router-execution)
stellar contract deploy \
  --wasm target/wasm32-unknown-unknown/release/router_quote.wasm \
  --network testnet --source <your-account>
```

### Metrics Exporter Deployment

After deploying contracts, set up the metrics exporter to monitor them:

```bash
cd metrics

# Configure contract IDs
export ROUTER_CORE_CONTRACT_ID="<your-core-contract-id>"
export ROUTER_MIDDLEWARE_CONTRACT_ID="<your-middleware-contract-id>"
export ROUTER_REGISTRY_CONTRACT_ID="<your-registry-contract-id>"

# Run the exporter
cargo run --release

# Or use Docker Compose (includes Prometheus + Grafana)
docker compose up -d
```

See [`metrics/README.md`](metrics/README.md) for full deployment instructions.

## Example Usage

### Register a contract in the router

```bash
# Initialize router-core
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- initialize --admin <ADMIN_ADDRESS>

# Register an oracle contract as a route
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN_ADDRESS> \
  --name oracle \
  --address <ORACLE_CONTRACT_ID>

# Resolve the oracle address
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- resolve --name oracle
```

### Set up rate limiting via middleware

```bash
stellar contract invoke --id <MIDDLEWARE_ID> --network testnet --source admin \
  -- configure_route \
  --caller <ADMIN_ADDRESS> \
  --route "oracle/get_price" \
  --max_calls_per_window 100 \
  --window_seconds 3600 \
  --enabled true
```

### Queue a timelock operation

For the delay to be enforced, the timelock contract must be the admin of the
target contract. For example, transfer `router-core`'s admin to the timelock:

```bash
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- transfer_admin \
  --caller <ADMIN_ADDRESS> \
  --new_admin <TIMELOCK_ID>
```

Then queue an admin call (here, `update_route` on `router-core`) through the
timelock:

```bash
# 1. Queue the operation (delay = 86400 seconds = 24 hours).
#    `function` is the target contract function to invoke and `args` are its
#    arguments, in order.
stellar contract invoke --id <TIMELOCK_ID> --network testnet --source admin \
  -- queue \
  --proposer <ADMIN_ADDRESS> \
  --description "upgrade oracle to v2" \
  --target <CORE_ID> \
  --function update_route \
  --args '["<TIMELOCK_ID>", "oracle", "<NEW_ORACLE_ADDRESS>"]' \
  --delay 86400

# 2. Wait for the delay to pass (24 hours on testnet)

# 3. Execute the operation after the ETA — this invokes
#    router-core.update_route with the queued arguments
stellar contract invoke --id <TIMELOCK_ID> --network testnet --source admin \
  -- execute \
  --caller <ADMIN_ADDRESS> \
  --op_id <OP_ID_FROM_QUEUE>

# Or cancel it before execution
stellar contract invoke --id <TIMELOCK_ID> --network testnet --source admin \
  -- cancel \
  --caller <ADMIN_ADDRESS> \
  --op_id <OP_ID_FROM_QUEUE>
```

## Troubleshooting

**`cargo build` fails with `wasm32-unknown-unknown` target not found**
```bash
rustup target add wasm32-unknown-unknown
```

**`stellar contract deploy` fails with "account not found"**
Fund your testnet account using [Stellar Friendbot](https://friendbot.stellar.org/?addr=<YOUR_ADDRESS>).

**Metrics exporter shows no data**
- Verify the contract IDs are correct and the contracts are initialized.
- Check that `ROUTER_RPC_URL` points to a live Soroban RPC endpoint.
- Run `docker compose logs router-metrics-exporter` to see scrape errors.

**Tests fail with "AlreadyInitialized"**
Each test must use a fresh `Env::default()` and register a new contract instance. The Soroban test environment is isolated per `Env`, so this should not happen unless a test helper is reusing state.

## FAQ

**What is Soroban?**
Soroban is the smart contract platform built into the Stellar network, designed for
predictable performance and low fees. See the [official docs](https://developers.stellar.org/docs/build/smart-contracts/overview) for more.

**Do I need to deploy every contract?**
No. `router-core` is the only required contract — it handles route registration and
resolution. The others are optional enhancements:
- `router-registry` — only needed if you want versioned contract address management
- `router-access` — only needed if you want role-based access control
- `router-middleware` — only needed if you want rate limiting or call hooks
- `router-timelock` — only needed if you want delayed execution of config changes
  (set it as the admin of the contracts whose admin calls should be delayed)
- `router-multicall` — only needed if you want to batch multiple calls in one transaction

**Can I use just one contract from this suite?**
Yes. Each contract is independently deployable and usable. They are designed to
complement each other but have no hard dependencies between them. You can deploy
only the contracts that fit your use case.

**What network should I use for development?**
Use the Stellar **testnet**. It is a public network that mirrors mainnet behaviour
but uses test tokens with no real value, so you can deploy and iterate freely without
any cost. You can fund a testnet account using the
[Stellar Friendbot](https://developers.stellar.org/docs/learn/fundamentals/networks).
Only move to **mainnet** when your contracts are fully tested and audited.

## API Server

```bash
cd api-server
cargo run --bin router-api-server -- \
  --rpc-url https://soroban-testnet.stellar.org \
  --execution-contract-id <EXECUTION_CONTRACT_ID> \
  --router-core-contract-id <ROUTER_CORE_CONTRACT_ID>
```

- `HANDLER_TIMEOUT_SECS` (default `30`): global handler timeout (returns `504`).
- `ROUTE_TIMEOUTS`: per-route overrides for `GET /routes/:name`, e.g. `dex=5,health=1`.
- `CASE_INSENSITIVE_ROUTES=true`: enable case-insensitive route matching.

### Route debug CLI

```bash
cd api-server
cargo run --bin route-debug -- --api-url http://127.0.0.1:8080 list
cargo run --bin route-debug -- --api-url http://127.0.0.1:8080 show dex
cargo run --bin route-debug -- match "//files/my%20file.txt" --pattern "/files/{name}"
```

### Migration guide

See [`docs/migration-v0-to-v1.md`](docs/migration-v0-to-v1.md) for upgrading from v0.x to v1.0.

## License

MIT

## Handsoff notes

<!-- handsoff-issue-1328 -->
- #1328: refactor(router-middleware): public view-function naming inconsistently omits the get_ prefix used by most other read-only functions
<!-- handsoff-issue-1329 -->
- #1329: docs(router-multicall): module-level Events list omits `call_failed` and under-documents `call_result`'s payload

<!-- handsoff-issue-1330 -->
- #1330: testing(router-multicall): no test verifies execute_batch succeeds when calls.len() exactly equals max_batch_size

<!-- handsoff-issue-1331 -->
- #1331: security(router-multicall): `simulate=true` is documented as "dry-run mode" but invoked calls execute for real and their state changes are permanently persisted

<!-- handsoff-issue-1332 -->
- #1332: docs(router-multicall): crate-level doc claims the contract batches "read calls" only, but execute_batch supports arbitrary state-mutating calls

<!-- handsoff-issue-1279 -->
- #1279: bug(router-core): register_routes_batch fail_fast prevalidation contains an unreachable AlreadyExists check

<!-- handsoff-issue-1280 -->
- #1280: perf(router-core): register_routes_batch's fail_fast duplicate-name check is O(n²) via Vec::contains

<!-- handsoff-issue-1281 -->
- #1281: refactor(router-core): validate_metadata hardcodes 256/5 instead of the MAX_METADATA_DESCRIPTION_LEN/MAX_METADATA_TAGS constants

<!-- handsoff-issue-1282 -->
- #1282: bug(router-core): set_scoring_weights and set_max_routes are the only admin setters that emit no event
<!-- handsoff-issue-1275 -->
- #1275: refactor(router-common): is_whitespace_only has zero callers anywhere in the 9-contract workspace

<!-- handsoff-issue-1276 -->
- #1276: testing(router-common): generic key-typed helpers (get_admin, set_admin, require_initialized, require_uninitialized, StorageHelper) are only ever tested with CommonDataKey

<!-- handsoff-issue-1277 -->
- #1277: refactor(router-common): BatchResult::has_failures / BatchCallResult::has_failures are never called anywhere, including by router-common's own tests

<!-- handsoff-issue-1278 -->
- #1278: bug(router-core): update_route does not validate against the zero address unlike register_route
