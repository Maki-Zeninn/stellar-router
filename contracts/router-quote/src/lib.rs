#![no_std]

//! # router-quote
//!
//! Quote calculation and route comparison for the stellar-router suite.
//! Provides configurable fee-based quote calculations and best-route selection.
//!
//! ## Features
//! - Configurable fee basis points (fee_bps) per route
//! - Per-route tiered fee schedules (FeeTier) selected by input amount
//! - Multiple quote comparison
//! - Best quote selection based on highest output amount

#[cfg(test)]
extern crate alloc;

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, String, Symbol, Vec,
};

// ── Storage Keys ──────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    /// The current admin address.
    Admin,
    /// Route name -> fee in basis points (1 bps = 0.01%)
    RouteFee(String),
    /// Route name -> tiered fee schedule for that route
    RouteFeeTiers(String),
    /// Default fee if route-specific fee not set (in basis points)
    DefaultFee,
    /// Index of all route names that have ever had a fee or fee-tier set,
    /// used by `get_all_configured_routes`.
    ConfiguredRoutes,
}

// ── Types ─────────────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct QuoteRequest {
    /// Route name to get quote for
    pub route: String,
    /// Input token address
    pub token_in: Address,
    /// Output token address
    pub token_out: Address,
    /// Amount of input token
    pub amount_in: i128,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct QuoteResponse {
    /// Route name
    pub route: String,
    /// Input token address
    pub token_in: Address,
    /// Output token address
    pub token_out: Address,
    /// Amount of input token
    pub amount_in: i128,
    /// Expected output amount after fees
    pub amount_out: i128,
    /// Fee amount deducted (in input token units)
    pub fee_amount: i128,
    /// Fee in basis points used for this quote
    pub fee_bps: u32,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct FeeTier {
    /// Minimum amount required for this tier to apply.
    pub min_amount: i128,
    /// Fee in basis points for this tier.
    pub fee_bps: u32,
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum QuoteError {
    /// `initialize` was called on a contract that has already been initialized.
    AlreadyInitialized = 1,
    /// A view or mutating function was called before `initialize` set up the
    /// contract's admin/config state.
    NotInitialized = 2,
    /// The calling address is not the configured admin, for an entry point
    /// that requires admin authorization.
    Unauthorized = 3,
    /// `amount_in` on a quote request is not strictly positive.
    InvalidAmount = 4,
    /// A `fee_bps` value (either a flat route fee or a [`FeeTier`]'s fee)
    /// exceeds [`BPS_DENOMINATOR`] (10000 bps = 100%).
    InvalidFeeBps = 5,
    /// `get_best_quote` or `get_quotes_sorted` was called with an empty
    /// `requests` vector.
    NoQuotesProvided = 6,
    // NOTE: value 7 (RouteNotFound) is retired — it was declared but never
    // constructed or returned by any function in this crate. Do not reuse
    // numeric value 7 in future variants to avoid ambiguity with errors
    // surfaced by old deployed contract versions.
    /// A fee or output-amount calculation overflowed `i128` during quote
    /// computation.
    ArithmeticOverflow = 8,
    /// The configured-routes index has reached [`MAX_TRACKED_ROUTES`]; cannot add more.
    TooManyRoutes = 9,
    /// A [`FeeTier`] has an invalid `min_amount` (e.g. negative).
    ///
    /// Assigned discriminant `10` to resolve a duplicate-discriminant bug where
    /// both `TooManyRoutes` and `InvalidFeeTier` were previously encoded as `9`.
    /// Callers and generated client code that match on raw error codes could not
    /// distinguish the two errors; renumbering this variant to `10` restores
    /// unambiguous decoding. Fixes #1075.
    InvalidFeeTier = 10,
    /// Too many fee tiers configured for a single route. Cannot exceed [`MAX_FEE_TIERS_PER_ROUTE`].
    TooManyTiers = 11,
    /// `get_best_quote` or `get_quotes_sorted` was called with requests that
    /// don't all share the same `token_in`, `token_out` and `amount_in`.
    /// Comparing `amount_out` across requests for different tokens or input
    /// amounts is meaningless, so such requests are rejected outright.
    MismatchedRequests = 12,
}

// ── Constants ─────────────────────────────────────────────────────────────────

/// Basis-points denominator: 10000 bps = 100%.
///
/// Used in every fee validation (`fee_bps > BPS_DENOMINATOR`) and in the
/// fee calculation (`fee_amount = amount_in * fee_bps / BPS_DENOMINATOR`).
/// A single source of truth prevents the literal from diverging across sites.
const BPS_DENOMINATOR: u32 = 10_000;

// ── Contract ──────────────────────────────────────────────────────────────────

/// Maximum number of routes that can be tracked in the configured-routes index.
///
/// `track_configured_route` returns [`QuoteError::TooManyRoutes`] once this
/// limit is reached to prevent unbounded storage growth.
const MAX_TRACKED_ROUTES: u32 = 500;

/// Maximum number of fee tiers that can be configured for a single route.
///
/// `set_route_fee_tiers` returns [`QuoteError::TooManyTiers`] once this
/// limit is reached to prevent unbounded storage growth and O(n²) insertion-sort overhead.
const MAX_FEE_TIERS_PER_ROUTE: u32 = 100;

/// Minimum remaining TTL (in ledgers) before instance storage is extended.
/// ~30 days at 5 s/ledger.
const INSTANCE_TTL_THRESHOLD: u32 = 17280 * 30;

/// Target TTL (in ledgers) applied to instance storage on every entry point.
/// ~60 days at 5 s/ledger.
const INSTANCE_TTL_EXTEND_TO: u32 = 17280 * 60;

#[contract]
pub struct RouterQuote;

/// Returns the index at which `key` should be inserted into `len` items so
/// the sequence stays ordered, given a comparator `should_insert_before`
/// that returns true when the new item belongs before the item at `idx`.
fn find_insertion_index(len: u32, mut should_insert_before: impl FnMut(u32) -> bool) -> u32 {
    for idx in 0..len {
        if should_insert_before(idx) {
            return idx;
        }
    }
    len
}

/// Returns `Err(QuoteError::MismatchedRequests)` if any request in `requests`
/// differs from the first in `token_in`, `token_out` or `amount_in`.
///
/// Comparing `amount_out` across requests only makes sense when they all
/// quote the same input amount of the same input token into the same output
/// token; otherwise the "best" `amount_out` is meaningless (e.g. 100 USDC vs.
/// 90 XLM, or a quote for 1,000 units vs. one for 10). A `requests` vector of
/// length 0 or 1 is trivially consistent and always passes.
fn require_matching_requests(requests: &Vec<QuoteRequest>) -> Result<(), QuoteError> {
    if let Some(first) = requests.get(0) {
        for i in 1..requests.len() {
            let other = requests.get(i).unwrap();
            if other.token_in != first.token_in
                || other.token_out != first.token_out
                || other.amount_in != first.amount_in
            {
                return Err(QuoteError::MismatchedRequests);
            }
        }
    }
    Ok(())
}

#[contractimpl]
impl RouterQuote {
    /// Replace this contract's WASM after authenticating the configured admin.
    ///
    /// The hash must refer to WASM uploaded to the network before this call.
    /// Instance storage is preserved by Soroban's in-place upgrade operation.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), QuoteError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, QuoteError)?;
        let event_hash = new_wasm_hash.clone();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_UPGRADED),),
            (caller, event_hash),
        );
        Ok(())
    }
    /// Initialize the quote contract with an admin address and default fee.
    ///
    /// Sets up the admin and default fee in basis points (bps).
    /// 1 bps = 0.01%, so 100 bps = 1%.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The address that will have admin privileges.
    /// * `default_fee_bps` - Default fee in basis points (max 10000 = 100%).
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`QuoteError::AlreadyInitialized`] — if already initialized.
    /// * [`QuoteError::InvalidFeeBps`] — if fee_bps > 10000.
    pub fn initialize(env: Env, admin: Address, default_fee_bps: u32) -> Result<(), QuoteError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(QuoteError::AlreadyInitialized);
        }

        if default_fee_bps > BPS_DENOMINATOR {
            return Err(QuoteError::InvalidFeeBps);
        }

        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::DefaultFee, &default_fee_bps);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_INITIALIZED),),
            (admin, default_fee_bps),
        );

        Ok(())
    }

    /// Set fee in basis points for a specific route.
    ///
    /// Allows admin to configure a flat per-route fee. If not set, the default
    /// fee is used.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `route` - The route name to configure.
    /// * `fee_bps` - Fee in basis points (max 10000 = 100%).
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`QuoteError::Unauthorized`] — if caller is not the admin.
    /// * [`QuoteError::InvalidFeeBps`] — if fee_bps > 10000.
    /// * [`QuoteError::TooManyRoutes`] — if the configured-routes index is full ([`MAX_TRACKED_ROUTES`]).
    pub fn set_route_fee(
        env: Env,
        caller: Address,
        route: String,
        fee_bps: u32,
    ) -> Result<(), QuoteError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, QuoteError)?;

        if fee_bps > BPS_DENOMINATOR {
            return Err(QuoteError::InvalidFeeBps);
        }

        Self::track_configured_route(&env, &route)?;

        env.storage()
            .instance()
            .set(&DataKey::RouteFee(route.clone()), &fee_bps);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_FEE_SET),),
            (route, fee_bps),
        );

        Ok(())
    }

    /// Remove the custom fee for a specific route, reverting it to the default fee.
    ///
    /// After this call, `get_route_fee` for this route returns the contract's
    /// default fee. This also clears any fee tier schedule configured for the
    /// route via `set_route_fee_tiers`, since `resolve_route_fee_bps` checks
    /// tiers before the flat fee. Calling this on a route that only has a tier
    /// schedule (no flat fee) is therefore not a no-op — it removes the tiers.
    /// If the route has neither a flat fee nor tiers configured, this is a
    /// no-op. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `route` - The route name whose custom fee should be removed.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`QuoteError::Unauthorized`] — if caller is not the admin.
    pub fn unset_route_fee(env: Env, caller: Address, route: String) -> Result<(), QuoteError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, QuoteError)?;

        env.storage()
            .instance()
            .remove(&DataKey::RouteFee(route.clone()));

        // (#1183) unset_route_fee must also clear the tier schedule written by
        // set_route_fee_tiers — resolve_route_fee_bps checks tiers first, so
        // leaving them in place kept quotes priced off the "removed" fee.
        env.storage()
            .instance()
            .remove(&DataKey::RouteFeeTiers(route.clone()));

        // (#1619) Both the flat fee and the tier schedule are gone, so the
        // route is no longer "configured" — drop it from the index too,
        // otherwise entries that were unset still count against
        // MAX_TRACKED_ROUTES forever and the admin has no way to reclaim
        // the slot.
        Self::untrack_configured_route(&env, &route);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_FEE_UNSET),),
            route,
        );

        Ok(())
    }

    /// Set tiered fees for a specific route.
    ///
    /// The tiers are sorted by `min_amount` ascending and are used to select
    /// the highest matching tier for a quote. When no tier matches, the flat
    /// route fee (if any) or the default fee is used.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `route` - The route name to configure.
    /// * `tiers` - The fee tiers to set; each `FeeTier.min_amount` must be
    ///   non-negative and each `FeeTier.fee_bps` must be <= 10000.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`QuoteError::Unauthorized`] — if caller is not the admin.
    /// * [`QuoteError::TooManyTiers`] — if tiers.len() exceeds [`MAX_FEE_TIERS_PER_ROUTE`].
    /// * [`QuoteError::InvalidFeeTier`] — if any tier has a negative `min_amount`,
    ///   or if two tiers share the same `min_amount`.
    /// * [`QuoteError::InvalidFeeBps`] — if any tier's `fee_bps` > 10000.
    /// * [`QuoteError::TooManyRoutes`] — if the configured-routes index is full ([`MAX_TRACKED_ROUTES`]).
    ///
    /// # Note
    /// Passing an empty `tiers` vector clears any previously-configured tier
    /// schedule for the route. After clearing, quotes for the route fall back
    /// to the flat route fee (if any) or the default fee.
    pub fn set_route_fee_tiers(
        env: Env,
        caller: Address,
        route: String,
        tiers: Vec<FeeTier>,
    ) -> Result<(), QuoteError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, QuoteError)?;

        // Validate tier count to prevent unbounded storage growth
        if tiers.len() > MAX_FEE_TIERS_PER_ROUTE {
            return Err(QuoteError::TooManyTiers);
        }

        let mut sorted_tiers: Vec<FeeTier> = Vec::new(&env);
        for tier in tiers.iter() {
            if tier.min_amount < 0 {
                return Err(QuoteError::InvalidFeeTier);
            }
            if tier.fee_bps > BPS_DENOMINATOR {
                return Err(QuoteError::InvalidFeeBps);
            }

            let position = find_insertion_index(sorted_tiers.len(), |idx| {
                tier.min_amount < sorted_tiers.get(idx).unwrap().min_amount
            });

            // (#1621) Reject duplicate `min_amount`s: resolve_route_fee_bps
            // walks the sorted list and keeps overwriting the matching fee
            // while `amount_in >= tier.min_amount`, so a duplicate makes the
            // later-inserted tier silently win and the other tier is dead.
            let is_duplicate = (position > 0
                && sorted_tiers.get(position - 1).unwrap().min_amount == tier.min_amount)
                || (position < sorted_tiers.len()
                    && sorted_tiers.get(position).unwrap().min_amount == tier.min_amount);
            if is_duplicate {
                return Err(QuoteError::InvalidFeeTier);
            }

            sorted_tiers.insert(position, tier.clone());
        }

        if sorted_tiers.is_empty() {
            // Clearing the tier schedule. If there's no flat RouteFee left
            // either, the route has no fee configuration anymore, so drop
            // it from the ConfiguredRoutes index (#1619) instead of
            // tracking it.
            env.storage()
                .instance()
                .remove(&DataKey::RouteFeeTiers(route.clone()));

            if !env
                .storage()
                .instance()
                .has(&DataKey::RouteFee(route.clone()))
            {
                Self::untrack_configured_route(&env, &route);
            }
        } else {
            Self::track_configured_route(&env, &route)?;
            env.storage()
                .instance()
                .set(&DataKey::RouteFeeTiers(route.clone()), &sorted_tiers);
        }

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROUTE_FEE_TIERS_SET),),
            (route, sorted_tiers),
        );

        Ok(())
    }

    /// Get fee in basis points for a specific route.
    ///
    /// Returns the route-specific fee if set, otherwise returns the default fee.
    /// Returns `QuoteError::NotInitialized` if the contract has not been initialized.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `route` - The route name.
    ///
    /// # Returns
    /// Fee in basis points.
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    pub fn get_route_fee(env: Env, route: String) -> Result<u32, QuoteError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        match env
            .storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::RouteFee(route))
        {
            Some(fee) => Ok(fee),
            None => Self::get_default_fee(env),
        }
    }

    /// Get the configured fee tiers for a route.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `route` - The route name.
    ///
    /// # Returns
    /// The route's [`FeeTier`] list, sorted ascending by `min_amount`. Returns an
    /// empty vector if the route has no configured tiers.
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    pub fn get_route_fee_tiers(env: Env, route: String) -> Result<Vec<FeeTier>, QuoteError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        // Verify contract is initialized by checking Admin key exists
        env.storage()
            .instance()
            .has(&DataKey::Admin)
            .then(|| {
                env.storage()
                    .instance()
                    .get(&DataKey::RouteFeeTiers(route))
                    .unwrap_or_else(|| Vec::new(&env))
            })
            .ok_or(QuoteError::NotInitialized)
    }

    /// Get all configured routes and their effective fees.
    ///
    /// Returns a vector of (route_name, fee_bps) pairs. The reported fee is
    /// the one that would actually apply at the smallest possible
    /// `amount_in` (i.e. `amount_in = 1`), matching `resolve_route_fee_bps`:
    /// the lowest tier's `fee_bps` is only reported when that tier's
    /// `min_amount` is `0` (so it always applies); otherwise the route's
    /// flat/default fee is reported, since no tier would match a small
    /// enough `amount_in`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// A vector of (route_name, fee_bps) pairs.
    pub fn get_all_configured_routes(env: Env) -> Vec<(String, u32)> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let routes = Self::read_configured_routes(&env);
        let mut configured_routes = Vec::new(&env);

        for route in routes {
            let tiers = match Self::get_route_fee_tiers(env.clone(), route.clone()) {
                Ok(t) => t,
                Err(_) => Vec::new(&env), // Treat an uninitialized/errored tier lookup as "no tiers"; the route is only skipped below if the flat-fee fallback also fails
            };
            // Issue #1620: a tier only ever applies once `amount_in >=
            // tier.min_amount` (see `resolve_route_fee_bps`). So the lowest
            // tier's fee is only representative of the route's effective fee
            // when that tier's `min_amount` is 0 - otherwise amounts below
            // it fall back to the flat/default fee, and reporting the tier
            // fee here would disagree with what `get_quote` actually charges
            // for small amounts.
            let fee = if let Some(lowest) = tiers.get(0).filter(|t| t.min_amount == 0) {
                lowest.fee_bps
            } else if let Ok(fee) = Self::get_route_fee(env.clone(), route.clone()) {
                fee
            } else {
                continue;
            };
            configured_routes.push_back((route, fee));
        }
        configured_routes
    }

    /// Get a quote for a single route with configurable fee.
    ///
    /// Calculates the expected output amount after deducting fees based on
    /// the route's configured fee_bps.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `request` - Quote request containing route, tokens, and amount.
    ///
    /// # Returns
    /// [`QuoteResponse`] with calculated amounts and fees.
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    /// * [`QuoteError::InvalidAmount`] — if amount_in <= 0.
    /// * [`QuoteError::ArithmeticOverflow`] — if the fee or output calculation overflows.
    pub fn get_quote(env: Env, request: QuoteRequest) -> Result<QuoteResponse, QuoteError> {
        if request.amount_in <= 0 {
            return Err(QuoteError::InvalidAmount);
        }

        let fee_bps =
            Self::resolve_route_fee_bps(env.clone(), request.route.clone(), request.amount_in)?;

        // Calculate fee: fee_amount = amount_in * fee_bps / BPS_DENOMINATOR
        let fee_amount = request
            .amount_in
            .checked_mul(fee_bps as i128)
            .and_then(|v| v.checked_div(BPS_DENOMINATOR as i128))
            .ok_or(QuoteError::ArithmeticOverflow)?;

        // Calculate output: amount_out = amount_in - fee_amount.
        // Guaranteed not to underflow since fee_bps <= BPS_DENOMINATOR ensures fee_amount <= amount_in.
        debug_assert!(fee_amount <= request.amount_in);
        let amount_out = request.amount_in - fee_amount;

        let response = QuoteResponse {
            route: request.route.clone(),
            token_in: request.token_in,
            token_out: request.token_out,
            amount_in: request.amount_in,
            amount_out,
            fee_amount,
            fee_bps,
        };

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_QUOTE_CALCULATED),),
            (request.route, amount_out, fee_amount),
        );

        Ok(response)
    }

    /// Get quotes for multiple routes.
    ///
    /// Calculates quotes for all provided requests and returns them as a vector.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `requests` - Vector of quote requests.
    ///
    /// # Returns
    /// Vector of [`QuoteResponse`] for each request.
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    /// * [`QuoteError::NoQuotesProvided`] — if requests vector is empty.
    /// * [`QuoteError::InvalidAmount`] — if any amount_in <= 0.
    /// * [`QuoteError::ArithmeticOverflow`] — if any request's fee/output calculation overflows.
    pub fn get_quotes(
        env: Env,
        requests: Vec<QuoteRequest>,
    ) -> Result<Vec<QuoteResponse>, QuoteError> {
        if requests.is_empty() {
            return Err(QuoteError::NoQuotesProvided);
        }

        let mut responses = Vec::new(&env);

        for request in requests.iter() {
            let response = Self::get_quote(env.clone(), request)?;
            responses.push_back(response);
        }

        Ok(responses)
    }

    /// Get the best quote from multiple routes.
    ///
    /// Calculates quotes for all provided requests and returns the single
    /// quote with the highest amount_out. Useful for automatic route selection.
    ///
    /// All requests must share the same `token_in`, `token_out` and
    /// `amount_in`: `amount_out` is only comparable across requests that
    /// quote the same input amount of the same input token into the same
    /// output token.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `requests` - Vector of quote requests to compare.
    ///
    /// # Returns
    /// The [`QuoteResponse`] with the highest amount_out.
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    /// * [`QuoteError::NoQuotesProvided`] — if requests vector is empty.
    /// * [`QuoteError::MismatchedRequests`] — if requests don't all share the same `token_in`, `token_out` and `amount_in`.
    /// * [`QuoteError::InvalidAmount`] — if any amount_in <= 0.
    /// * [`QuoteError::ArithmeticOverflow`] — if any request's fee/output calculation overflows.
    pub fn get_best_quote(
        env: Env,
        requests: Vec<QuoteRequest>,
    ) -> Result<QuoteResponse, QuoteError> {
        require_matching_requests(&requests)?;
        let quotes = Self::get_quotes(env.clone(), requests)?;

        let mut best_quote = quotes.get(0).unwrap();

        for i in 1..quotes.len() {
            let quote = quotes.get(i).unwrap();
            if quote.amount_out > best_quote.amount_out {
                best_quote = quote;
            }
        }

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_BEST_QUOTE_SELECTED),),
            (best_quote.route.clone(), best_quote.amount_out),
        );

        Ok(best_quote)
    }

    /// Get all valid quotes sorted by amount_out descending.
    ///
    /// Calculates quotes for all provided requests, silently omitting any
    /// that fail (e.g. invalid amount, arithmetic overflow), and returns the
    /// remaining quotes sorted from highest to lowest `amount_out`.
    ///
    /// All requests must share the same `token_in`, `token_out` and
    /// `amount_in`: `amount_out` is only comparable, and therefore only
    /// sortable, across requests that quote the same input amount of the
    /// same input token into the same output token. Unlike per-request
    /// failures, a mismatch across requests is rejected outright rather than
    /// silently dropped, since there is no well-defined subset to fall back to.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `requests` - Vector of quote requests to evaluate.
    ///
    /// # Returns
    /// Sorted [`Vec<QuoteResponse>`] (highest `amount_out` first). Returns an
    /// empty vec if all requests fail.
    ///
    /// # Errors
    /// * [`QuoteError::NoQuotesProvided`] — if requests vector is empty.
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    /// * [`QuoteError::MismatchedRequests`] — if requests don't all share the same `token_in`, `token_out` and `amount_in`.
    pub fn get_quotes_sorted(
        env: Env,
        requests: Vec<QuoteRequest>,
    ) -> Result<Vec<QuoteResponse>, QuoteError> {
        if requests.is_empty() {
            return Err(QuoteError::NoQuotesProvided);
        }
        // #1442: an uninitialized contract must surface NotInitialized
        // rather than silently dropping every request (each of which fails
        // with NotInitialized internally) and returning Ok(vec![]), which
        // looks identical to "no valid routes" to the caller.
        if !env.storage().instance().has(&DataKey::Admin) {
            return Err(QuoteError::NotInitialized);
        }
        require_matching_requests(&requests)?;

        // Collect valid quotes, skipping failures.
        let mut sorted: Vec<QuoteResponse> = Vec::new(&env);
        for request in requests.iter() {
            if let Ok(response) = Self::get_quote(env.clone(), request) {
                // Insertion sort: find position where response.amount_out fits.
                let pos = find_insertion_index(sorted.len(), |idx| {
                    response.amount_out > sorted.get(idx).unwrap().amount_out
                });
                sorted.insert(pos, response);
            }
        }

        Ok(sorted)
    }

    /// Update the default fee in basis points.
    ///
    /// Changes the default fee used when a route-specific fee is not set.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `fee_bps` - New default fee in basis points (max 10000 = 100%).
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`QuoteError::Unauthorized`] — if caller is not the admin.
    /// * [`QuoteError::InvalidFeeBps`] — if fee_bps > 10000.
    pub fn set_default_fee(env: Env, caller: Address, fee_bps: u32) -> Result<(), QuoteError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, QuoteError)?;

        if fee_bps > BPS_DENOMINATOR {
            return Err(QuoteError::InvalidFeeBps);
        }

        env.storage().instance().set(&DataKey::DefaultFee, &fee_bps);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_DEFAULT_FEE_UPDATED),),
            fee_bps,
        );

        Ok(())
    }

    /// Get the current default fee in basis points.
    ///
    /// Returns `QuoteError::NotInitialized` if the contract has not been
    /// initialized (i.e., `initialize()` was never called and no `DefaultFee`
    /// key exists in storage). This prevents silent fee computation with an
    /// unintended fallback value.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// Default fee in basis points.
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    pub fn get_default_fee(env: Env) -> Result<u32, QuoteError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::DefaultFee)
            .ok_or(QuoteError::NotInitialized)
    }

    /// Get current admin address.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The admin [`Address`].
    ///
    /// # Errors
    /// * [`QuoteError::NotInitialized`] — if the contract has not been initialized.
    pub fn admin(env: Env) -> Result<Address, QuoteError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(QuoteError::NotInitialized)
    }

    /// Transfer admin to a new address.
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
    /// * [`QuoteError::Unauthorized`] — if current is not the admin.
    pub fn transfer_admin(
        env: Env,
        current: Address,
        new_admin: Address,
    ) -> Result<(), QuoteError> {
        current.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &current, &DataKey::Admin, QuoteError)?;
        router_common::admin_transfer_complete!(&env, &current, &new_admin, &DataKey::Admin);

        Ok(())
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn read_configured_routes(env: &Env) -> Vec<String> {
        env.storage()
            .instance()
            .get(&DataKey::ConfiguredRoutes)
            .unwrap_or_else(|| Vec::new(env))
    }

    fn write_configured_routes(env: &Env, routes: &Vec<String>) {
        env.storage()
            .instance()
            .set(&DataKey::ConfiguredRoutes, routes);
    }

    fn track_configured_route(env: &Env, route: &String) -> Result<(), QuoteError> {
        let mut routes = Self::read_configured_routes(env);
        if !routes.contains(route) {
            if routes.len() >= MAX_TRACKED_ROUTES {
                return Err(QuoteError::TooManyRoutes);
            }
            routes.push_back(route.clone());
            Self::write_configured_routes(env, &routes);
        }
        Ok(())
    }

    /// Remove `route` from the `ConfiguredRoutes` index, if present.
    ///
    /// Called once a route has no remaining fee configuration (neither a
    /// flat `RouteFee` nor a `RouteFeeTiers` schedule), so the
    /// [`MAX_TRACKED_ROUTES`] index doesn't permanently fill up with routes
    /// that were configured once and later unset (#1619).
    fn untrack_configured_route(env: &Env, route: &String) {
        let routes = Self::read_configured_routes(env);
        if let Some(position) = routes.iter().position(|r| r == *route) {
            let mut routes = routes;
            routes.remove(position as u32);
            Self::write_configured_routes(env, &routes);
        }
    }

    fn resolve_route_fee_bps(env: Env, route: String, amount_in: i128) -> Result<u32, QuoteError> {
        let tiers = Self::get_route_fee_tiers(env.clone(), route.clone())?;
        if !tiers.is_empty() {
            let mut matching_fee = None;
            for tier in tiers.iter() {
                if amount_in >= tier.min_amount {
                    matching_fee = Some(tier.fee_bps);
                } else {
                    break;
                }
            }
            if let Some(fee) = matching_fee {
                return Ok(fee);
            }
        }

        Self::get_route_fee(env, route)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use soroban_sdk::{
        testutils::{Address as _, Events},
        vec, Env, FromVal, IntoVal, String, Symbol,
    };

    fn setup() -> (Env, Address, RouterQuoteClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin, &100); // 1% default fee
        (env, admin, client)
    }

    #[test]
    fn test_initialize() {
        let (_env, admin, client) = setup();
        assert_eq!(client.admin(), admin);
        assert_eq!(client.get_default_fee(), 100);
    }

    #[test]
    fn test_initialize_twice_fails() {
        let (_env, admin, client) = setup();
        let result = client.try_initialize(&admin, &100);
        assert_eq!(result, Err(Ok(QuoteError::AlreadyInitialized)));
    }

    #[test]
    fn test_initialize_invalid_fee_fails() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let result = client.try_initialize(&admin, &10001);
        assert_eq!(result, Err(Ok(QuoteError::InvalidFeeBps)));
    }

    /// Issue #629: get_default_fee must return NotInitialized when the contract
    /// has not been initialized, rather than silently returning 100 bps.
    #[test]
    fn test_get_default_fee_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);
        // initialize() was NOT called
        let result = client.try_get_default_fee();
        assert_eq!(result, Err(Ok(QuoteError::NotInitialized)));
    }

    /// Issue #629: get_route_fee must return NotInitialized when the contract
    /// has not been initialized (no DefaultFee key in storage).
    #[test]
    fn test_get_route_fee_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);
        // initialize() was NOT called
        let route = String::from_str(&env, "uniswap");
        let result = client.try_get_route_fee(&route);
        assert_eq!(result, Err(Ok(QuoteError::NotInitialized)));
    }

    /// Issue #629: get_quote must propagate NotInitialized rather than computing
    /// a quote with an unintended 1% fallback fee.
    #[test]
    fn test_get_quote_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);
        // initialize() was NOT called
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in,
            token_out,
            amount_in: 10000,
        };
        let result = client.try_get_quote(&request);
        assert_eq!(result, Err(Ok(QuoteError::NotInitialized)));
    }

    /// Issue #629: admin() must return NotInitialized when the contract
    /// has not been initialized, matching the pattern already covered for
    /// get_default_fee, get_route_fee, and get_quote.
    #[test]
    fn test_admin_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);
        // initialize() was NOT called
        let result = client.try_admin();
        assert_eq!(result, Err(Ok(QuoteError::NotInitialized)));
    }

    #[test]
    fn test_set_and_get_route_fee() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &50); // 0.5%
        assert_eq!(client.get_route_fee(&route), 50);
    }

    #[test]
    fn test_get_route_fee_returns_default_when_not_set() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        assert_eq!(client.get_route_fee(&route), 100); // Default 1%
    }

    #[test]
    fn test_get_route_fee_tiers_returns_empty_when_not_set() {
        let (env, _admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        let result = client.get_route_fee_tiers(&route);
        assert!(result.is_empty());
    }

    #[test]
    fn test_get_route_fee_tiers_returns_sorted_tiers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // Create tiers in unsorted order
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 100000,
                fee_bps: 10,
            },
            FeeTier {
                min_amount: 0,
                fee_bps: 50,
            },
            FeeTier {
                min_amount: 10000,
                fee_bps: 30,
            },
        ];

        client.set_route_fee_tiers(&admin, &route, &tiers);

        let retrieved_tiers = client.get_route_fee_tiers(&route);
        assert_eq!(retrieved_tiers.len(), 3);

        // Verify tiers are sorted by min_amount ascending
        assert_eq!(retrieved_tiers.get(0).unwrap().min_amount, 0);
        assert_eq!(retrieved_tiers.get(0).unwrap().fee_bps, 50);
        assert_eq!(retrieved_tiers.get(1).unwrap().min_amount, 10000);
        assert_eq!(retrieved_tiers.get(1).unwrap().fee_bps, 30);
        assert_eq!(retrieved_tiers.get(2).unwrap().min_amount, 100000);
        assert_eq!(retrieved_tiers.get(2).unwrap().fee_bps, 10);
    }

    #[test]
    fn test_set_route_fee_tiers_with_empty_vec_clears_existing_tiers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // First configure a non-empty tier schedule and verify it is quoted.
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 0,
                fee_bps: 50,
            },
            FeeTier {
                min_amount: 10000,
                fee_bps: 30,
            },
        ];
        client.set_route_fee_tiers(&admin, &route, &tiers);
        assert_eq!(client.get_route_fee_tiers(&route).len(), 2);

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: route.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 20000,
        };
        assert_eq!(client.get_quote(&request).fee_bps, 30);

        // Passing an empty Vec clears the schedule: the tier storage becomes
        // empty, no tier matches, and the quote falls back to the default fee.
        let empty_tiers = Vec::new(&env);
        client.set_route_fee_tiers(&admin, &route, &empty_tiers);

        assert!(client.get_route_fee_tiers(&route).is_empty());

        let response = client.get_quote(&request);
        assert_eq!(response.fee_bps, 100); // 1% default fee
    }

    #[test]
    fn test_get_quote_with_default_fee() {
        let (env, _admin, client) = setup();
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        };

        let response = client.get_quote(&request);
        assert_eq!(response.amount_in, 10000);
        assert_eq!(response.fee_bps, 100); // 1%
        assert_eq!(response.fee_amount, 100); // 10000 * 100 / 10000 = 100
        assert_eq!(response.amount_out, 9900); // 10000 - 100 = 9900
    }

    #[test]
    fn test_get_quote_with_custom_route_fee() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "sushiswap");
        client.set_route_fee(&admin, &route, &30); // 0.3%

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: route.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        };

        let response = client.get_quote(&request);
        assert_eq!(response.fee_bps, 30); // 0.3%
        assert_eq!(response.fee_amount, 30); // 10000 * 30 / 10000 = 30
        assert_eq!(response.amount_out, 9970); // 10000 - 30 = 9970
    }

    #[test]
    fn test_get_quote_uses_highest_matching_fee_tier() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 0,
                fee_bps: 50,
            },
            FeeTier {
                min_amount: 10000,
                fee_bps: 30,
            },
            FeeTier {
                min_amount: 100000,
                fee_bps: 10,
            },
        ];
        client.set_route_fee_tiers(&admin, &route, &tiers);

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);

        let small_request = QuoteRequest {
            route: route.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 1000,
        };
        let medium_request = QuoteRequest {
            route: route.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 20000,
        };
        let large_request = QuoteRequest {
            route: route.clone(),
            token_in,
            token_out,
            amount_in: 200000,
        };

        let small_response = client.get_quote(&small_request);
        let medium_response = client.get_quote(&medium_request);
        let large_response = client.get_quote(&large_request);

        assert_eq!(small_response.fee_bps, 50);
        assert_eq!(medium_response.fee_bps, 30);
        assert_eq!(large_response.fee_bps, 10);
    }

    #[test]
    fn test_get_quote_invalid_amount_fails() {
        let (env, _admin, client) = setup();
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in,
            token_out,
            amount_in: 0,
        };

        let result = client.try_get_quote(&request);
        assert_eq!(result, Err(Ok(QuoteError::InvalidAmount)));
    }

    #[test]
    fn test_get_quote_negative_amount_fails() {
        let (env, _admin, client) = setup();
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in,
            token_out,
            amount_in: -5000,
        };

        let result = client.try_get_quote(&request);
        assert_eq!(result, Err(Ok(QuoteError::InvalidAmount)));
    }

    #[test]
    fn test_get_quote_max_amount_in_overflows() {
        let (env, _admin, client) = setup(); // default fee_bps = 100
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in,
            token_out,
            amount_in: i128::MAX,
        };

        // amount_in * fee_bps overflows i128 before the division by 10000 can
        // bring it back down, so the quote must fail rather than silently
        // falling back to a zero fee (which would bypass the fee entirely).
        let result = client.try_get_quote(&request);
        assert_eq!(result, Err(Ok(QuoteError::ArithmeticOverflow)));
    }

    #[test]
    fn test_get_quote_rounds_fee_down_to_zero() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &1); // 0.01%

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route,
            token_in,
            token_out,
            amount_in: 1,
        };

        let response = client.get_quote(&request);
        // 1 * 1 / 10000 truncates to 0: the fee rounds down and the full
        // amount passes through.
        assert_eq!(response.fee_amount, 0);
        assert_eq!(response.amount_out, 1);
    }

    #[test]
    fn test_get_quote_with_explicit_zero_fee() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &0);

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let amount_in = 1_000_000;
        let request = QuoteRequest {
            route,
            token_in,
            token_out,
            amount_in,
        };

        let response = client.get_quote(&request);
        assert_eq!(response.fee_amount, 0);
        assert_eq!(response.amount_out, amount_in);
    }

    #[test]
    fn test_get_quote_full_fee_takes_entire_amount() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &10000); // 100%

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route,
            token_in,
            token_out,
            amount_in: 10000,
        };

        let response = client.get_quote(&request);
        assert_eq!(response.fee_amount, 10000);
        assert_eq!(response.amount_out, 0);
    }

    #[test]
    fn test_get_quote_near_full_fee() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &9999); // 99.99%

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let request = QuoteRequest {
            route,
            token_in,
            token_out,
            amount_in: 10000,
        };

        let response = client.get_quote(&request);
        assert_eq!(response.fee_amount, 9999);
        assert_eq!(response.amount_out, 10000 / 10000);
    }

    #[test]
    fn test_get_quotes_fails_entirely_when_one_request_overflows() {
        let (env, _admin, client) = setup();
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "sushiswap"),
            token_in,
            token_out,
            amount_in: i128::MAX,
        });

        // A batch must not silently return partial/incorrect results when one
        // quote in it overflows — the whole call should fail.
        let result = client.try_get_quotes(&requests);
        assert_eq!(result, Err(Ok(QuoteError::ArithmeticOverflow)));
    }

    #[test]
    fn test_get_quotes_multiple_routes() {
        let (env, admin, client) = setup();

        // Set different fees for different routes
        let route1 = String::from_str(&env, "uniswap");
        let route2 = String::from_str(&env, "sushiswap");
        client.set_route_fee(&admin, &route1, &100); // 1%
        client.set_route_fee(&admin, &route2, &30); // 0.3%

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: route1.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route2.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });

        let responses = client.get_quotes(&requests);
        assert_eq!(responses.len(), 2);

        let resp1 = responses.get(0).unwrap();
        assert_eq!(resp1.route, route1);
        assert_eq!(resp1.amount_out, 9900); // 1% fee

        let resp2 = responses.get(1).unwrap();
        assert_eq!(resp2.route, route2);
        assert_eq!(resp2.amount_out, 9970); // 0.3% fee
    }

    #[test]
    fn test_get_quotes_empty_fails() {
        let (env, _admin, client) = setup();
        let requests = Vec::new(&env);
        let result = client.try_get_quotes(&requests);
        assert_eq!(result, Err(Ok(QuoteError::NoQuotesProvided)));
    }

    #[test]
    fn test_get_best_quote() {
        let (env, admin, client) = setup();

        // Set different fees for different routes
        let route1 = String::from_str(&env, "uniswap");
        let route2 = String::from_str(&env, "sushiswap");
        let route3 = String::from_str(&env, "pancakeswap");
        client.set_route_fee(&admin, &route1, &100); // 1%
        client.set_route_fee(&admin, &route2, &30); // 0.3% - best
        client.set_route_fee(&admin, &route3, &50); // 0.5%

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: route1.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route2.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route3.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });

        let best = client.get_best_quote(&requests);
        assert_eq!(best.route, route2); // sushiswap has lowest fee
        assert_eq!(best.amount_out, 9970); // Best output
        assert_eq!(best.fee_bps, 30);
    }

    #[test]
    fn test_get_best_quote_tie_breaks_to_first_route() {
        let (env, admin, client) = setup();

        let route1 = String::from_str(&env, "route-a");
        let route2 = String::from_str(&env, "route-b");
        // Set identical fees so amount_out ties
        client.set_route_fee(&admin, &route1, &30);
        client.set_route_fee(&admin, &route2, &30);

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: route1.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route2.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });

        let best = client.get_best_quote(&requests);
        // First encountered route wins tie
        assert_eq!(best.route, route1);
        assert_eq!(best.amount_out, 9970);
        assert_eq!(best.fee_bps, 30);

        // When order is reversed, route2 should win
        let mut reversed_requests = Vec::new(&env);
        reversed_requests.push_back(QuoteRequest {
            route: route2.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        reversed_requests.push_back(QuoteRequest {
            route: route1.clone(),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });

        let best_reversed = client.get_best_quote(&reversed_requests);
        assert_eq!(best_reversed.route, route2);
        assert_eq!(best_reversed.amount_out, 9970);
        assert_eq!(best_reversed.fee_bps, 30);
    }

    #[test]
    fn test_get_best_quote_empty_fails() {
        let (env, _admin, client) = setup();
        let requests = Vec::new(&env);
        let result = client.try_get_best_quote(&requests);
        assert_eq!(result, Err(Ok(QuoteError::NoQuotesProvided)));
    }

    #[test]
    fn test_get_best_quote_rejects_mismatched_token_out() {
        // Issue #1622 regression test: comparing amount_out across requests
        // for different token_out is meaningless (e.g. 100 USDC vs 90 XLM),
        // so get_best_quote must reject it rather than silently pick one.
        let (env, admin, client) = setup();
        let route1 = String::from_str(&env, "route-a");
        let route2 = String::from_str(&env, "route-b");
        client.set_route_fee(&admin, &route1, &30);
        client.set_route_fee(&admin, &route2, &30);

        let token_in = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: route1,
            token_in: token_in.clone(),
            token_out: Address::generate(&env),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route2,
            token_in,
            token_out: Address::generate(&env), // different token_out
            amount_in: 10000,
        });

        let result = client.try_get_best_quote(&requests);
        assert_eq!(result, Err(Ok(QuoteError::MismatchedRequests)));
    }

    #[test]
    fn test_get_best_quote_rejects_mismatched_amount_in() {
        let (env, admin, client) = setup();
        let route1 = String::from_str(&env, "route-a");
        let route2 = String::from_str(&env, "route-b");
        client.set_route_fee(&admin, &route1, &30);
        client.set_route_fee(&admin, &route2, &30);

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: route1,
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route2,
            token_in,
            token_out,
            amount_in: 10, // different amount_in
        });

        let result = client.try_get_best_quote(&requests);
        assert_eq!(result, Err(Ok(QuoteError::MismatchedRequests)));
    }

    #[test]
    fn test_get_quotes_sorted_rejects_mismatched_requests() {
        let (env, admin, client) = setup();
        let route1 = String::from_str(&env, "route-a");
        let route2 = String::from_str(&env, "route-b");
        client.set_route_fee(&admin, &route1, &30);
        client.set_route_fee(&admin, &route2, &30);

        let token_in = Address::generate(&env);

        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: route1,
            token_in: token_in.clone(),
            token_out: Address::generate(&env),
            amount_in: 10000,
        });
        requests.push_back(QuoteRequest {
            route: route2,
            token_in,
            token_out: Address::generate(&env), // different token_out
            amount_in: 10000,
        });

        let result = client.try_get_quotes_sorted(&requests);
        assert_eq!(result, Err(Ok(QuoteError::MismatchedRequests)));
    }

    #[test]
    fn test_set_default_fee() {
        let (_env, admin, client) = setup();
        client.set_default_fee(&admin, &200); // 2%
        assert_eq!(client.get_default_fee(), 200);
    }

    #[test]
    fn test_set_default_fee_invalid_fails() {
        let (_env, admin, client) = setup();
        let result = client.try_set_default_fee(&admin, &10001);
        assert_eq!(result, Err(Ok(QuoteError::InvalidFeeBps)));
    }

    #[test]
    fn test_transfer_admin() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        assert_eq!(client.admin(), new_admin);
    }

    #[test]
    fn test_unauthorized_set_route_fee_fails() {
        let (env, _admin, client) = setup();
        let unauthorized = Address::generate(&env);
        let route = String::from_str(&env, "uniswap");
        let result = client.try_set_route_fee(&unauthorized, &route, &50);
        assert_eq!(result, Err(Ok(QuoteError::Unauthorized)));
    }

    #[test]
    fn test_unauthorized_set_default_fee_fails() {
        let (env, _admin, client) = setup();
        let unauthorized = Address::generate(&env);
        let result = client.try_set_default_fee(&unauthorized, &200);
        assert_eq!(result, Err(Ok(QuoteError::Unauthorized)));
    }

    #[test]
    fn test_unauthorized_set_route_fee_tiers_fails() {
        let (env, _admin, client) = setup();
        let unauthorized = Address::generate(&env);
        let route = String::from_str(&env, "uniswap");
        let tiers = Vec::new(&env);
        let result = client.try_set_route_fee_tiers(&unauthorized, &route, &tiers);
        assert_eq!(result, Err(Ok(QuoteError::Unauthorized)));
    }

    #[test]
    fn test_set_route_fee_tiers_rejects_negative_min_amount() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: -1,
                fee_bps: 50,
            },
        ];
        let result = client.try_set_route_fee_tiers(&admin, &route, &tiers);
        assert_eq!(result, Err(Ok(QuoteError::InvalidFeeTier)));
    }

    #[test]
    fn test_set_route_fee_tiers_rejects_duplicate_min_amount() {
        // (#1621) Two tiers with the same min_amount must be rejected instead
        // of silently letting the later one win.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 1000,
                fee_bps: 50,
            },
            FeeTier {
                min_amount: 1000,
                fee_bps: 10,
            },
        ];
        let result = client.try_set_route_fee_tiers(&admin, &route, &tiers);
        assert_eq!(result, Err(Ok(QuoteError::InvalidFeeTier)));
    }

    #[test]
    fn test_set_route_fee_tiers_rejects_fee_bps_over_max() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 0,
                fee_bps: 10001,
            },
        ];
        let result = client.try_set_route_fee_tiers(&admin, &route, &tiers);
        assert_eq!(result, Err(Ok(QuoteError::InvalidFeeBps)));
    }

    #[test]
    fn test_unauthorized_transfer_admin_fails() {
        let (env, _admin, client) = setup();
        let unauthorized = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_transfer_admin(&unauthorized, &new_admin);
        assert_eq!(result, Err(Ok(QuoteError::Unauthorized)));
    }

    #[test]
    fn test_admin_getter() {
        let (_env, admin, client) = setup();
        assert_eq!(client.admin(), admin);
    }

    #[test]
    fn test_get_all_configured_routes() {
        let (env, admin, client) = setup();
        let uniswap = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &uniswap, &50); // 0.5%
        let sushiswap = String::from_str(&env, "sushiswap");
        client.set_route_fee(&admin, &sushiswap, &10); // 0.1%
        let balancer = String::from_str(&env, "balancer");
        client.set_route_fee(&admin, &balancer, &40); // 0.4%
        let aerodrome = String::from_str(&env, "aerodrome");
        client.set_route_fee(&admin, &aerodrome, &50); // 0.5%

        let curve = String::from_str(&env, "curve");
        client.set_route_fee(&admin, &curve, &100); // flat fee: 100 bps
        let mut curve_tiers = Vec::new(&env);
        curve_tiers.push_back(FeeTier {
            min_amount: 1000,
            fee_bps: 25,
        });
        curve_tiers.push_back(FeeTier {
            min_amount: 5000,
            fee_bps: 15,
        });
        client.set_route_fee_tiers(&admin, &curve, &curve_tiers);

        let all_configured_routes = client.get_all_configured_routes();
        assert_eq!(all_configured_routes.len(), 5);
        assert_eq!(
            all_configured_routes.get(0).unwrap().0,
            String::from_str(&env, "uniswap")
        );
        assert_eq!(all_configured_routes.get(0).unwrap().1, 50);
        assert_eq!(
            all_configured_routes.get(1).unwrap().0,
            String::from_str(&env, "sushiswap")
        );
        assert_eq!(all_configured_routes.get(1).unwrap().1, 10);
        assert_eq!(
            all_configured_routes.get(2).unwrap().0,
            String::from_str(&env, "balancer")
        );
        assert_eq!(all_configured_routes.get(2).unwrap().1, 40);
        assert_eq!(
            all_configured_routes.get(3).unwrap().0,
            String::from_str(&env, "aerodrome")
        );
        assert_eq!(all_configured_routes.get(3).unwrap().1, 50);
        assert_eq!(
            all_configured_routes.get(4).unwrap().0,
            String::from_str(&env, "curve")
        );
        // curve's first tier only applies at amount_in >= 1000, so the
        // effective fee at a small amount is the flat fee (100), not the
        // tier's 25 bps. See `test_get_all_configured_routes_tier_min_amount_above_zero`.
        assert_eq!(all_configured_routes.get(4).unwrap().1, 100);
    }

    #[test]
    fn test_get_all_configured_routes_tier_min_amount_above_zero() {
        // Issue #1620 regression test: when a route's lowest fee tier has
        // `min_amount > 0`, `get_all_configured_routes` must report the
        // same fee that `get_quote` would actually charge at the smallest
        // possible amount (amount_in = 1), not the tier's fee_bps.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "curve");
        client.set_route_fee(&admin, &route, &30); // flat/default fee: 30 bps

        let mut tiers = Vec::new(&env);
        tiers.push_back(FeeTier {
            min_amount: 1_000,
            fee_bps: 20,
        });
        client.set_route_fee_tiers(&admin, &route, &tiers);

        let all_configured_routes = client.get_all_configured_routes();
        assert_eq!(all_configured_routes.len(), 1);
        assert_eq!(all_configured_routes.get(0).unwrap().0, route);

        // Must match what get_quote would charge for amount_in = 1.
        let request = QuoteRequest {
            route: route.clone(),
            token_in: Address::generate(&env),
            token_out: Address::generate(&env),
            amount_in: 1,
        };
        let fee_at_small_amount = client.get_quote(&request);
        assert_eq!(all_configured_routes.get(0).unwrap().1, 30);
        assert_eq!(fee_at_small_amount.fee_bps, 30);
        assert_eq!(
            all_configured_routes.get(0).unwrap().1,
            fee_at_small_amount.fee_bps
        );
    }

    #[test]
    fn test_get_all_configured_routes_tier_min_amount_zero_is_reported() {
        // When the lowest tier's min_amount is 0, it always applies, so it
        // is correctly the effective fee at the smallest amount and should
        // still be reported.
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "curve");
        client.set_route_fee(&admin, &route, &30);

        let mut tiers = Vec::new(&env);
        tiers.push_back(FeeTier {
            min_amount: 0,
            fee_bps: 20,
        });
        client.set_route_fee_tiers(&admin, &route, &tiers);

        let all_configured_routes = client.get_all_configured_routes();
        assert_eq!(all_configured_routes.get(0).unwrap().1, 20);
    }

    #[test]
    fn test_get_quotes_sorted_returns_descending_order() {
        let (env, admin, client) = setup();

        let route1 = String::from_str(&env, "uniswap");
        let route2 = String::from_str(&env, "sushiswap");
        let route3 = String::from_str(&env, "pancakeswap");
        client.set_route_fee(&admin, &route1, &100); // 1%   -> out 9900
        client.set_route_fee(&admin, &route2, &30); // 0.3% -> out 9970 (best)
        client.set_route_fee(&admin, &route3, &50); // 0.5% -> out 9950

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let mut requests = Vec::new(&env);
        for route in [&route1, &route2, &route3] {
            requests.push_back(QuoteRequest {
                route: route.clone(),
                token_in: token_in.clone(),
                token_out: token_out.clone(),
                amount_in: 10000,
            });
        }

        let sorted = client.get_quotes_sorted(&requests);
        assert_eq!(sorted.len(), 3);
        assert_eq!(sorted.get(0).unwrap().amount_out, 9970); // sushiswap
        assert_eq!(sorted.get(1).unwrap().amount_out, 9950); // pancakeswap
        assert_eq!(sorted.get(2).unwrap().amount_out, 9900); // uniswap
    }

    #[test]
    fn test_get_quotes_sorted_skips_invalid_quotes() {
        let (env, _admin, client) = setup();

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let mut requests = Vec::new(&env);
        // Valid request
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 10000,
        });
        // Invalid request (amount_in <= 0) — should be skipped
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "sushiswap"),
            token_in: token_in.clone(),
            token_out: token_out.clone(),
            amount_in: 0,
        });
        // Another invalid request (overflow) — should be skipped
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "pancakeswap"),
            token_in,
            token_out,
            amount_in: i128::MAX,
        });

        let sorted = client.get_quotes_sorted(&requests);
        assert_eq!(sorted.len(), 1);
        assert_eq!(
            sorted.get(0).unwrap().route,
            String::from_str(&env, "uniswap")
        );
    }

    #[test]
    fn test_get_quotes_sorted_empty_fails() {
        let (env, _admin, client) = setup();
        let requests = Vec::new(&env);
        let result = client.try_get_quotes_sorted(&requests);
        assert_eq!(result, Err(Ok(QuoteError::NoQuotesProvided)));
    }

    #[test]
    fn test_get_quotes_sorted_all_invalid_returns_empty() {
        let (env, _admin, client) = setup();
        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in,
            token_out,
            amount_in: -1,
        });

        let sorted = client.get_quotes_sorted(&requests);
        assert_eq!(sorted.len(), 0);
    }

    // ── Event emission tests (#1092) ──────────────────────────────────────────

    #[test]
    fn test_set_default_fee_emits_event() {
        let (env, admin, client) = setup();
        client.set_default_fee(&admin, &200);

        let events = env.events().all();
        let last = events.last().unwrap();

        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(
            topic,
            Symbol::new(&env, router_common::EVENT_DEFAULT_FEE_UPDATED)
        );

        let emitted_fee: u32 = last.2.into_val(&env);
        assert_eq!(emitted_fee, 200);
    }

    #[test]
    fn test_set_route_fee_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &150);

        let events = env.events().all();
        let last = events.last().unwrap();

        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, router_common::EVENT_ROUTE_FEE_SET));

        let (emitted_route, emitted_fee): (String, u32) = last.2.into_val(&env);
        assert_eq!(emitted_route, route);
        assert_eq!(emitted_fee, 150);
    }

    // ── MAX_TRACKED_ROUTES coverage (#1090) ───────────────────────────────────

    #[test]
    fn test_set_route_fee_rejects_route_beyond_max_tracked_routes() {
        let (env, admin, client) = setup();
        // See test_set_route_fee_allows_updating_existing_route_at_max_tracked_routes:
        // MAX_TRACKED_ROUTES sequential calls exceed the default per-test budget.
        env.budget().reset_unlimited();

        for i in 0..MAX_TRACKED_ROUTES {
            let route = String::from_str(&env, &format!("route-{}", i));
            client.set_route_fee(&admin, &route, &10);
        }

        let one_too_many = String::from_str(&env, "one-too-many");
        let result = client.try_set_route_fee(&admin, &one_too_many, &10);
        assert_eq!(result, Err(Ok(QuoteError::TooManyRoutes)));
    }

    /// Re-configuring an already-tracked route must not count against the
    /// MAX_TRACKED_ROUTES limit, since track_configured_route only pushes
    /// when the route is not already present in the index.
    #[test]
    fn test_set_route_fee_allows_updating_existing_route_at_max_tracked_routes() {
        let (env, admin, client) = setup();
        // MAX_TRACKED_ROUTES (500) sequential calls exceed the default test
        // budget, which models mainnet resource limits per invocation, not
        // per test; this loop makes that many separate invocations.
        env.budget().reset_unlimited();

        for i in 0..MAX_TRACKED_ROUTES {
            let route = String::from_str(&env, &format!("route-{}", i));
            client.set_route_fee(&admin, &route, &10);
        }

        let existing = String::from_str(&env, "route-0");
        client.set_route_fee(&admin, &existing, &20);
        assert_eq!(client.get_route_fee(&existing), 20);
    }

    #[test]
    fn test_set_route_fee_tiers_rejects_route_beyond_max_tracked_routes() {
        let (env, admin, client) = setup();
        env.budget().reset_unlimited();

        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 0,
                fee_bps: 10,
            },
        ];

        for i in 0..MAX_TRACKED_ROUTES {
            let route = String::from_str(&env, &format!("route-{}", i));
            client.set_route_fee_tiers(&admin, &route, &tiers);
        }

        let one_too_many = String::from_str(&env, "one-too-many");
        let result = client.try_set_route_fee_tiers(&admin, &one_too_many, &tiers);
        assert_eq!(result, Err(Ok(QuoteError::TooManyRoutes)));
    }

    // ── Issue #1343: MAX_FEE_TIERS_PER_ROUTE coverage ──────────────────────────

    #[test]
    fn test_set_route_fee_tiers_rejects_more_than_max_tiers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // Create 101 tiers — should exceed MAX_FEE_TIERS_PER_ROUTE (100)
        let mut tiers = Vec::new(&env);
        for i in 0..101 {
            tiers.push_back(FeeTier {
                min_amount: i as i128 * 1000,
                fee_bps: 10,
            });
        }

        let result = client.try_set_route_fee_tiers(&admin, &route, &tiers);
        assert_eq!(result, Err(Ok(QuoteError::TooManyTiers)));
    }

    #[test]
    fn test_set_route_fee_tiers_allows_exactly_max_tiers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // Create exactly 100 tiers — should be accepted (at the limit)
        let mut tiers = Vec::new(&env);
        for i in 0..100 {
            tiers.push_back(FeeTier {
                min_amount: i as i128 * 1000,
                fee_bps: 10,
            });
        }

        client.set_route_fee_tiers(&admin, &route, &tiers);
        let retrieved_tiers = client.get_route_fee_tiers(&route);
        assert_eq!(retrieved_tiers.len(), 100);
    }

    // ── Issue #1344: unset_route_fee test coverage ─────────────────────────────

    #[test]
    fn test_unset_route_fee_reverts_to_default() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // Set a custom fee
        client.set_route_fee(&admin, &route, &50);
        assert_eq!(client.get_route_fee(&route), 50);

        // Unset the fee — should revert to default (100)
        client.unset_route_fee(&admin, &route);
        assert_eq!(client.get_route_fee(&route), 100);
    }

    #[test]
    fn test_unset_route_fee_clears_fee_tiers() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // Set tiered fees
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 0,
                fee_bps: 50,
            },
            FeeTier {
                min_amount: 10000,
                fee_bps: 30,
            },
        ];
        client.set_route_fee_tiers(&admin, &route, &tiers);
        assert_eq!(client.get_route_fee_tiers(&route).len(), 2);

        // Unset the fee — should clear tiered config (regression test for #1183)
        client.unset_route_fee(&admin, &route);
        assert_eq!(client.get_route_fee_tiers(&route).len(), 0);
        // Verify fee reverts to default
        assert_eq!(client.get_route_fee(&route), 100);
    }

    #[test]
    fn test_unauthorized_unset_route_fee_fails() {
        let (env, admin, client) = setup();
        let unauthorized = Address::generate(&env);
        let route = String::from_str(&env, "uniswap");

        // Set a custom fee first
        client.set_route_fee(&admin, &route, &50);

        // Attempt to unset with unauthorized caller
        let result = client.try_unset_route_fee(&unauthorized, &route);
        assert_eq!(result, Err(Ok(QuoteError::Unauthorized)));

        // Verify fee is still custom (unchanged)
        assert_eq!(client.get_route_fee(&route), 50);
    }

    #[test]
    fn test_unset_route_fee_emits_event() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");

        // Set a custom fee first
        client.set_route_fee(&admin, &route, &50);

        // Unset the fee
        client.unset_route_fee(&admin, &route);

        // Verify event emission
        let events = env.events().all();
        let (_, _, data) = events
            .iter()
            .rev()
            .find(|(_, topics, _)| {
                topics
                    .get(0)
                    .map(|v| {
                        Symbol::from_val(&env, &v)
                            == Symbol::new(&env, router_common::EVENT_ROUTE_FEE_UNSET)
                    })
                    .unwrap_or(false)
            })
            .expect("route_fee_unset event not found");

        let emitted_route: String = data.into_val(&env);
        assert_eq!(emitted_route, route);
    }

    // ── get_quotes_sorted on an uninitialized contract (#1442) ────────────────

    #[test]
    fn test_get_quotes_sorted_uninitialized_returns_not_initialized() {
        // Issue #1442: on an uninitialized contract every per-request
        // get_quote call fails with NotInitialized internally, which
        // get_quotes_sorted used to silently skip, returning Ok(vec![]) —
        // indistinguishable from "no valid routes". It must instead
        // propagate NotInitialized, matching get_quotes / get_best_quote.
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterQuote);
        let client = RouterQuoteClient::new(&env, &contract_id);

        let token_in = Address::generate(&env);
        let token_out = Address::generate(&env);
        let mut requests = Vec::new(&env);
        requests.push_back(QuoteRequest {
            route: String::from_str(&env, "uniswap"),
            token_in,
            token_out,
            amount_in: 10000,
        });

        let result = client.try_get_quotes_sorted(&requests);
        assert_eq!(result, Err(Ok(QuoteError::NotInitialized)));
    }

    // ── Issue #1619: unset_route_fee must release its ConfiguredRoutes slot ───

    #[test]
    fn test_unset_route_fee_removes_route_from_configured_routes() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        client.set_route_fee(&admin, &route, &30);

        assert!(client
            .get_all_configured_routes()
            .iter()
            .any(|(r, _)| r == route));

        client.unset_route_fee(&admin, &route);

        assert!(
            !client
                .get_all_configured_routes()
                .iter()
                .any(|(r, _)| r == route),
            "an unset route must not still be reported as configured"
        );
    }

    /// Clearing a route's only remaining fee tiers (with no flat RouteFee
    /// left either) must also free its ConfiguredRoutes slot.
    #[test]
    fn test_set_route_fee_tiers_with_empty_vec_removes_route_from_configured_routes() {
        let (env, admin, client) = setup();
        let route = String::from_str(&env, "uniswap");
        let tiers = vec![
            &env,
            FeeTier {
                min_amount: 0,
                fee_bps: 10,
            },
        ];
        client.set_route_fee_tiers(&admin, &route, &tiers);

        assert!(client
            .get_all_configured_routes()
            .iter()
            .any(|(r, _)| r == route));

        let empty: Vec<FeeTier> = Vec::new(&env);
        client.set_route_fee_tiers(&admin, &route, &empty);

        assert!(
            !client
                .get_all_configured_routes()
                .iter()
                .any(|(r, _)| r == route),
            "clearing a route's only fee configuration must release its ConfiguredRoutes slot"
        );
    }

    /// Reproduces the issue's exact scenario: fill the index to
    /// MAX_TRACKED_ROUTES, unset one, then confirm a brand new route can
    /// still be configured instead of permanently failing with
    /// TooManyRoutes.
    #[test]
    fn test_unset_route_fee_frees_a_slot_at_max_tracked_routes() {
        let (env, admin, client) = setup();
        env.budget().reset_unlimited();

        for i in 0..MAX_TRACKED_ROUTES {
            let route = String::from_str(&env, &format!("route-{}", i));
            client.set_route_fee(&admin, &route, &10);
        }

        let blocked = String::from_str(&env, "one-too-many");
        assert_eq!(
            client.try_set_route_fee(&admin, &blocked, &10),
            Err(Ok(QuoteError::TooManyRoutes))
        );

        let freed = String::from_str(&env, "route-0");
        client.unset_route_fee(&admin, &freed);

        let new_route = String::from_str(&env, "brand-new-route");
        let result = client.try_set_route_fee(&admin, &new_route, &10);
        assert!(
            result.is_ok(),
            "unsetting a route at MAX_TRACKED_ROUTES must free its slot for a new route"
        );
    }
}
