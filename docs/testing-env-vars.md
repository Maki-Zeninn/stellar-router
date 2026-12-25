# Testing with Environment Variables

> **Context:** Issue [#1591](https://github.com/Maki-Zeninn/stellar-router/issues/1591) —
> `test_from_env_enabled_without_key_falls_back_to_disabled` in `metrics/src/auth.rs`
> was noted as calling `env::set_var`/`remove_var` directly, without the shared lock
> that `rate_limit.rs` uses. This document describes the problem, the established
> pattern, and how every new env-touching test must follow it.

---

## The problem

`cargo test` runs tests in parallel threads inside the same OS process. Environment
variables are process-global state. If two tests modify the same variable concurrently,
the results of both tests are unpredictable:

- Test A removes `ROUTER_AUTH_ENABLED` to assert the disabled default.
- Test B sets `ROUTER_RATE_LIMIT_MAX_REQUESTS=5` to assert parsing.
- Test A's read of `ROUTER_AUTH_ENABLED` now races with Test B's write.

The race does not need to touch the *same* variable to be a problem. On Rust edition
2024, `std::env::set_var` and `std::env::remove_var` are marked `unsafe` precisely
because of this — the compiler surfaces what was always true: mutating env vars from
multiple threads is undefined behaviour on most platforms.

---

## The ENV_GUARD pattern

`metrics/src/rate_limit.rs` establishes the canonical solution. A single
`OnceLock<Mutex<()>>` acts as a process-wide serialisation point for all env
mutations in the crate's test suite.

```rust
// metrics/src/rate_limit.rs  (inside #[cfg(test)] mod tests)

static ENV_GUARD: std::sync::OnceLock<std::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn with_env_lock<T>(f: impl FnOnce() -> T) -> T {
    let guard = ENV_GUARD.get_or_init(|| std::sync::Mutex::new(()));
    let _lock = guard.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

// Safety: guarded by `with_env_lock`; no other thread observes or mutates
// these vars concurrently.
fn set_env(key: &str, value: &str) {
    unsafe { std::env::set_var(key, value) };
}

fn remove_env(key: &str) {
    unsafe { std::env::remove_var(key) };
}
```

**Why `OnceLock`?** `static` items must be `Sync`. `Mutex<()>` is `Sync`, but it
cannot be initialised with a `const` expression because it may contain OS primitives.
`OnceLock` defers initialisation to the first call, guaranteeing exactly one mutex
exists regardless of which test thread arrives first.

**Why `unwrap_or_else(|e| e.into_inner())`?** If a test panics while holding the
lock, Rust marks the mutex as *poisoned*. `into_inner()` recovers the guard anyway,
so a single test failure does not deadlock every subsequent env-touching test in the
run.

A test that uses this pattern looks like:

```rust
#[test]
fn config_from_env_uses_defaults_when_unset() {
    with_env_lock(|| {
        remove_env("ROUTER_RATE_LIMIT_MAX_REQUESTS");
        remove_env("ROUTER_RATE_LIMIT_WINDOW_SECS");

        let config = config_from_env();
        assert_eq!(config.max_requests, 60);
        assert_eq!(config.window, Duration::from_secs(60));
    });
}
```

---

## The required fix (issue #1591)

The `ENV_GUARD` and its helpers are currently private to `rate_limit::tests`. Any
new env-mutation test written in another module — such as `auth.rs` — would
duplicate the guard or omit it entirely, defeating its purpose.

The fix is to move the shared infrastructure into a crate-level `#[cfg(test)]`
module in `main.rs`, then import it from both `rate_limit` and `auth` (and any
future module that needs it).

### Step 1 — Add `test_support` to `main.rs`

```rust
// metrics/src/main.rs

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Mutex, OnceLock};

    static ENV_GUARD: OnceLock<Mutex<()>> = OnceLock::new();

    /// Acquire the process-wide env lock, run `f`, then release it.
    ///
    /// All tests that call `std::env::set_var` or `std::env::remove_var`
    /// **must** use this wrapper. The lock serialises env mutations so that
    /// `cargo test`'s parallel runner cannot observe a half-applied state.
    pub fn with_env_lock<T>(f: impl FnOnce() -> T) -> T {
        let guard = ENV_GUARD.get_or_init(|| Mutex::new(()));
        let _lock = guard.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }

    /// Set an environment variable.
    ///
    /// # Safety
    /// Must only be called inside a `with_env_lock` closure. The lock
    /// ensures no other thread reads or writes the variable concurrently.
    pub fn set_env(key: &str, value: &str) {
        // SAFETY: guarded by ENV_GUARD in with_env_lock.
        unsafe { std::env::set_var(key, value) };
    }

    /// Remove an environment variable.
    ///
    /// # Safety
    /// Must only be called inside a `with_env_lock` closure.
    pub fn remove_env(key: &str) {
        // SAFETY: guarded by ENV_GUARD in with_env_lock.
        unsafe { std::env::remove_var(key) };
    }
}
```

### Step 2 — Update `rate_limit.rs`

Replace the local copies with imports from `crate::test_support`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{remove_env, set_env, with_env_lock};

    // remove the local ENV_GUARD, with_env_lock, set_env, remove_env —
    // they are now provided by test_support.

    #[test]
    fn config_from_env_uses_defaults_when_unset() {
        with_env_lock(|| {
            remove_env("ROUTER_RATE_LIMIT_MAX_REQUESTS");
            remove_env("ROUTER_RATE_LIMIT_WINDOW_SECS");
            // …
        });
    }
    // (remaining tests unchanged)
}
```

### Step 3 — Add missing tests to `auth.rs`

The fall-back behaviour of `AuthConfig::from_env` (enabled without a key → disabled)
is currently untested. Add tests using the shared lock:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{remove_env, set_env, with_env_lock};

    // … existing header-parsing tests unchanged …

    #[test]
    fn from_env_disabled_by_default() {
        with_env_lock(|| {
            remove_env("ROUTER_AUTH_ENABLED");
            remove_env("ROUTER_API_KEY");

            let config = AuthConfig::from_env();
            assert!(!config.enabled);
            assert!(config.api_key.is_none());
        });
    }

    #[test]
    fn from_env_enabled_without_key_falls_back_to_disabled() {
        with_env_lock(|| {
            set_env("ROUTER_AUTH_ENABLED", "true");
            remove_env("ROUTER_API_KEY");

            let config = AuthConfig::from_env();
            // enabled=true + no key → silently disabled
            assert!(!config.enabled);

            remove_env("ROUTER_AUTH_ENABLED");
        });
    }

    #[test]
    fn from_env_enabled_with_key() {
        with_env_lock(|| {
            set_env("ROUTER_AUTH_ENABLED", "true");
            set_env("ROUTER_API_KEY", "secret-key-abc");

            let config = AuthConfig::from_env();
            assert!(config.enabled);
            assert_eq!(config.api_key.as_deref(), Some("secret-key-abc"));

            remove_env("ROUTER_AUTH_ENABLED");
            remove_env("ROUTER_API_KEY");
        });
    }
}
```

---

## Acceptance criteria (from the issue)

- [ ] A single `ENV_GUARD` / `with_env_lock` / `set_env` / `remove_env` exists in
      `main.rs`'s `#[cfg(test)] pub(crate) mod test_support`.
- [ ] `rate_limit.rs` removes its local copies and imports from `test_support`.
- [ ] `auth.rs` adds `from_env` tests (including
      `from_env_enabled_without_key_falls_back_to_disabled`) that use
      `test_support::with_env_lock`.
- [ ] Any future env-mutating test in the crate imports from `test_support` rather
      than declaring its own guard.
- [ ] `cargo test` passes with `-- --test-threads=8` (or the default parallel count)
      without any flaky env-related failures.

---

## Rules for contributors

1. **Never call `std::env::set_var` or `std::env::remove_var` in a test without
   wrapping the call in `test_support::with_env_lock`.**

2. **Clean up inside the closure.** Call `remove_env` before the closure returns
   so a passing test does not leave vars set for tests that run after it. Do not
   rely on test ordering.

3. **Do not add a second `ENV_GUARD`.** There must be exactly one mutex in the
   process for env mutations. A second, separate mutex in another module cannot
   synchronise with the first.

4. **Do not use `std::env::set_var` outside of tests.** Production code reads env
   vars at startup (`from_env`, `config_from_env`); it never writes them.

---

## Why not `--test-threads=1`?

Passing `-- --test-threads=1` to `cargo test` serialises all tests and masks the
race, but it slows the full test suite and silently hides the problem for anyone
who runs with the default thread count. The mutex-based approach is explicit about
the invariant and correct under any thread count.
