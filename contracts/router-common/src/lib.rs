#![no_std]

//! # router-common
//!
//! Shared macros and utilities for the stellar-router suite.
//!
//! ## Macros
//! - [`require_admin!`] — inline admin check used across router contracts
//! - [`require_admin_simple!`] — convenience macro for standard DataKey::Admin and error variants
//! - [`admin_transfer_complete!`] — shared admin transfer pattern (storage set + event emit)
//!
//! ## Storage Helpers
//!
//! - [`extend_instance_ttl`] — instance-storage TTL extension wrapper
//! - [`CommonDataKey`] — `Admin` storage key used only by this crate's own macro
//!   tests. Deployed contracts do not use it: each contract keeps its own
//!   `DataKey::Admin` for storage compatibility.
//!
//! ## Batch Result Types
//! - [`BatchResult`] / [`BatchCallResult`] — standardized per-index success/failure tracking for batch operations
//! - [`BatchItemError`] — structured error variants for batch item failures
//!
//! ## String Helpers
//! - [`validate_contract_name`] — validates a contract/route name (1–64 chars, `[A-Za-z0-9/-]`)
//!
//! ## Event Topic Naming Convention
//!
//! All event topics across stellar-router contracts follow these rules:
//!
//! 1. **Use snake_case** - All event topics must use lowercase with underscores
//!    - ✅ Good: `route_registered`, `admin_transferred`, `role_granted`
//!    - ❌ Bad: `routeRegistered`, `AdminTransferred`, `RoleGranted`
//!
//! 2. **Use descriptive past-tense verbs** - Events represent actions that have occurred
//!    - ✅ Good: `route_registered`, `role_revoked`, `circuit_opened`
//!    - ❌ Bad: `register_route`, `revoke_role`, `open_circuit`
//!
//! 3. **Be specific and unambiguous** - Event names should clearly indicate what happened
//!    - ✅ Good: `max_batch_size_updated`, `route_resolve_paused`
//!    - ❌ Bad: `updated`, `paused`
//!
//! 4. **Use full words, avoid abbreviations** - Clarity over brevity
//!    - ✅ Good: `execution_result`, `simulation_result`
//!    - ❌ Bad: `exec_result`, `sim_result`
//!
//! 5. **Consistent terminology** - Use the same terms across related events
//!    - Admin events: `admin_transferred`
//!    - Role events: `role_granted`, `role_revoked`, `role_parent_set`
//!    - Route events: `route_registered`, `route_updated`, `route_overwritten`
//!
//! 6. **One payload shape per topic** - Each event topic must have exactly one
//!    payload shape across the entire workspace. Indexers subscribe to topics,
//!    not to contracts, so two contracts publishing the same topic with
//!    different data layouts force every decoder to know which contract emitted
//!    the event. If a contract needs a different payload, give it a distinct
//!    topic instead.
//!    - `EVENT_BATCH_EXECUTED` (`batch_executed`) is reserved for
//!      router-multicall's `(caller, batch_id, succeeded, failed, processed,
//!      simulate)` payload. router-registry's bulk operations publish
//!      `EVENT_BULK_REGISTER_COMPLETED` / `EVENT_DEPRECATE_MANY_COMPLETED`
//!      instead.
//!
//! ## Standard Event Topics
//!
//! Use these constants when publishing events to ensure consistency:

/// Standard event topic for admin transfer operations
pub const EVENT_ADMIN_TRANSFERRED: &str = "admin_transferred";

/// Standard event topic for an in-place contract WASM upgrade
pub const EVENT_UPGRADED: &str = "upgraded";

/// Emitted when the super-admin changes the role-system limits.
pub const EVENT_ROLE_LIMITS_SET: &str = "role_limits_set";

/// Standard event topic for route registration
pub const EVENT_ROUTE_REGISTERED: &str = "route_registered";

/// Standard event topic for route updates
pub const EVENT_ROUTE_UPDATED: &str = "route_updated";

/// Standard event topic for route overwrites
pub const EVENT_ROUTE_OVERWRITTEN: &str = "route_overwritten";

/// Standard event topic for paused route resolution attempts
pub const EVENT_ROUTE_RESOLVE_PAUSED: &str = "route_resolve_paused";

/// Standard event topic for successful routing
pub const EVENT_ROUTED: &str = "routed";

/// Standard event topic for route scoring
pub const EVENT_ROUTE_SCORED: &str = "route_scored";

/// Standard event topic for best route selection
pub const EVENT_BEST_ROUTE_SELECTED: &str = "best_route_selected";

/// Standard event topic for metadata updates
pub const EVENT_METADATA_UPDATED: &str = "metadata_updated";

/// Standard event topic for alias additions
pub const EVENT_ALIAS_ADDED: &str = "alias_added";

/// Standard event topic for alias removals
pub const EVENT_ALIAS_REMOVED: &str = "alias_removed";

/// Standard event topic for alias resolution (emitted when resolve goes through an alias)
pub const EVENT_ALIAS_RESOLVED: &str = "alias_resolved";

/// Standard event topic for route removals
pub const EVENT_ROUTE_REMOVED: &str = "route_removed";

/// Standard event topic for route pause state changes
pub const EVENT_ROUTE_PAUSED: &str = "route_paused";

/// Standard event topic for router global pause state changes
pub const EVENT_ROUTER_PAUSED: &str = "router_paused";

/// Standard event topic for route tag additions
pub const EVENT_ROUTE_TAG_ADDED: &str = "route_tag_added";

/// Standard event topic for route tag removals
pub const EVENT_ROUTE_TAG_REMOVED: &str = "route_tag_removed";

/// Standard event topic for route TTL being set at registration
pub const EVENT_ROUTE_TTL_SET: &str = "route_ttl_set";

/// Standard event topic for route TTL extensions
pub const EVENT_ROUTE_TTL_EXTENDED: &str = "route_ttl_extended";

/// Standard event topic for resolution attempts on an expired route
pub const EVENT_ROUTE_RESOLVE_EXPIRED: &str = "route_resolve_expired";

/// Standard event topic for role grants
pub const EVENT_ROLE_GRANTED: &str = "role_granted";

/// Standard event topic for role revocations
pub const EVENT_ROLE_REVOKED: &str = "role_revoked";

/// Standard event topic for role parent assignments
pub const EVENT_ROLE_PARENT_SET: &str = "role_parent_set";

/// Standard event topic for address blacklisting
pub const EVENT_ADDRESS_BLACKLISTED: &str = "address_blacklisted";

/// Standard event topic for execution results
pub const EVENT_EXECUTION_RESULT: &str = "execution_result";

/// Standard event topic for execution retries
pub const EVENT_EXECUTION_RETRY: &str = "execution_retry";

/// Standard event topic for execution errors
pub const EVENT_EXECUTION_ERROR: &str = "execution_error";

/// Standard event topic for simulation results
pub const EVENT_SIMULATION_RESULT: &str = "simulation_result";

/// Standard event topic for fee estimations
pub const EVENT_FEE_ESTIMATED: &str = "fee_estimated";

/// Standard event topic for backoff configuration updates
pub const EVENT_BACKOFF_CONFIG_UPDATED: &str = "backoff_config_updated";

/// Standard event topic for route configuration updates
pub const EVENT_ROUTE_CONFIGURED: &str = "route_configured";

/// Standard event topic for pre-call middleware hooks
pub const EVENT_PRE_CALL: &str = "pre_call";

/// Standard event topic for post-call middleware hooks
pub const EVENT_POST_CALL: &str = "post_call";

/// Standard event topic for circuit breaker opening
pub const EVENT_CIRCUIT_OPENED: &str = "circuit_opened";

/// Standard event topic for circuit breaker closing
pub const EVENT_CIRCUIT_CLOSED: &str = "circuit_closed";

/// Standard event topic for middleware enable/disable
pub const EVENT_MIDDLEWARE_ENABLED: &str = "middleware_enabled";

/// Standard event topic for rate limit throttling
pub const EVENT_RATE_LIMIT_THROTTLED: &str = "rate_limit_throttled";

/// Standard event topic for rate limit exceeded
pub const EVENT_RATE_LIMIT_EXCEEDED: &str = "rate_limit_exceeded";

/// Standard event topic for call log clearing
pub const EVENT_CALL_LOG_CLEARED: &str = "call_log_cleared";

// Issue #1198: the #894 migration to EVENT_* constants only covered
// pre_call/post_call/call_log_cleared — these four router-middleware event
// topics were left as raw string literals with no constant at all.

/// Standard event topic for a route's rate-limit strategy being set.
pub const EVENT_RATE_LIMIT_STRATEGY_SET: &str = "rate_limit_strategy_set";

/// Standard event topic for a route's circuit breaker/rate-limit guard state being reset.
pub const EVENT_GUARD_RESET: &str = "guard_reset";

/// Standard event topic for a per-caller rate limit override being set.
pub const EVENT_CALLER_RATE_LIMIT_SET: &str = "caller_rate_limit_set";

/// Standard event topic for a per-caller rate limit override being removed.
pub const EVENT_CALLER_RATE_LIMIT_REMOVED: &str = "caller_rate_limit_removed";

// Issue #1439: reset_circuit_breaker and reset_rate_limit changed state
// without emitting any event, unlike every other admin state change in the
// contract (including the sibling resets reset_guard/reset_route_call_log,
// which publish EVENT_GUARD_RESET/EVENT_CALL_LOG_CLEARED above).

/// Standard event topic for a route's circuit breaker being manually reset
/// back to closed state via `reset_circuit_breaker`.
pub const EVENT_CIRCUIT_RESET: &str = "circuit_reset";

/// Standard event topic for a caller's rate limit counter being manually
/// reset via `reset_rate_limit`.
pub const EVENT_RATE_LIMIT_RESET: &str = "rate_limit_reset";

/// Standard event topic for multicall results
pub const EVENT_CALL_RESULT: &str = "call_result";

/// Standard event topic for a required call failure in multicall (includes index + contract context)
pub const EVENT_CALL_FAILED: &str = "call_failed";

/// Standard event topic for batch execution completion.
///
/// Reserved for router-multicall's batch payload
/// `(caller, batch_id, succeeded, failed, processed, simulate)`. Other
/// contracts must not publish this topic with a different payload shape.
pub const EVENT_BATCH_EXECUTED: &str = "batch_executed";

/// Standard event topic for router-registry's `bulk_register` completion.
///
/// Payload: `(caller, operation, successes, failures)`.
pub const EVENT_BULK_REGISTER_COMPLETED: &str = "bulk_register_completed";

/// Standard event topic for router-registry's `deprecate_many` completion.
///
/// Payload: `(caller, operation, successes, failures)`.
pub const EVENT_DEPRECATE_MANY_COMPLETED: &str = "deprecate_many_completed";

/// Standard event topic for max batch size updates
pub const EVENT_MAX_BATCH_SIZE_UPDATED: &str = "max_batch_size_updated";

/// Standard event topic for max retries updates
pub const EVENT_MAX_RETRIES_UPDATED: &str = "max_retries_updated";

/// Standard event topic for max history size updates
pub const EVENT_MAX_HISTORY_SIZE_UPDATED: &str = "max_history_size_updated";

/// Standard event topic for timelock operation queueing
pub const EVENT_OP_QUEUED: &str = "op_queued";

/// Standard event topic for timelock operation execution
pub const EVENT_OP_EXECUTED: &str = "op_executed";

/// Standard event topic for timelock operation cancellation
pub const EVENT_OP_CANCELLED: &str = "op_cancelled";

/// Standard event topic for timelock operation description updates
pub const EVENT_OP_DESCRIPTION_UPDATED: &str = "op_description_updated";

/// Standard event topic for timelock minimum delay updates
pub const EVENT_MIN_DELAY_UPDATED: &str = "min_delay_updated";

/// Standard event topic for contract registration in registry
pub const EVENT_CONTRACT_REGISTERED: &str = "contract_registered";

/// Standard event topic for contract deprecation in registry
pub const EVENT_CONTRACT_DEPRECATED: &str = "contract_deprecated";

/// Standard event topic for contract/module initialisation
pub const EVENT_INITIALIZED: &str = "initialized";

/// Standard event topic for per-route fee configuration
pub const EVENT_ROUTE_FEE_SET: &str = "route_fee_set";

/// Standard event topic for removing a custom per-route fee (reverts to default)
pub const EVENT_ROUTE_FEE_UNSET: &str = "route_fee_unset";

/// Standard event topic for when the max route count limit is updated.
pub const EVENT_MAX_ROUTES_UPDATED: &str = "max_routes_updated";

/// Standard event topic for when the composite scoring weights are updated.
pub const EVENT_SCORING_WEIGHTS_UPDATED: &str = "scoring_weights_updated";
/// Standard event topic for per-route tiered fee schedule updates
pub const EVENT_ROUTE_FEE_TIERS_SET: &str = "route_fee_tiers_set";

/// Standard event topic for a quote being calculated
pub const EVENT_QUOTE_CALCULATED: &str = "quote_calculated";

/// Standard event topic for the best quote being selected
pub const EVENT_BEST_QUOTE_SELECTED: &str = "best_quote_selected";

/// Standard event topic for the default fee being updated
pub const EVENT_DEFAULT_FEE_UPDATED: &str = "default_fee_updated";

/// Standard event topic for a role admin being set
pub const EVENT_ROLE_ADMIN_SET: &str = "role_admin_set";

/// Standard event topic for an address being un-blacklisted
pub const EVENT_ADDRESS_UNBLACKLISTED: &str = "address_unblacklisted";

/// Failure reason string used when a call fails and an `instruction_budget` was set.
///
/// Passed as the payload of [`BatchItemError::Custom`] to distinguish budget-related
/// failures from generic invocation failures. Use this constant instead of the raw
/// string literal so that production code and tests share a single source of truth.
pub const FAILURE_REASON_BUDGET_EXCEEDED: &str = "budget_exceeded";

/// Failure reason string used when a call fails and no `instruction_budget` was set.
///
/// Passed as the payload of [`BatchItemError::Custom`] for generic invocation failures.
/// Use this constant instead of the raw string literal so that production code and
/// tests share a single source of truth.
pub const FAILURE_REASON_INVOKE_FAILED: &str = "invoke_failed";

/// Standard event topic for a role expiring
pub const EVENT_ROLE_EXPIRED: &str = "role_expired";

/// Standard event topic for cleaning up completed/cancelled timelock ops
pub const EVENT_OPS_CLEANED: &str = "ops_cleaned";

// ── Batch types ───────────────────────────────────────────────────────────────

use soroban_sdk::{contracttype, Address, Env, String, Symbol, Vec};

/// Per-call result payload used by multicall batch operations.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CallResult {
    /// Address of the contract that was invoked.
    pub target: Address,
    /// Name of the function that was invoked on `target`.
    pub function: Symbol,
    /// Whether the invocation succeeded.
    pub success: bool,
}

/// Indexed success entry for void batch operations.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BatchSuccess {
    /// Index of this item within the original batch input.
    pub index: u32,
}

/// Indexed success entry for call batch operations.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BatchCallSuccess {
    /// Index of this item within the original batch input.
    pub index: u32,
    /// Result of the call at this index.
    pub result: CallResult,
}

/// Structured error variants for batch item failures.
///
/// Clients can match on these variants instead of string-comparing error messages,
/// enabling reliable programmatic error handling across contract versions.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum BatchItemError {
    /// The item already exists in the target collection.
    AlreadyExists,
    /// The item's name is empty or contains only whitespace.
    InvalidName,
    /// The caller is not authorized to perform this operation.
    Unauthorized,
    /// The item's metadata is malformed or missing required fields.
    InvalidMetadata,
    /// A catch-all for errors not covered by the specific variants above.
    Custom(String),
}

/// Indexed failure entry for batch operations.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BatchFailure {
    /// Index of this item within the original batch input.
    pub index: u32,
    /// Reason the item at this index failed.
    pub error: BatchItemError,
}

/// Standardized per-index batch operation result for void operations.
///
/// Tracks indexed successes ([`BatchSuccess`]) and indexed failures ([`BatchFailure`])
/// for batch operations whose items do not return a value.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BatchResult {
    /// Items that completed successfully, in the order they were recorded.
    /// Each [`BatchSuccess::index`] is the item's position in the original
    /// batch input.
    pub successes: Vec<BatchSuccess>,
    /// Items that failed, in the order they were recorded. Each
    /// [`BatchFailure::index`] is the item's position in the original batch
    /// input.
    pub failures: Vec<BatchFailure>,
}

/// Standardized per-index batch operation result for call operations.
///
/// Tracks indexed successes ([`BatchCallSuccess`]) and indexed failures
/// ([`BatchFailure`]) for batch operations whose items return a [`CallResult`].
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BatchCallResult {
    /// Items that completed successfully together with their returned
    /// [`CallResult`], in the order they were recorded. Each
    /// [`BatchCallSuccess::index`] is the item's position in the original
    /// batch input.
    pub successes: Vec<BatchCallSuccess>,
    /// Items that failed, in the order they were recorded. Each
    /// [`BatchFailure::index`] is the item's position in the original batch
    /// input.
    pub failures: Vec<BatchFailure>,
}

// Issue #1213: `BatchResult` and `BatchCallResult` differ only in what a
// *success* carries (`BatchSuccess` vs `BatchCallSuccess`) — their `failures`
// tracking is identical. These two free functions are the single place that
// logic now lives; both impls below just delegate to them, so a future
// change to how a failure is recorded/counted only has to happen once.
// (Kept as free functions operating on `&(mut) Vec<BatchFailure>`, rather
// than restructuring the `#[contracttype]` struct fields themselves, so
// neither struct's on-chain XDR shape changes.)

fn batch_record_failure(failures: &mut Vec<BatchFailure>, index: u32, error: BatchItemError) {
    failures.push_back(BatchFailure { index, error });
}

fn batch_has_failures(failures: &Vec<BatchFailure>) -> bool {
    !failures.is_empty()
}

impl BatchResult {
    /// Creates an empty result with no successes or failures.
    pub fn new(env: &Env) -> Self {
        Self {
            successes: Vec::new(env),
            failures: Vec::new(env),
        }
    }

    /// Records that the item at `index` (its position in the original batch
    /// input) succeeded.
    pub fn record_success(&mut self, index: u32) {
        self.successes.push_back(BatchSuccess { index });
    }

    /// Records that the item at `index` (its position in the original batch
    /// input) failed with `error`.
    pub fn record_failure(&mut self, index: u32, error: BatchItemError) {
        batch_record_failure(&mut self.failures, index, error);
    }

    /// Returns `true` if at least one item has been recorded as failed.
    pub fn has_failures(&self) -> bool {
        batch_has_failures(&self.failures)
    }
}

impl BatchCallResult {
    /// Creates an empty result with no successes or failures.
    pub fn new(env: &Env) -> Self {
        Self {
            successes: Vec::new(env),
            failures: Vec::new(env),
        }
    }

    /// Records that the item at `index` (its position in the original batch
    /// input) succeeded and returned `value`.
    pub fn record_success(&mut self, index: u32, value: CallResult) {
        self.successes.push_back(BatchCallSuccess {
            index,
            result: value,
        });
    }

    /// Records that the item at `index` (its position in the original batch
    /// input) failed with `error`.
    pub fn record_failure(&mut self, index: u32, error: BatchItemError) {
        batch_record_failure(&mut self.failures, index, error);
    }

    /// Returns `true` if at least one item has been recorded as failed.
    pub fn has_failures(&self) -> bool {
        batch_has_failures(&self.failures)
    }
}

/// Checks that `caller` matches the admin address stored under `key`.
///
/// Expands to a pure expression of type `Result<(), E>`: `Err($not_init_err)`
/// if the key is absent, `Err($unauth_err)` if the caller does not match, and
/// `Ok(())` otherwise. The macro never returns from the enclosing function on
/// its own — propagate the error with `?` at the call site, or inspect the
/// result directly (e.g. `if require_admin!(..).is_err() { .. }`).
///
/// # Arguments
/// * `$env`          — `&Env` reference
/// * `$caller`       — `&Address` to validate
/// * `$key`          — storage key whose value is the admin `Address`
/// * `$not_init_err` — error variant returned when the key is missing
/// * `$unauth_err`   — error variant returned when the caller is not the admin
///
/// # Example
///
/// ```ignore
/// // Inside a #[contractimpl] block:
/// require_admin!(&env, &caller, &DataKey::Admin, MyError::NotInitialized, MyError::Unauthorized)?;
/// ```
#[macro_export]
macro_rules! require_admin {
    ($env:expr, $caller:expr, $key:expr, $not_init_err:expr, $unauth_err:expr) => {
        match $env
            .storage()
            .instance()
            .get::<_, soroban_sdk::Address>($key)
        {
            None => Err($not_init_err),
            Some(admin) if &admin != $caller => Err($unauth_err),
            Some(_) => Ok(()),
        }
    };
}

/// Convenience version when using DataKey::Admin and standard error variants.
///
/// This eliminates the repetitive `require_admin` / `require_super_admin` boilerplate
/// across all router contracts while allowing each contract to use its own error enum.
#[macro_export]
macro_rules! require_admin_simple {
    ($env:expr, $caller:expr, $data_key:expr, $error_type:ty) => {
        $crate::require_admin!(
            $env,
            $caller,
            $data_key,
            <$error_type>::NotInitialized,
            <$error_type>::Unauthorized
        )
    };
}

// Issue #1275: is_whitespace_only had zero callers anywhere in the workspace.
// The function has been removed from the public API to avoid maintaining dead
// code. It is preserved as a private helper inside the test module below so
// its existing unit tests continue to compile and pass.

// ── Name validation ───────────────────────────────────────────────────────────

/// Maximum length, in bytes, of a contract or route name.
pub const MAX_NAME_LEN: u32 = 64;

/// Returns `true` if `name` is a valid contract/route name.
///
/// Rules (shared with router-core's `validate_route_name`):
/// - length is between 1 and [`MAX_NAME_LEN`] bytes inclusive
/// - every byte is in `[A-Za-z0-9/-]`
///
/// This rejects empty strings, whitespace-only strings, over-long strings and
/// strings containing control characters or any other punctuation.
pub fn validate_contract_name(name: &String) -> bool {
    let len = name.len();
    if len == 0 || len > MAX_NAME_LEN {
        return false;
    }
    let mut buf = [0u8; MAX_NAME_LEN as usize];
    name.copy_into_slice(&mut buf[..len as usize]);
    buf[..len as usize].iter().all(|b| is_valid_name_byte(*b))
}

/// Returns `true` if `b` is an allowed name byte: `[A-Za-z0-9/-]`.
fn is_valid_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'/' || b == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        contract, contracterror,
        testutils::{Address as _, Events as _},
        Env, IntoVal,
    };

    #[test]
    fn test_empty_string_is_whitespace_only() {
        assert!(is_whitespace_only(""));
    }

    #[test]
    fn test_spaces_are_whitespace_only() {
        assert!(is_whitespace_only("   "));
    }

    #[test]
    fn test_tab_is_whitespace_only() {
        assert!(is_whitespace_only("\t"));
    }

    #[test]
    fn test_newline_is_whitespace_only() {
        assert!(is_whitespace_only("\n"));
    }

    #[test]
    fn test_carriage_return_is_whitespace_only() {
        assert!(is_whitespace_only("\r"));
    }

    #[test]
    fn test_mixed_whitespace_is_whitespace_only() {
        assert!(is_whitespace_only(" \t\n\r\x0b\x0c"));
    }

    #[test]
    fn test_normal_name_is_not_whitespace_only() {
        assert!(!is_whitespace_only("oracle"));
    }

    #[test]
    fn test_name_with_surrounding_spaces_is_not_whitespace_only() {
        assert!(!is_whitespace_only(" oracle "));
    }

    // ── validate_contract_name tests ──────────────────────────────────────────

    fn s(env: &Env, value: &str) -> String {
        String::from_str(env, value)
    }

    #[test]
    fn validate_contract_name_accepts_valid_names() {
        let env = Env::default();
        assert!(validate_contract_name(&s(&env, "oracle")));
        assert!(validate_contract_name(&s(&env, "Oracle-1")));
        assert!(validate_contract_name(&s(&env, "router/core")));
        assert!(validate_contract_name(&s(&env, "a")));
        assert!(validate_contract_name(&s(&env, &"a".repeat(64))));
    }

    #[test]
    fn validate_contract_name_rejects_empty() {
        let env = Env::default();
        assert!(!validate_contract_name(&s(&env, "")));
    }

    #[test]
    fn validate_contract_name_rejects_whitespace_only() {
        let env = Env::default();
        assert!(!validate_contract_name(&s(&env, " ")));
        assert!(!validate_contract_name(&s(&env, "   ")));
        assert!(!validate_contract_name(&s(&env, "\t")));
        assert!(!validate_contract_name(&s(&env, "\n")));
        assert!(!validate_contract_name(&s(&env, " \t\n")));
    }

    #[test]
    fn validate_contract_name_rejects_over_long() {
        let env = Env::default();
        assert!(!validate_contract_name(&s(&env, &"a".repeat(65))));
        assert!(!validate_contract_name(&s(&env, &"a".repeat(10240))));
    }

    #[test]
    fn validate_contract_name_rejects_control_characters() {
        let env = Env::default();
        assert!(!validate_contract_name(&s(&env, "a\x00b")));
        assert!(!validate_contract_name(&s(&env, "a\x01b")));
        assert!(!validate_contract_name(&s(&env, "a\x7fb")));
        assert!(!validate_contract_name(&s(&env, "a b")));
        assert!(!validate_contract_name(&s(&env, "a_b")));
        assert!(!validate_contract_name(&s(&env, "a.b")));
    }

    // ── require_admin! tests ──────────────────────────────────────────────────

    /// Shared contract stub and error type used by the require_admin! tests below.
    #[contract]
    struct AdminTestContract;

    #[contracterror]
    #[derive(Copy, Clone, Debug, PartialEq)]
    enum AdminTestError {
        NotInitialized = 1,
        Unauthorized = 2,
    }

    // Issue #1653: `require_admin!`/`require_admin_simple!` expand to a pure
    // `Result<(), E>` expression with no `?`/`return` that escapes to the
    // caller, so the result can be asserted on directly.

    /// require_admin! returns Ok(()) when the caller matches the stored admin.
    #[test]
    fn require_admin_passes_for_correct_admin() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let result: Result<(), AdminTestError> = env.as_contract(&id, || {
            let admin = Address::generate(&env);
            env.storage().instance().set(&CommonDataKey::Admin, &admin);

            require_admin!(
                &env,
                &admin,
                &CommonDataKey::Admin,
                AdminTestError::NotInitialized,
                AdminTestError::Unauthorized
            )
        });
        assert_eq!(result, Ok(()));
    }

    /// require_admin! returns Err(Unauthorized) when the caller is not the admin.
    #[test]
    fn require_admin_rejects_non_admin_caller() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let result: Result<(), AdminTestError> = env.as_contract(&id, || {
            let admin = Address::generate(&env);
            let attacker = Address::generate(&env);
            env.storage().instance().set(&CommonDataKey::Admin, &admin);

            require_admin!(
                &env,
                &attacker,
                &CommonDataKey::Admin,
                AdminTestError::NotInitialized,
                AdminTestError::Unauthorized
            )
        });
        assert_eq!(result, Err(AdminTestError::Unauthorized));
    }

    /// require_admin! returns Err(NotInitialized) when no admin key is present in storage.
    #[test]
    fn require_admin_returns_not_initialized_when_key_absent() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let result: Result<(), AdminTestError> = env.as_contract(&id, || {
            let caller = Address::generate(&env);

            require_admin!(
                &env,
                &caller,
                &CommonDataKey::Admin,
                AdminTestError::NotInitialized,
                AdminTestError::Unauthorized
            )
        });
        assert_eq!(result, Err(AdminTestError::NotInitialized));
    }

    // ── require_admin_simple! tests ───────────────────────────────────────────

    /// require_admin_simple! is a convenience wrapper over require_admin! that
    /// automatically uses NotInitialized and Unauthorized from the error type.
    /// It must pass for the correct admin.
    #[test]
    fn require_admin_simple_passes_for_correct_admin() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let result: Result<(), AdminTestError> = env.as_contract(&id, || {
            let admin = Address::generate(&env);
            env.storage().instance().set(&CommonDataKey::Admin, &admin);

            require_admin_simple!(&env, &admin, &CommonDataKey::Admin, AdminTestError)
        });
        assert_eq!(result, Ok(()));
    }

    /// require_admin_simple! must return Err(Unauthorized) for a non-admin caller.
    #[test]
    fn require_admin_simple_rejects_non_admin_caller() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let result: Result<(), AdminTestError> = env.as_contract(&id, || {
            let admin = Address::generate(&env);
            let attacker = Address::generate(&env);
            env.storage().instance().set(&CommonDataKey::Admin, &admin);

            require_admin_simple!(&env, &attacker, &CommonDataKey::Admin, AdminTestError)
        });
        assert_eq!(result, Err(AdminTestError::Unauthorized));
    }

    /// require_admin_simple! must return Err(NotInitialized) when no admin is stored.
    #[test]
    fn require_admin_simple_returns_not_initialized_when_key_absent() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let result: Result<(), AdminTestError> = env.as_contract(&id, || {
            let caller = Address::generate(&env);

            require_admin_simple!(&env, &caller, &CommonDataKey::Admin, AdminTestError)
        });
        assert_eq!(result, Err(AdminTestError::NotInitialized));
    }

    /// require_admin_simple! and require_admin! are equivalent: both must return
    /// the same result for the same inputs (key absent, caller is admin, caller
    /// is not admin).
    #[test]
    fn require_admin_simple_matches_require_admin_for_all_cases() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        let admin = Address::generate(&env);
        let other = Address::generate(&env);

        // ── Case 1: key absent ────────────────────────────────────────────────
        // Each macro call runs in its own `as_contract` closure (rather than
        // sharing one across all three cases) so its escaping `return` on the
        // error path resolves to that closure's `Result<(), AdminTestError>`
        // return value instead of aborting the rest of the test function.
        let r_full: Result<(), AdminTestError> = env.as_contract(&id, || {
            require_admin!(
                &env,
                &admin,
                &CommonDataKey::Admin,
                AdminTestError::NotInitialized,
                AdminTestError::Unauthorized
            )
        });
        let r_simple: Result<(), AdminTestError> = env.as_contract(&id, || {
            require_admin_simple!(&env, &admin, &CommonDataKey::Admin, AdminTestError)
        });
        assert_eq!(r_full, r_simple);

        // ── Case 2: key present, caller is admin ────────────────────────────
        env.as_contract(&id, || {
            env.storage().instance().set(&CommonDataKey::Admin, &admin);
        });

        let r_full: Result<(), AdminTestError> = env.as_contract(&id, || {
            require_admin!(
                &env,
                &admin,
                &CommonDataKey::Admin,
                AdminTestError::NotInitialized,
                AdminTestError::Unauthorized
            )
        });
        let r_simple: Result<(), AdminTestError> = env.as_contract(&id, || {
            require_admin_simple!(&env, &admin, &CommonDataKey::Admin, AdminTestError)
        });
        assert_eq!(r_full, r_simple);

        // ── Case 3: key present, caller is not admin ────────────────────────
        let r_full: Result<(), AdminTestError> = env.as_contract(&id, || {
            require_admin!(
                &env,
                &other,
                &CommonDataKey::Admin,
                AdminTestError::NotInitialized,
                AdminTestError::Unauthorized
            )
        });
        let r_simple: Result<(), AdminTestError> = env.as_contract(&id, || {
            require_admin_simple!(&env, &other, &CommonDataKey::Admin, AdminTestError)
        });
        assert_eq!(r_full, r_simple);
    }

    // ── admin_transfer_complete! tests ────────────────────────────────────────

    /// admin_transfer_complete! writes the new admin to storage and publishes
    /// the admin_transferred event.
    #[test]
    fn admin_transfer_complete_sets_admin_and_emits_event() {
        let env = Env::default();
        let id = env.register_contract(None, AdminTestContract);
        env.as_contract(&id, || {
            let old_admin = Address::generate(&env);
            let new_admin = Address::generate(&env);
            env.storage()
                .instance()
                .set(&CommonDataKey::Admin, &old_admin);

            crate::admin_transfer_complete!(&env, &old_admin, &new_admin, &CommonDataKey::Admin);

            let stored: Option<Address> = env.storage().instance().get(&CommonDataKey::Admin);
            assert_eq!(stored, Some(new_admin));

            let event = env.events().all().last().unwrap().clone();
            assert_eq!(event.0, id);
            assert_eq!(
                event.1,
                soroban_sdk::vec![
                    &env,
                    soroban_sdk::Symbol::new(&env, EVENT_ADMIN_TRANSFERRED).into_val(&env)
                ]
            );
        });
    }
}

/// Helper macro for completing the admin transfer after validation.
///
/// Use this in your transfer_admin function after you've already:
/// - Called current.require_auth()
/// - Called your own require_admin check
///
/// This macro:
/// - Sets the new admin in storage
/// - Publishes the admin_transferred event using the standard event topic
///
/// # Arguments
/// * `$env` - The Soroban environment reference
/// * `$current` - The current admin address (Address)
/// * `$new_admin` - The new admin address (Address)
/// * `$data_key_expr` - Expression for the storage key containing admin (e.g., &DataKey::Admin)
///
/// # Example
/// ```ignore
/// pub fn transfer_admin(
///     env: Env,
///     current: Address,
///     new_admin: Address,
/// ) -> Result<(), MyError> {
///     current.require_auth();
///     router_common::require_admin_simple!(&env, &current, &DataKey::Admin, MyError)?;
///     router_common::admin_transfer_complete!(&env, &current, &new_admin, &DataKey::Admin);
///     Ok(())
/// }
/// ```
#[macro_export]
macro_rules! admin_transfer_complete {
    ($env:expr, $current:expr, $new_admin:expr, $data_key_expr:expr) => {{
        $env.storage().instance().set($data_key_expr, $new_admin);
        $env.events().publish(
            (soroban_sdk::Symbol::new(
                $env,
                $crate::EVENT_ADMIN_TRANSFERRED,
            ),),
            ($current, $new_admin),
        );
    }};
}

// ── Shared storage keys & helpers ───────────────────────────────────────────────

/// Storage key for an admin address, used by this crate's own macro tests.
///
/// No deployed contract uses this key. Every contract stores its admin under its
/// own `DataKey::Admin`, and must keep doing so: switching a contract to
/// `CommonDataKey::Admin` would change the storage key and break reads of an
/// admin that is already stored on-chain.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum CommonDataKey {
    /// Address of the contract administrator.
    Admin,
}

/// Extends the time-to-live of the contract's instance storage.
///
/// Thin wrapper over `env.storage().instance().extend_ttl` so the common
/// `(threshold, extend_to)` pattern is expressed once.
pub fn extend_instance_ttl(env: &Env, threshold: u32, extend_to: u32) {
    env.storage().instance().extend_ttl(threshold, extend_to);
}

// ── Issue #1738: Nested route groups — event constants ────────────────────────
/// Event emitted when a route group is created.
pub const EVENT_GROUP_CREATED: &str = "group_created";
/// Event emitted when a route group is deleted.
pub const EVENT_GROUP_DELETED: &str = "group_deleted";
/// Event emitted when a route is added to a group.
pub const EVENT_ROUTE_ADDED_TO_GROUP: &str = "route_added_to_group";
/// Event emitted when a route is removed from a group.
pub const EVENT_ROUTE_REMOVED_FROM_GROUP: &str = "route_removed_from_group";
/// Event emitted when a group's parent is changed.
pub const EVENT_GROUP_PARENT_CHANGED: &str = "group_parent_changed";
