//! # Unit tests for nested route groups (issue #1738)
//!
//! These tests exercise `groups.rs` logic directly (without deploying the full
//! contract) by calling the module-level helper functions inside a Soroban
//! test environment.
//!
//! Run with:
//! ```
//! cargo test --package router-core -- groups_tests
//! ```

#![cfg(test)]

use soroban_sdk::{
    testutils::Address as _,
    vec, Address, Env, String,
};

use crate::groups::{
    add_route_to_group, ancestor_depth, create_group, delete_group,
    get_child_groups, get_group_members, get_group_members_recursive,
    get_root_groups, get_route_groups, is_valid_group_name, remove_route_from_group,
    set_group_parent, prune_group_members, GroupDataKey, GroupError, RouteGroup,
    MAX_GROUP_DEPTH, MAX_GROUP_MEMBERS,
};
use crate::DataKey;

// ── Helpers ───────────────────────────────────────────────────────────────────

fn s(env: &Env, v: &str) -> String {
    String::from_str(env, v)
}

/// Register a stub route in storage so membership guards pass.
fn register_stub_route(env: &Env, name: &String) {
    // We only need the key to exist; value is irrelevant for membership checks.
    env.storage()
        .instance()
        .set(&DataKey::Route(name.clone()), &true);
}

// ── Name validation ───────────────────────────────────────────────────────────

#[test]
fn valid_group_names_are_accepted() {
    let env = Env::default();
    assert!(is_valid_group_name(&s(&env, "defi")));
    assert!(is_valid_group_name(&s(&env, "defi/dex")));
    assert!(is_valid_group_name(&s(&env, "defi/dex-spot")));
    assert!(is_valid_group_name(&s(&env, "A1")));
}

#[test]
fn invalid_group_names_are_rejected() {
    let env = Env::default();
    assert!(!is_valid_group_name(&s(&env, ""))); // empty
    assert!(!is_valid_group_name(&s(&env, "has space")));
    assert!(!is_valid_group_name(&s(&env, "has_underscore")));
    assert!(!is_valid_group_name(&s(&env, "has.dot")));
    // 65-byte name (over MAX_GROUP_NAME_LEN=64)
    let long: std::string::String = "a".repeat(65);
    assert!(!is_valid_group_name(&String::from_str(&env, &long)));
}

// ── create_group ──────────────────────────────────────────────────────────────

#[test]
fn create_root_group_succeeds() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        let group = crate::groups::load_group(&env, &s(&env, "defi")).unwrap();
        assert_eq!(group.name, s(&env, "defi"));
        assert_eq!(group.parent, None);
        assert_eq!(group.members.len(), 0);
    });
}

#[test]
fn create_child_group_links_parent() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        create_group(&env, s(&env, "dex"), Some(s(&env, "defi"))).unwrap();
        let child = crate::groups::load_group(&env, &s(&env, "dex")).unwrap();
        assert_eq!(child.parent, Some(s(&env, "defi")));
    });
}

#[test]
fn create_group_duplicate_name_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        assert_eq!(
            create_group(&env, s(&env, "defi"), None),
            Err(GroupError::GroupAlreadyExists)
        );
    });
}

#[test]
fn create_group_missing_parent_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        assert_eq!(
            create_group(&env, s(&env, "dex"), Some(s(&env, "nonexistent"))),
            Err(GroupError::GroupNotFound)
        );
    });
}

#[test]
fn create_group_invalid_name_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        assert_eq!(
            create_group(&env, s(&env, "bad name"), None),
            Err(GroupError::InvalidGroupName)
        );
    });
}

// ── delete_group ──────────────────────────────────────────────────────────────

#[test]
fn delete_group_removes_from_names_list() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        create_group(&env, s(&env, "dex"), Some(s(&env, "defi"))).unwrap();
        delete_group(&env, s(&env, "defi")).unwrap();
        assert!(crate::groups::load_group(&env, &s(&env, "defi")).is_none());
        // child still exists but is now orphaned
        let child = crate::groups::load_group(&env, &s(&env, "dex")).unwrap();
        assert_eq!(child.parent, Some(s(&env, "defi")));
    });
}

#[test]
fn delete_nonexistent_group_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        assert_eq!(
            delete_group(&env, s(&env, "ghost")),
            Err(GroupError::GroupNotFound)
        );
    });
}

// ── add_route_to_group ────────────────────────────────────────────────────────

#[test]
fn add_route_to_group_succeeds_and_builds_reverse_index() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        register_stub_route(&env, &s(&env, "oracle"));
        add_route_to_group(&env, s(&env, "defi"), s(&env, "oracle")).unwrap();

        let members = get_group_members(&env, s(&env, "defi")).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members.get(0).unwrap(), s(&env, "oracle"));

        let groups = get_route_groups(&env, s(&env, "oracle"));
        assert!(groups.contains(&s(&env, "defi")));
    });
}

#[test]
fn add_route_duplicate_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        register_stub_route(&env, &s(&env, "oracle"));
        add_route_to_group(&env, s(&env, "defi"), s(&env, "oracle")).unwrap();
        assert_eq!(
            add_route_to_group(&env, s(&env, "defi"), s(&env, "oracle")),
            Err(GroupError::RouteAlreadyInGroup)
        );
    });
}

#[test]
fn add_route_to_nonexistent_group_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        register_stub_route(&env, &s(&env, "oracle"));
        assert_eq!(
            add_route_to_group(&env, s(&env, "ghost"), s(&env, "oracle")),
            Err(GroupError::GroupNotFound)
        );
    });
}

// ── remove_route_from_group ───────────────────────────────────────────────────

#[test]
fn remove_route_from_group_clears_membership() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        register_stub_route(&env, &s(&env, "oracle"));
        add_route_to_group(&env, s(&env, "defi"), s(&env, "oracle")).unwrap();
        remove_route_from_group(&env, s(&env, "defi"), s(&env, "oracle")).unwrap();

        let members = get_group_members(&env, s(&env, "defi")).unwrap();
        assert_eq!(members.len(), 0);

        let groups = get_route_groups(&env, s(&env, "oracle"));
        assert!(!groups.contains(&s(&env, "defi")));
    });
}

#[test]
fn remove_route_not_in_group_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        assert_eq!(
            remove_route_from_group(&env, s(&env, "defi"), s(&env, "ghost")),
            Err(GroupError::RouteNotInGroup)
        );
    });
}

// ── Nesting depth & cycle detection ──────────────────────────────────────────

#[test]
fn max_depth_is_enforced_on_create() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        // Build a chain exactly MAX_GROUP_DEPTH levels deep (root = level 0).
        let root = s(&env, "g0");
        create_group(&env, root.clone(), None).unwrap();
        let mut prev = root;
        for i in 1..=MAX_GROUP_DEPTH {
            let name = String::from_str(&env, &alloc::format!("g{}", i));
            create_group(&env, name.clone(), Some(prev)).unwrap();
            prev = name;
        }
        // One more level must be rejected.
        let overflow = String::from_str(&env, &alloc::format!("g{}", MAX_GROUP_DEPTH + 1));
        assert_eq!(
            create_group(&env, overflow, Some(prev)),
            Err(GroupError::GroupDepthExceeded)
        );
    });
}

#[test]
fn set_group_parent_detects_cycle() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        // A -> B -> C; trying to make A's parent = C would create A -> B -> C -> A
        create_group(&env, s(&env, "A"), None).unwrap();
        create_group(&env, s(&env, "B"), Some(s(&env, "A"))).unwrap();
        create_group(&env, s(&env, "C"), Some(s(&env, "B"))).unwrap();

        assert_eq!(
            set_group_parent(&env, s(&env, "A"), Some(s(&env, "C"))),
            Err(GroupError::GroupCycleDetected)
        );
    });
}

#[test]
fn set_group_parent_self_cycle_is_rejected() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "A"), None).unwrap();
        assert_eq!(
            set_group_parent(&env, s(&env, "A"), Some(s(&env, "A"))),
            Err(GroupError::GroupCycleDetected)
        );
    });
}

#[test]
fn set_group_parent_to_none_makes_root() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "parent"), None).unwrap();
        create_group(&env, s(&env, "child"), Some(s(&env, "parent"))).unwrap();
        set_group_parent(&env, s(&env, "child"), None).unwrap();
        let g = crate::groups::load_group(&env, &s(&env, "child")).unwrap();
        assert_eq!(g.parent, None);
    });
}

// ── Recursive member retrieval ────────────────────────────────────────────────

#[test]
fn recursive_members_spans_entire_subtree() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        //  defi
        //  ├── dex  (members: oracle, swap)
        //  └── lending (members: lend)
        create_group(&env, s(&env, "defi"), None).unwrap();
        create_group(&env, s(&env, "dex"), Some(s(&env, "defi"))).unwrap();
        create_group(&env, s(&env, "lending"), Some(s(&env, "defi"))).unwrap();

        for r in &["oracle", "swap", "lend"] {
            register_stub_route(&env, &s(&env, r));
        }
        add_route_to_group(&env, s(&env, "dex"), s(&env, "oracle")).unwrap();
        add_route_to_group(&env, s(&env, "dex"), s(&env, "swap")).unwrap();
        add_route_to_group(&env, s(&env, "lending"), s(&env, "lend")).unwrap();

        let all = get_group_members_recursive(&env, s(&env, "defi")).unwrap();
        // Order is non-deterministic (DFS stack), so check by contains.
        assert_eq!(all.len(), 3);
        assert!(all.contains(&s(&env, "oracle")));
        assert!(all.contains(&s(&env, "swap")));
        assert!(all.contains(&s(&env, "lend")));
    });
}

#[test]
fn recursive_members_on_leaf_returns_own_members_only() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "leaf"), None).unwrap();
        register_stub_route(&env, &s(&env, "oracle"));
        add_route_to_group(&env, s(&env, "leaf"), s(&env, "oracle")).unwrap();

        let all = get_group_members_recursive(&env, s(&env, "leaf")).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all.get(0).unwrap(), s(&env, "oracle"));
    });
}

#[test]
fn get_group_members_recursive_missing_group_errors() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        assert_eq!(
            get_group_members_recursive(&env, s(&env, "ghost")),
            Err(GroupError::GroupNotFound)
        );
    });
}

// ── get_child_groups & get_root_groups ────────────────────────────────────────

#[test]
fn get_child_groups_returns_direct_children_only() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "root"), None).unwrap();
        create_group(&env, s(&env, "child1"), Some(s(&env, "root"))).unwrap();
        create_group(&env, s(&env, "child2"), Some(s(&env, "root"))).unwrap();
        create_group(&env, s(&env, "grandchild"), Some(s(&env, "child1"))).unwrap();

        let children = get_child_groups(&env, s(&env, "root")).unwrap();
        assert_eq!(children.len(), 2);
        assert!(children.contains(&s(&env, "child1")));
        assert!(children.contains(&s(&env, "child2")));
        assert!(!children.contains(&s(&env, "grandchild")));
    });
}

#[test]
fn get_root_groups_returns_only_parentless_groups() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "rootA"), None).unwrap();
        create_group(&env, s(&env, "rootB"), None).unwrap();
        create_group(&env, s(&env, "child"), Some(s(&env, "rootA"))).unwrap();

        let roots = get_root_groups(&env);
        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&s(&env, "rootA")));
        assert!(roots.contains(&s(&env, "rootB")));
        assert!(!roots.contains(&s(&env, "child")));
    });
}

// ── prune_group_members ───────────────────────────────────────────────────────

#[test]
fn prune_removes_stale_route_references() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        // Register two routes, add both to the group, then delete one.
        register_stub_route(&env, &s(&env, "alive"));
        register_stub_route(&env, &s(&env, "dead"));
        add_route_to_group(&env, s(&env, "defi"), s(&env, "alive")).unwrap();
        add_route_to_group(&env, s(&env, "defi"), s(&env, "dead")).unwrap();

        // Simulate deletion of "dead" by removing its DataKey::Route entry.
        env.storage()
            .instance()
            .remove(&DataKey::Route(s(&env, "dead")));

        let pruned = prune_group_members(&env, s(&env, "defi"), |r| {
            env.storage().instance().has(&DataKey::Route(r.clone()))
        }).unwrap();
        assert_eq!(pruned, 1);

        let members = get_group_members(&env, s(&env, "defi")).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members.get(0).unwrap(), s(&env, "alive"));
    });
}

#[test]
fn prune_returns_zero_when_nothing_stale() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "g"), None).unwrap();
        register_stub_route(&env, &s(&env, "r"));
        add_route_to_group(&env, s(&env, "g"), s(&env, "r")).unwrap();

        let pruned = prune_group_members(&env, s(&env, "g"), |r| {
            env.storage().instance().has(&DataKey::Route(r.clone()))
        }).unwrap();
        assert_eq!(pruned, 0);
    });
}

// ── route can be in multiple groups ──────────────────────────────────────────

#[test]
fn route_can_belong_to_multiple_groups() {
    let env = Env::default();
    let id = env.register_contract(None, crate::RouterCore);
    env.as_contract(&id, || {
        create_group(&env, s(&env, "defi"), None).unwrap();
        create_group(&env, s(&env, "stable"), None).unwrap();
        register_stub_route(&env, &s(&env, "oracle"));

        add_route_to_group(&env, s(&env, "defi"), s(&env, "oracle")).unwrap();
        add_route_to_group(&env, s(&env, "stable"), s(&env, "oracle")).unwrap();

        let groups = get_route_groups(&env, s(&env, "oracle"));
        assert_eq!(groups.len(), 2);
        assert!(groups.contains(&s(&env, "defi")));
        assert!(groups.contains(&s(&env, "stable")));
    });
}
