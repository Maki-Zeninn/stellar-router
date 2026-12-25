#![no_std]

//! # router-core
//!
//! Central dispatcher for the stellar-router suite.
//! Routes calls to registered contracts by name and enforces access control.
//! Route addresses are stored and resolved in router-core's own storage; it does
//! not depend on router-registry.
//!
//! ## Features
//! - Route calls to contracts by name (resolved from router-core's own route storage)
//! - Admin-controlled route registration and removal
//! - Pause/unpause individual routes or all routing
//! - Event emission on every route operation
//!
//! ## Events (following naming convention: past tense verbs in snake_case)
//! - `route_registered` ΓÇö Route registered (route_name, address)
//! - `route_updated` ΓÇö Route updated (route_name)
//! - `route_overwritten` ΓÇö Route overwritten by same name (route_name, old_address, new_address)
//! - `route_removed` ΓÇö Route removed (route_name)
//! - `route_paused` ΓÇö Route paused/unpaused (route_name, paused)
//! - `route_resolve_paused` - unused: `resolve` returns `Err` on a paused
//!   route and the host discards events from a failing invocation, so this
//!   topic is never actually published. Kept defined in `router_common` for
//!   source compatibility.
//! - `routed` ΓÇö Route resolved (route_name, address)
//! - `router_paused` ΓÇö Router globally paused/unpaused (paused)
//! - `metadata_updated` ΓÇö Route metadata updated (route_name, has_metadata: bool)
//! - `route_tag_added` ΓÇö Route tag added (route_name, tag)
//! - `route_tag_removed` ΓÇö Route tag removed (route_name, tag)
//! - `route_ttl_set` ΓÇö Route TTL set at registration (route_name, expiry_ledger)
//! - `route_ttl_extended` ΓÇö Route TTL extended (route_name, new_expiry_ledger)
//! - `route_resolve_expired` - unused: `resolve` returns `Err` on an expired
//!   route and the host discards events from a failing invocation, so this
//!   topic is never actually published. Kept defined in `router_common` for
//!   source compatibility.
//! - `alias_added` ΓÇö Route alias added (existing_name, alias_name)
//! - `alias_removed` ΓÇö Route alias removed (alias_name)
//! - `alias_resolved` - Route alias resolved, only when resolution succeeds
//!   (alias_name, selected_route_name)
//! - `best_route_selected` ΓÇö Best route selected (route_name, best_score)
//! - `route_scored` ΓÇö Route score updated (route_name, liquidity_score, fee_bps, reliability_score)
//! - `max_routes_updated` ΓÇö Max route count limit updated (old_max, new_max)
//! - `scoring_weights_updated` ΓÇö Scoring weights updated (liquidity_weight, reliability_weight, fee_divisor)
//! - `admin_transferred` ΓÇö Admin transferred (old_admin, new_admin)
//! - `route_registered` — Route registered (route_name, address)
//! - `route_updated` — Route updated (route_name)
//! - `route_overwritten` — Route overwritten by same name (route_name, old_address, new_address)
//! - `route_removed` — Route removed (route_name)
//! - `route_paused` — Route paused/unpaused (route_name, paused)
//! - `route_resolve_paused` — Route resolution paused (route_name)
//! - `routed` — Route resolved (route_name, address)
//! - `router_paused` — Router globally paused/unpaused (paused)
//! - `metadata_updated` — Route metadata updated (route_name, has_metadata: bool)
//! - `route_tag_added` — Route tag added (route_name, tag)
//! - `route_tag_removed` — Route tag removed (route_name, tag)
//! - `route_ttl_set` — Route TTL set at registration (route_name, expiry_ledger)
//! - `route_ttl_extended` — Route TTL extended (route_name, new_expiry_ledger)
//! - `route_resolve_expired` — Route resolution attempted on an expired route (route_name)
//! - `alias_added` — Route alias added (existing_name, alias_name)
//! - `alias_removed` — Route alias removed (alias_name)
//! - `alias_resolved` — Route alias resolved (alias_name, selected_route_name)
//! - `best_route_selected` — Best route selected (route_name, best_score)
//! - `route_scored` — Route score updated (route_name, liquidity_score, fee_bps, reliability_score)
//! - `max_routes_updated` — Max route count limit updated (old_max, new_max)
//! - `scoring_weights_updated` — Scoring weights updated (liquidity_weight, reliability_weight, fee_divisor)
//! - `admin_transferred` — Admin transferred (old_admin, new_admin)

pub mod scoring;
pub mod groups;

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, Map, String, Symbol, Vec,
};
#[cfg(test)]
extern crate alloc;

// ── Storage Keys ──────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    Admin,
    Route(String), // name -> RouteEntry
    RouteNames,
    RouteCount, // u32: O(1) counter kept in sync with RouteNames
    MaxRoutes,  // u32: upper bound on the number of registered routes
    Paused,
    TotalRouted,
    Alias(String),        // alias -> original_name
    Aliases,              // Vec<String> of all alias names
    Score(String),        // name -> RouteScore
    Metadata(String),     // name -> RouteMetadata (stored separately; avoids nested contracttype)
    Dependencies(String), // name -> Vec<String> of direct dependencies
    Dependents(String), // name -> Vec<String> of routes that declare `name` as a dependency (reverse index)
    BestRoute,          // cached name of the highest-scoring non-paused route, if any

    /// Configurable weights used by the composite scoring formula.
    ScoringWeights,
    /// Traffic split configuration for a route name.
    Split(String),
}

// ── Constants ────────────────────────────────────────────────────────────────

/// Maximum allowed length (in characters) for a [`RouteMetadata`] description.
pub const MAX_METADATA_DESCRIPTION_LEN: u32 = 256;

/// Maximum allowed number of tags in a [`RouteMetadata`].
pub const MAX_METADATA_TAGS: u32 = 5;

/// Maximum allowed length (in bytes) for a single tag in a [`RouteMetadata`].
///
/// This matches the size of the fixed stack buffer tags are copied into for
/// whitespace-only validation, so a tag longer than this must be rejected
/// with [`RouterError::InvalidMetadata`] *before* the copy instead of
/// panicking on an out-of-range slice index.
pub const MAX_METADATA_TAG_LEN: usize = 256;

// ── Types ─────────────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteMetadata {
    /// Human-readable description (max [`MAX_METADATA_DESCRIPTION_LEN`] chars)
    pub description: String,
    /// Tags for categorization (max [`MAX_METADATA_TAGS`] tags)
    pub tags: Vec<String>,
    /// Owner address (use the zero/contract address as sentinel for "no owner")
    pub owner: Address,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteEntry {
    /// Resolved contract address for this route
    pub address: Address,
    /// Human-readable route name
    pub name: String,
    /// Whether this specific route is paused
    pub paused: bool,
    /// Who last updated this route
    pub updated_by: Address,
    /// Absolute ledger sequence number after which this route is expired.
    /// `None` means the route is permanent (no TTL).
    pub expires_at: Option<u32>,
}

/// A single route entry for [`RouterCore::register_routes_batch`].
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteRegisterInput {
    /// The route name to register.
    pub name: String,
    /// The contract address the route should resolve to.
    pub address: Address,
}

/// A single route/score pair for [`RouterCore::set_route_scores_batch`].
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteScoreInput {
    /// The name of the route to score. Must already be registered.
    pub name: String,
    /// The score to assign to this route.
    pub score: RouteScore,
}

/// Maximum upper bound allowed for route scores, including fee basis points.
pub const MAX_SCORE_VALUE: u32 = 100;

/// Default cap on simultaneously registered routes, used when `initialize`
/// is called without `max_routes` and no `MaxRoutes` value is stored.
pub const DEFAULT_MAX_ROUTES: u32 = 1_000;

/// Maximum allowed multiplier for each configurable scoring weight.
///
/// Keeping weights bounded prevents the composite-score calculation from
/// overflowing `i64` when multiplied by the route-score upper bound.
pub const MAX_SCORING_WEIGHT: i64 = 1_000;

/// Scoring attributes for a route used in path selection.
///
/// Higher scores indicate more preferred routes. The composite score is
/// computed as: `liquidity_weight * liquidity_score + reliability_weight * reliability_score - fee_bps / fee_divisor`.
/// All fields are set by the admin and reflect off-chain measurements.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteScore {
    /// Liquidity depth score (0–[`MAX_SCORE_VALUE`]). Higher = more liquid.
    pub liquidity_score: u32,
    /// Fee rate in basis points (e.g., 30 = 0.30%). Lower = cheaper.
    pub fee_bps: u32,
    /// Historical reliability score (0–[`MAX_SCORE_VALUE`]). Higher = more reliable.
    pub reliability_score: u32,
}

/// Configurable weights for the composite route-scoring formula.
///
/// The composite score is:
/// `liquidity_weight * liquidity_score + reliability_weight * reliability_score - fee_bps / fee_divisor`
///
/// Stored under [`DataKey::ScoringWeights`] and set by an admin via
/// [`RouterCore::set_scoring_weights`].  When no weights have been configured
/// the system falls back to [`DEFAULT_SCORING_WEIGHTS`].
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ScoringWeights {
    /// Multiplier applied to `liquidity_score`. Default: 1.
    pub liquidity_weight: i64,
    /// Multiplier applied to `reliability_score`. Default: 1.
    pub reliability_weight: i64,
    /// Divisor applied to `fee_bps` (must be > 0). Default: 10.
    pub fee_divisor: i64,
}

/// Default scoring weights used when none have been explicitly configured via
/// [`RouterCore::set_scoring_weights`].
///
/// Values: `liquidity_weight = 1`, `reliability_weight = 1`, `fee_divisor = 10`.
pub const DEFAULT_SCORING_WEIGHTS: ScoringWeights = ScoringWeights {
    liquidity_weight: 1,
    reliability_weight: 1,
    fee_divisor: 10,
};

/// A single weighted target for A/B traffic splitting.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct SplitTarget {
    /// The route name to forward traffic to.
    pub route: String,
    /// Relative traffic weight for this target.
    pub weight: u32,
}

/// Traffic split configuration for a route.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct SplitConfig {
    pub targets: Vec<SplitTarget>,
    pub total_weight: u32,
}

/// Health status for a single route.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteHealth {
    pub name: String,
    pub registered: bool,
    pub paused: bool,
    pub expired: bool,
    pub address: Option<Address>,
}

/// Overall health report for the router.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct HealthReport {
    pub router_paused: bool,
    pub route_count: u32,
    pub routes: Vec<RouteHealth>,
}


/// Resolution-specific errors returned by [`RouterCore::batch_resolve`].
///
/// Mirrors the subset of [`RouterError`] variants that `resolve` can produce,
/// represented as a `contracttype` so it can be embedded in a `Vec`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveError {
    RouterPaused,
    RouteNotFound,
    RoutePaused,
    NotInitialized,
    RouteExpired,
}

/// Per-entry result returned by [`RouterCore::batch_resolve`].
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum BatchResolveResult {
    Ok(Address),
    Err(ResolveError),
}

/// Aggregate statistics about the current router state.
///
/// Returned by [`RouterCore::get_stats`]. All counters are computed in a
/// single O(n) pass over the registered route set so callers get a consistent
/// snapshot without needing to iterate routes themselves.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouterStats {
    /// Total number of routes currently registered (including paused and expired).
    pub total_routes: u32,
    /// Routes that are neither paused nor past their TTL.
    pub active_routes: u32,
    /// Routes that are explicitly paused (paused flag set to true).
    pub paused_routes: u32,
    /// Routes whose TTL has lapsed (expires_at < current ledger sequence).
    pub expired_routes: u32,
    /// Number of registered aliases.
    pub alias_count: u32,
    /// Number of routes that have a score assigned.
    pub scored_routes: u32,
}

// ── Errors ────────────────────────────────────────────────────────────────────

/// Errors returned by the router-core contract. Each function's `# Errors`
/// section lists the variants it can return and when.
#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum RouterError {
    /// `initialize` was called but the contract already has an admin set.
    AlreadyInitialized = 1,
    /// An entry point that needs the stored admin was called before `initialize`.
    NotInitialized = 2,
    /// `caller` is not the stored admin.
    Unauthorized = 3,
    /// No route (or alias) is registered under the requested name.
    RouteNotFound = 4,
    /// The route, or a route it depends on, is paused.
    RoutePaused = 5,
    /// The whole router is paused with `set_paused`.
    RouterPaused = 6,
    /// A route or alias with this name is already registered.
    RouteAlreadyExists = 7,
    /// The route name fails validation, or a route cap of zero was requested.
    InvalidRouteName = 8,
    /// Route metadata exceeds its size limits or has an empty or blank tag.
    InvalidMetadata = 9,
    /// The dependency would create a cycle in the route dependency graph.
    CircularDependency = 10,
    /// The route cannot be removed because other routes depend on it.
    RouteInUse = 11,
    /// The address is the zero address.
    InvalidAddress = 12,
    /// The route's TTL has lapsed; extend it before it expires.
    RouteExpired = 13,
    /// A route score field is above `MAX_SCORE_VALUE`.
    InvalidScore = 14,
    /// A route TTL or TTL extension of zero ledgers was requested.
    InvalidTtlExtension = 15,
    /// Dependency resolution went deeper than `MAX_RECURSION_DEPTH`.
    RecursionLimitExceeded = 16,
    /// Registering the route would exceed the configured maximum number of routes.
    TooManyRoutes = 17,
    /// `fee_divisor` must be positive (> 0) when configuring scoring weights.
    InvalidScoringWeights = 18,
    /// A batch input exceeded its documented maximum size.
    BatchTooLarge = 19,
}

/// Maximum allowed recursion depth for dependency resolution.
const MAX_RECURSION_DEPTH: u32 = 10;

/// Maximum number of names accepted by [`RouterCore::batch_resolve`] in a
/// single call. Larger inputs are rejected with [`RouterError::BatchTooLarge`]
/// instead of exhausting the transaction budget with an opaque host error.
pub const MAX_BATCH_RESOLVE: u32 = 50;

// ── Constants ─────────────────────────────────────────────────────────────────

/// The Stellar "zero" address — used as a sentinel for "no owner" / invalid address checks.
///
/// A single source-of-truth for the literal so that a typo in one validation
/// point cannot silently diverge from another, and any future change only
/// needs to be made here.
const ZERO_ADDRESS_STR: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF";

/// Minimum remaining TTL (in ledgers) before instance storage is extended.
/// ~30 days at 5 s/ledger.
const INSTANCE_TTL_THRESHOLD: u32 = 17280 * 30;

/// Target TTL (in ledgers) applied to instance storage on every entry point.
/// ~60 days at 5 s/ledger.
const INSTANCE_TTL_EXTEND_TO: u32 = 17280 * 60;

// ── Contract ──────────────────────────────────────────────────────────────────

/// Returns `true` if `entry` has a TTL set and the current ledger sequence
/// number exceeds its expiry ledger. Routes with `expires_at: None` never expire.
pub(crate) fn is_route_expired(env: &Env, entry: &RouteEntry) -> bool {
    entry
        .expires_at
        .is_some_and(|exp| env.ledger().sequence() > exp)
}

#[contract]
pub struct RouterCore;

#[contractimpl]
impl RouterCore {
    /// Replace this contract's WASM after authenticating the configured admin.
    ///
    /// The hash must refer to WASM uploaded to the network before this call.
    /// Instance storage is preserved by Soroban's in-place upgrade operation.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), RouterError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;
        let event_hash = new_wasm_hash.clone();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_UPGRADED),),
            (caller, event_hash),
        );
        Ok(())
    }
    /// Initialize the router with an admin address.
    ///
    /// Sets up the admin, marks the router as unpaused, and resets the total
    /// routed counter to zero. Must be called exactly once before any other
    /// function.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The address that will have admin privileges over this router.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::AlreadyInitialized`] ΓÇö if the contract has already been initialized.
    /// * [`RouterError::InvalidRouteName`] ΓÇö if `max_routes` is `Some(0)`.
    pub fn initialize(
        env: Env,
        admin: Address,
        max_routes: Option<u32>,
    ) -> Result<(), RouterError> {
        admin.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(RouterError::AlreadyInitialized);
        }
        if max_routes == Some(0) {
            return Err(RouterError::InvalidRouteName);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::RouteNames, &Vec::<String>::new(&env));
        env.storage()
            .instance()
            .set(&DataKey::Aliases, &Vec::<String>::new(&env));
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage().instance().set(&DataKey::TotalRouted, &0u64);
        env.storage().instance().set(&DataKey::RouteCount, &0u32);
        let cap: u32 = max_routes.unwrap_or(DEFAULT_MAX_ROUTES);
        env.storage().instance().set(&DataKey::MaxRoutes, &cap);
        Ok(())
    }

    /// Register a new route by name pointing to a contract address.
    ///
    /// Associates a human-readable `name` with a target contract `address`.
    /// The route starts in an unpaused state. Caller must be the admin.
    pub fn register_route(
        env: Env,
        caller: Address,
        name: String,
        address: Address,
        metadata: Option<RouteMetadata>,
    ) -> Result<(), RouterError> {
        Self::register_route_internal(&env, &caller, name, address, metadata, None)
    }


    /// Register a new route by name with an optional time-to-live.
    ///
    /// Like [`register_route`](Self::register_route), but accepts `ttl_ledgers`
    /// to make the route expire automatically. If `ttl_ledgers` is `Some(n)`,
    /// the route's expiry is set to `n` ledgers from the current ledger
    /// sequence number; once the ledger sequence exceeds that value, [`resolve`](Self::resolve)
    /// returns [`RouterError::RouteExpired`] and the route is excluded from
    /// [`get_all_routes`](Self::get_all_routes). If `ttl_ledgers` is `None`, the
    /// route is permanent, identical to `register_route`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - A unique human-readable identifier for the route.
    /// * `address` - The contract address this route resolves to.
    /// * `ttl_ledgers` - Number of ledgers from now until expiry, or `None` for no expiry.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteAlreadyExists`] ΓÇö if a route with `name` already exists.
    /// * [`RouterError::InvalidRouteName`] ΓÇö if `name` is invalid.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn register_route_with_ttl(
        env: Env,
        caller: Address,
        name: String,
        address: Address,
        ttl_ledgers: Option<u32>,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if ttl_ledgers == Some(0) {
            return Err(RouterError::InvalidTtlExtension);
        }

        let expires_at = ttl_ledgers.map(|ttl| env.ledger().sequence().saturating_add(ttl));

        Self::register_route_internal(&env, &caller, name.clone(), address, None, expires_at)?;

        if let Some(exp) = expires_at {
            env.events().publish(
                (Symbol::new(&env, router_common::EVENT_ROUTE_TTL_SET),),
                (name, exp),
            );
        }

        Ok(())
    }

    /// Get the expiry ledger sequence number for a route.
    ///
    /// Returns `None` if the route does not exist or has no TTL (permanent).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The name of the route.
    ///
    /// # Returns
    /// `Some(expiry_ledger)` if the route has a TTL, `None` otherwise.
    pub fn get_route_expiry(env: Env, name: String) -> Option<u32> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, RouteEntry>(&DataKey::Route(name))
            .and_then(|entry| entry.expires_at)
    }

    /// Extend the TTL of a route that has not yet expired.
    ///
    /// If the route currently has a TTL, the new expiry is `additional_ledgers`
    /// past its existing expiry (extensions stack). If the route is permanent
    /// (no TTL set), this gives it a TTL of `additional_ledgers` ledgers from
    /// now. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The name of the route to extend.
    /// * `additional_ledgers` - Number of ledgers to add to the route's expiry.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if no route with `name` exists.
    /// * [`RouterError::RouteExpired`] ΓÇö if the route has already expired; extend before expiry.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn extend_route_ttl(
        env: Env,
        caller: Address,
        name: String,
        additional_ledgers: u32,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if additional_ledgers == 0 {
            return Err(RouterError::InvalidTtlExtension);
        }

        let mut entry: RouteEntry = env
            .storage()
            .instance()
            .get(&DataKey::Route(name.clone()))
            .ok_or(RouterError::RouteNotFound)?;

        if is_route_expired(&env, &entry) {
            return Err(RouterError::RouteExpired);
        }

        let current_ledger = env.ledger().sequence();
        let base = entry.expires_at.unwrap_or(current_ledger);
        let new_expiry = base.saturating_add(additional_ledgers);

        entry.expires_at = Some(new_expiry);
        entry.updated_by = caller;
        env.storage()
            .instance()
            .set(&DataKey::Route(name.clone()), &entry);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_TTL_EXTENDED),),
            (name, new_expiry),
        );

        Ok(())
    }

    /// Update an existing route to point to a new address.
    ///
    /// Replaces the contract address for an existing route. The route must
    /// already exist. Caller must be the admin. Emits both a `route_updated`
    /// event and a `route_overwritten` event carrying the old and new addresses
    /// so that off-chain observers can detect unintended redirections.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The name of the route to update.
    /// * `new_address` - The new contract address for this route.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if no route with `name` exists.
    /// * [`RouterError::InvalidAddress`] ΓÇö if `new_address` is the zero address.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn update_route(
        env: Env,
        caller: Address,
        name: String,
        new_address: Address,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        // Validate address is not the zero address (issue #1278)
        // Validate address is not the zero address (same guard as register_route)
        if Self::is_zero_address(&env, &new_address) {
            return Err(RouterError::InvalidAddress);
        }

        let mut entry: RouteEntry = env
            .storage()
            .instance()
            .get(&DataKey::Route(name.clone()))
            .ok_or(RouterError::RouteNotFound)?;

        let old_address = entry.address.clone();
        entry.address = new_address.clone();
        entry.updated_by = caller;
        env.storage()
            .instance()
            .set(&DataKey::Route(name.clone()), &entry);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_UPDATED),),
            name.clone(),
        );

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_OVERWRITTEN),),
            (name.clone(), old_address, new_address),
        );

        Ok(())
    }

    /// Remove a route entirely.
    ///
    /// Deletes the route entry for `name` from storage and removes any aliases
    /// that point to this route. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The name of the route to remove.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if no route with `name` exists.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn remove_route(env: Env, caller: Address, name: String) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        if Self::route_has_dependents(&env, &name) {
            return Err(RouterError::RouteInUse);
        }

        env.storage()
            .instance()
            .remove(&DataKey::Route(name.clone()));
        env.storage()
            .instance()
            .remove(&DataKey::Metadata(name.clone()));
        // Issue #1436: without this, a re-registered route with the same
        // name would silently inherit the removed route's score.
        env.storage()
            .instance()
            .remove(&DataKey::Score(name.clone()));

        // Clean up the reverse index: for every route that `name` declared as a
        // dependency, remove `name` from that route's Dependents list.
        Self::remove_dependency_edges_for_route(&env, &name);
        env.storage()
            .instance()
            .remove(&DataKey::Dependencies(name.clone()));
        // Dependents entry for `name` is guaranteed empty (route_has_dependents
        // returned false), but clean it up to avoid a stale empty-vec entry.
        env.storage()
            .instance()
            .remove(&DataKey::Dependents(name.clone()));

        let route_names = Self::get_route_names(&env);
        let mut updated_route_names = Vec::new(&env);
        for route_name in route_names.iter() {
            if route_name != name {
                updated_route_names.push_back(route_name);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::RouteNames, &updated_route_names);

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::RouteCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::RouteCount, &count.saturating_sub(1));

        // Clean up any aliases pointing to this route
        Self::remove_aliases_for_route(&env, &name);

        // Removing a route may invalidate the cached best route; refresh it.
        scoring::recompute_best_route(&env);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_REMOVED),),
            name.clone(),
        );

        Ok(())
    }

    /// Register multiple routes in a single transaction.
    ///
    /// Associates multiple human-readable names with target contract addresses.
    /// All routes start in an unpaused state with no metadata. Caller must be
    /// the admin.
    ///
    /// Behaviour depends on `fail_fast`:
    /// * `fail_fast = true` — every item is validated first. At the first
    ///   invalid item (duplicate name within the batch, invalid name, or name
    ///   already registered) the call returns a [`router_common::BatchResult`]
    ///   containing only that item's failure, and no routes are registered.
    /// * `fail_fast = false` — each item is registered independently. Valid
    ///   items are registered and recorded in `successes`; each invalid item is
    ///   skipped and recorded in `failures` with its index and reason. The
    ///   batch is **not** all-or-nothing, so callers must inspect `failures`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `routes` - A vector of [`RouteRegisterInput`] (name, address) for each route to register.
    /// * `fail_fast` - Stop at the first invalid item and apply nothing (`true`),
    ///   or apply valid items and record failures per index (`false`).
    ///
    /// # Returns
    /// A [`router_common::BatchResult`] whose `successes` list the indices of
    /// registered routes and whose `failures` list the index and
    /// [`router_common::BatchItemError`] of each route that was not registered
    /// (e.g. already exists, invalid name).
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RouterError::NotInitialized`] — if the contract has not been initialized.
    pub fn register_routes_batch(
        env: Env,
        caller: Address,
        routes: Vec<RouteRegisterInput>,
        fail_fast: bool,
    ) -> Result<router_common::BatchResult, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        let mut result = router_common::BatchResult::new(&env);

        if fail_fast {
            // Issue #1280: use a Map<String, bool> as an O(1) set instead of
            // Vec::contains (which is O(n)) for within-batch duplicate-name
            // lookups, avoiding an O(n²) loop.
            let mut seen: Map<String, bool> = Map::new(&env);

            // Issue #1435: pre-validate every item — including the zero-address
            // and MaxRoutes checks that register_route_internal also performs —
            // so a failure here always returns Ok(result) with the failing
            // index recorded, instead of escaping through `?` below as a bare
            // Err and aborting the whole call.
            let current_count: u32 = env
                .storage()
                .instance()
                .get(&DataKey::RouteCount)
                .unwrap_or(0);
            let max_routes: u32 = env
                .storage()
                .instance()
                .get(&DataKey::MaxRoutes)
                .unwrap_or(DEFAULT_MAX_ROUTES);

            for (index, route) in routes.iter().enumerate() {
                let idx = index as u32;
                // Detect within-batch duplicates in O(1) via map lookup.
                if seen.contains_key(route.name.clone()) {
                    result.record_failure(idx, router_common::BatchItemError::AlreadyExists);
                    return Ok(result);
                }
                // validate_route_name checks both name format AND whether the
                // route/alias already exists in storage — the previous redundant
                // `has(&DataKey::Route(...))` block after this call has been
                // removed (issue #1279: it was unreachable).
                if let Err(err) = Self::validate_route_name(&env, &route.name) {
                    result.record_failure(idx, Self::router_error_to_batch(&env, err));
                    return Ok(result);
                }
                if Self::is_zero_address(&env, &route.address) {
                    result.record_failure(
                        idx,
                        Self::router_error_to_batch(&env, RouterError::InvalidAddress),
                    );
                    return Ok(result);
                }
                if current_count + (seen.len()) >= max_routes {
                    result.record_failure(
                        idx,
                        Self::router_error_to_batch(&env, RouterError::TooManyRoutes),
                    );
                    return Ok(result);
                }
                seen.set(route.name.clone(), true);
            }

            for (index, route) in routes.iter().enumerate() {
                Self::register_route_internal(
                    &env,
                    &caller,
                    route.name.clone(),
                    route.address.clone(),
                    None,
                    None,
                )?;
                result.record_success(index as u32);
            }
        } else {
            for (index, route) in routes.iter().enumerate() {
                let idx = index as u32;
                match Self::register_route_internal(
                    &env,
                    &caller,
                    route.name.clone(),
                    route.address.clone(),
                    None,
                    None,
                ) {
                    Ok(()) => result.record_success(idx),
                    Err(err) => {
                        result.record_failure(idx, Self::router_error_to_batch(&env, err));
                    }
                }
            }
        }

        Ok(result)
    }

    /// Remove multiple routes in a single transaction.
    ///
    /// Deletes route entries for the specified names from storage and removes
    /// any aliases that point to these routes. Caller must be the admin.
    ///
    /// Behaviour depends on `fail_fast`:
    /// * `fail_fast = true` — every name is checked first: it must be a
    ///   registered route, must not already have appeared earlier in this
    ///   same batch, and must have no dependents (per the pre-batch
    ///   dependency state). At the first name that fails any of those
    ///   checks, the call returns a [`router_common::BatchResult`] containing
    ///   only that item's failure, and no routes are removed.
    /// * `fail_fast = false` — each name is removed independently. Existing
    ///   routes are removed and recorded in `successes`; each missing route is
    ///   recorded in `failures` with its index and reason. The batch is **not**
    ///   all-or-nothing, so callers must inspect `failures`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `names` - A vector of route names to remove.
    /// * `fail_fast` - Stop at the first missing route and remove nothing
    ///   (`true`), or remove existing routes and record failures per index
    ///   (`false`).
    ///
    /// # Returns
    /// A [`router_common::BatchResult`] whose `successes` list the indices of
    /// removed routes and whose `failures` list the index and
    /// [`router_common::BatchItemError`] of each route that was not removed
    /// (e.g. route not found).
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RouterError::NotInitialized`] — if the contract has not been initialized.
    pub fn remove_routes_batch(
        env: Env,
        caller: Address,
        names: Vec<String>,
        fail_fast: bool,
    ) -> Result<router_common::BatchResult, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        let mut result = router_common::BatchResult::new(&env);

        if fail_fast {
            // Pre-validation must reject everything `remove_route_internal`
            // would reject, or the removal loop's `?` aborts the whole call
            // with Err instead of returning Ok(BatchResult) with an indexed
            // failure (issue #1437 — the same mid-batch-abort pattern fixed
            // in router-registry under #826).
            //
            // Use a Map for O(1) duplicate-name lookups instead of
            // Vec::contains, matching register_routes_batch's pre-validation
            // (issue #1280).
            let mut seen: Map<String, bool> = Map::new(&env);
            for (index, name) in names.iter().enumerate() {
                let idx = index as u32;
                // A name that already appeared earlier in this same batch
                // would be removed by its first occurrence, so the second
                // occurrence must fail with RouteNotFound exactly like
                // `remove_route_internal` would once that first removal runs.
                if seen.contains_key(name.clone())
                    || !env.storage().instance().has(&DataKey::Route(name.clone()))
                {
                    result.record_failure(idx, Self::router_error_to_batch(&env, RouterError::RouteNotFound));
                    return Ok(result);
                }
                // A route that other routes depend on cannot be removed —
                // surface that as a per-index failure during pre-validation
                // instead of aborting the call with Err(RouteInUse) once the
                // removal loop reaches it. Note: this checks dependency state
                // as of before the batch runs, so a route whose only
                // dependent is removed earlier in this same batch is still
                // rejected here — an accepted corner case (see doc comment).
                if Self::route_has_dependents(&env, &name) {
                    result.record_failure(idx, Self::router_error_to_batch(&env, RouterError::RouteInUse));
                    return Ok(result);
                }
                seen.set(name.clone(), true);
            }

            for (index, name) in names.iter().enumerate() {
                Self::remove_route_internal(&env, name.clone())?;
                result.record_success(index as u32);
            }
        } else {
            for (index, name) in names.iter().enumerate() {
                let idx = index as u32;
                match Self::remove_route_internal(&env, name.clone()) {
                    Ok(()) => result.record_success(idx),
                    Err(err) => {
                        result.record_failure(idx, Self::router_error_to_batch(&env, err));
                    }
                }
            }
        }

        // Removing routes may invalidate the cached best route; refresh it once.
        scoring::recompute_best_route(&env);

        Ok(result)
    }

    /// Resolve a route name to its contract address.
    ///
    /// Looks up the contract address registered under `name`, validates that
    /// neither the router nor the individual route is paused or expired,
    /// increments the total-routed counter, and emits a `routed` event. If
    /// `name` is an alias, resolves to the original route and emits
    /// `alias_resolved`.
    ///
    /// When scored routes exist, score-based selection is applied via a cached
    /// best-route key (maintained on score/pause/removal changes): the
    /// highest-scoring non-paused, non-expired route is returned automatically
    /// in O(1). If no scored, eligible route exists, falls back to the direct
    /// lookup by `name`.
    ///
    /// # Events
    /// `alias_resolved` and `routed` are only published once resolution is
    /// known to succeed. On every error path below (including
    /// `RouteExpired` and `RoutePaused`) no event is published: the host
    /// discards all events emitted during an invocation that returns `Err`,
    /// so publishing them on a failing path would be invisible to indexers
    /// and `getEvents` anyway (it would only show up in-process via
    /// `env.events().all()` in unit tests). Callers that need to observe
    /// these failures should inspect the failed transaction itself (e.g.
    /// via `try_resolve`), not router events.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The name of the route to resolve.
    ///
    /// # Returns
    /// The [`Address`] of the contract registered under `name`.
    ///
    /// # Errors
    /// * [`RouterError::RouterPaused`] ΓÇö if the entire router is paused.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    /// * [`RouterError::RouteNotFound`] ΓÇö if no route with `name` exists.
    /// * [`RouterError::RoutePaused`] ΓÇö if the specific route is paused.
    /// * [`RouterError::RouteExpired`] ΓÇö if the route's TTL has lapsed.
    pub fn resolve(env: Env, name: String) -> Result<Address, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if !env.storage().instance().has(&DataKey::Admin) {
            return Err(RouterError::NotInitialized);
        }

        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused {
            return Err(RouterError::RouterPaused);
        }

        // Resolve alias if present
        let (resolved_name, alias_used) = if let Some(original) = env
            .storage()
            .instance()
            .get::<DataKey, String>(&DataKey::Alias(name.clone()))
        {
            (original, true)
        } else {
            (name.clone(), false)
        };

        // Score-based selection: the best non-paused scored route is maintained
        // in a cached storage key (DataKey::BestRoute), updated whenever scores,
        // pause state, or routes change. This keeps resolution O(1) instead of
        // scanning the entire RouteNames vector on every call. If no scored,
        // non-paused route exists, the cache is absent and we fall back to the
        // directly requested route.
        //
        // Unlike pausing, TTL expiry is not a write ΓÇö a route can lapse purely
        // from ledger time passing with no event to trigger a cache refresh.
        // So the cached pointer is re-validated against expiry on every read;
        // if it has gone stale, this call falls back to the requested route
        // instead of trusting an expired cache entry.
        let final_name = env
            .storage()
            .instance()
            .get::<DataKey, String>(&DataKey::BestRoute)
            .filter(|best| {
                env.storage()
                    .instance()
                    .get::<DataKey, RouteEntry>(&DataKey::Route(best.clone()))
                    .map(|e| !is_route_expired(&env, &e))
                    .unwrap_or(false)
            })
            .unwrap_or(resolved_name);

        let entry: RouteEntry = env
            .storage()
            .instance()
            .get(&DataKey::Route(final_name.clone()))
            .ok_or(RouterError::RouteNotFound)?;

        // These two checks return `Err` on failure, and the host discards all
        // events from an invocation that returns `Err`. No event is published
        // here: see the `# Events` section above.
        if is_route_expired(&env, &entry) {
            return Err(RouterError::RouteExpired);
        }

        if entry.paused {
            return Err(RouterError::RoutePaused);
        }

        // Resolution is now known to succeed, so it is safe to publish
        // `alias_resolved` - it will actually be observable by indexers.
        if alias_used {
            env.events().publish(
                (Symbol::new(&env, router_common::EVENT_ALIAS_RESOLVED),),
                (name.clone(), final_name.clone()),
            );
        }

        // Increment total routed counter
        let total: u64 = env
            .storage()
            .instance()
            .get(&DataKey::TotalRouted)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::TotalRouted, &(total + 1));

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTED),),
            (final_name.clone(), entry.address.clone()),
        );

        Ok(entry.address)
    }

    /// Pause or unpause a specific route.
    ///
    /// When a route is paused, calls to `resolve` for that route will
    /// return [`RouterError::RoutePaused`]. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The name of the route to pause or unpause.
    /// * `paused` - `true` to pause the route, `false` to unpause it.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if no route with `name` exists.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn set_route_paused(
        env: Env,
        caller: Address,
        name: String,
        paused: bool,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        let mut entry: RouteEntry = env
            .storage()
            .instance()
            .get(&DataKey::Route(name.clone()))
            .ok_or(RouterError::RouteNotFound)?;

        entry.paused = paused;
        entry.updated_by = caller.clone();
        env.storage()
            .instance()
            .set(&DataKey::Route(name.clone()), &entry);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_PAUSED),),
            (name.clone(), paused),
        );

        // Pause state affects best-route eligibility; refresh the cache.
        scoring::recompute_best_route(&env);

        Ok(())
    }

    /// Pause or unpause the entire router.
    ///
    /// When the router is paused, all calls to `resolve` will return
    /// [`RouterError::RouterPaused`] regardless of individual route state.
    /// Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `paused` - `true` to pause the router, `false` to unpause it.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn set_paused(env: Env, caller: Address, paused: bool) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;
        env.storage().instance().set(&DataKey::Paused, &paused);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTER_PAUSED),),
            paused,
        );

        Ok(())
    }

    /// Get whether the router is globally paused.
    ///
    /// Read-only view of the flag set by [`Self::set_paused`]. An
    /// uninitialized contract reads as not paused.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// `true` while the router is paused, `false` otherwise.
    pub fn is_paused(env: Env) -> bool {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }


    /// Register a route under a version prefix (e.g. "v1" + "users" => "v1/users").
    pub fn register_versioned_route(
        env: Env,
        caller: Address,
        version: String,
        name: String,
        address: Address,
    ) -> Result<String, RouterError> {
        Self::validate_route_name(&env, &version)?;
        let versioned_name = Self::normalize_version_name(&env, &version, &name);
        Self::register_route_internal(&env, &caller, versioned_name.clone(), address, None, None)?;
        Ok(versioned_name)
    }

    /// List registered routes that belong to a version prefix (e.g. "v1").
    pub fn get_routes_by_version(env: Env, version: String) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let mut out = Vec::new(&env);
        // Match names starting with "version/" by byte comparison.
        let mut vbuf = [0u8; 64];
        let mut vlen: u32 = version.len();
        if vlen > 64 { vlen = 64; }
        version.copy_into_slice(&mut vbuf[..vlen as usize]);
        for name in Self::get_route_names(&env).iter() {
            let mut nbuf = [0u8; 65];
            let mut nlen: u32 = name.len();
            if nlen > 65 { nlen = 65; }
            name.copy_into_slice(&mut nbuf[..nlen as usize]);
            let mut matches = nlen > vlen + 1 && nbuf[vlen as usize] == b'/';
            if matches {
                for i in 0..(vlen as usize) {
                    if nbuf[i] != vbuf[i] { matches = false; break; }
                }
            }
            if matches {
                let expired = env
                    .storage()
                    .instance()
                    .get::<DataKey, RouteEntry>(&DataKey::Route(name.clone()))
                    .map(|e| is_route_expired(&env, &e))
                    .unwrap_or(false);
                if !expired {
                    out.push_back(name);
                }
            }
        }
        out
    }

    /// Configure a weighted traffic split for a route name.
    /// Targets must reference existing routes and weights must sum to 100.
    pub fn set_route_split(
        env: Env,
        caller: Address,
        name: String,
        targets: Vec<SplitTarget>,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if targets.is_empty() {
            return Err(RouterError::InvalidRouteName);
        }
        let mut total: u32 = 0;
        for t in targets.iter() {
            if t.weight == 0 {
                return Err(RouterError::InvalidScore);
            }
            if !env.storage().instance().has(&DataKey::Route(t.route.clone())) {
                return Err(RouterError::RouteNotFound);
            }
            total = total.saturating_add(t.weight);
        }
        if total != 100 {
            return Err(RouterError::InvalidScore);
        }
        let config = SplitConfig { targets, total_weight: total };
        env.storage().instance().set(&DataKey::Split(name), &config);
        Ok(())
    }

    /// Resolve a route using a configured traffic split.
    /// `seed` selects the target deterministically (0-99).
    pub fn resolve_split(env: Env, name: String, seed: u32) -> Result<Address, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if !env.storage().instance().has(&DataKey::Admin) {
            return Err(RouterError::NotInitialized);
        }
        let paused: bool = env.storage().instance().get(&DataKey::Paused).unwrap_or(false);
        if paused {
            return Err(RouterError::RouterPaused);
        }

        let config: SplitConfig = env
            .storage()
            .instance()
            .get(&DataKey::Split(name.clone()))
            .ok_or(RouterError::RouteNotFound)?;

        let mut roll = seed % config.total_weight;
        let mut chosen: Option<String> = None;
        let mut last: Option<String> = None;
        for t in config.targets.iter() {
            last = Some(t.route.clone());
            if roll < t.weight {
                chosen = Some(t.route.clone());
                break;
            }
            roll -= t.weight;
        }
        let target_name = chosen.unwrap_or_else(|| last.unwrap());
        Self::resolve(env, target_name)
    }

    /// Build a health report for all registered routes.
    pub fn health_check(env: Env) -> HealthReport {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let names = Self::get_route_names(&env);
        let mut routes = Vec::new(&env);
        let mut count: u32 = 0;
        for name in names.iter() {
            count += 1;
            let entry: Option<RouteEntry> = env.storage().instance().get(&DataKey::Route(name.clone()));
            let (registered, paused, expired, address) = if let Some(e) = entry.clone() {
                let exp = is_route_expired(&env, &e);
                (true, e.paused, exp, Some(e.address))
            } else {
                (false, false, false, None)
            };
            routes.push_back(RouteHealth { name: name.clone(), registered, paused, expired, address });
        }
        let router_paused: bool = env.storage().instance().get(&DataKey::Paused).unwrap_or(false);
        HealthReport { router_paused, route_count: count, routes }
    }
    /// Get a route entry by name.
    ///
    /// Returns the full [`RouteEntry`] for the given `name`, or `None` if no
    /// such route is registered.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The name of the route to look up.
    ///
    /// # Returns
    /// `Some(`[`RouteEntry`]`)` if the route exists, `None` otherwise.
    pub fn get_route(env: Env, name: String) -> Option<RouteEntry> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage().instance().get(&DataKey::Route(name))
    }

    /// Associate a route with a required dependency.
    ///
    /// The dependency is stored as a direct prerequisite for `route`. The
    /// dependency must already exist, and adding the edge must not introduce a
    /// cycle. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `route` - The route that will depend on `depends_on`.
    /// * `depends_on` - The route that must exist and resolve before `route`.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] — if `route` or `depends_on` does not exist.
    /// * [`RouterError::CircularDependency`] — if `route` and `depends_on` are the
    ///   same, or if adding the edge would create a dependency cycle.
    /// * [`RouterError::RecursionLimitExceeded`] — if the existing dependency
    ///   graph is too deep to safely validate for cycles.
    pub fn set_route_dependency(
        env: Env,
        caller: Address,
        route: String,
        depends_on: String,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env.storage().instance().has(&DataKey::Route(route.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        if !env
            .storage()
            .instance()
            .has(&DataKey::Route(depends_on.clone()))
        {
            return Err(RouterError::RouteNotFound);
        }

        if route == depends_on {
            return Err(RouterError::CircularDependency);
        }

        Self::validate_dependency_cycle(&env, &route, &depends_on)?;

        let mut dependencies = Self::get_dependencies_for_route(&env, route.clone());
        let mut already_present = false;
        for dependency in dependencies.iter() {
            if dependency == depends_on {
                already_present = true;
                break;
            }
        }

        if !already_present {
            dependencies.push_back(depends_on.clone());
            env.storage()
                .instance()
                .set(&DataKey::Dependencies(route.clone()), &dependencies);

            // Maintain the reverse index: depends_on -> set of routes that depend on it.
            let mut dependents: Vec<String> = env
                .storage()
                .instance()
                .get(&DataKey::Dependents(depends_on.clone()))
                .unwrap_or_else(|| Vec::new(&env));
            dependents.push_back(route.clone());
            env.storage()
                .instance()
                .set(&DataKey::Dependents(depends_on.clone()), &dependents);
        }

        Ok(())
    }

    /// Return the direct dependencies for a route.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `route` - The name of the route to look up.
    ///
    /// # Returns
    /// A [`Vec<String>`] of the route names that `route` directly depends on,
    /// in the order they were added. Empty if `route` has no dependencies.
    ///
    /// # Errors
    /// * [`RouterError::RouteNotFound`] — if `route` does not exist.
    pub fn get_route_dependencies(env: Env, route: String) -> Result<Vec<String>, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if !env.storage().instance().has(&DataKey::Route(route.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        Ok(Self::get_dependencies_for_route(&env, route))
    }

    /// Resolve a route together with all of its dependencies in dependency-first order.
    ///
    /// Walks the dependency graph rooted at `name` depth-first and returns each
    /// resolved route paired with its address, ordered so that every
    /// dependency appears before the routes that depend on it.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The name of the route to resolve, along with its dependencies.
    ///
    /// # Returns
    /// A [`Vec<(String, Address)>`] of `(route_name, address)` pairs in
    /// dependency-first order, including `name` itself last.
    ///
    /// # Errors
    /// * [`RouterError::RouterPaused`] — if the router is globally paused.
    /// * [`RouterError::RouteNotFound`] — if `name` or any of its dependencies
    ///   does not exist.
    /// * [`RouterError::RoutePaused`] — if `name` or any of its dependencies is paused.
    /// * [`RouterError::RouteExpired`] — if `name` or any of its dependencies has an
    ///   elapsed TTL.
    /// * [`RouterError::CircularDependency`] — if the dependency graph contains a cycle.
    /// * [`RouterError::RecursionLimitExceeded`] — if the dependency graph is too deep.
    pub fn resolve_with_dependencies(
        env: Env,
        name: String,
    ) -> Result<Vec<(String, Address)>, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused {
            return Err(RouterError::RouterPaused);
        }

        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        let mut resolved: Vec<(String, Address)> = Vec::new(&env);
        let mut resolved_names: Vec<String> = Vec::new(&env);
        let mut active_stack: Vec<String> = Vec::new(&env);
        Self::resolve_dependencies_recursive(
            &env,
            &name,
            &mut active_stack,
            &mut resolved_names,
            &mut resolved,
            0,
        )?;

        Ok(resolved)
    }

    /// Update metadata for an existing route.
    ///
    /// Allows updating route metadata independently of the route address.
    /// Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The name of the route to update.
    /// * `metadata` - The new metadata for the route.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if no route with `name` exists.
    pub fn update_metadata(
        env: Env,
        caller: Address,
        name: String,
        metadata: Option<RouteMetadata>,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        // Validate metadata if provided
        if let Some(ref meta) = metadata {
            Self::validate_metadata(meta)?;
        }

        match metadata.clone() {
            Some(meta) => env
                .storage()
                .instance()
                .set(&DataKey::Metadata(name.clone()), &meta),
            None => env
                .storage()
                .instance()
                .remove(&DataKey::Metadata(name.clone())),
        }

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_METADATA_UPDATED),),
            (name.clone(), metadata.is_some()),
        );

        Ok(())
    }

    /// Get metadata for a route.
    ///
    /// Returns the metadata for the given route name, or `None` if no
    /// metadata is set or the route doesn't exist.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The name of the route.
    ///
    /// # Returns
    /// `Some(`[`RouteMetadata`]`)` if metadata exists, `None` otherwise.
    pub fn get_metadata(env: Env, name: String) -> Option<RouteMetadata> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, RouteMetadata>(&DataKey::Metadata(name))
    }

    /// Return all route names whose metadata includes `tag`.
    ///
    /// This read-only lookup scans registered route metadata and returns the
    /// names of routes tagged with `tag`. Routes without metadata are skipped.
    pub fn get_routes_by_tag(env: Env, tag: String) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let mut routes = Vec::new(&env);

        for name in Self::get_route_names(&env).iter() {
            let expired = env
                .storage()
                .instance()
                .get::<DataKey, RouteEntry>(&DataKey::Route(name.clone()))
                .map(|entry| is_route_expired(&env, &entry))
                .unwrap_or(false);
            if expired {
                continue;
            }

            if let Some(metadata) = env
                .storage()
                .instance()
                .get::<DataKey, RouteMetadata>(&DataKey::Metadata(name.clone()))
            {
                if metadata.tags.contains(&tag) {
                    routes.push_back(name);
                }
            }
        }

        routes
    }

    /// Add `tag` to an existing route's metadata.
    ///
    /// Caller must be the admin. Duplicate tags are ignored, making the call
    /// idempotent. If the route has no metadata yet, metadata is created with
    /// an empty description and the caller as owner.
    pub fn add_route_tag(
        env: Env,
        caller: Address,
        name: String,
        tag: String,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        let mut metadata = env
            .storage()
            .instance()
            .get::<DataKey, RouteMetadata>(&DataKey::Metadata(name.clone()))
            .unwrap_or(RouteMetadata {
                description: String::from_str(&env, ""),
                tags: Vec::new(&env),
                owner: caller.clone(),
            });

        if !metadata.tags.contains(&tag) {
            metadata.tags.push_back(tag.clone());
            Self::validate_metadata(&metadata)?;
            env.storage()
                .instance()
                .set(&DataKey::Metadata(name.clone()), &metadata);

            env.events().publish(
                (Symbol::new(&env, router_common::EVENT_ROUTE_TAG_ADDED),),
                (name, tag),
            );
        }

        Ok(())
    }

    /// Remove `tag` from an existing route's metadata.
    ///
    /// Caller must be the admin. Removing a tag that is not present is a no-op
    /// as long as the route exists.
    pub fn remove_route_tag(
        env: Env,
        caller: Address,
        name: String,
        tag: String,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        if let Some(mut metadata) = env
            .storage()
            .instance()
            .get::<DataKey, RouteMetadata>(&DataKey::Metadata(name.clone()))
        {
            let mut updated_tags = Vec::new(&env);
            let mut removed = false;

            for existing_tag in metadata.tags.iter() {
                if existing_tag == tag {
                    removed = true;
                } else {
                    updated_tags.push_back(existing_tag);
                }
            }

            if removed {
                metadata.tags = updated_tags;
                env.storage()
                    .instance()
                    .set(&DataKey::Metadata(name.clone()), &metadata);

                env.events().publish(
                    (Symbol::new(&env, router_common::EVENT_ROUTE_TAG_REMOVED),),
                    (name, tag),
                );
            }
        }

        Ok(())
    }

    /// Return every unique tag currently used by route metadata.
    pub fn get_all_tags(env: Env) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let mut tags = Vec::new(&env);

        for name in Self::get_route_names(&env).iter() {
            // Issue #1297: skip expired routes, matching get_all_routes,
            // so a tag that exists only on expired routes isn't reported as
            // currently in use.
            let expired = env
                .storage()
                .instance()
                .get::<DataKey, RouteEntry>(&DataKey::Route(name.clone()))
                .map(|e| is_route_expired(&env, &e))
                .unwrap_or(false);
            if expired {
                continue;
            }

            if let Some(metadata) = env
                .storage()
                .instance()
                .get::<DataKey, RouteMetadata>(&DataKey::Metadata(name))
            {
                for tag in metadata.tags.iter() {
                    // Sort and deduplicate by checking if already added
                    let mut found = false;
                    for existing_tag in tags.iter() {
                        if existing_tag == tag {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        tags.push_back(tag);
                    }
                }
            }
        }

        tags
    }

    /// Get the total number of resolved calls.
    ///
    /// Returns the cumulative count of successful `resolve` invocations
    /// since the contract was initialized.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The total number of times a route has been resolved.
    pub fn total_routed(env: Env) -> u64 {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::TotalRouted)
            .unwrap_or(0)
    }

    /// Get the total number of registered routes.
    ///
    /// Returns the count of all registered routes (excluding aliases).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The total number of registered routes.
    pub fn route_count(env: Env) -> u32 {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::RouteCount)
            .unwrap_or(0)
    }

    /// Get the maximum number of routes that may be registered simultaneously.
    ///
    /// Returns the cap set during [`initialize`] or by the last call to
    /// [`set_max_routes`]. Defaults to [`DEFAULT_MAX_ROUTES`] if never explicitly configured.
    pub fn get_max_routes(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::MaxRoutes)
            .unwrap_or(DEFAULT_MAX_ROUTES)
    }

    /// Update the maximum number of routes that may be registered simultaneously.
    ///
    /// Allows the admin to raise or lower the cap at any time. Lowering the cap
    /// below the current route count does **not** remove existing routes — it
    /// only prevents new registrations until routes are removed to bring the
    /// count back under the new limit. Caller must be the admin.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RouterError::NotInitialized`] — if the contract has not been initialized.
    /// * [`RouterError::InvalidMaxRoutes`] — if `max_routes` is 0.
    pub fn set_max_routes(env: Env, caller: Address, max_routes: u32) -> Result<(), RouterError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;
        if max_routes == 0 {
            return Err(RouterError::InvalidMaxRoutes);
        }
        let old_max: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MaxRoutes)
            .unwrap_or(DEFAULT_MAX_ROUTES);
        env.storage()
            .instance()
            .set(&DataKey::MaxRoutes, &max_routes);
        env.events().publish(
            (Symbol::new(&env, "max_routes_updated"),),
            max_routes,
            (Symbol::new(&env, router_common::EVENT_MAX_ROUTES_UPDATED),),
            (old_max, max_routes),
        );
        Ok(())
    }

    /// Create an alias for an existing route.
    ///
    /// Associates `alias_name` with the same address as `existing_name`.
    /// When `alias_name` is resolved, it returns the address of `existing_name`.
    /// Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `existing_name` - The name of the route to alias.
    /// * `alias_name` - The new alias name.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if `existing_name` does not exist.
    /// * [`RouterError::RouteAlreadyExists`] ΓÇö if `alias_name` already exists.
    pub fn add_alias(
        env: Env,
        caller: Address,
        existing_name: String,
        alias_name: String,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        // Verify existing route exists
        if !env
            .storage()
            .instance()
            .has(&DataKey::Route(existing_name.clone()))
        {
            return Err(RouterError::RouteNotFound);
        }

        // Use shared validation helper for alias name
        Self::validate_route_name(&env, &alias_name)?;

        Self::add_alias_internal(&env, &alias_name, &existing_name)?;

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ALIAS_ADDED),),
            (existing_name, alias_name),
        );

        // Alias changes can affect which route is selected via the alias name;
        // refresh the cached best route so resolve() returns fresh results.
        scoring::recompute_best_route(&env);

        Ok(())
    }

    /// Remove an alias.
    ///
    /// Deletes the alias mapping for `alias_name`. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `alias_name` - The alias to remove.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if `alias_name` does not exist.
    pub fn remove_alias(env: Env, caller: Address, alias_name: String) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env
            .storage()
            .instance()
            .has(&DataKey::Alias(alias_name.clone()))
        {
            return Err(RouterError::RouteNotFound);
        }
        env.storage()
            .instance()
            .remove(&DataKey::Alias(alias_name.clone()));

        // Remove from aliases list
        let aliases = Self::get_aliases(&env);
        let mut updated_aliases = Vec::new(&env);
        for alias in aliases.iter() {
            if alias != alias_name {
                updated_aliases.push_back(alias);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::Aliases, &updated_aliases);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ALIAS_REMOVED),),
            alias_name,
        );

        // Alias removal can affect route selection; refresh the cached best route.
        scoring::recompute_best_route(&env);

        Ok(())
    }

    /// Get current admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The [`Address`] of the current admin.
    ///
    /// # Errors
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn admin(env: Env) -> Result<Address, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RouterError::NotInitialized)
    }

    /// Transfer admin to a new address.
    ///
    /// Replaces the current admin with `new_admin`. The `current` address must
    /// authenticate and must be the existing admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `current` - The current admin address; must authenticate.
    /// * `new_admin` - The address that will become the new admin.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `current` is not the admin.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract has not been initialized.
    pub fn transfer_admin(
        env: Env,
        current: Address,
        new_admin: Address,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        current.require_auth();
        router_common::require_admin_simple!(&env, &current, &DataKey::Admin, RouterError)?;
        router_common::admin_transfer_complete!(&env, &current, &new_admin, &DataKey::Admin);
        Ok(())
    }

    /// Returns all currently registered, non-expired route names as a vector of strings.
    ///
    /// Routes whose TTL has lapsed are excluded. This is a read-only operation.
    /// The order of returned names is not guaranteed.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// A `Vec<String>` containing all registered, non-expired route names.
    pub fn get_all_routes(env: Env) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let mut routes = Vec::new(&env);
        for name in Self::get_route_names(&env).iter() {
            let expired = env
                .storage()
                .instance()
                .get::<DataKey, RouteEntry>(&DataKey::Route(name.clone()))
                .map(|e| is_route_expired(&env, &e))
                .unwrap_or(false);
            if !expired {
                routes.push_back(name);
            }
        }
        routes
    }

    /// Return aggregate statistics about the current router state.
    ///
    /// Performs a single O(n) pass over all registered routes and aliases to
    /// compute the counts. No authentication is required ΓÇö this is a
    /// read-only query intended for operators and monitoring dashboards.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// A [`RouterStats`] snapshot with counts for total, active, paused,
    /// expired, aliased, and scored routes.
    pub fn get_stats(env: Env) -> RouterStats {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let names = Self::get_route_names(&env);
        let mut total_routes: u32 = 0;
        let mut active_routes: u32 = 0;
        let mut paused_routes: u32 = 0;
        let mut expired_routes: u32 = 0;
        let mut scored_routes: u32 = 0;

        for name in names.iter() {
            total_routes += 1;

            let entry: Option<RouteEntry> =
                env.storage().instance().get(&DataKey::Route(name.clone()));

            match entry {
                Some(e) => {
                    let expired = is_route_expired(&env, &e);
                    if expired {
                        expired_routes += 1;
                    } else if e.paused {
                        paused_routes += 1;
                    } else {
                        active_routes += 1;
                    }
                }
                None => {
                    // Entry missing; treat as non-active to avoid false counts.
                }
            }

            if env.storage().instance().has(&DataKey::Score(name.clone())) {
                scored_routes += 1;
            }
        }

        let alias_count = Self::get_aliases(&env).len();

        RouterStats {
            total_routes,
            active_routes,
            paused_routes,
            expired_routes,
            alias_count,
            scored_routes,
        }
    }

    /// Returns a page of registered route names.
    ///
    /// Avoids loading the entire `RouteNames` vector into the caller when the
    /// route set is large. Returns up to `limit` names starting at index
    /// `start`. An out-of-range `start` or a `limit` of zero yields an empty
    /// vector. The order matches [`get_all_routes`] and is not otherwise
    /// guaranteed.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `start` - Zero-based index of the first route name to return.
    /// * `limit` - Maximum number of names to return.
    ///
    /// # Returns
    /// A `Vec<String>` containing up to `limit` route names.
    pub fn get_routes_paginated(env: Env, start: u32, limit: u32) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let names = Self::get_all_routes(env.clone());
        let total = names.len();
        let mut page = Vec::new(&env);

        if start >= total || limit == 0 {
            return page;
        }

        let end = start.saturating_add(limit).min(total);
        let mut i = start;
        while i < end {
            page.push_back(names.get(i).unwrap());
            i += 1;
        }
        page
    }

    /// Returns the canonical route name that `alias_name` points to, or `None`.
    ///
    /// This is a read-only lookup that does not increment `total_routed` and
    /// does not fail when the router or route is paused.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `alias_name` - The alias name to look up.
    ///
    /// # Returns
    /// `Some(canonical_name)` if `alias_name` is a registered alias, `None` otherwise.
    pub fn get_alias_target(env: Env, alias_name: String) -> Option<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, String>(&DataKey::Alias(alias_name))
    }

    /// Configure the weights used in the composite route-scoring formula.
    ///
    /// The composite score is computed as:
    /// `liquidity_weight * liquidity_score + reliability_weight * reliability_score - fee_bps / fee_divisor`
    ///
    /// Stored persistently so the formula adapts to different deployment
    /// scenarios (e.g. fee-sensitive vs. reliability-sensitive) without
    /// redeploying the contract.
    ///
    /// # Arguments
    /// * `env`                - The Soroban environment.
    /// * `caller`             - Must be the admin.
    /// * `weights`            - The [`ScoringWeights`] to persist.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`]          — if `caller` is not the admin.
    /// * [`RouterError::NotInitialized`]        — if the contract is not initialized.
    /// * [`RouterError::InvalidScoringWeights`] — if `fee_divisor` is ≤ 0, any
    ///   weight is negative, or either weight exceeds [`MAX_SCORING_WEIGHT`].
    pub fn set_scoring_weights(
        env: Env,
        caller: Address,
        weights: ScoringWeights,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if weights.fee_divisor <= 0
            || weights.liquidity_weight < 0
            || weights.liquidity_weight > MAX_SCORING_WEIGHT
            || weights.reliability_weight < 0
            || weights.reliability_weight > MAX_SCORING_WEIGHT
        {
            return Err(RouterError::InvalidScoringWeights);
        }

        env.storage()
            .instance()
            .set(&DataKey::ScoringWeights, &weights);

        env.events().publish(
            (Symbol::new(
                &env,
                router_common::EVENT_SCORING_WEIGHTS_UPDATED,
            ),),
            (
                weights.liquidity_weight,
                weights.reliability_weight,
                weights.fee_divisor,
            ),
        );

        // Re-rank routes using the new weights.
        scoring::recompute_best_route(&env);

        env.events().publish(
            (Symbol::new(&env, "scoring_weights_updated"),),
            (weights.liquidity_weight, weights.reliability_weight, weights.fee_divisor),
        );

        Ok(())
    }

    /// Return the currently configured [`ScoringWeights`].
    ///
    /// Falls back to `(liquidity_weight=1, reliability_weight=1, fee_divisor=10)`
    /// when no weights have been explicitly set via [`set_scoring_weights`].
    pub fn get_scoring_weights(env: Env) -> ScoringWeights {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Self::scoring_weights_internal(&env)
    }

    /// Set or update the scoring attributes for a route.
    ///
    /// Scores are used by [`get_best_route`] to select the optimal path from a
    /// set of candidates. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - Must be the admin.
    /// * `name` - The route to score.
    /// * `score` - The [`RouteScore`] to associate with this route.
    ///
    /// # Errors
    /// * [`RouterError::Unauthorized`] ΓÇö if `caller` is not the admin.
    /// * [`RouterError::RouteNotFound`] ΓÇö if the route does not exist.
    /// * [`RouterError::NotInitialized`] ΓÇö if the contract is not initialized.
    pub fn set_route_score(
        env: Env,
        caller: Address,
        name: String,
        score: RouteScore,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        Self::validate_score(&score)?;

        env.storage()
            .instance()
            .set(&DataKey::Score(name.clone()), &score);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_SCORED),),
            (
                name,
                score.liquidity_score,
                score.fee_bps,
                score.reliability_score,
            ),
        );

        scoring::recompute_best_route(&env);

        Ok(())
    }

    /// Set scores for multiple routes in a single transaction.
    ///
    /// Validates every route and score before applying anything, then updates
    /// each score and recomputes the cached best route once.
    pub fn set_route_scores_batch(
        env: Env,
        caller: Address,
        scores: Vec<RouteScoreInput>,
    ) -> Result<(), RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RouterError)?;

        for item in scores.iter() {
            if !env
                .storage()
                .instance()
                .has(&DataKey::Route(item.name.clone()))
            {
                return Err(RouterError::RouteNotFound);
            }

            Self::validate_score(&item.score)?;
        }

        for item in scores.iter() {
            env.storage()
                .instance()
                .set(&DataKey::Score(item.name.clone()), &item.score);

            env.events().publish(
                (Symbol::new(&env, router_common::EVENT_ROUTE_SCORED),),
                (
                    item.name.clone(),
                    item.score.liquidity_score,
                    item.score.fee_bps,
                    item.score.reliability_score,
                ),
            );
        }

        scoring::recompute_best_route(&env);

        Ok(())
    }

    /// Get the score for a route.
    ///
    /// Returns `None` if no score has been set for the route.
    pub fn get_route_score(env: Env, name: String) -> Option<RouteScore> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage().instance().get(&DataKey::Score(name))
    }

    /// Select the best route from a list of candidates.
    ///
    /// Evaluates each candidate route using the configured composite score:
    /// `liquidity_weight * liquidity_score + reliability_weight * reliability_score
    /// - fee_bps / fee_divisor`. Defaults to `(1, 1, 10)` when no weights are set.
    ///
    /// Routes that are paused, expired, or have no score are skipped. Returns the name
    /// of the highest-scoring available route, or `fallback_name` if no
    /// candidate meets `min_score`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `candidates` - A list of route names to evaluate.
    /// * `min_score` - Minimum composite score a route must reach to be selected.
    /// * `fallback_name` - Returned when no candidate meets `min_score`.
    ///
    /// # Returns
    /// The name of the best route, `fallback_name` if none meet the threshold,
    /// or `None` if no scoreable, unpaused route exists and no fallback is set.
    ///
    /// # Errors
    /// * [`RouterError::RouterPaused`] ΓÇö if the entire router is paused.
    pub fn get_best_route(
        env: Env,
        candidates: Vec<String>,
        min_score: i64,
        fallback_name: Option<String>,
    ) -> Result<Option<String>, RouterError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused {
            return Err(RouterError::RouterPaused);
        }

        let mut best_name: Option<String> = None;
        let mut best_score: i64 = i64::MIN;
        let weights = Self::scoring_weights_internal(&env);

        for name in candidates.iter() {
            // Skip paused or expired routes
            match env
                .storage()
                .instance()
                .get::<DataKey, RouteEntry>(&DataKey::Route(name.clone()))
            {
                Some(e) if !e.paused && !is_route_expired(&env, &e) => {}
                _ => continue,
            }

            // Skip routes without a score
            let score: RouteScore =
                match env.storage().instance().get(&DataKey::Score(name.clone())) {
                    Some(s) => s,
                    None => continue,
                };

            let composite = weights.liquidity_weight * (score.liquidity_score as i64)
                + weights.reliability_weight * (score.reliability_score as i64)
                - (score.fee_bps as i64 / weights.fee_divisor);

            if composite > best_score {
                best_score = composite;
                best_name = Some(name.clone());
            }
        }

        // Apply minimum score threshold: fall back if best doesn't meet it
        let result = if best_score >= min_score {
            if let Some(ref name) = best_name {
                env.events().publish(
                    (Symbol::new(&env, router_common::EVENT_BEST_ROUTE_SELECTED),),
                    (name.clone(), best_score),
                );
            }
            best_name
        } else {
            fallback_name
        };

        Ok(result)
    }

    /// Resolve multiple route names in a single call.
    ///
    /// Resolves each name in `names` using the same logic as [`resolve`],
    /// returning one [`BatchResolveResult`] per input name in the same order.
    /// Clients that need multiple addresses should prefer this over repeated
    /// `resolve` calls to avoid extra round-trips.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `names` - Route names (or aliases) to resolve.
    ///
    /// # Returns
    /// A `Vec<BatchResolveResult>` with one entry per input name, preserving order.
    pub fn batch_resolve(env: Env, names: Vec<String>) -> Vec<BatchResolveResult> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let mut results = Vec::new(&env);
        for name in names.iter() {
            let outcome = match Self::resolve(env.clone(), name) {
                Ok(addr) => BatchResolveResult::Ok(addr),
                Err(RouterError::RouterPaused) => {
                    BatchResolveResult::Err(ResolveError::RouterPaused)
                }
                Err(RouterError::RoutePaused) => BatchResolveResult::Err(ResolveError::RoutePaused),
                Err(RouterError::NotInitialized) => {
                    BatchResolveResult::Err(ResolveError::NotInitialized)
                }
                Err(RouterError::RouteExpired) => {
                    BatchResolveResult::Err(ResolveError::RouteExpired)
                }
                Err(_) => BatchResolveResult::Err(ResolveError::RouteNotFound),
            };
            results.push_back(outcome);
        }
        results
    }

    // ΓöÇΓöÇ Helpers ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    fn get_route_names(env: &Env) -> Vec<String> {
        env.storage()
            .instance()
            .get(&DataKey::RouteNames)
            .unwrap_or(Vec::new(env))
    }

    fn get_dependencies_for_route(env: &Env, route: String) -> Vec<String> {
        env.storage()
            .instance()
            .get::<DataKey, Vec<String>>(&DataKey::Dependencies(route))
            .unwrap_or(Vec::new(env))
    }

    fn get_aliases(env: &Env) -> Vec<String> {
        env.storage()
            .instance()
            .get(&DataKey::Aliases)
            .unwrap_or(Vec::new(env))
    }

    fn remove_aliases_for_route(env: &Env, route_name: &String) {
        let aliases = Self::get_aliases(env);
        let mut updated_aliases = Vec::new(env);

        for alias in aliases.iter() {
            let alias_key = DataKey::Alias(alias.clone());
            match env.storage().instance().get::<DataKey, String>(&alias_key) {
                Some(original_name) if original_name == route_name.clone() => {
                    env.storage().instance().remove(&alias_key);
                }
                Some(_) => updated_aliases.push_back(alias),
                None => {}
            }
        }

        env.storage()
            .instance()
            .set(&DataKey::Aliases, &updated_aliases);
    }

    /// Store `alias -> target` and record the alias in the alias index.
    ///
    /// The caller must have already validated `alias` with
    /// [`Self::validate_route_name`]; this function does not re-check it.
    fn add_alias_internal(env: &Env, alias: &String, target: &String) -> Result<(), RouterError> {
        env.storage()
            .instance()
            .set(&DataKey::Alias(alias.clone()), target);

        let mut aliases = Self::get_aliases(env);
        if !aliases.contains(alias) {
            aliases.push_back(alias.clone());
            env.storage().instance().set(&DataKey::Aliases, &aliases);
        }
        Ok(())
    }

    fn resolve_dependencies_recursive(
        env: &Env,
        name: &String,
        active_stack: &mut Vec<String>,
        resolved_names: &mut Vec<String>,
        resolved: &mut Vec<(String, Address)>,
        depth: u32,
    ) -> Result<(), RouterError> {
        if depth > MAX_RECURSION_DEPTH {
            return Err(RouterError::RecursionLimitExceeded);
        }

        for existing in active_stack.iter() {
            if existing == *name {
                return Err(RouterError::CircularDependency);
            }
        }

        let mut already_resolved = false;
        for existing in resolved_names.iter() {
            if existing == *name {
                already_resolved = true;
                break;
            }
        }
        if already_resolved {
            return Ok(());
        }

        active_stack.push_back(name.clone());

        let dependencies = Self::get_dependencies_for_route(env, name.clone());
        for dependency in dependencies.iter() {
            Self::resolve_dependencies_recursive(
                env,
                &dependency,
                active_stack,
                resolved_names,
                resolved,
                depth + 1,
            )?;
        }

        let entry: RouteEntry = env
            .storage()
            .instance()
            .get(&DataKey::Route(name.clone()))
            .ok_or(RouterError::RouteNotFound)?;
        if entry.paused {
            return Err(RouterError::RoutePaused);
        }
        if is_route_expired(env, &entry) {
            return Err(RouterError::RouteExpired);
        }

        resolved.push_back((name.clone(), entry.address.clone()));
        resolved_names.push_back(name.clone());
        active_stack.pop_back();

        Ok(())
    }

    fn validate_dependency_cycle(
        env: &Env,
        route: &String,
        depends_on: &String,
    ) -> Result<(), RouterError> {
        let mut stack = Vec::new(env);
        Self::visit_dependencies(env, depends_on, route, &mut stack, 0)
    }

    fn visit_dependencies(
        env: &Env,
        current: &String,
        target: &String,
        stack: &mut Vec<String>,
        depth: u32,
    ) -> Result<(), RouterError> {
        if depth > MAX_RECURSION_DEPTH {
            return Err(RouterError::RecursionLimitExceeded);
        }

        for existing in stack.iter() {
            if existing == *current {
                return Err(RouterError::CircularDependency);
            }
        }

        if *current == *target {
            return Err(RouterError::CircularDependency);
        }

        stack.push_back(current.clone());
        let dependencies = Self::get_dependencies_for_route(env, current.clone());
        for dependency in dependencies.iter() {
            Self::visit_dependencies(env, &dependency, target, stack, depth + 1)?;
        }
        stack.pop_back();

        Ok(())
    }

    /// Return the active [`ScoringWeights`], falling back to safe defaults
    /// `(liquidity_weight=1, reliability_weight=1, fee_divisor=10)` when no
    /// explicit weights have been stored via [`set_scoring_weights`].
    fn scoring_weights_internal(env: &Env) -> ScoringWeights {
        env.storage()
            .instance()
            .get::<DataKey, ScoringWeights>(&DataKey::ScoringWeights)
            .unwrap_or(DEFAULT_SCORING_WEIGHTS)
    }

    /// Validates a route name for use in register_route and add_alias.
    ///
    /// Valid names are 1ΓÇô64 characters, containing only ASCII alphanumeric
    /// characters, hyphens (`-`), and forward slashes (`/`).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The route or alias name to validate.
    ///
    /// # Returns
    /// `Ok(())` if the name is valid and available.
    ///
    /// # Errors
    /// * [`RouterError::InvalidRouteName`] ΓÇö if the name is empty, whitespace-only, longer than 64 chars, or contains disallowed characters.
    /// * [`RouterError::RouteAlreadyExists`] ΓÇö if the name conflicts with an existing route or alias.
    /// Check that every field of `score` is within [`MAX_SCORE_VALUE`].
    ///
    /// Shared by [`Self::set_route_score`] and [`Self::set_route_scores_batch`]
    /// so both paths enforce identical bounds.
    fn normalize_version_name(env: &Env, version: &String, route: &String) -> String {
        let mut vbuf = [0u8; 64];
        let mut vlen = version.len() as usize;
        if vlen > 64 { vlen = 64; }
        version.copy_into_slice(&mut vbuf[..vlen]);

        let mut rbuf = [0u8; 64];
        let mut rlen = route.len() as usize;
        if rlen > 64 { rlen = 64; }
        route.copy_into_slice(&mut rbuf[..rlen]);

        let mut has_prefix = rlen > vlen && rbuf[vlen] == b'/';
        if has_prefix {
            let mut i = 0;
            while i < vlen {
                if rbuf[i] != vbuf[i] { has_prefix = false; break; }
                i += 1;
            }
        }
        if has_prefix {
            return route.clone();
        }

        let mut out = [0u8; 129];
        out[..vlen].copy_from_slice(&vbuf[..vlen]);
        out[vlen] = b'/';
        out[(vlen + 1)..(vlen + 1 + rlen)].copy_from_slice(&rbuf[..rlen]);
        let total = vlen + 1 + rlen;
        let s = core::str::from_utf8(&out[..total]).unwrap_or("");
        String::from_str(env, s)
    }

    fn normalize_version_name(env: &Env, version: &String, route: &String) -> String {
        let mut vbuf = [0u8; 64];
        let mut vlen = version.len() as usize;
        if vlen > 64 { vlen = 64; }
        version.copy_into_slice(&mut vbuf[..vlen]);

        let mut rbuf = [0u8; 64];
        let mut rlen = route.len() as usize;
        if rlen > 64 { rlen = 64; }
        route.copy_into_slice(&mut rbuf[..rlen]);

        let mut has_prefix = rlen > vlen && rbuf[vlen] == b'/';
        if has_prefix {
            let mut i = 0;
            while i < vlen {
                if rbuf[i] != vbuf[i] { has_prefix = false; break; }
                i += 1;
            }
        }
        if has_prefix {
            return route.clone();
        }

        let mut out = [0u8; 129];
        out[..vlen].copy_from_slice(&vbuf[..vlen]);
        out[vlen] = b'/';
        out[(vlen + 1)..(vlen + 1 + rlen)].copy_from_slice(&rbuf[..rlen]);
        let total = vlen + 1 + rlen;
        let s = core::str::from_utf8(&out[..total]).unwrap_or("");
        String::from_str(env, s)
    }

    fn validate_score(score: &RouteScore) -> Result<(), RouterError> {
        if score.liquidity_score > MAX_SCORE_VALUE
            || score.fee_bps > MAX_SCORE_VALUE
            || score.reliability_score > MAX_SCORE_VALUE
        {
            return Err(RouterError::InvalidScore);
        }
        Ok(())
    }

    fn validate_route_name(env: &Env, name: &String) -> Result<(), RouterError> {
        // Empty or longer than 64 characters is invalid.
        let len = name.len();
        if len == 0 || len > 64 {
            return Err(RouterError::InvalidRouteName);
        }

        // Only alphanumeric, '-', and '/' are allowed (this also rejects
        // whitespace-only names, since whitespace bytes aren't in the allow-list).
        let mut buf = [0u8; 64];
        let slice = &mut buf[..len as usize];
        name.copy_into_slice(slice);
        for &b in slice.iter() {
            if !matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'/') {
                return Err(RouterError::InvalidRouteName);
            }
        }

        // Check if name already exists as a route
        if env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteAlreadyExists);
        }

        // Check if name already exists as an alias
        if env.storage().instance().has(&DataKey::Alias(name.clone())) {
            return Err(RouterError::RouteAlreadyExists);
        }

        Ok(())
    }

    fn validate_metadata(meta: &RouteMetadata) -> Result<(), RouterError> {
        if meta.description.len() > MAX_METADATA_DESCRIPTION_LEN || meta.tags.len() > MAX_METADATA_TAGS {
            return Err(RouterError::InvalidMetadata);
        }
        for tag in meta.tags.iter() {
            let tlen = tag.len() as usize;
            if tlen == 0 || tlen > MAX_METADATA_TAG_LEN {
                return Err(RouterError::InvalidMetadata);
            }
            let mut tbuf = [0u8; 256];
            tag.copy_into_slice(&mut tbuf[..tlen]);
            if tbuf[..tlen].iter().all(|&b| b == b' ') {
                return Err(RouterError::InvalidMetadata);
            }
        }
        Ok(())
    }

    /// Returns `true` if `address` is the Stellar zero address.
    ///
    /// The zero address is used as a sentinel for "no owner" / invalid address.
    /// Extracted into a helper to avoid duplicating the comparison logic across
    /// `register_route` and `register_route_internal`.

    fn is_zero_address(env: &Env, address: &Address) -> bool {
        let zero_address = Address::from_string(&String::from_str(env, ZERO_ADDRESS_STR));
        *address == zero_address
    }

    fn router_error_to_batch(env: &Env, err: RouterError) -> router_common::BatchItemError {
        match err {
            RouterError::RouteAlreadyExists => router_common::BatchItemError::AlreadyExists,
            RouterError::InvalidRouteName => router_common::BatchItemError::InvalidName,
            RouterError::InvalidMetadata => router_common::BatchItemError::InvalidMetadata,
            RouterError::Unauthorized => router_common::BatchItemError::Unauthorized,
            RouterError::RouteNotFound => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RouteNotFound"),
            ),
            RouterError::AlreadyInitialized => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "AlreadyInitialized"),
            ),
            RouterError::NotInitialized => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "NotInitialized"),
            ),
            RouterError::RoutePaused => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RoutePaused"),
            ),
            RouterError::RouterPaused => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RouterPaused"),
            ),
            RouterError::CircularDependency => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "CircularDependency"),
            ),
            RouterError::RouteInUse => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RouteInUse"),
            ),
            RouterError::InvalidAddress => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "InvalidAddress"),
            ),
            RouterError::RouteExpired => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RouteExpired"),
            ),
            RouterError::InvalidScore => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "InvalidScore"),
            ),
            RouterError::TooManyRoutes => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "TooManyRoutes"),
            ),
            RouterError::InvalidTtlExtension => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "InvalidTtlExtension"),
            ),
            RouterError::RecursionLimitExceeded => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RecursionLimitExceeded"),
            ),
            RouterError::InvalidScoringWeights => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "InvalidScoringWeights"),
            ),
            RouterError::BatchTooLarge => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "BatchTooLarge"),
            ),
        }
    }

    fn register_route_internal(
        env: &Env,
        caller: &Address,
        name: String,
        address: Address,
        metadata: Option<RouteMetadata>,
        expires_at: Option<u32>,
    ) -> Result<(), RouterError> {
        Self::validate_route_name(env, &name)?;

        // Validate address is not the zero address
        if Self::is_zero_address(env, &address) {
            return Err(RouterError::InvalidAddress);
        }

        if let Some(ref meta) = metadata {
            Self::validate_metadata(meta)?;
        }
        // Enforce the route cap
        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::RouteCount)
            .unwrap_or(0);
        let max: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MaxRoutes)
            .unwrap_or(DEFAULT_MAX_ROUTES);
        if count >= max {
            return Err(RouterError::TooManyRoutes);
        }

        let entry = RouteEntry {
            address: address.clone(),
            name: name.clone(),
            paused: false,
            updated_by: caller.clone(),
            expires_at,
        };
        env.storage()
            .instance()
            .set(&DataKey::Route(name.clone()), &entry);

        if let Some(meta) = metadata {
            env.storage()
                .instance()
                .set(&DataKey::Metadata(name.clone()), &meta);
        }

        let mut route_names = Self::get_route_names(env);
        route_names.push_back(name.clone());
        env.storage()
            .instance()
            .set(&DataKey::RouteNames, &route_names);
        env.storage()
            .instance()
            .set(&DataKey::RouteCount, &(count + 1));

        env.events().publish(
            (Symbol::new(env, router_common::EVENT_ROUTE_REGISTERED),),
            (name, address),
        );

        Ok(())
    }

    fn remove_route_internal(env: &Env, name: String) -> Result<(), RouterError> {
        if !env.storage().instance().has(&DataKey::Route(name.clone())) {
            return Err(RouterError::RouteNotFound);
        }

        if Self::route_has_dependents(env, &name) {
            return Err(RouterError::RouteInUse);
        }

        env.storage()
            .instance()
            .remove(&DataKey::Route(name.clone()));
        env.storage()
            .instance()
            .remove(&DataKey::Metadata(name.clone()));
        // Issue #1436: without this, a re-registered route with the same
        // name would silently inherit the removed route's score.
        env.storage()
            .instance()
            .remove(&DataKey::Score(name.clone()));

        // Clean up the reverse index: for every route that `name` declared as a
        // dependency, remove `name` from that route's Dependents list.
        Self::remove_dependency_edges_for_route(env, &name);
        env.storage()
            .instance()
            .remove(&DataKey::Dependencies(name.clone()));
        // The Dependents entry for `name` itself is guaranteed empty at this
        // point (route_has_dependents returned false above), but remove it
        // anyway to avoid leaving a stale empty-vec entry.
        env.storage()
            .instance()
            .remove(&DataKey::Dependents(name.clone()));

        let route_names = Self::get_route_names(env);
        let mut updated_route_names = Vec::new(env);
        for route_name in route_names.iter() {
            if route_name != name {
                updated_route_names.push_back(route_name);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::RouteNames, &updated_route_names);

        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::RouteCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::RouteCount, &count.saturating_sub(1));

        Self::remove_aliases_for_route(env, &name);

        env.events().publish(
            (Symbol::new(env, router_common::EVENT_ROUTE_REMOVED),),
            name,
        );

        Ok(())
    }

    /// Removes `name` from the [`DataKey::Dependents`] list of every route that
    /// `name` declared as a direct dependency.
    ///
    /// Called at route-removal time so that the reverse index stays consistent:
    /// once `name` is gone, it should no longer appear in any other route's
    /// "who depends on me" list.
    fn remove_dependency_edges_for_route(env: &Env, name: &String) {
        let own_deps = Self::get_dependencies_for_route(env, name.clone());
        for dep in own_deps.iter() {
            let existing: Vec<String> = env
                .storage()
                .instance()
                .get(&DataKey::Dependents(dep.clone()))
                .unwrap_or_else(|| Vec::new(env));
            let mut updated = Vec::new(env);
            for entry in existing.iter() {
                if entry != *name {
                    updated.push_back(entry);
                }
            }
            if updated.is_empty() {
                env.storage()
                    .instance()
                    .remove(&DataKey::Dependents(dep.clone()));
            } else {
                env.storage()
                    .instance()
                    .set(&DataKey::Dependents(dep.clone()), &updated);
            }
        }
    }

    /// Checks if any other route depends on the given route name.
    ///
    /// Uses the [`DataKey::Dependents`] reverse index written by
    /// [`set_route_dependency`](Self::set_route_dependency) for an O(1) lookup
    /// instead of scanning every registered route.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The route name to check for dependents.
    ///
    /// # Returns
    /// `true` if at least one other route depends on this route, `false` otherwise.
    fn route_has_dependents(env: &Env, name: &String) -> bool {
        env.storage()
            .instance()
            .get::<DataKey, Vec<String>>(&DataKey::Dependents(name.clone()))
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    /// Splits a request path into its non-empty segments.
    ///
    /// Empty segments produced by leading, trailing, or repeated slashes
    /// (e.g. `//users`, `/users/`, `/users//profile`) are filtered out so
    /// callers never index into a missing segment and never panic.
    fn split_path_segments(env: &Env, path: &String) -> Vec<String> {
        let mut segments = Vec::new(env);
        let mut current = alloc::string::String::new();
        let raw = path.to_string();
        for ch in raw.chars() {
            if ch == '/' {
                if !current.is_empty() {
                    segments.push_back(String::from_str(env, &current));
                    current.clear();
                }
            } else {
                current.push(ch);
            }
        }
        if !current.is_empty() {
            segments.push_back(String::from_str(env, &current));
        }
        segments
    }

    /// Matches a request path against a registered route name, ignoring empty
    /// path segments. Returns `true` when the normalized segment sequences are
    /// equal. Never panics on empty or malformed paths.
    fn path_matches_route(env: &Env, path: &String, route_name: &String) -> bool {
        let path_segments = Self::split_path_segments(env, path);
        let route_segments = Self::split_path_segments(env, route_name);
        if path_segments.len() != route_segments.len() {
            return false;
        }
        for i in 0..path_segments.len() {
            match (path_segments.get(i), route_segments.get(i)) {
                (Some(a), Some(b)) => {
                    if a != b {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

// ΓöÇΓöÇ Tests ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::format;
    use alloc::string::ToString;
    use soroban_sdk::{
        testutils::{Address as _, Events, Ledger},
        vec, Env, IntoVal, String,
    };

    fn setup() -> (Env, Address, RouterCoreClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterCore);
        let client = RouterCoreClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin, &None);
        (env, admin, client)
    }

    #[test]
    fn test_register_and_resolve() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let resolved = client.resolve(&name);
        assert_eq!(resolved, addr);
        assert_eq!(client.total_routed(), 1);

        // Verify route_registered event carries both name and address
        let events = env.events().all();
        let reg_event = events
            .iter()
            .find(|e| {
                e.1.get(0)
                    .map(|v| {
                        let s: Symbol = v.into_val(&env);
                        s == Symbol::new(&env, "route_registered")
                    })
                    .unwrap_or(false)
            })
            .unwrap();
        let (emitted_name, emitted_addr): (String, Address) = reg_event.2.into_val(&env);
        assert_eq!(emitted_name, name);
        assert_eq!(emitted_addr, addr);
    }

    #[test]
    fn test_set_route_score_rejects_liquidity_above_100() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let result = client.try_set_route_score(
            &admin,
            &name,
            &RouteScore {
                liquidity_score: 101,
                fee_bps: 10,
                reliability_score: 90,
            },
        );

        assert_eq!(result, Err(Ok(RouterError::InvalidScore)));
    }

    #[test]
    fn test_set_route_score_rejects_reliability_above_100() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let result = client.try_set_route_score(
            &admin,
            &name,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 101,
            },
        );

        assert_eq!(result, Err(Ok(RouterError::InvalidScore)));
    }

    #[test]
    fn test_best_route_score_calculation_still_works() {
        let (env, admin, client) = setup();
        let route_a = String::from_str(&env, "route-a");
        let route_b = String::from_str(&env, "route-b");
        let addr_a = Address::generate(&env);
        let addr_b = Address::generate(&env);

        client.register_route(&admin, &route_a, &addr_a, &None);
        client.register_route(&admin, &route_b, &addr_b, &None);
        client.set_route_score(
            &admin,
            &route_a,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );
        client.set_route_score(
            &admin,
            &route_b,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 20,
                reliability_score: 70,
            },
        );

        let candidates = vec![&env, route_a.clone(), route_b.clone()];
        let best = client.get_best_route(&candidates, &0, &None);
        assert_eq!(best, Some(route_a));
    }

    #[test]
    fn test_update_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &name, &addr1, &None);
        client.update_route(&admin, &name, &addr2);
        assert_eq!(client.resolve(&name), addr2);
    }

    #[test]
    fn test_remove_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.remove_route(&admin, &name);
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    // ── Issue #1436: remove_route must also clear DataKey::Score ──────────────

    #[test]
    fn test_remove_route_clears_score() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_route_score(
            &admin,
            &name,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );
        assert!(client.get_route_score(&name).is_some());

        client.remove_route(&admin, &name);

        assert_eq!(client.get_route_score(&name), None);
    }

    #[test]
    fn test_remove_route_then_reregister_does_not_inherit_old_score() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_route_score(
            &admin,
            &name,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );
        client.remove_route(&admin, &name);

        // Re-register the same name, possibly pointing at a different address.
        let new_addr = Address::generate(&env);
        client.register_route(&admin, &name, &new_addr, &None);

        assert_eq!(client.get_route_score(&name), None);
    }

    #[test]
    fn test_remove_routes_batch_clears_score() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_route_score(
            &admin,
            &name,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );
        assert!(client.get_route_score(&name).is_some());

        client.remove_routes_batch(&admin, &vec![&env, name.clone()], &false);

        assert_eq!(client.get_route_score(&name), None);
    }

    #[test]
    fn test_set_and_get_route_dependencies() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_addr = Address::generate(&env);
        let dex_addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &oracle_addr, &None);
        client.register_route(&admin, &dex, &dex_addr, &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        let dependencies = client.get_route_dependencies(&dex);
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies.get(0).unwrap(), oracle);
    }

    #[test]
    fn test_get_route_dependencies_nonexistent_route_fails() {
        let (env, _admin, client) = setup();
        let result = client.try_get_route_dependencies(&String::from_str(&env, "missing"));
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_circular_dependency_is_rejected() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        let result = client.try_set_route_dependency(&admin, &name, &name);
        assert_eq!(result, Err(Ok(RouterError::CircularDependency)));
    }

    #[test]
    fn test_remove_route_rejected_when_other_routes_depend_on_it() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_addr = Address::generate(&env);
        let dex_addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &oracle_addr, &None);
        client.register_route(&admin, &dex, &dex_addr, &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        let result = client.try_remove_route(&admin, &oracle);
        assert_eq!(result, Err(Ok(RouterError::RouteInUse)));
    }

    #[test]
    fn test_remove_route_clears_dependencies_for_reregistered_route() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        client.remove_route(&admin, &dex);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);

        // The re-registered route must not inherit the deleted route's edges.
        assert_eq!(client.get_route_dependencies(&dex).len(), 0);
    }

    // ── Dependents reverse-index tests ───────────────────────────────────────

    /// set_route_dependency must populate the reverse index so that
    /// route_has_dependents (exercised indirectly via remove_route) can
    /// correctly block removal of a depended-upon route.
    #[test]
    fn test_dependents_index_populated_on_set_route_dependency() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);

        // Before the edge is added, oracle has no dependents — removal must succeed.
        client.remove_route(&admin, &oracle);

        // Re-register oracle and wire the dependency dex -> oracle.
        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        // Now oracle has a dependent (dex), so removal must be rejected.
        assert_eq!(
            client.try_remove_route(&admin, &oracle),
            Err(Ok(RouterError::RouteInUse))
        );
    }

    /// Duplicate calls to set_route_dependency must NOT duplicate the entry in
    /// the Dependents index — the removal guard should still hold after a
    /// single depender is removed.
    #[test]
    fn test_dependents_index_no_duplicate_on_repeated_set_route_dependency() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);

        // Setting the same edge twice must be idempotent.
        client.set_route_dependency(&admin, &dex, &oracle);
        client.set_route_dependency(&admin, &dex, &oracle);

        // oracle still has exactly one logical depender (dex).
        assert_eq!(
            client.try_remove_route(&admin, &oracle),
            Err(Ok(RouterError::RouteInUse))
        );

        // Remove dex; now oracle should be removable.
        client.remove_route(&admin, &dex);
        assert!(client.try_remove_route(&admin, &oracle).is_ok());
    }

    /// After the last depender is removed, the Dependents index for the
    /// target route must be cleaned up so that target can itself be removed.
    #[test]
    fn test_dependents_index_cleaned_up_after_depender_removed() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        // Removing oracle is blocked while dex depends on it.
        assert_eq!(
            client.try_remove_route(&admin, &oracle),
            Err(Ok(RouterError::RouteInUse))
        );

        // Remove the depender.
        client.remove_route(&admin, &dex);

        // Now the index is clean — oracle can be removed without error.
        assert!(client.try_remove_route(&admin, &oracle).is_ok());
    }

    /// With multiple dependers, removing one of them must leave the target
    /// still protected (the index must not be erroneously emptied until the
    /// last depender is gone).
    #[test]
    fn test_dependents_index_multiple_dependers_partial_cleanup() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let vault = String::from_str(&env, "vault");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.register_route(&admin, &vault, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);
        client.set_route_dependency(&admin, &vault, &oracle);

        // Both dependers present — oracle is blocked.
        assert_eq!(
            client.try_remove_route(&admin, &oracle),
            Err(Ok(RouterError::RouteInUse))
        );

        // Remove one depender.
        client.remove_route(&admin, &dex);

        // oracle is still blocked because vault still depends on it.
        assert_eq!(
            client.try_remove_route(&admin, &oracle),
            Err(Ok(RouterError::RouteInUse))
        );

        // Remove the last depender.
        client.remove_route(&admin, &vault);

        // Now oracle can be removed.
        assert!(client.try_remove_route(&admin, &oracle).is_ok());
    }

    /// Removing a route that itself declared dependencies must clean up those
    /// dependency edges from the Dependents index so the targets can later be
    /// removed once no other route depends on them.
    ///
    /// This exercises the batch path (`remove_routes_batch` ->
    /// `remove_route_internal`), which is the only caller of
    /// `remove_route_internal` and therefore the only path that reaches its
    /// `RouteInUse` branch and its `remove_dependency_edges_for_route` cleanup.
    #[test]
    fn test_dependents_index_cleaned_up_via_remove_route_internal() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &oracle_addr, &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        // oracle is still a dependency target of dex: the batch path must
        // report a RouteInUse failure for it and leave it registered.
        let names = vec![&env, oracle.clone()];
        let result = client.remove_routes_batch(&admin, &names, &false);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        let failure = result.failures.get(0).unwrap();
        assert_eq!(failure.index, 0);
        assert_eq!(
            failure.error,
            BatchItemError::Custom(String::from_str(&env, "RouteInUse"))
        );
        assert_eq!(client.resolve(&oracle), oracle_addr);

        // Remove the depender through the batch path; this must clean up the
        // Dependents index for oracle via remove_route_internal.
        let names = vec![&env, dex.clone()];
        let result = client.remove_routes_batch(&admin, &names, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.failures.len(), 0);

        // oracle's Dependents index is now empty — batch removal must succeed.
        let names = vec![&env, oracle.clone()];
        let result = client.remove_routes_batch(&admin, &names, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.failures.len(), 0);
        assert_eq!(
            client.try_resolve(&oracle),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    /// A route that has never been a dependency target (no Dependents entry)
    /// must be removable immediately — the O(1) lookup must not false-positive.
    #[test]
    fn test_route_without_dependents_can_always_be_removed() {
        let (env, admin, client) = setup();
        let standalone = String::from_str(&env, "standalone");
        client.register_route(&admin, &standalone, &Address::generate(&env), &None);
        // No dependency edges ever created.
        assert!(client.try_remove_route(&admin, &standalone).is_ok());
    }

    #[test]
    fn test_resolve_with_dependencies_returns_dependency_order() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_addr = Address::generate(&env);
        let dex_addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &oracle_addr, &None);
        client.register_route(&admin, &dex, &dex_addr, &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        let resolved = client.resolve_with_dependencies(&dex);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved.get(0).unwrap().0, oracle);
        assert_eq!(resolved.get(0).unwrap().1, oracle_addr);
        assert_eq!(resolved.get(1).unwrap().0, dex);
        assert_eq!(resolved.get(1).unwrap().1, dex_addr);
    }

    #[test]
    fn test_duplicate_route_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let result = client.try_register_route(&admin, &name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    #[test]
    fn test_register_route_description_too_long_returns_invalid_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let long_description = alloc::string::String::from("a").repeat(257);
        let metadata = RouteMetadata {
            description: String::from_str(&env, &long_description),
            tags: Vec::new(&env),
            owner: admin.clone(),
        };

        let result = client.try_register_route(&admin, &name, &addr, &Some(metadata));
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));
    }

    #[test]
    fn test_register_route_too_many_tags_returns_invalid_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let mut tags = Vec::new(&env);
        for i in 0..6 {
            tags.push_back(String::from_str(
                &env,
                &alloc::string::String::from("tag").repeat(i + 1),
            ));
        }
        let metadata = RouteMetadata {
            description: String::from_str(&env, "valid description"),
            tags,
            owner: admin.clone(),
        };

        let result = client.try_register_route(&admin, &name, &addr, &Some(metadata));
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));
    }

    #[test]
    fn test_pause_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_route_paused(&admin, &name, &true);
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RoutePaused)));
    }

    #[test]
    fn test_pause_and_unpause_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        // Register a route
        client.register_route(&admin, &name, &addr, &None);

        // Verify resolve works initially
        let resolved = client.resolve(&name);
        assert_eq!(resolved, addr);

        // Pause the route
        client.set_route_paused(&admin, &name, &true);

        // Assert that resolve now fails with RoutePaused error
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RoutePaused)));

        // Unpause the route
        client.set_route_paused(&admin, &name, &false);

        // Assert that resolve works again
        let resolved = client.resolve(&name);
        assert_eq!(resolved, addr);
    }

    #[test]
    fn test_paused_route_resolve_emits_no_event() {
        // `resolve` on a paused route returns `Err`, and the host discards
        // all events published during an invocation that fails. So
        // `resolve` must not publish `route_resolve_paused` on this path:
        // doing so would be misleading (it would never be observable by
        // indexers/getEvents, only in-process). This is what is actually
        // observable via `try_resolve`.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        client.set_route_paused(&admin, &name, &true);

        let events_before = env.events().all().len();

        // Attempt to resolve the paused route
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RoutePaused)));

        // No new event was published by the failed resolve attempt.
        assert_eq!(env.events().all().len(), events_before);
    }

    #[test]
    fn test_pause_router() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_paused(&admin, &true);
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouterPaused)));
    }

    #[test]
    fn test_unauthorized_register_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let result = client.try_register_route(&attacker, &name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
    }

    #[test]
    fn test_transfer_admin() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        assert_eq!(client.admin(), new_admin);
    }

    #[test]
    fn test_register_empty_name_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &String::from_str(&env, ""), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_space_only_name_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let result =
            client.try_register_route(&admin, &String::from_str(&env, "   "), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_tab_only_name_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &String::from_str(&env, "\t"), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_newline_only_name_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &String::from_str(&env, "\n"), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_transfer_admin_emits_event() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);

        client.transfer_admin(&admin, &new_admin);

        let event = env.events().all().last().unwrap().clone();
        assert_eq!(event.0, client.address);
        assert_eq!(
            event.1,
            vec![
                &env,
                Symbol::new(&env, router_common::EVENT_ADMIN_TRANSFERRED).into_val(&env)
            ]
        );
    }

    #[test]
    fn test_set_route_paused_emits_event() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let events_before = env.events().all().len();
        client.set_route_paused(&admin, &name, &true);
        let events_after = env.events().all().len();

        // Verify an event was emitted
        assert_eq!(events_after, events_before + 1);
    }

    #[test]
    fn test_set_paused_emits_event() {
        let (env, admin, client) = setup();

        let events_before = env.events().all().len();
        client.set_paused(&admin, &true);
        let events_after = env.events().all().len();

        // Verify an event was emitted
        assert_eq!(events_after, events_before + 1);
    }

    #[test]
    fn test_resolve_unknown_route_fails() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "unknown");
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_get_all_routes_empty() {
        let (_env, _, client) = setup();
        let routes: Vec<String> = client.get_all_routes();
        assert!(routes.is_empty());
    }

    #[test]
    fn test_initialize_twice_fails() {
        let (env, _, client) = setup();
        let second_admin = Address::generate(&env);
        let result = client.try_initialize(&second_admin, &None);
        assert_eq!(result, Err(Ok(RouterError::AlreadyInitialized)));
    }

    #[test]
    fn test_initialize_zero_max_routes_fails() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterCore);
        let client = RouterCoreClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let result = client.try_initialize(&admin, &Some(0));
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_route_fails_once_max_routes_reached() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterCore);
        let client = RouterCoreClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin, &Some(1));

        client.register_route(
            &admin,
            &String::from_str(&env, "a"),
            &Address::generate(&env),
            &None,
        );
        let result = client.try_register_route(
            &admin,
            &String::from_str(&env, "b"),
            &Address::generate(&env),
            &None,
        );
        assert_eq!(result, Err(Ok(RouterError::TooManyRoutes)));
    }

    #[test]
    fn test_set_max_routes_updates_get_max_routes() {
        let (_env, admin, client) = setup();
        assert_eq!(client.get_max_routes(), 1_000);
        client.set_max_routes(&admin, &5);
        assert_eq!(client.get_max_routes(), 5);
    }

    #[test]
    fn test_set_max_routes_rejects_zero() {
        let (_env, admin, client) = setup();
        let result = client.try_set_max_routes(&admin, &0);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
        assert_eq!(client.get_max_routes(), 1_000);
    }

    #[test]
    fn test_set_max_routes_rejects_unauthorized_caller() {
        let (env, _admin, client) = setup();
        let unauthorized = Address::generate(&env);
        let result = client.try_set_max_routes(&unauthorized, &5);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        assert_eq!(client.get_max_routes(), 1_000);
    }

    #[test]
    fn test_update_route_while_paused_succeeds() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &name, &addr1, &None);
        client.set_route_paused(&admin, &name, &true);
        client.update_route(&admin, &name, &addr2);
        let entry = client.get_route(&name).unwrap();
        assert_eq!(entry.address, addr2);
        assert!(entry.paused); // still paused after update
    }

    #[test]
    fn test_resolve_succeeds_after_unpause() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_route_paused(&admin, &name, &true);
        client.set_route_paused(&admin, &name, &false);
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_router_unpause_round_trip() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.set_paused(&admin, &true);
        assert_eq!(
            client.try_resolve(&name),
            Err(Ok(RouterError::RouterPaused))
        );
        client.set_paused(&admin, &false);
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_is_paused_reflects_set_paused() {
        let (_env, admin, client) = setup();
        assert!(!client.is_paused());

        client.set_paused(&admin, &true);
        assert!(client.is_paused());

        client.set_paused(&admin, &false);
        assert!(!client.is_paused());
    }

    #[test]
    fn test_update_route_emits_overwritten_event() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &name, &addr1, &None);

        let events_before = env.events().all().len();
        client.update_route(&admin, &name, &addr2);
        let events_after = env.events().all().len();

        // Two events: route_updated + route_overwritten
        assert_eq!(events_after, events_before + 2);

        // Verify route_overwritten event carries old and new addresses
        let overwrite_event = env.events().all().last().unwrap().clone();
        assert_eq!(overwrite_event.0, client.address);
        assert_eq!(
            overwrite_event.1,
            vec![&env, Symbol::new(&env, "route_overwritten").into_val(&env)]
        );
    }

    #[test]
    fn test_get_all_routes_multiple() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr1, &None);
        client.register_route(&admin, &vault, &addr2, &None);
        let routes: Vec<String> = client.get_all_routes();
        assert_eq!(routes.len(), 2);
        assert!(routes.contains(&oracle));
        assert!(routes.contains(&vault));
    }

    #[test]
    fn test_register_empty_route_name_fails() {
        let (env, admin, client) = setup();
        let empty_name = String::from_str(&env, "");
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &empty_name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_carriage_return_only_name_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &String::from_str(&env, "\r"), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_mixed_whitespace_name_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let result =
            client.try_register_route(&admin, &String::from_str(&env, " \t\n\r"), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_name_too_long_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        // 65 alphanumeric chars — exceeds max length of 64
        let long_name = String::from_str(&env, &"a".repeat(65));
        let result = client.try_register_route(&admin, &long_name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_name_at_max_length_succeeds() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        // Exactly 64 chars ΓÇö must succeed
        let name = String::from_str(&env, &"a".repeat(64));
        assert!(client
            .try_register_route(&admin, &name, &addr, &None)
            .is_ok());
    }

    #[test]
    fn test_register_name_with_special_chars_fails() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        // Underscore is not allowed
        let result =
            client.try_register_route(&admin, &String::from_str(&env, "oracle_v1"), &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_register_name_with_slash_and_hyphen_succeeds() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        // Slash and hyphen are allowed
        let name = String::from_str(&env, "oracle/get-price");
        assert!(client
            .try_register_route(&admin, &name, &addr, &None)
            .is_ok());
    }

    #[test]
    fn test_get_all_routes_updates_after_remove() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr1, &None);
        client.register_route(&admin, &vault, &addr2, &None);
        assert_eq!(client.get_all_routes().len(), 2);

        client.remove_route(&admin, &oracle);
        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 1);
        assert!(!routes.contains(&oracle));
        assert!(routes.contains(&vault));
    }

    #[test]
    fn test_get_all_routes_re_register_after_remove() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr1, &None);
        assert_eq!(client.get_all_routes().len(), 1);

        client.remove_route(&admin, &oracle);
        assert_eq!(client.get_all_routes().len(), 0);

        client.register_route(&admin, &oracle, &addr2, &None);
        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 1);
        assert!(routes.contains(&oracle));
    }

    #[test]
    fn test_pause_all_blocks_new_resolutions() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // Verify resolve works before pause
        assert_eq!(client.resolve(&name), addr);

        // Pause the router
        client.set_paused(&admin, &true);

        // Verify resolve fails after pause
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouterPaused)));
    }

    #[test]
    fn test_pause_all_checked_before_route_lookup() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // Pause the router
        client.set_paused(&admin, &true);

        // Even with a valid route, resolve should fail with RouterPaused, not RouteNotFound
        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouterPaused)));
    }

    #[test]
    fn test_add_alias_resolves_to_original() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);
        assert_eq!(client.resolve(&alias), addr);
    }

    #[test]
    fn test_remove_alias() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);
        client.remove_alias(&admin, &alias);
        let result = client.try_resolve(&alias);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_alias_for_nonexistent_route_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let result = client.try_add_alias(&admin, &name, &alias);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    // ΓöÇΓöÇ Issue #630: alias changes must trigger best-route recomputation ΓöÇΓöÇΓöÇΓöÇΓöÇ

    /// add_alias must call recompute_best_route so the cached best route is
    /// fresh after an alias is created. Verified by confirming that resolve()
    /// still returns the correct scored route after an alias is added.
    #[test]
    fn test_add_alias_triggers_best_route_recompute() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let alias = String::from_str(&env, "route-a-alias");
        let addr1 = Address::generate(&env);

        client.register_route(&admin, &r1, &addr1, &None);
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );

        // Creating an alias must not corrupt the cached best route:
        // resolving should still return the scored route's address.
        client.add_alias(&admin, &r1, &alias);
        assert_eq!(client.resolve(&r1), addr1);
        assert_eq!(client.resolve(&alias), addr1);
    }

    /// remove_alias must call recompute_best_route so the cached best route is
    /// fresh after an alias is removed. Verified by confirming that resolve()
    /// still returns the correct scored route after the alias is gone.
    #[test]
    fn test_remove_alias_triggers_best_route_recompute() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let alias = String::from_str(&env, "route-a-alias");
        let addr1 = Address::generate(&env);

        client.register_route(&admin, &r1, &addr1, &None);
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );
        client.add_alias(&admin, &r1, &alias);

        // Removing the alias must not corrupt the cached best route.
        client.remove_alias(&admin, &alias);
        assert_eq!(client.resolve(&r1), addr1);
    }

    /// With two scored routes, adding an alias to the non-best route must not
    /// accidentally replace the cached best route with the lower-scored one.
    #[test]
    fn test_add_alias_does_not_displace_cached_best_route() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let alias = String::from_str(&env, "route-b-alias");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);

        // r1 scores higher
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 5,
                reliability_score: 95,
            },
        );
        client.set_route_score(
            &admin,
            &r2,
            &RouteScore {
                liquidity_score: 40,
                fee_bps: 50,
                reliability_score: 40,
            },
        );

        // r1 should be the best route before the alias
        assert_eq!(client.resolve(&r1), addr1);

        // Adding an alias to r2 must not evict r1 from the cache
        client.add_alias(&admin, &r2, &alias);
        assert_eq!(client.resolve(&r1), addr1);
        assert_eq!(client.resolve(&alias), addr1); // score-based: still resolves to r1
    }

    #[test]
    fn test_alias_resolved_event_reports_cached_best_route() {
        let (env, admin, client) = setup();
        let best_route = String::from_str(&env, "route-a");
        let aliased_route = String::from_str(&env, "route-b");
        let alias = String::from_str(&env, "route-b-alias");
        let best_address = Address::generate(&env);
        let aliased_address = Address::generate(&env);

        client.register_route(&admin, &best_route, &best_address, &None);
        client.register_route(&admin, &aliased_route, &aliased_address, &None);
        client.set_route_score(
            &admin,
            &best_route,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 5,
                reliability_score: 95,
            },
        );
        client.set_route_score(
            &admin,
            &aliased_route,
            &RouteScore {
                liquidity_score: 40,
                fee_bps: 50,
                reliability_score: 40,
            },
        );
        client.add_alias(&admin, &aliased_route, &alias);

        let events_before_resolve = env.events().all().len();
        assert_eq!(client.resolve(&alias), best_address);

        let events = env.events().all();
        let mut resolve_events = events.iter().skip(events_before_resolve as usize);
        let alias_event = resolve_events
            .clone()
            .find(|event| {
                event
                    .1
                    .get(0)
                    .map(|value| {
                        let symbol: Symbol = value.into_val(&env);
                        symbol == Symbol::new(&env, router_common::EVENT_ALIAS_RESOLVED)
                    })
                    .unwrap_or(false)
            })
            .unwrap();
        let (emitted_alias, emitted_route): (String, String) = alias_event.2.into_val(&env);
        assert_eq!(emitted_alias, alias);
        assert_eq!(emitted_route, best_route);

        let routed_event = resolve_events
            .find(|event| {
                event
                    .1
                    .get(0)
                    .map(|value| {
                        let symbol: Symbol = value.into_val(&env);
                        symbol == Symbol::new(&env, router_common::EVENT_ROUTED)
                    })
                    .unwrap_or(false)
            })
            .unwrap();
        let (routed_name, routed_address): (String, Address) = routed_event.2.into_val(&env);
        assert_eq!(routed_name, best_route);
        assert_eq!(routed_address, best_address);
    }

    #[test]
    fn test_alias_name_cannot_be_existing_route() {
        let (env, admin, client) = setup();
        let name1 = String::from_str(&env, "oracle");
        let name2 = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &name1, &addr1, &None);
        client.register_route(&admin, &name2, &addr2, &None);
        let result = client.try_add_alias(&admin, &name1, &name2);
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    #[test]
    fn test_resolve_dangling_alias_returns_route_not_found() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);

        // Remove the underlying route
        client.remove_route(&admin, &name);

        // Alias key still exists, but target route is gone
        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_add_alias_to_removed_route_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-alias");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        client.remove_route(&admin, &name);

        // Should fail ΓÇö target route no longer exists
        assert_eq!(
            client.try_add_alias(&admin, &name, &alias),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_register_route_with_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let description = String::from_str(&env, "Oracle price feed");
        let tags = vec![
            &env,
            String::from_str(&env, "defi"),
            String::from_str(&env, "oracle"),
        ];
        let owner = admin.clone();

        let metadata = Some(RouteMetadata {
            description: description.clone(),
            tags: tags.clone(),
            owner: owner.clone(),
        });

        client.register_route(&admin, &name, &addr, &metadata);

        let retrieved_metadata = client.get_metadata(&name);
        assert_eq!(retrieved_metadata, metadata);
    }

    #[test]
    fn test_update_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);

        let description = String::from_str(&env, "Updated oracle");
        let tags = vec![&env, String::from_str(&env, "v2")];
        let metadata = Some(RouteMetadata {
            description,
            tags,
            owner: Address::generate(&env),
        });

        let events_before = env.events().all().len();
        client.update_metadata(&admin, &name, &metadata);
        let events_after = env.events().all().len();

        assert_eq!(events_after, events_before + 1);

        let retrieved = client.get_metadata(&name);
        assert_eq!(retrieved, metadata);
    }

    #[test]
    fn test_metadata_updated_event_includes_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let description = String::from_str(&env, "Test metadata");
        let tags = vec![&env, String::from_str(&env, "test")];
        let metadata = Some(RouteMetadata {
            description,
            tags,
            owner: Address::generate(&env),
        });

        client.register_route(&admin, &name, &addr, &None);
        client.update_metadata(&admin, &name, &metadata);

        let event = env.events().all().last().unwrap().clone();
        assert_eq!(event.0, client.address);
        assert_eq!(
            event.1,
            vec![&env, Symbol::new(&env, "metadata_updated").into_val(&env)]
        );

        let (emitted_name, has_metadata): (String, bool) = event.2.into_val(&env);
        assert_eq!(emitted_name, name);
        assert!(has_metadata);
    }

    #[test]
    fn test_metadata_updated_event_when_cleared() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        let description = String::from_str(&env, "Initial metadata");
        let tags = vec![&env, String::from_str(&env, "test")];
        let metadata = Some(RouteMetadata {
            description,
            tags,
            owner: Address::generate(&env),
        });

        client.register_route(&admin, &name, &addr, &metadata);

        client.update_metadata(&admin, &name, &None);

        let events = env.events().all();
        let meta_event = events
            .iter()
            .find(|e| {
                e.1.get(0)
                    .map(|v| {
                        let s: Symbol = v.into_val(&env);
                        s == Symbol::new(&env, "metadata_updated")
                    })
                    .unwrap_or(false)
            })
            .unwrap();

        let (_emitted_name, has_metadata): (String, bool) = meta_event.2.into_val(&env);
        assert!(!has_metadata);
    }

    #[test]
    fn test_set_route_paused_updates_updated_by() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        // Register a route with admin A
        client.register_route(&admin, &name, &addr, &None);

        // Verify initial updated_by is admin
        let entry = client.get_route(&name).unwrap();
        assert_eq!(entry.updated_by, admin);

        // Transfer admin to B
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);

        // Pause with B
        client.set_route_paused(&new_admin, &name, &true);

        // Verify updated_by is now B
        let entry = client.get_route(&name).unwrap();
        assert_eq!(entry.updated_by, new_admin);
    }

    #[test]
    fn test_resolve_alias_to_paused_route_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);
        client.set_route_paused(&admin, &name, &true);
        // Resolving alias should fail with RoutePaused
        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RoutePaused))
        );
    }

    // ΓöÇΓöÇ RouteMetadata validation tests (issues #180 & #191) ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_update_metadata_description_too_long_returns_invalid_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // 257-char description ΓÇö must fail
        let long_desc = String::from_str(&env, &"a".repeat(257));
        let metadata = Some(RouteMetadata {
            description: long_desc,
            tags: Vec::new(&env),
            owner: Address::generate(&env),
        });
        assert_eq!(
            client.try_update_metadata(&admin, &name, &metadata),
            Err(Ok(RouterError::InvalidMetadata))
        );
    }

    #[test]
    fn test_update_metadata_too_many_tags_returns_invalid_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // 6 tags ΓÇö must fail
        let mut tags = Vec::new(&env);
        for i in 0..6u32 {
            tags.push_back(String::from_str(&env, &i.to_string()));
        }
        let metadata = Some(RouteMetadata {
            description: String::from_str(&env, "valid"),
            tags,
            owner: Address::generate(&env),
        });
        assert_eq!(
            client.try_update_metadata(&admin, &name, &metadata),
            Err(Ok(RouterError::InvalidMetadata))
        );
    }

    #[test]
    fn test_resolve_alias_to_paused_route_emits_no_event() {
        // Resolving an alias that points at a paused route fails with
        // `RoutePaused`. Since that's an `Err` path, the host discards all
        // events from the invocation: neither `alias_resolved` (which would
        // have carried the canonical name) nor `route_resolve_paused` is
        // actually observable, so `resolve` must not publish either here.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);
        client.set_route_paused(&admin, &name, &true);

        let events_before = env.events().all().len();

        // Attempt to resolve the paused alias
        let result = client.try_resolve(&alias);
        assert_eq!(result, Err(Ok(RouterError::RoutePaused)));

        // No new event was published by the failed resolve attempt.
        assert_eq!(env.events().all().len(), events_before);
    }

    #[test]
    fn test_update_metadata_valid_succeeds() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let mut tags = Vec::new(&env);
        tags.push_back(String::from_str(&env, "defi"));
        let metadata = Some(RouteMetadata {
            description: String::from_str(&env, "valid description"),
            tags,
            owner: Address::generate(&env),
        });
        assert!(client.try_update_metadata(&admin, &name, &metadata).is_ok());
        assert_eq!(client.get_metadata(&name), metadata);
    }

    #[test]
    fn test_update_metadata_clears_when_none() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        let metadata = Some(RouteMetadata {
            description: String::from_str(&env, "initial"),
            tags: Vec::new(&env),
            owner: Address::generate(&env),
        });
        client.register_route(&admin, &name, &addr, &metadata);
        assert!(client.get_metadata(&name).is_some());

        client.update_metadata(&admin, &name, &None);
        assert_eq!(client.get_metadata(&name), None);
    }

    #[test]
    fn test_update_metadata_description_at_limit() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // Exactly 256 chars ΓÇö must succeed
        let desc = String::from_str(&env, &"a".repeat(256));
        let metadata = Some(RouteMetadata {
            description: desc,
            tags: Vec::new(&env),
            owner: Address::generate(&env),
        });
        assert!(client.try_update_metadata(&admin, &name, &metadata).is_ok());
    }

    #[test]
    fn test_update_metadata_description_over_limit() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // 257 chars ΓÇö must fail
        let desc = String::from_str(&env, &"a".repeat(257));
        let metadata = Some(RouteMetadata {
            description: desc,
            tags: Vec::new(&env),
            owner: Address::generate(&env),
        });
        assert_eq!(
            client.try_update_metadata(&admin, &name, &metadata),
            Err(Ok(RouterError::InvalidMetadata))
        );
    }

    #[test]
    fn test_update_metadata_tags_at_limit() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // Exactly 5 tags ΓÇö must succeed
        let mut tags = Vec::new(&env);
        for i in 0..5u32 {
            tags.push_back(String::from_str(&env, &i.to_string()));
        }
        let metadata = Some(RouteMetadata {
            description: String::from_str(&env, "valid"),
            tags,
            owner: Address::generate(&env),
        });
        assert!(client.try_update_metadata(&admin, &name, &metadata).is_ok());
    }

    #[test]
    fn test_update_metadata_tags_over_limit() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        // 6 tags ΓÇö must fail
        let mut tags = Vec::new(&env);
        for i in 0..6u32 {
            tags.push_back(String::from_str(&env, &i.to_string()));
        }
        let metadata = Some(RouteMetadata {
            description: String::from_str(&env, "valid"),
            tags,
            owner: Address::generate(&env),
        });
        assert_eq!(
            client.try_update_metadata(&admin, &name, &metadata),
            Err(Ok(RouterError::InvalidMetadata))
        );
    }

    #[test]
    fn test_get_metadata_nonexistent_route_returns_none() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "nonexistent");
        assert_eq!(client.get_metadata(&name), None);
    }

    #[test]
    fn test_remove_route_cleans_up_dangling_aliases() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let oracle_v1 = String::from_str(&env, "oracle-v1"); // Rust variable keeps old name for readability
        let addr = Address::generate(&env);

        // Register route and create alias
        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &oracle_v1);

        // Verify alias works initially
        assert_eq!(client.resolve(&oracle_v1), addr);

        // Remove the original route
        client.remove_route(&admin, &oracle);

        // Alias should now return RouteNotFound (not dangling)
        assert_eq!(
            client.try_resolve(&oracle_v1),
            Err(Ok(RouterError::RouteNotFound))
        );

        // Original route should also return RouteNotFound
        assert_eq!(
            client.try_resolve(&oracle),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_total_routed_increments_on_alias_resolution() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);

        assert_eq!(client.total_routed(), 0);
        client.resolve(&alias);
        assert_eq!(client.total_routed(), 1); // alias resolution increments counter
        client.resolve(&name);
        assert_eq!(client.total_routed(), 2);
    }

    #[test]
    fn test_update_metadata_nonexistent_route_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "ghost");
        let result = client.try_update_metadata(&admin, &name, &None);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_update_metadata_unauthorized_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let attacker = Address::generate(&env);
        let result = client.try_update_metadata(&attacker, &name, &None);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
    }

    #[test]
    fn test_get_alias_target_returns_canonical_name() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);
        assert_eq!(client.get_alias_target(&alias), Some(name));
    }

    #[test]
    fn test_get_alias_target_returns_none_for_non_alias() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "not_an_alias");
        assert_eq!(client.get_alias_target(&name), None);
    }

    // ΓöÇΓöÇ Issue #453: alias edge cases ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_alias_chain_resolves_to_original_address() {
        // alias_b ΓåÆ oracle (alias pointing to another alias is not supported;
        // add_alias only accepts existing *routes*, not aliases, as the target).
        // This test verifies that an alias of an alias is rejected with RouteNotFound
        // because the intermediate alias is not a registered route.
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias_a = String::from_str(&env, "oracle-a");
        let alias_b = String::from_str(&env, "oracle-b");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &alias_a);

        // alias_a is not a route, so aliasing it should fail
        let result = client.try_add_alias(&admin, &alias_a, &alias_b);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_dangling_alias_after_parent_route_removed() {
        // After remove_route, the alias is cleaned up and resolving it returns RouteNotFound.
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &alias);
        assert_eq!(client.resolve(&alias), addr);

        client.remove_route(&admin, &oracle);

        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        // The alias target lookup should also return None after cleanup
        assert_eq!(client.get_alias_target(&alias), None);
    }

    #[test]
    fn test_duplicate_alias_name_fails() {
        // Creating an alias with the same name as an existing alias returns RouteAlreadyExists.
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &alias);

        // Second add_alias with the same alias name must fail
        let result = client.try_add_alias(&admin, &oracle, &alias);
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    // ΓöÇΓöÇ Route scoring / path selection tests (#330) ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_set_and_get_route_score() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let score = RouteScore {
            liquidity_score: 80,
            fee_bps: 30,
            reliability_score: 90,
        };
        client.set_route_score(&admin, &name, &score);

        let retrieved = client.get_route_score(&name).unwrap();
        assert_eq!(retrieved.liquidity_score, 80);
        assert_eq!(retrieved.fee_bps, 30);
        assert_eq!(retrieved.reliability_score, 90);
    }

    #[test]
    fn test_scoring_weights_default_to_documented_values() {
        let (_env, _admin, client) = setup();
        assert_eq!(client.get_scoring_weights(), DEFAULT_SCORING_WEIGHTS);
    }

    #[test]
    fn test_scoring_weights_reject_invalid_values() {
        let (_env, admin, client) = setup();
        for weights in [
            ScoringWeights {
                liquidity_weight: 1,
                reliability_weight: 1,
                fee_divisor: 0,
            },
            ScoringWeights {
                liquidity_weight: -1,
                reliability_weight: 1,
                fee_divisor: 10,
            },
            ScoringWeights {
                liquidity_weight: 1,
                reliability_weight: -1,
                fee_divisor: 10,
            },
        ] {
            assert_eq!(
                client.try_set_scoring_weights(&admin, &weights),
                Err(Ok(RouterError::InvalidScoringWeights))
            );
        }
    }

    #[test]
    fn test_scoring_weights_change_cached_route_selection() {
        let (env, admin, client) = setup();
        let route_a = String::from_str(&env, "route-a");
        let route_b = String::from_str(&env, "route-b");
        let addr_a = Address::generate(&env);
        let addr_b = Address::generate(&env);
        client.register_route(&admin, &route_a, &addr_a, &None);
        client.register_route(&admin, &route_b, &addr_b, &None);
        client.set_route_score(
            &admin,
            &route_a,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 0,
            },
        );
        client.set_route_score(
            &admin,
            &route_b,
            &RouteScore {
                liquidity_score: 0,
                fee_bps: 0,
                reliability_score: 100,
            },
        );

        assert_eq!(client.get_scoring_weights(), DEFAULT_SCORING_WEIGHTS);
        assert_eq!(client.resolve(&route_a), addr_a);

        let custom_weights = ScoringWeights {
            liquidity_weight: 1,
            reliability_weight: 2,
            fee_divisor: 10,
        };
        client.set_scoring_weights(&admin, &custom_weights);

        assert_eq!(client.get_scoring_weights(), custom_weights);
        assert_eq!(client.resolve(&route_a), addr_b);
    }

    #[test]
    fn test_scoring_weights_reject_values_above_maximum() {
        let (env, admin, client) = setup();
        let too_large = ScoringWeights {
            liquidity_weight: MAX_SCORING_WEIGHT + 1,
            reliability_weight: 1,
            fee_divisor: 10,
        };
        assert_eq!(
            client.try_set_scoring_weights(&admin, &too_large),
            Err(Ok(RouterError::InvalidScoringWeights))
        );

        let too_large = ScoringWeights {
            liquidity_weight: 1,
            reliability_weight: MAX_SCORING_WEIGHT + 1,
            fee_divisor: 10,
        };
        assert_eq!(
            client.try_set_scoring_weights(&admin, &too_large),
            Err(Ok(RouterError::InvalidScoringWeights))
        );

        let at_max = ScoringWeights {
            liquidity_weight: MAX_SCORING_WEIGHT,
            reliability_weight: MAX_SCORING_WEIGHT,
            fee_divisor: 10,
        };
        client.set_scoring_weights(&admin, &at_max);
        assert_eq!(client.get_scoring_weights(), at_max);
        let _ = env;
    }

    #[test]
    fn test_set_route_score_nonexistent_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "ghost");
        let score = RouteScore {
            liquidity_score: 50,
            fee_bps: 10,
            reliability_score: 50,
        };
        let result = client.try_set_route_score(&admin, &name, &score);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_route_score_rejects_fee_above_maximum() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let score = RouteScore {
            liquidity_score: MAX_SCORE_VALUE,
            fee_bps: MAX_SCORE_VALUE + 1,
            reliability_score: MAX_SCORE_VALUE,
        };
        let result = client.try_set_route_score(&admin, &name, &score);
        assert_eq!(result, Err(Ok(RouterError::InvalidScore)));
        assert_eq!(client.get_route_score(&name), None);

        let batch = vec![
            &env,
            RouteScoreInput {
                name: name.clone(),
                score,
            },
        ];
        let result = client.try_set_route_scores_batch(&admin, &batch);
        assert_eq!(result, Err(Ok(RouterError::InvalidScore)));
        assert_eq!(client.get_route_score(&name), None);
    }

    #[test]
    fn test_set_route_scores_batch() {
        let (env, admin, client) = setup();

        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");

        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);

        let scores = vec![
            &env,
            RouteScoreInput {
                name: r1.clone(),
                score: RouteScore {
                    liquidity_score: 50,
                    fee_bps: 20,
                    reliability_score: 60,
                },
            },
            RouteScoreInput {
                name: r2.clone(),
                score: RouteScore {
                    liquidity_score: 90,
                    fee_bps: 10,
                    reliability_score: 95,
                },
            },
        ];

        client.set_route_scores_batch(&admin, &scores);

        let score1 = client.get_route_score(&r1).unwrap();
        let score2 = client.get_route_score(&r2).unwrap();

        assert_eq!(score1.liquidity_score, 50);
        assert_eq!(score2.liquidity_score, 90);
    }

    #[test]
    fn test_set_route_scores_batch_fails_if_route_missing() {
        let (env, admin, client) = setup();

        let existing = String::from_str(&env, "route-a");
        let missing = String::from_str(&env, "missing");

        let addr = Address::generate(&env);

        client.register_route(&admin, &existing, &addr, &None);

        let scores = vec![
            &env,
            RouteScoreInput {
                name: existing.clone(),
                score: RouteScore {
                    liquidity_score: 50,
                    fee_bps: 20,
                    reliability_score: 60,
                },
            },
            RouteScoreInput {
                name: missing.clone(),
                score: RouteScore {
                    liquidity_score: 90,
                    fee_bps: 10,
                    reliability_score: 95,
                },
            },
        ];

        let result = client.try_set_route_scores_batch(&admin, &scores);

        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));

        // Existing route should still have no score because the batch failed.
        assert_eq!(client.get_route_score(&existing), None);
    }

    #[test]
    fn test_get_best_route_selects_highest_score() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let r3 = String::from_str(&env, "route-c");
        let addr = Address::generate(&env);

        client.register_route(&admin, &r1, &addr, &None);
        client.register_route(&admin, &r2, &addr, &None);
        client.register_route(&admin, &r3, &addr, &None);

        // route_a: 50 + 70 - 30/10 = 117
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 30,
                reliability_score: 70,
            },
        );
        // route_b: 90 + 95 - 10/10 = 184  ΓåÉ best
        client.set_route_score(
            &admin,
            &r2,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 10,
                reliability_score: 95,
            },
        );
        // route_c: 60 + 60 - 50/10 = 115
        client.set_route_score(
            &admin,
            &r3,
            &RouteScore {
                liquidity_score: 60,
                fee_bps: 50,
                reliability_score: 60,
            },
        );

        let candidates = vec![&env, r1, r2.clone(), r3];
        let best = client.get_best_route(&candidates, &0, &None);
        assert_eq!(best, Some(r2));
    }

    #[test]
    fn test_cached_best_route_keeps_first_route_on_equal_scores() {
        let (env, admin, client) = setup();
        let first = String::from_str(&env, "route-first");
        let second = String::from_str(&env, "route-second");
        let first_address = Address::generate(&env);
        let second_address = Address::generate(&env);
        client.register_route(&admin, &first, &first_address, &None);
        client.register_route(&admin, &second, &second_address, &None);

        let score = RouteScore {
            liquidity_score: 80,
            fee_bps: 20,
            reliability_score: 80,
        };
        client.set_route_score(&admin, &first, &score);
        client.set_route_score(&admin, &second, &score);

        // Equal composite scores retain the first route encountered.
        assert_eq!(client.resolve_best(&None), first_address);
        assert_eq!(client.resolve_best(&None), first_address);
    }

    // ── Issue #1648: resolve(name) must be scoped to the requested name ──────

    #[test]
    fn test_resolve_uses_cached_best_route() {
        // Scoring a route must not change what `resolve` returns for other names.
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_address = Address::generate(&env);
        let dex_address = Address::generate(&env);
        client.register_route(&admin, &oracle, &oracle_address, &None);
        client.register_route(&admin, &dex, &dex_address, &None);

        // Give `dex` a much better score than `oracle`.
        client.set_route_score(
            &admin,
            &dex,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );
        client.set_route_score(
            &admin,
            &oracle,
            &RouteScore {
                liquidity_score: 10,
                fee_bps: 50,
                reliability_score: 10,
            },
        );

        // `resolve` returns the requested route regardless of scores.
        assert_eq!(client.resolve(&oracle), oracle_address);
        assert_eq!(client.resolve(&dex), dex_address);

        // Best-route selection is explicit and returns the highest score.
        assert_eq!(client.resolve_best(&None), dex_address);
    }

    #[test]
    fn test_resolve_nonexistent_name_returns_route_not_found_with_scores() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let missing = String::from_str(&env, "does-not-exist");
        let addr = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr, &None);
        client.set_route_score(
            &admin,
            &oracle,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );

        assert_eq!(
            client.try_resolve(&missing),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_resolve_paused_requested_route_returns_route_paused_with_scores() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_address = Address::generate(&env);
        let dex_address = Address::generate(&env);
        client.register_route(&admin, &oracle, &oracle_address, &None);
        client.register_route(&admin, &dex, &dex_address, &None);
        client.set_route_score(
            &admin,
            &dex,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );

        client.set_route_paused(&admin, &oracle, &true);

        assert_eq!(
            client.try_resolve(&oracle),
            Err(Ok(RouterError::RoutePaused))
        );
        // The unpaused route still resolves normally.
        assert_eq!(client.resolve(&dex), dex_address);
    }

    #[test]
    fn test_resolve_expired_requested_route_returns_route_expired_with_scores() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_address = Address::generate(&env);
        let dex_address = Address::generate(&env);
        client.register_route_with_ttl(&admin, &oracle, &oracle_address, &Some(1));
        client.register_route(&admin, &dex, &dex_address, &None);
        client.set_route_score(
            &admin,
            &dex,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );

        env.ledger().with_mut(|li| li.sequence_number += 2);

        assert_eq!(
            client.try_resolve(&oracle),
            Err(Ok(RouterError::RouteExpired))
        );
        assert_eq!(client.resolve(&dex), dex_address);
    }

    #[test]
    fn test_resolve_best_scoped_by_tag() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let vault = String::from_str(&env, "vault");
        let oracle_address = Address::generate(&env);
        let dex_address = Address::generate(&env);
        let vault_address = Address::generate(&env);
        let oracle_tag = String::from_str(&env, "oracle-group");
        let dex_tag = String::from_str(&env, "dex-group");

        let mut oracle_tags = Vec::new(&env);
        oracle_tags.push_back(oracle_tag.clone());
        client.register_route(
            &admin,
            &oracle,
            &oracle_address,
            &Some(RouteMetadata {
                description: String::from_str(&env, "oracle"),
                tags: oracle_tags,
                owner: admin.clone(),
            }),
        );
        let mut dex_tags = Vec::new(&env);
        dex_tags.push_back(dex_tag.clone());
        client.register_route(
            &admin,
            &dex,
            &dex_address,
            &Some(RouteMetadata {
                description: String::from_str(&env, "dex"),
                tags: dex_tags,
                owner: admin.clone(),
            }),
        );
        client.register_route(&admin, &vault, &vault_address, &None);

        // `dex` is globally best, `oracle` is best within its own group.
        client.set_route_score(
            &admin,
            &dex,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );
        client.set_route_score(
            &admin,
            &oracle,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 0,
                reliability_score: 50,
            },
        );

        assert_eq!(client.resolve_best(&None), dex_address);
        assert_eq!(client.resolve_best(&Some(oracle_tag)), oracle_address);
        assert_eq!(client.resolve_best(&Some(dex_tag)), dex_address);
    }

    #[test]
    fn test_resolve_best_returns_route_not_found_when_no_scored_route() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        client.register_route(&admin, &oracle, &Address::generate(&env), &None);

        assert_eq!(
            client.try_resolve_best(&None),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_get_best_route_skips_paused() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let addr = Address::generate(&env);

        client.register_route(&admin, &r1, &addr, &None);
        client.register_route(&admin, &r2, &addr, &None);

        // r1 has higher score but is paused
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );
        client.set_route_score(
            &admin,
            &r2,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 10,
                reliability_score: 50,
            },
        );
        client.set_route_paused(&admin, &r1, &true);

        let candidates = vec![&env, r1, r2.clone()];
        let best = client.get_best_route(&candidates, &0, &None);
        assert_eq!(best, Some(r2));
    }

    #[test]
    fn test_get_best_route_skips_expired() {
        let (env, admin, client) = setup();
        let expired = String::from_str(&env, "expired-route");
        let active = String::from_str(&env, "active-route");
        let addr = Address::generate(&env);

        client.register_route_with_ttl(&admin, &expired, &addr, &Some(1));
        client.register_route(&admin, &active, &addr, &None);
        client.set_route_score(
            &admin,
            &expired,
            &RouteScore {
                liquidity_score: 100,
                fee_bps: 0,
                reliability_score: 100,
            },
        );
        client.set_route_score(
            &admin,
            &active,
            &RouteScore {
                liquidity_score: 10,
                fee_bps: 0,
                reliability_score: 10,
            },
        );

        env.ledger().with_mut(|li| li.sequence_number += 2);

        let candidates = vec![&env, expired, active.clone()];
        assert_eq!(client.get_best_route(&candidates, &0, &None), Some(active));
    }

    #[test]
    fn test_get_best_route_returns_none_when_all_unscored() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let addr = Address::generate(&env);
        client.register_route(&admin, &r1, &addr, &None);
        // No score set
        let candidates = vec![&env, r1];
        let best = client.get_best_route(&candidates, &0, &None);
        assert_eq!(best, None);
    }

    #[test]
    fn test_get_best_route_fails_when_router_paused() {
        let (env, admin, client) = setup();
        client.set_paused(&admin, &true);
        let candidates = Vec::new(&env);
        let result = client.try_get_best_route(&candidates, &0, &None);
        assert_eq!(result, Err(Ok(RouterError::RouterPaused)));
    }

    #[test]
    fn test_get_best_route_fallback_when_below_min_score() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let fallback = String::from_str(&env, "fallback-route");
        let addr = Address::generate(&env);
        client.register_route(&admin, &r1, &addr, &None);
        // route_a: 50 + 50 - 10/10 = 99
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 10,
                reliability_score: 50,
            },
        );

        let candidates = vec![&env, r1];
        // min_score = 200 ΓÇö route_a (99) doesn't qualify ΓåÆ fallback returned
        let best = client.get_best_route(&candidates, &200, &Some(fallback.clone()));
        assert_eq!(best, Some(fallback));
    }

    #[test]
    fn test_get_best_route_no_fallback_returns_none_when_below_min_score() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let addr = Address::generate(&env);
        client.register_route(&admin, &r1, &addr, &None);
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 10,
                fee_bps: 0,
                reliability_score: 10,
            },
        );

        let candidates = vec![&env, r1];
        // min_score = 1000 ΓÇö no route qualifies, no fallback
        let best = client.get_best_route(&candidates, &1000, &None);
        assert_eq!(best, None);
    }

    // ΓöÇΓöÇ Issue #506: get_all_routes after remove and re-register ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_get_all_routes_count_decrements_after_remove() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let swap = String::from_str(&env, "swap");
        let addr = Address::generate(&env);

        // Register 3 routes
        client.register_route(&admin, &oracle, &addr, &None);
        client.register_route(&admin, &vault, &addr, &None);
        client.register_route(&admin, &swap, &addr, &None);
        assert_eq!(client.get_all_routes().len(), 3);

        // Remove one route
        client.remove_route(&admin, &vault);

        // Count should decrement by one
        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 2);
        assert!(routes.contains(&oracle));
        assert!(!routes.contains(&vault));
        assert!(routes.contains(&swap));
    }

    #[test]
    fn test_get_all_routes_includes_re_registered_route() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        // Register, remove, then re-register
        client.register_route(&admin, &oracle, &addr1, &None);
        assert_eq!(client.get_all_routes().len(), 1);

        client.remove_route(&admin, &oracle);
        assert_eq!(client.get_all_routes().len(), 0);

        client.register_route(&admin, &oracle, &addr2, &None);

        // Route should be back in the list
        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 1);
        assert!(routes.contains(&oracle));
    }

    #[test]
    fn test_get_all_routes_no_duplicates_after_multiple_operations() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let swap = String::from_str(&env, "swap");
        let addr = Address::generate(&env);

        // Register multiple routes
        client.register_route(&admin, &oracle, &addr, &None);
        client.register_route(&admin, &vault, &addr, &None);
        client.register_route(&admin, &swap, &addr, &None);

        // Remove and re-register some routes
        client.remove_route(&admin, &vault);
        client.register_route(&admin, &vault, &addr, &None);
        client.remove_route(&admin, &oracle);
        client.register_route(&admin, &oracle, &addr, &None);

        // Verify no duplicates
        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 3);

        // Count occurrences of each route name
        let mut oracle_count = 0;
        let mut vault_count = 0;
        let mut swap_count = 0;
        for route in routes.iter() {
            if route == oracle {
                oracle_count += 1;
            } else if route == vault {
                vault_count += 1;
            } else if route == swap {
                swap_count += 1;
            }
        }

        assert_eq!(oracle_count, 1, "oracle should appear exactly once");
        assert_eq!(vault_count, 1, "vault should appear exactly once");
        assert_eq!(swap_count, 1, "swap should appear exactly once");
    }

    // ΓöÇΓöÇ Issue #511: Route validation tests ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_validate_route_name_rejects_empty_string() {
        let (env, admin, client) = setup();
        let empty_name = String::from_str(&env, "");
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &empty_name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_validate_route_name_rejects_whitespace_only() {
        let (env, admin, client) = setup();
        let whitespace_name = String::from_str(&env, "   ");
        let addr = Address::generate(&env);
        let result = client.try_register_route(&admin, &whitespace_name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_validate_route_name_prevents_duplicate_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &name, &addr1, &None);
        let result = client.try_register_route(&admin, &name, &addr2, &None);
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    #[test]
    fn test_validate_route_name_prevents_alias_as_route() {
        let (env, admin, client) = setup();
        let route_name = String::from_str(&env, "oracle");
        let alias_name = String::from_str(&env, "oracle-v1");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        // Register route and create alias
        client.register_route(&admin, &route_name, &addr1, &None);
        client.add_alias(&admin, &route_name, &alias_name);

        // Try to register a route with the same name as the alias
        let result = client.try_register_route(&admin, &alias_name, &addr2, &None);
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    #[test]
    fn test_validate_route_name_prevents_route_as_alias() {
        let (env, admin, client) = setup();
        let route1 = String::from_str(&env, "oracle");
        let route2 = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        // Register two routes
        client.register_route(&admin, &route1, &addr1, &None);
        client.register_route(&admin, &route2, &addr2, &None);

        // Try to create an alias with the same name as an existing route
        let result = client.try_add_alias(&admin, &route1, &route2);
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    #[test]
    fn test_validate_route_name_alias_empty_string_fails() {
        let (env, admin, client) = setup();
        let route_name = String::from_str(&env, "oracle");
        let empty_alias = String::from_str(&env, "");
        let addr = Address::generate(&env);

        client.register_route(&admin, &route_name, &addr, &None);
        let result = client.try_add_alias(&admin, &route_name, &empty_alias);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    #[test]
    fn test_validate_route_name_alias_whitespace_fails() {
        let (env, admin, client) = setup();
        let route_name = String::from_str(&env, "oracle");
        let whitespace_alias = String::from_str(&env, "\t\n ");
        let addr = Address::generate(&env);

        client.register_route(&admin, &route_name, &addr, &None);
        let result = client.try_add_alias(&admin, &route_name, &whitespace_alias);
        assert_eq!(result, Err(Ok(RouterError::InvalidRouteName)));
    }

    // ΓöÇΓöÇ Issue #645: remove_route alias cleanup ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_remove_route_cleans_up_multiple_aliases() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let orcl = String::from_str(&env, "orcl");
        let price_feed = String::from_str(&env, "price-feed");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &orcl);
        client.add_alias(&admin, &oracle, &price_feed);

        assert_eq!(client.resolve(&orcl), addr);
        assert_eq!(client.resolve(&price_feed), addr);

        client.remove_route(&admin, &oracle);

        assert_eq!(client.get_alias_target(&orcl), None);
        assert_eq!(client.get_alias_target(&price_feed), None);
        assert_eq!(
            client.try_resolve(&orcl),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&price_feed),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_route_count() {
        let (env, admin, client) = setup();
        assert_eq!(client.route_count(), 0);

        let name1 = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        client.register_route(&admin, &name1, &addr1, &None);
        assert_eq!(client.route_count(), 1);

        let name2 = String::from_str(&env, "vault");
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &name2, &addr2, &None);
        assert_eq!(client.route_count(), 2);

        client.remove_route(&admin, &name1);
        assert_eq!(client.route_count(), 1);
    }

    #[test]
    fn test_route_count_reregister_does_not_double_count() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &name, &addr1, &None);
        assert_eq!(client.route_count(), 1);

        client.remove_route(&admin, &name);
        assert_eq!(client.route_count(), 0);

        client.register_route(&admin, &name, &addr2, &None);
        assert_eq!(client.route_count(), 1);
    }

    // ΓöÇΓöÇ batch_resolve tests ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_batch_resolve_all_succeed() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr1, &None);
        client.register_route(&admin, &vault, &addr2, &None);

        let names = vec![&env, oracle, vault];
        let results = client.batch_resolve(&names);

        assert_eq!(results.len(), 2);
        assert_eq!(results.get(0).unwrap(), BatchResolveResult::Ok(addr1));
        assert_eq!(results.get(1).unwrap(), BatchResolveResult::Ok(addr2));
    }

    #[test]
    fn test_batch_resolve_empty_input() {
        let (env, _admin, client) = setup();
        let names: Vec<String> = Vec::new(&env);
        let results = client.batch_resolve(&names);
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_batch_resolve_partial_failure() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let missing = String::from_str(&env, "missing");
        let addr = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr, &None);

        let names = vec![&env, oracle, missing];
        let results = client.batch_resolve(&names);

        assert_eq!(results.len(), 2);
        assert_eq!(results.get(0).unwrap(), BatchResolveResult::Ok(addr));
        assert_eq!(
            results.get(1).unwrap(),
            BatchResolveResult::Err(ResolveError::RouteNotFound)
        );
    }

    #[test]
    fn test_batch_resolve_router_paused_all_fail() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr, &None);
        client.set_paused(&admin, &true);

        let names = vec![&env, oracle];
        let results = client.batch_resolve(&names);

        assert_eq!(results.len(), 1);
        assert_eq!(
            results.get(0).unwrap(),
            BatchResolveResult::Err(ResolveError::RouterPaused)
        );
    }

    #[test]
    fn test_remove_route_preserves_unrelated_aliases() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_alias = String::from_str(&env, "oracle-v1");
        let dex_alias = String::from_str(&env, "dex-v1");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr1, &None);
        client.register_route(&admin, &dex, &addr2, &None);
        client.add_alias(&admin, &oracle, &oracle_alias);
        client.add_alias(&admin, &dex, &dex_alias);

        client.remove_route(&admin, &oracle);

        // dex alias must still resolve correctly
        assert_eq!(client.resolve(&dex_alias), addr2);
        assert_eq!(client.get_alias_target(&dex_alias), Some(dex.clone()));

        // oracle alias must be gone
        assert_eq!(client.get_alias_target(&oracle_alias), None);
    }

    #[test]
    fn test_remove_route_double_removal_returns_error() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.remove_route(&admin, &oracle);

        let result = client.try_remove_route(&admin, &oracle);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_reregister_after_remove_does_not_resurrect_aliases() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr1, &None);
        client.add_alias(&admin, &oracle, &alias);

        client.remove_route(&admin, &oracle);

        // Re-register with a new address
        client.register_route(&admin, &oracle, &addr2, &None);

        // Old alias must NOT be resurrected
        assert_eq!(client.get_alias_target(&alias), None);
        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        // Route itself resolves to new address
        assert_eq!(client.resolve(&oracle), addr2);
    }

    #[test]
    fn test_remove_route_alias_count_consistency() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias1 = String::from_str(&env, "oracle-v1");
        let alias2 = String::from_str(&env, "oracle-v2");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &alias1);
        client.add_alias(&admin, &oracle, &alias2);

        client.remove_route(&admin, &oracle);

        // Neither alias should have a target anymore
        assert!(client.get_alias_target(&alias1).is_none());
        assert!(client.get_alias_target(&alias2).is_none());
        // Route itself is gone
        assert!(client.get_route(&oracle).is_none());
    }

    #[test]
    fn test_batch_resolve_paused_route_returns_err() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr1, &None);
        client.register_route(&admin, &vault, &addr2, &None);
        client.set_route_paused(&admin, &oracle, &true);

        let names = vec![&env, oracle, vault];
        let results = client.batch_resolve(&names);

        assert_eq!(results.len(), 2);
        assert_eq!(
            results.get(0).unwrap(),
            BatchResolveResult::Err(ResolveError::RoutePaused)
        );
        assert_eq!(results.get(1).unwrap(), BatchResolveResult::Ok(addr2));
    }

    #[test]
    fn test_batch_resolve_preserves_order() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route1");
        let r2 = String::from_str(&env, "route2");
        let r3 = String::from_str(&env, "route3");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        let addr3 = Address::generate(&env);
        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);
        client.register_route(&admin, &r3, &addr3, &None);

        // Intentionally reverse order to verify output order matches input
        let names = vec![&env, r3, r1, r2];
        let results = client.batch_resolve(&names);

        assert_eq!(results.len(), 3);
        assert_eq!(results.get(0).unwrap(), BatchResolveResult::Ok(addr3));
        assert_eq!(results.get(1).unwrap(), BatchResolveResult::Ok(addr1));
        assert_eq!(results.get(2).unwrap(), BatchResolveResult::Ok(addr2));
    }

    #[test]
    fn test_batch_resolve_increments_total_routed() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &oracle, &addr1, &None);
        client.register_route(&admin, &vault, &addr2, &None);

        assert_eq!(client.total_routed(), 0);
        let names = vec![&env, oracle, vault];
        client.batch_resolve(&names);
        assert_eq!(client.total_routed(), 2);
    }

    #[test]
    fn test_batch_resolve_resolves_alias() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);

        let names = vec![&env, alias];
        let results = client.batch_resolve(&names);

        assert_eq!(results.len(), 1);
        assert_eq!(results.get(0).unwrap(), BatchResolveResult::Ok(addr));
    }

    /// Issue #628: ResolveError must include a NotInitialized variant so that
    /// batch_resolve can preserve the original error type from resolve() rather
    /// than collapsing all non-Paused errors into RouteNotFound.
    /// Verify the variant exists and is distinct from other variants.
    #[test]
    fn test_resolve_error_not_initialized_variant_exists_and_is_distinct() {
        let err = ResolveError::NotInitialized;
        assert!(matches!(err, ResolveError::NotInitialized));
        assert_ne!(err, ResolveError::RouteNotFound);
        assert_ne!(err, ResolveError::RouterPaused);
        assert_ne!(err, ResolveError::RoutePaused);
    }

    /// Issue #628: batch_resolve wraps NotInitialized from resolve() correctly
    /// ΓÇö the BatchResolveResult::Err variant can hold ResolveError::NotInitialized.
    #[test]
    fn test_batch_resolve_result_can_hold_not_initialized() {
        let result = BatchResolveResult::Err(ResolveError::NotInitialized);
        assert_eq!(
            result,
            BatchResolveResult::Err(ResolveError::NotInitialized)
        );
        assert_ne!(result, BatchResolveResult::Err(ResolveError::RouteNotFound));
    }

    #[test]
    fn test_register_routes_batch_all_succeed() {
        let (env, admin, client) = setup();
        let (a1, a2) = (Address::generate(&env), Address::generate(&env));
        let routes = vec![
            &env,
            RouteRegisterInput {
                name: String::from_str(&env, "oracle"),
                address: a1.clone(),
            },
            RouteRegisterInput {
                name: String::from_str(&env, "vault"),
                address: a2.clone(),
            },
        ];
        let result = client.register_routes_batch(&admin, &routes, &false);
        assert_eq!(result.successes.len(), 2);
        assert_eq!(result.failures.len(), 0);
        assert_eq!(client.resolve(&routes.get(0).unwrap().name), a1);
        assert_eq!(client.resolve(&routes.get(1).unwrap().name), a2);
    }

    #[test]
    fn test_register_routes_batch_empty_input() {
        let (env, admin, client) = setup();
        let routes: Vec<RouteRegisterInput> = Vec::new(&env);

        for fail_fast in [false, true] {
            let result = client.register_routes_batch(&admin, &routes, &fail_fast);
            assert!(result.successes.is_empty());
            assert!(result.failures.is_empty());
        }
        assert_eq!(client.route_count(), 0);
    }

    #[test]
    fn test_register_routes_batch_partial_errors() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let routes = vec![
            &env,
            RouteRegisterInput {
                name: name.clone(),
                address: Address::generate(&env),
            },
            RouteRegisterInput {
                name: String::from_str(&env, "vault"),
                address: Address::generate(&env),
            },
        ];
        let result = client.register_routes_batch(&admin, &routes, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.successes.get(0).unwrap().index, 1);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::AlreadyExists
        );
    }

    #[test]
    fn test_register_routes_batch_fail_fast_rejects_without_partial_commit() {
        let (env, admin, client) = setup();
        let existing = String::from_str(&env, "oracle");
        let new_route = String::from_str(&env, "vault");
        let addr = Address::generate(&env);
        client.register_route(&admin, &existing, &addr, &None);

        let routes = vec![
            &env,
            RouteRegisterInput {
                name: existing.clone(),
                address: Address::generate(&env),
            },
            RouteRegisterInput {
                name: new_route.clone(),
                address: Address::generate(&env),
            },
        ];

        let result = client.register_routes_batch(&admin, &routes, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 0);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::AlreadyExists
        );
        assert_eq!(
            client.try_resolve(&new_route),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    // ── Issue #1435: register_routes_batch fail_fast must pre-validate the
    //    zero-address and TooManyRoutes checks instead of letting them escape
    //    through `?` as a bare Err ───────────────────────────────────────────

    #[test]
    fn test_register_routes_batch_fail_fast_rejects_zero_address_without_err() {
        let (env, admin, client) = setup();
        let zero_addr = Address::from_string(&String::from_str(
            &env,
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
        ));

        let routes = vec![
            &env,
            RouteRegisterInput {
                name: String::from_str(&env, "oracle"),
                address: Address::generate(&env),
            },
            RouteRegisterInput {
                name: String::from_str(&env, "vault"),
                address: zero_addr,
            },
        ];

        let result = client.register_routes_batch(&admin, &routes, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "InvalidAddress"))
        );
        // Fail-fast must commit nothing, including the valid item before it.
        assert_eq!(client.route_count(), 0);
        assert_eq!(
            client.try_resolve(&String::from_str(&env, "oracle")),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_register_routes_batch_fail_fast_rejects_over_max_routes_without_err() {
        let (env, admin, client) = setup();
        client.set_max_routes(&admin, &2);
        client.register_route(
            &admin,
            &String::from_str(&env, "existing"),
            &Address::generate(&env),
            &None,
        );

        // Cap is 2, one route already registered — the batch below would
        // bring the total to 3, so the second item must fail with
        // TooManyRoutes instead of the whole call aborting with Err.
        let routes = vec![
            &env,
            RouteRegisterInput {
                name: String::from_str(&env, "oracle"),
                address: Address::generate(&env),
            },
            RouteRegisterInput {
                name: String::from_str(&env, "vault"),
                address: Address::generate(&env),
            },
        ];

        let result = client.register_routes_batch(&admin, &routes, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "TooManyRoutes"))
        );
        // Fail-fast must commit nothing from this batch.
        assert_eq!(client.route_count(), 1);
        assert_eq!(
            client.try_resolve(&String::from_str(&env, "oracle")),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_remove_routes_batch_partial_errors() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let names = vec![&env, name.clone(), String::from_str(&env, "missing")];
        let result = client.remove_routes_batch(&admin, &names, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "RouteNotFound"))
        );
        let resolve_result = client.try_resolve(&name);
        assert_eq!(resolve_result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_remove_routes_batch_empty_input() {
        let (env, admin, client) = setup();
        let names: Vec<String> = Vec::new(&env);

        for fail_fast in [false, true] {
            let result = client.remove_routes_batch(&admin, &names, &fail_fast);
            assert!(result.successes.is_empty());
            assert!(result.failures.is_empty());
        }
        assert_eq!(client.route_count(), 0);
    }

    #[test]
    fn test_set_route_scores_batch_empty_input() {
        let (env, admin, client) = setup();
        let scores: Vec<RouteScoreInput> = Vec::new(&env);

        client.set_route_scores_batch(&admin, &scores);
        assert_eq!(client.route_count(), 0);
    }

    #[test]
    fn test_remove_routes_batch_fail_fast_missing_route_reports_route_not_found() {
        // Regression test for issue #1050: the fail_fast prevalidation loop in
        // remove_routes_batch used to record `AlreadyExists` for a route name
        // that does NOT exist, instead of `Custom("RouteNotFound")` (the value
        // the non-fail_fast path already produces via remove_route_internal).
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let names = vec![&env, name.clone(), String::from_str(&env, "missing")];
        let result = client.remove_routes_batch(&admin, &names, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "RouteNotFound"))
        );
        // fail_fast must not have removed the route it validated before hitting
        // the missing one.
        let resolve_result = client.try_resolve(&name);
        assert!(resolve_result.is_ok());
    }

    /// Issue #1437: fail_fast pre-validation must also reject a route that
    /// has dependents, returning Ok(BatchResult) with an indexed RouteInUse
    /// failure instead of aborting the call with Err(RouteInUse) once the
    /// removal loop's `?` reaches `remove_route_internal`.
    #[test]
    fn test_remove_routes_batch_fail_fast_route_in_use_reports_batch_result() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let oracle_addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &oracle_addr, &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);

        let names = vec![&env, oracle.clone()];
        let result = client.remove_routes_batch(&admin, &names, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        let failure = result.failures.get(0).unwrap();
        assert_eq!(failure.index, 0);
        assert_eq!(
            failure.error,
            BatchItemError::Custom(String::from_str(&env, "RouteInUse"))
        );
        // Nothing was removed.
        assert_eq!(client.resolve(&oracle), oracle_addr);
    }

    /// Issue #1437: fail_fast pre-validation must also reject a name listed
    /// twice in the same batch, failing at the second occurrence's index
    /// with RouteNotFound (the first occurrence would remove it), returning
    /// Ok(BatchResult) instead of aborting with Err.
    #[test]
    fn test_remove_routes_batch_fail_fast_duplicate_name_reports_batch_result() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let names = vec![&env, name.clone(), name.clone()];
        let result = client.remove_routes_batch(&admin, &names, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        let failure = result.failures.get(0).unwrap();
        assert_eq!(failure.index, 1);
        assert_eq!(
            failure.error,
            BatchItemError::Custom(String::from_str(&env, "RouteNotFound"))
        );
        // Nothing was removed.
        assert_eq!(client.resolve(&name), addr);
    }

    // ΓöÇΓöÇ Issue #582: cached best-route selection & pagination ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_resolve_uses_cached_best_route() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);

        // r2 scores higher than r1
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 30,
                reliability_score: 50,
            },
        );
        client.set_route_score(
            &admin,
            &r2,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 10,
                reliability_score: 90,
            },
        );

        // Resolving any route name returns the globally best scored route.
        assert_eq!(client.resolve(&r1), addr2);
        assert_eq!(client.resolve(&r2), addr2);
    }

    #[test]
    fn test_cached_best_route_updates_when_best_paused() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 30,
                reliability_score: 50,
            },
        );
        client.set_route_score(
            &admin,
            &r2,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 10,
                reliability_score: 90,
            },
        );

        // Initially r2 is best.
        assert_eq!(client.resolve(&r1), addr2);

        // Pausing the best route promotes r1 in the cache.
        client.set_route_paused(&admin, &r2, &true);
        assert_eq!(client.resolve(&r1), addr1);
    }

    #[test]
    fn test_cached_best_route_is_removed_when_no_eligible_route_remains() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "route-only");
        let address = Address::generate(&env);
        client.register_route(&admin, &route, &address, &None);
        client.set_route_score(
            &admin,
            &route,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 20,
                reliability_score: 80,
            },
        );

        let cache_present = env.as_contract(&client.address, || {
            env.storage().instance().has(&DataKey::BestRoute)
        });
        assert!(cache_present);

        client.set_route_paused(&admin, &route, &true);

        let cache_present = env.as_contract(&client.address, || {
            env.storage().instance().has(&DataKey::BestRoute)
        });
        assert!(!cache_present);
    }

    #[test]
    fn test_cached_best_route_updates_on_remove() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);
        client.set_route_score(
            &admin,
            &r1,
            &RouteScore {
                liquidity_score: 50,
                fee_bps: 30,
                reliability_score: 50,
            },
        );
        client.set_route_score(
            &admin,
            &r2,
            &RouteScore {
                liquidity_score: 90,
                fee_bps: 10,
                reliability_score: 90,
            },
        );

        assert_eq!(client.resolve(&r1), addr2);

        // Removing the best route falls back to the next-best.
        client.remove_route(&admin, &r2);
        assert_eq!(client.resolve(&r1), addr1);
    }

    #[test]
    fn test_resolve_without_scores_uses_requested_route() {
        let (env, admin, client) = setup();
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &r1, &addr1, &None);
        client.register_route(&admin, &r2, &addr2, &None);

        // No scores set: each name resolves to its own address.
        assert_eq!(client.resolve(&r1), addr1);
        assert_eq!(client.resolve(&r2), addr2);
    }

    #[test]
    fn test_get_routes_paginated_basic() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let r3 = String::from_str(&env, "route-c");
        client.register_route(&admin, &r1, &addr, &None);
        client.register_route(&admin, &r2, &addr, &None);
        client.register_route(&admin, &r3, &addr, &None);

        // First page of two.
        let page = client.get_routes_paginated(&0, &2);
        assert_eq!(page.len(), 2);
        assert_eq!(page.get(0).unwrap(), r1);
        assert_eq!(page.get(1).unwrap(), r2);

        // Second page returns the remaining one.
        let page = client.get_routes_paginated(&2, &2);
        assert_eq!(page.len(), 1);
        assert_eq!(page.get(0).unwrap(), r3);
    }

    #[test]
    fn test_get_routes_paginated_edge_cases() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let r1 = String::from_str(&env, "route-a");
        client.register_route(&admin, &r1, &addr, &None);

        // start past the end -> empty
        assert_eq!(client.get_routes_paginated(&5, &10).len(), 0);
        // zero limit -> empty
        assert_eq!(client.get_routes_paginated(&0, &0).len(), 0);
        // limit larger than remaining -> clamped
        assert_eq!(client.get_routes_paginated(&0, &100).len(), 1);
    }

    #[test]
    fn test_get_routes_by_tag_returns_matching_routes() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let dex = String::from_str(&env, "dex");
        let lending = String::from_str(&env, "lending");
        let stable = String::from_str(&env, "stable");
        let route_a = String::from_str(&env, "swap-a");
        let route_b = String::from_str(&env, "swap-b");
        let route_c = String::from_str(&env, "loan-a");

        client.register_route(
            &admin,
            &route_a,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Swap route A"),
                tags: vec![&env, dex.clone(), stable],
                owner: admin.clone(),
            }),
        );
        client.register_route(
            &admin,
            &route_b,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Swap route B"),
                tags: vec![&env, dex.clone()],
                owner: admin.clone(),
            }),
        );
        client.register_route(
            &admin,
            &route_c,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Lending route"),
                tags: vec![&env, lending.clone()],
                owner: admin.clone(),
            }),
        );

        let dex_routes = client.get_routes_by_tag(&dex);
        assert_eq!(dex_routes.len(), 2);
        assert_eq!(dex_routes.get(0).unwrap(), route_a);
        assert_eq!(dex_routes.get(1).unwrap(), route_b);

        let lending_routes = client.get_routes_by_tag(&lending);
        assert_eq!(lending_routes.len(), 1);
        assert_eq!(lending_routes.get(0).unwrap(), route_c);
    }

    #[test]
    fn test_add_route_tag_updates_metadata_and_is_idempotent() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let tag = String::from_str(&env, "stable");
        let addr = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);
        client.add_route_tag(&admin, &name, &tag);
        client.add_route_tag(&admin, &name, &tag);

        let metadata = client.get_metadata(&name).unwrap();
        assert_eq!(metadata.tags.len(), 1);
        assert_eq!(metadata.tags.get(0).unwrap(), tag);

        let routes = client.get_routes_by_tag(&tag);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes.get(0).unwrap(), name);
    }

    #[test]
    fn test_remove_route_tag_updates_lookup() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let stable = String::from_str(&env, "stable");
        let addr = Address::generate(&env);

        client.register_route(
            &admin,
            &name,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Oracle route"),
                tags: vec![&env, dex.clone(), stable.clone()],
                owner: admin.clone(),
            }),
        );

        client.remove_route_tag(&admin, &name, &dex);

        assert_eq!(client.get_routes_by_tag(&dex).len(), 0);

        let stable_routes = client.get_routes_by_tag(&stable);
        assert_eq!(stable_routes.len(), 1);
        assert_eq!(stable_routes.get(0).unwrap(), name);
    }

    #[test]
    fn test_get_all_tags_returns_unique_tags() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let dex = String::from_str(&env, "dex");
        let stable = String::from_str(&env, "stable");
        let beta = String::from_str(&env, "beta");
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");

        client.register_route(
            &admin,
            &r1,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Route A"),
                tags: vec![&env, dex.clone(), stable.clone()],
                owner: admin.clone(),
            }),
        );
        client.register_route(
            &admin,
            &r2,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Route B"),
                tags: vec![&env, dex.clone(), beta.clone()],
                owner: admin.clone(),
            }),
        );

        let tags = client.get_all_tags();
        assert_eq!(tags.len(), 3);
        assert!(tags.contains(&dex));
        assert!(tags.contains(&stable));
        assert!(tags.contains(&beta));
    }

    #[test]
    fn test_get_all_tags_excludes_expired_routes() {
        // Issue #1297: get_all_tags iterated raw route names instead of
        // filtering expired routes like get_all_routes does, so a tag that
        // exists only on an expired route was still reported as in use.
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let shared = String::from_str(&env, "shared-tag");
        let expired_only = String::from_str(&env, "expired-only-tag");
        let live_only = String::from_str(&env, "live-only-tag");
        let temp = String::from_str(&env, "temp-route");
        let permanent = String::from_str(&env, "permanent-route");

        client.register_route(
            &admin,
            &temp,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Temp route"),
                tags: vec![&env, shared.clone(), expired_only.clone()],
                owner: admin.clone(),
            }),
        );
        client.register_route(
            &admin,
            &permanent,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Permanent route"),
                tags: vec![&env, shared.clone(), live_only.clone()],
                owner: admin.clone(),
            }),
        );
        client.extend_route_ttl(&admin, &temp, &5);

        // Both routes still live: all three tags present.
        let tags = client.get_all_tags();
        assert_eq!(tags.len(), 3);

        env.ledger().with_mut(|li| li.sequence_number += 6);

        // temp-route is now expired: expired_only must disappear, but shared
        // (also on the still-live permanent route) and live_only must remain.
        let tags = client.get_all_tags();
        assert_eq!(tags.len(), 2);
        assert!(tags.contains(&shared));
        assert!(tags.contains(&live_only));
        assert!(!tags.contains(&expired_only));
    }

    // ΓöÇΓöÇ Issue #632: get_all_tags O(n┬▓) deduplication ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_get_all_tags_deduplicates_efficiently() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let common = String::from_str(&env, "common-tag");
        let unique1 = String::from_str(&env, "unique1");
        let unique2 = String::from_str(&env, "unique2");
        let r1 = String::from_str(&env, "route-a");
        let r2 = String::from_str(&env, "route-b");
        let r3 = String::from_str(&env, "route-c");

        // All routes share "common-tag" but have unique tags too
        client.register_route(
            &admin,
            &r1,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Route A"),
                tags: vec![&env, common.clone(), unique1.clone()],
                owner: admin.clone(),
            }),
        );
        client.register_route(
            &admin,
            &r2,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Route B"),
                tags: vec![&env, common.clone()],
                owner: admin.clone(),
            }),
        );
        client.register_route(
            &admin,
            &r3,
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Route C"),
                tags: vec![&env, common.clone(), unique2.clone()],
                owner: admin.clone(),
            }),
        );

        let tags = client.get_all_tags();
        // Should have: common (shared), unique1, unique2
        assert_eq!(tags.len(), 3);

        // Count occurrences of "common" ΓÇö should be exactly 1
        let mut common_count = 0;
        for tag in tags.iter() {
            if tag == common {
                common_count += 1;
            }
        }
        assert_eq!(common_count, 1, "common_tag should appear exactly once");
    }

    // ΓöÇΓöÇ Issue #631: get_routes_by_tag O(n┬▓) complexity ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_get_routes_by_tag_with_many_routes() {
        // Test that get_routes_by_tag correctly returns matching routes
        // when many routes and tags exist in the system.
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let tag_defi = String::from_str(&env, "defi");
        let tag_stable = String::from_str(&env, "stable");

        // Register many routes with overlapping tags
        for i in 0u32..5 {
            let route_name = String::from_str(&env, &format!("route-{}", i));
            let mut tags = vec![&env, tag_defi.clone()];
            if i % 2 == 0 {
                tags.push_back(tag_stable.clone());
            }
            client.register_route(
                &admin,
                &route_name,
                &addr,
                &Some(RouteMetadata {
                    description: String::from_str(&env, "Test route"),
                    tags,
                    owner: admin.clone(),
                }),
            );
        }

        // All 5 routes have "defi" tag
        let defi_routes = client.get_routes_by_tag(&tag_defi);
        assert_eq!(defi_routes.len(), 5);

        // Only even-indexed routes (0, 2, 4) have "stable" tag
        let stable_routes = client.get_routes_by_tag(&tag_stable);
        assert_eq!(stable_routes.len(), 3);
    }

    #[test]
    fn test_get_routes_by_tag_empty_tag_returns_no_routes() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let existing_tag = String::from_str(&env, "existing");
        let missing_tag = String::from_str(&env, "missing");

        client.register_route(
            &admin,
            &String::from_str(&env, "route-a"),
            &addr,
            &Some(RouteMetadata {
                description: String::from_str(&env, "Test"),
                tags: vec![&env, existing_tag],
                owner: admin.clone(),
            }),
        );

        let missing_routes = client.get_routes_by_tag(&missing_tag);
        assert_eq!(missing_routes.len(), 0);
    }

    #[test]
    fn test_route_tag_writes_require_admin_and_existing_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let missing = String::from_str(&env, "missing");
        let tag = String::from_str(&env, "dex");
        let addr = Address::generate(&env);
        let attacker = Address::generate(&env);

        client.register_route(&admin, &name, &addr, &None);

        assert_eq!(
            client.try_add_route_tag(&attacker, &name, &tag),
            Err(Ok(RouterError::Unauthorized))
        );
        assert_eq!(
            client.try_add_route_tag(&admin, &missing, &tag),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_remove_route_tag(&admin, &missing, &tag),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    // ΓöÇΓöÇ TTL / expiry tests ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    #[test]
    fn test_register_route_with_ttl_and_resolve_before_expiry() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        client.register_route_with_ttl(&admin, &name, &addr, &Some(100));
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_register_route_with_ttl_none_is_permanent() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "permanent-route");
        let addr = Address::generate(&env);
        client.register_route_with_ttl(&admin, &name, &addr, &None);
        assert_eq!(client.get_route_expiry(&name), None);

        env.ledger().with_mut(|li| li.sequence_number += 100);
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_register_route_with_ttl_rejects_zero() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "zero-ttl-route");
        let addr = Address::generate(&env);

        let result = client.try_register_route_with_ttl(&admin, &name, &addr, &Some(0));
        assert_eq!(result, Err(Ok(RouterError::InvalidTtlExtension)));
        assert_eq!(
            client.try_resolve(&name),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_register_route_with_ttl_unauthorized() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let result = client.try_register_route_with_ttl(&attacker, &name, &addr, &Some(10));
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
    }

    /// Regression test for issue #913: get_metadata must return None when
    /// a route exists but was registered without metadata (&None).
    #[test]
    fn test_get_metadata_route_exists_without_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        // Register a route without metadata
        client.register_route(&admin, &name, &addr, &None);

        // The route exists but has no metadata → should return None
        let metadata = client.get_metadata(&name);
        assert_eq!(metadata, None);
    }

    #[test]
    fn test_register_route_with_ttl_duplicate_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        let result = client.try_register_route_with_ttl(&admin, &name, &addr, &Some(10));
        assert_eq!(result, Err(Ok(RouterError::RouteAlreadyExists)));
    }

    #[test]
    fn test_get_route_expiry_returns_expected_values() {
        let (env, admin, client) = setup();
        let ttl_name = String::from_str(&env, "ttl-route");
        let permanent_name = String::from_str(&env, "permanent-route");
        let missing_name = String::from_str(&env, "missing-route");
        let addr = Address::generate(&env);

        let start = env.ledger().sequence();
        client.register_route_with_ttl(&admin, &ttl_name, &addr, &Some(50));
        client.register_route_with_ttl(&admin, &permanent_name, &addr, &None);

        assert_eq!(client.get_route_expiry(&ttl_name), Some(start + 50));
        assert_eq!(client.get_route_expiry(&permanent_name), None);
        assert_eq!(client.get_route_expiry(&missing_name), None);
    }

    #[test]
    fn test_resolve_fails_after_ttl_expires() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        env.ledger().with_mut(|li| li.sequence_number += 11);

        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouteExpired)));
    }

    #[test]
    fn test_resolve_succeeds_at_exact_expiry_ledger_then_fails_after() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        let start = env.ledger().sequence();
        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        // At exactly the expiry ledger, the route is still valid: expiry is
        // only crossed once the current ledger *exceeds* it.
        env.ledger().with_mut(|li| li.sequence_number = start + 10);
        assert_eq!(client.resolve(&name), addr);

        env.ledger().with_mut(|li| li.sequence_number = start + 11);
        assert_eq!(
            client.try_resolve(&name),
            Err(Ok(RouterError::RouteExpired))
        );
    }

    #[test]
    fn test_resolve_expired_route_emits_no_event() {
        // `resolve` on an expired route returns `Err(RouteExpired)`. The
        // host discards all events published during a failing invocation,
        // so `route_resolve_expired` would never be observable by indexers
        // or `getEvents` even if published here. `resolve` must therefore
        // not publish it; `try_resolve`'s `Err` result is what is actually
        // observable.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        client.register_route_with_ttl(&admin, &name, &addr, &Some(1));

        env.ledger().with_mut(|li| li.sequence_number += 2);

        let events_before = env.events().all().len();

        let result = client.try_resolve(&name);
        assert_eq!(result, Err(Ok(RouterError::RouteExpired)));

        assert_eq!(env.events().all().len(), events_before);
    }

    #[test]
    fn test_extend_route_ttl_before_expiry() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        let start = env.ledger().sequence();
        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        client.extend_route_ttl(&admin, &name, &20);
        assert_eq!(client.get_route_expiry(&name), Some(start + 30));

        // Would have expired under the original TTL, but the extension covers it.
        env.ledger().with_mut(|li| li.sequence_number = start + 25);
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_extend_route_ttl_after_expiry_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        let start = env.ledger().sequence();
        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        env.ledger().with_mut(|li| li.sequence_number = start + 11);

        let result = client.try_extend_route_ttl(&admin, &name, &20);
        assert_eq!(result, Err(Ok(RouterError::RouteExpired)));
    }

    #[test]
    fn test_extend_route_ttl_on_permanent_route_sets_new_ttl() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        assert_eq!(client.get_route_expiry(&name), None);

        let now = env.ledger().sequence();
        client.extend_route_ttl(&admin, &name, &15);
        assert_eq!(client.get_route_expiry(&name), Some(now + 15));
    }

    #[test]
    fn test_extend_route_ttl_route_not_found() {
        let (env, admin, client) = setup();
        let missing = String::from_str(&env, "missing");
        let result = client.try_extend_route_ttl(&admin, &missing, &10);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    #[test]
    fn test_extend_route_ttl_unauthorized() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let attacker = Address::generate(&env);
        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        let result = client.try_extend_route_ttl(&attacker, &name, &5);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
    }

    #[test]
    fn test_route_ttl_set_event_emitted() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);

        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        let found = env.events().all().iter().any(|e| {
            e.1.get(0)
                .map(|v| {
                    let s: Symbol = v.into_val(&env);
                    s == Symbol::new(&env, "route_ttl_set")
                })
                .unwrap_or(false)
        });
        assert!(found);
    }

    #[test]
    fn test_route_ttl_extended_event_emitted() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "temp-route");
        let addr = Address::generate(&env);
        client.register_route_with_ttl(&admin, &name, &addr, &Some(10));

        let events_before = env.events().all().len();
        client.extend_route_ttl(&admin, &name, &5);
        let events_after = env.events().all().len();
        assert_eq!(events_after, events_before + 1);

        let event = env.events().all().last().unwrap().clone();
        assert_eq!(
            event.1,
            vec![&env, Symbol::new(&env, "route_ttl_extended").into_val(&env)]
        );
    }

    #[test]
    fn test_get_all_routes_excludes_expired() {
        let (env, admin, client) = setup();
        let temp = String::from_str(&env, "temp-route");
        let permanent = String::from_str(&env, "permanent-route");
        let addr = Address::generate(&env);

        client.register_route_with_ttl(&admin, &temp, &addr, &Some(5));
        client.register_route(&admin, &permanent, &addr, &None);

        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 2);

        env.ledger().with_mut(|li| li.sequence_number += 6);

        let routes = client.get_all_routes();
        assert_eq!(routes.len(), 1);
        assert!(routes.contains(&permanent));
        assert!(!routes.contains(&temp));
    }

    #[test]
    fn test_resolve_falls_back_when_cached_best_route_expires() {
        let (env, admin, client) = setup();
        let scored = String::from_str(&env, "scored-route");
        let other = String::from_str(&env, "other-route");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register_route_with_ttl(&admin, &scored, &addr1, &Some(5));
        client.register_route(&admin, &other, &addr2, &None);

        client.set_route_score(
            &admin,
            &scored,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 10,
                reliability_score: 90,
            },
        );

        // The scored route is cached as best and wins resolution regardless of
        // the requested name, per the existing score-based selection behavior.
        assert_eq!(client.resolve(&other), addr1);

        // Once it expires, the stale cache must not poison resolution for
        // unrelated routes: this call should fall back to the requested route.
        env.ledger().with_mut(|li| li.sequence_number += 6);
        assert_eq!(client.resolve(&other), addr2);
    }

    // ΓöÇΓöÇ Issue #590: concurrent alias and route removal interactions ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    /// Remove a route that has multiple aliases: verifies that all aliases are
    /// cleaned up atomically and that resolving any of them returns RouteNotFound.
    /// Also verifies that `get_alias_target` returns None for all removed aliases.
    #[test]
    fn test_remove_route_with_multiple_aliases_cleans_all() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias_a = String::from_str(&env, "oracle-v1");
        let alias_b = String::from_str(&env, "price-feed");
        let alias_c = String::from_str(&env, "oracle-latest");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &alias_a);
        client.add_alias(&admin, &oracle, &alias_b);
        client.add_alias(&admin, &oracle, &alias_c);

        // All three aliases resolve before removal
        assert_eq!(client.resolve(&alias_a), addr);
        assert_eq!(client.resolve(&alias_b), addr);
        assert_eq!(client.resolve(&alias_c), addr);

        // Remove the underlying route
        client.remove_route(&admin, &oracle);

        // All aliases must be cleaned up ΓÇö no dangling state
        assert_eq!(
            client.try_resolve(&alias_a),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&alias_b),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&alias_c),
            Err(Ok(RouterError::RouteNotFound))
        );
        // get_alias_target must also reflect the cleanup
        assert_eq!(client.get_alias_target(&alias_a), None);
        assert_eq!(client.get_alias_target(&alias_b), None);
        assert_eq!(client.get_alias_target(&alias_c), None);
    }

    /// Remove the alias first, then remove the route. Verifies there is no
    /// dangling state: the alias is gone before route removal, so
    /// remove_aliases_for_route finds nothing extra to clean up, and both
    /// the alias and the route are fully absent afterwards.
    #[test]
    fn test_remove_alias_then_remove_route_no_dangling_state() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.add_alias(&admin, &oracle, &alias);

        // Verify both work initially
        assert_eq!(client.resolve(&oracle), addr);
        assert_eq!(client.resolve(&alias), addr);

        // Remove the alias first
        client.remove_alias(&admin, &alias);
        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(client.get_alias_target(&alias), None);

        // Route still resolves after alias removal
        assert_eq!(client.resolve(&oracle), addr);

        // Now remove the route ΓÇö should succeed cleanly with no dangling alias
        client.remove_route(&admin, &oracle);
        assert_eq!(
            client.try_resolve(&oracle),
            Err(Ok(RouterError::RouteNotFound))
        );

        // Alias was already gone; adding it again must fail because the target
        // route no longer exists
        assert_eq!(
            client.try_add_alias(&admin, &oracle, &alias),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    /// Re-register a route under the same name after removal. Old aliases that
    /// were created before the removal must NOT auto-reconnect to the new route
    /// instance; they were deleted as part of remove_route and stay gone.
    #[test]
    fn test_reregister_route_after_removal_old_aliases_do_not_reconnect() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-legacy");
        let addr_v1 = Address::generate(&env);
        let addr_v2 = Address::generate(&env);

        // Register route v1 and create an alias for it
        client.register_route(&admin, &oracle, &addr_v1, &None);
        client.add_alias(&admin, &oracle, &alias);
        assert_eq!(client.resolve(&alias), addr_v1);

        // Remove the route (which also removes the alias)
        client.remove_route(&admin, &oracle);

        // Re-register under the same name with a new address
        client.register_route(&admin, &oracle, &addr_v2, &None);
        assert_eq!(client.resolve(&oracle), addr_v2);

        // The old alias must NOT have been automatically re-attached to the new
        // route; it was deleted and must remain gone
        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(client.get_alias_target(&alias), None);

        // The alias name is now free to be re-created pointing to the new route
        client.add_alias(&admin, &oracle, &alias);
        assert_eq!(client.resolve(&alias), addr_v2);
    }

    /// "Rename" a route by removing it (and its aliases) and re-registering
    /// under a new name. Aliases pointed to the old name must be gone; the new
    /// name has no aliases until they are explicitly re-created.
    #[test]
    fn test_rename_route_via_remove_and_register_aliases_follow_name() {
        let (env, admin, client) = setup();
        let old_name = String::from_str(&env, "oracle-old");
        let new_name = String::from_str(&env, "oracle-new");
        let alias = String::from_str(&env, "oracle-alias");
        let addr = Address::generate(&env);

        // Register the original route and create an alias
        client.register_route(&admin, &old_name, &addr, &None);
        client.add_alias(&admin, &old_name, &alias);
        assert_eq!(client.resolve(&alias), addr);

        // Simulate a rename: remove the old route, register under new name
        client.remove_route(&admin, &old_name);
        client.register_route(&admin, &new_name, &addr, &None);

        // Old alias was removed with the old route; it must not resolve
        assert_eq!(
            client.try_resolve(&alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        // Old name is also gone
        assert_eq!(
            client.try_resolve(&old_name),
            Err(Ok(RouterError::RouteNotFound))
        );

        // New name resolves correctly
        assert_eq!(client.resolve(&new_name), addr);

        // Can now create the alias pointing to the new name
        client.add_alias(&admin, &new_name, &alias);
        assert_eq!(client.resolve(&alias), addr);
    }

    /// Batch-remove multiple routes that each have aliases. Verifies that alias
    /// cleanup happens for every route in the batch, leaving no dangling aliases.
    #[test]
    fn test_batch_remove_routes_with_aliases_cleans_all_aliases() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let vault = String::from_str(&env, "vault");
        let dex = String::from_str(&env, "dex");
        let oracle_alias = String::from_str(&env, "price-feed");
        let vault_alias = String::from_str(&env, "savings");
        let dex_alias = String::from_str(&env, "swap");
        let addr = Address::generate(&env);

        // Register three routes, each with one alias
        client.register_route(&admin, &oracle, &addr, &None);
        client.register_route(&admin, &vault, &addr, &None);
        client.register_route(&admin, &dex, &addr, &None);
        client.add_alias(&admin, &oracle, &oracle_alias);
        client.add_alias(&admin, &vault, &vault_alias);
        client.add_alias(&admin, &dex, &dex_alias);

        // Confirm all aliases resolve before batch removal
        assert_eq!(client.resolve(&oracle_alias), addr);
        assert_eq!(client.resolve(&vault_alias), addr);
        assert_eq!(client.resolve(&dex_alias), addr);

        // Batch-remove all three routes (fail_fast = false)
        let names = vec![&env, oracle.clone(), vault.clone(), dex.clone()];
        let result = client.remove_routes_batch(&admin, &names, &false);

        // All three should succeed
        assert_eq!(result.successes.len(), 3);
        assert_eq!(result.failures.len(), 0);

        // All routes must be gone
        assert_eq!(
            client.try_resolve(&oracle),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&vault),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&dex),
            Err(Ok(RouterError::RouteNotFound))
        );

        // All aliases must also be cleaned up ΓÇö no dangling state
        assert_eq!(
            client.try_resolve(&oracle_alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&vault_alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(
            client.try_resolve(&dex_alias),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(client.get_alias_target(&oracle_alias), None);
        assert_eq!(client.get_alias_target(&vault_alias), None);
        assert_eq!(client.get_alias_target(&dex_alias), None);
    }

    /// Batch-remove in fail_fast mode stops at the first pre-validation error.
    /// Routes that pass pre-validation but come after a failed route are NOT
    /// removed. Their aliases must remain intact.
    #[test]
    fn test_batch_remove_fail_fast_aborts_on_error_aliases_remain_for_unprocessed() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let ghost = String::from_str(&env, "ghost"); // does not exist
        let vault = String::from_str(&env, "vault");
        let oracle_alias = String::from_str(&env, "price-feed");
        let vault_alias = String::from_str(&env, "savings");
        let addr = Address::generate(&env);

        client.register_route(&admin, &oracle, &addr, &None);
        client.register_route(&admin, &vault, &addr, &None);
        client.add_alias(&admin, &oracle, &oracle_alias);
        client.add_alias(&admin, &vault, &vault_alias);

        // Batch: [oracle (exists), ghost (missing), vault (exists)]
        // fail_fast pre-validation finds "ghost" missing and aborts before
        // removing anything ΓÇö oracle and vault survive with their aliases intact
        let names = vec![&env, oracle.clone(), ghost.clone(), vault.clone()];
        let result = client.remove_routes_batch(&admin, &names, &true);

        // At least one failure was recorded (the missing "ghost" route)
        assert!(!result.failures.is_empty());

        // oracle and vault must still be present with their aliases intact
        assert_eq!(client.resolve(&oracle), addr);
        assert_eq!(client.resolve(&oracle_alias), addr);
        assert_eq!(client.resolve(&vault), addr);
        assert_eq!(client.resolve(&vault_alias), addr);
    }

    // ΓöÇΓöÇ Issue #728: get_stats returns correct aggregate counts ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    /// Verify that get_stats correctly counts total, active, paused, and
    /// alias entries across a mixed-state router.
    #[test]
    fn test_get_stats_counts_correctly() {
        let (env, admin, client) = setup();

        // Initially all zeros (no routes registered yet)
        let stats = client.get_stats();
        assert_eq!(stats.total_routes, 0);
        assert_eq!(stats.active_routes, 0);
        assert_eq!(stats.paused_routes, 0);
        assert_eq!(stats.expired_routes, 0);
        assert_eq!(stats.alias_count, 0);
        assert_eq!(stats.scored_routes, 0);

        let addr = Address::generate(&env);
        let name1 = String::from_str(&env, "route-one");
        let name2 = String::from_str(&env, "route-two");
        let name3 = String::from_str(&env, "route-three");

        client.register_route(&admin, &name1, &addr, &None);
        client.register_route(&admin, &name2, &addr, &None);
        client.register_route(&admin, &name3, &addr, &None);

        // 3 active routes, no paused, no aliases, no scores yet
        let stats = client.get_stats();
        assert_eq!(stats.total_routes, 3);
        assert_eq!(stats.active_routes, 3);
        assert_eq!(stats.paused_routes, 0);
        assert_eq!(stats.alias_count, 0);
        assert_eq!(stats.scored_routes, 0);

        // Pause one route
        client.set_route_paused(&admin, &name1, &true);
        let stats = client.get_stats();
        assert_eq!(stats.active_routes, 2);
        assert_eq!(stats.paused_routes, 1);

        // Add an alias
        let alias = String::from_str(&env, "alias-one");
        client.add_alias(&admin, &name2, &alias);
        let stats = client.get_stats();
        assert_eq!(stats.alias_count, 1);

        // Score a route
        client.set_route_score(
            &admin,
            &name2,
            &RouteScore {
                liquidity_score: 80,
                fee_bps: 20,
                reliability_score: 90,
            },
        );
        let stats = client.get_stats();
        assert_eq!(stats.scored_routes, 1);

        // Expire a route via TTL
        let expired_name = String::from_str(&env, "route-expiring");
        client.register_route_with_ttl(&admin, &expired_name, &addr, &Some(5u32));
        // Advance ledger past expiry
        env.ledger().with_mut(|li| li.sequence_number += 10);
        let stats = client.get_stats();
        assert_eq!(stats.expired_routes, 1);
        // total_routes still counts it (it's still registered)
        assert_eq!(stats.total_routes, 4);
    }

    // ΓöÇΓöÇ Issue #721: multi-hop circular dependency detection ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    /// AΓåÆB, BΓåÆC, then CΓåÆA must be rejected as a CircularDependency.
    /// This validates that validate_dependency_cycle walks the full graph,
    /// not just immediate (depth-1) predecessors.
    #[test]
    fn test_multihop_circular_dependency_is_rejected() {
        let (env, admin, client) = setup();
        let a = String::from_str(&env, "route-a");
        let b = String::from_str(&env, "route-b");
        let c = String::from_str(&env, "route-c");
        let addr = Address::generate(&env);

        client.register_route(&admin, &a, &addr, &None);
        client.register_route(&admin, &b, &addr, &None);
        client.register_route(&admin, &c, &addr, &None);

        // Build A ΓåÆ B ΓåÆ C (no cycle yet)
        client.set_route_dependency(&admin, &a, &b);
        client.set_route_dependency(&admin, &b, &c);

        // Adding C ΓåÆ A would create A ΓåÆ B ΓåÆ C ΓåÆ A: must be rejected
        let result = client.try_set_route_dependency(&admin, &c, &a);
        assert_eq!(result, Err(Ok(RouterError::CircularDependency)));
    }

    // ΓöÇΓöÇ Issue #1071: zero-address validation tests ΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇΓöÇ

    /// Verifies that register_route rejects the Stellar zero address.
    /// The is_zero_address helper prevents routes from being registered
    /// to the sentinel "no owner" / invalid address.
    #[test]
    fn test_register_route_rejects_zero_address() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        // Stellar zero address literal
        let zero_addr = Address::from_string(&String::from_str(
            &env,
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
        ));

        let result = client.try_register_route(&admin, &name, &zero_addr, &None);
        assert_eq!(
            result,
            Err(Ok(RouterError::InvalidAddress)),
            "register_route should reject zero address"
        );
    }

    /// Verifies that register_route_with_ttl also rejects the zero address.
    /// This confirms that register_route_internal, which both public entry
    /// points delegate to, correctly calls is_zero_address.
    #[test]
    fn test_register_route_with_ttl_rejects_zero_address() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let zero_addr = Address::from_string(&String::from_str(
            &env,
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
        ));

        let result = client.try_register_route_with_ttl(&admin, &name, &zero_addr, &Some(100));
        assert_eq!(
            result,
            Err(Ok(RouterError::InvalidAddress)),
            "register_route_with_ttl should reject zero address"
        );
    }

    /// Verifies that update_route does not validate against the zero address.
    /// update_route only checks that the route exists — it does not call
    /// is_zero_address. This test confirms that zero-address validation is
    /// only enforced at registration time, not when updating an existing route.
    #[test]
    fn test_update_route_rejects_zero_address() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let valid_addr = Address::generate(&env);
        let zero_addr = Address::from_string(&String::from_str(
            &env,
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
        ));

        // Register with a valid address first
        client.register_route(&admin, &name, &valid_addr, &None);

        // update_route must reject the zero address (issue #1278)
        let result = client.try_update_route(&admin, &name, &zero_addr);
        assert_eq!(
            result,
            Err(Ok(RouterError::InvalidAddress)),
            "update_route should reject zero address"
        );

        // Original address must still be intact
        assert_eq!(client.resolve(&name), valid_addr);
    }

    /// Verifies that a valid address (not the zero address) is accepted.
    #[test]
    fn test_register_route_accepts_valid_address() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let valid_addr = Address::generate(&env);

        client.register_route(&admin, &name, &valid_addr, &None);
        assert_eq!(
            client.resolve(&name),
            valid_addr,
            "valid address should be accepted"
        );
    }

    // ── Issue #1057: recursion-depth-limit tests ──────────────────────────

    /// Verifies that `set_route_dependency` rejects an edge that would make the
    /// dependency chain exceed `MAX_RECURSION_DEPTH` (10), exercising the
    /// `RecursionLimitExceeded` path in `visit_dependencies`.
    #[test]
    fn test_set_route_dependency_fails_past_recursion_limit() {
        let (env, admin, client) = setup();

        // Register routes r0..=r12 (13 routes) so we can build a chain deep
        // enough to trip the recursion cap.
        let mut names: std::vec::Vec<String> = std::vec::Vec::new();
        for i in 0..=12 {
            let name = String::from_str(&env, &format!("r{}", i));
            client.register_route(&admin, &name, &Address::generate(&env), &None);
            names.push(name);
        }

        // Build the chain r1 -> r2 -> ... -> r12 (11 edges), adding the
        // deepest edge first. Validating each edge only walks the (shorter)
        // existing sub-chain below it, so none of these individually exceed
        // MAX_RECURSION_DEPTH.
        for i in (1..12).rev() {
            client.set_route_dependency(&admin, &names[i], &names[i + 1]);
        }

        // Adding r0 -> r1 extends the chain to 12 hops (r1..r12), which
        // exceeds MAX_RECURSION_DEPTH (10) while validate_dependency_cycle
        // walks it — must be rejected with RecursionLimitExceeded rather
        // than succeeding or being misreported as a circular dependency.
        let result = client.try_set_route_dependency(&admin, &names[0], &names[1]);
        assert_eq!(result, Err(Ok(RouterError::RecursionLimitExceeded)));
    }

    /// Verifies that `resolve_with_dependencies` rejects a dependency chain
    /// deeper than `MAX_RECURSION_DEPTH` (10), exercising the
    /// `RecursionLimitExceeded` path in `resolve_dependencies_recursive`.
    #[test]
    fn test_resolve_with_dependencies_fails_past_recursion_limit() {
        let (env, admin, client) = setup();

        // Register routes r0..=r11 (12 routes) and chain them r0 -> r1 -> ...
        // -> r11 (11 edges), built deepest-edge-first so that setting up the
        // chain itself never exceeds the recursion cap (see the sibling test
        // above for why that ordering is safe).
        let mut names: std::vec::Vec<String> = std::vec::Vec::new();
        for i in 0..=11 {
            let name = String::from_str(&env, &format!("d{}", i));
            client.register_route(&admin, &name, &Address::generate(&env), &None);
            names.push(name);
        }
        for i in (0..11).rev() {
            client.set_route_dependency(&admin, &names[i], &names[i + 1]);
        }

        // Resolving r0 now has to walk 11 hops deep (r0 at depth 0 down to
        // r11 at depth 11), exceeding MAX_RECURSION_DEPTH.
        let result = client.try_resolve_with_dependencies(&names[0]);
        assert_eq!(result, Err(Ok(RouterError::RecursionLimitExceeded)));
    }

    // ── Issue #1462: resolve_with_dependencies error branches ─────────────

    /// A globally paused router must reject dependency resolution with
    /// `RouterPaused`, even for a registered route.
    #[test]
    fn test_resolve_with_dependencies_router_paused() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        client.register_route(&admin, &name, &Address::generate(&env), &None);

        client.set_paused(&admin, &true);

        let result = client.try_resolve_with_dependencies(&name);
        assert_eq!(result, Err(Ok(RouterError::RouterPaused)));
    }

    /// Resolving dependencies for an unregistered name must fail with
    /// `RouteNotFound`.
    #[test]
    fn test_resolve_with_dependencies_unknown_route() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "missing");

        let result = client.try_resolve_with_dependencies(&name);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
    }

    /// A paused dependency must abort resolution with `RoutePaused` rather
    /// than being silently included in the resolved list.
    #[test]
    fn test_resolve_with_dependencies_paused_dependency() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);
        client.set_route_paused(&admin, &oracle, &true);

        let result = client.try_resolve_with_dependencies(&dex);
        assert_eq!(result, Err(Ok(RouterError::RoutePaused)));
    }

    /// A paused root route must abort resolution with `RoutePaused`.
    #[test]
    fn test_resolve_with_dependencies_paused_root() {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);
        client.set_route_dependency(&admin, &dex, &oracle);
        client.set_route_paused(&admin, &dex, &true);

        let result = client.try_resolve_with_dependencies(&dex);
        assert_eq!(result, Err(Ok(RouterError::RoutePaused)));
    }

    // ── Issue #1463: set_route_dependency error branches ──────────────────

    /// Setting a dependency on an unregistered route must fail with
    /// `RouteNotFound`.
    #[test]
    fn test_set_route_dependency_missing_route() {
        let (env, admin, client) = setup();
        let missing = String::from_str(&env, "missing");
        let oracle = String::from_str(&env, "oracle");
        client.register_route(&admin, &oracle, &Address::generate(&env), &None);

        let result = client.try_set_route_dependency(&admin, &missing, &oracle);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
        assert!(client.get_route_dependencies(&missing).is_empty());
    }

    /// Setting a dependency on an unregistered dependency name must fail with
    /// `RouteNotFound` and must not write an edge.
    #[test]
    fn test_set_route_dependency_missing_dependency() {
        let (env, admin, client) = setup();
        let dex = String::from_str(&env, "dex");
        let missing = String::from_str(&env, "missing");
        client.register_route(&admin, &dex, &Address::generate(&env), &None);

        let result = client.try_set_route_dependency(&admin, &dex, &missing);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
        assert!(client.get_route_dependencies(&dex).is_empty());
    }

    /// A non-admin caller must be rejected with `Unauthorized` and no edge
    /// must be stored.
    #[test]
    fn test_set_route_dependency_unauthorized() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        client.register_route(&admin, &oracle, &Address::generate(&env), &None);
        client.register_route(&admin, &dex, &Address::generate(&env), &None);

        let result = client.try_set_route_dependency(&attacker, &dex, &oracle);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        assert!(client.get_route_dependencies(&dex).is_empty());
    }

    // ── Issue #1465: transfer_admin authorization ─────────────────────────

    /// A non-admin caller must not be able to transfer admin rights.
    #[test]
    fn test_transfer_admin_unauthorized() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);

        let result = client.try_transfer_admin(&attacker, &attacker);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        assert_eq!(client.admin(), admin);
    }

    /// After a transfer, the previous admin loses access while the new admin
    /// gains it.
    #[test]
    fn test_transfer_admin_old_admin_loses_access() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        client.transfer_admin(&admin, &new_admin);

        let result = client.try_register_route(&admin, &name, &addr, &None);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        assert!(client.get_route(&name).is_none());

        assert!(client
            .try_register_route(&new_admin, &name, &addr, &None)
            .is_ok());
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_update_route_unauthorized_fails_and_keeps_old_address() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register_route(&admin, &name, &addr1, &None);

        let result = client.try_update_route(&attacker, &name, &addr2);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        assert_eq!(client.resolve(&name), addr1);
        assert_eq!(client.get_route(&name).unwrap().updated_by, admin);
    }

    #[test]
    fn test_update_route_unknown_name_returns_route_not_found() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "missing");
        let addr = Address::generate(&env);

        let result = client.try_update_route(&admin, &name, &addr);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
        assert!(client.get_route(&name).is_none());
    }

    #[test]
    fn test_set_route_paused_unauthorized_fails_and_keeps_state() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let result = client.try_set_route_paused(&attacker, &name, &true);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        let entry = client.get_route(&name).unwrap();
        assert!(!entry.paused);
        assert_eq!(entry.updated_by, admin);
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_set_route_paused_unknown_name_returns_route_not_found() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "missing");

        let result = client.try_set_route_paused(&admin, &name, &true);
        assert_eq!(result, Err(Ok(RouterError::RouteNotFound)));
        assert!(client.get_route(&name).is_none());
    }

    #[test]
    fn test_set_paused_unauthorized_fails_and_resolve_still_works() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let result = client.try_set_paused(&attacker, &true);
        assert_eq!(result, Err(Ok(RouterError::Unauthorized)));
        assert_eq!(client.resolve(&name), addr);
    }

    // ── Issue #1458: NotInitialized on an uninitialized contract ─────────────

    /// Registers the contract without calling `initialize`, so entry points
    /// that require an admin observe `RouterError::NotInitialized`.
    fn setup_uninitialized() -> (Env, RouterCoreClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterCore);
        let client = RouterCoreClient::new(&env, &contract_id);
        (env, client)
    }

    #[test]
    fn test_resolve_on_uninitialized_contract_returns_not_initialized() {
        let (env, client) = setup_uninitialized();
        let name = String::from_str(&env, "oracle");
        assert_eq!(
            client.try_resolve(&name),
            Err(Ok(RouterError::NotInitialized))
        );
    }

    #[test]
    fn test_admin_on_uninitialized_contract_returns_not_initialized() {
        let (_env, client) = setup_uninitialized();
        assert_eq!(client.try_admin(), Err(Ok(RouterError::NotInitialized)));
    }

    #[test]
    fn test_register_route_on_uninitialized_contract_returns_not_initialized() {
        let (env, client) = setup_uninitialized();
        let admin = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        assert_eq!(
            client.try_register_route(&admin, &name, &addr, &None),
            Err(Ok(RouterError::NotInitialized))
        );
    }

    #[test]
    fn test_batch_resolve_on_uninitialized_contract_returns_not_initialized() {
        let (env, client) = setup_uninitialized();
        let name = String::from_str(&env, "oracle");
        let names = vec![&env, name.clone()];
        let results = client.batch_resolve(&names).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results.get(0).unwrap(),
            BatchResolveResult::Err(ResolveError::NotInitialized)
        );
    }

    // ── Issue #1650: batch_resolve input cap ─────────────────────────────────

    #[test]
    fn test_batch_resolve_accepts_batch_at_limit() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let mut names = Vec::new(&env);
        for i in 0..MAX_BATCH_RESOLVE {
            let name = String::from_str(&env, &alloc::string::String::from("route").repeat(1));
            let name = String::from_str(&env, &alloc::format!("route-{}", i));
            client.register_route(&admin, &name, &addr, &None);
            names.push_back(name);
        }

        let results = client.batch_resolve(&names).unwrap();
        assert_eq!(results.len(), MAX_BATCH_RESOLVE);
        for i in 0..MAX_BATCH_RESOLVE {
            assert_eq!(results.get(i).unwrap(), BatchResolveResult::Ok(addr.clone()));
        }
    }

    #[test]
    fn test_batch_resolve_rejects_batch_over_limit() {
        let (env, _admin, client) = setup();
        let mut names = Vec::new(&env);
        for i in 0..(MAX_BATCH_RESOLVE + 1) {
            names.push_back(String::from_str(&env, &alloc::format!("route-{}", i)));
        }

        let result = client.try_batch_resolve(&names);
        assert_eq!(result, Err(Ok(RouterError::BatchTooLarge)));
    }

    // ── Issue #1651: expired route reclamation ───────────────────────────────

    #[test]
    fn test_reregister_route_after_expiry_succeeds() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let new_addr = Address::generate(&env);

        client.register_route_with_ttl(&admin, &name, &addr, &None, &10);
        env.ledger().set_sequence_number(11);
        assert_eq!(
            client.try_resolve(&name),
            Err(Ok(RouterError::RouteExpired))
        );

        // The expired entry must be treated as absent: re-registering the same
        // name succeeds and does not bump RouteCount.
        client.register_route(&admin, &name, &new_addr, &None);
        assert_eq!(client.resolve(&name), new_addr);
        assert_eq!(client.get_route_count(), 1);
    }

    #[test]
    fn test_prune_expired_routes_reclaims_slots() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);

        let expired_a = String::from_str(&env, "expired-a");
        let expired_b = String::from_str(&env, "expired-b");
        let live = String::from_str(&env, "live");

        client.register_route_with_ttl(&admin, &expired_a, &addr, &None, &10);
        client.register_route_with_ttl(&admin, &expired_b, &addr, &None, &10);
        client.register_route(&admin, &live, &addr, &None);
        assert_eq!(client.get_route_count(), 3);

        env.ledger().set_sequence_number(11);

        // Prune only one of the two expired routes.
        assert_eq!(client.prune_expired_routes(&admin, &1), 1);
        assert_eq!(client.get_route_count(), 2);

        // Prune the rest.
        assert_eq!(client.prune_expired_routes(&admin, &10), 1);
        assert_eq!(client.get_route_count(), 1);

        // Nothing left to prune; the live route is untouched.
        assert_eq!(client.prune_expired_routes(&admin, &10), 0);
        assert_eq!(client.resolve(&live), addr);
        assert_eq!(
            client.try_resolve(&expired_a),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_prune_expired_routes_unauthorized() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        client.register_route_with_ttl(&admin, &name, &Address::generate(&env), &None, &10);
        env.ledger().set_sequence_number(11);

        assert_eq!(
            client.try_prune_expired_routes(&attacker, &10),
            Err(Ok(RouterError::Unauthorized))
        );
        assert_eq!(client.get_route_count(), 1);
    }

    // ── Issue #1459: add_route_tag validation and auto-created metadata ──────

    #[test]
    fn test_add_route_tag_sixth_tag_returns_invalid_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        let mut tags = Vec::new(&env);
        for i in 0..MAX_METADATA_TAGS {
            tags.push_back(String::from_str(
                &env,
                &alloc::string::String::from("tag").repeat((i + 1) as usize),
            ));
        }
        let metadata = RouteMetadata {
            description: String::from_str(&env, "valid description"),
            tags,
            owner: admin.clone(),
        };
        client.register_route(&admin, &name, &addr, &Some(metadata));

        let new_tag = String::from_str(&env, "sixth-tag");
        let result = client.try_add_route_tag(&admin, &name, &new_tag);
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));

        let stored = client.get_metadata(&name).unwrap();
        assert_eq!(stored.tags.len(), MAX_METADATA_TAGS);
        assert!(!stored.tags.contains(&new_tag));
    }

    #[test]
    fn test_add_route_tag_empty_tag_returns_invalid_metadata_and_creates_no_metadata() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        assert!(client.get_metadata(&name).is_none());

        let empty_tag = String::from_str(&env, "");
        let result = client.try_add_route_tag(&admin, &name, &empty_tag);
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));

        assert!(client.get_metadata(&name).is_none());
    }

    #[test]
    fn test_add_route_tag_creates_metadata_with_empty_description_and_admin_owner() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        assert!(client.get_metadata(&name).is_none());

        let tag = String::from_str(&env, "defi");
        client.add_route_tag(&admin, &name, &tag);

        let stored = client.get_metadata(&name).unwrap();
        assert_eq!(stored.description, String::from_str(&env, ""));
        assert_eq!(stored.owner, admin);
        assert_eq!(stored.tags.len(), 1);
        assert_eq!(stored.tags.get(0).unwrap(), tag);
    }

    // ── Issue #1460: remove_route clears metadata and dependencies ───────────

    /// Registers `oracle` and `dex` (with metadata + a dependency on oracle),
    /// removes `dex`, re-registers it without metadata, and asserts that no
    /// per-route state survived the removal.
    fn assert_remove_clears_route_state(use_batch: bool) {
        let (env, admin, client) = setup();
        let oracle = String::from_str(&env, "oracle");
        let dex = String::from_str(&env, "dex");
        let tag = String::from_str(&env, "defi");

        client.register_route(&admin, &oracle, &Address::generate(&env), &None);

        let mut tags = Vec::new(&env);
        tags.push_back(tag.clone());
        let metadata = RouteMetadata {
            description: String::from_str(&env, "dex route"),
            tags,
            owner: admin.clone(),
        };
        client.register_route(&admin, &dex, &Address::generate(&env), &Some(metadata));
        client.set_route_dependency(&admin, &dex, &oracle);

        assert_eq!(client.get_route_dependencies(&dex).len(), 1);
        assert!(client.get_routes_by_tag(&tag).contains(&dex));

        if use_batch {
            let names = vec![&env, dex.clone()];
            let result = client.remove_routes_batch(&admin, &names, &false);
            assert_eq!(result.successes.len(), 1);
            assert_eq!(result.failures.len(), 0);
        } else {
            client.remove_route(&admin, &dex);
        }

        // Re-register the same name without metadata.
        client.register_route(&admin, &dex, &Address::generate(&env), &None);

        assert!(client.get_metadata(&dex).is_none());
        assert!(client.get_route_dependencies(&dex).is_empty());
        assert!(!client.get_routes_by_tag(&tag).contains(&dex));

        // The dependency edge is gone, so oracle is no longer in use.
        assert!(client.try_remove_route(&admin, &oracle).is_ok());
    }

    #[test]
    fn test_remove_route_clears_metadata_and_dependencies_on_reregister() {
        assert_remove_clears_route_state(false);
    }

    #[test]
    fn test_remove_routes_batch_clears_metadata_and_dependencies_on_reregister() {
        assert_remove_clears_route_state(true);
    }

    // ── Issue #1461: remove_alias error paths ────────────────────────────────

    #[test]
    fn test_remove_alias_unknown_alias_returns_route_not_found() {
        let (env, admin, client) = setup();
        let unknown = String::from_str(&env, "unknown");
        assert_eq!(
            client.try_remove_alias(&admin, &unknown),
            Err(Ok(RouterError::RouteNotFound))
        );
    }

    #[test]
    fn test_remove_alias_with_route_name_returns_route_not_found_and_keeps_route() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        assert_eq!(
            client.try_remove_alias(&admin, &name),
            Err(Ok(RouterError::RouteNotFound))
        );
        assert_eq!(client.resolve(&name), addr);
    }

    #[test]
    fn test_remove_alias_unauthorized_fails_and_alias_still_resolves() {
        let (env, admin, client) = setup();
        let attacker = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let alias = String::from_str(&env, "oracle-v1");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);
        client.add_alias(&admin, &name, &alias);

        assert_eq!(
            client.try_remove_alias(&attacker, &alias),
            Err(Ok(RouterError::Unauthorized))
        );
        assert_eq!(client.resolve(&alias), addr);
    }

    // ── Issue #1434: tags longer than MAX_METADATA_TAG_LEN must error, not panic ──

    #[test]
    fn test_register_route_rejects_tag_over_max_len() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        let long_tag = alloc::string::String::from("a").repeat(MAX_METADATA_TAG_LEN + 1);
        let metadata = RouteMetadata {
            description: String::from_str(&env, "desc"),
            tags: vec![&env, String::from_str(&env, &long_tag)],
            owner: admin.clone(),
        };

        let result = client.try_register_route(&admin, &name, &addr, &Some(metadata));
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));
    }

    #[test]
    fn test_register_route_accepts_tag_at_exactly_max_len() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);

        let max_tag = alloc::string::String::from("a").repeat(MAX_METADATA_TAG_LEN);
        let metadata = RouteMetadata {
            description: String::from_str(&env, "desc"),
            tags: vec![&env, String::from_str(&env, &max_tag)],
            owner: admin.clone(),
        };

        client.register_route(&admin, &name, &addr, &Some(metadata));
        let stored = client.get_metadata(&name).unwrap();
        assert_eq!(stored.tags.len(), 1);
    }

    #[test]
    fn test_update_metadata_rejects_tag_over_max_len() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let long_tag = alloc::string::String::from("a").repeat(MAX_METADATA_TAG_LEN + 1);
        let metadata = RouteMetadata {
            description: String::from_str(&env, "desc"),
            tags: vec![&env, String::from_str(&env, &long_tag)],
            owner: admin.clone(),
        };

        let result = client.try_update_metadata(&admin, &name, &metadata);
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));
    }

    #[test]
    fn test_add_route_tag_rejects_tag_over_max_len() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register_route(&admin, &name, &addr, &None);

        let long_tag = alloc::string::String::from("a").repeat(MAX_METADATA_TAG_LEN + 1);
        let result = client.try_add_route_tag(&admin, &name, &String::from_str(&env, &long_tag));
        assert_eq!(result, Err(Ok(RouterError::InvalidMetadata)));
    }

    // ── Issue #1780: empty path segments must not panic ──────────────────────

    #[test]
    fn test_split_path_segments_filters_empty_segments() {
        let env = Env::default();
        let path = String::from_str(&env, "//users");
        let segments = RouterCore::split_path_segments(&env, &path);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments.get(0).unwrap(), String::from_str(&env, "users"));
    }

    #[test]
    fn test_path_matches_route_handles_leading_double_slash() {
        let env = Env::default();
        let route = String::from_str(&env, "/users");
        let path = String::from_str(&env, "//users");
        assert!(RouterCore::path_matches_route(&env, &path, &route));
    }

    #[test]
    fn test_path_matches_route_handles_trailing_slash() {
        let env = Env::default();
        let route = String::from_str(&env, "/users");
        let path = String::from_str(&env, "/users/");
        assert!(RouterCore::path_matches_route(&env, &path, &route));
    }

    #[test]
    fn test_path_matches_route_handles_repeated_slashes() {
        let env = Env::default();
        let route = String::from_str(&env, "/users/profile");
        let path = String::from_str(&env, "//users///profile//");
        assert!(RouterCore::path_matches_route(&env, &path, &route));
    }

    #[test]
    fn test_path_matches_route_rejects_different_paths() {
        let env = Env::default();
        let route = String::from_str(&env, "/users");
        let path = String::from_str(&env, "//orders");
        assert!(!RouterCore::path_matches_route(&env, &path, &route));
    }

    #[test]
    fn test_path_matches_route_empty_path_does_not_panic() {
        let env = Env::default();
        let route = String::from_str(&env, "/users");
        let path = String::from_str(&env, "");
        assert!(!RouterCore::path_matches_route(&env, &path, &route));
    }

    #[test]
    fn test_path_matches_route_only_slashes_does_not_panic() {
        let env = Env::default();
        let route = String::from_str(&env, "/users");
        let path = String::from_str(&env, "////");
        assert!(!RouterCore::path_matches_route(&env, &path, &route));
    }
}
