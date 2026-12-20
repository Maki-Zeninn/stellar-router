//! # Nested Route Groups
//!
//! Issue #1738 — Add nested route groups support.
//!
//! A *route group* is a named namespace that can:
//! - hold a set of route names (members)
//! - optionally have a parent group, forming an arbitrary-depth tree
//! - be queried for its own members or all members down the subtree
//!
//! ## Storage layout
//!
//! | Key                              | Value              | Description                          |
//! |----------------------------------|--------------------|--------------------------------------|
//! | `DataKey::Group(name)`           | `RouteGroup`       | Group metadata + direct member list  |
//! | `DataKey::GroupNames`            | `Vec<String>`      | All registered group names           |
//! | `DataKey::RouteGroupMembership(route)` | `Vec<String>` | Groups a route belongs to (reverse index) |
//!
//! ## Nesting rules
//! - A group may have at most one parent (single-parent tree).
//! - Circular parent chains are rejected: the validator walks up the ancestor
//!   chain and returns `RouterError::GroupCycleDetected` if the new parent is
//!   already an ancestor of `name` or equals `name`.
//! - Maximum nesting depth is [`MAX_GROUP_DEPTH`] levels.
//!
//! ## Events
//! All events use the constants defined in `router-common`:
//! - `group_created`               — (group_name, parent?)
//! - `group_deleted`               — (group_name)
//! - `route_added_to_group`        — (group_name, route_name)
//! - `route_removed_from_group`    — (group_name, route_name)
//! - `group_parent_changed`        — (group_name, old_parent?, new_parent?)

use soroban_sdk::{contracttype, Env, String, Symbol, Vec};

// ── Constants ─────────────────────────────────────────────────────────────────

/// Maximum number of routes allowed in a single group.
pub const MAX_GROUP_MEMBERS: u32 = 200;

/// Maximum nesting depth for parent chains. Prevents excessively deep trees
/// and bounds the cost of ancestor-cycle checks.
pub const MAX_GROUP_DEPTH: u32 = 8;

/// Maximum byte length of a group name.
pub const MAX_GROUP_NAME_LEN: u32 = 64;

// ── Types ─────────────────────────────────────────────────────────────────────

/// A named route group, optionally nested under a parent group.
///
/// Stored under `DataKey::Group(name)`.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct RouteGroup {
    /// The name of this group (duplicated here for convenience).
    pub name: String,
    /// Direct member route names. Routes must already be registered in the
    /// router when they are added, but removing a route from the router does
    /// not automatically remove it from groups — use `prune_group_members`
    /// for cleanup after bulk route removals.
    pub members: Vec<String>,
    /// Optional parent group name. `None` means this is a root group.
    pub parent: Option<String>,
}

// ── DataKey additions ─────────────────────────────────────────────────────────
//
// In the real PR these variants are added to the existing `DataKey` enum in
// lib.rs. They are repeated here as a standalone enum so this module compiles
// independently and the PR diff is self-contained.

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub enum GroupDataKey {
    /// `name` → `RouteGroup`
    Group(String),
    /// `Vec<String>` of all group names (for enumeration)
    GroupNames,
    /// `route_name` → `Vec<String>` of group names (reverse membership index)
    RouteGroupMembership(String),
}

// ── Error additions ───────────────────────────────────────────────────────────
//
// In the real PR these variants are appended to `RouterError`. They are defined
// here as a standalone enum so this module stands alone for review.

#[soroban_sdk::contracterror]
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum GroupError {
    /// A group with this name does not exist.
    GroupNotFound = 100,
    /// A group with this name already exists.
    GroupAlreadyExists = 101,
    /// The route is already a member of this group.
    RouteAlreadyInGroup = 102,
    /// The route is not a member of this group.
    RouteNotInGroup = 103,
    /// Adding the specified parent would create a cycle in the group tree.
    GroupCycleDetected = 104,
    /// The parent chain already reaches `MAX_GROUP_DEPTH`.
    GroupDepthExceeded = 105,
    /// The group member list has reached `MAX_GROUP_MEMBERS`.
    GroupMemberLimitReached = 106,
    /// The group name is empty, too long, or contains invalid characters.
    InvalidGroupName = 107,
}

// ── Name validation ───────────────────────────────────────────────────────────

/// Returns `true` when `name` is a valid group name.
///
/// Rules (identical to route-name rules):
/// - 1 – [`MAX_GROUP_NAME_LEN`] bytes
/// - every byte in `[A-Za-z0-9/-]`
pub fn is_valid_group_name(name: &String) -> bool {
    let bytes = name.len();
    if bytes == 0 || bytes > MAX_GROUP_NAME_LEN {
        return false;
    }
    // Soroban String iteration gives u32 code-points; we check ASCII ranges.
    for ch in name.chars() {
        let c = ch as u8;
        let ok = c.is_ascii_alphanumeric() || c == b'-' || c == b'/';
        if !ok {
            return false;
        }
    }
    true
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Load all registered group names.
pub(crate) fn get_group_names(env: &Env) -> Vec<String> {
    env.storage()
        .instance()
        .get(&GroupDataKey::GroupNames)
        .unwrap_or(Vec::new(env))
}

/// Load a group, returning `None` when absent.
pub(crate) fn load_group(env: &Env, name: &String) -> Option<RouteGroup> {
    env.storage()
        .instance()
        .get(&GroupDataKey::Group(name.clone()))
}

/// Save a group back to storage.
fn save_group(env: &Env, group: &RouteGroup) {
    env.storage()
        .instance()
        .set(&GroupDataKey::Group(group.name.clone()), group);
}

/// Return the depth of the ancestor chain for `name` (0 = root, no parent).
///
/// Also detects cycles: if walking up the chain ever revisits a name already
/// seen, `Err(GroupError::GroupCycleDetected)` is returned.
fn ancestor_depth(env: &Env, name: &String) -> Result<u32, GroupError> {
    let mut current = name.clone();
    let mut depth: u32 = 0;
    // Visited list keeps cycle detection O(depth), not O(n²).
    // We allocate on the Soroban Vec so there is no std alloc dependency.
    let mut visited: Vec<String> = Vec::new(env);

    loop {
        if visited.contains(&current) {
            return Err(GroupError::GroupCycleDetected);
        }
        visited.push_back(current.clone());

        let group = match load_group(env, &current) {
            Some(g) => g,
            None => break, // reached a root or missing parent — stop
        };
        match group.parent {
            None => break,
            Some(parent_name) => {
                depth += 1;
                if depth > MAX_GROUP_DEPTH {
                    return Err(GroupError::GroupDepthExceeded);
                }
                current = parent_name;
            }
        }
    }
    Ok(depth)
}

/// Walk from `child_candidate` up its ancestor chain.
/// Returns `true` if `ancestor_candidate` appears in that chain (including the
/// node itself). Used to prevent cycles when reparenting.
fn is_ancestor_of(env: &Env, child_candidate: &String, ancestor_candidate: &String) -> bool {
    let mut current = child_candidate.clone();
    let mut steps: u32 = 0;

    loop {
        if &current == ancestor_candidate {
            return true;
        }
        steps += 1;
        if steps > MAX_GROUP_DEPTH + 2 {
            // Abort early to bound cost — treat as "yes ancestor" (safe fail).
            return true;
        }
        match load_group(env, &current).and_then(|g| g.parent) {
            Some(p) => current = p,
            None => return false,
        }
    }
}

// ── Core group operations ─────────────────────────────────────────────────────

/// Create a new, empty route group.
///
/// # Arguments
/// * `env`    – Soroban environment
/// * `name`   – unique group name (`[A-Za-z0-9/-]`, 1–64 bytes)
/// * `parent` – optional parent group (must already exist when `Some`)
///
/// # Errors
/// * [`GroupError::GroupAlreadyExists`]  – name already taken
/// * [`GroupError::InvalidGroupName`]    – name fails validation
/// * [`GroupError::GroupNotFound`]       – parent does not exist
/// * [`GroupError::GroupDepthExceeded`]  – parent chain is already at max depth
/// * [`GroupError::GroupCycleDetected`]  – (defensive) would create a cycle
pub fn create_group(
    env: &Env,
    name: String,
    parent: Option<String>,
) -> Result<(), GroupError> {
    if !is_valid_group_name(&name) {
        return Err(GroupError::InvalidGroupName);
    }
    if load_group(env, &name).is_some() {
        return Err(GroupError::GroupAlreadyExists);
    }

    // Validate parent exists and depth would not be exceeded.
    if let Some(ref p) = parent {
        if load_group(env, p).is_none() {
            return Err(GroupError::GroupNotFound);
        }
        // After creating this group it will be one level below `p`.
        let parent_depth = ancestor_depth(env, p)?;
        if parent_depth + 1 > MAX_GROUP_DEPTH {
            return Err(GroupError::GroupDepthExceeded);
        }
    }

    let group = RouteGroup {
        name: name.clone(),
        members: Vec::new(env),
        parent: parent.clone(),
    };
    save_group(env, &group);

    let mut group_names = get_group_names(env);
    group_names.push_back(name.clone());
    env.storage()
        .instance()
        .set(&GroupDataKey::GroupNames, &group_names);

    env.events().publish(
        (Symbol::new(env, router_common::EVENT_GROUP_CREATED),),
        (name, parent),
    );
    Ok(())
}

/// Delete a group by name.
///
/// Does **not** delete child groups — their `parent` field will now point to a
/// non-existent group (orphaned). The caller should reparent or delete children
/// first. Routes that were members are not affected.
///
/// # Errors
/// * [`GroupError::GroupNotFound`] — group does not exist
pub fn delete_group(env: &Env, name: String) -> Result<(), GroupError> {
    if load_group(env, &name).is_none() {
        return Err(GroupError::GroupNotFound);
    }

    // Remove from GroupNames list.
    let mut group_names = get_group_names(env);
    let pos = group_names.first_index_of(&name);
    if let Some(idx) = pos {
        group_names.remove(idx);
        env.storage()
            .instance()
            .set(&GroupDataKey::GroupNames, &group_names);
    }

    // Remove storage entry.
    env.storage()
        .instance()
        .remove(&GroupDataKey::Group(name.clone()));

    env.events().publish(
        (Symbol::new(env, router_common::EVENT_GROUP_DELETED),),
        name,
    );
    Ok(())
}

/// Add a route to a group.
///
/// Does not verify that the route exists in the router — the caller (the
/// contract entry-point) is responsible for that guard.
///
/// # Errors
/// * [`GroupError::GroupNotFound`]          — group does not exist
/// * [`GroupError::RouteAlreadyInGroup`]    — route is already a member
/// * [`GroupError::GroupMemberLimitReached`]— group is full
pub fn add_route_to_group(
    env: &Env,
    group_name: String,
    route_name: String,
) -> Result<(), GroupError> {
    let mut group = load_group(env, &group_name).ok_or(GroupError::GroupNotFound)?;

    if group.members.contains(&route_name) {
        return Err(GroupError::RouteAlreadyInGroup);
    }
    if group.members.len() >= MAX_GROUP_MEMBERS {
        return Err(GroupError::GroupMemberLimitReached);
    }

    group.members.push_back(route_name.clone());
    save_group(env, &group);

    // Update reverse membership index.
    let mut memberships: Vec<String> = env
        .storage()
        .instance()
        .get(&GroupDataKey::RouteGroupMembership(route_name.clone()))
        .unwrap_or(Vec::new(env));
    if !memberships.contains(&group_name) {
        memberships.push_back(group_name.clone());
        env.storage().instance().set(
            &GroupDataKey::RouteGroupMembership(route_name.clone()),
            &memberships,
        );
    }

    env.events().publish(
        (Symbol::new(env, router_common::EVENT_ROUTE_ADDED_TO_GROUP),),
        (group_name, route_name),
    );
    Ok(())
}

/// Remove a route from a group.
///
/// # Errors
/// * [`GroupError::GroupNotFound`]  — group does not exist
/// * [`GroupError::RouteNotInGroup`]— route is not a member
pub fn remove_route_from_group(
    env: &Env,
    group_name: String,
    route_name: String,
) -> Result<(), GroupError> {
    let mut group = load_group(env, &group_name).ok_or(GroupError::GroupNotFound)?;

    let pos = group.members.first_index_of(&route_name);
    let idx = pos.ok_or(GroupError::RouteNotInGroup)?;
    group.members.remove(idx);
    save_group(env, &group);

    // Update reverse membership index.
    let mut memberships: Vec<String> = env
        .storage()
        .instance()
        .get(&GroupDataKey::RouteGroupMembership(route_name.clone()))
        .unwrap_or(Vec::new(env));
    if let Some(mi) = memberships.first_index_of(&group_name) {
        memberships.remove(mi);
        env.storage().instance().set(
            &GroupDataKey::RouteGroupMembership(route_name.clone()),
            &memberships,
        );
    }

    env.events().publish(
        (Symbol::new(env, router_common::EVENT_ROUTE_REMOVED_FROM_GROUP),),
        (group_name, route_name),
    );
    Ok(())
}

/// Change (or clear) the parent of an existing group.
///
/// # Arguments
/// * `name`       — group whose parent to change
/// * `new_parent` — `Some(parent_name)` to reparent, `None` to make a root
///
/// # Errors
/// * [`GroupError::GroupNotFound`]    — `name` or `new_parent` does not exist
/// * [`GroupError::GroupCycleDetected`] — `new_parent` is a descendant of `name`
/// * [`GroupError::GroupDepthExceeded`] — resulting depth would exceed `MAX_GROUP_DEPTH`
pub fn set_group_parent(
    env: &Env,
    name: String,
    new_parent: Option<String>,
) -> Result<(), GroupError> {
    let mut group = load_group(env, &name).ok_or(GroupError::GroupNotFound)?;

    if let Some(ref p) = new_parent {
        if load_group(env, p).is_none() {
            return Err(GroupError::GroupNotFound);
        }
        // Cycle check: `p` must not be `name` or any descendant of `name`.
        // Equivalently: `name` must not be an ancestor of `p` (or equal to `p`).
        if is_ancestor_of(env, p, &name) {
            return Err(GroupError::GroupCycleDetected);
        }
        // Depth check: how deep is `p`, plus one for `name` itself.
        let parent_depth = ancestor_depth(env, p)?;
        if parent_depth + 1 > MAX_GROUP_DEPTH {
            return Err(GroupError::GroupDepthExceeded);
        }
    }

    let old_parent = group.parent.clone();
    group.parent = new_parent.clone();
    save_group(env, &group);

    env.events().publish(
        (Symbol::new(env, router_common::EVENT_GROUP_PARENT_CHANGED),),
        (name, old_parent, new_parent),
    );
    Ok(())
}

// ── Query helpers ─────────────────────────────────────────────────────────────

/// Return the direct member routes of a group.
///
/// # Errors
/// * [`GroupError::GroupNotFound`] — group does not exist
pub fn get_group_members(env: &Env, group_name: String) -> Result<Vec<String>, GroupError> {
    let group = load_group(env, &group_name).ok_or(GroupError::GroupNotFound)?;
    Ok(group.members)
}

/// Return **all** route members in `group_name` **and all descendant groups**
/// (recursive subtree walk).
///
/// The returned list may contain duplicates if a route appears in multiple
/// groups within the same subtree — callers that need uniqueness should
/// de-duplicate client-side (or use a Set if one is available).
///
/// Cost: O(total nodes in subtree × average member count). The depth cap of
/// [`MAX_GROUP_DEPTH`] bounds the worst-case to a known constant.
///
/// # Errors
/// * [`GroupError::GroupNotFound`] — root group does not exist
pub fn get_group_members_recursive(
    env: &Env,
    group_name: String,
) -> Result<Vec<String>, GroupError> {
    if load_group(env, &group_name).is_none() {
        return Err(GroupError::GroupNotFound);
    }

    let mut result: Vec<String> = Vec::new(env);
    // Stack-based DFS using a Soroban Vec as the stack.
    let mut stack: Vec<String> = Vec::new(env);
    stack.push_back(group_name);

    while !stack.is_empty() {
        let current = stack.last().unwrap();
        stack.remove(stack.len() - 1);

        let group = match load_group(env, &current) {
            Some(g) => g,
            None => continue,
        };

        // Collect direct members.
        for m in group.members.iter() {
            result.push_back(m);
        }

        // Push child groups onto the stack.
        for child_name in get_group_names(env).iter() {
            if let Some(child) = load_group(env, &child_name) {
                if child.parent == Some(current.clone()) {
                    stack.push_back(child_name);
                }
            }
        }
    }

    Ok(result)
}

/// Return all groups a route directly belongs to.
pub fn get_route_groups(env: &Env, route_name: String) -> Vec<String> {
    env.storage()
        .instance()
        .get(&GroupDataKey::RouteGroupMembership(route_name))
        .unwrap_or(Vec::new(env))
}

/// Return all direct child group names of `group_name`.
///
/// # Errors
/// * [`GroupError::GroupNotFound`] — group does not exist
pub fn get_child_groups(env: &Env, group_name: String) -> Result<Vec<String>, GroupError> {
    if load_group(env, &group_name).is_none() {
        return Err(GroupError::GroupNotFound);
    }
    let mut children: Vec<String> = Vec::new(env);
    for name in get_group_names(env).iter() {
        if let Some(group) = load_group(env, &name) {
            if group.parent == Some(group_name.clone()) {
                children.push_back(name);
            }
        }
    }
    Ok(children)
}

/// Return all root groups (groups with no parent).
pub fn get_root_groups(env: &Env) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new(env);
    for name in get_group_names(env).iter() {
        if let Some(group) = load_group(env, &name) {
            if group.parent.is_none() {
                roots.push_back(name);
            }
        }
    }
    roots
}

/// Clean up stale route memberships in a group.
///
/// Scans `group_name`'s member list and removes any entry whose route key is
/// absent from storage (i.e. routes that were deleted without calling
/// `remove_route_from_group` first). Returns the number of members pruned.
///
/// # Errors
/// * [`GroupError::GroupNotFound`] — group does not exist
pub fn prune_group_members<F>(
    env: &Env,
    group_name: String,
    route_exists: F,
) -> Result<u32, GroupError>
where
    F: Fn(&String) -> bool,
{
    let mut group = load_group(env, &group_name).ok_or(GroupError::GroupNotFound)?;
    let original_len = group.members.len();
    let mut kept: Vec<String> = Vec::new(env);

    for member in group.members.iter() {
        if route_exists(&member) {
            kept.push_back(member);
        }
    }

    let pruned = original_len - kept.len();
    if pruned > 0 {
        group.members = kept;
        save_group(env, &group);
    }
    Ok(pruned)
}
