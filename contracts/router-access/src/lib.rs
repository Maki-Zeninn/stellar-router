#![no_std]

//! # router-access
//!
//! Role-based access control for the stellar-router suite.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, String, Symbol, Vec,
};

const MAX_HIERARCHY_DEPTH: u32 = 16;
const MAX_PAGE_LIMIT: u32 = 100;

/// Default cap on the total number of distinct role names the system may hold.
/// Prevents unbounded `AllRoles` growth. Configurable via `set_role_limits`.
const DEFAULT_MAX_ROLES: u32 = 100;

/// Default cap on the number of addresses that may hold a single role.
/// Prevents unbounded `RoleMembers` growth. Configurable via `set_role_limits`.
const DEFAULT_MAX_GRANTS_PER_ROLE: u32 = 1_000;

/// Extend instance storage TTL when it falls below ~30 days (in ledgers).
const INSTANCE_TTL_THRESHOLD: u32 = 17280 * 30;
/// Extend instance storage TTL to ~60 days (in ledgers).
const INSTANCE_TTL_EXTEND_TO: u32 = 17280 * 60;

// ── Storage Keys ──────────────────────────────────────────────────────────────

#[contracttype]
pub enum DataKey {
    SuperAdmin,
    HasRole(String, Address), // (role, address) -> bool
    RoleAdmin(String),        // role -> Address who manages it
    Blacklisted(Address),

    RoleMembers(String),     // role -> Vec<Address>
    RoleMemberCount(String), // role -> u32 (active members)

    AddressRoles(Address), // address -> Vec<String>
    RoleExpiry(String, Address), // (role, address) -> expiry timestamp (u64::MAX = no expiry)
    RoleParent(String), // child role -> parent role
    AllRoles,           // Vec<String> — all roles ever defined in the system

    /// Configurable limits: (max_roles, max_grants_per_role)
    RoleLimits,
}

// ── Errors ────────────────────────────────────────────────────────────────────

#[contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum AccessError {
    /// `initialize` was called but a super-admin is already stored.
    AlreadyInitialized = 1,
    /// A privileged action was attempted before `initialize` was called.
    NotInitialized = 2,
    /// The caller is neither the super-admin nor the role's admin.
    Unauthorized = 3,
    /// The address already has the requested role.
    AlreadyHasRole = 4,
    /// The requested role does not exist.
    RoleNotFound = 5,
    /// The target address is blacklisted and cannot receive or use the role.
    Blacklisted = 6,
    /// An attempt was made to blacklist the super-admin.
    CannotBlacklistAdmin = 7,
    /// The destination address already has the role being transferred.
    DestinationAlreadyHasRole = 8,
    /// Adding the parent would create a cycle in the role hierarchy.
    HierarchyCycle = 9,
    /// A role grant expiry is earlier than the current ledger timestamp.
    InvalidExpiry = 10,
    /// The role hierarchy exceeds the maximum supported depth.
    HierarchyTooDeep = 11,
    /// The system has reached its `MaxRoles` cap; no new role names may be introduced.
    MaxRolesExceeded = 12,
    /// The role has reached its `MaxGrantsPerRole` cap; no further addresses may be granted this role.
    MaxGrantsPerRoleExceeded = 13,
}

// ── Contract ──────────────────────────────────────────────────────────────────

#[contract]
pub struct RouterAccess;

#[contractimpl]
impl RouterAccess {
    /// Replace this contract's WASM after authenticating the configured admin.
    ///
    /// The hash must refer to WASM uploaded to the network before this call.
    /// Instance storage is preserved by Soroban's in-place upgrade operation.
    pub fn upgrade(
        env: Env,
        caller: Address,
        new_wasm_hash: BytesN<32>,
    ) -> Result<(), AccessError> {
        caller.require_auth();
        router_common::require_admin_simple!(&env, &caller, &DataKey::SuperAdmin, AccessError)?;
        let event_hash = new_wasm_hash.clone();
        env.deployer().update_current_contract_wasm(new_wasm_hash);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_UPGRADED),),
            (caller, event_hash),
        );
        Ok(())
    }
    /// Initialize with a super-admin.
    pub fn initialize(env: Env, super_admin: Address) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        if env.storage().instance().has(&DataKey::SuperAdmin) {
            return Err(AccessError::AlreadyInitialized);
        }
        env.storage()
            .instance()
            .set(&DataKey::SuperAdmin, &super_admin);
        Ok(())
    }

    /// Configure the role-system limits.
    ///
    /// Both limits are enforced at grant/introduction time:
    /// - `max_roles` — maximum number of *distinct* role names ever introduced
    ///   into the system (tracked in `AllRoles`).  Pass `None` to restore the
    ///   default (`DEFAULT_MAX_ROLES`). Pass `Some(n)` — including `Some(0)` —
    ///   to store exactly `n` as the limit.
    /// - `max_grants_per_role` — maximum number of addresses that may
    ///   simultaneously hold a given role (tracked by `RoleMemberCount`).
    ///   Pass `None` to restore the default (`DEFAULT_MAX_GRANTS_PER_ROLE`).
    ///   Pass `Some(n)` — including `Some(0)` — to store exactly `n`.
    ///
    /// Only the super-admin may call this function.
    pub fn set_role_limits(
        env: Env,
        caller: Address,
        max_roles: Option<u32>,
        max_grants_per_role: Option<u32>,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_super_admin(&env, &caller)?;
        let effective_max_roles = max_roles.unwrap_or(DEFAULT_MAX_ROLES);
        let effective_max_grants = max_grants_per_role.unwrap_or(DEFAULT_MAX_GRANTS_PER_ROLE);
        env.storage().instance().set(
            &DataKey::RoleLimits,
            &(effective_max_roles, effective_max_grants),
        );
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_LIMITS_SET),),
            (effective_max_roles, effective_max_grants),
        );
        Ok(())
    }

    /// Return the currently active role limits as `(max_roles, max_grants_per_role)`.
    ///
    /// Falls back to the compile-time defaults when no explicit limits have been
    /// configured via [`set_role_limits`].
    pub fn get_role_limits(env: Env) -> (u32, u32) {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Self::role_limits_internal(&env)
    }

    /// Grant a role to an address.
    pub fn grant_role(
        env: Env,
        admin: Address,
        account: Address,
        role: String,
        expires_in: Option<u64>,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        admin.require_auth();
        Self::require_role_manager(&env, &admin, &role)?;
        Self::grant_role_internal(&env, &account, &role, expires_in)
    }

    /// Grant a role to multiple accounts in one call, returning per-account results.
    ///
    /// This function processes a batch of accounts and attempts to grant the specified role
    /// to each. Authorization (require_role_manager) is checked once up-front on behalf of
    /// the `admin`; per-account failures are collected, not fatal.
    ///
    /// # Parameters
    ///
    /// * `admin` — Address making the request; must hold the role-manager privilege for `role`.
    ///   Authorization is checked once at entry; the request fails with `AccessError::Unauthorized`
    ///   if `admin` does not have the privilege.
    /// * `accounts` — Vector of target addresses to grant the role to. Order is preserved in
    ///   results; if `accounts` is empty, returns an empty-success BatchResult.
    /// * `role` — String name of the role to grant. Must already exist in the system
    ///   (introduced via assign_role or grant_role).
    /// * `expires_in` — Optional expiry duration (seconds from now). Pass `None` for
    ///   a permanent grant (no expiry). Pass `Some(n)` to automatically revoke the role
    ///   after `n` seconds.
    /// * `fail_fast` — Boolean controlling batch semantics on per-account failure:
    ///   - `true` — stop processing accounts as soon as any account fails. Earlier successful
    ///     grants remain persisted; results will include successes followed by zero or more
    ///     failures depending on when processing stopped.
    ///   - `false` — continue processing all accounts regardless of per-account failures.
    ///     Results will reflect success/failure for every account in the original order.
    ///
    /// # Return Value
    ///
    /// `Result<router_common::BatchResult, AccessError>`
    ///
    /// **Error case (Err):** Reserved for fatal authorization failure (require_role_manager):
    /// - Returns `AccessError::Unauthorized` if `admin` does not hold the role-manager
    ///   privilege for `role`.
    ///
    /// **Success case (Ok(BatchResult)):** Always returned if authorization succeeds, even
    /// if all per-account grants fail. The `BatchResult` contains:
    /// - `successes` (Vec<u32>) — indices (0..accounts.len()) of successfully granted accounts.
    /// - `failures` (Vec<BatchItemError>) — indices and errors for accounts that failed.
    ///   Each `BatchItemError` contains an index and an `error` field mapping via
    ///   `access_error_to_batch`. Common per-account failures:
    ///   - `BatchItemError { index: i, error: AccessError::AlreadyHasRole }` — target
    ///     already holds an active grant for `role`.
    ///   - `BatchItemError { index: i, error: AccessError::MaxGrantsPerRoleExceeded }` —
    ///     role has reached its per-role member limit.
    ///   - `BatchItemError { index: i, error: AccessError::Blacklisted }` — target
    ///     is blacklisted and cannot receive roles.
    ///
    /// # Behavior
    ///
    /// - If `fail_fast` is true and account[2] fails, results include successes for [0,1]
    ///   and failures for [2]. Accounts [3..] are not processed.
    /// - Storage writes are not atomic at the batch level; partially committed results persist
    ///   even if fail_fast stops early or later accounts fail.
    /// - All per-account errors are mapped via `access_error_to_batch`, converting AccessError
    ///   variants (Blacklisted, AlreadyHasRole, etc.) into BatchItemError enum variants.
    ///   Callers must match the error type to interpret the failure reason.
    pub fn grant_role_batch(
        env: Env,
        admin: Address,
        accounts: Vec<Address>,
        role: String,
        expires_in: Option<u64>,
        fail_fast: bool,
    ) -> Result<router_common::BatchResult, AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        admin.require_auth();
        Self::require_role_manager(&env, &admin, &role)?;
        let mut result = router_common::BatchResult::new(&env);
        for (index, account) in accounts.iter().enumerate() {
            let idx = index as u32;
            match Self::grant_role_internal(&env, &account, &role, expires_in) {
                Ok(()) => result.record_success(idx),
                Err(err) => {
                    result.record_failure(idx, Self::access_error_to_batch(&env, err));
                    if fail_fast {
                        break;
                    }
                }
            }
        }
        Ok(result)
    }

    /// Removes `role` from `target`.
    pub fn revoke_role(
        env: Env,
        caller: Address,
        role: String,
        target: Address,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_role_manager(&env, &caller, &role)?;

        // Check the raw storage key — not has_role_internal — so that expired
        // roles (where has_role_internal returns false) can still be revoked
        // to clean up storage.
        let key = DataKey::HasRole(role.clone(), target.clone());
        if !env.storage().instance().has(&key) {
            return Err(AccessError::RoleNotFound);
        }

        Self::deactivate_role_grant(&env, &role, &target);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_REVOKED),),
            (role, target),
        );
        Ok(())
    }

    /// Check if an address has a role (and it has not expired).
    pub fn has_role(env: Env, account: Address, role: String) -> bool {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Self::has_role_internal(&env, &account, &role)
    }

    /// Check if a role has expired for an address.
    ///
    /// Returns `true` only when the current ledger timestamp **strictly exceeds**
    /// `expires_at`, matching the convention used throughout this suite:
    /// `expires_at` is the **last valid** timestamp, so the role is still active
    /// when `current_timestamp == expires_at` and expired only once
    /// `current_timestamp > expires_at`.
    ///
    /// Returns `false` if `target` still holds `role` through the role
    /// hierarchy, so this never disagrees with `has_role`.
    pub fn is_role_expired(env: Env, role: String, target: Address) -> bool {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        // View helper: counter is maintained for active members, but expiry still
        // uses RoleExpiry storage.
        if Self::has_role_internal(&env, &target, &role) {
            return false;
        }

        if let Some(expires_at) = env
            .storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::RoleExpiry(role, target))
        {
            let current_timestamp = env.ledger().timestamp();
            current_timestamp > expires_at
        } else {
            false
        }
    }

    /// Return the expiry timestamp for a role grant, or None if no expiry is set.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    /// * `role` - The role name.
    /// * `target` - The address whose expiry to query.
    ///
    /// # Returns
    /// `Some(timestamp)` if an expiry exists, `None` otherwise.
    pub fn get_role_member_count(env: Env, role: String) -> u32 {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, u32>(&DataKey::RoleMemberCount(role))
            .unwrap_or(0u32)
    }

    pub fn get_role_expiry(env: Env, role: String, target: Address) -> Option<u64> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::RoleExpiry(role, target))
    }

    /// Set the admin for a specific role.
    pub fn set_role_admin(
        env: Env,
        caller: Address,
        role: String,
        admin: Address,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_super_admin(&env, &caller)?;
        if Self::is_blacklisted_internal(&env, &admin) {
            return Err(AccessError::Blacklisted);
        }
        // Track this role in AllRoles if it's the first time we've seen it
        Self::track_role_in_all_roles(&env, &role)?;
        env.storage()
            .instance()
            .set(&DataKey::RoleAdmin(role.clone()), &admin);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_ADMIN_SET),),
            (role, admin),
        );
        Ok(())
    }

    /// Returns the role admin for the given role, or None if none is set.
    pub fn get_role_admin(env: Env, role: String) -> Option<Address> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RoleAdmin(role))
    }

    /// Set a parent role for inheritance.
    pub fn set_role_parent(
        env: Env,
        caller: Address,
        role: String,
        parent_role: String,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_super_admin(&env, &caller)?;
        Self::ensure_no_role_parent_cycle(&env, &role, &parent_role)?;

        Self::track_role_in_all_roles(&env, &role)?;
        Self::track_role_in_all_roles(&env, &parent_role)?;

        env.storage()
            .instance()
            .set(&DataKey::RoleParent(role.clone()), &parent_role);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_PARENT_SET),),
            (role, parent_role),
        );
        Ok(())
    }

    /// Returns the parent role for the given role, or None if none is set.
    pub fn get_role_parent(env: Env, role: String) -> Option<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get::<DataKey, String>(&DataKey::RoleParent(role))
    }

    /// List all roles that have ever been defined in the system.
    ///
    /// This is the roles equivalent of `router-core`'s `get_all_routes()`.
    /// Returns all role names that have been tracked via `grant_role()` or
    /// `set_role_admin()`. Roles are never removed from this list even if all
    /// members are revoked — this preserves an audit trail of all roles that
    /// have existed.
    ///
    /// # Arguments
    /// * `env` - The Soroban environment.
    ///
    /// # Returns
    /// A [`Vec<String>`] of all role names in the system.
    pub fn list_all_roles(env: Env) -> Vec<String> {
        Self::list_all_roles_paginated(env, 0, MAX_PAGE_LIMIT)
    }

    pub fn list_all_roles_paginated(env: Env, start: u32, limit: u32) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let roles: Vec<String> = env.storage().instance().get(&DataKey::AllRoles).unwrap_or_else(|| Vec::new(&env));
        let mut page = Vec::new(&env);
        let end = start.saturating_add(limit.min(MAX_PAGE_LIMIT)).min(roles.len());
        let mut i = start;
        while i < end { page.push_back(roles.get(i).unwrap()); i += 1; }
        page
    }

    /// Blacklist an address.
    pub fn blacklist(env: Env, caller: Address, target: Address) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        // require_super_admin already verified that DataKey::SuperAdmin exists
        // and equals `caller`, so at this point caller == super_admin is
        // guaranteed — no second storage read needed.
        Self::require_super_admin(&env, &caller)?;

        if target == caller {
            return Err(AccessError::CannotBlacklistAdmin);
        }

        // No-op if already blacklisted — avoids double-decrementing RoleMemberCount.
        if Self::is_blacklisted_internal(&env, &target) {
            return Ok(());
        }

        // Decrement RoleMemberCount for every role the target currently holds
        // actively (directly), since has_role_internal/get_role_members will
        // stop counting them the moment they're blacklisted — must be read
        // *before* the Blacklisted flag is set below, or has_direct_role_internal
        // would already see them as inactive.
        Self::adjust_role_member_counts_for_blacklist_change(&env, &target, false);

        env.storage()
            .instance()
            .set(&DataKey::Blacklisted(target.clone()), &true);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ADDRESS_BLACKLISTED),),
            target,
        );
        Ok(())
    }

    /// Remove from blacklist.
    pub fn unblacklist(env: Env, caller: Address, target: Address) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_super_admin(&env, &caller)?;

        // No-op if not currently blacklisted — avoids spuriously incrementing
        // RoleMemberCount for an address whose counts were never decremented.
        if !Self::is_blacklisted_internal(&env, &target) {
            return Ok(());
        }

        // Remove the flag *before* adjusting counts so that
        // has_direct_role_internal (called inside adjust) sees the address as
        // active and correctly identifies which roles to re-increment.
        env.storage()
            .instance()
            .remove(&DataKey::Blacklisted(target.clone()));

        // Re-increment RoleMemberCount for every role the target still
        // actively (directly, non-expired) holds now that the blacklist gate
        // is lifted, keeping get_role_member_count in sync with
        // get_role_members/has_role_internal.
        Self::adjust_role_member_counts_for_blacklist_change(&env, &target, true);

        env.events().publish(
            (Symbol::new(
                &env,
                router_common::EVENT_ADDRESS_UNBLACKLISTED,
            ),),
            target,
        );
        Ok(())
    }

    /// Adjusts `RoleMemberCount` for every role in `target`'s `AddressRoles`
    /// list that it directly and actively (non-expired) holds, by +1 (when
    /// `increment` is true, i.e. on unblacklist) or -1 (on blacklist).
    fn adjust_role_member_counts_for_blacklist_change(
        env: &Env,
        target: &Address,
        increment: bool,
    ) {
        let roles: Vec<String> = env
            .storage()
            .instance()
            .get(&DataKey::AddressRoles(target.clone()))
            .unwrap_or_else(|| Vec::new(env));

        for role in roles.iter() {
            if Self::has_direct_role_internal(env, target, &role) {
                let current: u32 = env
                    .storage()
                    .instance()
                    .get::<DataKey, u32>(&DataKey::RoleMemberCount(role.clone()))
                    .unwrap_or(0u32);
                let new_count = if increment {
                    current.saturating_add(1)
                } else {
                    current.saturating_sub(1)
                };
                env.storage()
                    .instance()
                    .set(&DataKey::RoleMemberCount(role.clone()), &new_count);
            }
        }
    }

    pub fn is_blacklisted(env: Env, target: Address) -> bool {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        Self::is_blacklisted_internal(&env, &target)
    }

    fn is_blacklisted_internal(env: &Env, target: &Address) -> bool {
        env.storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::Blacklisted(target.clone()))
            .unwrap_or(false)
    }

    pub fn get_role_members(env: Env, role: String) -> Vec<Address> {
        Self::get_role_members_paginated(env, role, 0, MAX_PAGE_LIMIT)
    }

    pub fn get_role_members_paginated(env: Env, role: String, start: u32, limit: u32) -> Vec<Address> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let all_members: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::RoleMembers(role.clone()))
            .unwrap_or_else(|| Vec::new(&env));

        // Filter out expired roles
        let mut active_members = Vec::new(&env);
        let limit = limit.min(MAX_PAGE_LIMIT);
        let mut skipped = 0u32;
        for member in all_members.iter() {
            if Self::has_role_internal(&env, &member, &role) {
                if skipped < start { skipped += 1; continue; }
                if active_members.len() >= limit { break; }
                active_members.push_back(member.clone());
            }
        }
        active_members
    }

    pub fn get_roles_for_address(env: Env, addr: Address) -> Vec<String> {
        Self::get_roles_for_address_paginated(env, addr, 0, MAX_PAGE_LIMIT)
    }

    pub fn get_roles_for_address_paginated(env: Env, addr: Address, start: u32, limit: u32) -> Vec<String> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        let roles: Vec<String> = env.storage().instance().get(&DataKey::AddressRoles(addr)).unwrap_or_else(|| Vec::new(&env));
        let mut page = Vec::new(&env);
        let end = start.saturating_add(limit.min(MAX_PAGE_LIMIT)).min(roles.len());
        let mut i = start;
        while i < end { page.push_back(roles.get(i).unwrap()); i += 1; }
        page
    }

    /// Transfer an existing role grant from one address to another.
    ///
    /// Semantics (per task): transfers only if `from` currently has the role
    /// *active* (i.e. not expired). Expired grants on `from` are rejected.
    ///
    /// The destination `to` receives the same expiry timestamp as `from`.
    pub fn transfer_role_membership(
        env: Env,
        caller: Address,
        role: String,
        from: Address,
        to: Address,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_role_manager(&env, &caller, &role)?;

        // Must be active on `from`.
        if !Self::has_role_internal(&env, &from, &role) {
            return Err(AccessError::RoleNotFound);
        }

        // No-op but still validate that `from` currently has the role active.
        if from == to {
            return Ok(());
        }

        // Do not overwrite an existing active assignment on destination.
        if Self::has_role_internal(&env, &to, &role) {
            return Err(AccessError::DestinationAlreadyHasRole);
        }

        // Read expiry timestamp from storage. Since from is active, this should exist.
        let expiry = env
            .storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::RoleExpiry(role.clone(), from.clone()))
            .ok_or(AccessError::RoleNotFound)?;

        // Check blacklist before any storage mutations (cheaper, has no side effects).
        if Self::is_blacklisted_internal(&env, &to) {
            return Err(AccessError::Blacklisted);
        }

        // Remove grant from source (including member counters/lists).
        Self::deactivate_role_grant(&env, &role, &from);

        // Track this role in AllRoles if it's the first time we've seen it.
        Self::track_role_in_all_roles(&env, &role)?;

        // Grant to destination with same expiry timestamp. `to` was just
        // verified above to not currently have the role active, so it is
        // always transitioning from inactive to active here.
        Self::activate_role_grant(&env, &role, &to, expiry, false);

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_GRANTED),),
            (to.clone(), role.clone(), expiry),
        );

        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_REVOKED),),
            (role, from),
        );

        Ok(())
    }

    /// Transfer super-admin control to a new address.
    ///
    /// The current super-admin must authorise the call. The destination is
    /// checked against the blacklist before the transfer completes. After a
    /// successful transfer the previous super-admin loses all privileged
    /// access — this operation cannot be undone by the old admin.
    ///
    /// See also: [`Self::blacklist`], [`Self::unblacklist`].
    pub fn transfer_super_admin(
        env: Env,
        current: Address,
        new_admin: Address,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        current.require_auth();
        Self::require_super_admin(&env, &current)?;
        if Self::is_blacklisted_internal(&env, &new_admin) {
            return Err(AccessError::Blacklisted);
        }
        env.storage()
            .instance()
            .set(&DataKey::SuperAdmin, &new_admin);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ADMIN_TRANSFERRED),),
            (current, new_admin),
        );
        Ok(())
    }

    pub fn super_admin(env: Env) -> Result<Address, AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        env.storage()
            .instance()
            .get(&DataKey::SuperAdmin)
            .ok_or(AccessError::NotInitialized)
    }

    /// Force-expires `target`'s grant of `role`, identical in effect to letting the
    /// grant's expiry lapse naturally. Unlike `revoke_role`, only the super-admin
    /// may call this (not a per-role `RoleAdmin`).
    pub fn expire_role(
        env: Env,
        caller: Address,
        role: String,
        target: Address,
    ) -> Result<(), AccessError> {
        router_common::extend_instance_ttl(&env, INSTANCE_TTL_THRESHOLD, INSTANCE_TTL_EXTEND_TO);
        caller.require_auth();
        Self::require_super_admin(&env, &caller)?;

        // Same guard as `revoke_role`: check the raw storage key so a grant
        // that never existed is rejected instead of silently emitting a
        // `role_expired` event for it.
        let key = DataKey::HasRole(role.clone(), target.clone());
        if !env.storage().instance().has(&key) {
            return Err(AccessError::RoleNotFound);
        }

        Self::deactivate_role_grant(&env, &role, &target);
        env.events().publish(
            (Symbol::new(&env, router_common::EVENT_ROLE_EXPIRED),),
            (role, target),
        );
        Ok(())
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    /// Fully deactivates a role grant: removes `HasRole`, decrements
    /// `RoleMemberCount` if the grant was counted, and removes the grant from
    /// `RoleMembers(role)`, `AddressRoles(target)`, and
    /// `RoleExpiry(role, target)`. Shared by `revoke_role` and `expire_role`
    /// so both leave identical, consistent bookkeeping behind.
    ///
    /// Issue #1647: whether to decrement is decided from the raw `HasRole`
    /// entry, not from `has_role_internal` — the latter returns `false` for a
    /// grant that has naturally expired, even though that grant is still
    /// counted in `RoleMemberCount`. Blacklisted addresses are skipped because
    /// `blacklist` already decremented their counts.
    fn deactivate_role_grant(env: &Env, role: &String, target: &Address) {
        let key = DataKey::HasRole(role.clone(), target.clone());
        let was_counted =
            env.storage().instance().has(&key) && !Self::is_blacklisted_internal(env, target);

        env.storage().instance().remove(&key);

        if was_counted {
            let current: u32 = env
                .storage()
                .instance()
                .get::<DataKey, u32>(&DataKey::RoleMemberCount(role.clone()))
                .unwrap_or(0u32);
            let new_count = current.saturating_sub(1);
            env.storage()
                .instance()
                .set(&DataKey::RoleMemberCount(role.clone()), &new_count);
        }

        let mut members: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::RoleMembers(role.clone()))
            .unwrap_or_else(|| Vec::new(env));
        if let Some(i) = members.iter().position(|a| a == *target) {
            members.remove(i as u32);
        }
        env.storage()
            .instance()
            .set(&DataKey::RoleMembers(role.clone()), &members);

        let mut roles: Vec<String> = env
            .storage()
            .instance()
            .get(&DataKey::AddressRoles(target.clone()))
            .unwrap_or_else(|| Vec::new(env));
        if let Some(i) = roles.iter().position(|r| r == *role) {
            roles.remove(i as u32);
        }
        env.storage()
            .instance()
            .set(&DataKey::AddressRoles(target.clone()), &roles);

        env.storage()
            .instance()
            .remove(&DataKey::RoleExpiry(role.clone(), target.clone()));
    }

    /// Activates `role` for `account`: sets `HasRole`, adds `account` to
    /// `RoleMembers(role)` and `role` to `AddressRoles(account)` if not
    /// already present, writes `RoleExpiry(role, account)`, and bumps
    /// `RoleMemberCount` unless `was_already_active` is `true`. Shared by
    /// `grant_role_internal` and `transfer_role_membership` so both leave
    /// identical, consistent bookkeeping behind.
    ///
    /// Callers must have already validated their own pre-conditions
    /// (blacklist checks, cap checks, duplicate-grant checks) before calling
    /// this — it performs the storage writes unconditionally.
    fn activate_role_grant(
        env: &Env,
        role: &String,
        account: &Address,
        expiry_timestamp: u64,
        was_already_active: bool,
    ) {
        env.storage()
            .instance()
            .set(&DataKey::HasRole(role.clone(), account.clone()), &true);

        let mut members: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::RoleMembers(role.clone()))
            .unwrap_or_else(|| Vec::new(env));
        if !members.iter().any(|a| a == *account) {
            members.push_back(account.clone());
        }
        env.storage()
            .instance()
            .set(&DataKey::RoleMembers(role.clone()), &members);

        if !was_already_active {
            let count: u32 = env
                .storage()
                .instance()
                .get::<DataKey, u32>(&DataKey::RoleMemberCount(role.clone()))
                .unwrap_or(0u32);
            env.storage()
                .instance()
                .set(&DataKey::RoleMemberCount(role.clone()), &count.saturating_add(1));
        }

        let mut roles: Vec<String> = env
            .storage()
            .instance()
            .get(&DataKey::AddressRoles(account.clone()))
            .unwrap_or_else(|| Vec::new(env));
        if !roles.iter().any(|r| r == *role) {
            roles.push_back(role.clone());
        }
        env.storage()
            .instance()
            .set(&DataKey::AddressRoles(account.clone()), &roles);

        env.storage()
            .instance()
            .set(&DataKey::RoleExpiry(role.clone(), account.clone()), &expiry_timestamp);
    }

    /// Track a role name in the AllRoles list if it hasn't been seen before.
    ///
    /// Returns `Err(AccessError::MaxRolesExceeded)` when the system has already
    /// reached its configured `max_roles` cap and `role` is a brand-new name.
    fn track_role_in_all_roles(env: &Env, role: &String) -> Result<(), AccessError> {
        let mut all_roles: Vec<String> = env
            .storage()
            .instance()
            .get(&DataKey::AllRoles)
            .unwrap_or_else(|| Vec::new(env));
        if !all_roles.iter().any(|r| r == *role) {
            let (max_roles, _) = Self::role_limits_internal(env);
            if all_roles.len() >= max_roles {
                return Err(AccessError::MaxRolesExceeded);
            }
            all_roles.push_back(role.clone());
            env.storage().instance().set(&DataKey::AllRoles, &all_roles);
        }
        Ok(())
    }

    fn access_error_to_batch(env: &Env, err: AccessError) -> router_common::BatchItemError {
        match err {
            AccessError::AlreadyHasRole => router_common::BatchItemError::AlreadyExists,
            AccessError::Unauthorized => router_common::BatchItemError::Unauthorized,
            AccessError::Blacklisted => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "Blacklisted"),
            ),
            AccessError::InvalidExpiry => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "InvalidExpiry"),
            ),
            AccessError::AlreadyInitialized => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "AlreadyInitialized"),
            ),
            AccessError::NotInitialized => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "NotInitialized"),
            ),
            AccessError::RoleNotFound => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "RoleNotFound"),
            ),
            AccessError::CannotBlacklistAdmin => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "CannotBlacklistAdmin"),
            ),
            AccessError::DestinationAlreadyHasRole => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "DestinationAlreadyHasRole"),
            ),
            AccessError::HierarchyCycle => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "HierarchyCycle"),
            ),
            AccessError::HierarchyTooDeep => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "HierarchyTooDeep"),
            ),
            AccessError::MaxRolesExceeded => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "MaxRolesExceeded"),
            ),
            AccessError::MaxGrantsPerRoleExceeded => router_common::BatchItemError::Custom(
                soroban_sdk::String::from_str(env, "MaxGrantsPerRoleExceeded"),
            ),
        }
    }

    /// Read `(max_roles, max_grants_per_role)` from storage, falling back to defaults.
    fn role_limits_internal(env: &Env) -> (u32, u32) {
        env.storage()
            .instance()
            .get::<DataKey, (u32, u32)>(&DataKey::RoleLimits)
            .unwrap_or((DEFAULT_MAX_ROLES, DEFAULT_MAX_GRANTS_PER_ROLE))
    }

    /// Validates a prospective `role -> parent_role` edge: rejects it if it
    /// would create a cycle, or if it would make the longest ancestor chain
    /// reachable from `role` reach/exceed `MAX_HIERARCHY_DEPTH` — the same
    /// bound `has_role_internal` enforces when walking up from a role, so a
    /// chain accepted here is guaranteed to be fully walkable there.
    fn ensure_no_role_parent_cycle(
        env: &Env,
        role: &String,
        parent_role: &String,
    ) -> Result<(), AccessError> {
        let mut current = parent_role.clone();
        // The role -> parent_role edge itself is depth 1.
        let mut depth: u32 = 1;

        loop {
            if &current == role {
                return Err(AccessError::HierarchyCycle);
            }

            if depth >= MAX_HIERARCHY_DEPTH {
                return Err(AccessError::HierarchyTooDeep);
            }

            match env
                .storage()
                .instance()
                .get::<DataKey, String>(&DataKey::RoleParent(current.clone()))
            {
                Some(parent) => {
                    current = parent;
                    depth += 1;
                }
                None => return Ok(()),
            }
        }
    }

    fn grant_role_internal(
        env: &Env,
        account: &Address,
        role: &String,
        expires_in: Option<u64>,
    ) -> Result<(), AccessError> {
        // Grant can transition an (role, account) pair from inactive to active.
        // Maintain RoleMemberCount without iterating RoleMembers.

        if Self::is_blacklisted_internal(env, account) {
            return Err(AccessError::Blacklisted);
        }

        let raw_key = DataKey::HasRole(role.clone(), account.clone());
        let has_raw_assignment = env.storage().instance().has(&raw_key);

        let expiry_timestamp = match expires_in {
            Some(seconds) => env
                .ledger()
                .timestamp()
                .checked_add(seconds)
                .ok_or(AccessError::InvalidExpiry)?,
            None => u64::MAX,
        };

        // If there is an existing unexpired assignment, only treat it as a duplicate error when
        // the requested expiry matches the existing expiry.
        //
        // This allows admins to extend/shorten expiry (or remove it by granting with `None`).
        let currently_active = has_raw_assignment && Self::has_role_internal(env, account, role);
        if currently_active {
            let existing_expiry = env
                .storage()
                .instance()
                .get::<DataKey, u64>(&DataKey::RoleExpiry(role.clone(), account.clone()))
                .unwrap_or(u64::MAX);

            if existing_expiry == expiry_timestamp {
                return Err(AccessError::AlreadyHasRole);
            }
        }

        // Issue #1433: every check that can fail must run *before* any
        // storage write. grant_role_batch records a per-account error and
        // still returns Ok(result) — it does not roll back writes already
        // made by this call the way a bare Err from grant_role does — so a
        // write made here before this point would persist even though the
        // batch reports the grant as rejected.
        let mut members: Vec<Address> = env
        // Track this role in AllRoles if it's the first time we've seen it
        Self::track_role_in_all_roles(env, role)?;

        // Enforce MaxGrantsPerRole before adding a brand-new member. Not
        // relevant when `account` is already recorded in RoleMembers (a
        // fresh grant, an expiry update, or a re-grant of a previously
        // expired assignment all keep the same membership-list entry).
        let already_a_member: Vec<Address> = env
            .storage()
            .instance()
            .get(&DataKey::RoleMembers(role.clone()))
            .unwrap_or_else(|| Vec::new(env));
        let is_new_member = !members.iter().any(|a| a == *account);
        if is_new_member {
            // Enforce MaxGrantsPerRole before adding a new member.
        if !already_a_member.iter().any(|a| a == *account) {
            let (_, max_grants) = Self::role_limits_internal(env);
            let current_count: u32 = env
                .storage()
                .instance()
                .get::<DataKey, u32>(&DataKey::RoleMemberCount(role.clone()))
                .unwrap_or(0u32);
            if current_count >= max_grants {
                return Err(AccessError::MaxGrantsPerRoleExceeded);
            }
        }

        // Track this role in AllRoles if it's the first time we've seen it
        Self::track_role_in_all_roles(env, role)?;

        env.storage()
            .instance()
            .set(&DataKey::HasRole(role.clone(), account.clone()), &true);

        if is_new_member {
            members.push_back(account.clone());
        }
        env.storage()
            .instance()
            .set(&DataKey::RoleMembers(role.clone()), &members);

        // Increment RoleMemberCount when the account transitions from inactive to active.
        // This covers two cases:
        //   1. Brand-new grant (no prior assignment).
        //   2. Re-grant of a previously expired role (raw assignment exists but was inactive).
        // An expiry update on a live role must NOT increment to avoid double-counting.
        if !currently_active {
            let count: u32 = env
                .storage()
                .instance()
                .get::<DataKey, u32>(&DataKey::RoleMemberCount(role.clone()))
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&DataKey::RoleMemberCount(role.clone()), &count.saturating_add(1));
        }

        let mut roles: Vec<String> = env
            .storage()
            .instance()
            .get(&DataKey::AddressRoles(account.clone()))
            .unwrap_or_else(|| Vec::new(env));
        if !roles.iter().any(|r| r == *role) {
            roles.push_back(role.clone());
        }

        // `currently_active` covers both brand-new grants and re-grants of a
        // previously expired role (raw assignment exists but was inactive);
        // an expiry update on a role that's already live must not bump
        // RoleMemberCount again, to avoid double-counting.
        Self::activate_role_grant(env, role, account, expiry_timestamp, currently_active);

        env.events().publish(
            (Symbol::new(env, router_common::EVENT_ROLE_GRANTED),),
            (account.clone(), role.clone(), expiry_timestamp),
        );
        Ok(())
    }

    /// Checks that `caller` is the stored super-admin and not blacklisted.
    ///
    /// Issue #1199: this alone is the correct gate for every super-admin-only
    /// function in this file — it performs the same NotInitialized/
    /// Unauthorized check as `router_common::require_admin_simple!` against
    /// `DataKey::SuperAdmin`, plus the blacklist check that macro doesn't
    /// have. Calling `require_admin_simple!` immediately before this (as
    /// several functions here used to) is pure redundancy: it can never
    /// reject anything this function wouldn't already reject on its own.
    fn require_super_admin(env: &Env, caller: &Address) -> Result<(), AccessError> {
        if Self::is_blacklisted_internal(env, caller) {
            return Err(AccessError::Blacklisted);
        }
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::SuperAdmin)
            .ok_or(AccessError::NotInitialized)?;
        if &admin != caller {
            return Err(AccessError::Unauthorized);
        }
        Ok(())
    }

    fn require_role_manager(env: &Env, caller: &Address, role: &String) -> Result<(), AccessError> {
        if Self::is_blacklisted_internal(env, caller) {
            return Err(AccessError::Blacklisted);
        }

        // Check if super admin exists first, return NotInitialized if not
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::SuperAdmin)
            .ok_or(AccessError::NotInitialized)?;

        if &admin == caller {
            return Ok(());
        }

        if let Some(role_admin) = env
            .storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::RoleAdmin(role.clone()))
        {
            if &role_admin == caller {
                return Ok(());
            }
        }
        Err(AccessError::Unauthorized)
    }

    fn has_role_internal(env: &Env, account: &Address, role: &String) -> bool {
        if Self::is_blacklisted_internal(env, account) {
            return false;
        }

        let mut current_role = role.clone();
        let mut depth = 0u32;

        loop {
            if Self::has_direct_role_internal(env, account, &current_role) {
                return true;
            }

            depth += 1;
            if depth >= MAX_HIERARCHY_DEPTH {
                return false;
            }

            match env
                .storage()
                .instance()
                .get::<DataKey, String>(&DataKey::RoleParent(current_role.clone()))
            {
                Some(parent_role) => current_role = parent_role,
                None => return false,
            }
        }
    }

    fn has_direct_role_internal(env: &Env, account: &Address, role: &String) -> bool {
        let has_role = env
            .storage()
            .instance()
            .get::<DataKey, bool>(&DataKey::HasRole(role.clone(), account.clone()))
            .unwrap_or(false);

        if !has_role {
            return false;
        }

        // Check if role has expired.
        // `expires_at` is the last valid timestamp: the role is still active when
        // `current_timestamp == expires_at` and only expired once it strictly
        // exceeds `expires_at`, consistent with `is_route_expired` in router-core.
        if let Some(expires_at) = env
            .storage()
            .instance()
            .get::<DataKey, u64>(&DataKey::RoleExpiry(role.clone(), account.clone()))
        {
            let current_timestamp = env.ledger().timestamp();
            if current_timestamp > expires_at {
                return false;
            }
        }

        true
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events, Ledger},
        vec, Env, IntoVal, Symbol,
    };

    fn setup() -> (Env, Address, RouterAccessClient<'static>) {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, RouterAccess);
        let client = RouterAccessClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        client.initialize(&admin);
        (env, admin, client)
    }

    // ... (all your existing tests remain unchanged) ...

    #[test]
    fn test_grant_role_rejects_overflowing_expiry() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        env.ledger().set_timestamp(1);
        let result = client.try_grant_role(&admin, &user, &role, &Some(u64::MAX));
        assert_eq!(result, Err(Ok(AccessError::InvalidExpiry)));
        assert!(!client.has_role(&user, &role));
    }

    #[test]
    fn test_grant_role_fails_when_max_roles_exceeded() {
        let (env, admin, client) = setup();
        client.set_role_limits(&admin, &Some(1), &None); // only 1 distinct role name allowed
        let user = Address::generate(&env);

        let role_a = String::from_str(&env, "role-a");
        client.grant_role(&admin, &user, &role_a, &None); // consumes the only slot

        let role_b = String::from_str(&env, "role-b");
        let result = client.try_grant_role(&admin, &user, &role_b, &None);
        assert_eq!(result, Err(Ok(AccessError::MaxRolesExceeded)));
    }

    #[test]
    fn test_regrant_of_tracked_role_does_not_hit_max_roles_cap() {
        let (env, admin, client) = setup();
        client.set_role_limits(&admin, &Some(1), &None); // only 1 distinct role name allowed
        let user_one = Address::generate(&env);
        let user_two = Address::generate(&env);

        let role_a = String::from_str(&env, "role-a");
        client.grant_role(&admin, &user_one, &role_a, &None); // consumes the only slot

        // Granting the same (already-tracked) role name to a different address
        // must not hit the MaxRolesExceeded cap, since AllRoles is unchanged.
        let result = client.try_grant_role(&admin, &user_two, &role_a, &None);
        assert!(result.is_ok());
    }

    #[test]
    fn test_expired_role_not_recognized() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(10));

        env.ledger().set_timestamp(env.ledger().timestamp() + 20);

        assert!(!client.has_role(&user, &role));
    }

    #[test]
    fn test_role_expires_correctly_with_timestamp() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(1));

        env.ledger().set_timestamp(env.ledger().timestamp() + 5);

        assert!(!client.has_role(&user, &role));
    }

    /// `expires_at` is the **last valid** timestamp: the role must still be
    /// active when `current_timestamp == expires_at` and only expired once
    /// `current_timestamp > expires_at`. This mirrors the semantics of
    /// `is_route_expired` in router-core and makes the boundary consistent
    /// across the entire suite.
    #[test]
    fn test_role_valid_at_exact_expiry_timestamp_expired_one_second_after() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        let now = env.ledger().timestamp();
        client.grant_role(&admin, &user, &role, &Some(10));
        // expires_at == now + 10

        // At exactly expires_at the role is still valid.
        env.ledger().set_timestamp(now + 10);
        assert!(client.has_role(&user, &role));
        assert!(!client.is_role_expired(&role, &user));

        // One second past expires_at the role is expired.
        env.ledger().set_timestamp(now + 11);
        assert!(!client.has_role(&user, &role));
        assert!(client.is_role_expired(&role, &user));
    }

    #[test]
    fn test_set_role_admin_emits_event() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let new_role_admin = Address::generate(&env);

        client.set_role_admin(&admin, &role, &new_role_admin);

        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, "role_admin_set"));
        let (emitted_role, emitted_admin): (String, Address) = last.2.into_val(&env);
        assert_eq!(emitted_role, role);
        assert_eq!(emitted_admin, new_role_admin);
    }

    #[test]
    fn test_set_role_admin_rejects_blacklisted_address() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let blacklisted_addr = Address::generate(&env);

        // Blacklist the address
        client.blacklist(&admin, &blacklisted_addr);

        // Try to set blacklisted address as role admin
        let result = client.try_set_role_admin(&admin, &role, &blacklisted_addr);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));
    }

    #[test]
    fn test_set_role_admin_valid_address_succeeds() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let valid_addr = Address::generate(&env);

        // Set a non-blacklisted address as role admin
        client.set_role_admin(&admin, &role, &valid_addr);

        // Verify the role admin was set correctly
        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, "role_admin_set"));
        let (emitted_role, emitted_admin): (String, Address) = last.2.into_val(&env);
        assert_eq!(emitted_role, role);
        assert_eq!(emitted_admin, valid_addr);
    }

    #[test]
    fn test_blacklisted_role_admin_cannot_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "editor");
        let attacker = Address::generate(&env);
        let victim = Address::generate(&env);

        // Designate attacker as editor admin
        client.set_role_admin(&admin, &role, &attacker);

        // Blacklist the attacker
        client.blacklist(&admin, &attacker);

        // Try to grant role - should fail with Blacklisted
        let result = client.try_grant_role(&attacker, &victim, &role, &None);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));
    }

    #[test]
    fn test_blacklisted_role_admin_cannot_revoke() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "editor");
        let attacker = Address::generate(&env);
        let victim = Address::generate(&env);

        // Designate attacker as editor admin
        client.set_role_admin(&admin, &role, &attacker);

        // Grant role to victim
        client.grant_role(&admin, &victim, &role, &None);

        // Blacklist the attacker
        client.blacklist(&admin, &attacker);

        // Try to revoke role - should fail with Blacklisted
        let result = client.try_revoke_role(&attacker, &role, &victim);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));
    }

    // ── Issue #174: grant_role missing writes ────────────────────────────────

    #[test]
    fn test_revoke_role_succeeds_after_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "editor");
        let user = Address::generate(&env);

        // Grant the role
        client.grant_role(&admin, &user, &role, &None);

        // Revoke should succeed (not return RoleNotFound)
        let result = client.try_revoke_role(&admin, &role, &user);
        assert!(result.is_ok(), "revoke_role should succeed after grant");

        // Verify role is no longer present
        assert!(!client.has_role(&user, &role));
    }

    #[test]
    fn test_revoke_role_removes_expiry() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "editor");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(100));

        client.revoke_role(&admin, &role, &user);

        // After revoke_role, is_role_expired returns false
        assert!(!client.is_role_expired(&role, &user));

        // No RoleExpiry key exists in storage
        let has_expiry: bool = env.as_contract(&client.address, || {
            env.storage()
                .instance()
                .has(&DataKey::RoleExpiry(role.clone(), user.clone()))
        });
        assert!(!has_expiry);
    }

    #[test]
    fn test_get_role_members_populated_after_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "editor");
        let user1 = Address::generate(&env);
        let user2 = Address::generate(&env);

        // Initially, role should have no members
        let members_before = client.get_role_members(&role);
        assert!(members_before.is_empty());

        // Grant role to user1
        client.grant_role(&admin, &user1, &role, &None);

        // Check that user1 is in role members
        let members_after_first = client.get_role_members(&role);
        assert_eq!(members_after_first.len(), 1);
        assert!(members_after_first.contains(&user1));

        // Grant role to user2
        client.grant_role(&admin, &user2, &role, &None);

        // Check that both users are in role members
        let members_after_second = client.get_role_members(&role);
        assert_eq!(members_after_second.len(), 2);
        assert!(members_after_second.contains(&user1));
        assert!(members_after_second.contains(&user2));
    }

    // Issue #175: grant_role missing guards

    #[test]
    fn test_grant_role_blacklisted_account_fails() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let blacklisted_user = Address::generate(&env);

        client.blacklist(&admin, &blacklisted_user);

        let result = client.try_grant_role(&admin, &blacklisted_user, &role, &None);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));
    }

    #[test]
    fn test_grant_role_already_has_role_fails() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        // Duplicate grant with identical expiry should fail.
        client.grant_role(&admin, &user, &role, &None);

        let result = client.try_grant_role(&admin, &user, &role, &None);
        assert_eq!(result, Err(Ok(AccessError::AlreadyHasRole)));
    }

    #[test]
    fn test_grant_role_returns_error_on_unauthorized() {
        let (env, _admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let unauthorized = Address::generate(&env);
        let user = Address::generate(&env);

        let result = client.try_grant_role(&unauthorized, &user, &role, &None);
        assert_eq!(result, Err(Ok(AccessError::Unauthorized)));
    }

    #[test]
    fn test_grant_role_already_has_role_duplicate_with_identical_expiry_fails() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(100));

        let result = client.try_grant_role(&admin, &user, &role, &Some(100));
        assert_eq!(result, Err(Ok(AccessError::AlreadyHasRole)));
    }

    #[test]
    fn test_grant_role_extends_expiry_if_role_exists() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        let now = env.ledger().timestamp();
        client.grant_role(&admin, &user, &role, &Some(100));
        assert_eq!(client.get_role_expiry(&role, &user), Some(now + 100));

        // Extend expiry
        client.grant_role(&admin, &user, &role, &Some(200));
        assert_eq!(client.get_role_expiry(&role, &user), Some(now + 200));
        assert!(client.has_role(&user, &role));
    }

    #[test]
    fn test_grant_role_shortens_expiry_if_role_exists() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        let now = env.ledger().timestamp();
        client.grant_role(&admin, &user, &role, &Some(200));
        assert_eq!(client.get_role_expiry(&role, &user), Some(now + 200));

        // Shorten expiry
        client.grant_role(&admin, &user, &role, &Some(50));
        assert_eq!(client.get_role_expiry(&role, &user), Some(now + 50));
        assert!(client.has_role(&user, &role));

        // After the shortened expiry, role should be considered expired
        env.ledger().set_timestamp(now + 51);
        assert!(!client.has_role(&user, &role));
    }

    #[test]
    fn test_grant_role_after_expiry_succeeds() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        let now = env.ledger().timestamp();
        client.grant_role(&admin, &user, &role, &Some(100));
        env.ledger().set_timestamp(now + 101);
        assert!(!client.has_role(&user, &role));

        // Re-grant should succeed after expiry.
        assert!(client
            .try_grant_role(&admin, &user, &role, &Some(100))
            .is_ok());
        assert!(client.has_role(&user, &role));
    }

    #[test]
    fn test_grant_role_none_expiry_over_existing_some_makes_permanent() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(100));
        assert!(client.has_role(&user, &role));
        assert_ne!(client.get_role_expiry(&role, &user), Some(u64::MAX));

        // Upgrade to permanent
        client.grant_role(&admin, &user, &role, &None);
        assert_eq!(client.get_role_expiry(&role, &user), Some(u64::MAX));

        // Still active far in the future
        let future = env.ledger().timestamp() + 10_000;
        env.ledger().set_timestamp(future);
        assert!(client.has_role(&user, &role));
    }

    #[test]
    fn test_blacklisted_address_cannot_use_role() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &None);
        assert!(client.has_role(&user, &role));

        client.blacklist(&admin, &user);
        assert!(!client.has_role(&user, &role));

        client.unblacklist(&admin, &user);
        assert!(client.has_role(&user, &role));
    }

    #[test]
    fn test_get_roles_for_address_populated_after_grant() {
        let (env, admin, client) = setup();
        let user = Address::generate(&env);
        let role1 = String::from_str(&env, "editor");
        let role2 = String::from_str(&env, "viewer");

        // Initially, user should have no roles
        let roles_before = client.get_roles_for_address(&user);
        assert!(roles_before.is_empty());

        // Grant role1 to user
        client.grant_role(&admin, &user, &role1, &None);

        // Check that role1 is in user's roles
        let roles_after_first = client.get_roles_for_address(&user);
        assert_eq!(roles_after_first.len(), 1);
        assert!(roles_after_first.contains(&role1));

        // Grant role2 to user
        client.grant_role(&admin, &user, &role2, &None);

        // Check that both roles are in user's roles
        let roles_after_second = client.get_roles_for_address(&user);
        assert_eq!(roles_after_second.len(), 2);
        assert!(roles_after_second.contains(&role1));
        assert!(roles_after_second.contains(&role2));
    }

    #[test]
    fn test_old_super_admin_locked_out_after_transfer() {
        let (env, admin, client) = setup();
        let new_admin = Address::generate(&env);
        client.transfer_super_admin(&admin, &new_admin);

        // Old admin should no longer be able to call super-admin functions.
        // Use the correct grant_role argument order: (admin, account, role, expires_in).
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        assert_eq!(
            client.try_grant_role(&admin, &user, &role, &None),
            Err(Ok(AccessError::Unauthorized))
        );

        // New admin should be able to grant roles.
        assert!(client
            .try_grant_role(&new_admin, &user, &role, &None)
            .is_ok());
    }

    #[test]
    fn test_transfer_super_admin_to_self_succeeds() {
        // Edge case: transferring to self should be a no-op but not error
        let (_env, admin, client) = setup();
        assert!(client.try_transfer_super_admin(&admin, &admin).is_ok());
        assert_eq!(client.super_admin(), admin);
    }

    #[test]
    fn test_transfer_super_admin_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        assert_eq!(
            client.try_transfer_super_admin(&attacker, &attacker),
            Err(Ok(AccessError::Unauthorized))
        );
    }

    #[test]
    fn test_revoke_role_removes_storage_key() {
        // Verifies revoke_role removes the HasRole key rather than setting it to false,
        // so a subsequent grant_role on the same (role, target) pair succeeds.
        // grant_role uses signature (admin, account, role, expires_in).
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &role, &None);
        assert!(client.has_role(&user, &role));
        client.revoke_role(&admin, &role, &user);
        assert!(!client.has_role(&user, &role));
        // Re-granting must succeed — if the key was set to false instead of removed,
        // has_role_internal would return false but the key would still exist,
        // and a future implementation checking .has() would wrongly block the grant.
        assert!(client.try_grant_role(&admin, &user, &role, &None).is_ok());
        assert!(client.has_role(&user, &role));
    }

    #[test]
    fn test_revoke_nonexistent_role_fails() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        // Never granted — should return RoleNotFound
        let result = client.try_revoke_role(&admin, &role, &user);
        assert_eq!(result, Err(Ok(AccessError::RoleNotFound)));
    }

    // ── Issue #1455: revoke_role on a naturally expired grant ────────────────

    #[test]
    fn test_revoke_role_succeeds_on_expired_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(10));
        env.ledger().set_timestamp(env.ledger().timestamp() + 20);
        assert!(!client.has_role(&user, &role));

        // revoke_role checks the raw storage key, so expired grants can be cleaned up.
        let result = client.try_revoke_role(&admin, &role, &user);
        assert!(result.is_ok());

        let (has_role_key, has_expiry_key) = env.as_contract(&client.address, || {
            (
                env.storage()
                    .instance()
                    .has(&DataKey::HasRole(role.clone(), user.clone())),
                env.storage()
                    .instance()
                    .has(&DataKey::RoleExpiry(role.clone(), user.clone())),
            )
        });
        assert!(!has_role_key);
        assert!(!has_expiry_key);
        assert!(!client.get_roles_for_address(&user).contains(&role));
        assert!(!client.get_role_members(&role).contains(&user));
    }

    // ── Issue #1647: RoleMemberCount must drop for naturally expired grants ──

    #[test]
    fn test_revoke_role_decrements_member_count_for_expired_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(10));
        assert_eq!(client.get_role_member_count(&role), 1);

        // Let the grant expire naturally — nothing touches the counter.
        env.ledger().set_timestamp(env.ledger().timestamp() + 20);
        assert!(!client.has_role(&user, &role));

        // Revoking the expired grant must still decrement the counter.
        client.revoke_role(&admin, &role, &user);
        assert_eq!(client.get_role_member_count(&role), 0);
    }

    #[test]
    fn test_expired_grant_frees_max_grants_per_role_slot() {
        let (env, admin, client) = setup();
        client.set_role_limits(&admin, &None, &Some(1));
        let role = String::from_str(&env, "operator");
        let user_a = Address::generate(&env);
        let user_b = Address::generate(&env);

        client.grant_role(&admin, &user_a, &role, &Some(10));
        assert_eq!(client.get_role_member_count(&role), 1);

        // Expire A's grant, then revoke it to clean up storage.
        env.ledger().set_timestamp(env.ledger().timestamp() + 20);
        assert!(!client.has_role(&user_a, &role));
        client.revoke_role(&admin, &role, &user_a);
        assert_eq!(client.get_role_member_count(&role), 0);

        // The freed slot must allow a new grant.
        assert_eq!(client.try_grant_role(&admin, &user_b, &role, &None), Ok(Ok(())));
        assert!(client.has_role(&user_b, &role));
        assert_eq!(client.get_role_member_count(&role), 1);
    }

    #[test]
    fn test_expire_role_removes_access() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        // Grant with a long expiry
        client.grant_role(&admin, &user, &role, &Some(9999));
        assert!(client.has_role(&user, &role));
        // Force-expire the role
        client.expire_role(&admin, &role, &user);
        assert!(!client.has_role(&user, &role));
    }

    #[test]
    fn test_expire_role_allows_regrant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &role, &Some(9999));
        client.expire_role(&admin, &role, &user);
        // Should be able to grant again
        assert!(client
            .try_grant_role(&admin, &user, &role, &Some(9999))
            .is_ok());
        assert!(client.has_role(&user, &role));
    }

    #[test]
    fn test_expire_role_unauthorized_fails() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        let attacker = Address::generate(&env);
        client.grant_role(&admin, &user, &role, &Some(9999));
        let result = client.try_expire_role(&attacker, &role, &user);
        assert_eq!(result, Err(Ok(AccessError::Unauthorized)));
    }

    // ── Issue #1265: expire_role on a grant that never existed ───────────────

    #[test]
    fn test_expire_nonexistent_role_fails() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        // Never granted — must be rejected, not accepted with a misleading
        // `role_expired` event.
        let result = client.try_expire_role(&admin, &role, &user);
        assert_eq!(result, Err(Ok(AccessError::RoleNotFound)));
    }

    #[test]
    fn test_revoke_role_emits_event() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &role, &None);
        client.revoke_role(&admin, &role, &user);

        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, "role_revoked"));
        let (emitted_role, emitted_target): (String, Address) = last.2.into_val(&env);
        assert_eq!(emitted_role, role);
        assert_eq!(emitted_target, user);
    }

    #[test]
    fn test_get_role_members_excludes_expired_roles() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        // Grant role with short expiry
        client.grant_role(&admin, &user, &role, &Some(10));

        // Verify user is initially in role members
        let members_before = client.get_role_members(&role);
        assert!(members_before.contains(&user));
        assert_eq!(members_before.len(), 1);

        // Advance time past expiry
        env.ledger().set_timestamp(env.ledger().timestamp() + 20);

        // has_role correctly returns false
        assert!(!client.has_role(&user, &role));

        // get_role_members should not contain the expired user
        let members_after = client.get_role_members(&role);
        assert!(!members_after.contains(&user));
        assert!(members_after.is_empty());
    }

    #[test]
    fn test_get_role_admin_returns_address_after_set() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let role_admin = Address::generate(&env);

        client.set_role_admin(&admin, &role, &role_admin);

        assert_eq!(client.get_role_admin(&role), Some(role_admin));
    }

    #[test]
    fn test_get_role_admin_returns_none_when_not_set() {
        let (env, _admin, client) = setup();
        let role = String::from_str(&env, "operator");

        assert_eq!(client.get_role_admin(&role), None);
    }

    #[test]
    fn test_get_role_limits_defaults() {
        let (_env, _admin, client) = setup();
        assert_eq!(
            client.get_role_limits(),
            (DEFAULT_MAX_ROLES, DEFAULT_MAX_GRANTS_PER_ROLE)
        );
    }

    #[test]
    fn test_set_role_limits_updates_and_persists() {
        let (_env, admin, client) = setup();
        client.set_role_limits(&admin, &Some(5), &Some(2));
        assert_eq!(client.get_role_limits(), (5, 2));
    }

    #[test]
    fn test_set_role_limits_none_resets_to_defaults() {
        let (_env, admin, client) = setup();
        client.set_role_limits(&admin, &Some(5), &Some(2));
        client.set_role_limits(&admin, &None, &None);
        assert_eq!(
            client.get_role_limits(),
            (DEFAULT_MAX_ROLES, DEFAULT_MAX_GRANTS_PER_ROLE)
        );
    }

    #[test]
    fn test_set_role_limits_some_zero_is_stored() {
        let (_env, admin, client) = setup();
        client.set_role_limits(&admin, &Some(0), &Some(0));
        assert_eq!(client.get_role_limits(), (0, 0));
    }

    #[test]
    fn test_set_role_limits_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let attacker = Address::generate(&env);
        assert_eq!(
            client.try_set_role_limits(&attacker, &Some(5), &Some(2)),
            Err(Ok(AccessError::Unauthorized))
        );
        assert_eq!(
            client.get_role_limits(),
            (DEFAULT_MAX_ROLES, DEFAULT_MAX_GRANTS_PER_ROLE)
        );
    }

    #[test]
    fn test_set_role_admin_unauthorized_fails() {
        let (env, _admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let attacker = Address::generate(&env);
        let target = Address::generate(&env);
        let result = client.try_set_role_admin(&attacker, &role, &target);
        assert_eq!(result, Err(Ok(AccessError::Unauthorized)));
    }

    #[test]
    fn test_get_role_expiry_returns_timestamp() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        let now = env.ledger().timestamp();
        client.grant_role(&admin, &user, &role, &Some(100));
        let expiry = client.get_role_expiry(&role, &user);
        assert_eq!(expiry, Some(now + 100));
    }

    #[test]
    fn test_get_role_expiry_none_when_not_granted() {
        let (env, _admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        assert_eq!(client.get_role_expiry(&role, &user), None);
    }

    #[test]
    fn test_get_role_expiry_max_when_no_expiry() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);
        client.grant_role(&admin, &user, &role, &None);
        assert_eq!(client.get_role_expiry(&role, &user), Some(u64::MAX));
    }

    #[test]
    fn test_grant_role_batch_all_succeed() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let (u1, u2) = (Address::generate(&env), Address::generate(&env));
        let accounts = vec![&env, u1.clone(), u2.clone()];
        let result = client.grant_role_batch(&admin, &accounts, &role, &None, &false);
        assert_eq!(result.successes.len(), 2);
        assert_eq!(result.failures.len(), 0);
        assert!(client.has_role(&u1, &role));
        assert!(client.has_role(&u2, &role));
    }

    #[test]
    fn test_grant_role_batch_partial_errors() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let u1 = Address::generate(&env);
        let u2 = Address::generate(&env);
        client.grant_role(&admin, &u1, &role, &None);
        let accounts = vec![&env, u1.clone(), u2.clone(), u1.clone()];
        let result = client.grant_role_batch(&admin, &accounts, &role, &None, &false);
        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.successes.get(0).unwrap().index, 1);
        assert_eq!(result.failures.len(), 2);
        assert_eq!(result.failures.get(0).unwrap().index, 0);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::AlreadyExists
        );
    }

    // ── Issue #1433: grant_role_internal must not write before checking
    //    MaxGrantsPerRoleExceeded ─────────────────────────────────────────────

    // ── Issue #1257: MaxGrantsPerRoleExceeded via try_grant_role ────────────

    #[test]
    fn test_grant_role_fails_when_max_grants_per_role_exceeded() {
        let (env, admin, client) = setup();
        client.set_role_limits(&admin, &None, &Some(1)); // only 1 grantee allowed per role
        let role = String::from_str(&env, "operator");
        let user1 = Address::generate(&env);
        let user2 = Address::generate(&env);

        client.grant_role(&admin, &user1, &role, &None); // consumes the only slot

        let result = client.try_grant_role(&admin, &user2, &role, &None);
        assert_eq!(result, Err(Ok(AccessError::MaxGrantsPerRoleExceeded)));
        assert!(!client.has_role(&user2, &role));
        assert_eq!(client.get_role_member_count(&role), 1);
    }

    #[test]
    fn test_grant_role_succeeds_again_after_slot_freed_at_max_grants() {
        let (env, admin, client) = setup();
        client.set_role_limits(&admin, &None, &Some(1));
        let role = String::from_str(&env, "operator");
        let user1 = Address::generate(&env);
        let user2 = Address::generate(&env);

        client.grant_role(&admin, &user1, &role, &None);
        client.revoke_role(&admin, &role, &user1);

        assert_eq!(client.try_grant_role(&admin, &user2, &role, &None), Ok(Ok(())));
        assert!(client.has_role(&user2, &role));
        assert_eq!(client.get_role_member_count(&role), 1);
    }

    #[test]
    fn test_grant_role_batch_rejected_account_does_not_hold_role_at_cap() {
        let (env, admin, client) = setup();
        client.set_role_limits(&admin, &None, &Some(1)); // only 1 member per role
        let role = String::from_str(&env, "operator");
        let u1 = Address::generate(&env);
        let u2 = Address::generate(&env);
        let accounts = vec![&env, u1.clone(), u2.clone()];

        let result = client.grant_role_batch(&admin, &accounts, &role, &None, &false);

        assert_eq!(result.successes.len(), 1);
        assert_eq!(result.successes.get(0).unwrap().index, 0);
        assert_eq!(result.failures.len(), 1);
        assert_eq!(result.failures.get(0).unwrap().index, 1);
        assert_eq!(
            result.failures.get(0).unwrap().error,
            router_common::BatchItemError::Custom(String::from_str(&env, "MaxGrantsPerRoleExceeded"))
        );

        // The rejected account must not actually hold the role, and the
        // member count/list must reflect only the successful grant.
        assert!(client.has_role(&u1, &role));
        assert!(!client.has_role(&u2, &role));
        assert_eq!(client.get_role_member_count(&role), 1);
        assert_eq!(client.get_role_members(&role), vec![&env, u1.clone()]);
    }

    #[test]
    fn test_grant_role_batch_fail_fast_stops_early() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let u1 = Address::generate(&env);
        client.grant_role(&admin, &u1, &role, &None);
        let u2 = Address::generate(&env);
        let accounts = vec![&env, u1.clone(), u2.clone()];
        let result = client.grant_role_batch(&admin, &accounts, &role, &None, &true);
        assert_eq!(result.successes.len(), 0);
        assert_eq!(result.failures.len(), 1);
        assert!(!client.has_role(&u2, &role));
    }

    // ── Issue #1454: grant_role_batch fatal Unauthorized path ────────────────

    #[test]
    fn test_grant_role_batch_unauthorized_admin_is_fatal() {
        let (env, _admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let stranger = Address::generate(&env);
        let u1 = Address::generate(&env);
        let u2 = Address::generate(&env);
        let accounts = vec![&env, u1.clone(), u2.clone()];

        let result = client.try_grant_role_batch(&stranger, &accounts, &role, &None, &false);
        assert_eq!(result, Err(Ok(AccessError::Unauthorized)));

        // No account may be processed when authorization fails up-front.
        assert!(!client.has_role(&u1, &role));
        assert!(!client.has_role(&u2, &role));
        assert!(client.list_all_roles().is_empty());
    }

    // ── Issue #578: list_all_roles ────────────────────────────────────────────

    #[test]
    fn test_list_all_roles_empty_initially() {
        let (_env, _admin, client) = setup();
        let roles = client.list_all_roles();
        assert!(roles.is_empty());
    }

    #[test]
    fn test_list_all_roles_tracks_roles_from_grant() {
        let (env, admin, client) = setup();
        let role1 = String::from_str(&env, "operator");
        let role2 = String::from_str(&env, "editor");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role1, &None);
        let roles_after_first = client.list_all_roles();
        assert_eq!(roles_after_first.len(), 1);
        assert!(roles_after_first.contains(&role1));

        client.grant_role(&admin, &user, &role2, &None);
        let roles_after_second = client.list_all_roles();
        assert_eq!(roles_after_second.len(), 2);
        assert!(roles_after_second.contains(&role1));
        assert!(roles_after_second.contains(&role2));
    }

    #[test]
    fn test_list_all_roles_tracks_roles_from_set_role_admin() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "viewer");
        let role_admin = Address::generate(&env);

        // set_role_admin with a brand-new role should track it
        client.set_role_admin(&admin, &role, &role_admin);
        let roles = client.list_all_roles();
        assert!(roles.contains(&role));
    }

    #[test]
    fn test_list_all_roles_deduplicates() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user1 = Address::generate(&env);
        let user2 = Address::generate(&env);

        // Grant the same role to two different users — role should only appear once
        client.grant_role(&admin, &user1, &role, &None);
        client.grant_role(&admin, &user2, &role, &None);

        let roles = client.list_all_roles();
        assert_eq!(roles.len(), 1);
        assert!(roles.contains(&role));
    }

    #[test]
    fn test_list_all_roles_persists_after_revoke() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &None);
        client.revoke_role(&admin, &role, &user);

        // Role should still appear in list_all_roles even after all members are revoked
        let roles = client.list_all_roles();
        assert!(roles.contains(&role));
    }

    #[test]
    fn test_role_hierarchy_grants_transitive_access() {
        let (env, admin, client) = setup();
        let viewer = String::from_str(&env, "viewer");
        let editor = String::from_str(&env, "editor");
        let owner = String::from_str(&env, "owner");
        let user = Address::generate(&env);

        client.set_role_parent(&admin, &viewer, &editor);
        client.set_role_parent(&admin, &editor, &owner);
        client.grant_role(&admin, &user, &owner, &None);

        assert!(client.has_role(&user, &owner));
        assert!(client.has_role(&user, &editor));
        assert!(client.has_role(&user, &viewer));
        assert_eq!(client.get_role_parent(&viewer), Some(editor));
    }

    // ── Issue #819: require_super_admin / transfer_super_admin blacklist gap ──

    #[test]
    fn test_blacklisted_address_cannot_regain_super_admin_via_transfer() {
        let (env, admin_a, client) = setup();
        let admin_b = Address::generate(&env);

        // (1) A transfers super-admin to B.
        client.transfer_super_admin(&admin_a, &admin_b);
        assert_eq!(client.super_admin(), admin_b);

        // (2) B blacklists A — allowed, since A is no longer the current
        // super-admin.
        client.blacklist(&admin_b, &admin_a);
        assert!(client.is_blacklisted(&admin_a));

        // (3) B attempts to transfer super-admin back to the now-blacklisted
        // A. This must be rejected.
        let result = client.try_transfer_super_admin(&admin_b, &admin_a);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));

        // Super-admin remains B; A never regains privileged authority.
        assert_eq!(client.super_admin(), admin_b);

        // A blacklisted caller can never pass the super-admin gate for any
        // privileged action, using set_role_admin as a probe. require_super_admin
        // checks blacklist status before identity (see its doc comment), so a
        // caller who is both blacklisted and not the super-admin is rejected
        // as Blacklisted rather than Unauthorized — either way the call is
        // correctly denied.
        let role = String::from_str(&env, "operator");
        let victim = Address::generate(&env);
        let probe = client.try_set_role_admin(&admin_a, &role, &victim);
        assert_eq!(probe, Err(Ok(AccessError::Blacklisted)));
    }

    #[test]
    fn test_transfer_super_admin_rejects_blacklisted_new_admin_directly() {
        let (env, admin, client) = setup();
        let blacklisted = Address::generate(&env);

        client.blacklist(&admin, &blacklisted);
        assert!(client.is_blacklisted(&blacklisted));

        let result = client.try_transfer_super_admin(&admin, &blacklisted);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));
        assert_eq!(client.super_admin(), admin);
    }

    // ── Issue #820: expire_role bookkeeping parity with revoke_role ──────────

    #[test]
    fn test_expire_role_clears_member_count_and_address_roles() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(9999));
        assert_eq!(client.get_role_member_count(&role), 1);
        assert!(client.get_roles_for_address(&user).contains(&role));
        assert!(client.get_role_members(&role).contains(&user));

        client.expire_role(&admin, &role, &user);

        assert_eq!(client.get_role_member_count(&role), 0);
        assert!(!client.get_roles_for_address(&user).contains(&role));
        assert!(!client.get_role_members(&role).contains(&user));
    }

    #[test]
    fn test_set_role_parent_rejects_transitive_cycle() {
        let (env, admin, client) = setup();
        let role_a = String::from_str(&env, "role-a");
        let role_b = String::from_str(&env, "role-b");
        let role_c = String::from_str(&env, "role-c");

        client.set_role_parent(&admin, &role_a, &role_b);
        client.set_role_parent(&admin, &role_b, &role_c);

        let result = client.try_set_role_parent(&admin, &role_c, &role_a);

        assert_eq!(result, Err(Ok(AccessError::HierarchyCycle)));
        assert_eq!(client.get_role_parent(&role_c), None);
    }

    // ensure_no_role_parent_cycle starts at depth=1 for the new edge itself and
    // checks `depth >= MAX_HIERARCHY_DEPTH` before following each subsequent
    // parent.  With MAX_HIERARCHY_DEPTH = 16 a chain of 15 existing edges
    // (role-0 -> role-1 -> ... -> role-14, roles 0..=14) is fully accepted.
    // Attempting to add role-15 -> role-0 as the 16th edge makes the walk
    // reach depth 16 (== MAX_HIERARCHY_DEPTH) before it can confirm the chain
    // is acyclic, so HierarchyTooDeep is returned.
    #[test]
    fn test_set_role_parent_rejects_chain_deeper_than_max_hierarchy_depth() {
        let (env, admin, client) = setup();

        // role-0 .. role-15  (16 role strings)
        let mut roles = std::vec::Vec::new();
        for i in 0u32..16 {
            roles.push(String::from_str(&env, &std::format!("role-{}", i)));
        }

        // Build role-0 -> role-1 -> ... -> role-15  (15 edges, all accepted).
        for i in 0usize..15 {
            client.set_role_parent(&admin, &roles[i], &roles[i + 1]);
        }

        // A role outside the existing chain, made a child of role-0, must walk
        // the full 16-node chain (role-0..role-15) before it could find a free
        // slot — hitting depth == MAX_HIERARCHY_DEPTH inside
        // ensure_no_role_parent_cycle without ever revisiting `outsider`
        // itself, so this is genuinely "too deep", not a cycle.
        let outsider = String::from_str(&env, "role-outsider");
        let result = client.try_set_role_parent(&admin, &outsider, &roles[0]);
        assert_eq!(result, Err(Ok(AccessError::HierarchyTooDeep)));
    }

    #[test]
    fn test_get_role_parent_returns_none_when_not_set() {
        // Mirrors test_get_role_admin_returns_none_when_not_set for get_role_parent.
        // A role that has never been passed to set_role_parent must report no parent.
        let (env, _admin, client) = setup();
        let role = String::from_str(&env, "orphan-role");

        assert_eq!(client.get_role_parent(&role), None);
    }

    // ── Issue #1456: set_role_parent self-cycle, auth gate, and event ────────

    #[test]
    fn test_set_role_parent_rejects_self_parent() {
        let (env, admin, client) = setup();
        let viewer = String::from_str(&env, "viewer");

        let result = client.try_set_role_parent(&admin, &viewer, &viewer);
        assert_eq!(result, Err(Ok(AccessError::HierarchyCycle)));
        assert_eq!(client.get_role_parent(&viewer), None);
    }

    #[test]
    fn test_set_role_parent_rejects_non_admin_caller() {
        let (env, _admin, client) = setup();
        let viewer = String::from_str(&env, "viewer");
        let editor = String::from_str(&env, "editor");
        let stranger = Address::generate(&env);

        let result = client.try_set_role_parent(&stranger, &viewer, &editor);
        assert_eq!(result, Err(Ok(AccessError::Unauthorized)));
        assert_eq!(client.get_role_parent(&viewer), None);
    }

    #[test]
    fn test_set_role_parent_emits_event() {
        let (env, admin, client) = setup();
        let viewer = String::from_str(&env, "viewer");
        let editor = String::from_str(&env, "editor");

        client.set_role_parent(&admin, &viewer, &editor);

        let events = env.events().all();
        let last = events.last().unwrap();
        let topic: Symbol = last.1.get(0).unwrap().into_val(&env);
        assert_eq!(topic, Symbol::new(&env, "role_parent_set"));
        let (emitted_role, emitted_parent): (String, String) = last.2.into_val(&env);
        assert_eq!(emitted_role, viewer);
        assert_eq!(emitted_parent, editor);
    }

    #[test]
    fn test_is_blacklisted_reflects_blacklist_state() {
        // Directly exercises is_blacklisted: false → true after blacklist() → false after unblacklist().
        let (env, admin, client) = setup();
        let addr = Address::generate(&env);

        // Fresh address is not blacklisted
        assert!(!client.is_blacklisted(&addr));

        // After blacklisting it becomes true
        client.blacklist(&admin, &addr);
        assert!(client.is_blacklisted(&addr));

        // After un-blacklisting it goes back to false
        client.unblacklist(&admin, &addr);
        assert!(!client.is_blacklisted(&addr));
    }

    // ── Issue #1453: RoleMemberCount adjustments on blacklist/unblacklist ────

    #[test]
    fn test_blacklist_unblacklist_adjusts_role_member_count_idempotently() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &None);
        assert_eq!(client.get_role_member_count(&role), 1);

        // First blacklist decrements the count.
        client.blacklist(&admin, &user);
        assert_eq!(client.get_role_member_count(&role), 0);

        // Second blacklist is a no-op — must not decrement again.
        client.blacklist(&admin, &user);
        assert_eq!(client.get_role_member_count(&role), 0);

        // First unblacklist re-increments the count.
        client.unblacklist(&admin, &user);
        assert_eq!(client.get_role_member_count(&role), 1);

        // Second unblacklist is a no-op — must not increment again.
        client.unblacklist(&admin, &user);
        assert_eq!(client.get_role_member_count(&role), 1);
    }

    #[test]
    fn test_unblacklist_does_not_recount_expired_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let user = Address::generate(&env);

        client.grant_role(&admin, &user, &role, &Some(10));
        assert_eq!(client.get_role_member_count(&role), 1);

        client.blacklist(&admin, &user);
        assert_eq!(client.get_role_member_count(&role), 0);

        // Advance past the grant's expiry while the address is blacklisted.
        env.ledger().set_timestamp(env.ledger().timestamp() + 20);

        // Unblacklisting must not re-count the now-expired grant.
        client.unblacklist(&admin, &user);
        assert_eq!(client.get_role_member_count(&role), 0);
        assert!(!client.has_role(&user, &role));
    }

    // ── Issue #1516: blacklist(admin, admin) must return CannotBlacklistAdmin ─

    #[test]
    fn test_blacklist_super_admin_returns_cannot_blacklist_admin() {
        // Caller is the super-admin; attempting to blacklist themselves must
        // fail with CannotBlacklistAdmin.  require_super_admin() already proves
        // caller == super_admin before this check runs, so only one storage
        // read of DataKey::SuperAdmin occurs per blacklist() invocation.
        let (env, admin, client) = setup();
        let result = client.try_blacklist(&admin, &admin);
        assert_eq!(result, Err(Ok(AccessError::CannotBlacklistAdmin)));
    }

    // ── Issue #1051: transfer_role_membership coverage ──────────────────────

    #[test]
    fn test_transfer_role_membership_moves_active_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(100));

        client.transfer_role_membership(&admin, &role, &from, &to);

        assert!(!client.has_role(&from, &role));
        assert!(client.has_role(&to, &role));
        assert_eq!(client.get_role_member_count(&role), 1);

        // Members list / address-roles bookkeeping should reflect the move.
        let members = client.get_role_members(&role);
        assert!(members.iter().any(|a| a == to));
        assert!(!members.iter().any(|a| a == from));
        assert!(client.get_roles_for_address(&to).iter().any(|r| r == role));
        assert!(!client
            .get_roles_for_address(&from)
            .iter()
            .any(|r| r == role));
    }

    #[test]
    fn test_transfer_role_membership_preserves_expiry() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(500));
        let expiry = client.get_role_expiry(&role, &from).unwrap();

        client.transfer_role_membership(&admin, &role, &from, &to);

        assert_eq!(client.get_role_expiry(&role, &to), Some(expiry));
    }

    #[test]
    fn test_transfer_role_membership_preserves_permanent_grant() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &None);
        assert_eq!(client.get_role_expiry(&role, &from), Some(u64::MAX));

        client.transfer_role_membership(&admin, &role, &from, &to);

        assert!(!client.has_role(&from, &role));
        assert!(client.has_role(&to, &role));
        assert_eq!(client.get_role_expiry(&role, &to), Some(u64::MAX));
    }

    #[test]
    fn test_transfer_role_membership_rejects_inactive_source() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);

        // `from` never had the role granted at all.
        let result = client.try_transfer_role_membership(&admin, &role, &from, &to);
        assert_eq!(result, Err(Ok(AccessError::RoleNotFound)));
    }

    #[test]
    fn test_transfer_role_membership_rejects_expired_source() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(10));

        env.ledger().set_timestamp(env.ledger().timestamp() + 20);

        let result = client.try_transfer_role_membership(&admin, &role, &from, &to);
        assert_eq!(result, Err(Ok(AccessError::RoleNotFound)));
    }

    #[test]
    fn test_transfer_role_membership_rejects_destination_with_existing_role() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(100));
        client.grant_role(&admin, &to, &role, &Some(100));

        let result = client.try_transfer_role_membership(&admin, &role, &from, &to);
        assert_eq!(result, Err(Ok(AccessError::DestinationAlreadyHasRole)));

        // State must be untouched by the rejected transfer.
        assert!(client.has_role(&from, &role));
        assert!(client.has_role(&to, &role));
        assert_eq!(client.get_role_member_count(&role), 2);
    }

    #[test]
    fn test_transfer_role_membership_self_transfer_is_noop() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(100));
        let expiry_before = client.get_role_expiry(&role, &from);
        let count_before = client.get_role_member_count(&role);

        client.transfer_role_membership(&admin, &role, &from, &from);

        assert!(client.has_role(&from, &role));
        assert_eq!(client.get_role_expiry(&role, &from), expiry_before);
        assert_eq!(client.get_role_member_count(&role), count_before);
    }

    #[test]
    fn test_transfer_role_membership_rejects_blacklisted_destination() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(100));
        client.blacklist(&admin, &to);

        let result = client.try_transfer_role_membership(&admin, &role, &from, &to);
        assert_eq!(result, Err(Ok(AccessError::Blacklisted)));
    }

    #[test]
    fn test_transfer_role_membership_rejects_unauthorized_caller() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        let stranger = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(100));

        let result = client.try_transfer_role_membership(&stranger, &role, &from, &to);
        assert_eq!(result, Err(Ok(AccessError::Unauthorized)));

        // State must be untouched.
        assert!(client.has_role(&from, &role));
        assert!(!client.has_role(&to, &role));
    }

    // ── Issue #1457: transfer_role_membership events ─────────────────────────

    #[test]
    fn test_transfer_role_membership_emits_granted_and_revoked_events() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        let to = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(500));
        let expiry = client.get_role_expiry(&role, &from).unwrap();

        client.transfer_role_membership(&admin, &role, &from, &to);

        let events = env.events().all();
        let granted = events.get(events.len() - 2).unwrap();
        let granted_topic: Symbol = granted.1.get(0).unwrap().into_val(&env);
        assert_eq!(granted_topic, Symbol::new(&env, "role_granted"));
        let (granted_to, granted_role, granted_expiry): (Address, String, u64) =
            granted.2.into_val(&env);
        assert_eq!(granted_to, to);
        assert_eq!(granted_role, role);
        assert_eq!(granted_expiry, expiry);

        let revoked = events.last().unwrap();
        let revoked_topic: Symbol = revoked.1.get(0).unwrap().into_val(&env);
        assert_eq!(revoked_topic, Symbol::new(&env, "role_revoked"));
        let (revoked_role, revoked_from): (String, Address) = revoked.2.into_val(&env);
        assert_eq!(revoked_role, role);
        assert_eq!(revoked_from, from);
    }

    #[test]
    fn test_transfer_role_membership_self_transfer_emits_no_event() {
        let (env, admin, client) = setup();
        let role = String::from_str(&env, "operator");
        let from = Address::generate(&env);
        client.grant_role(&admin, &from, &role, &Some(100));

        let events_before = env.events().all().len();
        client.transfer_role_membership(&admin, &role, &from, &from);
        let events_after = env.events().all().len();

        assert_eq!(events_before, events_after);
    }
}
