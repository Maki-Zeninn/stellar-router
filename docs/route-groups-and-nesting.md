# Route Groups and Nesting

`router-core` stores routes in a flat `name → address` map. "Groups" and
"nesting" are naming conventions — not a new data structure — that give
operators a consistent way to organise large route sets and make resolution
patterns predictable for callers.

This document explains the two patterns in use across the suite and shows
concrete CLI examples for each.

---

## 1. Groups — slash-delimited name prefixes

A **group** is any set of routes whose names share a common prefix separated
by a `/`. The router treats the full string (including the slash) as an opaque
key, so `oracle/get_price` and `oracle/get_feed` are independent routes; the
prefix is purely a naming convention.

### Why use groups

- Keeps related routes visually adjacent in `get_all_routes` output.
- Lets middleware be scoped to the group prefix (`oracle/*` in a monitoring
  rule, `amm/swap` as the rate-limited entry point, etc.).
- Makes it obvious from the name alone which subsystem a route belongs to.

### Register a group

```bash
# oracle group — two entry points on the same contract
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name oracle/get_price \
  --address <ORACLE_CONTRACT_ID>

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name oracle/get_feed \
  --address <ORACLE_CONTRACT_ID>

# amm group — two separate DEX contracts
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name amm/swap \
  --address <DEX_A_CONTRACT_ID>

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name amm/liquidity \
  --address <DEX_B_CONTRACT_ID>
```

### Resolve a route in a group

Resolution is the same as for any flat route — pass the full name:

```bash
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- resolve --name oracle/get_price

stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- resolve --name amm/swap
```

### Add a short alias to a group member

A group route can have an alias just like any other route. Register the full
grouped name first, then add the alias:

```bash
# Short alias so callers can use "price" instead of "oracle/get_price"
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- add_alias \
  --caller <ADMIN> \
  --existing_name oracle/get_price \
  --alias_name price

# Resolve via alias
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- resolve --name price
```

### Configure middleware per group member

Middleware operates on exact route names, so configure each member
individually:

```bash
# Rate-limit the swap entry point to 100 calls/hour
stellar contract invoke --id <MIDDLEWARE_ID> --network testnet --source admin \
  -- configure_route \
  --caller <ADMIN> \
  --route amm/swap \
  --max_calls_per_window 100 \
  --window_seconds 3600 \
  --enabled true

# Allow higher throughput for the liquidity query
stellar contract invoke --id <MIDDLEWARE_ID> --network testnet --source admin \
  -- configure_route \
  --caller <ADMIN> \
  --route amm/liquidity \
  --max_calls_per_window 500 \
  --window_seconds 3600 \
  --enabled true
```

### Pause an entire group

There is no group-level pause. Pause each route individually:

```bash
# Pause both oracle routes
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- set_route_paused --caller <ADMIN> --name oracle/get_price --paused true

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- set_route_paused --caller <ADMIN> --name oracle/get_feed --paused true
```

If you need atomic group-level pause, batch the calls through
`router-multicall`:

```bash
stellar contract invoke --id <MULTICALL_ID> --network testnet --source admin \
  -- execute_batch \
  --caller <ADMIN> \
  --calls '[
    {"target": "<CORE_ID>", "function": "set_route_paused", "required": true, "instruction_budget": null, "args": ["<ADMIN>", "oracle/get_price", true]},
    {"target": "<CORE_ID>", "function": "set_route_paused", "required": true, "instruction_budget": null, "args": ["<ADMIN>", "oracle/get_feed", true]}
  ]' \
  --simulate false \
  --store_results false \
  --fail_fast true
```

### Register a group with metadata

Use `register_route` with the `--metadata` flag to tag all members of a group
consistently:

```bash
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name oracle/get_price \
  --address <ORACLE_CONTRACT_ID> \
  --metadata '{"description": "Oracle price feed — spot price", "tags": ["oracle", "price", "read"], "owner": "<ADMIN>"}'

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name oracle/get_feed \
  --address <ORACLE_CONTRACT_ID> \
  --metadata '{"description": "Oracle price feed — historical OHLCV", "tags": ["oracle", "feed", "read"], "owner": "<ADMIN>"}'
```

---

## 2. Nesting — dependency chains between routes

**Nesting** describes a dependency relationship: route B lists route A as a
prerequisite. `router-core` enforces this via its dependency graph — a route
cannot be removed while other routes depend on it, and circular dependencies
are rejected at registration time.

Use nesting when:
- A higher-level route composes two or more lower-level routes (e.g. a
  multi-hop swap route that relies on two AMM routes).
- You want `router-core` to block removal of a base route while dependants are
  still active.
- You want `resolve_with_dependencies` to return the full resolved dependency
  chain in one call.

### Register a dependency chain

```bash
# 1. Register the two leaf routes (no dependencies)
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name amm/leg_a \
  --address <DEX_A_CONTRACT_ID>

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name amm/leg_b \
  --address <DEX_B_CONTRACT_ID>

# 2. Register the composite route that depends on both legs
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route \
  --caller <ADMIN> \
  --name amm/multihop \
  --address <MULTIHOP_CONTRACT_ID>

# 3. Declare the dependency edges
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- set_route_dependencies \
  --caller <ADMIN> \
  --name amm/multihop \
  --deps '["amm/leg_a", "amm/leg_b"]'
```

`amm/leg_a` and `amm/leg_b` now appear in `amm/multihop`'s dependency list.
Attempting to remove either leaf while `amm/multihop` is registered will
return `RouteInUse`.

### Resolve a route with its full dependency chain

`resolve_with_dependencies` returns the target address **and** the resolved
addresses of all transitive dependencies, following the graph up to a depth of
10 (the `MAX_RECURSION_DEPTH` constant):

```bash
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- resolve_with_dependencies --name amm/multihop
```

The response is a map of `route_name → address` covering `amm/multihop`,
`amm/leg_a`, and `amm/leg_b`.

### Inspect dependencies

```bash
# Direct dependencies of a route
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- get_dependencies --name amm/multihop

# Routes that declare amm/leg_a as a dependency (reverse index)
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- get_dependents --name amm/leg_a
```

### Remove a nested route safely

Remove dependants first, then the base route. The router rejects removal of a
route that still has registered dependants:

```bash
# 1. Remove the composite route first
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- remove_route --caller <ADMIN> --name amm/multihop

# 2. Now the leaf routes can be removed safely
stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- remove_route --caller <ADMIN> --name amm/leg_a

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- remove_route --caller <ADMIN> --name amm/leg_b
```

---

## 3. Combined example — grouped and nested

The two patterns compose naturally. Here is a full setup for a DeFi protocol
with an oracle group and a multi-hop AMM route that nests two AMM group
members:

```bash
# ── Oracle group ─────────────────────────────────────────────────────────────

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route --caller <ADMIN> \
  --name oracle/spot --address <ORACLE_ID> \
  --metadata '{"description": "Spot price oracle", "tags": ["oracle", "price"], "owner": "<ADMIN>"}'

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route --caller <ADMIN> \
  --name oracle/twap --address <ORACLE_ID> \
  --metadata '{"description": "TWAP price oracle", "tags": ["oracle", "twap"], "owner": "<ADMIN>"}'

# ── AMM group — leaf routes ───────────────────────────────────────────────────

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route --caller <ADMIN> \
  --name amm/usdc_xlm --address <AMM_USDC_XLM_ID> \
  --metadata '{"description": "USDC-XLM AMM pool", "tags": ["amm", "usdc", "xlm"], "owner": "<ADMIN>"}'

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route --caller <ADMIN> \
  --name amm/xlm_btc --address <AMM_XLM_BTC_ID> \
  --metadata '{"description": "XLM-BTC AMM pool", "tags": ["amm", "xlm", "btc"], "owner": "<ADMIN>"}'

# ── AMM group — composite multi-hop route ────────────────────────────────────

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- register_route --caller <ADMIN> \
  --name amm/usdc_btc_multihop --address <MULTIHOP_ID> \
  --metadata '{"description": "USDC→XLM→BTC two-leg swap", "tags": ["amm", "multihop"], "owner": "<ADMIN>"}'

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- set_route_dependencies --caller <ADMIN> \
  --name amm/usdc_btc_multihop \
  --deps '["amm/usdc_xlm", "amm/xlm_btc"]'

# ── Aliases for convenience ───────────────────────────────────────────────────

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- add_alias --caller <ADMIN> \
  --existing_name oracle/spot --alias_name price

stellar contract invoke --id <CORE_ID> --network testnet --source admin \
  -- add_alias --caller <ADMIN> \
  --existing_name amm/usdc_btc_multihop --alias_name usdc_btc

# ── Verify the setup ─────────────────────────────────────────────────────────

# Resolve via alias
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- resolve --name price

# Full dependency resolution for the multi-hop route
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- resolve_with_dependencies --name amm/usdc_btc_multihop

# List all routes — groups appear together by prefix sort order
stellar contract invoke --id <CORE_ID> --network testnet --source user \
  -- get_all_routes
```

---

## 4. Naming conventions

| Convention | Example | Use when |
|---|---|---|
| `<group>/<name>` | `oracle/get_price` | Grouping routes from the same subsystem |
| `<group>/<subgroup>/<name>` | `amm/v2/swap` | Sub-grouping within a larger namespace |
| Flat name | `oracle` | Single entry point for a simple contract |
| Short alias | `price` | Stable short name for a frequently resolved route |

**Rules:**
- Route names must not be empty or whitespace-only.
- There is no maximum depth for slash nesting — the router treats the full
  string as an opaque key — but keep names readable. Two levels (`group/name`)
  cover most use cases; three (`group/subgroup/name`) are occasionally useful
  for versioned sub-groups (`amm/v2/swap`).
- An alias must not shadow an existing route name.

---

## See also

- [`docs/cookbook.md`](cookbook.md) — end-to-end examples combining multiple contracts
- [`docs/architecture.md`](architecture.md) — contract overview and data flow diagrams
- [`contracts/router-core/src/lib.rs`](../contracts/router-core/src/lib.rs) — `register_route`,
  `set_route_dependencies`, `resolve_with_dependencies`, and `add_alias` entry points
