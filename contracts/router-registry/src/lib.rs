#![no_std]

//! # router-registry
//!
//! Central registry for the stellar-router suite.
//! Stores contract addresses keyed by name + version, supports deprecation and lookup.
//!
//! ## Features
//! - Register contracts by name and semantic version
//! - Lookup latest or specific version of a contract
//! - Deprecate old versions
//! - Admin-controlled with ownership transfer

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, String, Symbol, Val, Vec,
};

// ── Storage Keys ──────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    Admin,
    Entry(String, u32),    // (name, version) -> ContractEntry
    Versions(String),      // name -> Vec<u32>
    ContractNames,         // Vec<String> of all registered names
    AddressIndex(Address), // address -> (name, version) for O(1) reverse lookup
}

// ── Types ─────────────────────────────────────────────────────────────────────

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct ContractEntry {
    /// Registered contract address
    pub address: Address,
    /// Human-readable name
    pub name: String,
    /// Version number (monotonically increasing)
    pub version: u32,
    /// Whether this entry has been deprecated
    pub deprecated: bool,
    /// Who registered it
    pub registered_by: Address,
    /// Optional reason recorded when this entry was deprecated
    pub deprecation_reason: Option<String>,
}

/// Input for a single entry in [`RouterRegistry::bulk_register`].
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct BulkRegistrationInput {
    /// Human-readable name to register the contract under.
    pub name: String,
    /// The contract address to register.
    pub address: Address,
    /// Version number; must be non-zero and greater than any existing version for `name`.
    pub version: u32,
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum RegistryError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    NotFound = 4,
    AlreadyRegistered = 5,
    AlreadyDeprecated = 6,
    InvalidVersion = 7,
    VersionNotFound = 8,
    InvalidConstraint = 9,
    AllVersionsDeprecated = 10,
    ContractUnreachable = 11,
    /// Returned by [`RouterRegistry::register_with_check`] when the
    /// supplied `health_fn` symbol is not in the allow-list of
    /// conventionally side-effect-free liveness-probe names.
    InvalidHealthFn = 12,
    /// Returned by [`RouterRegistry::bulk_register`] or
    /// [`RouterRegistry::deprecate_many`] when `entries` exceeds
    /// `MAX_BULK_BATCH_SIZE`.
    BatchTooLarge = 13,
    /// Returned by the registration entry points when `name` is empty,
    /// whitespace-only, longer than 64 bytes, or contains characters
    /// outside `[A-Za-z0-9/-]`.
    InvalidName = 14,
}

// ── Constants ─────────────────────────────────────────────────────────────────

/// Maximum byte length of a version constraint string accepted by
/// [`RouterRegistry::get_latest_with_constraint`].
///
/// `constraint_str_buf` copies the constraint into a fixed-size stack buffer
/// of exactly this size. Both the length guard (`if len > MAX_CONSTRAINT_LEN`)
/// and the buffer declaration (`[0u8; MAX_CONSTRAINT_LEN]`) must use this
/// constant so they stay in sync — a mismatch would cause a panic on
/// out-of-bounds indexing at runtime.
const MAX_PAGE_LIMIT: u32 = 100;

const MAX_CONSTRAINT_LEN: usize = 32;

/// Minimum remaining TTL (in ledgers) before instance storage is extended.
/// ~30 days at 5 s/ledger.
const INSTANCE_TTL_THRESHOLD: u32 = 17280 * 30;

/// Target TTL (in ledgers) applied to instance storage on every entry point.
/// ~60 days at 5 s/ledger.
const INSTANCE_TTL_EXTEND_TO: u32 = 17280 * 60;

/// Maximum number of entries accepted by [`RouterRegistry::bulk_register`] or
/// [`RouterRegistry::deprecate_many`] in a single call, mirroring
/// `router-multicall`'s `max_batch_size` guard against a batch large enough
/// to exceed the transaction's CPU/memory instruction budget. Fixed rather
/// than admin-configurable, since (unlike multicall's arbitrary cross-contract
/// calls) a registry batch item's cost is uniform and predictable.
const MAX_BULK_BATCH_SIZE: u32 = 50;

/// Operator prefix of a parsed version constraint string.
///
/// Constraint strings describe a single flat `u32` version, not a
/// `major.minor.patch` triple, so `Caret` and `Tilde` reduce to an exact match
/// on the numeric value (`version == X`). They are kept as distinct variants
/// only to preserve the accepted input grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstraintOperator {
    Gte,
    Lte,
    Gt,
    Lt,
    Caret,
    Tilde,
    Exact,
}

/// A version constraint parsed once from its string form.
///
/// Produced by [`RouterRegistry::parse_constraint`] and consumed by
/// [`RouterRegistry::matches`] so that a constraint string is decoded and
/// parsed only once per lookup rather than once per candidate version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedConstraint {
    Gte(u32),
    Lte(u32),
    Gt(u32),
    Lt(u32),
    Caret(u32),
    Tilde(u32),
    Exact(u32),
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct RouterRegistry;

#[contractimpl]
impl RouterRegistry {
    /// Replace this contract's WASM after authenticating the configured admin.
    ///
    /// The hash must refer to WASM uploaded to the network before this call.
    /// Instance storage is preserved by Soroban's in-place upgrade operation.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), RegistryError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;
        let event_hash = new_wasm_hash.clone();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_UPGRADED),),
            (caller, event_hash),
        );
        Ok(())
    }
    /// Initialize the registry with an admin address.
    ///
    /// Must be called exactly once before any other function. Sets the admin
    /// who controls all write operations on the registry.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `admin` - The address that will have admin privileges over this registry.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RegistryError::AlreadyInitialized`] — if the contract has already been initialized.
    pub fn initialize(env: Env, admin: Address) -> Result<(), RegistryError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(RegistryError::AlreadyInitialized);
        }
        env.storage().instance().set(&DataKey::Admin, &admin);
        Ok(())
    }

    /// Register a new contract entry.
    ///
    /// Stores a [`ContractEntry`] keyed by `(name, version)`. The `version`
    /// must be greater than all previously registered versions for the same
    /// `name` and must be non-zero. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - A human-readable identifier for the contract.
    /// * `address` - The contract address to register.
    /// * `version` - A monotonically increasing version number (must be > 0 and
    ///   greater than any existing version for `name`).
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RegistryError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RegistryError::InvalidVersion`] — if `version` is 0 or not greater than all existing versions.
    /// * [`RegistryError::AlreadyRegistered`] — if `(name, version)` is already registered.
    /// * [`RegistryError::NotInitialized`] — if the contract has not been initialized.
    pub fn register(
        env: Env,
        caller: Address,
        name: String,
        address: Address,
        version: u32,
    ) -> Result<(), RegistryError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;
        Self::register_entry(&env, &caller, name, address, version)
    }

    /// Register a new contract entry with an optional liveness check.
    ///
    /// When `health_fn` is `Some(_)`, the registry invokes that function
    /// on `address` via a real cross-contract call before storing the
    /// entry, as a passive liveness probe. If the call fails (function
    /// not present or invocation error), registration is rejected with
    /// [`RegistryError::ContractUnreachable`].
    ///
    /// When `health_fn` is `None`, this behaves identically to
    /// [`register`] — no cross-contract call is performed.
    ///
    /// # SECURITY: `health_fn` MUST be side-effect-free (issue #828)
    ///
    /// `try_invoke_contract` is a **real** cross-contract call, not a
    /// read-only host-function simulation. Any state-mutating entry point
    /// named by `health_fn` will execute for real as a consequence of
    /// merely registering the target contract. This includes arbitrary
    /// admin toggles, resets, `increment`-style entry points, or any
    /// other no-arg state-mutating function exposed on the target under
    /// a plausible-sounding name — whether through admin operator error,
    /// a compromised admin key, or a misleading naming convention on the
    /// target contract itself.
    ///
    /// To mitigate this risk, `health_fn` is restricted to a fixed
    /// allow-list of symbols that conventionally denote side-effect-free
    /// liveness probes: `health` or `ping`. Any other symbol is rejected
    /// with [`RegistryError::InvalidHealthFn`] **before** any
    /// cross-contract call is performed, so a non-allow-listed symbol
    /// cannot cause state changes on the target.
    ///
    /// Callers remain responsible for ensuring that the target
    /// contract's implementation of `health` or `ping` is itself
    /// side-effect-free. The allow-list is a name-shape guardrail, not
    /// a behavioural guarantee — a target could still implement `health`
    /// in a state-mutating way.
    ///
    /// # Errors
    /// * [`RegistryError::InvalidHealthFn`] — `health_fn` was supplied
    ///   but its symbol is not in the `health` / `ping` allow-list.
    /// * [`RegistryError::ContractUnreachable`] — `health_fn` was
    ///   allow-listed, but the target contract either does not
    ///   implement it or the invocation failed.
    /// * [`RegistryError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RegistryError::InvalidVersion`] — if `version` is 0 or not
    ///   greater than all existing versions for `name`.
    /// * [`RegistryError::AlreadyRegistered`] — if `(name, version)`
    ///   is already registered.
    /// * [`RegistryError::NotInitialized`] — if the registry has not
    ///   been initialized.
    pub fn register_with_check(
        env: Env,
        caller: Address,
        name: String,
        address: Address,
        version: u32,
        health_fn: Option<Symbol>,
    ) -> Result<(), RegistryError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;

        // Validate the registration (version, duplicates) BEFORE making the
        // cross-contract health call below. A request that is going to be
        // rejected anyway must not pay the cost of — or risk the side
        // effects of — invoking the target contract (issue #1445).
        Self::validate_registration(&env, &name, &address, version)?;

        if let Some(fn_sym) = health_fn {
            // SECURITY (issue #828): `try_invoke_contract` is a real
            // cross-contract call — not a read-only simulation — so the
            // symbol chosen here is reachable arbitrary code on the
            // target. Restrict to the documented allow-list BEFORE any
            // call is dispatched so a non-allow-listed symbol cannot
            // trigger state-mutating entry points on the target during
            // registration.
            if !Self::is_allowed_health_fn(&env, &fn_sym) {
                return Err(RegistryError::InvalidHealthFn);
            }

            let args: Vec<Val> = Vec::new(&env);
            if env
                .try_invoke_contract::<Val, Val>(&address, &fn_sym, args)
                .is_err()
            {
                return Err(RegistryError::ContractUnreachable);
            }
        }

        // `validate_registration` already ran above, so write directly
        // rather than re-validating via `register_entry`.
        Self::write_entry(&env, &caller, name, address, version);
        Ok(())
    }

    /// Register multiple contract entries in one call.
    ///
    /// Each entry is validated against both existing storage and the other
    /// entries earlier in this same batch (to catch two entries in one call
    /// sharing a `(name, version)`, or a non-ascending version for the same
    /// `name` within the batch) before being written.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `entries` - The contract entries to register, up to `MAX_BULK_BATCH_SIZE`.
    /// * `fail_fast` - If `true`, validation stops at the first invalid entry:
    ///   the returned [`router_common::BatchResult`] contains exactly one
    ///   failure (for that entry) and no successes, and nothing after it in
    ///   the batch — valid or not — is written or recorded. If `false`, every
    ///   entry is validated and (if valid) registered independently; the
    ///   result contains one success-or-failure entry per input index,
    ///   regardless of how many earlier entries failed.
    ///
    /// # Returns
    /// A [`router_common::BatchResult`] with one [`router_common::BatchSuccess`]
    /// or [`router_common::BatchFailure`] per processed entry, indexed by the
    /// entry's position in `entries`. The call itself still returns `Ok` even
    /// when individual entries fail — per-entry failures are reported inside
    /// the `BatchResult`, not via the outer `Result`.
    ///
    /// # Errors
    /// * [`RegistryError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RegistryError::BatchTooLarge`] — if `entries.len()` exceeds `MAX_BULK_BATCH_SIZE`.
    /// * [`RegistryError::NotInitialized`] — if the contract has not been initialized.
    pub fn bulk_register(
        env: Env,
        caller: Address,
        entries: Vec<BulkRegistrationInput>,
        fail_fast: bool,
    ) -> Result<router_common::BatchResult, RegistryError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;
        if entries.len() > MAX_BULK_BATCH_SIZE {
            return Err(RegistryError::BatchTooLarge);
        }
        let mut result = router_common::BatchResult::new(&env);

        if fail_fast {
            // Pre-validate every entry against existing storage AND against
            // entries earlier in this same batch (`seen`) — nothing is
            // written until the second loop, so validate_registration alone
            // would not catch two entries in one batch sharing a
            // (name, version), and the second loop below skips
            // re-validation entirely (see write_entry's doc comment).
            let mut seen: Vec<(String, u32)> = Vec::new(&env);
            for (index, entry) in entries.iter().enumerate() {
                let idx = index as u32;
                let is_intra_batch_dup = seen
                    .iter()
                    .any(|(n, v)| n == entry.name && v == entry.version);
                if is_intra_batch_dup {
                    result.record_failure(
                        idx,
                        Self::registry_error_to_batch(&env, RegistryError::AlreadyRegistered),
                    );
                    // #1444: emit the aggregate completion event on every
                    // early-return path, not just the validate_registration
                    // one below, so event-only subscribers can always see
                    // that the batch ran.
                    Self::emit_bulk_register_completed(&env, &caller, &result);
                    return Ok(result);
                }
                // #1443: also reject a version that is not strictly greater
                // than the highest version already accepted for this name
                // earlier in the same batch. `validate_registration` alone
                // only compares against storage, so two entries for the same
                // name within one fail_fast batch (e.g. (x,2) then (x,1))
                // would otherwise both pass and break the ascending
                // `Versions` invariant.
                let highest_in_batch = seen
                    .iter()
                    .filter(|(n, _)| n == &entry.name)
                    .map(|(_, v)| v)
                    .max();
                if let Some(highest) = highest_in_batch {
                    if entry.version <= highest {
                        result.record_failure(
                            idx,
                            Self::registry_error_to_batch(&env, RegistryError::InvalidVersion),
                        );
                        Self::emit_bulk_register_completed(&env, &caller, &result);
                        return Ok(result);
                    }
                }
                if let Err(err) =
                    Self::validate_registration(&env, &entry.name, &entry.address, entry.version)
                {
                    result.record_failure(idx, Self::registry_error_to_batch(&env, err));
                    Self::emit_bulk_register_completed(&env, &caller, &result);
                    return Ok(result);
                }
                seen.push_back((entry.name.clone(), entry.version));
            }
            for (index, entry) in entries.iter().enumerate() {
                Self::write_entry(
                    &env,
                    &caller,
                    entry.name.clone(),
                    entry.address.clone(),
                    entry.version,
                );
                result.record_success(index as u32);
            }
        } else {
            for (index, entry) in entries.iter().enumerate() {
                let idx = index as u32;
                match Self::validate_registration(&env, &entry.name, &entry.address, entry.version)
                {
                    Ok(()) => match Self::register_entry(
                        &env,
                        &caller,
                        entry.name.clone(),
                        entry.address.clone(),
                        entry.version,
                    ) {
                        Ok(()) => result.record_success(idx),
                        Err(err) => {
                            result.record_failure(idx, Self::registry_error_to_batch(&env, err));
                        }
                    },
                    Err(err) => {
                        result.record_failure(idx, Self::registry_error_to_batch(&env, err));
                    }
                }
            }
        }

        Self::emit_bulk_register_completed(&env, &caller, &result);
        Ok(result)
    }

    /// Look up a contract by name and specific version.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The human-readable name of the contract.
    /// * `version` - The exact version number to retrieve.
    ///
    /// # Returns
    /// The [`ContractEntry`] for `(name, version)`.
    ///
    /// # Errors
    /// * [`RegistryError::NotFound`] — if no entry exists for `(name, version)`.
    pub fn get(env: Env, name: String, version: u32) -> Result<ContractEntry, RegistryError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Entry(name, version))
            .ok_or(RegistryError::NotFound)
    }

    /// Check whether a specific version of a contract has been deprecated.
    ///
    /// This is a lightweight view alternative to calling [`get`] and reading
    /// `.deprecated` off the full [`ContractEntry`]. Callers who only need to
    /// know the deprecation status (e.g. a UI rendering a deprecation badge)
    /// can avoid fetching and discarding the rest of the entry.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The human-readable name of the contract.
    /// * `version` - The exact version number to query.
    ///
    /// # Returns
    /// `true` if the entry is deprecated, `false` otherwise.
    ///
    /// # Errors
    /// * [`RegistryError::NotFound`] — if no entry exists for `(name, version)`.
    pub fn is_deprecated(env: Env, name: String, version: u32) -> Result<bool, RegistryError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Entry(name, version))
            .map(|entry: ContractEntry| entry.deprecated)
            .ok_or(RegistryError::NotFound)
    }

    /// Get the latest (highest version) non-deprecated entry for a name.
    ///
    /// Iterates registered versions in descending order and returns the first
    /// entry that has not been deprecated.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The human-readable name of the contract.
    ///
    /// # Returns
    /// The most recent non-deprecated [`ContractEntry`] for `name`.
    ///
    /// # Errors
    /// * [`RegistryError::NotFound`] — if `name` has no registered versions.
    /// * [`RegistryError::AllVersionsDeprecated`] — if `name` has registered
    ///   versions but every one of them is deprecated.
    pub fn get_latest(env: Env, name: String) -> Result<ContractEntry, RegistryError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let versions = Self::get_versions_list(&env, &name);
        if versions.is_empty() {
            return Err(RegistryError::NotFound);
        }
        Self::latest_non_deprecated(&env, &name, &versions)
    }

    /// Get the latest non-deprecated entry matching a version constraint.
    ///
    /// Accepts an optional version constraint string (e.g., ">=2", "<=5",
    /// "^3", "~3", or a bare version number "3"). Versions are flat integers
    /// (`u32`), not `major.minor.patch` triples, so the caret (`^X`) and
    /// tilde (`~X`) operators are equivalent to an exact match on `X`.
    /// Returns the highest non-deprecated version satisfying the constraint.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The human-readable name of the contract.
    /// * `constraint` - Optional version constraint (e.g., ">=2").
    ///
    /// # Returns
    /// The most recent non-deprecated [`ContractEntry`] matching the constraint.
    ///
    /// # Errors
    /// * [`RegistryError::NotFound`] — if no matching entry exists.
    /// * [`RegistryError::InvalidConstraint`] — if constraint format is invalid.
    pub fn get_latest_with_constraint(
        env: Env,
        name: String,
        constraint: Option<String>,
    ) -> Result<ContractEntry, RegistryError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let versions = Self::get_versions_list(&env, &name);

        // If no constraint, delegate to the shared helper (same semantics as get_latest)
        if constraint.is_none() {
            if versions.is_empty() {
                return Err(RegistryError::NotFound);
            }
            return Self::latest_non_deprecated(&env, &name, &versions);
        }

        let constraint_str = constraint.unwrap();

        Self::validate_constraint(&constraint_str)?;

        if versions.is_empty() {
            return Err(RegistryError::NotFound);
        }

        // Parse the constraint once up front so the descending-order loop
        // below only performs a cheap comparison per candidate version.
        let parsed = Self::parse_constraint(&constraint_str)?;

        // Find the latest matching non-deprecated version, walking newest-first.
        let (found, any_constraint_match) = Self::latest_matching(&env, &name, &versions, |v| {
            Ok(Self::matches(v, &parsed))
        })?;
        match found {
            Some(entry) => Ok(entry),
            None if any_constraint_match => Err(RegistryError::AllVersionsDeprecated),
            None => Err(RegistryError::NotFound),
        }
    }

    /// Deprecate a specific version of a contract.
    ///
    /// Marks the entry for `(name, version)` as deprecated so it will be
    /// skipped by `get_latest`. Caller must be the admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The human-readable name of the contract.
    /// * `version` - The version number to deprecate.
    /// * `reason` - Optional human-readable reason for the deprecation.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RegistryError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RegistryError::VersionNotFound`] — if no entry exists for `(name, version)`.
    /// * [`RegistryError::AlreadyDeprecated`] — if the entry is already deprecated.
    /// * [`RegistryError::NotInitialized`] — if the contract has not been initialized.
    pub fn deprecate(
        env: Env,
        caller: Address,
        name: String,
        version: u32,
        reason: Option<String>,
    ) -> Result<(), RegistryError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;
        Self::deprecate_one(&env, name, version, reason)
    }

    /// Deprecate all registered versions of `name`.
    ///
    /// Already-deprecated versions are skipped rather than aborting the whole
    /// call. The same optional `reason` is applied uniformly to every version
    /// of `name` that gets deprecated.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `name` - The human-readable name of the contract.
    /// * `reason` - Optional human-readable reason for the deprecation, applied
    ///   to every version of `name`.
    ///
    /// # Returns
    /// `Ok(())` on success.
    ///
    /// # Errors
    /// * [`RegistryError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RegistryError::NotFound`] — if `name` has never been registered.
    /// * [`RegistryError::NotInitialized`] — if the contract has not been initialized.
    pub fn deprecate_all_versions(
        env: Env,
        caller: Address,
        name: String,
        reason: Option<String>,
    ) -> Result<(), RegistryError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;
        let versions = Self::get_versions_list(&env, &name);
        if versions.is_empty() {
            return Err(RegistryError::NotFound);
        }
        for v in versions.iter() {
            // Skip already-deprecated entries rather than aborting
            let _ = Self::deprecate_one(&env, name.clone(), v, reason.clone());
        }
        Ok(())
    }

    fn deprecate_one(
        env: &Env,
        name: String,
        version: u32,
        reason: Option<String>,
    ) -> Result<(), RegistryError> {
        let mut entry: ContractEntry = env
            .storage()
            .instance()
            .get(&DataKey::Entry(name.clone(), version))
            .ok_or(RegistryError::VersionNotFound)?;

        if entry.deprecated {
            return Err(RegistryError::AlreadyDeprecated);
        }

        entry.deprecated = true;
        entry.deprecation_reason = reason.clone();
        env.storage()
            .instance()
            .set(&DataKey::Entry(name.clone(), version), &entry);
        env.events().publish(
            (Symbol::new(env, router_common::EVENT_CONTRACT_DEPRECATED),),
            (name, version, reason),
        );
        Ok(())
    }

    /// Deprecate multiple contract versions in a single call.
    ///
    /// Each entry is processed independently and records either a success or
    /// a failure in the returned [`router_common::BatchResult`]. Individual
    /// entry failures do not make the whole call fail. Processing stops after
    /// the first failed entry when `fail_fast` is `true`; otherwise, all
    /// entries are attempted. The batch may contain at most
    /// `MAX_BULK_BATCH_SIZE` entries.
    ///
    /// Result indices are zero-based positions in `entries`. A successful
    /// entry marks its contract version as deprecated and stores its optional
    /// reason.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `caller` - The address initiating the call; must be the admin.
    /// * `entries` - Tuples of `(name, version, reason)` identifying the
    ///   contract versions to deprecate. `reason` is an optional
    ///   human-readable deprecation reason stored for that version.
    /// * `fail_fast` - If `true`, stop processing after the first failed
    ///   entry. If `false`, continue processing the remaining entries.
    ///
    /// # Returns
    /// `Ok` with a [`router_common::BatchResult`]. Its `successes` list
    /// contains the zero-based indices of successfully deprecated entries;
    /// its `failures` list contains the zero-based indices and
    /// [`router_common::BatchItemError`] for entries that could not be
    /// deprecated. For example, a missing version or an already-deprecated
    /// version is recorded as an item failure.
    ///
    /// # Errors
    /// * [`RegistryError::Unauthorized`] — if `caller` is not the admin.
    /// * [`RegistryError::BatchTooLarge`] — if `entries` contains more than
    ///   `MAX_BULK_BATCH_SIZE` entries.
    /// * [`RegistryError::NotInitialized`] — if the registry has not been
    ///   initialized.
    ///
    /// These errors fail the whole call. By contrast, failures while
    /// processing individual entries are returned in the `BatchResult` and
    /// do not produce an outer error.
    pub fn deprecate_many(
        env: Env,
        caller: Address,
        entries: Vec<(String, u32, Option<String>)>,
        fail_fast: bool,
    ) -> Result<router_common::BatchResult, RegistryError> {
        caller.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &caller, &DataKey::Admin, RegistryError)?;
        if entries.len() > MAX_BULK_BATCH_SIZE {
            return Err(RegistryError::BatchTooLarge);
        }
        let mut result = router_common::BatchResult::new(&env);
        for (index, (name, version, reason)) in entries.iter().enumerate() {
            let idx = index as u32;
            match Self::deprecate_one(&env, name.clone(), version, reason.clone()) {
                Ok(()) => result.record_success(idx),
                Err(err) => {
                    result.record_failure(idx, Self::registry_error_to_batch(&env, err));
                    if fail_fast {
                        break;
                    }
                }
            }
        }
        Self::emit_deprecate_many_completed(&env, &caller, &result);
        Ok(result)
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
    /// * [`RegistryError::Unauthorized`] — if `current` is not the admin.
    /// * [`RegistryError::NotInitialized`] — if the contract has not been initialized.
    pub fn transfer_admin(
        env: Env,
        current: Address,
        new_admin: Address,
    ) -> Result<(), RegistryError> {
        current.require_auth();
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        router_common::require_admin_simple!(&env, &current, &DataKey::Admin, RegistryError)?;
        router_common::admin_transfer_complete!(&env, &current, &new_admin, &DataKey::Admin);
        Ok(())
    }

    /// Get the current admin.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// The [`Address`] of the current admin.
    ///
    /// # Errors
    /// * [`RegistryError::NotInitialized`] — if the contract has not been initialized.
    pub fn admin(env: Env) -> Result<Address, RegistryError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(RegistryError::NotInitialized)
    }

    /// Get all registered versions for a name.
    ///
    /// Returns the list of version numbers that have been registered under
    /// `name`, in the order they were registered (ascending).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The human-readable name of the contract.
    ///
    /// # Returns
    /// A [`Vec<u32>`] of version numbers. Returns an empty vector if `name`
    /// has no registered versions.
    pub fn versions(env: Env, name: String) -> Vec<u32> {
        Self::versions_paginated(env, name, 0, MAX_PAGE_LIMIT)
    }

    pub fn versions_paginated(env: Env, name: String, start: u32, limit: u32) -> Vec<u32> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        // Invariant: versions for a given `name` are stored in ascending order.
        //
        // This is guaranteed by `register_entry()` enforcing that each new
        // `version` is strictly greater than all existing versions for the
        // same name and then appending to the end of the stored list.
        let versions = Self::get_versions_list(&env, &name);
        let mut page = Vec::new(&env);
        let end = start.saturating_add(limit.min(MAX_PAGE_LIMIT)).min(versions.len());
        let mut i = start;
        while i < end { page.push_back(versions.get(i).unwrap()); i += 1; }
        page
    }

    /// Get all contract entries for a name.
    ///
    /// Returns all [`ContractEntry`] structs for `name`, including deprecated ones,
    /// in version order (ascending).
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `name` - The human-readable name of the contract.
    ///
    /// # Returns
    /// A [`Vec<ContractEntry>`] of all entries for `name`.
    pub fn get_all_versions(env: Env, name: String) -> Vec<ContractEntry> {
        Self::get_all_versions_paginated(env, name, 0, MAX_PAGE_LIMIT)
    }

    pub fn get_all_versions_paginated(
        env: Env, name: String, start: u32, limit: u32,
    ) -> Vec<ContractEntry> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let versions = Self::get_versions_list(&env, &name);
        let limit = limit.min(MAX_PAGE_LIMIT);
        let mut skipped = 0u32;
        let mut entries = Vec::new(&env);
        for v in versions.iter() {
            if let Some(entry) = env
                .storage()
                .instance()
                .get(&DataKey::Entry(name.clone(), v))
            {
                if skipped < start { skipped += 1; continue; }
                if entries.len() >= limit { break; }
                entries.push_back(entry);
            }
        }
        entries
    }

    /// Returns all registered contract names in registration order.
    ///
    /// Returns a list of all unique contract names that have been registered,
    /// in the order they were first registered.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// A [`Vec<String>`] of all registered contract names.
    pub fn get_all_names(env: Env) -> Vec<String> {
        Self::get_all_names_paginated(env, 0, MAX_PAGE_LIMIT)
    }

    pub fn get_all_names_paginated(env: Env, start: u32, limit: u32) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let names: Vec<String> = env.storage().instance().get(&DataKey::ContractNames).unwrap_or_else(|| Vec::new(&env));
        let mut page = Vec::new(&env);
        let end = start.saturating_add(limit.min(MAX_PAGE_LIMIT)).min(names.len());
        let mut i = start;
        while i < end { page.push_back(names.get(i).unwrap()); i += 1; }
        page
    }

    /// Find the registry entry for a given contract address (O(1) reverse lookup).
    ///
    /// Uses the address index written by `register()` to look up the entry
    /// in constant time. Returns `None` if the address is not registered.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `address` - The contract address to look up.
    ///
    /// # Returns
    /// An [`Option<ContractEntry>`] containing the entry if found, `None` otherwise.
    pub fn get_entry_by_address(env: Env, address: Address) -> Option<ContractEntry> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let (name, version): (String, u32) = env
            .storage()
            .instance()
            .get(&DataKey::AddressIndex(address))?;
        env.storage().instance().get(&DataKey::Entry(name, version))
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    /// Aggregate completion event for `bulk_register`, published under the
    /// registry-specific `bulk_register_completed` topic so a subscriber
    /// watching only the event stream can see that a batch ran (and how it
    /// went) even when every item in it failed — per-item events alone don't
    /// cover that.
    ///
    /// This deliberately does NOT reuse `router-multicall`'s `batch_executed`
    /// topic: that topic carries a different payload shape, and sharing it
    /// would force indexers to know which contract emitted an event in order
    /// to decode it (issue #1644).
    fn emit_bulk_register_completed(
        env: &Env,
        caller: &Address,
        result: &router_common::BatchResult,
    ) {
        env.events().publish(
            (Symbol::new(env, router_common::EVENT_BULK_REGISTER_COMPLETED),),
            (
                caller.clone(),
                soroban_sdk::String::from_str(env, "bulk_register"),
                result.successes.len(),
                result.failures.len(),
            ),
        );
    }

    /// Aggregate completion event for `deprecate_many`, published under the
    /// registry-specific `deprecate_many_completed` topic — see
    /// `emit_bulk_register_completed` for why this is not `batch_executed`.
    fn emit_deprecate_many_completed(
        env: &Env,
        caller: &Address,
        result: &router_common::BatchResult,
    ) {
        env.events().publish(
            (Symbol::new(env, router_common::EVENT_DEPRECATE_MANY_COMPLETED),),
            (
                caller.clone(),
                soroban_sdk::String::from_str(env, "deprecate_many"),
                result.successes.len(),
                result.failures.len(),
            ),
        );
    }

    fn registry_error_to_batch(env: &Env, err: RegistryError) -> router_common::BatchItemError {
        match err {
            RegistryError::AlreadyRegistered => router_common::BatchItemError::AlreadyExists,
            RegistryError::InvalidVersion => router_common::BatchItemError::InvalidMetadata,
            RegistryError::Unauthorized => router_common::BatchItemError::Unauthorized,
            RegistryError::InvalidConstraint => router_common::BatchItemError::InvalidMetadata,
            RegistryError::NotInitialized => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "NotInitialized"),
            ),
            RegistryError::AlreadyInitialized => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "AlreadyInitialized"),
            ),
            RegistryError::NotFound => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "NotFound"),
            ),
            RegistryError::AlreadyDeprecated => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "AlreadyDeprecated"),
            ),
            RegistryError::VersionNotFound => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "VersionNotFound"),
            ),
            RegistryError::AllVersionsDeprecated => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "AllVersionsDeprecated"),
            ),
            RegistryError::ContractUnreachable => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "ContractUnreachable"),
            ),
            RegistryError::InvalidHealthFn => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "InvalidHealthFn"),
            ),
            RegistryError::BatchTooLarge => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "BatchTooLarge"),
            ),
            RegistryError::InvalidName => router_common::BatchItemError::InvalidName,
        }
    }

    fn validate_registration(
        env: &Env,
        name: &String,
        address: &Address,
        version: u32,
    ) -> Result<(), RegistryError> {
        if !router_common::validate_contract_name(name) {
            return Err(RegistryError::InvalidName);
        }
        if version == 0 {
            return Err(RegistryError::InvalidVersion);
        }
        if env
            .storage()
            .instance()
            .has(&DataKey::Entry(name.clone(), version))
        {
            return Err(RegistryError::AlreadyRegistered);
        }
        let versions = Self::get_versions_list(env, name);
        if let Some(last) = versions.last() {
            if version <= last {
                return Err(RegistryError::InvalidVersion);
            }
        }
        // Reject re-registration of an address that already maps to a
        // different name, so the reverse-lookup index is never silently
        // overwritten (issue #1022).
        if let Some((existing_name, _existing_version)) = env
            .storage()
            .instance()
            .get::<_, (String, u32)>(&DataKey::AddressIndex(address.clone()))
        {
            if existing_name != *name {
                return Err(RegistryError::AlreadyRegistered);
            }
        }
        Ok(())
    }

    fn register_entry(
        env: &Env,
        caller: &Address,
        name: String,
        address: Address,
        version: u32,
    ) -> Result<(), RegistryError> {
        Self::validate_registration(env, &name, &address, version)?;
        Self::write_entry(env, caller, name, address, version);
        Ok(())
    }

    /// Writes a validated contract entry — callers must have already called
    /// `validate_registration` for `(name, version)` themselves. Split out of
    /// `register_entry` so a caller that pre-validates a whole batch (e.g.
    /// `bulk_register`'s `fail_fast` path) doesn't pay for the same
    /// `validate_registration` storage reads twice per entry.
    fn write_entry(env: &Env, caller: &Address, name: String, address: Address, version: u32) {
        let entry = ContractEntry {
            address: address.clone(),
            name: name.clone(),
            version,
            deprecated: false,
            registered_by: caller.clone(),
            deprecation_reason: None,
        };

        env.storage()
            .instance()
            .set(&DataKey::Entry(name.clone(), version), &entry);

        let mut versions = Self::get_versions_list(env, &name);
        let is_new_name = versions.is_empty();
        versions.push_back(version);
        env.storage()
            .instance()
            .set(&DataKey::Versions(name.clone()), &versions);

        if is_new_name {
            let mut names: Vec<String> = env
                .storage()
                .instance()
                .get(&DataKey::ContractNames)
                .unwrap_or_else(|| Vec::new(env));
            names.push_back(name.clone());
            env.storage()
                .instance()
                .set(&DataKey::ContractNames, &names);
        }

        env.storage().instance().set(
            &DataKey::AddressIndex(address.clone()),
            &(name.clone(), version),
        );

        env.events().publish(
            (Symbol::new(env, router_common::EVENT_CONTRACT_REGISTERED),),
            (name, version, address),
        );
    }

    /// Returns `true` when `fn_sym` is in the documented allow-list of
    /// side-effect-free liveness-probe names accepted by
    /// [`RouterRegistry::register_with_check`].
    ///
    /// Currently: `health` and `ping`. The allow-list is intentionally
    /// small so that the registry cannot be coerced into invoking an
    /// arbitrary — and potentially state-mutating — entry point on the
    /// target contract via a misleading or accidental name (issue #828).
    fn is_allowed_health_fn(env: &Env, fn_sym: &Symbol) -> bool {
        // Dereference `&Symbol` to `Symbol` to compare `Symbol == Symbol`
        // rather than `Symbol == &Symbol` — the latter requires
        // `PartialEq<&Symbol>` which is not part of the documented surface
        // for `soroban_sdk::Symbol` across SDK versions.
        *fn_sym == Symbol::new(env, "health") || *fn_sym == Symbol::new(env, "ping")
    }

    /// Iterates `versions` in descending order and returns the first
    /// [`ContractEntry`] for `name` for which `matches` returns `Ok(true)`
    /// and which is not deprecated. Also returns whether any version matched
    /// `matches` at all (regardless of deprecation), so callers can
    /// distinguish "nothing matched the filter" from "every match was
    /// deprecated".
    ///
    /// This is the single shared implementation of "walk versions newest
    /// first, apply an optional filter, skip deprecated entries" used by
    /// [`latest_non_deprecated`](Self::latest_non_deprecated) (via an
    /// always-true filter) and the constrained branch of
    /// [`get_latest_with_constraint`](Self::get_latest_with_constraint).
    /// Any future change to "how we walk versions looking for a match" only
    /// needs to be made here.
    ///
    /// Performance invariant (issue #1001): the `matches` predicate must be
    /// evaluated *before* the `DataKey::Entry` storage read below, so a
    /// version the filter rules out costs no storage fetch at all — the
    /// scan only pays for entries it actually intends to inspect for
    /// deprecation. Do not reorder these two steps.
    fn latest_matching(
        env: &Env,
        name: &String,
        versions: &Vec<u32>,
        mut matches: impl FnMut(u32) -> Result<bool, RegistryError>,
    ) -> Result<(Option<ContractEntry>, bool), RegistryError> {
        let mut any_match = false;
        let len = versions.len();
        let mut i = len;
        while i > 0 {
            i -= 1;
            let v = versions.get(i).ok_or(RegistryError::NotFound)?;
            if !matches(v)? {
                continue;
            }
            any_match = true;
            let entry: ContractEntry = env
                .storage()
                .instance()
                .get(&DataKey::Entry(name.clone(), v))
                .ok_or(RegistryError::NotFound)?;
            if !entry.deprecated {
                return Ok((Some(entry), any_match));
            }
        }
        Ok((None, any_match))
    }

    /// Returns the latest non-deprecated [`ContractEntry`] for `name`.
    ///
    /// This is the single shared implementation used by both
    /// [`get_latest`](Self::get_latest) and the "no constraint" branch of
    /// [`get_latest_with_constraint`](Self::get_latest_with_constraint).
    ///
    /// # Errors
    /// * [`RegistryError::NotFound`] — if a version index lookup fails.
    /// * [`RegistryError::AllVersionsDeprecated`] — if every version is deprecated.
    fn latest_non_deprecated(
        env: &Env,
        name: &String,
        versions: &Vec<u32>,
    ) -> Result<ContractEntry, RegistryError> {
        let (found, _) = Self::latest_matching(env, name, versions, |_| Ok(true))?;
        found.ok_or(RegistryError::AllVersionsDeprecated)
    }

    fn get_versions_list(env: &Env, name: &String) -> Vec<u32> {
        env.storage()
            .instance()
            .get(&DataKey::Versions(name.clone()))
            .unwrap_or(Vec::new(env))
    }

    /// Copy a short `soroban_sdk::String` into a stack buffer and view it as `&str`.
    ///
    /// `soroban_sdk::String` doesn't implement `Display`/`ToString` on the wasm
    /// target, so constraint strings (which are always short) are read via
    /// `copy_into_slice` instead of allocating.
    fn constraint_str_buf(
        constraint: &String,
    ) -> Result<([u8; MAX_CONSTRAINT_LEN], usize), RegistryError> {
        let len = constraint.len() as usize;
        if len > MAX_CONSTRAINT_LEN {
            return Err(RegistryError::InvalidConstraint);
        }
        let mut buf = [0u8; MAX_CONSTRAINT_LEN];
        constraint.copy_into_slice(&mut buf[..len]);
        Ok((buf, len))
    }

    /// Validate that a constraint string uses a supported format before use.
    ///
    /// Supported formats: `>=X`, `<=X`, `>X`, `<X`, `^X`, `~X`, or an exact
    /// version number `X`, where `X` is a non-negative integer.
    ///
    /// # Errors
    /// * [`RegistryError::InvalidConstraint`] — if the format is not recognised.
    fn validate_constraint(constraint: &String) -> Result<(), RegistryError> {
        let (buf, len) = Self::constraint_str_buf(constraint)?;
        let s = core::str::from_utf8(&buf[..len]).map_err(|_| RegistryError::InvalidConstraint)?;
        Self::parse_constraint_str(s).map(|_| ())
    }

    /// Parse a constraint string into its operator prefix and numeric value.
    ///
    /// This is the single source of truth for the constraint grammar
    /// (`>=X`, `<=X`, `>X`, `<X`, `^X`, `~X`, or an exact version `X`),
    /// shared by [`validate_constraint`](Self::validate_constraint) and
    /// [`parse_constraint`](Self::parse_constraint) so a grammar change only
    /// needs to be made in one place.
    fn parse_constraint_str(s: &str) -> Result<(ConstraintOperator, u32), RegistryError> {
        let (op, num_part) = if let Some(rest) = s.strip_prefix(">=") {
            (ConstraintOperator::Gte, rest)
        } else if let Some(rest) = s.strip_prefix("<=") {
            (ConstraintOperator::Lte, rest)
        } else if let Some(rest) = s.strip_prefix('>') {
            (ConstraintOperator::Gt, rest)
        } else if let Some(rest) = s.strip_prefix('<') {
            (ConstraintOperator::Lt, rest)
        } else if let Some(rest) = s.strip_prefix('^') {
            (ConstraintOperator::Caret, rest)
        } else if let Some(rest) = s.strip_prefix('~') {
            (ConstraintOperator::Tilde, rest)
        } else {
            (ConstraintOperator::Exact, s)
        };
        let value = num_part
            .parse::<u32>()
            .map_err(|_| RegistryError::InvalidConstraint)?;
        Ok((op, value))
    }

    /// Parse a `soroban_sdk::String` constraint into a [`ParsedConstraint`].
    ///
    /// Copies the constraint into a stack buffer once and delegates to the
    /// shared grammar parser, so callers that evaluate many candidate
    /// versions against the same constraint can parse it a single time.
    fn parse_constraint(constraint: &String) -> Result<ParsedConstraint, RegistryError> {
        let (buf, len) = Self::constraint_str_buf(constraint)?;
        let constraint_str =
            core::str::from_utf8(&buf[..len]).map_err(|_| RegistryError::InvalidConstraint)?;
        let (op, base) = Self::parse_constraint_str(constraint_str)?;
        Ok(match op {
            ConstraintOperator::Gte => ParsedConstraint::Gte(base),
            ConstraintOperator::Lte => ParsedConstraint::Lte(base),
            ConstraintOperator::Gt => ParsedConstraint::Gt(base),
            ConstraintOperator::Lt => ParsedConstraint::Lt(base),
            ConstraintOperator::Caret => ParsedConstraint::Caret(base),
            ConstraintOperator::Tilde => ParsedConstraint::Tilde(base),
            ConstraintOperator::Exact => ParsedConstraint::Exact(base),
        })
    }

    /// Cheap comparison of a candidate `version` against an already-parsed
    /// constraint. Performs no allocation, copying or parsing.
    fn matches(version: u32, parsed: &ParsedConstraint) -> bool {
        match *parsed {
            ParsedConstraint::Gte(base) => version >= base,
            ParsedConstraint::Lte(base) => version <= base,
            ParsedConstraint::Gt(base) => version > base,
            ParsedConstraint::Lt(base) => version < base,
            // Versions are flat integers, so caret and tilde both reduce to an
            // exact match (see the `ConstraintOperator` doc).
            ParsedConstraint::Caret(base)
            | ParsedConstraint::Tilde(base)
            | ParsedConstraint::Exact(base) => version == base,
        }
    }

    fn version_matches_constraint(
        version: u32,
        constraint: &String,
    ) -> Result<bool, RegistryError> {
        let parsed = Self::parse_constraint(constraint)?;
        Ok(Self::matches(version, &parsed))
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events},
        vec, Env, IntoVal, String,
    };

    fn setup() -> (Env, Address, RouterRegistryClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterRegistry);
        let client = RouterRegistryClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin);
        (env, admin, client)
    }

    #[test]
    fn test_initialize() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterRegistry);
        let client = RouterRegistryClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let result = client.try_initialize(&admin);
        assert!(result.is_ok());
    }

    #[test]
    fn test_double_initialize_fails() {
        let (_, admin, client) = setup();
        let result = client.try_initialize(&admin);
        assert_eq!(result, Err(Ok(RegistryError::AlreadyInitialized)));
    }

    #[test]
    fn test_register_before_initialize_returns_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterRegistry);
        let client = RouterRegistryClient::new(&env, &contract_id);
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let result = client.try_register(&Address::generate(&env), &name, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::NotInitialized)));
    }

    #[test]
    fn test_register_and_get() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let entry = client.get(&name, &1);
        assert_eq!(entry.address, addr);
        assert_eq!(entry.version, 1);
        assert!(!entry.deprecated);
    }

    #[test]
    fn test_register_version_zero_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let result = client.try_register(&admin, &name, &addr, &0);
        assert_eq!(result, Err(Ok(RegistryError::InvalidVersion)));
    }

    #[test]
    fn test_is_deprecated_returns_false_for_fresh_registration() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        assert!(!client.is_deprecated(&name, &1));
    }

    #[test]
    fn test_is_deprecated_returns_true_after_deprecate() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &None::<String>);
        assert!(client.is_deprecated(&name, &1));
    }

    #[test]
    fn test_is_deprecated_returns_not_found_for_unregistered_version() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        // version 99 was never registered
        let result = client.try_is_deprecated(&name, &99);
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_get_latest() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register(&admin, &name, &addr1, &1);
        client.register(&admin, &name, &addr2, &2);
        let latest = client.get_latest(&name);
        assert_eq!(latest.address, addr2);
        assert_eq!(latest.version, 2);
    }

    #[test]
    fn test_deprecate() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register(&admin, &name, &addr1, &1);
        client.register(&admin, &name, &addr2, &2);
        client.deprecate(&admin, &name, &2, &None::<String>);
        // latest should now return v1
        let latest = client.get_latest(&name);
        assert_eq!(latest.version, 1);
    }

    #[test]
    fn test_deprecate_nonexistent_version_returns_error() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let _result = client.try_deprecate(&admin, &name, &99, &None::<String>);
        let result = client.try_deprecate(&admin, &name, &99, &None);
        assert_eq!(result, Err(Ok(RegistryError::VersionNotFound)));
    }

    #[test]
    fn test_get_latest_unknown_name_returns_not_found() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "unknown");
        let result = client.try_get_latest(&name);
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_get_latest_returns_all_versions_deprecated_when_all_deprecated() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &None::<String>);
        let result = client.try_get_latest(&name);
        assert_eq!(result, Err(Ok(RegistryError::AllVersionsDeprecated)));
    }

    #[test]
    fn test_get_latest_skips_multiple_deprecated_versions() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);
        client.deprecate(&admin, &name, &3, &None::<String>);
        client.deprecate(&admin, &name, &2, &None::<String>);
        let latest = client.get_latest(&name);
        assert_eq!(latest.version, 1);
    }

    #[test]
    fn test_duplicate_version_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let result = client.try_register(&admin, &name, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::AlreadyRegistered)));
    }

    #[test]
    fn test_version_must_increase() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &5);
        let result = client.try_register(&admin, &name, &addr, &3);
        assert_eq!(result, Err(Ok(RegistryError::InvalidVersion)));
    }

    #[test]
    fn test_unauthorized_register_fails() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let attacker = Address::generate(&env);
        let result = client.try_register(&attacker, &name, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::Unauthorized)));
    }

    #[test]
    fn test_unauthorized_deprecate_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let attacker = Address::generate(&env);
        let result = client.try_deprecate(&attacker, &name, &1, &None::<String>);
        assert_eq!(result, Err(Ok(RegistryError::Unauthorized)));
    }

    #[test]
    fn test_transfer_admin() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);
        assert_eq!(client.admin(), new_admin);
    }

    #[test]
    fn test_old_admin_loses_access_after_transfer() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_admin(&admin, &new_admin);

        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let result = client.try_register(&admin, &name, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::Unauthorized)));
    }

    #[test]
    fn test_register_emits_event() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);

        let event = env.events().all().last().unwrap().clone();
        assert_eq!(event.0, client.address);
        assert_eq!(
            event.1,
            vec![
                &env,
                Symbol::new(&env, "contract_registered").into_val(&env)
            ]
        );
        let (n, v, a): (String, u32, Address) = event.2.into_val(&env);
        assert_eq!(n, name);
        assert_eq!(v, 1u32);
        assert_eq!(a, addr);
    }

    #[test]
    fn test_deprecate_emits_event() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &None::<String>);

        let event = env.events().all().last().unwrap().clone();
        assert_eq!(event.0, client.address);
        assert_eq!(
            event.1,
            vec![
                &env,
                Symbol::new(&env, "contract_deprecated").into_val(&env)
            ]
        );
        let (n, v, r): (String, u32, Option<String>) = event.2.into_val(&env);
        assert_eq!(n, name);
        assert_eq!(v, 1u32);
        assert_eq!(r, None);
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
        let (old, new): (Address, Address) = event.2.into_val(&env);
        assert_eq!(old, admin);
        assert_eq!(new, new_admin);
    }

    #[test]
    fn test_register_higher_after_deprecation_succeeds() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &None::<String>);

        // Registering a higher version after deprecation should succeed
        client.register(&admin, &name, &addr, &2);
        let latest = client.get_latest(&name);
        assert_eq!(latest.version, 2);
    }

    #[test]
    fn test_get_latest_all_deprecated_fails() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.register(&admin, &name, &addr, &2);
        client.deprecate(&admin, &name, &1, &None::<String>);
        client.deprecate(&admin, &name, &2, &None::<String>);

        // When all versions are deprecated, get_latest should return NotFound
        let result = client.try_get_latest(&name);
        assert_eq!(result, Err(Ok(RegistryError::AllVersionsDeprecated)));
    }

    #[test]
    fn test_get_latest_unknown_name_fails() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "nonexistent");
        let result = client.try_get_latest(&name);
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_versions_unknown_name_returns_empty() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "nonexistent");
        let versions = client.versions(&name);
        assert!(versions.is_empty());
    }

    #[test]
    fn test_deprecate_many_all_succeed() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        let entries = vec![
            &env,
            (name.clone(), 1u32, None),
            (name.clone(), 2u32, None),
            (name.clone(), 3u32, None),
        ];
        let results = client.deprecate_many(&admin, &entries, &false);
        assert_eq!(results.successes.len(), 3);
        assert_eq!(results.failures.len(), 0);
    }

    #[test]
    fn test_deprecate_many_records_per_item_reason() {
        // Regression test for #1366: deprecate_many previously hardcoded
        // reason=None, making it impossible to record why in bulk.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2) = (Address::generate(&env), Address::generate(&env));
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);

        let reason = String::from_str(&env, "security vulnerability");
        let entries = vec![
            &env,
            (name.clone(), 1u32, Some(reason.clone())),
            (name.clone(), 2u32, None),
        ];
        let results = client.deprecate_many(&admin, &entries, &false);
        assert_eq!(results.successes.len(), 2);

        let entry1 = client.get(&name, &1);
        assert_eq!(entry1.deprecation_reason, Some(reason));
        let entry2 = client.get(&name, &2);
        assert_eq!(entry2.deprecation_reason, None);
    }

    #[test]
    fn test_deprecate_many_partial_errors() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);

        let entries = vec![
            &env,
            (name.clone(), 1u32, None),  // ok
            (name.clone(), 99u32, None), // VersionNotFound
            (name.clone(), 1u32, None),  // AlreadyDeprecated
        ];
        let results = client.deprecate_many(&admin, &entries, &false);
        assert_eq!(results.successes.len(), 1);
        assert_eq!(results.successes.get(0).unwrap().index, 0);
        assert_eq!(results.failures.len(), 2);
        assert_eq!(results.failures.get(0).unwrap().index, 1);
        assert_eq!(
            results.failures.get(0).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "VersionNotFound"))
        );
        assert_eq!(results.failures.get(1).unwrap().index, 2);
        assert_eq!(
            results.failures.get(1).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "AlreadyDeprecated"))
        );
    }

    #[test]
    fn test_deprecate_many_fail_fast_stops_early() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2) = (Address::generate(&env), Address::generate(&env));
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);

        let entries = vec![
            &env,
            (name.clone(), 99u32, None), // fails: VersionNotFound
            (name.clone(), 1u32, None),  // would succeed, but should never run
        ];
        let result = client.deprecate_many(&admin, &entries, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        // version 1 must remain non-deprecated since processing stopped at index 0
        assert!(!client.get(&name, &1).deprecated);
    }

    #[test]
    fn test_bulk_register_all_succeed() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2) = (Address::generate(&env), Address::generate(&env));
        let a2_clone = a2.clone();
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: a1,
                version: 1,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: a2,
                version: 2,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &false);
        assert_eq!(result.successes.len(), 2);
        assert_eq!(result.failures.len(), 0);
        assert_eq!(client.get(&name, &2).address, a2_clone);
    }

    #[test]
    fn test_bulk_register_partial_errors() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);

        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 2,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 0,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.successes.get(0).unwrap().index, 0);
        assert_eq!(result.failures.len(), 2);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::InvalidMetadata
        );
        assert_eq!(
            result.failures.get(1).unwrap().error,
            router_common::BatchItemError::AlreadyExists
        );
    }

    #[test]
    fn test_bulk_register_fail_fast_stops_early() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 0,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 0);
    }

    #[test]
    fn test_bulk_register_unauthorized_caller_fails() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let attacker = Address::generate(&env);
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 1,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 2,
            },
        ];
        let result = client.try_bulk_register(&attacker, &entries, &false);
        assert_eq!(result, Err(Ok(RegistryError::Unauthorized)));
        // Verify no entries were registered
        assert_eq!(client.try_get(&name, &1), Err(Ok(RegistryError::NotFound)));
        assert_eq!(client.try_get(&name, &2), Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_bulk_register_duplicate_within_batch_partial_failure() {
        // Regression test for #1368: the same (name, version) appearing twice
        // in one non-fail-fast batch must succeed once and fail once with
        // AlreadyExists, without corrupting the BatchResult ordering.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: addr.clone(),
                version: 1,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: addr.clone(),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.successes.get(0).unwrap().index, 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::AlreadyExists
        );
    }

    #[test]
    fn test_bulk_register_batch_too_large_rejected() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let mut entries = Vec::new(&env);
        for i in 0..(MAX_BULK_BATCH_SIZE + 1) {
            entries.push_back(BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: i + 1,
            });
        }
        let result = client.try_bulk_register(&admin, &entries, &false);
        assert_eq!(result, Err(Ok(RegistryError::BatchTooLarge)));
        // Nothing should have been registered.
        assert_eq!(client.try_get(&name, &1), Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_deprecate_many_batch_too_large_rejected() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let mut entries = Vec::new(&env);
        for i in 0..(MAX_BULK_BATCH_SIZE + 1) {
            entries.push_back((name.clone(), i + 1, None));
        }
        let result = client.try_deprecate_many(&admin, &entries, &false);
        assert_eq!(result, Err(Ok(RegistryError::BatchTooLarge)));
    }

    #[test]
    fn test_get_latest_with_constraint_exact_match() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        let constraint = String::from_str(&env, "2");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert!(result.is_ok());
        let entry = result.unwrap().unwrap();
        assert_eq!(entry.version, 2);
    }

    #[test]
    fn test_get_latest_with_constraint_gte() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        let constraint = String::from_str(&env, ">=2");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert!(result.is_ok());
        let entry = result.unwrap().unwrap();
        assert_eq!(entry.version, 3);
    }

    #[test]
    fn test_get_latest_with_constraint_lt() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        let constraint = String::from_str(&env, "<3");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert!(result.is_ok());
        let entry = result.unwrap().unwrap();
        assert_eq!(entry.version, 2);
    }

    #[test]
    fn test_get_latest_with_constraint_caret() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        let constraint = String::from_str(&env, "^2");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert!(result.is_ok());
        let entry = result.unwrap().unwrap();
        assert_eq!(entry.version, 2);
    }

    #[test]
    fn test_get_latest_with_constraint_no_match() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2) = (Address::generate(&env), Address::generate(&env));
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);

        let constraint = String::from_str(&env, ">=5");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_get_latest_with_constraint_skips_deprecated() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);
        client.deprecate(&admin, &name, &3, &None::<String>);

        let constraint = String::from_str(&env, ">=2");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert!(result.is_ok());
        let entry = result.unwrap().unwrap();
        assert_eq!(entry.version, 2);
    }

    #[test]
    fn test_get_latest_with_constraint_all_deprecated_returns_all_versions_deprecated() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);
        client.deprecate(&admin, &name, &1, &None::<String>);
        client.deprecate(&admin, &name, &2, &None::<String>);
        client.deprecate(&admin, &name, &3, &None::<String>);
        let constraint = String::from_str(&env, ">=1");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result, Err(Ok(RegistryError::AllVersionsDeprecated)));
    }

    #[test]
    fn test_get_latest_with_constraint_empty_registry() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let constraint = String::from_str(&env, ">=1");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_get_latest_with_constraint_invalid_constraint() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);

        let bad_constraint = String::from_str(&env, "abc");
        let result = client.try_get_latest_with_constraint(&name, &Some(bad_constraint));
        assert_eq!(result, Err(Ok(RegistryError::InvalidConstraint)));
    }

    #[test]
    fn test_get_latest_with_constraint_none_behaves_like_get_latest() {
        // Verifies the no-constraint path returns the same result as get_latest
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let latest = client.get_latest(&name);
        let constrained = client.get_latest_with_constraint(&name, &None);
        assert_eq!(latest.version, constrained.version);
        assert_eq!(latest.address, constrained.address);
    }

    #[test]
    fn test_constraint_all_deprecated_returns_all_deprecated() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.register(&admin, &name, &addr, &2);
        client.register(&admin, &name, &addr, &3);
        client.deprecate(&admin, &name, &1, &None::<String>);
        client.deprecate(&admin, &name, &2, &None::<String>);
        client.deprecate(&admin, &name, &3, &None::<String>);

        let constraint = String::from_str(&env, ">=1");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result, Err(Ok(RegistryError::AllVersionsDeprecated)));
    }

    #[test]
    fn test_constraint_no_matching_version_returns_not_found() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2) = (Address::generate(&env), Address::generate(&env));
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);

        let constraint = String::from_str(&env, ">=5");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_get_all_names_empty() {
        let (_env, _admin, client) = setup();
        let names = client.get_all_names();
        assert!(names.is_empty());
    }

    #[test]
    fn test_get_all_names_multiple() {
        let (env, admin, client) = setup();
        let name1 = String::from_str(&env, "oracle");
        let name2 = String::from_str(&env, "vault");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register(&admin, &name1, &addr1, &1);
        client.register(&admin, &name2, &addr2, &1);

        let names = client.get_all_names();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&name1));
        assert!(names.contains(&name2));
    }

    #[test]
    fn test_get_all_names_no_duplicates() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);

        client.register(&admin, &name, &addr1, &1);
        client.register(&admin, &name, &addr2, &2);

        let names = client.get_all_names();
        assert_eq!(names.len(), 1);
        assert!(names.contains(&name));
    }

    #[test]
    fn test_get_all_versions_includes_deprecated() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let a1 = Address::generate(&env);
        let a2 = Address::generate(&env);
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.deprecate(&admin, &name, &1, &None::<String>);

        let entries = client.get_all_versions(&name);
        assert_eq!(entries.len(), 2);
        let v1 = entries.iter().find(|e| e.version == 1).unwrap();
        let v2 = entries.iter().find(|e| e.version == 2).unwrap();
        assert!(v1.deprecated);
        assert!(!v2.deprecated);
    }

    #[test]
    fn test_get_all_versions_empty_for_unknown_name() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "unknown");
        assert!(client.get_all_versions(&name).is_empty());
    }

    #[test]
    fn test_deprecate_all_versions() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        client.deprecate_all_versions(&admin, &name, &None::<String>);

        let result = client.try_get_latest(&name);
        assert_eq!(result, Err(Ok(RegistryError::AllVersionsDeprecated)));
        // All entries should be marked deprecated
        for v in [1u32, 2, 3] {
            assert!(client.get(&name, &v).deprecated);
        }
    }

    #[test]
    fn test_deprecate_all_versions_skips_already_deprecated() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        // Pre-deprecate v1
        client.deprecate(&admin, &name, &1, &None::<String>);
        // deprecate_all_versions must not error on already-deprecated entries
        assert!(client
            .try_deprecate_all_versions(&admin, &name, &None::<String>)
            .is_ok());
    }

    #[test]
    fn test_deprecate_with_reason_stored_and_emitted() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let reason = String::from_str(&env, "security vulnerability in v1");
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &Some(reason.clone()));

        let entry = client.get(&name, &1);
        assert!(entry.deprecated);
        assert_eq!(entry.deprecation_reason, Some(reason.clone()));

        let event = env.events().all().last().unwrap().clone();
        let (n, v, r): (String, u32, Option<String>) = event.2.into_val(&env);
        assert_eq!(n, name);
        assert_eq!(v, 1u32);
        assert_eq!(r, Some(reason));
    }

    #[test]
    fn test_get_latest_with_constraint_version_zero_matching() {
        // version 0 is not allowed to be registered, but constraint >=0 should match version 1
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);

        let constraint = String::from_str(&env, ">=0");
        let result = client.get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result.version, 1);
    }

    #[test]
    fn test_deprecate_all_versions_not_found_for_unregistered_name() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "never-registered");
        let result = client.try_deprecate_all_versions(&admin, &name, &None::<String>);
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_deprecate_all_versions_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let attacker = Address::generate(&env);
        let result = client.try_deprecate_all_versions(&attacker, &name, &None::<String>);
        assert_eq!(result, Err(Ok(RegistryError::Unauthorized)));
    }

    #[test]
    fn test_get_entry_by_address_found() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let entry = client.get_entry_by_address(&addr).unwrap();
        assert_eq!(entry.address, addr);
        assert_eq!(entry.name, name);
        assert_eq!(entry.version, 1);
    }

    #[test]
    fn test_get_entry_by_address_not_found() {
        let (env, _admin, client) = setup();
        let unknown = Address::generate(&env);
        assert!(client.get_entry_by_address(&unknown).is_none());
    }

    #[test]
    fn test_register_same_address_under_different_name_rejected() {
        let (env, admin, client) = setup();
        let name1 = String::from_str(&env, "oracle");
        let name2 = String::from_str(&env, "vault");
        let addr = Address::generate(&env);
        client.register(&admin, &name1, &addr, &1);
        let result = client.try_register(&admin, &name2, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::AlreadyRegistered)));
        // The original reverse-lookup mapping must be intact.
        let entry = client.get_entry_by_address(&addr).unwrap();
        assert_eq!(entry.name, name1);
        assert_eq!(entry.version, 1);
    }

    #[test]
    fn test_deprecate_stores_reason() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let reason = String::from_str(&env, "security vulnerability");
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &Some(reason.clone()));
        let entry = client.get(&name, &1);
        assert!(entry.deprecated);
        assert_eq!(entry.deprecation_reason, Some(reason));
    }

    #[test]
    fn test_get_latest_with_constraint_large_version() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let large_v = u32::MAX;
        client.register(&admin, &name, &addr, &large_v);

        let constraint = String::from_str(&env, "4294967295"); // u32::MAX
        let result = client.get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result.version, large_v);

        let gte_constraint = String::from_str(&env, ">=4294967295");
        let result_gte = client.get_latest_with_constraint(&name, &Some(gte_constraint));
        assert_eq!(result_gte.version, large_v);
    }

    #[test]
    fn test_get_latest_with_constraint_caret_max_version_matches_exactly() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let large_v = u32::MAX;
        client.register(&admin, &name, &addr, &large_v);

        let caret_constraint = String::from_str(&env, "^4294967295");
        let caret_result = client.get_latest_with_constraint(&name, &Some(caret_constraint));
        assert_eq!(caret_result.version, large_v);

        let tilde_constraint = String::from_str(&env, "~4294967295");
        let tilde_result = client.get_latest_with_constraint(&name, &Some(tilde_constraint));
        assert_eq!(tilde_result.version, large_v);
    }

    #[test]
    fn test_get_latest_with_constraint_caret_zero() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);

        // ^0 means >=0 and <1. Since version 1 is registered, ^0 should NOT match.
        let constraint = String::from_str(&env, "^0");
        let result = client.try_get_latest_with_constraint(&name, &Some(constraint));
        assert_eq!(result, Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_deprecate_without_reason() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        client.deprecate(&admin, &name, &1, &None);
        let entry = client.get(&name, &1);
        assert!(entry.deprecated);
        assert_eq!(entry.deprecation_reason, None);
    }

    // ── register_with_check ───────────────────────────────────────────────────

    #[contract]
    pub struct MockHealthContract;

    #[contractimpl]
    impl MockHealthContract {
        pub fn health(_env: Env) {}

        pub fn ping(_env: Env) {}
    }

    /// A contract that *intentionally* does not implement the allow-listed
    /// `health` / `ping` symbols, used to verify that an allow-listed
    /// symbol returns `ContractUnreachable` (not `InvalidHealthFn`) when the
    /// function is missing on the target.
    #[contract]
    pub struct MockNoHealthContract;

    #[contractimpl]
    impl MockNoHealthContract {
        pub fn some_other_fn(_env: Env) -> u32 {
            42
        }
    }

    #[test]
    fn test_register_with_check_no_health_fn_succeeds() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let result = client.try_register_with_check(&admin, &name, &addr, &1, &None::<Symbol>);
        assert_eq!(result, Ok(Ok(())));
        let entry = client.get(&name, &1);
        assert_eq!(entry.address, addr);
    }

    #[test]
    fn test_register_with_check_health_fn_succeeds() {
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockHealthContract);
        let name = String::from_str(&env, "oracle");
        // `health` is in the allow-list and MockHealthContract implements it.
        let health_fn = Symbol::new(&env, "health");
        let result = client.try_register_with_check(&admin, &name, &mock_id, &1, &Some(health_fn));
        assert_eq!(result, Ok(Ok(())));
        let entry = client.get(&name, &1);
        assert_eq!(entry.address, mock_id);
    }

    #[test]
    fn test_register_with_check_ping_fn_succeeds() {
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockHealthContract);
        let name = String::from_str(&env, "oracle");
        // `ping` is in the allow-list and MockHealthContract implements it.
        let health_fn = Symbol::new(&env, "ping");
        let result = client.try_register_with_check(&admin, &name, &mock_id, &1, &Some(health_fn));
        assert_eq!(result, Ok(Ok(())));
        let entry = client.get(&name, &1);
        assert_eq!(entry.address, mock_id);
    }

    #[test]
    fn test_register_with_check_non_allowlisted_symbol_rejected() {
        // Issue #828: arbitrary symbols must be rejected BEFORE any
        // cross-contract call so they cannot trigger state-mutating entry
        // points on the target during registration. The list below mixes
        // plausible admin-toggle / increment function names (which on a
        // hostile target contract WOULD mutate state) with arbitrary
        // non-existent names (which test the same rejection path). The
        // rejection happens pre-invocation, so the function does not need
        // to actually exist on the target — we just need it to NOT be in
        // the `health`/`ping` allow-list.
        for sym_str in [
            "reset",
            "pause",
            "unpause",
            "increment",
            "nonexistent",
            "init",
        ] {
            let (env, admin, client) = setup();
            let mock_id = env.register_contract(None, MockHealthContract);
            let name = String::from_str(&env, "oracle");
            let health_fn = Symbol::new(&env, sym_str);
            let result =
                client.try_register_with_check(&admin, &name, &mock_id, &1, &Some(health_fn));
            assert_eq!(
                result,
                Err(Ok(RegistryError::InvalidHealthFn)),
                "non-allow-listed symbol '{}' must be rejected",
                sym_str
            );
            // Contract must NOT have been registered — the rejection happens
            // before the entry is stored.
            assert_eq!(client.try_get(&name, &1), Err(Ok(RegistryError::NotFound)));
        }
    }

    #[test]
    fn test_register_with_check_allowlisted_target_missing_fn_fails() {
        // Allow-listed symbol whose target implementation is missing
        // returns ContractUnreachable (after the allow-list check).
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockNoHealthContract);
        let name = String::from_str(&env, "oracle");
        // `health` is allow-listed, but MockNoHealthContract does NOT
        // implement it, so try_invoke_contract fails.
        let health_fn = Symbol::new(&env, "health");
        let result = client.try_register_with_check(&admin, &name, &mock_id, &1, &Some(health_fn));
        assert_eq!(result, Err(Ok(RegistryError::ContractUnreachable)));
        assert_eq!(client.try_get(&name, &1), Err(Ok(RegistryError::NotFound)));
    }

    #[test]
    fn test_register_with_check_unauthorized_fail_still_returns_unauthorized() {
        // Admin-gating must run BEFORE the allow-list check so a
        // non-admin cannot learn anything about the allow-list via
        // differential error responses. We exercise both paths:
        // (a) non-admin caller with an allow-listed symbol
        // (b) non-admin caller with a non-allow-listed symbol
        // Both must return Unauthorized and never InvalidHealthFn or
        // ContractUnreachable — the admin check is the only gate that
        // runs before everything else here.
        for sym_str in ["health", "reset"] {
            let (env, _admin, client) = setup();
            let mock_id = env.register_contract(None, MockHealthContract);
            let name = String::from_str(&env, "oracle");
            let attacker = Address::generate(&env);
            let result = client.try_register_with_check(
                &attacker,
                &name,
                &mock_id,
                &1,
                &Some(Symbol::new(&env, sym_str)),
            );
            assert_eq!(
                result,
                Err(Ok(RegistryError::Unauthorized)),
                "non-admin caller with symbol '{}' must see Unauthorized, not any allow-list error",
                sym_str
            );
        }
    }

    // ── Issue #644: version constraint parsing edge cases ────────────────────

    #[test]
    fn test_constraint_whitespace_only_is_invalid() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        let result =
            client.try_get_latest_with_constraint(&name, &Some(String::from_str(&env, " ")));
        assert_eq!(result, Err(Ok(RegistryError::InvalidConstraint)));
    }

    #[test]
    fn test_constraint_mixed_operator_is_invalid() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        // "~=2" starts with tilde but the rest "=2" is not a valid u32
        let result =
            client.try_get_latest_with_constraint(&name, &Some(String::from_str(&env, "~=2")));
        assert_eq!(result, Err(Ok(RegistryError::InvalidConstraint)));
    }

    #[test]
    fn test_constraint_negative_number_is_invalid() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        client.register(&admin, &name, &addr, &1);
        // ">=-1": "-1" cannot parse as u32
        let result =
            client.try_get_latest_with_constraint(&name, &Some(String::from_str(&env, ">=-1")));
        assert_eq!(result, Err(Ok(RegistryError::InvalidConstraint)));
    }

    #[test]
    fn test_constraint_equals_prefix_is_invalid() {
        // "=3" is not a supported operator — falls to numeric parse of "=3" → fails
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr1 = Address::generate(&env);
        let addr2 = Address::generate(&env);
        client.register(&admin, &name, &addr1, &1);
        client.register(&admin, &name, &addr2, &3);
        let result =
            client.try_get_latest_with_constraint(&name, &Some(String::from_str(&env, "=3")));
        assert_eq!(result, Err(Ok(RegistryError::InvalidConstraint)));
    }

    #[test]
    fn test_constraint_exact_numeric_match() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3, a4) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);
        client.register(&admin, &name, &a4, &4);

        let result = client.get_latest_with_constraint(&name, &Some(String::from_str(&env, "3")));
        assert_eq!(result.version, 3);
    }

    #[test]
    fn test_constraint_gt_operator() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        // ">2" means version strictly greater than 2 → only 3 qualifies
        let result = client.get_latest_with_constraint(&name, &Some(String::from_str(&env, ">2")));
        assert_eq!(result.version, 3);
    }

    #[test]
    fn test_constraint_lte_operator() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let (a1, a2, a3) = (
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        );
        client.register(&admin, &name, &a1, &1);
        client.register(&admin, &name, &a2, &2);
        client.register(&admin, &name, &a3, &3);

        // "<=2" returns highest non-deprecated version ≤ 2 → version 2
        let result = client.get_latest_with_constraint(&name, &Some(String::from_str(&env, "<=2")));
        assert_eq!(result.version, 2);
    }

    // ── register_with_check validates before the health call (#1445) ──────────

    /// A target whose `health` panics — used to prove that `health` is never
    /// actually invoked when the registration itself is invalid. If the
    /// implementation under test ever reached the cross-contract call before
    /// validating, this test would fail with a panic rather than observing
    /// the expected typed error.
    #[contract]
    pub struct MockPanicHealthContract;

    #[contractimpl]
    impl MockPanicHealthContract {
        pub fn health(_env: Env) {
            panic!("health must not be invoked before registration validates");
        }
    }

    #[test]
    fn test_register_with_check_invalid_version_skips_health_call() {
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockPanicHealthContract);
        let name = String::from_str(&env, "oracle");
        let health_fn = Symbol::new(&env, "health");

        // version 0 is invalid and must be rejected BEFORE the health call,
        // otherwise the panicking `health` would unwind this test instead of
        // producing InvalidVersion.
        let result =
            client.try_register_with_check(&admin, &name, &mock_id, &0, &Some(health_fn));
        assert_eq!(result, Err(Ok(RegistryError::InvalidVersion)));
    }

    #[test]
    fn test_register_with_check_already_registered_skips_health_call() {
        let (env, admin, client) = setup();
        let mock_id = env.register_contract(None, MockPanicHealthContract);
        let name = String::from_str(&env, "oracle");
        client.register(&admin, &name, &mock_id, &1);

        let health_fn = Symbol::new(&env, "health");
        // Re-registering the same (name, version) must be rejected as
        // AlreadyRegistered before the health call, not ContractUnreachable
        // or a panic from the target.
        let result =
            client.try_register_with_check(&admin, &name, &mock_id, &1, &Some(health_fn));
        assert_eq!(result, Err(Ok(RegistryError::AlreadyRegistered)));
    }

    // ── bulk_register fail_fast event + ordering fixes (#1444, #1443) ─────────

    #[test]
    fn test_bulk_register_fail_fast_duplicate_emits_bulk_register_completed_event() {
        // Issue #1444: the intra-batch-duplicate early return must still
        // emit exactly one bulk_register_completed event, same as the
        // validate_registration early-return path already did.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let addr = Address::generate(&env);
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: addr.clone(),
                version: 1,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: addr.clone(),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::AlreadyExists
        );

        let event = env.events().all().last().unwrap().clone();
        assert_eq!(event.0, client.address);
        assert_eq!(
            event.1,
            vec![
                &env,
                Symbol::new(&env, router_common::EVENT_BULK_REGISTER_COMPLETED).into_val(&env)
            ]
        );
        let (caller, op, successes, failures): (Address, String, u32, u32) =
            event.2.into_val(&env);
        assert_eq!(caller, admin);
        assert_eq!(op, String::from_str(&env, "bulk_register"));
        assert_eq!(successes, 0);
        assert_eq!(failures, 1);
    }

    #[test]
    fn test_bulk_register_fail_fast_rejects_out_of_order_versions() {
        // Issue #1443: within one fail_fast batch, a lower version for the
        // same name appearing after a higher one must be rejected with
        // InvalidVersion, and nothing from the batch may be written.
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "oracle");
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 2,
            },
            BulkRegistrationInput {
                name: name.clone(),
                address: Address::generate(&env),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::InvalidMetadata
        );
        // Nothing should have been written: fail_fast only writes in the
        // second loop, which never runs once pre-validation fails.
        assert!(client.versions(&name).is_empty());
    }

    // ── Issue #1643: contract name validation ────────────────────────────────

    /// Builds a `soroban_sdk::String` of `len` `'a'` bytes.
    fn long_name(env: &Env, len: u32) -> String {
        let mut buf = [b'a'; 128];
        let n = len as usize;
        assert!(n <= buf.len());
        String::from_bytes(env, &buf[..n])
    }

    #[test]
    fn test_register_rejects_empty_name() {
        let (env, admin, client) = setup();
        let name = String::from_str(&env, "");
        let addr = Address::generate(&env);
        let result = client.try_register(&admin, &name, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::InvalidName)));
        assert!(client.get_all_names().is_empty());
    }

    #[test]
    fn test_register_rejects_whitespace_only_name() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        for ws in [" ", "   ", "\t", "\n"] {
            let name = String::from_str(&env, ws);
            let result = client.try_register(&admin, &name, &addr, &1);
            assert_eq!(
                result,
                Err(Ok(RegistryError::InvalidName)),
                "whitespace-only name {:?} must be rejected",
                ws
            );
        }
        assert!(client.get_all_names().is_empty());
    }

    #[test]
    fn test_register_rejects_over_long_name() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        // 64 bytes is the maximum accepted length; 65 must be rejected.
        let name = long_name(&env, 65);
        let result = client.try_register(&admin, &name, &addr, &1);
        assert_eq!(result, Err(Ok(RegistryError::InvalidName)));
        assert!(client.get_all_names().is_empty());
    }

    #[test]
    fn test_register_rejects_control_characters_in_name() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        for bad in ["oracle\x00", "oracle\x01", "ora\x7fcle", "oracle!"] {
            let name = String::from_str(&env, bad);
            let result = client.try_register(&admin, &name, &addr, &1);
            assert_eq!(
                result,
                Err(Ok(RegistryError::InvalidName)),
                "name {:?} must be rejected",
                bad
            );
        }
        assert!(client.get_all_names().is_empty());
    }

    #[test]
    fn test_register_accepts_valid_names() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        for good in ["oracle", "my-contract", "my/contract", "A1_b9", "x"] {
            let name = String::from_str(&env, good);
            let result = client.try_register(&admin, &name, &addr, &1);
            assert_eq!(result, Ok(Ok(())), "name {:?} must be accepted", good);
        }
        // Exactly 64 bytes is still valid.
        let max_name = long_name(&env, 64);
        assert_eq!(client.try_register(&admin, &max_name, &addr, &1), Ok(Ok(())));
    }

    #[test]
    fn test_register_with_check_rejects_invalid_names() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let over_long = long_name(&env, 65);
        let cases = [
            String::from_str(&env, ""),
            String::from_str(&env, "   "),
            over_long,
            String::from_str(&env, "oracle\x00"),
        ];
        for name in cases.iter() {
            let result =
                client.try_register_with_check(&admin, name, &addr, &1, &None::<Symbol>);
            assert_eq!(result, Err(Ok(RegistryError::InvalidName)));
        }
        assert!(client.get_all_names().is_empty());
    }

    #[test]
    fn test_register_with_check_accepts_valid_name() {
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);
        let name = String::from_str(&env, "oracle");
        let result = client.try_register_with_check(&admin, &name, &addr, &1, &None::<Symbol>);
        assert_eq!(result, Ok(Ok(())));
        assert_eq!(client.get(&name, &1).address, addr);
    }

    #[test]
    fn test_bulk_register_rejects_invalid_names_per_item() {
        let (env, admin, client) = setup();
        let over_long = long_name(&env, 65);
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: String::from_str(&env, ""),
                address: Address::generate(&env),
                version: 1,
            },
            BulkRegistrationInput {
                name: String::from_str(&env, "   "),
                address: Address::generate(&env),
                version: 1,
            },
            BulkRegistrationInput {
                name: over_long,
                address: Address::generate(&env),
                version: 1,
            },
            BulkRegistrationInput {
                name: String::from_str(&env, "oracle\x00"),
                address: Address::generate(&env),
                version: 1,
            },
            BulkRegistrationInput {
                name: String::from_str(&env, "oracle"),
                address: Address::generate(&env),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.successes.get(0).unwrap().index, 4);
        assert_eq!(result.failures.len(), 4);
        for i in 0..4u32 {
            assert_eq!(result.failures.get(i).unwrap().index, i);
            assert_eq!(
                result.failures.get(i).unwrap().error,
                router_common::BatchItemError::InvalidName
            );
        }
        // Only the valid name was persisted.
        let names = client.get_all_names();
        assert_eq!(names.len(), 1);
        assert_eq!(names.get(0).unwrap(), String::from_str(&env, "oracle"));
    }

    #[test]
    fn test_bulk_register_fail_fast_rejects_invalid_name() {
        let (env, admin, client) = setup();
        let entries = vec![
            &env,
            BulkRegistrationInput {
                name: String::from_str(&env, "oracle"),
                address: Address::generate(&env),
                version: 1,
            },
            BulkRegistrationInput {
                name: String::from_str(&env, ""),
                address: Address::generate(&env),
                version: 1,
            },
        ];
        let result = client.bulk_register(&admin, &entries, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::InvalidName
        );
        // fail_fast writes nothing once pre-validation fails.
        assert!(client.get_all_names().is_empty());
    }
}
