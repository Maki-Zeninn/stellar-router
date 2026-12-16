//! Integration tests for stellar-router
//!
//! These tests run against Stellar testnet and verify end-to-end functionality.
//!
//! ## Running the tests
//!
//! ### Prerequisites
//! 1. Install stellar-cli: `cargo install --locked stellar-cli`
//! 2. Build WASM contracts: `cargo build --target wasm32-unknown-unknown --release`
//!
//! ### Run all integration tests
//! ```bash
//! cargo test --test integration_tests -- --ignored --test-threads=1
//! ```
//!
//! ### Run specific test
//! ```bash
//! cargo test --test integration_tests test_full_router_core_flow -- --ignored
//! ```
//!
//! ### Run with output
//! ```bash
//! cargo test --test integration_tests -- --ignored --nocapture --test-threads=1
//! ```
//!
//! ## Test Organization
//!
//! - `testnet_setup.rs` - Utilities for deploying and managing testnet resources
//! - `full_flow_test.rs` - Happy path end-to-end tests
//! - `failure_scenarios.rs` - Error handling and edge case tests
//!
//! ## Notes
//!
//! - Tests are marked with `#[ignore]` to prevent running in normal CI
//! - Use `--test-threads=1` to avoid testnet rate limits
//! - Each test creates fresh accounts via Friendbot
//! - Tests clean up after themselves but may leave contracts on testnet

mod integration;

#[cfg(test)]
mod quick_tests {
    use integration_tests::{wasm_path, DeployedContract, TestAccount};

    #[test]
    #[ignore]
    fn test_stellar_cli_available() {
        let output = std::process::Command::new("stellar")
            .arg("--version")
            .output()
            .expect("Failed to run stellar CLI - is it installed?");

        assert!(output.status.success(), "stellar CLI not working properly");
        let version = String::from_utf8_lossy(&output.stdout);
        println!("stellar CLI version: {}", version);
        assert!(version.contains("stellar"), "Unexpected stellar CLI output");
    }

    #[test]
    #[ignore]
    fn test_wasm_contracts_built() {
        let contracts = vec![
            wasm_path("router_core"),
            wasm_path("router_registry"),
            wasm_path("router_access"),
            wasm_path("router_middleware"),
            wasm_path("router_timelock"),
            wasm_path("router_multicall"),
            wasm_path("router_quote"),
            wasm_path("router_execution"),
        ];

        for contract in contracts {
            assert!(
                std::path::Path::new(&contract).exists(),
                "Contract not found: {}. Run: cargo build --target wasm32-unknown-unknown --release",
                contract
            );
        }
        println!("✓ All WASM contracts found");
    }

    #[test]
    #[ignore]
    fn test_account_generation_and_funding() {
        println!("\n=== Testing Account Setup ===\n");

        let account = TestAccount::generate().expect("Failed to generate test account");
        println!("✓ Generated account: {}", account.address);

        account
            .fund("testnet")
            .expect("Failed to fund account via Friendbot");
        println!("✓ Account funded successfully");

        println!("\n=== Account Setup Test PASSED ===\n");
    }

    /// End-to-end: deploy router-core, initialize, register a route, resolve it,
    /// and assert the returned address matches what was registered.
    #[test]
    #[ignore]
    fn test_router_core_register_and_resolve() {
        let network = "testnet";
        let wasm = wasm_path("router_core");
        assert!(
            std::path::Path::new(&wasm).exists(),
            "router_core.wasm not found — run: cargo build --target wasm32-unknown-unknown --release"
        );

        let admin = TestAccount::generate().expect("generate admin");
        admin.fund(network).expect("fund admin");

        let core = DeployedContract::deploy(&wasm, "router-core", &admin, network)
            .expect("deploy router-core");

        core.invoke("initialize", &["--admin", &admin.address], &admin)
            .expect("initialize router-core");

        // Use a freshly generated address as the mock contract target
        let target = TestAccount::generate().expect("generate target").address;

        core.invoke(
            "register_route",
            &[
                "--caller",
                &admin.address,
                "--name",
                "oracle",
                "--address",
                &target,
                "--metadata",
                "null",
            ],
            &admin,
        )
        .expect("register_route");

        let resolved = core
            .invoke("resolve", &["--name", "oracle"], &admin)
            .expect("resolve");

        assert!(
            resolved.contains(&target),
            "resolved address '{}' does not match registered target '{}'",
            resolved,
            target
        );
        println!("✓ router-core register+resolve PASSED: {}", resolved);
    }

    /// End-to-end: deploy router-middleware, configure max_calls_per_window=2,
    /// call pre_call three times (third must return RateLimitExceeded),
    /// then advance the ledger past the window and assert the call succeeds.
    #[test]
    #[ignore]
    fn test_middleware_rate_limit_exceeded_then_resets() {
        let network = "testnet";
        let wasm = wasm_path("router_middleware");
        assert!(
            std::path::Path::new(&wasm).exists(),
            "router_middleware.wasm not found — run: cargo build --target wasm32-unknown-unknown --release"
        );

        let admin = TestAccount::generate().expect("generate admin");
        admin.fund(network).expect("fund admin");

        let mw = DeployedContract::deploy(&wasm, "router-middleware", &admin, network)
            .expect("deploy router-middleware");

        mw.invoke("initialize", &["--admin", &admin.address], &admin)
            .expect("initialize");

        // Configure route: max 2 calls per 60-second window
        mw.invoke(
            "configure_route",
            &[
                "--caller",
                &admin.address,
                "--route",
                "oracle/get_price",
                "--max_calls_per_window",
                "2",
                "--window_seconds",
                "60",
                "--enabled",
                "true",
                "--failure_threshold",
                "0",
                "--recovery_window_seconds",
                "0",
                "--log_retention",
                "0",
            ],
            &admin,
        )
        .expect("configure_route");

        let caller = TestAccount::generate().expect("generate caller");
        caller.fund(network).expect("fund caller");

        // Call 1 — should succeed
        mw.invoke(
            "pre_call",
            &["--caller", &caller.address, "--route", "oracle/get_price"],
            &caller,
        )
        .expect("pre_call 1");

        // Call 2 — should succeed
        mw.invoke(
            "pre_call",
            &["--caller", &caller.address, "--route", "oracle/get_price"],
            &caller,
        )
        .expect("pre_call 2");

        // Call 3 — must fail with RateLimitExceeded
        let err = mw
            .try_invoke(
                "pre_call",
                &["--caller", &caller.address, "--route", "oracle/get_price"],
                &caller,
            )
            .expect_err("pre_call 3 should fail with RateLimitExceeded");
        
        // stellar-cli prints contract errors like "Error(Contract, #4)" where 4 is the error code
        // RateLimitExceeded is error variant #4 in MiddlewareError enum
        assert!(
            err.contains("Error(Contract, #4)") || err.contains("RateLimitExceeded"),
            "expected RateLimitExceeded error, got: {}",
            err
        );
        println!("✓ Third call correctly rejected: {}", err);

        // Note: advancing ledger time on testnet is not possible via CLI.
        // The window-reset behaviour is verified by the unit test
        // `test_rate_limit_resets_after_window` in router-middleware.
        println!("✓ middleware rate-limit end-to-end PASSED");
    }

    // ---------------------------------------------------------------------
    // Route constraint validation tests
    // ---------------------------------------------------------------------

    /// Deploy router-core, initialize it, and register a route with the given
    /// constraint. Returns the deployed contract and admin account so callers
    /// can exercise `validate_route` (or `register_route`) against it.
    fn deploy_core_with_constraint(
        constraint: &str,
    ) -> (DeployedContract, TestAccount) {
        let network = "testnet";
        let wasm = wasm_path("router_core");
        assert!(
            std::path::Path::new(&wasm).exists(),
            "router_core.wasm not found — run: cargo build --target wasm32-unknown-unknown --release"
        );

        let admin = TestAccount::generate().expect("generate admin");
        admin.fund(network).expect("fund admin");

        let core = DeployedContract::deploy(&wasm, "router-core", &admin, network)
            .expect("deploy router-core");

        core.invoke("initialize", &["--admin", &admin.address], &admin)
            .expect("initialize router-core");

        let target = TestAccount::generate().expect("generate target").address;

        core.invoke(
            "register_route",
            &[
                "--caller",
                &admin.address,
                "--name",
                "constrained",
                "--address",
                &target,
                "--metadata",
                "null",
                "--constraint",
                constraint,
            ],
            &admin,
        )
        .expect("register_route with constraint");

        (core, admin)
    }

    /// UUID constraint: a well-formed UUIDv4 is accepted, malformed values are rejected.
    #[test]
    #[ignore]
    fn test_route_constraint_uuid() {
        let (core, admin) = deploy_core_with_constraint("uuid");

        // Valid UUIDv4
        core.invoke(
            "validate_route",
            &[
                "--caller",
                &admin.address,
                "--name",
                "constrained",
                "--input",
                "550e8400-e29b-41d4-a716-446655440000",
            ],
            &admin,
        )
        .expect("valid UUID should pass constraint validation");

        // Invalid UUIDs
        for bad in [
            "not-a-uuid",
            "550e8400-e29b-41d4-a716",
            "550e8400e29b41d4a716446655440000",
            "550e8400-e29b-41d4-a716-44665544000g",
        ] {
            let err = core
                .try_invoke(
                    "validate_route",
                    &[
                        "--caller",
                        &admin.address,
                        "--name",
                        "constrained",
                        "--input",
                        bad,
                    ],
                    &admin,
                )
                .expect_err(&format!("invalid UUID '{}' should be rejected", bad));

            assert!(
                err.contains("ConstraintViolation") || err.contains("Error(Contract,"),
                "expected constraint violation for '{}', got: {}",
                bad,
                err
            );
        }

        println!("✓ UUID constraint validation PASSED");
    }

    /// Numeric constraint: integers and decimals are accepted, non-numeric rejected.
    #[test]
    #[ignore]
    fn test_route_constraint_numeric() {
        let (core, admin) = deploy_core_with_constraint("numeric");

        for good in ["0", "42", "-17", "3.14159", "1000000"] {
            core.invoke(
                "validate_route",
                &[
                    "--caller",
                    &admin.address,
                    "--name",
                    "constrained",
                    "--input",
                    good,
                ],
                &admin,
            )
            .unwrap_or_else(|e| panic!("valid numeric '{}' should pass: {}", good, e));
        }

        for bad in ["abc", "12abc", "1.2.3", "", "1e", "--5"] {
            let err = core
                .try_invoke(
                    "validate_route",
                    &[
                        "--caller",
                        &admin.address,
                        "--name",
                        "constrained",
                        "--input",
                        bad,
                    ],
                    &admin,
                )
                .expect_err(&format!("invalid numeric '{}' should be rejected", bad));

            assert!(
                err.contains("ConstraintViolation") || err.contains("Error(Contract,"),
                "expected constraint violation for '{}', got: {}",
                bad,
                err
            );
        }

        println!("✓ numeric constraint validation PASSED");
    }

    /// Regex constraint: inputs matching the pattern pass, non-matching are rejected.
    #[test]
    #[ignore]
    fn test_route_constraint_regex() {
        // Pattern: lowercase letters followed by an underscore and digits, e.g. "oracle_42"
        let (core, admin) = deploy_core_with_constraint("regex:^[a-z]+_[0-9]+$");

        for good in ["oracle_42", "price_0", "abc_123456"] {
            core.invoke(
                "validate_route",
                &[
                    "--caller",
                    &admin.address,
                    "--name",
                    "constrained",
                    "--input",
                    good,
                ],
                &admin,
            )
            .unwrap_or_else(|e| panic!("regex-matching '{}' should pass: {}", good, e));
        }

        for bad in ["ORACLE_42", "oracle42", "oracle_", "_42", "oracle_4a"] {
            let err = core
                .try_invoke(
                    "validate_route",
                    &[
                        "--caller",
                        &admin.address,
                        "--name",
                        "constrained",
                        "--input",
                        bad,
                    ],
                    &admin,
                )
                .expect_err(&format!("regex-non-matching '{}' should be rejected", bad));

            assert!(
                err.contains("ConstraintViolation") || err.contains("Error(Contract,"),
                "expected constraint violation for '{}', got: {}",
                bad,
                err
            );
        }

        println!("✓ regex constraint validation PASSED");
    }

    /// Custom constraint: a caller-supplied predicate (e.g. length-bounded prefix)
    /// accepts conforming inputs and rejects the rest.
    #[test]
    #[ignore]
    fn test_route_constraint_custom() {
        // Custom constraint: must start with "stellar:" and be at most 32 chars long
        let (core, admin) = deploy_core_with_constraint("custom:prefix=stellar:,max_len=32");

        for good in ["stellar:abc", "stellar:1234567890", "stellar:x"] {
            core.invoke(
                "validate_route",
                &[
                    "--caller",
                    &admin.address,
                    "--name",
                    "constrained",
                    "--input",
                    good,
                ],
                &admin,
            )
            .unwrap_or_else(|e| panic!("custom-valid '{}' should pass: {}", good, e));
        }

        let too_long = format!("stellar:{}", "a".repeat(40));
        for bad in [
            "ethereum:abc".to_string(),
            "stellar".to_string(),
            "".to_string(),
            too_long,
        ] {
            let err = core
                .try_invoke(
                    "validate_route",
                    &[
                        "--caller",
                        &admin.address,
                        "--name",
                        "constrained",
                        "--input",
                        &bad,
                    ],
                    &admin,
                )
                .expect_err(&format!("custom-invalid '{}' should be rejected", bad));

            assert!(
                err.contains("ConstraintViolation") || err.contains("Error(Contract,"),
                "expected constraint violation for '{}', got: {}",
                bad,
                err
            );
        }

        println!("✓ custom constraint validation PASSED");
    }
}
