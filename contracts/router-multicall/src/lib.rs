#![no_std]

//! # router-multicall
//!
//! Batch multiple cross-contract calls in a single transaction.
//! Reduces round-trips when a caller needs to invoke multiple contracts at once.
//!
//! ## Features
//! - Aggregate up to N calls in one transaction
//! - Per-call atomicity control: each `CallDescriptor` has a `required` flag.
//!   When `required=true`, failure of that call aborts the entire batch.
//!   When `required=false`, the call's failure is recorded but the batch continues.
//! - Call result storage for async inspection
//! - `simulate` — counter-skip mode: execute all calls normally but skip incrementing the
//!   batch counter and skip persisting results. Note: cross-contract calls still execute and
//!   their state changes are permanently committed. Soroban does not support true dry-run
//!   simulation at the contract level.
//! - `fail_fast` — abort the batch on the first optional-call failure
//! - `max_total_gas` — pre-flight cumulative instruction-budget cap to reject over-budget batches before execution
//!
//! ## Events (following naming convention: past tense verbs in snake_case)
//! - `initialized` — Contract initialized (admin, max_batch_size)
//! - `call_result` — Individual call result logged; payload is `(caller, target, function, success, call_index, simulate)`
//! - `call_failed` — Emitted when a `required=true` call fails; payload is `(call_index, target, function, simulate)`
//! - `batch_executed` — Batch execution completed; payload is
//!   `(caller, batch_id: u64, succeeded: u32, failed: u32, processed: u32, simulate: bool)`.
//!   This topic is exclusive to router-multicall; other contracts use their own topics.
//! - `max_batch_size_updated` — Max batch size updated (old_size, new_size)
//! - `admin_transferred` — Admin transferred (old_admin, new_admin)

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, Symbol, Val, Vec,
};

// ── Storage Keys ──────────────────────────────────────────────────────────────

/// Storage keys used by this contract's instance storage.
#[contracttype]
pub enum DataKey {
    /// The admin `Address`, set once during `initialize`.
    Admin,
    /// The configured maximum number of calls allowed per `execute_batch` invocation.
    MaxBatchSize,
    /// Cumulative count of successfully completed (non-simulated) batches.
    TotalBatches,
    /// Reentrancy guard: `true` while an `execute_batch` invocation is in progress.
    Executing,
    /// `(batch_id, call_index) -> CallResult`, populated when `store_results` is `true`.
    BatchResult(u64, u32),
    /// `batch_id -> number of BatchResult entries stored for that batch`, used for precise pruning.
    BatchCallCount(u64),
}

// ── Constants ─────────────────────────────────────────────────────────────────

/// Maximum number of arguments allowed per [`CallDescriptor`].
///
/// Prevents callers from passing unbounded argument vectors that would bloat
/// ledger entries and exhaust the transaction's instruction budget before the
/// call even executes.
const MAX_ARGS_PER_CALL: u32 = 20;
/// Maximum number of batch results to keep in instance storage.
///
/// When `store_results` is `true` and the total batch count exceeds this
/// threshold, results from the oldest batch (`batch_id - MAX_STORED_BATCHES`)
/// are removed to prevent unbounded ledger growth.
const MAX_STORED_BATCHES: u64 = 50;

/// Number of ledgers below which the contract's instance storage TTL is
/// considered "low" and is extended on the next entry-point call.
const INSTANCE_TTL_THRESHOLD: u32 = 17280 * 30;
/// Number of ledgers the contract's instance storage TTL is extended to on
/// every entry-point call.
const INSTANCE_TTL_EXTEND_TO: u32 = 17280 * 60;

// ── Types ─────────────────────────────────────────────────────────────────────

/// A single call descriptor in a batch.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CallDescriptor {
    /// Target contract address
    pub target: Address,
    /// Function name to call
    pub function: Symbol,
    /// Whether failure of this call should abort the whole batch
    pub required: bool,
    /// Optional CPU instruction budget for this call.
    ///
    /// NOTE: Soroban's host does not expose a per-call instruction counter to
    /// guest contracts at runtime. This field is reserved for future use when
    /// the host surfaces budget metering to contracts. Currently, any value set
    /// here is stored and reflected in events/summary but cannot be enforced
    /// mid-call. Budget overruns at the transaction level are still caught by
    /// the host and will cause the entire transaction to fail.
    pub instruction_budget: Option<u64>,
    /// Arguments to pass to the invoked function, forwarded as-is to
    /// `env.try_invoke_contract`. Limited to [`MAX_ARGS_PER_CALL`] entries;
    /// exceeding this returns [`MulticallError::ArgsTooLarge`].
    pub args: Vec<Val>,
}

/// Summary of a batch execution (legacy aggregate counts).
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BatchSummary {
    pub total: u32,
    pub succeeded: u32,
    pub failed: u32,
    /// Number of calls that failed with a host-reported budget error.
    ///
    /// `instruction_budget` is not enforced by this contract, so this only
    /// counts calls whose failure was reported by the host as a budget error
    /// (`ScErrorType::Budget`). A call that fails for any other reason is
    /// reported as `invoke_failed`, even if it declared a budget.
    pub budget_exceeded_count: u32,
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum MulticallError {
    /// `initialize` was called but the contract already has an admin set.
    AlreadyInitialized = 1,
    /// A function requiring initialization was called before `initialize`.
    NotInitialized = 2,
    /// The caller is not the configured admin (returned by admin-only functions).
    Unauthorized = 3,
    /// `calls.len()` in `execute_batch` exceeds the configured `max_batch_size`.
    BatchTooLarge = 4,
    /// `execute_batch` was called with an empty `calls` vector.
    EmptyBatch = 5,
    /// A `CallDescriptor` with `required = true` failed during `execute_batch`, aborting the batch.
    ///
    /// Issue #1631: because the whole `execute_batch` invocation returns this
    /// error, Soroban rolls back every event and storage write it made — the
    /// per-call `call_result`/`call_failed` events for *this* and every
    /// earlier call in the batch, included. This error code alone therefore
    /// gives off-chain consumers no on-chain detail about which call index
    /// failed; only the simulate/dry-run path (or a non-`required` retry)
    /// can observe that.
    RequiredCallFailed = 6,
    /// A configuration value (e.g. `max_batch_size`) was zero or otherwise invalid.
    InvalidConfig = 7,
    /// `execute_batch` was re-entered while an existing invocation was still in progress.
    Reentrancy = 8,
    /// The cumulative declared `instruction_budget` across `calls` exceeded `max_total_gas`.
    GasLimitExceeded = 9,
    /// A single [`CallDescriptor`]'s `args` vector exceeds [`MAX_ARGS_PER_CALL`].
    ArgsTooLarge = 10,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct RouterMulticall;

#[contractimpl]
impl RouterMulticall {
    /// Replace this contract's WASM after authenticating the configured admin.
    ///
    /// The hash must refer to WASM uploaded to the network before this call.
    /// Instance storage is preserved by Soroban's in-place upgrade operation.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MulticallError)?;
        let event_hash = new_wasm_hash.clone();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_UPGRADED),),
            (caller, event_hash),
        );
        Ok(())
    }
    /// Initialize with admin and maximum batch size.
    ///
    /// Must be called exactly once. Sets the admin, the maximum number of calls
    /// allowed per batch, and resets the total batch counter to zero.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The address that will have admin privileges over this contract.
    /// * `max_batch_size` - The maximum number of [`CallDescriptor`]s allowed in
    ///   a single `execute_batch` call. Must be greater than zero.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`MulticallError::AlreadyInitialized`] — if the contract has already been initialized.
    /// * [`MulticallError::InvalidConfig`] — if `max_batch_size` is zero.
    pub fn initialize(env: Env, admin: Address, max_batch_size: u32) -> Result<(), MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(MulticallError::AlreadyInitialized);
        }
        if max_batch_size == 0 {
            return Err(MulticallError::InvalidConfig);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::MaxBatchSize, &max_batch_size);
        env.storage().instance().set(&DataKey::TotalBatches, &0u64);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_INITIALIZED),),
            (admin, max_batch_size),
        );

        Ok(())
    }

    fn abort(
        env: &Env,
        error: MulticallError,
    ) -> Result<router_common::BatchCallResult, MulticallError> {
        env.storage().instance().remove(&DataKey::Executing);
        Err(error)
    }

    /// Execute a batch of calls. Returns a summary of results.
    ///
    /// **Access Control:** This function can be called by ANY authenticated
    /// address, not just the admin. This is intentional — `router-multicall`
    /// is designed as a public batching service. Any caller can batch their
    /// own cross-contract calls to reduce round-trips. The admin role is only
    /// used for configuration (e.g., setting `max_batch_size`).
    ///
    /// Iterates over each [`CallDescriptor`] in `calls` and attempts a
    /// cross-contract invocation. Tracks per-call success and failure. If a
    /// call marked `required` fails, the entire batch is aborted and
    /// [`MulticallError::RequiredCallFailed`] is returned. On completion,
    /// increments the total batch counter (unless `simulate` is `true`).
    ///
    /// When `store_results` is `true`, each [`CallResult`] is persisted under
    /// `DataKey::BatchResult(batch_id, call_index)` for later inspection.
    ///
    /// When `max_total_gas` is `Some(limit)`, the cumulative sum of all
    /// `instruction_budget` values across `calls` is checked before execution
    /// begins. If the sum exceeds `limit`, the batch is rejected immediately
    /// with [`MulticallError::GasLimitExceeded`]. This lets callers predict
    /// whether a batch is likely to fit within the transaction gas envelope
    /// before submitting. Note: because Soroban does not yet expose per-call
    /// instruction counters to guest contracts, this is a pre-flight budget
    /// check on declared budgets, not a runtime measurement.
    ///
    /// When `max_total_gas` is `Some`, **every** call must declare an
    /// `instruction_budget`; a call with `None` is rejected with
    /// [`MulticallError::InvalidConfig`] rather than silently counting as zero
    /// and bypassing the limit.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the batch; must authenticate.
    ///   Can be any address, not restricted to admin.
    /// * `calls` - A list of [`CallDescriptor`]s describing each call to make.
    ///   Must be non-empty and no larger than the configured `max_batch_size`.
    /// * `simulate` - If `true`, skips incrementing the batch counter and skips
    ///   persisting per-call results. **The cross-contract calls still execute and
    ///   their side-effects are permanently committed.** Soroban does not support
    ///   true dry-run simulation at the contract level — use this flag only to
    ///   preview the count/summary without recording a permanent batch entry.
    /// * `store_results` - If `true`, each [`CallResult`] is persisted under
    ///   `DataKey::BatchResult(batch_id, call_index)` for later inspection.
    /// * `fail_fast` - If `true`, abort the batch on the first optional-call failure.
    /// * `max_total_gas` - Optional cumulative instruction-budget cap. When `Some`,
    ///   every call must declare an `instruction_budget` (otherwise
    ///   [`MulticallError::InvalidConfig`]) and the sum of those budgets must not
    ///   exceed this value; otherwise the batch is rejected with
    ///   [`MulticallError::GasLimitExceeded`].
    ///
    /// # Returns
    /// A [`BatchCallResult`] with per-call success/failure records.
    ///
    /// # Errors
    /// * [`MulticallError::EmptyBatch`] — if `calls` is empty.
    /// * [`MulticallError::BatchTooLarge`] — if `calls` exceeds `max_batch_size`.
    /// * [`MulticallError::GasLimitExceeded`] — if the cumulative declared budget exceeds `max_total_gas`.
    /// * [`MulticallError::InvalidConfig`] — if `max_total_gas` is `Some` and any call omits `instruction_budget`.
    /// * [`MulticallError::RequiredCallFailed`] — if a call with `required = true` fails.
    ///   See the error variant's own doc comment: this gives no per-call
    ///   on-chain detail, since the failing invocation's rollback discards
    ///   every event this call published, including the earlier ones.
    /// * [`MulticallError::NotInitialized`] — if the contract has not been initialized.
    /// * [`MulticallError::Reentrancy`] — if called from within an executing batch.
    /// * [`MulticallError::ArgsTooLarge`] — if any call's `args` vector exceeds `MAX_ARGS_PER_CALL`.
    pub fn execute_batch(
        env: Env,
        caller: Address,
        calls: Vec<CallDescriptor>,
        simulate: bool,
        store_results: bool,
        fail_fast: bool,
        max_total_gas: Option<u64>,
    ) -> Result<router_common::BatchCallResult, MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();

        // Reentrancy guard
        if env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Executing)
            .unwrap_or(false)
        {
            return Err(MulticallError::Reentrancy);
        }
        env.storage().instance().set(&DataKey::Executing, &true);

        let max: u32 = match env.storage().instance().get(&DataKey::MaxBatchSize) {
            Some(v) => v,
            None => {
                return Self::abort(&env, MulticallError::NotInitialized);
            }
        };

        if calls.is_empty() {
            return Self::abort(&env, MulticallError::EmptyBatch);
        }

        if calls.len() > max {
            return Self::abort(&env, MulticallError::BatchTooLarge);
        }

        // Pre-flight checks: validate args length and check declared cumulative instruction budgets.
        // Because Soroban does not expose per-call instruction counters to guest contracts
        // at runtime, this is a declared-budget check rather than a live measurement.
        //
        // When `max_total_gas` is `Some`, every call MUST declare an `instruction_budget`:
        // a call with `None` would otherwise count as zero and silently bypass the limit
        // (issue #1639). Undeclared budgets are rejected with `InvalidConfig`.
        let mut cumulative: u64 = 0;
        for call in calls.iter() {
            if call.args.len() > MAX_ARGS_PER_CALL {
                return Self::abort(&env, MulticallError::ArgsTooLarge);
            }
            if let Some(gas_limit) = max_total_gas {
                match call.instruction_budget {
                    Some(budget) => {
                        cumulative = cumulative.saturating_add(budget);
                        if cumulative > gas_limit {
                            return Self::abort(&env, MulticallError::GasLimitExceeded);
                        }
                    }
                    None => {
                        return Self::abort(&env, MulticallError::InvalidConfig);
                    }
                }
            }
        }

        let batch_id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::TotalBatches)
            .unwrap_or(0);

        let mut result = router_common::BatchCallResult::new(&env);
        let call_result_topic = Symbol::new(&env, router_common::EVENT_CALL_RESULT);
        let mut call_index = 0u32;
        for call in calls.iter() {
            let args: Vec<Val> = call.args.clone();
            let invoke_result =
                env.try_invoke_contract::<Val, Val>(&call.target, &call.function, args);

            let success = invoke_result.is_ok();
            let call_result = router_common::CallResult {
                target: call.target.clone(),
                function: call.function.clone(),
                success,
            };

            if store_results && !simulate {
                env.storage()
                    .instance()
                    .set(&DataKey::BatchResult(batch_id, call_index), &call_result);
            }

            if success {
                result.record_success(call_index, call_result);
            } else {
                // Only report `budget_exceeded` when the host actually reports a
                // budget error. `instruction_budget` is not enforced (see the
                // field docs), so a target returning an error, panicking or not
                // existing must be reported as `invoke_failed` regardless of
                // whether the caller set a budget (issue #1638).
                let is_budget_error = match &invoke_result {
                    Err(Ok(err)) => err.is_type(soroban_sdk::xdr::ScErrorType::Budget),
                    _ => false,
                };
                let reason = if is_budget_error {
                    router_common::FAILURE_REASON_BUDGET_EXCEEDED
                } else {
                    router_common::FAILURE_REASON_INVOKE_FAILED
                };
                let failure_error = router_common::BatchItemError::Custom(
                    soroban_sdk::String::from_str(&env, reason),
                );
                result.record_failure(call_index, failure_error);
            }

            env.events().publish(
                (call_result_topic.clone(),),
                (
                    &caller,
                    &call.target,
                    &call.function,
                    success,
                    call_index,
                    simulate,
                ),
            );

            if !success {
                if call.required {
                    // Issue #1631: no event is published here. The
                    // `return Err` below makes this whole invocation fail,
                    // and Soroban discards every event and storage write a
                    // failed invocation made — so a `call_failed` event
                    // published here would never actually reach the ledger
                    // (nor would the `call_result` events already published
                    // for earlier calls in this batch). See
                    // `MulticallError::RequiredCallFailed`'s doc comment.
                    return Self::abort(&env, MulticallError::RequiredCallFailed);
                }
                if fail_fast {
                    // Count this processed call, then exit the loop so the
                    // normal Ok finalization path still increments
                    // TotalBatches and emits batch_executed.
                    call_index += 1;
                    break;
                }
            }

            call_index += 1;
        }

        if !simulate {
            let new_batch_id = batch_id + 1;
            env.storage()
                .instance()
                .set(&DataKey::TotalBatches, &new_batch_id);

            // Record how many BatchResult entries were actually stored for this
            // batch, so a later prune can remove exactly those entries even if
            // max_batch_size is lowered before this batch becomes stale.
            if store_results {
                env.storage()
                    .instance()
                    .set(&DataKey::BatchCallCount(batch_id), &call_index);
            }

            // Prune stale batch results to prevent unbounded ledger growth.
            //
            // This must run whenever a batch becomes stale, regardless of the
            // *current* batch's own `store_results` flag: pruning the batch at
            // `stale_id` depends on whether `stale_id` stored results, not on
            // whether the batch that happens to retire it does. Gating this on
            // the current batch's `store_results` (issue #1441) meant that any
            // batch computing `stale_id == k` with `store_results = false`
            // skipped the prune entirely, leaking `BatchResult(k, *)` and
            // `BatchCallCount(k)` forever once no later batch revisited `k`.
            //
            // `BatchCallCount(stale_id)` is read as an `Option` rather than via
            // `.unwrap_or(max)`: a batch that stored nothing has no count, and
            // falling back to `max` would make every non-storing batch perform
            // up to `max` pointless `remove`s. Note this intentionally drops
            // the `unwrap_or(max)` fallback that covered `BatchResult` entries
            // written before `BatchCallCount` was introduced (#1054) — any such
            // pre-#1054 entries still within the stored-batches window will no
            // longer be pruned by this fallback.
            if !simulate && new_batch_id > MAX_STORED_BATCHES {
                let stale_id = new_batch_id - MAX_STORED_BATCHES - 1;
                if let Some(stale_count) = env
                    .storage()
                    .instance()
                    .get::<DataKey, u32>(&DataKey::BatchCallCount(stale_id))
                {
                    for i in 0..stale_count {
                        env.storage()
                            .instance()
                            .remove(&DataKey::BatchResult(stale_id, i));
                    }
                    env.storage()
                        .instance()
                        .remove(&DataKey::BatchCallCount(stale_id));
                }
            }
        }

        env.storage().instance().remove(&DataKey::Executing);

        let succeeded = result.successes.len();
        let failed = result.failures.len();
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_BATCH_EXECUTED),),
            (&caller, batch_id, succeeded, failed, call_index, simulate),
        );

        Ok(result)
    }

    /// Update the maximum batch size.
    ///
    /// Changes the upper limit on the number of calls allowed per batch.
    /// Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `max_batch_size` - The new maximum batch size. Must be greater than zero.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`MulticallError::Unauthorized`] — if `caller` is not the admin.
    /// * [`MulticallError::InvalidConfig`] — if `max_batch_size` is zero.
    /// * [`MulticallError::NotInitialized`] — if the contract has not been initialized.
    pub fn set_max_batch_size(
        env: Env,
        caller: Address,
        max_batch_size: u32,
    ) -> Result<(), MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, MulticallError)?;
        if max_batch_size == 0 {
            return Err(MulticallError::InvalidConfig);
        }
        let old_max: u32 = env
            .storage()
            .instance()
            .get(&DataKey::MaxBatchSize)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::MaxBatchSize, &max_batch_size);
        env.events().publish(
            (Symbol::new(
                &env,
                router_common::EVENT_MAX_BATCH_SIZE_UPDATED,
            ),),
            (old_max, max_batch_size),
        );
        Ok(())
    }

    /// Get total batches executed.
    ///
    /// Returns the cumulative count of successful, non-simulated
    /// `execute_batch` invocations since the contract was initialized.
    /// Batches run with `simulate=true` do not increment this counter,
    /// even though they return `Ok`.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The total number of batches that have been executed.
    ///
    /// # Errors
    /// * [`MulticallError::NotInitialized`] — if the contract has not been initialized.
    pub fn total_batches(env: Env) -> Result<u64, MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::TotalBatches)
            .ok_or(MulticallError::NotInitialized)
    }

    /// Get the max batch size.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The maximum number of calls allowed per batch.
    ///
    /// # Errors
    /// * [`MulticallError::NotInitialized`] — if the contract has not been initialized.
    pub fn max_batch_size(env: Env) -> Result<u32, MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::MaxBatchSize)
            .ok_or(MulticallError::NotInitialized)
    }

    /// Get the current admin address.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The [`Address`] of the current admin.
    ///
    /// # Errors
    /// * [`MulticallError::NotInitialized`] — if the contract has not been initialized.
    pub fn admin(env: Env) -> Result<Address, MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(MulticallError::NotInitialized)
    }

    /// Retrieve a single stored batch result.
    ///
    /// Returns the [`CallResult`] for a specific call within a batch, if it was
    /// stored (i.e., if `store_results` was `true` during `execute_batch`).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `batch_id` - The ID of the batch (assigned sequentially on each successful execution).
    /// * `call_index` - The zero-based index of the call within the batch.
    ///
    /// # Returns
    /// * `Ok(Some(CallResult))` — if the result is stored at that location.
    /// * `Ok(None)` — if no result is stored (either the call was never executed
    ///   with `store_results: true`, or the indices are out of range).
    ///
    /// # Errors
    /// Currently returns `Ok(...)`, never errors. Reserved for future error conditions.
    ///
    /// # Example
    /// ```ignore
    /// // Using the generated client (recommended):
    /// let result = client.get_batch_result(&0u64, &0u32)?;
    /// if let Some(call_result) = result {
    ///     println!("Call succeeded: {}", call_result.success);
    /// }
    /// ```
    pub fn get_batch_result(
        env: Env,
        batch_id: u64,
        call_index: u32,
    ) -> Result<Option<router_common::CallResult>, MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Ok(env
            .storage()
            .instance()
            .get(&DataKey::BatchResult(batch_id, call_index)))
    }

    /// Retrieve all stored results for a batch.
    ///
    /// Iterates through stored [`CallResult`]s for the given batch, starting from
    /// `call_index = 0`, and returns all results found. The iteration stops when
    /// a missing result is encountered (i.e., when `DataKey::BatchResult(batch_id, call_index)`
    /// is not found in storage).
    ///
    /// This is useful for:
    /// - Async inspection: submit a batch, return later to check results
    /// - Audit trail: verify what calls were made and their outcomes
    /// - Debugging: inspect multiple call results when a batch partially fails
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `batch_id` - The ID of the batch to retrieve results for.
    ///
    /// # Returns
    /// A [`Vec`] of [`CallResult`]s in order. Empty if no results are stored,
    /// or if `store_results` was not enabled during execution.
    ///
    /// # Errors
    /// Currently returns `Ok(...)`, never errors. Reserved for future error conditions.
    ///
    /// # Example
    /// ```ignore
    /// // Using the generated client (recommended):
    /// let results = client.get_batch_results(&0u64)?;
    /// for (idx, call_result) in results.iter().enumerate() {
    ///     println!("Call {}: {}", idx, if call_result.success { "OK" } else { "FAIL" });
    /// }
    /// ```
    pub fn get_batch_results(
        env: Env,
        batch_id: u64,
    ) -> Result<Vec<router_common::CallResult>, MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let mut results = Vec::new(&env);
        let mut call_index = 0u32;

        // Iterate until we don't find a result at this index.
        // Results are stored consecutively from call_index = 0, so the first
        // missing result indicates the end of the batch.
        while let Some(result) = env
            .storage()
            .instance()
            .get::<DataKey, router_common::CallResult>(&DataKey::BatchResult(batch_id, call_index))
        {
            results.push_back(result);
            call_index += 1;
        }

        Ok(results)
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
    /// * [`MulticallError::Unauthorized`] — if `current` is not the admin.
    /// * [`MulticallError::NotInitialized`] — if the contract has not been initialized.
    pub fn transfer_admin(
        env: Env,
        current: Address,
        new_admin: Address,
    ) -> Result<(), MulticallError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        current.require_auth();
        router_common::require_admin_simple!(&env, &current, &DataKey::Admin, MulticallError)?;
        router_common::admin_transfer_complete!(&env, &current, &new_admin, &DataKey::Admin);
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events},
        Env, FromVal, IntoVal, Symbol, Vec,
    };

    fn setup() -> (Env, Address, RouterMulticallClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin, &10);
        (env, admin, client)
    }

    fn batch_counts(result: &router_common::BatchCallResult) -> (u32, u32, u32) {
        let succeeded = result.successes.len();
        let failed = result.failures.len();
        (succeeded + failed, succeeded, failed)
    }

    fn budget_failure_count(env: &Env, result: &router_common::BatchCallResult) -> u32 {
        let budget_msg =
            soroban_sdk::String::from_str(env, router_common::FAILURE_REASON_BUDGET_EXCEEDED);
        let mut count = 0u32;
        for i in 0..result.failures.len() {
            let failure = result.failures.get(i).unwrap();
            if let router_common::BatchItemError::Custom(ref msg) = failure.error {
                if msg == &budget_msg {
                    count += 1;
                }
            }
        }
        count
    }

    #[test]
    fn test_initialize() {
        let (_, _, client) = setup();
        assert_eq!(client.max_batch_size(), 10);
        assert_eq!(client.total_batches(), 0);
    }

    #[test]
    fn test_max_batch_size_not_initialized_fails() {
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);

        assert_eq!(client.try_max_batch_size(), Err(Ok(MulticallError::NotInitialized)));
    }

    #[test]
    fn test_admin_not_initialized_fails() {
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);

        assert_eq!(client.try_admin(), Err(Ok(MulticallError::NotInitialized)));
    }

    #[test]
    fn test_double_initialize_fails() {
        let (_env, admin, client) = setup();
        let result = client.try_initialize(&admin, &10);
        assert_eq!(result, Err(Ok(MulticallError::AlreadyInitialized)));
    }

    #[test]
    fn test_empty_batch_fails() {
        let (env, _admin, client) = setup();
        let caller = Address::generate(&env);
        let calls: Vec<CallDescriptor> = Vec::new(&env);
        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::EmptyBatch)));
    }

    /// Verifies that the reentrancy guard is cleared after an empty batch failure (closes #725).
    /// A second call to execute_batch must not return Reentrancy.
    #[test]
    fn test_empty_batch_clears_reentrancy_guard() {
        let (env, _admin, client) = setup();
        let caller = Address::generate(&env);
        let calls: Vec<CallDescriptor> = Vec::new(&env);

        // First call: must fail with EmptyBatch
        let first = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(first, Err(Ok(MulticallError::EmptyBatch)));

        // Second call: must also fail with EmptyBatch, not Reentrancy
        let second = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(second, Err(Ok(MulticallError::EmptyBatch)));
    }

    #[test]
    fn test_batch_too_large_fails() {
        let (env, admin, client) = setup();
        client.set_max_batch_size(&admin, &2);
        let caller = Address::generate(&env);
        let mut calls: Vec<CallDescriptor> = Vec::new(&env);
        for _ in 0..3 {
            calls.push_back(CallDescriptor {
                target: Address::generate(&env),
                function: Symbol::new(&env, "ping"),
                required: false,
                instruction_budget: None,
                args: Vec::new(&env),
            });
        }
        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::BatchTooLarge)));
    }

    #[test]
    fn test_set_max_batch_size() {
        let (_env, admin, client) = setup();
        client.set_max_batch_size(&admin, &5);
        assert_eq!(client.max_batch_size(), 5);
    }

    #[test]
    fn test_set_max_batch_size_emits_event() {
        let (env, admin, client) = setup();
        // initial max is 10 (from setup)
        client.set_max_batch_size(&admin, &5);
        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, "max_batch_size_updated"));
        let (old, new): (u32, u32) = last.2.into_val(&env);
        assert_eq!(old, 10);
        assert_eq!(new, 5);
    }

    #[test]
    fn test_set_max_batch_size_zero_fails() {
        // Regression test for #566: setting max_batch_size to 0 after the
        // contract is already initialized must be rejected, since 0 would
        // make every non-empty execute_batch() call fail with
        // BatchTooLarge while empty batches fail with EmptyBatch — a
        // permanently broken state with no way to self-recover.
        let (_env, admin, client) = setup();
        let result = client.try_set_max_batch_size(&admin, &0);
        assert_eq!(result, Err(Ok(MulticallError::InvalidConfig)));
        // The previous, valid value must be left untouched.
        assert_eq!(client.max_batch_size(), 10);
    }

    #[test]
    fn test_unauthorized_set_max_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        let result = client.try_set_max_batch_size(&attacker, &5);
        assert_eq!(result, Err(Ok(MulticallError::Unauthorized)));
    }

    #[test]
    fn test_invalid_config_zero_max_fails() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let result = client.try_initialize(&admin, &0);
        assert_eq!(result, Err(Ok(MulticallError::InvalidConfig)));
    }

    #[contract]
    pub struct MockContract;

    #[contractimpl]
    impl MockContract {
        pub fn success(_env: Env) {}
        pub fn fail(_env: Env) {
            panic!("intended failure");
        }
        /// Echoes the value it received (for direct-call cross-checks).
        pub fn echo(_env: Env, value: u32) -> u32 {
            value
        }
        /// Records the value it received in instance storage, so a test can
        /// verify — via `get_recorded_arg` — the exact value that arrived at
        /// the target contract through `execute_batch`, not merely that
        /// *some* call of the right shape succeeded.
        pub fn record_arg(env: Env, value: u32) {
            env.storage()
                .instance()
                .set(&Symbol::new(&env, "recorded_arg"), &value);
        }
        pub fn get_recorded_arg(env: Env) -> u32 {
            env.storage()
                .instance()
                .get(&Symbol::new(&env, "recorded_arg"))
                .unwrap_or(0)
        }
    }

    /// Regression test for #1058: `CallDescriptor.args` must be forwarded
    /// intact (not dropped, reordered, or corrupted) to the invoked contract.
    #[test]
    fn test_call_args_are_forwarded_to_target() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut args: Vec<Val> = Vec::new(&env);
        args.push_back(42u32.into_val(&env));

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "record_arg"),
            required: true,
            instruction_budget: None,
            args,
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 1);
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 0);

        // The real assertion: confirm the *value* that reached the target
        // contract via execute_batch is exactly the one sent, not
        // dropped/reordered/corrupted (e.g. by an accidental
        // `Vec::new(&env)` in place of `call.args.clone()`).
        let mock_client = MockContractClient::new(&env, &mock_id);
        assert_eq!(mock_client.get_recorded_arg(), 42u32);

        // Also verify `echo` (direct, non-batch call) as a sanity cross-check
        // that the mock's argument-passing behaves as expected.
        assert_eq!(mock_client.echo(&42u32), 42u32);
    }

    #[test]
    fn test_all_calls_succeed() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 2);
        assert_eq!(succeeded, 2);
        assert_eq!(failed, 0);
        assert_eq!(budget_failure_count(&env, &summary), 0);
        assert_eq!(client.total_batches(), 1);
    }

    #[test]
    fn test_optional_calls_fail_batch_completes() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Successful required call
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Failing optional call
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Successful optional call
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 3);
        assert_eq!(succeeded, 2);
        assert_eq!(failed, 1);
        assert_eq!(client.total_batches(), 1);
    }

    #[test]
    fn test_required_call_fails_aborts_batch() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Successful optional call
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Failing required call
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // This should not even reach
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::RequiredCallFailed)));
        // Total batches should NOT increment if it failed
        assert_eq!(client.total_batches(), 0);
    }

    /// Issue #1631: a required-call failure must not publish a `call_failed`
    /// event (or any other event from this invocation) — the whole batch
    /// invocation returns `Err`, and Soroban discards every event a failed
    /// invocation published, so publishing one here was dead code that could
    /// never actually reach the ledger.
    #[test]
    fn test_required_call_failure_publishes_no_events() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::RequiredCallFailed)));
        assert!(
            env.events().all().is_empty(),
            "a failed required call must leave no events behind"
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

        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(
            topic,
            Symbol::new(&env, router_common::EVENT_ADMIN_TRANSFERRED)
        );
        let (event_old, event_new): (Address, Address) = last.2.into_val(&env);
        assert_eq!(event_old, admin);
        assert_eq!(event_new, new_admin);
    }

    #[test]
    fn test_unauthorized_transfer_admin_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        let new_admin = Address::generate(&env);
        let result = client.try_transfer_admin(&attacker, &new_admin);
        assert_eq!(result, Err(Ok(MulticallError::Unauthorized)));
    }

    #[test]
    fn test_old_admin_locked_out_after_transfer() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);

        // old admin should no longer be able to update admin-only config
        let result = client.try_set_max_batch_size(&admin, &5);
        assert_eq!(result, Err(Ok(MulticallError::Unauthorized)));

        // new admin should be able to update config
        assert!(client.try_set_max_batch_size(&new_admin, &5).is_ok());
        assert_eq!(client.max_batch_size(), 5);
    }

    #[test]
    fn test_get_batch_result_single_result() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &true, &false, &None);
        assert_eq!(summary.successes.len(), 1);

        let result = client.get_batch_result(&0u64, &0u32);
        let call_result = result.unwrap();
        let cr = call_result;

        assert_eq!(cr.target, mock_id);
        assert_eq!(cr.function, Symbol::new(&env, "success"));
        assert!(cr.success);
    }

    /// Issue #1441: a batch that stored results must still be pruned once it
    /// becomes stale, even if the batch that retires it runs with
    /// `store_results = false`. Previously the prune was gated on the
    /// *current* batch's own `store_results` flag, so batch 0's results (and
    /// its `BatchCallCount`) leaked forever once no later batch stored
    /// results.
    #[test]
    fn test_stale_results_pruned_even_when_pruning_batch_does_not_store_results() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        // Batch 0: stores results.
        client.execute_batch(&caller, &calls, &false, &true, &false, &None);
        assert!(client.get_batch_result(&0u64, &0u32).is_some());

        // MAX_STORED_BATCHES more batches, all with store_results = false.
        // The batch that computes new_batch_id = MAX_STORED_BATCHES + 1 (i.e.
        // the (MAX_STORED_BATCHES)th of these, 1-indexed) has stale_id = 0 and
        // must prune it despite not storing results itself.
        for _ in 0..MAX_STORED_BATCHES {
            client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        }

        assert!(client.get_batch_result(&0u64, &0u32).is_none());
        assert_eq!(client.get_batch_results(&0u64).len(), 0);
    }

    /// Issue #1033: stored batch results stay bounded while the newest results remain available.
    #[test]
    fn test_pruning_removes_oldest_batch_results() {
        let (env, admin, client) = setup();
        client.set_max_batch_size(&admin, &1);
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id,
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        for _ in 0..=MAX_STORED_BATCHES {
            client.execute_batch(&caller, &calls, &false, &true, &false, &None);
        }

        assert!(client.get_batch_result(&0u64, &0u32).is_none());
        assert!(client
            .get_batch_result(&MAX_STORED_BATCHES, &0u32)
            .is_some());
    }

    #[test]
    fn test_get_batch_result_not_stored() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        // Execute WITHOUT store_results
        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(summary.successes.len(), 1);

        // Attempt to retrieve — should return None
        let result = client.get_batch_result(&0u64, &0u32);
        assert!(result.is_none());
    }

    #[test]
    fn test_get_batch_result_out_of_range() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &true, &false, &None);
        assert_eq!(summary.successes.len(), 1);

        // Try to get an index that doesn't exist
        let result = client.get_batch_result(&0u64, &5u32);
        assert!(result.is_none());
    }

    #[test]
    fn test_get_batch_results_multiple_calls() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Call 0: success
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 1: fail
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 2: success
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &true, &false, &None);
        assert_eq!(summary.successes.len(), 2);
        assert_eq!(summary.failures.len(), 1);

        let results = client.get_batch_results(&0u64);
        let results_vec = results;
        assert_eq!(results_vec.len(), 3);

        // Verify call 0
        assert_eq!(results_vec.get(0).unwrap().target, mock_id);
        assert!(results_vec.get(0).unwrap().success);

        // Verify call 1
        assert_eq!(results_vec.get(1).unwrap().target, mock_id);
        assert!(!results_vec.get(1).unwrap().success);

        // Verify call 2
        assert_eq!(results_vec.get(2).unwrap().target, mock_id);
        assert!(results_vec.get(2).unwrap().success);
    }

    #[test]
    fn test_get_batch_results_empty_when_not_stored() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        for _ in 0..3 {
            calls.push_back(CallDescriptor {
                target: mock_id.clone(),
                function: Symbol::new(&env, "success"),
                required: false,
                instruction_budget: None,
                args: Vec::new(&env),
            });
        }

        // Execute WITHOUT store_results
        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(summary.successes.len(), 3);

        // Retrieve results — should be empty
        let results = client.get_batch_results(&0u64);
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_get_batch_results_nonexistent_batch() {
        let (_env, _admin, client) = setup();

        // Try to get results for a batch that was never executed
        let results = client.get_batch_results(&99u64);
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_get_batch_result_uninitialized_returns_none() {
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);

        // Never initialized — documented to return Ok(None), not NotInitialized.
        assert_eq!(client.try_get_batch_result(&0u64, &0u32), Ok(Ok(None)));
    }

    #[test]
    fn test_get_batch_results_uninitialized_returns_empty() {
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);

        // Never initialized — documented to return Ok(empty), not NotInitialized.
        let results = client.try_get_batch_results(&0u64);
        assert!(results.is_ok());
        assert_eq!(results.unwrap().unwrap().len(), 0);
    }

    #[test]
    fn test_budget_exceeded_count_zero_for_non_budget_failures() {
        // Issue #1638: failures are only labelled budget_exceeded when the host
        // reports a budget error, which never happens for a target returning an
        // error — regardless of whether instruction_budget was set.
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Failing call WITH a budget set — still invoke_failed, not budget_exceeded
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: Some(500_000),
            args: Vec::new(&env),
        });
        // Failing call WITHOUT a budget set
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Successful call with a budget
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: Some(500_000),
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 3);
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 2);
        assert_eq!(budget_failure_count(&env, &summary), 0);
    }

    #[test]
    fn test_simulate_mode_does_not_increment_counter() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &true, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 1);
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 0);
        // Batch counter should NOT increment in simulate mode
        assert_eq!(client.total_batches(), 0);
    }

    #[test]
    fn test_simulate_mode_returns_correct_summary() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &true, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 2);
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 1);
    }

    #[test]
    fn test_optional_panic_increments_failure_count() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 2);
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 1);
    }

    #[test]
    fn test_call_result_event_includes_caller_and_index() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        client.execute_batch(&caller, &calls, &false, &false, &false, &None);

        let all_events = env.events().all();
        let (_, _, data) = all_events
            .iter()
            .find(|(_, topics, _)| {
                topics
                    .get(0)
                    .map(|v| Symbol::from_val(&env, &v) == Symbol::new(&env, "call_result"))
                    .unwrap_or(false)
            })
            .expect("call_result event not found");

        let data_vec = soroban_sdk::Vec::<soroban_sdk::Val>::from_val(&env, &data);
        let event_caller = Address::from_val(&env, &data_vec.get(0).unwrap());
        let event_index = u32::from_val(&env, &data_vec.get(4).unwrap());

        assert_eq!(event_caller, caller);
        assert_eq!(event_index, 0u32);
    }

    #[test]
    fn test_call_failed_event_emitted_with_index_and_contract() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // index 0: optional success
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // index 1: required failure — should emit call_failed
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::RequiredCallFailed)));

        let all_events = env.events().all();
        let (_, _, data) = all_events
            .iter()
            .find(|(_, topics, _)| {
                topics
                    .get(0)
                    .map(|v| Symbol::from_val(&env, &v) == Symbol::new(&env, "call_failed"))
                    .unwrap_or(false)
            })
            .expect("call_failed event not found");

        let data_vec = soroban_sdk::Vec::<soroban_sdk::Val>::from_val(&env, &data);
        let event_index = u32::from_val(&env, &data_vec.get(0).unwrap());
        let event_contract = Address::from_val(&env, &data_vec.get(1).unwrap());
        let event_function = Symbol::from_val(&env, &data_vec.get(2).unwrap());

        assert_eq!(event_index, 1u32);
        assert_eq!(event_contract, mock_id);
        assert_eq!(event_function, Symbol::new(&env, "fail"));
    }

    #[test]
    fn test_total_batches_not_incremented_when_required_call_fails() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::RequiredCallFailed)));
        assert_eq!(client.total_batches(), 0);
    }

    #[test]
    fn test_executing_flag_cleared_after_success() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        client.execute_batch(&caller, &calls, &false, &false, &false, &None);

        // Flag must be cleared — a second call must succeed (not return Reentrancy)
        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_executing_flag_cleared_after_required_failure() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut fail_calls = Vec::new(&env);
        fail_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        // First call fails
        let _ = client.try_execute_batch(&caller, &fail_calls, &false, &false, &false, &None);

        // Flag must be cleared — a subsequent call must not return Reentrancy
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let result = client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(result.is_ok());
    }

    // ── Issue #587: mixed required/optional failure scenarios ─────────────────

    /// 1. First call optional + fails, second required + succeeds
    ///    Batch should succeed with partial results.
    #[test]
    fn test_first_optional_fails_second_required_succeeds() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // First: optional, fails
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Second: required, succeeds
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 2);
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 1);
        assert_eq!(client.total_batches(), 1);
    }

    /// 2. Multiple optional calls all fail — batch should succeed with zero
    ///    successful calls.
    #[test]
    fn test_multiple_optional_calls_all_fail() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        for _ in 0..3 {
            calls.push_back(CallDescriptor {
                target: mock_id.clone(),
                function: Symbol::new(&env, "fail"),
                required: false,
                instruction_budget: None,
                args: Vec::new(&env),
            });
        }

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 3);
        assert_eq!(succeeded, 0);
        assert_eq!(failed, 3);
        assert_eq!(client.total_batches(), 1);
    }

    /// 3. Required call fails after several optional successes.
    ///    Verify the batch aborts with an error and the total_batches counter
    ///    is not incremented. The on-chain behaviour is that all state changes
    ///    (including store_results writes) are rolled back when the invocation
    ///    returns an error.
    #[test]
    fn test_required_fails_after_optional_successes_aborts_batch() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Call 0: optional + success
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 1: optional + success
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 2: required + fail → should abort
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::RequiredCallFailed)));

        // Total batches should NOT be incremented on failure
        assert_eq!(client.total_batches(), 0);

        // Verify reentrancy guard is cleared — subsequent call should succeed
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let second_result =
            client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(second_result.is_ok());
    }

    /// 4. All calls optional, all fail — verify BatchCallResult has correct
    ///    success_count: 0 and failure_count: N.
    #[test]
    fn test_all_optional_all_fail_zero_success_count() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 2);
        assert_eq!(succeeded, 0);
        assert_eq!(failed, 2);
        // Batch counter still increments — the batch "completed" (all optional
        // failures don't abort the batch)
        assert_eq!(client.total_batches(), 1);
    }

    /// fail_fast=true with optional failures — verify the batch stops at the
    /// first optional failure, returns Ok (not an error), increments the batch
    /// counter, and does not execute remaining calls.
    #[test]
    fn test_fail_fast_stops_at_first_optional_failure() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Call 0: optional + success → continues
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 1: optional + fail → abort here when fail_fast=true
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 2: should never be reached
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &true, &None);
        let (total, succeeded, failed) = batch_counts(&summary);
        assert_eq!(total, 2, "only calls 0-1 should be present in the result");
        assert_eq!(succeeded, 1);
        assert_eq!(failed, 1);
        // fail_fast returns Ok — the batch completed early but still counts
        assert_eq!(client.total_batches(), 1);

        let all_events = env.events().all();
        let call_result_count = all_events
            .iter()
            .filter(|(_, topics, _)| {
                topics
                    .get(0)
                    .map(|v| Symbol::from_val(&env, &v) == Symbol::new(&env, "call_result"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(
            call_result_count, 2,
            "only 2 call_result events should be emitted (call index 2 never reached)"
        );

        // Reentrancy guard must be cleared after fail_fast early exit
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let second = client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(second.is_ok());
    }

    /// 5. Alternating required/optional with failures — verify execution stops
    ///    at first required failure. Since state is rolled back on error, the
    ///    optional failures before the abort are not persisted.
    #[test]
    fn test_alternating_required_optional_stops_at_first_required_failure() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        // Call 0: optional + fail → continues (failure recorded in-memory)
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 1: required + success → continues
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 2: optional + fail → continues (failure recorded in-memory)
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 3: required + fail → batch aborts here
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        // Call 4: should never be reached
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::RequiredCallFailed)));
        assert_eq!(client.total_batches(), 0);

        // Verify that calls after the first required failure (index 4) were
        // never executed — the batch stopped at index 3. We can verify this
        // by checking that only 4 call_result events were emitted (indices 0-3).
        // The first required failure triggers an immediate abort.
        let all_events = env.events().all();
        let call_result_count = all_events
            .iter()
            .filter(|(_, topics, _)| {
                topics
                    .get(0)
                    .map(|v| Symbol::from_val(&env, &v) == Symbol::new(&env, "call_result"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(call_result_count, 4, "only calls 0-3 should have executed");

        // Verify reentrancy guard is cleared after failure
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let second_result =
            client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(second_result.is_ok());
    }

    #[test]
    fn test_max_total_gas_none_allows_any_batch() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(1_000_000),
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(2_000_000),
            args: Vec::new(&env),
        });

        // None means no gas cap — should succeed regardless of declared budgets
        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_max_total_gas_within_limit_succeeds() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(500_000),
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(400_000),
            args: Vec::new(&env),
        });

        // Total declared budget = 900_000, limit = 1_000_000 → should pass
        let result =
            client.try_execute_batch(&caller, &calls, &false, &false, &false, &Some(1_000_000u64));
        assert!(result.is_ok());
    }

    #[test]
    fn test_max_total_gas_exactly_at_limit_succeeds() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(600_000),
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(400_000),
            args: Vec::new(&env),
        });

        // Total declared budget = 1_000_000, limit = 1_000_000 → exactly at limit, should pass
        let result =
            client.try_execute_batch(&caller, &calls, &false, &false, &false, &Some(1_000_000u64));
        assert!(result.is_ok());
        let summary = result.unwrap().unwrap();
        assert_eq!(summary.successes.len(), 2);
        assert_eq!(client.total_batches(), 1);
    }

    #[test]
    fn test_args_too_large_fails() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut args = Vec::new(&env);
        for i in 0..21u32 {
            args.push_back(i.into_val(&env));
        }

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args,
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::ArgsTooLarge)));

        // Reentrancy guard must be cleared — a subsequent valid call should succeed.
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id,
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let second = client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(second.is_ok());
    }

    #[test]
    fn test_max_total_gas_exceeded_aborts_before_execution() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(800_000),
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: Some(500_000),
            args: Vec::new(&env),
        });

        // Total declared budget = 1_300_000, limit = 1_000_000 → should fail
        let result =
            client.try_execute_batch(&caller, &calls, &false, &false, &false, &Some(1_000_000u64));
        assert_eq!(result, Err(Ok(MulticallError::GasLimitExceeded)));

        // Reentrancy guard must be cleared — second call with None should proceed
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let second = client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(second.is_ok());
    }

    #[test]
    fn test_max_total_gas_requires_declared_budgets() {
        // Issue #1639: when max_total_gas is Some, calls without an
        // instruction_budget must be rejected rather than silently counting
        // as zero and bypassing the limit.
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &Some(1u64));
        assert_eq!(result, Err(Ok(MulticallError::InvalidConfig)));
        assert_eq!(client.total_batches(), 0);
    }

    #[test]
    fn test_max_total_gas_zero_with_none_budgets_rejected() {
        // Issue #1639: a batch of calls with no declared budgets must not pass
        // max_total_gas = Some(0).
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        for _ in 0..5 {
            calls.push_back(CallDescriptor {
                target: mock_id.clone(),
                function: Symbol::new(&env, "success"),
                required: true,
                instruction_budget: None,
                args: Vec::new(&env),
            });
        }

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &Some(0u64));
        assert_eq!(result, Err(Ok(MulticallError::InvalidConfig)));
        assert_eq!(client.total_batches(), 0);

        // Reentrancy guard must be cleared — a subsequent call must not return Reentrancy.
        let mut ok_calls = Vec::new(&env);
        ok_calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        let second = client.try_execute_batch(&caller, &ok_calls, &false, &false, &false, &None);
        assert!(second.is_ok());
    }

    #[test]
    fn test_contract_error_reported_as_invoke_failed_with_budget() {
        // Issue #1638: a target returning an error must be reported as
        // invoke_failed even when the caller set an instruction_budget.
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: Some(500_000),
            args: Vec::new(&env),
        });

        let summary = client.execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(budget_failure_count(&env, &summary), 0);

        let invoke_msg =
            soroban_sdk::String::from_str(&env, router_common::FAILURE_REASON_INVOKE_FAILED);
        let failure = summary.failures.get(0).unwrap();
        match failure.error {
            router_common::BatchItemError::Custom(ref msg) => assert_eq!(msg, &invoke_msg),
            _ => panic!("expected Custom failure reason"),
        }
    }

    #[test]
    fn test_instance_ttl_extended_after_execute_batch() {
        // Issue #1637: execute_batch must extend the instance storage TTL.
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        client.execute_batch(&caller, &calls, &false, &false, &false, &None);

        env.as_contract(&client.address, || {
            let ttl = env.storage().instance().get_ttl();
            assert!(
                ttl >= INSTANCE_TTL_THRESHOLD,
                "instance TTL should be extended after execute_batch, got {ttl}"
            );
        });
    }

    #[test]
    fn test_batch_executed_event_emitted() {
        let (env, _admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "fail"),
            required: false,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        client.execute_batch(&caller, &calls, &false, &false, &false, &None);

        let events = env.events().all();
        // Find the batch_executed event (last one)
        let batch_exec_topic = Symbol::new(&env, "batch_executed");
        let found = events.iter().any(|e| {
            e.1.get(0)
                .map(|t| Symbol::from_val(&env, &t) == batch_exec_topic)
                .unwrap_or(false)
        });
        assert!(
            found,
            "batch_executed event must be emitted after execute_batch"
        );
    }

    // ── Issue #1342: NotInitialized test coverage ──────────────────────────────

    #[test]
    fn test_execute_batch_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);
        let caller = Address::generate(&env);
        let mock_id = env.register_contract(None, MockContract);

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::NotInitialized)));
    }

    #[test]
    fn test_set_max_batch_size_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);
        let admin = Address::generate(&env);

        let result = client.try_set_max_batch_size(&admin, &5);
        assert_eq!(result, Err(Ok(MulticallError::NotInitialized)));
    }

    #[test]
    fn test_transfer_admin_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let new_admin = Address::generate(&env);

        let result = client.try_transfer_admin(&admin, &new_admin);
        assert_eq!(result, Err(Ok(MulticallError::NotInitialized)));
    }

    #[test]
    fn test_total_batches_returns_not_initialized_when_not_initialized() {
        let env = Env::default();
        let contract_id = env.register_contract(None, RouterMulticall);
        let client = RouterMulticallClient::new(&env, &contract_id);

        let result = client.try_total_batches();
        assert_eq!(result, Err(Ok(MulticallError::NotInitialized)));
    }

    // ── Issue #1330: execute_batch at exact max_batch_size ───────────────────

    /// Issue #1330: verifies that execute_batch succeeds when calls.len() exactly
    /// equals max_batch_size. Previously there was no test for this boundary:
    /// only < max (trivially tested) and > max (BatchTooLarge) were covered.
    #[test]
    fn test_execute_batch_at_exact_max_batch_size_succeeds() {
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        // Set max_batch_size to 3 to keep the test small
        client.set_max_batch_size(&admin, &3);

        let mut calls = Vec::new(&env);
        for _ in 0..3 {
            calls.push_back(CallDescriptor {
                target: mock_id.clone(),
                function: Symbol::new(&env, "success"),
                required: true,
                instruction_budget: None,
                args: Vec::new(&env),
            });
        }

        // Exactly max_batch_size calls — must succeed, not return BatchTooLarge
        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert!(
            result.is_ok(),
            "execute_batch must succeed when calls.len() == max_batch_size"
        );
        let summary = result.unwrap().unwrap();
        assert_eq!(summary.successes.len(), 3);
        assert_eq!(summary.failures.len(), 0);
        assert_eq!(client.total_batches(), 1);
    }

    // ── Issue #1474: Reentrancy guard must be testable ───────────────────────

    /// Issue #1474: the Reentrancy guard in execute_batch must be tested by a
    /// test that actually triggers it — previously every Reentrancy mention in
    /// tests was about it *not* being returned after a call completes.
    #[test]
    fn test_execute_batch_returns_reentrancy_when_executing_flag_set() {
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockContract);
        let caller = Address::generate(&env);

        // Simulate a stuck in-flight call by setting the Executing guard directly.
        env.as_contract(&client.address, || {
            env.storage().instance().set(&DataKey::Executing, &true);
        });

        let mut calls = Vec::new(&env);
        calls.push_back(CallDescriptor {
            target: mock_id.clone(),
            function: Symbol::new(&env, "success"),
            required: true,
            instruction_budget: None,
            args: Vec::new(&env),
        });

        // With the Executing flag set, execute_batch must return Reentrancy.
        let result = client.try_execute_batch(&caller, &calls, &false, &false, &false, &None);
        assert_eq!(result, Err(Ok(MulticallError::Reentrancy)));

        // total_batches must not have incremented.
        assert_eq!(
            client.total_batches(),
            0,
            "total_batches must not increment when Reentrancy is returned"
        );

        // The _ suppresses unused-variable warning for admin
        let _ = admin;
    }
}
