# Troubleshooting

Common issues and how to resolve them.

---

## RPC Connection Errors

**Symptom:** `stellar contract invoke` or the metrics exporter fails with a connection
error, timeout, or "endpoint not reachable" message.

**Causes and fixes:**

1. Wrong RPC URL — verify `ROUTER_RPC_URL` points to a live Soroban RPC endpoint.
   - Testnet: `https://soroban-testnet.stellar.org`
   - Mainnet: `https://soroban-mainnet.stellar.org`

2. Network is down — check the [Stellar status page](https://status.stellar.org).

3. Firewall or proxy blocking outbound HTTPS — ensure port 443 is open.

4. Metrics exporter shows no data after startup:
   ```bash
   docker compose logs router-metrics-exporter
   ```
   Look for `scrape error` or `connection refused` lines. Confirm the contract IDs
   are set and the RPC URL is reachable from inside the container.

---

## Contract Not Initialized

**Symptom:** A contract call returns `NotInitialized` or panics with `"not initialized"`.

**Cause:** The contract's `initialize` function has not been called after deployment.

**Fix:** Call `initialize` with the admin address before any other function:

```bash
stellar contract invoke --id <CONTRACT_ID> --network testnet --source admin \
  -- initialize --admin <ADMIN_ADDRESS>
```

That is the full signature for `router-registry` and `router-middleware`. The other
contracts take different or additional arguments:

| Contract | `initialize` arguments |
|---|---|
| router-access | `--super_admin <ADMIN_ADDRESS>` |
| router-core | `--admin <ADMIN_ADDRESS>` (optional `--max_routes <N>`) |
| router-execution | `--admin <ADMIN_ADDRESS> --max_retries <N> --backoff_base_ms <MS> --backoff_multiplier <N>` |
| router-multicall | `--admin <ADMIN_ADDRESS> --max_batch_size <N>` |
| router-quote | `--admin <ADMIN_ADDRESS> --default_fee_bps <BPS>` |
| router-timelock | `--admin <ADMIN_ADDRESS> --min_delay <SECONDS> --max_pending_ops <N>` |

Each contract in the suite requires its own `initialize` call. Deploy and initialize
them in dependency order (see [`docs/deployment.md`](deployment.md)).

**Note:** Calling `initialize` a second time returns `AlreadyInitialized`. This is
expected — it is a guard against accidental re-initialization.

---

## Auth Failures

**Symptom:** A contract call returns `Unauthorized` or `HostError: auth failed`.

**Common causes:**

1. Wrong signer — the `--source` account must match the admin address passed to
   `initialize`. Verify with:
   ```bash
   stellar contract invoke --id <CONTRACT_ID> --network testnet --source admin \
     -- admin
   ```

2. Role not granted — for `router-access`-protected routes, the caller must hold
   the required role. Grant it first:
   ```bash
   stellar contract invoke --id <ACCESS_ID> --network testnet --source admin \
     -- grant_role --admin <ADMIN> --account <CALLER> --role operator
   ```

3. Address is blacklisted — check with `is_blacklisted` and remove the blacklist
   entry with `unblacklist` if needed:
   ```bash
   stellar contract invoke --id <ACCESS_ID> --network testnet --source admin \
     -- is_blacklisted --target <CALLER>

   stellar contract invoke --id <ACCESS_ID> --network testnet --source admin \
     -- unblacklist --caller <ADMIN> --target <CALLER>
   ```

4. Timelock not yet ready — operations queued in `router-timelock` cannot be
   executed before their ETA. Check the operation status and wait for the delay
   to pass.

---

## Docker Setup Problems

**Symptom:** `docker compose run tests` or `docker compose up` fails.

**Common causes and fixes:**

1. Docker daemon not running:
   ```bash
   sudo systemctl start docker
   # or on macOS/Windows: start Docker Desktop
   ```

2. Port conflict — Grafana (3000) or Prometheus (9091) already in use:
   ```bash
   # Check what is using the port
   lsof -i :3000
   # Change the port in docker-compose.yml if needed
   ```

3. Missing environment variables for the metrics stack — copy the example file:
   ```bash
   cp metrics/.env.example metrics/.env
   # Edit metrics/.env and fill in contract IDs
   ```

4. WASM build fails inside the container — the `wasm32-unknown-unknown` target
   may not be installed in the image. Rebuild the image:
   ```bash
   docker compose build --no-cache
   ```

5. Tests fail with `AlreadyInitialized` — each test must use a fresh `Env::default()`
   and register a new contract instance. The Soroban test environment is isolated
   per `Env`, so this should not happen unless a test helper is reusing state.

---

## Build Errors

**`wasm32-unknown-unknown` target not found:**
```bash
rustup target add wasm32-unknown-unknown
```

**`stellar` command not found:**
```bash
cargo install --locked stellar-cli
```

**`cargo build` fails with linker errors on Linux:**
Install the required C toolchain:
```bash
sudo apt-get install build-essential
```

---

## Testnet Account Issues

**`stellar contract deploy` fails with "account not found":**

Fund your testnet account using Stellar Friendbot:
```
https://friendbot.stellar.org/?addr=<YOUR_ADDRESS>
```

Or via the CLI:
```bash
stellar keys fund <ACCOUNT_NAME> --network testnet
```

---

## Route Issues

Common route-related problems, organized by symptom. For the full list of error
codes and their meanings, see [`docs/error-codes.md`](error-codes.md).

### 404 — Route Not Found

**Symptom:** A request returns `404` / `RouteNotFound` even though the route
appears to be registered.

**Causes and fixes:**

1. Route was never registered — confirm the route exists on-chain:
   ```bash
   stellar contract invoke --id <ROUTER_CORE_ID> --network testnet --source admin \
     -- get_route --path /api/v1/users
   ```
   If this returns `None`, register it with `register_route` first.

2. Route registered on a different contract or network — verify `ROUTER_CORE_ID`
   and `--network` match the deployment you are calling.

3. Trailing slash mismatch — `/api/v1/users` and `/api/v1/users/` are distinct
   routes. Register the exact path you intend to call, or normalize paths at the
   edge before forwarding.

4. Route was removed or expired — check `list_routes` and any TTL/expiry settings
   on the route entry.

### Case-Sensitivity Mismatches

**Symptom:** A route registered as `/API/Users` is not matched by `/api/users`,
or vice versa.

**Cause:** Route paths are matched byte-for-byte and are case-sensitive.

**Fix:**

- Register routes using a consistent casing convention (lowercase is recommended).
- Verify the stored path exactly:
  ```bash
  stellar contract invoke --id <ROUTER_CORE_ID> --network testnet --source admin \
    -- list_routes
  ```
- If clients send mixed-case paths, normalize them at the gateway/proxy layer
  before the request reaches the router.

### Middleware Not Firing

**Symptom:** A request succeeds, but expected middleware behaviour (auth checks,
rate limiting, logging, header injection) does not run.

**Causes and fixes:**

1. Middleware not attached to the route — confirm the middleware is registered
   for the route's path/method:
   ```bash
   stellar contract invoke --id <ROUTER_MIDDLEWARE_ID> --network testnet --source admin \
     -- get_middlewares --path /api/v1/users
   ```

2. Middleware ordering — middleware runs in registration order. If an earlier
   middleware short-circuits (e.g. returns early on auth failure), later ones
   never execute. Inspect the order returned by `get_middlewares`.

3. Route matched a different handler — a more specific route may be shadowing
   the one you expect. List all routes and check for overlapping patterns.

4. Middleware disabled or blacklisted — check the middleware's enabled flag and
   any access-control entries in `router-access`.

### OPTIONS Handling

**Symptom:** `OPTIONS` preflight requests return `404` or `405`, or CORS
preflight fails in the browser.

**Causes and fixes:**

1. No `OPTIONS` route registered — the router only matches methods that were
   explicitly registered. Register an `OPTIONS` handler for the path, or handle
   preflight at the gateway/proxy layer:
   ```bash
   stellar contract invoke --id <ROUTER_CORE_ID> --network testnet --source admin \
     -- register_route --path /api/v1/users --method OPTIONS --handler <HANDLER>
   ```

2. Missing CORS headers — ensure the `OPTIONS` response includes
   `Access-Control-Allow-Origin`, `Access-Control-Allow-Methods`, and
   `Access-Control-Allow-Headers` as required by the client.

3. Wildcard routes do not cover `OPTIONS` — a route registered for `GET`/`POST`
   will not answer `OPTIONS` unless a wildcard or explicit `OPTIONS` entry exists.

### Debugging Tips

- **Enable verbose logging** — set `RUST_LOG=debug` (or `trace` for maximum
  detail) before starting the router or exporter:
  ```bash
  RUST_LOG=debug cargo run
  ```
- **Inspect contract logs** — `stellar contract invoke` prints host events and
  diagnostics; add `--verbose` for extra detail on failed invocations.
- **Reproduce with curl** — isolate the router from the client and replay the
  exact request:
  ```bash
  curl -v -X GET http://localhost:8080/api/v1/users
  curl -v -X OPTIONS http://localhost:8080/api/v1/users \
    -H "Origin: http://localhost:3000" \
    -H "Access-Control-Request-Method: POST"
  ```
  Compare the status code and headers against what you expect.
- **Check the error code** — map any returned error to its meaning in
  [`docs/error-codes.md`](error-codes.md) before guessing at a fix.
- **Confirm the deployed state** — `list_routes` and `get_middlewares` reflect
  on-chain state; if they disagree with your config files, the contract was not
  updated or you are pointing at the wrong contract ID.

---

## Getting More Help

- [Stellar Developer Docs](https://developers.stellar.org/docs/build/smart-contracts/overview)
- [Soroban Discord](https://discord.gg/stellardev) — `#soroban` channel
- [GitHub Issues](https://github.com/Maki-Zeninn/stellar-router/issues) — open a bug report
