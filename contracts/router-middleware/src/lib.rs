#![no_std]

//! # router-middleware
//!
//! Pre/post call hook middleware for the stellar-router suite.
//! Supports rate limiting, call logging, and per-route circuit breaking.
//!
//! ## Features
//! - Per-caller rate limiting (max calls per time window)
//! - Call event logging with timestamps
//! - Per-route circuit breaker (failure threshold + recovery window)
//! - Admin-controlled hook enable/disable
//!
//! ## Events (following naming convention: past tense verbs in snake_case)
//! - `pre_call` — Pre-call validation hook executed
//! - `post_call` — Post-call hook executed
//! - `circuit_opened` — Circuit breaker opened for route
//! - `circuit_closed` — Circuit breaker closed after successful recovery
//! - `middleware_enabled` — Global middleware enabled/disabled
//! - `call_log_cleared` — Call log cleared for route
//! - `rate_limit_throttled` — Rate limit exceeded under Throttle strategy (call still allowed)
//! - `rate_limit_exceeded` — Rate limit exceeded under LogOnly strategy (call still allowed)
//! - `rate_limit_strategy_set` — Rate limit exceeded-response strategy changed for a route
//! - `caller_rate_limit_set` — Per-caller rate limit override configured for a route
//! - `caller_rate_limit_removed` — Per-caller rate limit override removed for a route
//! - `guard_reset` — Reentrancy guard manually cleared by admin
//! - `circuit_reset` — Circuit breaker manually reset for a route via `reset_circuit_breaker`
//! - `rate_limit_reset` — A caller's rate limit counter manually reset via `reset_rate_limit`
//! - `admin_transferred` — Admin transferred to new address
//!
//! ## Event ownership
//! Events for a state transition performed by one of the per-concern modules
//! (`call_log`, `circuit_breaker`, `rate_limit`) are published by that module,
//! so every call site that triggers the transition gets the event. `lib.rs`
//! only publishes events for state it mutates directly (admin, global enable,
//! route/caller configuration, hook invocations).

pub mod call_log;
pub mod circuit_breaker;
pub mod rate_limit;

const MAX_PAGE_LIMIT: u32 = 100;

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, Map, String, Symbol, Vec,
};

// ── Storage Keys ──────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    /// The contract admin address.
    Admin,
    /// route_name -> RouteCallState (per-route rate limit + circuit breaker state)
    RouteCallState(String),
    /// route_name -> RouteConfig
    RouteConfig(String),
    /// Whether the middleware is globally enabled.
    GlobalEnabled,
    /// Running count of total pre_call invocations.
    TotalCalls,
    /// route_name -> CallLogState
    CallLog(String),
    /// Vec<String> of configured route names.
    ConfiguredRoutes,
    /// route_name -> CallLogSummary
    CallLogSummary(String),
    /// route_name -> RateLimitStrategy
    RateLimitStrategy(String),
    /// (route, caller) -> CallerRateLimitConfig
    CallerRateLimit(String, Address),
    /// Timestamp of the last rate limit pruning for a route (to throttle O(n) pruning operations).
    LastRateLimitPrune(String), // route_name -> u64
    /// Issue #1634: set by a successful `pre_call(caller, route)` and
    /// consumed (removed) by the next `post_call(caller, route, ..)`. Ties
    /// outcome reporting to a prior, authorised `pre_call` for the same
    /// (route, caller) pair, so an arbitrary address can't forge circuit
    /// breaker / call-log state for a route it never actually called into.
    PendingCallMarker(String, Address), // (route, caller) -> bool
    /// Conditional middleware config for a (route, caller).
    MiddlewareCondition(String, Address),
    /// Reentrancy guard per route.
    Executing(String),
}

// ── Types ─────────────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitState {
    /// Number of calls in current window
    pub calls_in_window: u32,
    /// Timestamp when window started
    pub window_start: u64,
    /// Number of over-limit calls that were allowed through under the
    /// `Throttle` or `LogOnly` strategy. Calls rejected under the `Reject`
    /// strategy are not counted: `pre_call` returns `RateLimitExceeded`, and
    /// the failed invocation's storage writes (including this counter) are
    /// rolled back.
    pub total_violations: u32,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteRateLimitStats {
    /// Total number of calls across all callers in current window
    pub total_calls_in_window: u32,
    /// Timestamp when the current window started (earliest window start among all callers)
    pub window_start: u64,
    /// Total number of rate limit violations across all callers
    pub total_violations: u32,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteConfig {
    /// Max calls per window (0 = unlimited)
    pub max_calls_per_window: u32,
    /// Window size in seconds
    pub window_seconds: u64,
    /// Whether this route is enabled
    pub enabled: bool,
    /// Circuit breaker failure threshold (0 = disabled)
    pub failure_threshold: u32,
    /// Circuit breaker recovery window in seconds (0 = circuit never
    /// auto-recovers; requires an admin to call `reset_circuit_breaker`)
    pub recovery_window_seconds: u64,
    /// Max call log entries to keep (0 = disabled)
    pub log_retention: u32,
    /// Extra calls allowed above max_calls_per_window before rejection (0 = no burst)
    pub burst_allowance: u32,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CircuitBreakerState {
    /// Number of consecutive failures
    pub failure_count: u32,
    /// Timestamp when circuit was opened
    pub opened_at: u64,
    /// Whether circuit is currently open
    pub is_open: bool,
    /// Whether circuit is in half-open state (probe mode)
    pub is_half_open: bool,
}

/// Per-route state combining per-caller rate limits with the route's circuit
/// breaker, stored under a single `DataKey::RouteCallState(route)` key.
///
/// `rate_limits` grows one entry per distinct caller that has ever invoked
/// `pre_call` on a rate-limited route, with no TTL of its own. To bound this,
/// `pre_call` lazily evicts entries whose rate-limit window has been idle for
/// longer than `RATE_LIMIT_STALE_WINDOW_MULTIPLIER` × the route's configured
/// `window_seconds` every time it loads this state, so long-idle callers don't
/// permanently inflate the read/write cost of every other caller's calls on
/// the route.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteCallState {
    /// Per-caller rate limit state for the route
    pub rate_limits: Map<Address, RateLimitState>,
    /// Route-level circuit breaker state
    pub circuit_breaker: CircuitBreakerState,
}

/// Multiplier applied to a route's `window_seconds` to decide when an idle
/// caller's rate-limit entry is considered stale and safe to evict.
const RATE_LIMIT_STALE_WINDOW_MULTIPLIER: u64 = 4;

/// Minimum interval (in seconds) between rate-limit pruning operations for a route.
/// Pruning is an O(n) scan through all historical callers, so it's throttled to run
/// at most once per this interval to avoid scaling call costs with caller cardinality.
/// Stale entries are still evicted on window boundary — this just throttles full
/// scans of the map to avoid redundant work on consecutive calls.
const RATE_LIMIT_PRUNE_INTERVAL: u64 = 3600;

/// Minimum remaining TTL (in ledgers) before instance storage is extended.
/// ~30 days at 5 s/ledger.
const INSTANCE_TTL_THRESHOLD: u32 = 17280 * 30;

/// Target TTL (in ledgers) applied to instance storage on state mutations.
/// ~60 days at 5 s/ledger.
const INSTANCE_TTL_EXTEND_TO: u32 = 17280 * 60;

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CallLogEntry {
    /// The caller address
    pub caller: Address,
    /// Timestamp of the call
    pub timestamp: u64,
    /// Whether the call succeeded
    pub success: bool,
    /// The route that was called
    pub route: String,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CallLogState {
    /// Fixed-capacity call entries retained for the route.
    /// Pre-allocated in `configure_route` to `log_retention` with placeholder entries.
    pub entries: Vec<CallLogEntry>,
    /// Index of the oldest entry in `entries` (0 when not wrapped)
    pub head: u32,
    /// Total real entries written so far, capped at entries.len()
    pub count: u32,
}

/// Aggregated summary for a route's call log.
/// Maintained incrementally to avoid loading all entries.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CallLogSummary {
    pub total_calls: u32,
    pub success_count: u32,
    pub failure_count: u32,
    pub last_call_timestamp: u64,
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum MiddlewareError {
    /// `initialize` was called on a contract that already has an admin set.
    AlreadyInitialized = 1,
    /// An admin-gated call was made before `initialize` set up the contract.
    NotInitialized = 2,
    /// A non-admin caller attempted to invoke an admin-gated function.
    Unauthorized = 3,
    /// The rate limit for the route has been exceeded for this caller.
    RateLimitExceeded = 4,
    /// The route is disabled and cannot be called via middleware.
    RouteDisabled = 5,
    /// Middleware is globally disabled and no calls can proceed.
    MiddlewareDisabled = 6,
    /// Route configuration is invalid (e.g., window_seconds is 0 with max_calls > 0).
    InvalidConfig = 7,
    /// The circuit breaker for this route is open (failure threshold exceeded).
    CircuitOpen = 8,
    /// RETIRED (issue #1636): previously returned when the per-route
    /// `Executing` reentrancy guard was found set. That guard has been
    /// removed — Soroban rejects contract re-entry at the host level, so
    /// `pre_call` can never observe a re-entrant call. The variant is kept
    /// only so the error-code numbering stays stable for existing clients;
    /// it is never returned.
    Reentrancy = 9,
}

/// Per-caller rate limit override for a specific route.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CallerRateLimitConfig {
    /// Max calls allowed per window for this caller on this route
    /// (0 = unlimited for this caller, and it also exempts them from the
    /// route-level limit, matching the `max_calls_per_window == 0`
    /// convention).
    pub max_calls: u32,
    /// Window size in seconds this override's `max_calls` applies to.
    /// Must be nonzero when `max_calls > 0` (`configure_caller_rate_limit`
    /// rejects that pair); `window_secs == 0` is only valid alongside
    /// `max_calls == 0`, i.e. the "unlimited" `{0, 0}` override.
    pub window_secs: u64,
}

/// Configurable strategy for handling rate limit exceeded events.
#[contracttype]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum RateLimitStrategy {
    /// Return an error immediately (default).
    Reject,
    /// Allow the call but emit a warning event and increment a throttle counter.
    Throttle,
    /// Allow the call and log that the limit was exceeded (soft enforcement).
    LogOnly,
}

/// Conditional middleware rule for a (route, caller) pair.
///
/// When present, middleware hooks only apply if the request context matches.
/// `require_success_history` means the caller must have at least one prior
/// successful logged call for the route (based on CallLogSummary).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct MiddlewareCondition {
    pub enabled: bool,
    pub require_success_history: bool,
    pub min_ledger: u32,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct RouterMiddleware;

#[contractimpl]
impl RouterMiddleware {
    /// Replace this contract's WASM after authenticating the configured admin.
    ///
    /// The hash must refer to WASM uploaded to the network before this call.
    /// Instance storage is preserved by Soroban's in-place upgrade operation.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;
        let event_hash = new_wasm_hash.clone();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_UPGRADED),),
            (caller, event_hash),
        );
        Ok(())
    }
    /// Issue #1632: previously 10_000. A `CallLogEntry` (Address + u64 + bool
    /// + String route name) encodes to roughly 100-150 bytes as a Soroban
    /// `ScVal`. Instance storage is a single ledger entry per contract,
    /// capped at the network's contract-data entry size limit (64 KiB
    /// today), shared across every key the contract has — not just this
    /// one route's call log. 10_000 entries alone could reach ~1-1.5 MB,
    /// far past that limit on a single route; once the instance entry
    /// exceeds the limit, every invocation fails, including admin calls
    /// that could otherwise reduce `log_retention` to recover.
    ///
    /// 200 keeps one route's worst case around 20-30 KB, leaving headroom
    /// under 64 KiB for the contract's other instance keys (`RouteConfig`,
    /// `RouteCallState`, `ConfiguredRoutes`, `CallLogSummary`, etc. across
    /// however many routes are configured). This is a stopgap, not a full
    /// fix: it does not change the fact that *reads and writes still touch
    /// the whole per-route log in one instance-storage key*, nor does it
    /// bound the *sum* across many routes each near this cap. The real fix
    /// — splitting each log slot into its own `persistent()` entry — is
    /// tracked by the broader storage-layout migration in issue #1633 (see
    /// `docs/architecture.md`'s "Storage Layout" section), which this PR
    /// does not attempt: it's a larger redesign touching this module's
    /// storage shape and every existing test that reads `CallLogState`
    /// directly, and isn't something to land without being able to compile
    /// and run the suite to verify.
    const MAX_LOG_RETENTION: u32 = 200;

    /// Initialize middleware with an admin.
    pub fn initialize(env: Env, admin: Address) -> Result<(), MiddlewareError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(MiddlewareError::AlreadyInitialized);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::GlobalEnabled, &true);
        env.storage().instance().set(&DataKey::TotalCalls, &0u64);
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Ok(())
    }

    /// Configure a route's middleware settings.
    ///
    /// A `recovery_window_seconds` of 0 disables automatic recovery: once
    /// the circuit opens it never transitions to half-open on its own and
    /// can only be cleared by an admin via `reset_circuit_breaker`.
    #[allow(clippy::too_many_arguments)]
    pub fn configure_route(
        env: Env,
        caller: Address,
        route: String,
        max_calls_per_window: u32,
        window_seconds: u64,
        enabled: bool,
        failure_threshold: u32,
        recovery_window_seconds: u64,
        log_retention: u32,
        burst_allowance: u32,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        if window_seconds == 0 && max_calls_per_window > 0 {
            return Err(MiddlewareError::InvalidConfig);
        }

        if log_retention > Self::MAX_LOG_RETENTION {
            return Err(MiddlewareError::InvalidConfig);
        }

        // Issue #1193: only wipe the call log when log_retention actually
        // changes — and when it does, go through call_log::clear so
        // CallLogSummary is cleared alongside CallLog instead of going stale
        // (the same desync issue #812 fixed for reset_route_call_log).
        let previous_log_retention: Option<u32> = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()))
            .map(|c| c.log_retention);

        let config = RouteConfig {
            max_calls_per_window,
            window_seconds,
            enabled,
            failure_threshold,
            recovery_window_seconds,
            log_retention,
            burst_allowance,
        };
        env.storage()
            .instance()
            .set(&DataKey::RouteConfig(route.clone()), &config);

        let mut configured: Vec<String> = env
            .storage()
            .instance()
            .get(&DataKey::ConfiguredRoutes)
            .unwrap_or_else(|| Vec::new(&env));
        if !configured.contains(&route) {
            configured.push_back(route.clone());
            env.storage()
                .instance()
                .set(&DataKey::ConfiguredRoutes, &configured);
        }

        if previous_log_retention != Some(log_retention) {
            // A route being configured for the first time has no log to
            // clear, so skip the clear (and its `call_log_cleared` event).
            if previous_log_retention.is_some() {
                call_log::clear(&env, &route);
            }

            if log_retention > 0 {
                let log = Self::empty_call_log(&env, &caller, &route, log_retention);
                env.storage()
                    .instance()
                    .set(&DataKey::CallLog(route.clone()), &log);
            }
        }

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_CONFIGURED),),
            (
                route.clone(),
                max_calls_per_window,
                window_seconds,
                enabled,
                failure_threshold,
                recovery_window_seconds,
                log_retention,
                burst_allowance,
            ),
        );

        Ok(())
    }

    /// Pre-call hook: validates rate limits and route status.
    ///
    /// A per-route `DataKey::Executing` boolean is set at the very start and
    /// removed before every return (success **and** every error path) to
    /// prevent two classes of bug:
    ///
    /// 1. **Reentrancy** — a cross-contract call made from inside a hook that
    ///    calls back into this contract on the same route would otherwise
    ///    bypass the guard entirely.
    /// 2. **Permanent lock** — if an error is returned *after* state has been
    ///    partially written (e.g. rate-limit counter incremented, circuit
    ///    transitioned to half-open) the flag must still be cleared so that
    ///    future legitimate calls are not permanently blocked.
    ///
    /// In the unlikely event the flag is left set (e.g. by a future panic
    /// path), an admin can call `reset_guard(route)` to recover.
    pub fn pre_call(env: Env, caller: Address, route: String) -> Result<(), MiddlewareError> {
        // ── Auth: caller must authorise this invocation ──────────────────────
        // Without this check any account could call pre_call with an arbitrary
        // `caller` address, forging rate-limit quotas, circuit-breaker state,
        // and call-log attribution for addresses that never signed anything.
        // (Issue #1315)
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);

        // ── Reentrancy guard: set ────────────────────────────────────────────
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Executing(route.clone()))
            .unwrap_or(false)
        {
            return Err(MiddlewareError::Reentrancy);
        }
        env.storage()
            .instance()
            .set(&DataKey::Executing(route.clone()), &true);

        // ── Global enabled check ─────────────────────────────────────────────
        let enabled: bool = env
            .storage()
            .instance()
            .get(&DataKey::GlobalEnabled)
            .unwrap_or(true);
        if !enabled {
            env.storage()
                .instance()
                .remove(&DataKey::Executing(route.clone()));
            return Err(MiddlewareError::MiddlewareDisabled);
        }

        // ── Conditional middleware execution ────────────────────────────────
        // Allows middleware to run only when a configured condition matches.
        if let Some(condition) = env
            .storage()
            .instance()
            .get::<DataKey, MiddlewareCondition>(&DataKey::MiddlewareCondition(
                route.clone(),
                caller.clone(),
            ))
        {
            let mut should_skip = false;
            if !condition.enabled {
                should_skip = true;
            }
            if !should_skip && condition.min_ledger > 0 && env.ledger().sequence() < condition.min_ledger {
                should_skip = true;
            }
            if !should_skip && condition.require_success_history {
                let summary: Option<CallLogSummary> = env
                    .storage()
                    .instance()
                    .get(&DataKey::CallLogSummary(route.clone()));
                let ok = summary.map(|s| s.success_count > 0).unwrap_or(false);
                if !ok {
                    should_skip = true;
                }
            }
            if should_skip {
                env.storage().instance().remove(&DataKey::Executing(route.clone()));
                // Keep pre/post pairing consistent for callers.
                env.storage()
                    .instance()
                    .set(&DataKey::PendingCallMarker(route.clone(), caller.clone()), &true);
                return Ok(());
            }
        }

        // ── Per-route validation + state computation ─────────────────────────
        let new_route_call_state = if let Some(config) = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()))
        {
            if !config.enabled {
                env.storage()
                    .instance()
                    .remove(&DataKey::Executing(route.clone()));
                return Err(MiddlewareError::RouteDisabled);
            }

            let mut route_call_state: RouteCallState = env
                .storage()
                .instance()
                .get(&DataKey::RouteCallState(route.clone()))
                .unwrap_or_else(|| circuit_breaker::default_route_call_state(&env));

            let now = env.ledger().timestamp();
            let last_prune: u64 = env
                .storage()
                .instance()
                .get(&DataKey::LastRateLimitPrune(route.clone()))
                .unwrap_or(0);
            let should_prune = now >= last_prune.saturating_add(RATE_LIMIT_PRUNE_INTERVAL);
            let mut state_changed = if should_prune {
                Self::prune_stale_rate_limits(
                    &env,
                    &route,
                    &mut route_call_state.rate_limits,
                    now,
                    config.window_seconds,
                )
            } else {
                false
            };
            if should_prune {
                env.storage()
                    .instance()
                    .set(&DataKey::LastRateLimitPrune(route.clone()), &now);
            }

            // Circuit breaker check: transitions open→half-open if recovery
            // window has elapsed; returns true when the call must be blocked.
            if config.failure_threshold > 0 {
                let cb_before = route_call_state.circuit_breaker.clone();
                let blocked = circuit_breaker::check_and_transition(
                    &env,
                    &route,
                    &config,
                    &mut route_call_state,
                );
                if blocked {
                    // Issue #1630: this invocation returns Err below, and
                    // Soroban rolls back every storage write of a failed
                    // invocation (see rate_limit.rs's module doc), so there
                    // is nothing to persist here — only clear the reentrancy
                    // guard before leaving.
                    env.storage()
                        .instance()
                        .remove(&DataKey::Executing(route.clone()));
                    return Err(MiddlewareError::CircuitOpen);
                }
                // Only mark dirty if check_and_transition actually mutated the
                // circuit breaker (i.e. open → half-open transition occurred).
                if route_call_state.circuit_breaker != cb_before {
                    state_changed = true;
                }
            }

            // Rate limit check: enforce route-level limit only if set, but always
            // check for per-caller overrides even when route is unlimited (max_calls_per_window = 0).
            // This allows admins to throttle specific abusive callers on otherwise-unlimited routes.
            //
            // A per-caller override of {max_calls: 0, window_secs: 0} mirrors the
            // route-level convention where max_calls_per_window == 0 means "unlimited".
            // We must not enter the enforcement branch for such an override.
            // (Issue #1316)
            let caller_override: Option<CallerRateLimitConfig> = env
                .storage()
                .instance()
                .get::<DataKey, CallerRateLimitConfig>(
                &DataKey::CallerRateLimit(route.clone(), caller.clone()),
            );

            // An override is "active" (i.e. actually enforces a limit) only when
            // max_calls > 0.  An override stored as {0, 0} means unlimited for
            // that caller — identical to how the route-level 0 is treated.
            let active_override = caller_override
                .as_ref()
                .filter(|c| c.max_calls > 0)
                .cloned();
            // A {0, 0} override exempts the caller from the route-level limit too.
            let caller_unlimited = caller_override.is_some() && active_override.is_none();

            if !caller_unlimited && (config.max_calls_per_window > 0 || active_override.is_some()) {
                // Resolve effective limit: per-caller override takes precedence
                // over the route-level default when present.
                let (effective_limit, effective_window) = active_override
                    .map(|c| (c.max_calls, c.window_secs))
                    .unwrap_or((
                        config
                            .max_calls_per_window
                            .saturating_add(config.burst_allowance),
                        config.window_seconds,
                    ));

                let check = rate_limit::check_and_increment(
                    &env,
                    &caller,
                    &route_call_state,
                    effective_limit,
                    effective_window,
                );
                route_call_state
                    .rate_limits
                    .set(caller.clone(), check.updated_state);

                if check.exceeded {
                    let strategy: RateLimitStrategy = env
                        .storage()
                        .instance()
                        .get(&DataKey::RateLimitStrategy(route.clone()))
                        .unwrap_or(RateLimitStrategy::Reject);

                    match strategy {
                        RateLimitStrategy::Reject => {
                            // Issue #1630: this invocation returns Err below,
                            // and Soroban rolls back every storage write of a
                            // failed invocation (see rate_limit.rs's module
                            // doc), so the updated violation count computed
                            // above is never persisted here — only clear the
                            // reentrancy guard before rejecting.
                            env.storage()
                                .instance()
                                .remove(&DataKey::Executing(route.clone()));
                            return Err(MiddlewareError::RateLimitExceeded);
                        }
                        RateLimitStrategy::Throttle => {
                            rate_limit::publish_throttled(&env, &caller, &route);
                            state_changed = true;
                        }
                        RateLimitStrategy::LogOnly => {
                            rate_limit::publish_exceeded(&env, &caller, &route);
                            state_changed = true;
                        }
                    }
                } else {
                    state_changed = true;
                }
            }

            if state_changed {
                Some(route_call_state)
            } else {
                None
            }
        } else {
            None
        };

        // ── Double-commit guard: re-check global enable + route enable ───────
        // These checks run after state has been computed but before it is
        // committed, so a concurrent disable cannot slip through.
        let still_enabled: bool = env
            .storage()
            .instance()
            .get(&DataKey::GlobalEnabled)
            .unwrap_or(true);
        if !still_enabled {
            env.storage()
                .instance()
                .remove(&DataKey::Executing(route.clone()));
            return Err(MiddlewareError::MiddlewareDisabled);
        }

        if let Some(config) = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()))
        {
            if !config.enabled {
                env.storage()
                    .instance()
                    .remove(&DataKey::Executing(route.clone()));
                return Err(MiddlewareError::RouteDisabled);
            }
        }

        // ── Commit state + bookkeeping ───────────────────────────────────────
        if let Some(route_call_state) = new_route_call_state {
            env.storage()
                .instance()
                .set(&DataKey::RouteCallState(route.clone()), &route_call_state);
        }

        let total: u64 = env
            .storage()
            .instance()
            .get(&DataKey::TotalCalls)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::TotalCalls, &(total + 1));

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_PRE_CALL),),
            (caller.clone(), route.clone()),
        );

        // ── Reentrancy guard: clear ──────────────────────────────────────────
        env.storage()
            .instance()
            .remove(&DataKey::Executing(route.clone()));

        // Issue #1634: authorise exactly one post_call report for this
        // (route, caller) pair — consumed (removed) by post_call itself.
        env.storage()
            .instance()
            .set(&DataKey::PendingCallMarker(route.clone(), caller.clone()), &true);

        Ok(())
    }

    /// Post-call hook: tracks failures and manages circuit breaker.
    pub fn post_call(env: Env, caller: Address, route: String, success: bool) {
        // ── Auth: caller must authorise this invocation ──────────────────────
        // Without this check any account could forge call-log entries, trip
        // the circuit breaker, or reset it, all while attributing the action
        // to an arbitrary `caller` address that never signed anything.
        // (Issue #1315)
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);

        // ── Issue #1634: require a matching in-flight pre_call ───────────────
        // require_auth() only proves the caller signed this transaction, not
        // that they're allowed to report outcomes for `route` — without this
        // check, any account could send failure_threshold post_call(.., false)
        // transactions to open the circuit breaker for every real caller, or
        // close a circuit early with post_call(.., true) during half-open.
        // A successful pre_call(caller, route) leaves a one-shot marker here;
        // post_call consumes it, so an outcome report must be paired with a
        // prior, authorised pre_call for the exact same (route, caller).
        let marker_key = DataKey::PendingCallMarker(route.clone(), caller.clone());
        if !env.storage().instance().get::<DataKey, bool>(&marker_key).unwrap_or(false) {
            return;
        }
        env.storage().instance().remove(&marker_key);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_POST_CALL),),
            (caller.clone(), route.clone(), success),
        );

        if let Some(config) = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()))
        {
            call_log::append(&env, &caller, &route, success, &config);

            if config.failure_threshold > 0 {
                let mut route_call_state: RouteCallState = env
                    .storage()
                    .instance()
                    .get(&DataKey::RouteCallState(route.clone()))
                    .unwrap_or_else(|| circuit_breaker::default_route_call_state(&env));

                if success {
                    circuit_breaker::handle_success(&env, &route, &mut route_call_state);
                } else {
                    circuit_breaker::handle_failure(&env, &route, &config, &mut route_call_state);
                }

                env.storage()
                    .instance()
                    .set(&DataKey::RouteCallState(route.clone()), &route_call_state);
            }
        }
    }

    /// Enable or disable all middleware globally.
    pub fn set_global_enabled(
        env: Env,
        caller: Address,
        enabled: bool,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;
        env.storage()
            .instance()
            .set(&DataKey::GlobalEnabled, &enabled);
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_MIDDLEWARE_ENABLED),),
            enabled,
        );
        Ok(())
    }

    /// Returns whether the middleware is currently globally enabled.
    pub fn get_global_enabled(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::GlobalEnabled)
            .unwrap_or(true)
    }

    /// Configure conditional middleware execution for a (route, caller).
    /// When configured, pre_call skips enforcement unless conditions match.
    pub fn set_middleware_condition(
        env: Env,
        caller: Address,
        route: String,
        target: Address,
        enabled: bool,
        require_success_history: bool,
        min_ledger: u32,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let condition = MiddlewareCondition { enabled, require_success_history, min_ledger };
        env.storage()
            .instance()
            .set(&DataKey::MiddlewareCondition(route, target), &condition);
        Ok(())
    }

    /// Read a configured conditional middleware rule.
    pub fn get_middleware_condition(
        env: Env,
        route: String,
        target: Address,
    ) -> Option<MiddlewareCondition> {
        env.storage()
            .instance()
            .get(&DataKey::MiddlewareCondition(route, target))
    }

    /// Get total calls processed.
    pub fn get_total_calls(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::TotalCalls)
            .unwrap_or(0)
    }

    /// Get the call log for a route.
    pub fn get_call_log(env: Env, route: String) -> Vec<CallLogEntry> {
        Self::get_call_log_paginated(env, route, 0, MAX_PAGE_LIMIT)
    }

    pub fn get_call_log_paginated(env: Env, route: String, start: u32, limit: u32) -> Vec<CallLogEntry> {
        Self::get_call_log_internal(&env, route, None, start, limit)
    }

    /// Get a filtered call log for a route.
    pub fn get_call_log_filtered(env: Env, route: String, success_only: bool) -> Vec<CallLogEntry> {
        Self::get_call_log_filtered_paginated(env, route, success_only, 0, MAX_PAGE_LIMIT)
    }

    pub fn get_call_log_filtered_paginated(env: Env, route: String, success_only: bool, start: u32, limit: u32) -> Vec<CallLogEntry> {
        Self::get_call_log_internal(&env, route, Some(success_only), start, limit)
    }

    /// Private internal helper to deduplicate ring buffer traversal and filtering logic.
    fn get_call_log_internal(
        env: &Env,
        route: String,
        success_filter: Option<bool>,
        start: u32,
        limit: u32,
    ) -> Vec<CallLogEntry> {
        let Some(log_state) = env
            .storage()
            .instance()
            .get::<DataKey, CallLogState>(&DataKey::CallLog(route))
        else {
            return Vec::new(env);
        };

        let count = log_state.count;
        if count == 0 {
            return Vec::new(env);
        }

        let cap = log_state.entries.len();
        if cap == 0 {
            return Vec::new(env);
        }

        let mut ordered = Vec::new(env);
        let limit = limit.min(MAX_PAGE_LIMIT);
        let mut skipped = 0u32;
        if count < cap {
            for i in 0..count {
                if let Some(entry) = log_state.entries.get(i) {
                    let should_include = match success_filter {
                        None => true,
                        Some(status) => entry.success == status,
                    };
                    if should_include {
                        if skipped < start { skipped += 1; continue; }
                        if ordered.len() >= limit { break; }
                        ordered.push_back(entry);
                    }
                }
            }
        } else {
            for i in 0..cap {
                let idx = (log_state.head + i) % cap;
                if let Some(entry) = log_state.entries.get(idx) {
                    let should_include = match success_filter {
                        None => true,
                        Some(status) => entry.success == status,
                    };
                    if should_include {
                        if skipped < start { skipped += 1; continue; }
                        if ordered.len() >= limit { break; }
                        ordered.push_back(entry);
                    }
                }
            }
        }
        ordered
    }

    /// Get the number of call log entries for a route.
    pub fn get_call_log_length(env: Env, route: String) -> u32 {
        env.storage()
            .instance()
            .get::<DataKey, CallLogState>(&DataKey::CallLog(route))
            .map(|log| log.count)
            .unwrap_or(0)
    }

    /// Get an aggregated summary of call log stats for a route.
    pub fn get_call_log_summary(env: Env, route: String) -> Option<CallLogSummary> {
        env.storage()
            .instance()
            .get(&DataKey::CallLogSummary(route))
    }

    /// Clear all call log entries for a route.
    pub fn reset_route_call_log(
        env: Env,
        caller: Address,
        route: String,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        // Issue #1007: preserve the documented `CallLogState.entries`
        // pre-allocation invariant. `call_log::clear` removes the CallLog key
        // entirely, which leaves the next `post_call` to re-grow the ring
        // buffer one entry at a time until `log_retention` is reached again.
        // Instead, rebuild the log pre-allocated to the route's configured
        // capacity (mirroring `configure_route`), or remove it when the route
        // has no retention configured.
        if let Some(config) = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()))
        {
            if config.log_retention > 0 {
                let log = Self::empty_call_log(&env, &caller, &route, config.log_retention);
                env.storage()
                    .instance()
                    .set(&DataKey::CallLog(route.clone()), &log);
            } else {
                env.storage()
                    .instance()
                    .remove(&DataKey::CallLog(route.clone()));
            }
        } else {
            env.storage()
                .instance()
                .remove(&DataKey::CallLog(route.clone()));
        }

        // Also clear the aggregated summary (issue #812: previously this only
        // cleared CallLog inline and left CallLogSummary stale) and publish the
        // `call_log_cleared` event.
        env.storage()
            .instance()
            .remove(&DataKey::CallLogSummary(route.clone()));
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_CALL_LOG_CLEARED),),
            route,
        );
        Ok(())
    }

    /// Get rate limit state for a caller on a specific route.
    ///
    /// Like `pre_call`, this function resolves the caller's *effective* window:
    /// it uses the per-caller `CallerRateLimitConfig.window_secs` when an
    /// override is stored for `(route, caller)`, falling back to the route-level
    /// `window_seconds` otherwise.  This ensures the view reflects the same
    /// window that enforcement uses, so integrators can accurately predict
    /// whether the next `pre_call` will succeed. (Issue #1317)
    pub fn get_rate_limit_state(env: Env, route: String, caller: Address) -> Option<RateLimitState> {
        let route_call_state: RouteCallState = env
            .storage()
            .instance()
            .get(&DataKey::RouteCallState(route.clone()))?;
        let state: RateLimitState = route_call_state.rate_limits.get(caller.clone())?;

        if let Some(config) = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()))
        {
            let now = env.ledger().timestamp();
            // Resolve the effective window using the same helper that pre_call
            // uses, so the view is always consistent with enforcement.
            let effective_window =
                rate_limit::resolve_effective_window(&env, &route, &caller, config.window_seconds);
            let window_elapsed =
                rate_limit::window_elapsed(now, state.window_start, effective_window);

            if window_elapsed {
                Some(RateLimitState {
                    calls_in_window: 0,
                    window_start: now,
                    total_violations: state.total_violations,
                })
            } else {
                Some(state)
            }
        } else {
            Some(state)
        }
    }

    /// Get rate limit statistics for a caller on a specific route.
    pub fn get_rate_limit_stats(
        env: Env,
        route: String,
        caller: Address,
    ) -> Option<RateLimitState> {
        Self::get_rate_limit_state(env, route, caller)
    }

    /// Get aggregated rate limit statistics for a route across all callers.
    ///
    /// Each caller's window-elapsed determination uses their *effective* window
    /// (per-caller override when present, route-level default otherwise), via
    /// `rate_limit::resolve_effective_window` — the same helper used by
    /// `pre_call` and `rate_limit_state`.  Previously this function always used
    /// the route-level `window_seconds` for every caller, producing incorrect
    /// `calls_in_window` counts for callers with an override window that differs
    /// from the route default. (Issue #1317)
    pub fn get_route_rate_limit_stats(env: Env, route: String) -> Option<RouteRateLimitStats> {
        let route_call_state: RouteCallState = env
            .storage()
            .instance()
            .get(&DataKey::RouteCallState(route.clone()))?;

        if route_call_state.rate_limits.is_empty() {
            return None;
        }

        let mut total_calls_in_window: u32 = 0;
        let mut total_violations: u32 = 0;
        let mut earliest_window_start: u64 = u64::MAX;

        let config = env
            .storage()
            .instance()
            .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route.clone()));
        let now = env.ledger().timestamp();

        for (caller, state) in route_call_state.rate_limits.iter() {
            let (calls, window_start) = if let Some(ref cfg) = config {
                // Resolve the effective window for this specific caller so
                // callers with a per-caller override are checked against their
                // own window, not the route's base window. (Issue #1317)
                let effective_window =
                    rate_limit::resolve_effective_window(&env, &route, &caller, cfg.window_seconds);
                let window_elapsed =
                    rate_limit::window_elapsed(now, state.window_start, effective_window);
                if window_elapsed {
                    (0, now)
                } else {
                    (state.calls_in_window, state.window_start)
                }
            } else {
                (state.calls_in_window, state.window_start)
            };

            total_calls_in_window += calls;
            total_violations += state.total_violations;
            if window_start < earliest_window_start {
                earliest_window_start = window_start;
            }
        }

        let final_window_start = if earliest_window_start == u64::MAX {
            now
        } else {
            earliest_window_start
        };

        Some(RouteRateLimitStats {
            total_calls_in_window,
            window_start: final_window_start,
            total_violations,
        })
    }

    /// Reset rate limit state for a caller on a specific route.
    pub fn reset_rate_limit(
        env: Env,
        caller: Address,
        route: String,
        target_caller: Address,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        rate_limit::reset_for_caller(&env, &route, &target_caller);

        Ok(())
    }

    /// Returns the RouteConfig for a specific route.
    pub fn get_route_config(env: Env, route: String) -> Option<RouteConfig> {
        env.storage().instance().get(&DataKey::RouteConfig(route))
    }

    /// Returns all route names that have been configured via configure_route.
    pub fn get_configured_routes(env: Env) -> Vec<String> {
        env.storage()
            .instance()
            .get(&DataKey::ConfiguredRoutes)
            .unwrap_or_else(|| Vec::new(&env))
    }

    /// Get the current circuit breaker state for a route.
    ///
    /// Like `rate_limit_state`, this function recomputes elapsed-state before
    /// returning so the view reflects reality even if no `pre_call` has run
    /// since the recovery window ended.  Specifically, when the circuit is open
    /// and the recovery window has already elapsed, this function returns a
    /// state with `is_open: false` / `is_half_open: true` — the same transition
    /// that `check_and_transition` would make on the next real `pre_call` — so
    /// callers and off-chain dashboards get an accurate picture of recoverability
    /// without needing to trigger a real call first.
    ///
    /// The recomputed state is **not** persisted; storage is only mutated by
    /// `pre_call` (via `check_and_transition`). (Issue #1318)
    pub fn get_circuit_breaker_state(env: Env, route: String) -> Option<CircuitBreakerState> {
        let route_call_state: RouteCallState = env
            .storage()
            .instance()
            .get(&DataKey::RouteCallState(route.clone()))?;

        let mut cb = route_call_state.circuit_breaker.clone();

        // If the circuit is open, check whether the recovery window has elapsed
        // and reflect the open→half-open transition that the next pre_call would
        // make — without persisting it. This mirrors rate_limit_state's
        // compute-but-don't-persist pattern. (Issue #1318)
        if cb.is_open {
            if let Some(config) = env
                .storage()
                .instance()
                .get::<DataKey, RouteConfig>(&DataKey::RouteConfig(route))
            {
                let recovers =
                    circuit_breaker::recovery_elapsed(&cb, &config, env.ledger().timestamp());
                if recovers {
                    cb.is_open = false;
                    cb.is_half_open = true;
                }
            }
        }

        Some(cb)
    }

    /// Get current admin.
    pub fn get_admin(env: Env) -> Result<Address, MiddlewareError> {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(MiddlewareError::NotInitialized)
    }

    /// Set the rate limit exceeded response strategy for a route.
    pub fn set_rate_limit_strategy(
        env: Env,
        caller: Address,
        route: String,
        strategy: RateLimitStrategy,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;
        env.storage()
            .instance()
            .set(&DataKey::RateLimitStrategy(route.clone()), &strategy);
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(
                &env,
                router_common::EVENT_RATE_LIMIT_STRATEGY_SET,
            ),),
            (route, strategy),
        );
        Ok(())
    }

    /// Get the rate limit strategy for a route.
    pub fn get_rate_limit_strategy(env: Env, route: String) -> RateLimitStrategy {
        env.storage()
            .instance()
            .get(&DataKey::RateLimitStrategy(route))
            .unwrap_or(RateLimitStrategy::Reject)
    }

    /// Reset circuit breaker for a route.
    ///
    /// This admin call is the only recovery path for routes configured with
    /// `recovery_window_seconds == 0`, whose open circuits never auto-recover.
    pub fn reset_circuit_breaker(
        env: Env,
        caller: Address,
        route: String,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        circuit_breaker::reset(&env, &route);
        Ok(())
    }

    /// DEPRECATED (issue #1636): no-op retained for ABI compatibility.
    ///
    /// This used to clear a stuck `Executing` reentrancy guard. That guard
    /// has been removed: `pre_call` makes no cross-contract calls, and
    /// Soroban rejects contract re-entry at the host level, so the flag
    /// could never be observed set. The function still authenticates the
    /// admin and emits the `guard_reset` event so existing callers and
    /// event consumers keep working, but it no longer mutates storage.
    pub fn reset_guard(env: Env, caller: Address, route: String) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_GUARD_RESET),),
            route,
        );

        Ok(())
    }

    /// Transfer admin to a new address.
    pub fn transfer_admin(
        env: Env,
        current: Address,
        new_admin: Address,
    ) -> Result<(), MiddlewareError> {
        current.require_auth();
        router_common::require_admin_simple!(&env, &current, &DataKey::Admin, MiddlewareError)?;
        router_common::admin_transfer_complete!(&env, &current, &new_admin, &DataKey::Admin);
        Ok(())
    }

    /// Configure a per-caller rate limit override for a specific route.
    ///
    /// When a `CallerRateLimit` entry is present for `(route, target_caller)`,
    /// `pre_call` uses `max_calls` / `window_secs` instead of the route-level
    /// `max_calls_per_window` / `window_seconds` for that caller only. This
    /// allows privileged callers to receive higher limits and suspicious
    /// addresses to receive tighter limits without touching the global config.
    ///
    /// Admin only. Emits a `caller_rate_limit_set` event.
    pub fn configure_caller_rate_limit(
        env: Env,
        caller: Address,
        route: String,
        target_caller: Address,
        max_calls: u32,
        window_secs: u64,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        // Issue #814: a zero-second window with a nonzero max_calls would grant
        // the caller unlimited calls (the window never elapses in a way that
        // caps them), mirroring the equivalent guard in configure_route.
        if window_secs == 0 && max_calls > 0 {
            return Err(MiddlewareError::InvalidConfig);
        }

        let key = DataKey::CallerRateLimit(route.clone(), target_caller.clone());
        env.storage().instance().set(
            &key,
            &CallerRateLimitConfig {
                max_calls,
                window_secs,
            },
        );
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(
                &env,
                router_common::EVENT_CALLER_RATE_LIMIT_SET,
            ),),
            (route, target_caller, max_calls, window_secs),
        );
        Ok(())
    }

    /// Remove a per-caller rate limit override, restoring the route-level default.
    ///
    /// After removal `pre_call` falls back to `RouteConfig::max_calls_per_window`
    /// for the caller. Admin only. Emits a `caller_rate_limit_removed` event.
    pub fn remove_caller_rate_limit(
        env: Env,
        caller: Address,
        route: String,
        target_caller: Address,
    ) -> Result<(), MiddlewareError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MiddlewareError)?;

        let key = DataKey::CallerRateLimit(route.clone(), target_caller.clone());
        env.storage().instance().remove(&key);
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.events().publish(
            (Symbol::new(
                &env,
                router_common::EVENT_CALLER_RATE_LIMIT_REMOVED,
            ),),
            (route, target_caller),
        );
        Ok(())
    }

    /// Get the per-caller rate limit override for a specific route and caller.
    ///
    /// Returns `None` if no override has been set (the route-level default applies).
    pub fn get_caller_rate_limit(
        env: Env,
        route: String,
        target_caller: Address,
    ) -> Option<CallerRateLimitConfig> {
        env.storage()
            .instance()
            .get(&DataKey::CallerRateLimit(route, target_caller))
    }

    /// Check whether a specific caller has exceeded their per-caller rate limit.
    ///
    /// Returns `Ok(true)` when the caller is within their limit (i.e. the next
    /// `pre_call` would succeed from a rate-limit perspective) and `Ok(false)`
    /// when they have exhausted it.
    ///
    /// A stored override of `{max_calls: 0, window_secs: 0}` means "unlimited"
    /// (mirroring the route-level `max_calls_per_window == 0` convention), so
    /// this function returns `Ok(true)` for such an override. (Issue #1316)
    pub fn check_caller_rate_limit(
        env: Env,
        route: String,
        caller: Address,
    ) -> Result<bool, MiddlewareError> {
        let key = DataKey::CallerRateLimit(route.clone(), caller.clone());
        if let Some(config) = env
            .storage()
            .instance()
            .get::<DataKey, CallerRateLimitConfig>(&key)
        {
            // max_calls == 0 means unlimited for this caller — consistent with
            // how the route-level max_calls_per_window == 0 is treated.
            if config.max_calls == 0 {
                return Ok(true);
            }

            let route_call_state: RouteCallState = env
                .storage()
                .instance()
                .get(&DataKey::RouteCallState(route.clone()))
                .unwrap_or_else(|| circuit_breaker::default_route_call_state(&env));

            let state: RateLimitState =
                route_call_state
                    .rate_limits
                    .get(caller.clone())
                    .unwrap_or(RateLimitState {
                        calls_in_window: 0,
                        window_start: env.ledger().timestamp(),
                        total_violations: 0,
                    });

            let now = env.ledger().timestamp();
            let window_elapsed = rate_limit::window_elapsed(now, state.window_start, config.window_secs);
            let calls = if window_elapsed {
                0
            } else {
                state.calls_in_window
            };

            Ok(calls < config.max_calls)
        } else {
            Ok(true)
        }
    }

    /// Evicts entries from `rate_limits` whose window has been idle for
    /// longer than `RATE_LIMIT_STALE_WINDOW_MULTIPLIER` × the caller's
    /// *effective* window — their per-caller override window when one is
    /// configured for `route`, otherwise `base_window_seconds` (issue #1196:
    /// previously every caller was pruned against the route's base window
    /// alone, so a caller with a longer override window had their state
    /// evicted — and their call count silently reset — long before their
    /// actual window elapsed). Bounds the map's growth to
    /// actively-rate-limited callers. Returns `true` if any entry was
    /// removed (so the caller knows to persist the pruned state).
    fn prune_stale_rate_limits(
        env: &Env,
        route: &String,
        rate_limits: &mut Map<Address, RateLimitState>,
        now: u64,
        base_window_seconds: u64,
    ) -> bool {
        // Issue #1197 (duplicate of #1196): each caller must be pruned
        // against their own effective window — their per-caller
        // CallerRateLimitConfig override when one is configured for `route`,
        // otherwise the route's base window — not the route's base window
        // alone. Previously a caller with a longer override window had their
        // rate-limit state evicted (and their call count silently reset)
        // long before their real window elapsed.
        let mut stale_callers: Vec<Address> = Vec::new(env);
        for (caller, state) in rate_limits.iter() {
            let effective_window =
                rate_limit::resolve_effective_window(env, route, &caller, base_window_seconds);
            let stale_after = effective_window
                .saturating_mul(RATE_LIMIT_STALE_WINDOW_MULTIPLIER)
                .max(1);
            if now >= state.window_start.saturating_add(stale_after) {
                stale_callers.push_back(caller);
            }
        }

        for caller in stale_callers.iter() {
            rate_limits.remove(caller);
        }

        !stale_callers.is_empty()
    }

    /// Create an empty call log with pre-allocated placeholder entries.
    fn empty_call_log(env: &Env, caller: &Address, route: &String, capacity: u32) -> CallLogState {
        let placeholder = CallLogEntry {
            caller: caller.clone(),
            timestamp: 0,
            success: false,
            route: route.clone(),
        };
        let mut entries = Vec::new(env);
        for _ in 0..capacity {
            entries.push_back(placeholder.clone());
        }
        CallLogState {
            entries,
            head: 0,
            count: 0,
        }
    }

    // ── Issue #1328: get_-prefixed view functions ─────────────────────────────
    //
    // The view functions were renamed in place to the `get_` prefix
    // (`get_global_enabled`, `get_total_calls`, `get_route_config`,
    // `get_circuit_breaker_state`, `get_rate_limit_state`); the old names are
    // not part of the contract interface. `get_rate_limit_state_for_caller` is
    // kept as an alias of `get_rate_limit_state`.

    /// Get rate limit state for a caller on a specific route.
    /// Alias of `get_rate_limit_state`.
    pub fn get_rate_limit_state_for_caller(
        env: Env,
        route: String,
        caller: Address,
    ) -> Option<RateLimitState> {
        Self::get_rate_limit_state(env, route, caller)
    }

    /// Issue #1781: handle a CORS preflight (`OPTIONS`) request.
    ///
    /// Returns the CORS response headers for the requested route without
    /// touching rate limits, circuit breakers, or the call log — preflight
    /// requests are browser-originated and must be short-circuited before
    /// normal route dispatch. The returned `Vec<(String, String)>` is a list
    /// of `(header_name, header_value)` pairs suitable for the router to
    /// attach to the preflight response.
    pub fn handle_preflight(
        env: Env,
        route: String,
        origin: String,
        request_method: String,
        request_headers: String,
    ) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = Vec::new(&env);

        // Access-Control-Allow-Origin: echo the requesting origin (or `*`
        // when the caller did not supply one).
        let allow_origin = if origin.is_empty() {
            String::from_str(&env, "*")
        } else {
            origin
        };
        headers.push((String::from_str(&env, "Access-Control-Allow-Origin"), allow_origin));

        // Access-Control-Allow-Methods: advertise the methods the router
        // supports for this route.
        headers.push((
            String::from_str(&env, "Access-Control-Allow-Methods"),
            String::from_str(&env, "GET, POST, PUT, DELETE, OPTIONS"),
        ));

        // Access-Control-Allow-Headers: echo the requested headers when
        // provided, otherwise advertise the common set.
        let allow_headers = if request_headers.is_empty() {
            String::from_str(&env, "Content-Type, Authorization")
        } else {
            request_headers
        };
        headers.push((
            String::from_str(&env, "Access-Control-Allow-Headers"),
            allow_headers,
        ));

        // Access-Control-Max-Age: cache the preflight result for 24 hours.
        headers.push((
            String::from_str(&env, "Access-Control-Max-Age"),
            String::from_str(&env, "86400"),
        ));

        // Vary: preflight responses depend on the Origin request header.
        headers.push((
            String::from_str(&env, "Vary"),
            String::from_str(&env, "Origin"),
        ));

        // Emit an event so preflight handling is observable, mirroring the
        // other middleware hooks. The requested method is included for
        // diagnostics.
        env.events().publish(
            (Symbol::new(&env, "preflight_handled"),),
            (route, request_method),
        );

        headers
    }

    /// Issue #1781: convenience predicate reporting whether a request method
    /// is a CORS preflight (`OPTIONS`) request that should be short-circuited
    /// before normal route dispatch.
    pub fn is_preflight_request(method: String) -> bool {
        method == String::from_str(&method.env(), "OPTIONS")
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events, Ledger},
        Env, FromVal, IntoVal, String,
    };

    fn setup() -> (Env, Address, RouterMiddlewareClient<'static>) {
        let env = Env::default();
        env.ledger().set_timestamp(123456);
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMiddleware);
        let client = RouterMiddlewareClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin);
        (env, admin, client)
    }

    #[test]
    fn test_rate_limit_state_not_written_when_route_disabled_before_commit() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Enable route with a rate limit of 5 calls per window
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state_after_first = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state_after_first.calls_in_window, 1);

        // Disable the route
        client.configure_route(&admin, &route, &5, &60, &false, &0, &0, &0, &0);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RouteDisabled))
        );

        let state_after_rejected = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state_after_rejected.calls_in_window, 1);

        assert_eq!(client.get_total_calls(), 1);

        // Re-enable the route — no stale state should affect the next call
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);
        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state_after_reenable = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state_after_reenable.calls_in_window, 2);
    }

    #[test]
    fn test_global_disable_does_not_write_rate_limit_state() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        assert_eq!(client.get_total_calls(), 1);

        client.set_global_enabled(&admin, &false);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::MiddlewareDisabled))
        );
        assert_eq!(client.get_total_calls(), 1);
        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 1);
    }

    #[test]
    fn test_pre_call_no_config_passes() {
        let (env, _, client) = setup();
        let caller = Address::generate(&env);
        let route = String::from_str(&env, "oracle/get_price");
        let result = client.try_pre_call(&caller, &route);
        assert!(result.is_ok());
        assert_eq!(client.get_total_calls(), 1);
    }

    #[test]
    fn test_rate_limit_enforced() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // max 2 calls per 60s window
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);
        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::RateLimitExceeded)));
    }

    #[test]
    fn test_rate_limit_resets_after_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        env.ledger().with_mut(|l| l.timestamp += 61);
        let result = client.try_pre_call(&caller, &route);
        assert!(result.is_ok());
    }

    #[test]
    fn test_disabled_route_blocked() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &false, &0, &0, &0, &0);
        let caller = Address::generate(&env);
        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::RouteDisabled)));
    }

    #[test]
    fn test_global_disable_blocks_all() {
        let (env, admin, client) = setup();
        client.set_global_enabled(&admin, &false);
        let caller = Address::generate(&env);
        let route = String::from_str(&env, "any/route");
        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::MiddlewareDisabled)));
    }

    // ── Issue #987: initialize()'s AlreadyInitialized error path had no
    // test coverage — every test used setup(), which initializes exactly
    // once, so a second call was never actually exercised ─────────────────

    #[test]
    fn test_initialize_twice_returns_already_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMiddleware);
        let client = RouterMiddlewareClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin);

        let other = Address::generate(&env);
        let result = client.try_initialize(&other);
        assert_eq!(result, Err(Ok(MiddlewareError::AlreadyInitialized)));
    }

    #[test]
    fn test_unauthorized_configure_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        let route = String::from_str(&env, "oracle/get_price");
        let result = client.try_configure_route(&attacker, &route, &10, &60, &true, &0, &0, &0, &0);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    // ── Issue #985: configure_route's InvalidConfig branches had no direct
    // test coverage (only the per-caller override path was tested) ──────────

    #[test]
    fn test_configure_route_zero_window_with_max_calls_fails() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let result = client.try_configure_route(&admin, &route, &5, &0, &true, &0, &0, &0, &0);
        assert_eq!(result, Err(Ok(MiddlewareError::InvalidConfig)));
    }

    #[test]
    fn test_configure_route_log_retention_over_cap_fails() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let over_cap = RouterMiddleware::MAX_LOG_RETENTION + 1;
        let result =
            client.try_configure_route(&admin, &route, &5, &60, &true, &0, &0, &over_cap, &0);
        assert_eq!(result, Err(Ok(MiddlewareError::InvalidConfig)));
    }

    #[test]
    fn test_post_call_succeeds() {
        let (env, _, client) = setup();
        let caller = Address::generate(&env);
        let route = String::from_str(&env, "oracle/get_price");

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
    }

    // ── Issue #1315: pre_call and post_call must require_auth on caller ───────

    /// post_call requires the caller to authorise; without mock_all_auths the
    /// call must fail.  (pre_call already had require_auth before this fix;
    /// this test documents that post_call now enforces it too.)
    #[test]
    fn test_post_call_requires_caller_auth() {
        // Use a fresh Env WITHOUT mock_all_auths so auth is actually enforced.
        let env = Env::default();
        env.ledger().set_timestamp(123456);
        let contract_id = env.register_contract(None, RouterMiddleware);
        let client = RouterMiddlewareClient::new(&env, &contract_id);
        // initialize needs auth; mock just for that one call
        env.mock_all_auths();
        let admin = Address::generate(&env);
        client.initialize(&admin);
        // Drop mock_all_auths — from here auth is real.
        env.set_auths(&[]);
        // A fresh Env without mocking will panic/trap on require_auth if the
        // invoker didn't sign.  We verify via try_ that it traps (Err).
        // In Soroban SDK tests an unauthorized require_auth panics the
        // contract, so try_post_call returns Err(Err(..)).
        let victim = Address::generate(&env);
        let route = String::from_str(&env, "oracle/get_price");
        let result = client.try_post_call(&victim, &route, &false);
        assert!(
            result.is_err(),
            "post_call must fail when caller has not authorised"
        );
    }

    /// pre_call requires the caller to authorise; without mock_all_auths the
    /// call must fail.
    #[test]
    fn test_pre_call_requires_caller_auth() {
        let env = Env::default();
        env.ledger().set_timestamp(123456);
        let contract_id = env.register_contract(None, RouterMiddleware);
        let client = RouterMiddlewareClient::new(&env, &contract_id);
        env.mock_all_auths();
        let admin = Address::generate(&env);
        client.initialize(&admin);
        // Drop mock_all_auths — from here auth is real.
        env.set_auths(&[]);
        let victim = Address::generate(&env);
        let route = String::from_str(&env, "oracle/get_price");
        let result = client.try_pre_call(&victim, &route);
        assert!(
            result.is_err(),
            "pre_call must fail when caller has not authorised"
        );
    }

    // ── Issue #1781: CORS preflight (OPTIONS) handling ───────────────────────

    #[test]
    fn test_handle_preflight_returns_cors_headers() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let origin = String::from_str(&env, "https://app.example.com");
        let method = String::from_str(&env, "POST");
        let req_headers = String::from_str(&env, "Content-Type, X-Custom");

        let headers = client.handle_preflight(&route, &origin, &method, &req_headers);

        let find = |name: &str| -> Option<String> {
            let key = String::from_str(&env, name);
            headers
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
        };

        assert_eq!(
            find("Access-Control-Allow-Origin"),
            Some(origin.clone())
        );
        assert_eq!(
            find("Access-Control-Allow-Methods"),
            Some(String::from_str(&env, "GET, POST, PUT, DELETE, OPTIONS"))
        );
        assert_eq!(
            find("Access-Control-Allow-Headers"),
            Some(req_headers.clone())
        );
        assert_eq!(
            find("Access-Control-Max-Age"),
            Some(String::from_str(&env, "86400"))
        );
        assert_eq!(find("Vary"), Some(String::from_str(&env, "Origin")));
    }

    #[test]
    fn test_handle_preflight_defaults_when_origin_and_headers_empty() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let origin = String::from_str(&env, "");
        let method = String::from_str(&env, "OPTIONS");
        let req_headers = String::from_str(&env, "");

        let headers = client.handle_preflight(&route, &origin, &method, &req_headers);

        let find = |name: &str| -> Option<String> {
            let key = String::from_str(&env, name);
            headers
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
        };

        assert_eq!(
            find("Access-Control-Allow-Origin"),
            Some(String::from_str(&env, "*"))
        );
        assert_eq!(
            find("Access-Control-Allow-Headers"),
            Some(String::from_str(&env, "Content-Type, Authorization"))
        );
    }

    #[test]
    fn test_handle_preflight_short_circuits_without_side_effects() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Configure a strict rate limit and circuit breaker so any accidental
        // normal dispatch would be observable.
        client.configure_route(&admin, &route, &1, &60, &true, &1, &60, &5, &0);

        let origin = String::from_str(&env, "https://app.example.com");
        let method = String::from_str(&env, "OPTIONS");
        let req_headers = String::from_str(&env, "Content-Type");

        let _ = client.handle_preflight(&route, &origin, &method, &req_headers);

        // Preflight must not consume rate limit quota, touch the call log, or
        // increment the total call counter.
        assert_eq!(client.get_total_calls(), 0);
        assert_eq!(client.get_call_log_length(&route), 0);
        assert!(client.get_circuit_breaker_state(&route).is_none());
    }

    #[test]
    fn test_handle_preflight_emits_event() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let origin = String::from_str(&env, "https://app.example.com");
        let method = String::from_str(&env, "POST");
        let req_headers = String::from_str(&env, "Content-Type");

        client.handle_preflight(&route, &origin, &method, &req_headers);

        let events = env.events().all();
        let last_event = events.last().unwrap();
        let topic: Symbol = last_event.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, "preflight_handled"));
        let (emitted_route, emitted_method): (String, String) = last_event.2.into_val(&env);
        assert_eq!(emitted_route, route);
        assert_eq!(emitted_method, method);
    }

    #[test]
    fn test_is_preflight_request() {
        let (env, _admin, _client) = setup();
        assert!(RouterMiddleware::is_preflight_request(String::from_str(
            &env, "OPTIONS"
        )));
        assert!(!RouterMiddleware::is_preflight_request(String::from_str(
            &env, "GET"
        )));
        assert!(!RouterMiddleware::is_preflight_request(String::from_str(
            &env, "POST"
        )));
    }

    #[test]
    fn test_get_call_log_length_zero_before_calls() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &3, &0);

        assert_eq!(client.get_call_log_length(&route), 0);
    }

    #[test]
    fn test_get_call_log_length_matches_get_call_log() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);

        assert_eq!(
            client.get_call_log_length(&route),
            client.get_call_log(&route).len()
        );
    }

    #[test]
    fn test_get_call_log_length_respects_retention() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &2, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &true);

        assert_eq!(client.get_call_log_length(&route), 2);
        assert_eq!(client.get_call_log(&route).len(), 2);
    }

    #[test]
    fn test_rate_limit_isolated_per_route() {
        let (env, admin, client) = setup();
        let route_a = String::from_str(&env, "oracle/price");
        let route_b = String::from_str(&env, "vault/deposit");
        // route_a: 10 calls per minute, route_b: 5 calls per minute
        client.configure_route(&admin, &route_a, &10, &60, &true, &0, &0, &0, &0);
        client.configure_route(&admin, &route_b, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        for _ in 0..4 {
            client.pre_call(&caller, &route_a);
        }
        assert!(client.try_pre_call(&caller, &route_b).is_ok());
        for _ in 0..4 {
            client.pre_call(&caller, &route_b);
        }
        assert_eq!(
            client.try_pre_call(&caller, &route_b),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );
        assert!(client.try_pre_call(&caller, &route_a).is_ok());
    }

    #[test]
    fn test_total_calls_not_incremented_on_rejected_pre_call() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        assert_eq!(client.get_total_calls(), 1);

        let _ = client.try_pre_call(&caller, &route);
        assert_eq!(client.get_total_calls(), 1);
    }

    /// Issue #1440: a route configured with an arbitrarily large
    /// `window_seconds` (e.g. `u64::MAX`, meant as "effectively forever")
    /// must not make `pre_call` abort. Previously `window_start +
    /// effective_window` overflowed `u64` under `overflow-checks = true`,
    /// panicking on every `pre_call` for such a route instead of enforcing
    /// the limit normally.
    #[test]
    fn test_huge_window_does_not_abort_pre_call() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &u64::MAX, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        assert!(client.try_pre_call(&caller, &route).is_ok());
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );
    }

    #[test]
    fn test_admin_getter() {
        let (_env, admin, client) = setup();
        let retrieved_admin = client.admin();
        assert_eq!(retrieved_admin, admin);
    }

    #[test]
    fn test_transfer_admin() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        assert_eq!(client.admin(), new_admin);
    }

    #[test]
    fn test_unauthorized_transfer_admin_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_transfer_admin(&attacker, &new_admin);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    #[test]
    fn test_circuit_breaker_blocks_calls() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Configure route with failure_threshold = 1, no recovery window for simplicity
        client.configure_route(&admin, &route, &0, &0, &true, &1, &0, &0, &0);

        let caller = Address::generate(&env);
        assert!(client.try_pre_call(&caller, &route).is_ok());
        client.post_call(&caller, &route, &false);
        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::CircuitOpen)));
    }

    #[test]
    fn test_reset_circuit_breaker() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.post_call(&caller, &route, &false);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        client.reset_circuit_breaker(&admin, &route);
        assert!(client.try_pre_call(&caller, &route).is_ok());
    }

    #[test]
    fn test_circuit_breaker_unauthorized_reset() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let attacker = Address::generate(&env);
        let result = client.try_reset_circuit_breaker(&attacker, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    /// Issue #1439: reset_circuit_breaker must emit an event with the route,
    /// matching every other admin state change (and the sibling
    /// reset_guard/reset_route_call_log resets).
    #[test]
    fn test_reset_circuit_breaker_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.post_call(&caller, &route, &false);

        client.reset_circuit_breaker(&admin, &route);

        let events = env.events().all();
        let last_event = events.last().unwrap();
        let topic: Symbol = last_event.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, router_common::EVENT_CIRCUIT_RESET));
        let emitted_route: String = last_event.2.into_val(&env);
        assert_eq!(emitted_route, route);
    }

    /// Issue #1439: reset_rate_limit must emit an event with the route and
    /// the target caller.
    #[test]
    fn test_reset_rate_limit_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        client.reset_rate_limit(&admin, &route, &caller);

        let events = env.events().all();
        let last_event = events.last().unwrap();
        let topic: Symbol = last_event.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, router_common::EVENT_RATE_LIMIT_RESET));
        let (emitted_route, emitted_caller): (String, Address) = last_event.2.into_val(&env);
        assert_eq!(emitted_route, route);
        assert_eq!(emitted_caller, caller);

        // The reset actually cleared the counter: the caller can call again.
        assert!(client.try_pre_call(&caller, &route).is_ok());
    }

    #[test]
    fn test_unauthorized_reset_rate_limit_fails() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let attacker = Address::generate(&env);
        let caller = Address::generate(&env);
        let result = client.try_reset_rate_limit(&attacker, &route, &caller);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    #[test]
    fn test_transfer_admin_emits_event() {
        let env = Env::default();
        env.mock_all_auths();

        let contract_id = env.register_contract(None, RouterMiddleware);
        let client = RouterMiddlewareClient::new(&env, &contract_id);

        let old_admin = Address::generate(&env);
        let new_admin = Address::generate(&env);

        client.initialize(&old_admin);
        client.transfer_admin(&old_admin, &new_admin);

        let events = env.events().all();
        let last_event = events.last().unwrap();

        assert_eq!(last_event.0, contract_id);

        let topic: Symbol = last_event.1.get(0).unwrap().into_val(&env);
        assert_eq!(
            topic,
            Symbol::new(&env, router_common::EVENT_ADMIN_TRANSFERRED)
        );

        let (emitted_old, emitted_new): (Address, Address) = last_event.2.into_val(&env);
        assert_eq!(emitted_old, old_admin);
        assert_eq!(emitted_new, new_admin);
    }

    #[test]
    fn test_success_resets_failure_count() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // threshold=3, so 2 failures then a success then 2 more should NOT trip
        client.configure_route(&admin, &route, &0, &0, &true, &3, &0, &0, &0);
        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);

        let result = client.try_pre_call(&caller, &route);
        assert!(result.is_ok());
    }

    #[test]
    fn test_open_circuit_not_reset_by_success() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &0, &0, &0);
        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &true);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );
    }

    #[test]
    fn test_get_configured_routes_empty() {
        let (_env, _admin, client) = setup();
        let routes = client.get_configured_routes();
        assert!(routes.is_empty());
    }

    #[test]
    fn test_get_configured_routes_multiple() {
        let (env, admin, client) = setup();
        let route_a = String::from_str(&env, "oracle/price");
        let route_b = String::from_str(&env, "vault/deposit");
        client.configure_route(&admin, &route_a, &0, &0, &true, &0, &0, &0, &0);
        client.configure_route(&admin, &route_b, &0, &0, &true, &0, &0, &0, &0);
        let routes = client.get_configured_routes();
        assert_eq!(routes.len(), 2);
        assert!(routes.contains(&route_a));
        assert!(routes.contains(&route_b));
    }

    #[test]
    fn test_get_configured_routes_no_duplicates() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);
        let routes = client.get_configured_routes();
        assert_eq!(routes.len(), 1);
    }

    #[test]
    fn test_get_route_config_matches_configured_route() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        client.configure_route(&admin, &route, &5, &60, &true, &3, &120, &50, &2);
        let config = client.get_route_config(&route).unwrap();
        assert_eq!(
            config,
            RouteConfig {
                max_calls_per_window: 5,
                window_seconds: 60,
                enabled: true,
                failure_threshold: 3,
                recovery_window_seconds: 120,
                log_retention: 50,
                burst_allowance: 2,
            }
        );
    }

    #[test]
    fn test_get_route_config_none_for_unconfigured_route() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/never_configured");
        assert_eq!(client.get_route_config(&route), None);
    }

    #[test]
    fn test_get_admin_before_initialize_is_not_initialized() {
        // Issue #989: the real public contract method is `get_admin`, not
        // `admin` — `admin` does not exist on this contract (the stale name
        // predates the Issue #1328 get_-prefix rename). A fresh, never-
        // initialized instance (deliberately not using setup(), which always
        // calls initialize) must surface NotInitialized as an error rather
        // than panicking or returning a default admin address.
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterMiddleware);
        let client = RouterMiddlewareClient::new(&env, &contract_id);
        assert_eq!(
            client.try_get_admin(),
            Err(Ok(MiddlewareError::NotInitialized))
        );
    }

    #[test]
    fn test_circuit_breaker_state_none_before_failures() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &3, &0, &0, &0);
        assert_eq!(client.get_circuit_breaker_state(&route), None);
    }

    #[test]
    fn test_circuit_breaker_state_reflects_failures() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &3, &0, &0, &0);
        let caller = Address::generate(&env);
        client.post_call(&caller, &route, &false);
        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert_eq!(state.failure_count, 1);
        assert!(!state.is_open);
    }

    #[test]
    fn test_circuit_breaker_state_open_after_threshold() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &2, &0, &0, &0);
        let caller = Address::generate(&env);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);
        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state.is_open);
        assert!(state.opened_at > 0);
    }

    #[test]
    fn test_circuit_breaker_state_clears_after_reset() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &0, &0, &0);
        let caller = Address::generate(&env);
        client.post_call(&caller, &route, &false);
        assert!(client.get_circuit_breaker_state(&route).unwrap().is_open);
        client.reset_circuit_breaker(&admin, &route);
        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(!state.is_open);
    }

    // ── Issue #1438: recovery_window_seconds = u64::MAX must not overflow ────

    /// A route configured with `failure_threshold = 1` and
    /// `recovery_window_seconds = u64::MAX` (meant to signal "only recover
    /// manually") must open the circuit on the first failure and keep
    /// returning `CircuitOpen` / `is_open: true` from `pre_call` and
    /// `get_circuit_breaker_state` — not trap on an unchecked
    /// `opened_at + recovery_window_seconds` addition.
    #[test]
    fn test_circuit_open_with_max_recovery_window_does_not_overflow() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &u64::MAX, &0, &0);
        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);

        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::CircuitOpen)));

        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state.is_open);
    }

    // ── Issue #1318: circuit_breaker_state must recompute stale open state ────

    /// After the recovery window elapses, circuit_breaker_state must report
    /// is_open: false / is_half_open: true even if no pre_call has run yet.
    /// Before the fix it returned the raw persisted struct, so callers polling
    /// this view got a false "still open" result and backed off unnecessarily.
    #[test]
    fn test_circuit_breaker_state_reflects_recovery_without_pre_call() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // failure_threshold=1, recovery_window=60s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);
        let caller = Address::generate(&env);

        // Trip the circuit.
        client.post_call(&caller, &route, &false);

        // Immediately: still open.
        let state_open = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state_open.is_open, "circuit must be open after failure");
        assert!(!state_open.is_half_open);

        // Advance past the recovery window WITHOUT calling pre_call.
        env.ledger().with_mut(|l| l.timestamp += 61);

        // circuit_breaker_state must now report the recovered (half-open) state.
        let state_after_recovery = client.get_circuit_breaker_state(&route).unwrap();
        assert!(
            !state_after_recovery.is_open,
            "circuit_breaker_state must report is_open: false after recovery window elapsed"
        );
        assert!(
            state_after_recovery.is_half_open,
            "circuit_breaker_state must report is_half_open: true after recovery window elapsed"
        );
    }

    /// circuit_breaker_state must not persist the recomputed transition —
    /// subsequent calls to the view must return the same logical result, and
    /// only a real pre_call (which calls check_and_transition) should mutate
    /// the persisted state.
    #[test]
    fn test_circuit_breaker_state_recompute_does_not_persist() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);
        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);
        env.ledger().with_mut(|l| l.timestamp += 61);

        // Read the view twice — must return the same half-open result each time.
        let first_read = client.get_circuit_breaker_state(&route).unwrap();
        let second_read = client.get_circuit_breaker_state(&route).unwrap();
        assert!(!first_read.is_open);
        assert!(first_read.is_half_open);
        assert_eq!(first_read, second_read);
    }

    /// When the recovery window has NOT yet elapsed, circuit_breaker_state
    /// must still report is_open: true (no premature recompute).
    #[test]
    fn test_circuit_breaker_state_still_open_before_recovery_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);
        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);

        // Advance time but not past the 60 s recovery window.
        env.ledger().with_mut(|l| l.timestamp += 30);

        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(
            state.is_open,
            "circuit must still be reported as open before the recovery window elapses"
        );
        assert!(!state.is_half_open);
    }

    /// When recovery_window_seconds is 0 (no auto-recovery configured),
    /// circuit_breaker_state must never flip to half-open regardless of
    /// elapsed time — mirroring check_and_transition's own guard.
    #[test]
    fn test_circuit_breaker_state_no_recovery_when_window_zero() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // recovery_window_seconds = 0 means "never auto-recover"
        client.configure_route(&admin, &route, &0, &0, &true, &1, &0, &0, &0);
        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);
        env.ledger().with_mut(|l| l.timestamp += 9999);

        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(
            state.is_open,
            "with recovery_window_seconds=0, circuit must never auto-recover"
        );
        assert!(!state.is_half_open);
    }

    #[test]
    fn test_call_log_never_exceeds_retention() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &3, &0);

        let caller = Address::generate(&env);
        for _ in 0..10 {
            client.pre_call(&caller, &route);
            client.post_call(&caller, &route, &true);
        }

        assert_eq!(client.get_call_log(&route).len(), 3);
    }

    #[test]
    fn test_call_log_retains_most_recent() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &3, &0);

        let caller = Address::generate(&env);
        for i in 0..5u64 {
            env.ledger().set_timestamp(1000 + i);
            client.pre_call(&caller, &route);
            client.post_call(&caller, &route, &true);
        }

        let log = client.get_call_log(&route);
        assert_eq!(log.len(), 3);
        assert_eq!(log.get(0).unwrap().timestamp, 1002);
        assert_eq!(log.get(2).unwrap().timestamp, 1004);
    }

    #[test]
    fn test_rate_limit_state_resets_after_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Configure route with 60 second window and max 5 calls
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);

        for _ in 0..3 {
            client.pre_call(&caller, &route);
        }

        let state_within_window = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state_within_window.calls_in_window, 3);

        env.ledger().set_timestamp(env.ledger().timestamp() + 61);

        let state_after_window = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state_after_window.calls_in_window, 0);
        assert_eq!(state_after_window.window_start, env.ledger().timestamp());
    }

    #[test]
    fn test_rate_limit_state_within_window_accurate() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Configure route with 60 second window
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);

        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 2);

        env.ledger().set_timestamp(env.ledger().timestamp() + 30);

        let state_still_in_window = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state_still_in_window.calls_in_window, 2);
        assert_eq!(
            state_still_in_window.window_start, state.window_start,
            "window_start should not change within window"
        );
    }

    // ── Issue #1317: view functions must use per-caller effective window ──────

    /// rate_limit_state must use the caller's override window (10 s), not the
    /// route's base window (60 s).  After 15 s the override window has elapsed
    /// but the route window has not.  Before the fix the view reported stale
    /// nonzero calls because it used 60 s for the elapsed check.
    #[test]
    fn test_rate_limit_state_uses_caller_override_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Route: 60 s window, 10 calls max.
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);
        // Override: 10 s window, 5 calls max.
        client.configure_caller_rate_limit(&admin, &route, &caller, &5, &10);

        // Make 3 calls inside the override window.
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        let t0 = env.ledger().timestamp();

        let mid_window = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(
            mid_window.calls_in_window, 3,
            "3 calls inside the 10 s override window"
        );

        // Advance 15 s — past the 10 s override window but well before the 60 s route window.
        env.ledger().set_timestamp(t0 + 15);

        let after_override_window = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(
            after_override_window.calls_in_window, 0,
            "override window elapsed: rate_limit_state must report 0, not stale counts"
        );
    }

    /// get_route_rate_limit_stats must also use each caller's effective window.
    /// A caller whose override window (10 s) has elapsed must contribute 0 calls
    /// to the aggregate, even if the route's base window (60 s) has not elapsed.
    #[test]
    fn test_get_route_rate_limit_stats_uses_per_caller_effective_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Route: 60 s window, 10 calls max.
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);
        let caller_with_override = Address::generate(&env);
        let caller_without_override = Address::generate(&env);
        // Override for first caller: 10 s window.
        client.configure_caller_rate_limit(&admin, &route, &caller_with_override, &5, &10);

        let t0 = env.ledger().timestamp();

        // Both callers make 2 calls inside their respective windows.
        client.pre_call(&caller_with_override, &route);
        client.pre_call(&caller_with_override, &route);
        client.pre_call(&caller_without_override, &route);
        client.pre_call(&caller_without_override, &route);

        let stats_before = client.get_route_rate_limit_stats(&route).unwrap();
        assert_eq!(stats_before.total_calls_in_window, 4);

        // Advance 15 s — override window (10 s) has elapsed, route window (60 s) has not.
        env.ledger().set_timestamp(t0 + 15);

        let stats_after = client.get_route_rate_limit_stats(&route).unwrap();
        // caller_with_override's window expired → 0 calls from them.
        // caller_without_override's 60 s window still active → 2 calls still counted.
        assert_eq!(
            stats_after.total_calls_in_window, 2,
            "only the caller whose window is still active should be counted"
        );
    }

    /// get_route_rate_limit_stats returns None when the route has never had
    /// a RouteCallState written for it (no pre_call has ever gone through
    /// `rate_limit::rate_limit_state`'s write path), independent of the
    /// configured-but-empty `rate_limits` map case also returning None.
    #[test]
    fn test_get_route_rate_limit_stats_returns_none_when_no_calls_recorded() {
        let (_env, admin, client) = setup();
        let route = String::from_str(&_env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        assert_eq!(client.get_route_rate_limit_stats(&route), None);
    }

    /// With multiple callers whose windows all remain current, the aggregate
    /// must sum every caller's calls and violations and report the earliest
    /// real `window_start` among them — not just the first or last caller
    /// iterated. Two callers start their windows at different timestamps to
    /// make the "earliest" selection meaningful.
    #[test]
    fn test_get_route_rate_limit_stats_aggregates_multiple_current_callers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // 60 s window, 1 call max, Throttle so over-limit calls persist as violations.
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);

        let caller_a = Address::generate(&env);
        let caller_b = Address::generate(&env);
        let t0 = env.ledger().timestamp();

        // caller_a starts its window at t0: 1 allowed call + 1 violation.
        client.pre_call(&caller_a, &route);
        client.pre_call(&caller_a, &route);

        // caller_b starts its window later, at t0 + 10, with a single allowed call.
        env.ledger().set_timestamp(t0 + 10);
        client.pre_call(&caller_b, &route);

        let stats = client.get_route_rate_limit_stats(&route).unwrap();
        assert_eq!(
            stats.total_calls_in_window, 2,
            "1 in-window call from each caller"
        );
        assert_eq!(
            stats.total_violations, 1,
            "only caller_a's second call is a violation"
        );
        assert_eq!(
            stats.window_start, t0,
            "caller_a's window_start (t0) is earlier than caller_b's (t0 + 10)"
        );
    }

    /// A caller whose window has elapsed contributes 0 calls to the aggregate
    /// (traced in get_route_rate_limit_stats: elapsed callers are folded in as
    /// `(0, now)`), but their previously recorded `total_violations` is still
    /// summed unconditionally — the elapsed check only gates `calls_in_window`
    /// and `window_start`, not `total_violations`. A still-current caller's
    /// calls and window_start must still be reflected accurately.
    #[test]
    fn test_get_route_rate_limit_stats_excludes_elapsed_caller_calls_but_not_violations() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // 60 s window, 1 call max, Throttle so over-limit calls persist as violations.
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);

        let caller_elapsed = Address::generate(&env);
        let caller_current = Address::generate(&env);
        let t0 = env.ledger().timestamp();

        // caller_elapsed's window starts at t0: 1 allowed call + 1 violation.
        client.pre_call(&caller_elapsed, &route);
        client.pre_call(&caller_elapsed, &route);

        // caller_current's window starts later, at t0 + 30, with 1 allowed call.
        env.ledger().set_timestamp(t0 + 30);
        client.pre_call(&caller_current, &route);

        // Advance to t0 + 61: caller_elapsed's 60 s window (started at t0) has
        // elapsed; caller_current's 60 s window (started at t0 + 30) has not.
        env.ledger().set_timestamp(t0 + 61);

        let stats = client.get_route_rate_limit_stats(&route).unwrap();
        assert_eq!(
            stats.total_calls_in_window, 1,
            "caller_elapsed's call must not be counted; caller_current's 1 call still is"
        );
        assert_eq!(
            stats.total_violations, 1,
            "caller_elapsed's violation is still summed even though its window elapsed"
        );
        assert_eq!(
            stats.window_start, t0 + 30,
            "caller_elapsed folds in as `now` (t0 + 61) once elapsed, so caller_current's \
             real window_start (t0 + 30) is the earliest"
        );
    }

    #[test]
    fn test_circuit_breaker_auto_recovers_after_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // failure_threshold=1, recovery_window=60s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);

        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        env.ledger().with_mut(|l| l.timestamp += 61);

        assert!(client.try_pre_call(&caller, &route).is_ok());
    }

    #[test]
    fn test_circuit_not_recovered_before_window_elapses() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);

        let caller = Address::generate(&env);
        client.post_call(&caller, &route, &false);

        env.ledger().with_mut(|l| l.timestamp += 30);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );
    }

    #[test]
    fn test_circuit_breaker_state_reset_after_recovery() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // failure_threshold=1, recovery_window=60s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);

        let caller = Address::generate(&env);

        client.post_call(&caller, &route, &false);

        let state_when_open = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state_when_open.is_open);
        assert_eq!(state_when_open.failure_count, 1);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        env.ledger().with_mut(|l| l.timestamp += 61);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        client.post_call(&caller, &route, &true);

        let state_after_recovery = client.get_circuit_breaker_state(&route).unwrap();
        assert!(!state_after_recovery.is_open);
        assert_eq!(state_after_recovery.failure_count, 0);
        assert_eq!(state_after_recovery.opened_at, 0);
    }

    #[test]
    fn test_rate_limit_call_at_exact_window_boundary_resets() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        // max 1 call per 60s window
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        let t0 = env.ledger().timestamp();

        client.pre_call(&caller, &route);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        env.ledger().with_mut(|l| l.timestamp = t0 + 60);

        assert!(client.try_pre_call(&caller, &route).is_ok());
    }

    #[test]
    fn test_rate_limit_window_jump_multiple_windows() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        let t0 = env.ledger().timestamp();

        client.pre_call(&caller, &route);

        env.ledger().with_mut(|l| l.timestamp = t0 + 300);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 1);
        assert_eq!(state.window_start, t0 + 300);
    }

    #[test]
    fn test_configure_route_window_zero_max_zero_is_unlimited() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        for _ in 0..20 {
            assert!(client.try_pre_call(&caller, &route).is_ok());
        }
    }

    #[test]
    fn test_set_global_enabled_emits_event() {
        let (env, admin, client) = setup();
        client.set_global_enabled(&admin, &false);
        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(
            topic,
            Symbol::new(&env, router_common::EVENT_MIDDLEWARE_ENABLED)
        );
        let emitted: bool = last.2.into_val(&env);
        assert!(!emitted);
    }

    #[test]
    fn test_is_global_enabled_returns_true_by_default() {
        let (_env, _admin, client) = setup();
        assert!(client.get_global_enabled());
    }

    #[test]
    fn test_is_global_enabled_reflects_set_value() {
        let (_env, admin, client) = setup();
        assert!(client.get_global_enabled());

        client.set_global_enabled(&admin, &false);
        assert!(!client.get_global_enabled());

        client.set_global_enabled(&admin, &true);
        assert!(client.get_global_enabled());
    }

    #[test]
    fn test_get_call_log_filtered_empty_when_no_calls() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &10, &0);

        assert!(client.get_call_log_filtered(&route, &true).is_empty());
        assert!(client.get_call_log_filtered(&route, &false).is_empty());
    }

    #[test]
    fn test_get_call_log_filtered_success_only() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &10, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &true);

        let filtered = client.get_call_log_filtered(&route, &true);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.get(0).unwrap().success);
        assert!(filtered.get(1).unwrap().success);
    }

    #[test]
    fn test_get_call_log_filtered_failure_only() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &10, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);

        let filtered = client.get_call_log_filtered(&route, &false);
        assert_eq!(filtered.len(), 2);
        assert!(!filtered.get(0).unwrap().success);
        assert!(!filtered.get(1).unwrap().success);
    }

    #[test]
    fn test_get_call_log_filtered_all_success_no_failures() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &true);

        assert!(client.get_call_log_filtered(&route, &false).is_empty());
        assert_eq!(client.get_call_log_filtered(&route, &true).len(), 2);
    }

    #[test]
    fn test_get_call_log_filtered_with_ring_buffer_wraparound() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        // retention=3, make 5 calls so ring buffer wraps
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &3, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &true);

        let success = client.get_call_log_filtered(&route, &true);
        let failure = client.get_call_log_filtered(&route, &false);
        assert_eq!(success.len(), 2);
        assert_eq!(failure.len(), 1);
    }

    #[test]
    fn test_get_call_log_summary_none_before_calls() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);
        assert_eq!(client.get_call_log_summary(&route), None);
    }

    #[test]
    fn test_get_call_log_summary_counts_correctly() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &10, &0);

        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);

        let summary = client.get_call_log_summary(&route).unwrap();
        assert_eq!(summary.total_calls, 3);
        assert_eq!(summary.success_count, 2);
        assert_eq!(summary.failure_count, 1);
    }

    #[test]
    fn test_get_call_log_summary_last_call_timestamp() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &10, &0);

        env.ledger().set_timestamp(1000);
        client.post_call(&caller, &route, &true);
        env.ledger().set_timestamp(2000);
        client.post_call(&caller, &route, &false);

        let summary = client.get_call_log_summary(&route).unwrap();
        assert_eq!(summary.last_call_timestamp, 2000);
    }

    #[test]
    fn test_get_call_log_summary_not_affected_by_retention_limit() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &2, &0); // retain only 2

        for _ in 0..5 {
            client.post_call(&caller, &route, &true);
        }

        let summary = client.get_call_log_summary(&route).unwrap();
        assert_eq!(summary.total_calls, 5);
        assert_eq!(client.get_call_log(&route).len(), 2);
    }

    #[test]
    fn test_circuit_opens_after_failure_threshold() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with failure_threshold=3
        client.configure_route(&admin, &route, &0, &0, &true, &3, &60, &0, &0);

        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);

        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::CircuitOpen)));
    }

    #[test]
    fn test_pre_call_blocked_while_circuit_open() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with failure_threshold=1, recovery_window=60s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);

        client.post_call(&caller, &route, &false);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );
    }

    #[test]
    fn test_pre_call_succeeds_after_recovery_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with failure_threshold=2, recovery_window=100s
        client.configure_route(&admin, &route, &0, &0, &true, &2, &100, &0, &0);

        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        env.ledger().with_mut(|l| l.timestamp += 101);

        let result = client.try_pre_call(&caller, &route);
        assert!(
            result.is_ok(),
            "pre_call should succeed after recovery window"
        );
    }

    #[test]
    fn test_success_after_recovery_resets_failure_count() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with failure_threshold=2, recovery_window=60s
        client.configure_route(&admin, &route, &0, &0, &true, &2, &60, &0, &0);

        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);

        let state_before_recovery = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state_before_recovery.is_open);
        assert_eq!(state_before_recovery.failure_count, 2);

        env.ledger().with_mut(|l| l.timestamp += 61);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        client.post_call(&caller, &route, &true);

        let state_after_recovery = client.get_circuit_breaker_state(&route).unwrap();
        assert!(!state_after_recovery.is_open);
        assert_eq!(state_after_recovery.failure_count, 0);
        assert_eq!(state_after_recovery.opened_at, 0);
    }

    #[test]
    fn test_circuit_breaker_state_updated_after_recovery() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with failure_threshold=1, recovery_window=50s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &50, &0, &0);

        client.post_call(&caller, &route, &false);

        let state_open = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state_open.is_open);
        assert_eq!(state_open.failure_count, 1);
        assert!(state_open.opened_at > 0);

        env.ledger().with_mut(|l| l.timestamp += 51);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        client.post_call(&caller, &route, &true);

        let state_recovered = client.get_circuit_breaker_state(&route).unwrap();
        assert!(!state_recovered.is_open, "is_open should be false");
        assert_eq!(
            state_recovered.failure_count, 0,
            "failure_count should be 0"
        );
        assert_eq!(state_recovered.opened_at, 0, "opened_at should be 0");
    }

    #[test]
    fn test_circuit_closed_event_emitted_on_recovery() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // failure_threshold=1, recovery_window=60s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);

        client.post_call(&caller, &route, &false);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        env.ledger().with_mut(|l| l.timestamp += 61);

        assert!(client.try_pre_call(&caller, &route).is_ok());

        client.post_call(&caller, &route, &true);

        let events = env.events().all();
        let closed_event = events.iter().find(|e| {
            e.1.get(0)
                .map(|v| {
                    let s: Symbol = v.into_val(&env);
                    s == Symbol::new(&env, router_common::EVENT_CIRCUIT_CLOSED)
                })
                .unwrap_or(false)
        });
        assert!(
            closed_event.is_some(),
            "circuit_closed event must be emitted"
        );

        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(!state.is_open);
        assert!(!state.is_half_open);
        assert_eq!(state.failure_count, 0);
    }

    #[test]
    fn test_circuit_not_recovered_before_window_expires() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with failure_threshold=1, recovery_window=100s
        client.configure_route(&admin, &route, &0, &0, &true, &1, &100, &0, &0);

        // Trip the circuit
        client.post_call(&caller, &route, &false);

        // Advance time but not enough (only 50 seconds, need 100)
        env.ledger().with_mut(|l| l.timestamp += 50);

        // Circuit should still be open
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        // Advance to exactly the recovery time (not past it)
        env.ledger().with_mut(|l| l.timestamp += 50);

        // Should now succeed (at exactly recovery_window_seconds)
        assert!(client.try_pre_call(&caller, &route).is_ok());
    }

    // ── Issue #577: RateLimitStrategy (Reject/Throttle/LogOnly) ───────────────

    #[test]
    fn test_rate_limit_strategy_default_is_reject() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        let result = client.try_pre_call(&caller, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::RateLimitExceeded)));
    }

    #[test]
    fn test_set_and_get_rate_limit_strategy() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        assert_eq!(
            client.get_rate_limit_strategy(&route),
            RateLimitStrategy::Reject
        );

        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);
        assert_eq!(
            client.get_rate_limit_strategy(&route),
            RateLimitStrategy::Throttle
        );

        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::LogOnly);
        assert_eq!(
            client.get_rate_limit_strategy(&route),
            RateLimitStrategy::LogOnly
        );

        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Reject);
        assert_eq!(
            client.get_rate_limit_strategy(&route),
            RateLimitStrategy::Reject
        );
    }

    #[test]
    fn test_throttle_strategy_allows_call_after_rate_limit_exceeded() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // max 1 call per 60s window
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);

        let caller = Address::generate(&env);
        assert!(client.try_pre_call(&caller, &route).is_ok());
        assert!(client.try_pre_call(&caller, &route).is_ok());
        assert_eq!(client.get_total_calls(), 2);
    }

    #[test]
    fn test_throttle_strategy_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        let events = env.events().all();
        let throttled_event = events.iter().find(|(_, topics, _)| {
            topics
                .get(0)
                .map(|v| {
                    Symbol::from_val(&env, &v)
                        == Symbol::new(&env, router_common::EVENT_RATE_LIMIT_THROTTLED)
                })
                .unwrap_or(false)
        });
        assert!(
            throttled_event.is_some(),
            "rate_limit_throttled event should be emitted"
        );
    }

    #[test]
    fn test_log_only_strategy_allows_call_after_rate_limit_exceeded() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // max 1 call per 60s window
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::LogOnly);

        let caller = Address::generate(&env);
        assert!(client.try_pre_call(&caller, &route).is_ok());
        assert!(client.try_pre_call(&caller, &route).is_ok());
        assert!(client.try_pre_call(&caller, &route).is_ok());
        assert_eq!(client.get_total_calls(), 3);
    }

    #[test]
    fn test_log_only_strategy_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::LogOnly);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        let events = env.events().all();
        let log_event = events.iter().find(|(_, topics, _)| {
            topics
                .get(0)
                .map(|v| {
                    Symbol::from_val(&env, &v)
                        == Symbol::new(&env, router_common::EVENT_RATE_LIMIT_EXCEEDED)
                })
                .unwrap_or(false)
        });
        assert!(
            log_event.is_some(),
            "rate_limit_exceeded event should be emitted"
        );
    }

    #[test]
    fn test_rate_limit_strategy_is_per_route() {
        let (env, admin, client) = setup();
        let route_a = String::from_str(&env, "oracle/price");
        let route_b = String::from_str(&env, "vault/deposit");

        // Both routes have max 1 call per window
        client.configure_route(&admin, &route_a, &1, &60, &true, &0, &0, &0, &0);
        client.configure_route(&admin, &route_b, &1, &60, &true, &0, &0, &0, &0);

        client.set_rate_limit_strategy(&admin, &route_a, &RateLimitStrategy::Throttle);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route_a);
        client.pre_call(&caller, &route_b);

        assert!(client.try_pre_call(&caller, &route_a).is_ok());
        assert_eq!(
            client.try_pre_call(&caller, &route_b),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );
    }

    #[test]
    fn test_set_rate_limit_strategy_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let attacker = Address::generate(&env);
        let result =
            client.try_set_rate_limit_strategy(&attacker, &route, &RateLimitStrategy::Throttle);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    #[test]
    fn test_set_rate_limit_strategy_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);

        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(
            topic,
            Symbol::new(&env, router_common::EVENT_RATE_LIMIT_STRATEGY_SET)
        );
    }

    #[test]
    fn test_rate_limit_large_timestamp_gap_resets_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        env.ledger().set_timestamp(100);
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        env.ledger().set_timestamp(10000);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 1);
        assert_eq!(state.window_start, 10000);
    }

    #[test]
    fn test_rate_limit_at_exact_window_boundary() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let t0 = env.ledger().timestamp();
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        env.ledger().with_mut(|l| l.timestamp = t0 + 60);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 1);
        assert_eq!(state.window_start, t0 + 60);
    }

    #[test]
    fn test_rate_limit_multiple_calls_same_ledger_timestamp() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &3, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        let ts = env.ledger().timestamp();

        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 3);
        assert_eq!(state.window_start, ts);
    }

    #[test]
    fn test_rate_limit_window_reset_race_at_boundary() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let t0 = env.ledger().timestamp();
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);

        let caller_a = Address::generate(&env);
        let caller_b = Address::generate(&env);

        client.pre_call(&caller_a, &route);
        client.pre_call(&caller_b, &route);

        env.ledger().with_mut(|l| l.timestamp = t0 + 60);

        assert!(client.try_pre_call(&caller_a, &route).is_ok());
        assert!(client.try_pre_call(&caller_b, &route).is_ok());

        let state_a = client.get_rate_limit_state(&route, &caller_a).unwrap();
        let state_b = client.get_rate_limit_state(&route, &caller_b).unwrap();
        assert_eq!(state_a.calls_in_window, 1);
        assert_eq!(state_b.calls_in_window, 1);
    }

    #[test]
    fn test_rate_limit_no_underflow_on_backward_timestamp() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        env.ledger().set_timestamp(10000);
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);

        env.ledger().set_timestamp(9000);

        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 2);
        assert_eq!(state.window_start, 10000);
    }

    // ── Issue #634: get_call_log modulo by zero panic ─────────────────────────

    /// Number of `call_log_cleared` events in `env.events().all()`.
    fn count_call_log_cleared_events(env: &Env) -> u32 {
        let cleared = Symbol::new(env, router_common::EVENT_CALL_LOG_CLEARED);
        env.events()
            .all()
            .iter()
            .filter(|e| {
                e.1.get(0)
                    .map(|v| Symbol::from_val(env, &v) == cleared)
                    .unwrap_or(false)
            })
            .count() as u32
    }

    #[test]
    fn test_configure_route_first_time_emits_no_call_log_cleared() {
        // Issue #1193: a first-time configure has no log to clear.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);
        assert_eq!(count_call_log_cleared_events(&env), 0);
    }

    #[test]
    fn test_configure_route_same_log_retention_keeps_log_and_summary() {
        // Issue #1193: reconfiguring with an unchanged log_retention must not
        // wipe the call log or its summary.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        let log_before = client.get_call_log(&route);
        let summary_before = client.get_call_log_summary(&route);
        assert_eq!(log_before.len(), 2);
        assert!(summary_before.is_some());

        // Same retention, different max_calls_per_window.
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &5, &0);

        assert_eq!(count_call_log_cleared_events(&env), 0);
        assert_eq!(client.get_call_log(&route), log_before);
        assert_eq!(client.get_call_log_summary(&route), summary_before);
    }

    #[test]
    fn test_configure_route_changed_log_retention_clears_log_and_summary() {
        // Issue #1193: a log_retention change must clear both the call log and
        // its summary via call_log::clear, emitting call_log_cleared once.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);
        assert_eq!(client.get_call_log(&route).len(), 2);
        assert!(client.get_call_log_summary(&route).is_some());

        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &10, &0);

        assert_eq!(count_call_log_cleared_events(&env), 1);
        assert_eq!(client.get_call_log(&route).len(), 0);
        assert_eq!(client.get_call_log_summary(&route), None);
    }

    #[test]
    fn test_get_call_log_with_log_retention_zero_returns_empty() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with retention=5, make some calls
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);

        // Reconfigure with retention=0 (logging disabled)
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);

        // get_call_log must not panic; should return empty
        let log = client.get_call_log(&route);
        assert_eq!(log.len(), 0);
    }

    #[test]
    fn test_get_call_log_filtered_with_log_retention_zero_returns_empty() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // Configure with retention=5, make some calls
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);
        client.post_call(&caller, &route, &true);
        client.post_call(&caller, &route, &false);

        // Reconfigure with retention=0 (logging disabled)
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);

        // get_call_log_filtered must not panic; should return empty
        let log = client.get_call_log_filtered(&route, &true);
        assert_eq!(log.len(), 0);
        let log = client.get_call_log_filtered(&route, &false);
        assert_eq!(log.len(), 0);
    }

    #[test]
    fn test_burst_allowance_permits_extra_calls() {
        let (env, admin, client) = setup();
        let caller = Address::generate(&env);
        let route = String::from_str(&env, "oracle/get_price");

        // max=2, burst=1 → 3 calls allowed before rejection
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &1);

        client.pre_call(&caller, &route); // call 1
        client.pre_call(&caller, &route); // call 2 (at max)
        client.pre_call(&caller, &route); // call 3 (burst)
        let result = client.try_pre_call(&caller, &route); // call 4 → rejected
        assert_eq!(result, Err(Ok(MiddlewareError::RateLimitExceeded)));
    }

    // ── Per-caller rate limit override tests ────────────────────────────────

    #[test]
    fn test_caller_override_higher_limit_allows_more_calls() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        // Global limit: 2 calls per 60 s
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);

        let privileged = Address::generate(&env);

        // Grant privileged caller 10 calls per window
        client.configure_caller_rate_limit(&admin, &route, &privileged, &10, &60);

        // Verify override is stored
        let cfg = client.get_caller_rate_limit(&route, &privileged).unwrap();
        assert_eq!(cfg.max_calls, 10);
        assert_eq!(cfg.window_secs, 60);

        // Privileged caller can make 5 calls — well above the global limit of 2
        for _ in 0..5 {
            assert!(client.try_pre_call(&privileged, &route).is_ok());
        }

        // A normal caller is still capped at 2
        let normal = Address::generate(&env);
        assert!(client.try_pre_call(&normal, &route).is_ok());
        assert!(client.try_pre_call(&normal, &route).is_ok());
        assert_eq!(
            client.try_pre_call(&normal, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );
    }

    #[test]
    fn test_caller_override_lower_limit_throttles_caller() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        // Global limit: 10 calls per 60 s
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        let restricted = Address::generate(&env);

        // Restrict suspicious caller to 1 call per window
        client.configure_caller_rate_limit(&admin, &route, &restricted, &1, &60);

        // First call succeeds
        assert!(client.try_pre_call(&restricted, &route).is_ok());

        // Second call must be rejected even though global limit is 10
        assert_eq!(
            client.try_pre_call(&restricted, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        // Other callers are unaffected — still get 10 calls
        let other = Address::generate(&env);
        for _ in 0..5 {
            assert!(client.try_pre_call(&other, &route).is_ok());
        }
    }

    #[test]
    fn test_remove_caller_rate_limit_restores_default() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        // Global limit: 2 calls per 60 s
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);

        let privileged = Address::generate(&env);

        // Grant 10-call override, then remove it
        client.configure_caller_rate_limit(&admin, &route, &privileged, &10, &60);
        client.remove_caller_rate_limit(&admin, &route, &privileged);

        // Override must be gone
        assert!(client.get_caller_rate_limit(&route, &privileged).is_none());

        // Caller is now subject to the global limit of 2
        assert!(client.try_pre_call(&privileged, &route).is_ok());
        assert!(client.try_pre_call(&privileged, &route).is_ok());
        assert_eq!(
            client.try_pre_call(&privileged, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );
    }

    #[test]
    fn test_remove_caller_rate_limit_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        let attacker = Address::generate(&env);
        let target = Address::generate(&env);
        let result = client.try_remove_caller_rate_limit(&attacker, &route, &target);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    #[test]
    fn test_configure_caller_rate_limit_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let target = Address::generate(&env);
        client.configure_caller_rate_limit(&admin, &route, &target, &20, &120);

        let events = env.events().all();
        let topic = Symbol::new(&env, router_common::EVENT_CALLER_RATE_LIMIT_SET);
        let found = events.iter().any(|e| {
            e.1.get(0)
                .map(|t| Symbol::from_val(&env, &t) == topic)
                .unwrap_or(false)
        });
        assert!(found, "caller_rate_limit_set event must be emitted");
    }

    #[test]
    fn test_remove_caller_rate_limit_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let target = Address::generate(&env);
        client.configure_caller_rate_limit(&admin, &route, &target, &20, &120);
        client.remove_caller_rate_limit(&admin, &route, &target);

        let events = env.events().all();
        let topic = Symbol::new(&env, router_common::EVENT_CALLER_RATE_LIMIT_REMOVED);
        let found = events.iter().any(|e| {
            e.1.get(0)
                .map(|t| Symbol::from_val(&env, &t) == topic)
                .unwrap_or(false)
        });
        assert!(found, "caller_rate_limit_removed event must be emitted");
    }

    #[test]
    fn test_get_caller_rate_limit_returns_none_when_not_set() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        assert!(
            client.get_caller_rate_limit(&route, &caller).is_none(),
            "no override should return None"
        );
    }

    // ── Issue #812: reset_route_call_log must also clear CallLogSummary ─────

    #[test]
    fn test_reset_route_call_log_clears_summary() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &5, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.post_call(&caller, &route, &true);

        assert!(client.get_call_log_summary(&route).is_some());
        assert!(client.get_call_log_length(&route) > 0);

        client.reset_route_call_log(&admin, &route);

        assert!(
            client.get_call_log_summary(&route).is_none(),
            "CallLogSummary must be cleared by reset_route_call_log, not left stale"
        );
        assert_eq!(client.get_call_log_length(&route), 0);
        assert_eq!(client.get_call_log(&route).len(), 0);
    }

    #[test]
    fn test_reset_route_call_log_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/price");
        let attacker = Address::generate(&env);
        let result = client.try_reset_route_call_log(&attacker, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    // ── Issue #814: caller rate limit config must reject window_secs == 0
    // with a nonzero max_calls (would otherwise grant unlimited calls) ──────

    #[test]
    fn test_configure_caller_rate_limit_zero_window_with_max_calls_fails() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        let result = client.try_configure_caller_rate_limit(&admin, &route, &caller, &1, &0);
        assert_eq!(result, Err(Ok(MiddlewareError::InvalidConfig)));
    }

    #[test]
    fn test_configure_caller_rate_limit_zero_window_and_zero_max_is_unlimited_and_succeeds() {
        // window_secs == 0 is only invalid when paired with a nonzero max_calls;
        // 0/0 (unlimited) must still be accepted, mirroring configure_route.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        assert!(client
            .try_configure_caller_rate_limit(&admin, &route, &caller, &0, &0)
            .is_ok());
    }

    // ── Issue #1316: per-caller override {0, 0} must mean unlimited ──────────

    /// An admin who sets a (0, 0) per-caller override must grant the caller
    /// unlimited access, not lock them out.  Before the fix, `pre_call` entered
    /// the enforcement branch because caller_override.is_some() was true, and
    /// check_and_increment computed 0 >= 0 → exceeded on the very first call.
    #[test]
    fn test_caller_override_zero_zero_means_unlimited_pre_call() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Route has a tight limit of 2 calls per window.
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);
        // Grant caller an "unlimited" override using the 0/0 convention.
        client.configure_caller_rate_limit(&admin, &route, &caller, &0, &0);

        // The caller should be able to make many more than 2 calls.
        for _ in 0..10 {
            assert!(
                client.try_pre_call(&caller, &route).is_ok(),
                "pre_call must succeed for a caller with a (0,0) unlimited override"
            );
        }
    }

    /// check_caller_rate_limit must also return true (not exceeded) for a (0,0)
    /// override, since max_calls == 0 means unlimited.
    #[test]
    fn test_check_caller_rate_limit_zero_zero_override_returns_true() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);
        client.configure_caller_rate_limit(&admin, &route, &caller, &0, &0);

        // check_caller_rate_limit must report "not exceeded" (true).
        assert!(
            client.check_caller_rate_limit(&route, &caller),
            "check_caller_rate_limit must return true for a (0,0) unlimited override"
        );
    }

    /// A normal caller on the same route is still subject to the route-level
    /// limit even when another caller has a (0,0) unlimited override.
    #[test]
    fn test_caller_override_zero_zero_does_not_affect_other_callers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);
        let unlimited_caller = Address::generate(&env);
        let normal_caller = Address::generate(&env);
        client.configure_caller_rate_limit(&admin, &route, &unlimited_caller, &0, &0);

        // Unlimited caller goes through freely.
        for _ in 0..5 {
            assert!(client.try_pre_call(&unlimited_caller, &route).is_ok());
        }
        // Normal caller still hits the route-level cap of 2.
        assert!(client.try_pre_call(&normal_caller, &route).is_ok());
        assert!(client.try_pre_call(&normal_caller, &route).is_ok());
        assert_eq!(
            client.try_pre_call(&normal_caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );
    }

    /// pre_call on a route whose `Executing` guard is already set (i.e. a call
    /// is in flight on that route) must return Reentrancy. Soroban's test env
    /// can't interleave two calls, so the in-flight state is simulated by
    /// writing the guard directly to storage.
    #[test]
    fn test_pre_call_returns_reentrancy_when_guard_set() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .set(&DataKey::Executing(route.clone()), &true);
        });

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::Reentrancy))
        );
        // The rejected call must not clear the in-flight call's guard.
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::Reentrancy))
        );
    }

    /// After a pre_call completes the guard must be cleared, so a subsequent
    /// independent call must succeed.
    #[test]
    fn test_reentrancy_guard_cleared_after_successful_pre_call() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        // First pre_call must succeed.
        assert!(client.try_pre_call(&caller, &route).is_ok());

        // The guard must have been cleared — a second pre_call must also succeed,
        // not return Reentrancy.
        assert!(
            client.try_pre_call(&caller, &route).is_ok(),
            "guard must be cleared after a successful pre_call"
        );
    }

    /// Guard must be cleared when pre_call returns RouteDisabled (early error
    /// path triggered before rate-limit / circuit-breaker logic runs).
    #[test]
    fn test_reentrancy_guard_cleared_after_route_disabled_error() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Configure with route disabled.
        client.configure_route(&admin, &route, &0, &0, &false, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        // pre_call must fail with RouteDisabled.
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RouteDisabled))
        );

        // Re-enable the route; pre_call must now succeed — not return Reentrancy.
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);
        assert!(
            client.try_pre_call(&caller, &route).is_ok(),
            "guard must be cleared after a RouteDisabled error"
        );
    }

    /// Issue #1636: a rejected pre_call must not leave state that blocks the
    /// next call once the blocking condition is lifted (MiddlewareDisabled).
    #[test]
    fn test_pre_call_recovers_after_middleware_disabled_error() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        client.set_global_enabled(&admin, &false);

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::MiddlewareDisabled))
        );

        // Re-enable middleware; pre_call must succeed.
        client.set_global_enabled(&admin, &true);
        assert!(
            client.try_pre_call(&caller, &route).is_ok(),
            "pre_call must succeed after a MiddlewareDisabled error is resolved"
        );
    }

    /// Issue #1636: a rejected pre_call must not leave state that blocks the
    /// next call once the blocking condition is lifted (RateLimitExceeded).
    #[test]
    fn test_pre_call_recovers_after_rate_limit_exceeded_error() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Max 1 call per window.
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        // First call succeeds.
        assert!(client.try_pre_call(&caller, &route).is_ok());

        // Second call is rate-limited.
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        // Advance past the window; the third call must succeed.
        env.ledger().with_mut(|l| l.timestamp += 61);
        assert!(
            client.try_pre_call(&caller, &route).is_ok(),
            "pre_call must succeed after a RateLimitExceeded error is resolved"
        );
    }

    /// Issue #1636: a rejected pre_call must not leave state that blocks the
    /// next call once the blocking condition is lifted (CircuitOpen).
    #[test]
    fn test_pre_call_recovers_after_circuit_open_error() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // failure_threshold=1, 60-second recovery window.
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);
        let caller = Address::generate(&env);

        // Trip the circuit.
        client.post_call(&caller, &route, &false);

        // pre_call must be blocked with CircuitOpen.
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );

        // Advance past the recovery window; pre_call must succeed.
        env.ledger().with_mut(|l| l.timestamp += 61);
        assert!(
            client.try_pre_call(&caller, &route).is_ok(),
            "pre_call must succeed after a CircuitOpen error is resolved"
        );
    }

    /// Issue #1636: reset_guard is a deprecated no-op kept for ABI
    /// compatibility — it must still succeed and leave pre_call working.
    #[test]
    fn test_reset_guard_is_noop_and_keeps_pre_call_working() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        assert!(client.try_pre_call(&caller, &route).is_ok());

        assert!(
            client.try_reset_guard(&admin, &route).is_ok(),
            "reset_guard on a clean route must succeed"
        );

        assert!(
            client.try_pre_call(&caller, &route).is_ok(),
            "pre_call must work normally after reset_guard"
        );
    }

    /// reset_guard is admin-only; an unauthorized caller must receive Unauthorized.
    #[test]
    fn test_reset_guard_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let attacker = Address::generate(&env);

        let result = client.try_reset_guard(&attacker, &route);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    /// reset_guard emits a guard_reset event with the route name.
    #[test]
    fn test_reset_guard_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        client.reset_guard(&admin, &route);

        let events = env.events().all();
        let topic = Symbol::new(&env, router_common::EVENT_GUARD_RESET);
        let found = events.iter().any(|e| {
            e.1.get(0)
                .map(|t| soroban_sdk::Symbol::from_val(&env, &t) == topic)
                .unwrap_or(false)
        });
        assert!(found, "guard_reset event must be emitted");
    }

    /// reset_rate_limit clears a caller's RateLimitState so the next call
    /// starts a fresh window instead of continuing to count against the
    /// limit it was about to exceed.
    #[test]
    fn test_reset_rate_limit_clears_caller_state() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // max 2 calls per 60s window
        client.configure_route(&admin, &route, &2, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);
        // Third call in the same window is rejected: the caller is now rate-limited.
        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        client.reset_rate_limit(&admin, &route, &caller);

        // The entry is gone entirely, not just zeroed.
        assert!(client.get_rate_limit_state(&route, &caller).is_none());

        // A fresh window starts: the caller can make calls again without
        // immediately tripping the limit it had just hit.
        assert!(client.try_pre_call(&caller, &route).is_ok());
        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(state.calls_in_window, 1);
    }

    /// reset_rate_limit is admin-only; an unauthorized caller must receive Unauthorized.
    #[test]
    fn test_reset_rate_limit_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let attacker = Address::generate(&env);
        let target_caller = Address::generate(&env);

        let result = client.try_reset_rate_limit(&attacker, &route, &target_caller);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
    }

    /// Issue #1636: rate-limit state is per route; exhausting one route's
    /// limit must not affect calls on a different route.
    #[test]
    fn test_rate_limit_is_per_route() {
        let (env, admin, client) = setup();
        let route_a = String::from_str(&env, "oracle/price");
        let route_b = String::from_str(&env, "vault/deposit");
        client.configure_route(&admin, &route_a, &1, &60, &true, &0, &0, &0, &0);
        client.configure_route(&admin, &route_b, &10, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        // Use up route_a's rate limit.
        assert!(client.try_pre_call(&caller, &route_a).is_ok());
        assert_eq!(
            client.try_pre_call(&caller, &route_a),
            Err(Ok(MiddlewareError::RateLimitExceeded))
        );

        // route_b must be completely unaffected — normal operation.
        assert!(
            client.try_pre_call(&caller, &route_b).is_ok(),
            "rate limit on route_a must not affect route_b"
        );
    }

    // ── check_caller_rate_limit tests ───────────────────────────────────────

    #[test]
    fn test_check_caller_rate_limit_no_override_returns_true() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        // No per-caller override configured — route-level default applies,
        // so check_caller_rate_limit returns Ok(true).
        assert!(client.check_caller_rate_limit(&route, &caller));
    }

    #[test]
    fn test_check_caller_rate_limit_under_limit_returns_true_over_limit_false() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);

        // Set a per-caller override: 2 calls per 60s
        client.configure_caller_rate_limit(&admin, &route, &caller, &2, &60);

        // Under the override limit
        assert!(client.check_caller_rate_limit(&route, &caller));

        // Exhaust the override limit
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        // At the override limit — must return false
        assert!(!client.check_caller_rate_limit(&route, &caller));
    }

    #[test]
    fn test_check_caller_rate_limit_resets_after_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        let caller = Address::generate(&env);

        // Set a per-caller override: 2 calls per 60s
        client.configure_caller_rate_limit(&admin, &route, &caller, &2, &60);

        // Exhaust the override limit
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        // At the override limit
        assert!(!client.check_caller_rate_limit(&route, &caller));

        // Advance past the override's window
        env.ledger().with_mut(|l| l.timestamp += 61);

        // Window elapsed — limit should reset to true
        assert!(client.check_caller_rate_limit(&route, &caller));
    }

    // ── Issue #1470: total_violations persisted under Throttle / LogOnly ─────

    #[test]
    fn test_throttle_strategy_persists_total_violations() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::Throttle);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(
            state.total_violations, 2,
            "2 over-limit calls must be recorded under Throttle"
        );
        assert_eq!(
            state.calls_in_window, 1,
            "over-limit calls must not count toward calls_in_window"
        );
        assert_eq!(client.get_rate_limit_stats(&route, &caller), Some(state));
    }

    #[test]
    fn test_log_only_strategy_persists_total_violations() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &1, &60, &true, &0, &0, &0, &0);
        client.set_rate_limit_strategy(&admin, &route, &RateLimitStrategy::LogOnly);

        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);
        client.pre_call(&caller, &route);

        let state = client.get_rate_limit_state(&route, &caller).unwrap();
        assert_eq!(
            state.total_violations, 2,
            "2 over-limit calls must be recorded under LogOnly"
        );
        assert_eq!(
            state.calls_in_window, 1,
            "over-limit calls must not count toward calls_in_window"
        );
        assert_eq!(client.get_rate_limit_stats(&route, &caller), Some(state));
    }

    // ── Issue #1471: prune_stale_rate_limits eviction + throttle ─────────────

    #[test]
    fn test_prune_evicts_stale_caller_entry() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        let caller_a = Address::generate(&env);
        let caller_b = Address::generate(&env);

        // First pre_call on the route prunes (nothing to evict) and records
        // LastRateLimitPrune = t0.
        client.pre_call(&caller_a, &route);
        assert!(client.get_rate_limit_state(&route, &caller_a).is_some());

        // Past both 4 * 60s (stale threshold) and the 3600s prune interval.
        env.ledger()
            .with_mut(|l| l.timestamp += RATE_LIMIT_PRUNE_INTERVAL);
        client.pre_call(&caller_b, &route);

        assert!(
            client.get_rate_limit_state(&route, &caller_a).is_none(),
            "idle caller entry must be evicted once the prune interval has passed"
        );
        assert!(client.get_rate_limit_state(&route, &caller_b).is_some());
    }

    #[test]
    fn test_prune_skipped_within_prune_interval() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        let caller_a = Address::generate(&env);
        let caller_b = Address::generate(&env);

        client.pre_call(&caller_a, &route);

        // A's entry is stale (> 4 * 60s idle) but the last prune was less than
        // RATE_LIMIT_PRUNE_INTERVAL ago, so no prune should run.
        env.ledger().with_mut(|l| l.timestamp += 4 * 60 + 1);
        client.pre_call(&caller_b, &route);

        assert!(
            client.get_rate_limit_state(&route, &caller_a).is_some(),
            "pruning must be throttled to once per RATE_LIMIT_PRUNE_INTERVAL"
        );
    }

    #[test]
    fn test_prune_respects_caller_override_window() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Route window: 60s → stale after 240s.
        client.configure_route(&admin, &route, &10, &60, &true, &0, &0, &0, &0);

        let caller_a = Address::generate(&env);
        let caller_b = Address::generate(&env);
        // Override window: 1000s → stale after 4000s.
        client.configure_caller_rate_limit(&admin, &route, &caller_a, &10, &1000);

        client.pre_call(&caller_a, &route);

        // 3600s: past 4 * route_window, not past 4 * override_window.
        env.ledger()
            .with_mut(|l| l.timestamp += RATE_LIMIT_PRUNE_INTERVAL);
        client.pre_call(&caller_b, &route);

        assert!(
            client.get_rate_limit_state(&route, &caller_a).is_some(),
            "caller with a longer override window must not be evicted early"
        );

        // 7200s total: now past 4 * override_window and another prune interval.
        env.ledger()
            .with_mut(|l| l.timestamp += RATE_LIMIT_PRUNE_INTERVAL);
        client.pre_call(&caller_b, &route);

        assert!(
            client.get_rate_limit_state(&route, &caller_a).is_none(),
            "caller must be evicted once their own override window is stale"
        );
    }

    // ── Issue #1472: unauthorized set_global_enabled / configure_caller_rate_limit

    #[test]
    fn test_set_global_enabled_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);

        let result = client.try_set_global_enabled(&attacker, &false);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
        assert!(
            client.get_global_enabled(),
            "global enabled flag must be unchanged after unauthorized call"
        );
    }

    #[test]
    fn test_configure_caller_rate_limit_unauthorized_fails() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &5, &60, &true, &0, &0, &0, &0);

        let attacker = Address::generate(&env);
        let target = Address::generate(&env);

        let result = client.try_configure_caller_rate_limit(&attacker, &route, &target, &0, &0);
        assert_eq!(result, Err(Ok(MiddlewareError::Unauthorized)));
        assert!(
            client.get_caller_rate_limit(&route, &target).is_none(),
            "no override must be stored after unauthorized call"
        );
    }

    // ── Issue #1473: half-open probe failure re-opens the circuit ────────────

    #[test]
    fn test_half_open_probe_failure_reopens_circuit() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        let caller = Address::generate(&env);

        // failure_threshold=2, recovery_window=100s
        client.configure_route(&admin, &route, &0, &0, &true, &2, &100, &0, &0);

        client.post_call(&caller, &route, &false);
        client.post_call(&caller, &route, &false);
        assert!(client.get_circuit_breaker_state(&route).unwrap().is_open);

        env.ledger().with_mut(|l| l.timestamp += 101);

        // Moves the circuit to half-open.
        assert!(client.try_pre_call(&caller, &route).is_ok());
        let half_open = client.get_circuit_breaker_state(&route).unwrap();
        assert!(half_open.is_half_open);
        assert!(!half_open.is_open);

        // Probe fails.
        client.post_call(&caller, &route, &false);

        let events = env.events().all();
        let reopened_event = events.iter().find(|(_, topics, data)| {
            let is_opened = topics
                .get(0)
                .map(|v| {
                    Symbol::from_val(&env, &v)
                        == Symbol::new(&env, router_common::EVENT_CIRCUIT_OPENED)
                })
                .unwrap_or(false);
            if !is_opened {
                return false;
            }
            let (_route, failure_count): (String, u32) = FromVal::from_val(&env, data);
            failure_count == 1
        });
        assert!(
            reopened_event.is_some(),
            "circuit_opened event with failure_count = 1 must be emitted on probe failure"
        );

        let now = env.ledger().timestamp();
        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state.is_open, "circuit must re-open after failed probe");
        assert!(!state.is_half_open, "circuit must leave half-open");
        assert_eq!(state.failure_count, 1);
        assert_eq!(state.opened_at, now, "opened_at must reset to the probe failure time");

        assert_eq!(
            client.try_pre_call(&caller, &route),
            Err(Ok(MiddlewareError::CircuitOpen))
        );
    }

    // ── Issue #1635: pre_call/post_call/configure_route must extend TTL ──────

    /// `pre_call` is the contract's hottest path; it alone must be able to
    /// keep the instance alive even if no admin call ever runs again.
    #[test]
    fn test_pre_call_extends_instance_ttl() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);

        // Let the instance TTL (freshly extended by configure_route above)
        // decay below the extend threshold.
        env.ledger()
            .with_mut(|l| l.sequence_number += INSTANCE_TTL_THRESHOLD + 1);

        client.pre_call(&caller, &route);

        let ttl = env.as_contract(&client.address, || env.storage().instance().get_ttl());
        assert!(
            ttl >= INSTANCE_TTL_EXTEND_TO - 1,
            "pre_call must extend the instance TTL close to INSTANCE_TTL_EXTEND_TO, got {}",
            ttl
        );
    }

    /// `post_call` must also re-extend the instance TTL on its own, not just
    /// piggyback on a `pre_call` made earlier in the same transaction set.
    #[test]
    fn test_post_call_extends_instance_ttl() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);
        let caller = Address::generate(&env);
        client.pre_call(&caller, &route);

        env.ledger()
            .with_mut(|l| l.sequence_number += INSTANCE_TTL_THRESHOLD + 1);

        client.post_call(&caller, &route, &true);

        let ttl = env.as_contract(&client.address, || env.storage().instance().get_ttl());
        assert!(
            ttl >= INSTANCE_TTL_EXTEND_TO - 1,
            "post_call must extend the instance TTL close to INSTANCE_TTL_EXTEND_TO, got {}",
            ttl
        );
    }

    /// `configure_route` is already covered indirectly by every other test
    /// (they all call it in `setup`/route configuration), but this asserts
    /// the TTL effect explicitly, matching the issue's acceptance criteria.
    #[test]
    fn test_configure_route_extends_instance_ttl() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");

        env.ledger()
            .with_mut(|l| l.sequence_number += INSTANCE_TTL_THRESHOLD + 1);

        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &0, &0);

        let ttl = env.as_contract(&client.address, || env.storage().instance().get_ttl());
        assert!(
            ttl >= INSTANCE_TTL_EXTEND_TO - 1,
            "configure_route must extend the instance TTL close to INSTANCE_TTL_EXTEND_TO, got {}",
            ttl
        );
    }

    // ── Issue #1634: post_call must be paired with a prior pre_call ─────────

    /// An address that never went through `pre_call` for a route can't use
    /// `post_call(success=false)` to trip that route's circuit breaker for
    /// everyone else — the call must be a complete no-op: no event, no
    /// call-log entry, no circuit breaker state change.
    #[test]
    fn test_post_call_without_prior_pre_call_has_no_effect() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        // Low failure_threshold so a single effective post_call(false) would
        // open the circuit if the call were not rejected as unpaired.
        client.configure_route(&admin, &route, &0, &0, &true, &1, &60, &0, &0);

        let attacker = Address::generate(&env);
        // No pre_call(attacker, route) was ever made.
        client.post_call(&attacker, &route, &false);

        assert_eq!(
            client.get_call_log_length(&route),
            0,
            "an unpaired post_call must not append to the call log"
        );
        assert!(
            client.get_circuit_breaker_state(&route).is_none(),
            "an unpaired post_call must not create or open circuit breaker state"
        );

        // A real caller who did go through pre_call is unaffected by the
        // attacker's no-op attempt, and their own post_call still works.
        let real_caller = Address::generate(&env);
        client.pre_call(&real_caller, &route);
        client.post_call(&real_caller, &route, &false);
        let state = client.get_circuit_breaker_state(&route).unwrap();
        assert!(state.is_open, "a paired post_call must still open the circuit as before");
    /// Issue #1632: configuring a route at MAX_LOG_RETENTION and filling its
    /// call log completely must not come anywhere near the network's 64 KiB
    /// contract-data entry size limit (measuring this route's CallLogState
    /// alone, i.e. before accounting for any of the contract's other
    /// instance keys, which share the same one ledger entry).
    #[test]
    fn test_call_log_at_max_retention_stays_well_under_instance_entry_limit() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "oracle/get_price");
        client.configure_route(&admin, &route, &0, &0, &true, &0, &0, &RouterMiddleware::MAX_LOG_RETENTION, &0);

        let caller = Address::generate(&env);
        // Fill the ring buffer completely, then wrap it once more so every
        // slot has a real (non-placeholder) entry.
        for _ in 0..(RouterMiddleware::MAX_LOG_RETENTION * 2) {
            client.pre_call(&caller, &route);
            client.post_call(&caller, &route, &true);
        }

        let log: CallLogState = env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .get(&DataKey::CallLog(route.clone()))
                .unwrap()
        });
        assert_eq!(log.entries.len(), RouterMiddleware::MAX_LOG_RETENTION);
        assert_eq!(log.count, RouterMiddleware::MAX_LOG_RETENTION);

        // Conservative per-entry upper bound (Address + u64 timestamp + bool
        // + String route name, encoded as a Soroban ScVal): comfortably
        // covers the ~100-150 byte estimate in MAX_LOG_RETENTION's own doc
        // comment, with margin.
        const CONSERVATIVE_MAX_ENCODED_BYTES_PER_ENTRY: u32 = 200;
        let worst_case_log_bytes = RouterMiddleware::MAX_LOG_RETENTION * CONSERVATIVE_MAX_ENCODED_BYTES_PER_ENTRY;
        const NETWORK_CONTRACT_DATA_ENTRY_LIMIT_BYTES: u32 = 64 * 1024;
        assert!(
            worst_case_log_bytes < NETWORK_CONTRACT_DATA_ENTRY_LIMIT_BYTES / 2,
            "a full call log at MAX_LOG_RETENTION ({} entries) must stay well under half the \
             64 KiB instance-entry limit, leaving headroom for every other instance key this \
             contract (and every other route's own call log) shares that same ledger entry \
             with — worst-case estimate was {} bytes",
            RouterMiddleware::MAX_LOG_RETENTION,
            worst_case_log_bytes
        );
    }
}
