# Changelog

All notable changes to this project will be documented in this file.

The format is based on Keep a Changelog and this project adheres to Semantic Versioning.

## [Unreleased]

### Added
- `router-core`: routes can now be registered with an optional TTL via `register_route_with_ttl`. `resolve()` returns `RouteExpired` once the current ledger exceeds a route's expiry, `get_all_routes()` excludes expired routes, and `extend_route_ttl` lets the admin extend a route's TTL before it expires. `get_route_expiry` returns a route's expiry ledger, if any. Routes registered without a TTL remain permanent.
- `router-access`: blacklist entries can now include an optional `reason` and an `expires_at` timestamp. Expired blacklist entries are treated as not blacklisted.
- `router-registry`: `ContractEntry` includes an optional `deprecation_reason` and the `deprecate()` API accepts an optional reason which is emitted in the `contract_deprecated` event.
- `router-registry`: new `RegistryError::InvalidHealthFn = 12` variant, returned by `register_with_check` when `health_fn` is not in the documented allow-list. Closes #828.
- `metrics/alerts.yml`: example Prometheus alerting rules for circuit breaker opens, high failure/error rates, and high request volume.

### Changed
- Documentation: added a top-level `CHANGELOG.md` following Keep a Changelog format.
- `docs/cookbook.md`: added Section 2 — "Route Groups and Nested Dependencies" with end-to-end CLI examples for slash-delimited name groups, the dependency graph, alias shortcuts, dependency inspection, and safe nested-route removal. Existing sections renumbered 3–6. Closes #1763.

### Added
- `.github/RELEASE_NOTES_TEMPLATE.md`: Markdown template for GitHub release notes covering highlights, breaking changes, new features, bug fixes, security changes, deprecations, WASM artifact checksums, and upgrade guide. Used by maintainers when drafting releases. Closes #1761.
- `docs/route-groups-and-nesting.md`: dedicated guide covering route groups (slash-delimited name prefixes), nested dependency chains, combined group-and-nesting patterns, middleware scoping per group member, batch pause via multicall, and naming conventions. Closes #1763.
- **BREAKING:** `router-registry`: `register_with_check`'s parameter order changed from `(env, caller, name, version, address, health_fn)` to `(env, caller, name, address, version, health_fn)`, matching `register`'s existing `(name, address, version)` order. Previously `register_with_check` transposed `address` and `version` relative to `register`, despite being documented as behaving identically plus one trailing argument — a footgun for any caller/binding that passes arguments positionally. Update all call sites accordingly.
- **BREAKING:** Removed deprecated route APIs that are no longer supported. Consumers still calling these entry points must migrate to the supported replacements: use `register_route` (with optional TTL via `register_route_with_ttl`) instead of the deprecated route registration entry points, and `resolve` instead of the deprecated resolution helpers. Deprecated aliases and wrappers have been deleted outright rather than kept as forwarding shims, so any remaining references will fail to compile and should be updated to the current API surface.

### Security
- `router-registry`: `register_with_check` now restricts `health_fn` to a fixed allow-list of conventionally side-effect-free symbols — `health` or `ping` — and rejects any other symbol with the new `InvalidHealthFn` error *before* dispatching any cross-contract call. Previously, `try_invoke_contract` was invoked on the target address with an arbitrary admin-supplied symbol, allowing an admin (operator error, compromised key, or misleading naming on the target) to trigger state-mutating entry points on the registered contract during what was meant to be a passive liveness probe. The doc comment on `register_with_check` is updated with explicit security notes covering the invariant.

## [0.3.0] - 2024-11-15

### Added
- `router-execution`: execution pipeline with simulation, retries, and fee estimation
- `router-quote`: read-only quote preview contract for expected output, fees, and route details
- `router-middleware`: circuit breaker functionality with auto-recovery
- `router-middleware`: call logging with configurable retention
- `router-core`: route metadata support (description, tags, owner)
- `router-core`: route aliasing system
- `router-core`: route scoring and best route selection
- `metrics`: Prometheus/OpenTelemetry metrics exporter

### Changed
- `router-core`: admin() now panics on uninitialized contract instead of returning Result
- `router-middleware`: admin() now panics on uninitialized contract instead of returning Result

### Fixed
- `router-middleware`: rate limit state no longer written when route is disabled before commit
- `router-middleware`: call log retention now correctly enforces maximum entries

## [0.2.0] - 2024-09-20

### Added
- `router-middleware`: rate limiting per route with configurable windows
- `router-middleware`: global and per-route enable/disable controls
- `router-middleware`: pre_call and post_call hooks
- `router-timelock`: delayed execution queue for sensitive operations
- `router-multicall`: batch multiple cross-contract calls in one transaction
- `router-core`: pause/unpause controls at global and per-route level
- `router-core`: total_routed counter
- Integration tests for cross-contract interactions

### Changed
- `router-core`: route removal now cleans up dangling aliases
- Event naming convention: all events now use past tense verbs in snake_case

## [0.1.0] - 2024-07-10

### Added
- `router-core`: central dispatcher with route registration and resolution
- `router-registry`: versioned contract address registry with deprecation support
- `router-access`: role-based access control with blacklisting
- Basic event emission for all route operations
- Docker Compose setup for local development
- Comprehensive unit test suite for all contracts
- README with architecture diagrams and usage examples

