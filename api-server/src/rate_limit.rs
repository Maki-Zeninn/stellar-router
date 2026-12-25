//! Simple per-client rate limiting middleware for the API server.
//!
//! Tracks requests by remote IP address and rejects excess requests with
//! HTTP 429. The client cannot influence its own bucket key: an
//! unauthenticated, client-supplied override (e.g. a header) would let an
//! attacker pick a fresh key per request and dodge the limit entirely, and
//! would also let them grow `buckets` without bound.
//!
//! Individual routes can also get their own, usually tighter, cap (Issue
//! #1725), e.g. so an expensive `/simulate` cannot use up the whole budget.
//! A route cap is counted per client IP and route, in the same fixed window,
//! on top of the global per-client limit.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::{MatchedPath, State},
    http::{HeaderValue, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Json, Response},
};
use dashmap::DashMap;
use serde::Serialize;
use tracing::warn;

/// Rate-limit configuration for `/simulate` requests.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub max_requests: u32,
    pub window: Duration,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_requests: 100,
            window: Duration::from_secs(60),
        }
    }
}

/// Validates the CLI/env-supplied rate-limit parameters before a
/// [`RateLimiter`] is constructed from them.
///
/// `tokio::time::interval` panics when given a zero-duration period, so a
/// `window_secs` of `0` must be rejected here instead of crashing the
/// background sweeper task (`RateLimiter::spawn_sweeper`) at startup. A
/// `max_requests` of `0` is rejected too, since it would silently reject
/// every single request rather than disabling the limiter.
pub fn validate_rate_limit_args(max_requests: u32, window_secs: u64) -> anyhow::Result<()> {
    if window_secs == 0 {
        anyhow::bail!("rate_limit_window_secs must be greater than 0");
    }
    if max_requests == 0 {
        anyhow::bail!("rate_limit_max_requests must be greater than 0");
    }
    Ok(())
}

#[derive(Debug)]
struct BucketEntry {
    count: u32,
    window_start: Instant,
}

/// Parses one `ROUTE_RATE_LIMITS` entry, `<route>=<max_requests>` (Issue
/// #1725). `<route>` is the route as registered, e.g. `/simulate` or
/// `/routes/:name`, and `<max_requests>` must be greater than 0.
pub fn parse_route_rate_limit(entry: &str) -> anyhow::Result<(String, u32)> {
    let (route, max) = entry.trim().split_once('=').ok_or_else(|| {
        anyhow::anyhow!("route rate limit {entry:?} must be <route>=<max_requests>")
    })?;
    let route = route.trim();
    if !route.starts_with('/') {
        anyhow::bail!("route rate limit {entry:?}: route must start with '/'");
    }
    let max: u32 = max.trim().parse().map_err(|_| {
        anyhow::anyhow!("route rate limit {entry:?}: max_requests must be a number")
    })?;
    if max == 0 {
        anyhow::bail!("route rate limit {entry:?}: max_requests must be greater than 0");
    }
    Ok((route.to_string(), max))
}

#[derive(Clone, Debug)]
pub struct RateLimiter {
    config: RateLimitConfig,
    buckets: Arc<DashMap<String, BucketEntry>>,
    /// Per-route caps (Issue #1725), keyed by the route as registered.
    route_limits: Arc<HashMap<String, u32>>,
}

impl RateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            config,
            buckets: Arc::new(DashMap::new()),
            route_limits: Arc::new(HashMap::new()),
        }
    }

    /// Caps `route` at `max_requests` per client per window, in addition to
    /// the global limit (Issue #1725).
    pub fn with_route_limit(mut self, route: impl Into<String>, max_requests: u32) -> Self {
        Arc::make_mut(&mut self.route_limits).insert(route.into(), max_requests);
        self
    }

    /// The cap configured for `route`, if any.
    pub fn route_limit(&self, route: &str) -> Option<u32> {
        self.route_limits.get(route).copied()
    }

    pub fn max_requests(&self) -> u32 {
        self.config.max_requests
    }

    pub fn check_and_remaining(&self, key: &str) -> (bool, u32) {
        self.check_with_limit(key, self.config.max_requests)
    }

    /// Counts one request against `key`'s bucket and reports whether it is
    /// within `max_requests` for the current window, and how many remain.
    pub fn check_with_limit(&self, key: &str, max_requests: u32) -> (bool, u32) {
        let now = Instant::now();
        let mut entry = self.buckets.entry(key.to_string()).or_insert(BucketEntry {
            count: 0,
            window_start: now,
        });

        if now.duration_since(entry.window_start) >= self.config.window {
            entry.count = 0;
            entry.window_start = now;
        }

        entry.count += 1;
        let allowed = entry.count <= max_requests;
        (allowed, max_requests.saturating_sub(entry.count))
    }

    pub fn retry_after_secs(&self, key: &str) -> u64 {
        if let Some(entry) = self.buckets.get(key) {
            let elapsed = Instant::now().duration_since(entry.window_start);
            if elapsed < self.config.window {
                return (self.config.window - elapsed).as_secs().max(1);
            }
        }
        1
    }

    /// Spawns a background task that periodically evicts buckets whose window
    /// has expired, so `buckets` cannot grow without bound over the life of
    /// the process. Must be called from within a Tokio runtime.
    pub fn spawn_sweeper(&self) {
        let buckets = self.buckets.clone();
        let window = self.config.window;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(window);
            loop {
                interval.tick().await;
                let now = Instant::now();
                buckets.retain(|_, entry| now.duration_since(entry.window_start) < window);
            }
        });
    }
}

#[derive(Serialize)]
struct RateLimitError {
    error: &'static str,
    message: String,
    retry_after_secs: u64,
}

pub async fn rate_limit_middleware(
    State(state): State<crate::state::AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let remote_addr = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0)
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));

    let mut key = remote_addr.ip().to_string();

    let limiter = &state.rate_limiter;
    let (mut allowed, mut remaining) = limiter.check_and_remaining(&key);
    let mut limit = limiter.max_requests();

    // Route cap (Issue #1725): a separate bucket per client and route. When it
    // applies, its (tighter) numbers are the ones reported in the headers.
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string());
    if allowed {
        if let Some(route_max) = limiter.route_limit(&route) {
            key = format!("{key} {route}");
            (allowed, remaining) = limiter.check_with_limit(&key, route_max);
            limit = route_max;
        }
    }

    if allowed {
        let mut response = next.run(req).await;
        let headers = response.headers_mut();

        let _ = headers.insert(
            "x-rate-limit-limit",
            HeaderValue::from_str(&limit.to_string()).unwrap(),
        );
        let _ = headers.insert(
            "x-rate-limit-remaining",
            HeaderValue::from_str(&remaining.to_string()).unwrap(),
        );
        let _ = headers.insert(
            "x-rate-limit-reset",
            HeaderValue::from_str(&limiter.retry_after_secs(&key).to_string()).unwrap(),
        );
        response
    } else {
        let retry_after = limiter.retry_after_secs(&key);
        warn!(key = %key, "rate limit exceeded");

        (
            StatusCode::TOO_MANY_REQUESTS,
            [
                (
                    "retry-after",
                    HeaderValue::from_str(&retry_after.to_string()).unwrap(),
                ),
                (
                    "x-rate-limit-limit",
                    HeaderValue::from_str(&limit.to_string()).unwrap(),
                ),
                ("x-rate-limit-remaining", HeaderValue::from_static("0")),
                (
                    "x-rate-limit-reset",
                    HeaderValue::from_str(&retry_after.to_string()).unwrap(),
                ),
            ],
            Json(RateLimitError {
                error: "rate_limit_exceeded",
                message: format!("Too many requests. Retry after {retry_after} second(s)."),
                retry_after_secs: retry_after,
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn limiter(max: u32, window_secs: u64) -> RateLimiter {
        RateLimiter::new(RateLimitConfig {
            max_requests: max,
            window: Duration::from_secs(window_secs),
        })
    }

    #[test]
    fn allows_requests_within_limit() {
        let rl = limiter(3, 60);
        assert!(rl.check_and_remaining("127.0.0.1").0);
        assert!(rl.check_and_remaining("127.0.0.1").0);
        assert!(rl.check_and_remaining("127.0.0.1").0);
    }

    #[test]
    fn rejects_request_over_limit() {
        let rl = limiter(2, 60);
        rl.check_and_remaining("10.0.0.1");
        rl.check_and_remaining("10.0.0.1");
        assert!(!rl.check_and_remaining("10.0.0.1").0);
    }

    #[test]
    fn different_keys_are_independent() {
        let rl = limiter(1, 60);
        assert!(rl.check_and_remaining("192.168.1.1").0);
        assert!(rl.check_and_remaining("192.168.1.2").0);
        assert!(!rl.check_and_remaining("192.168.1.1").0);
    }

    #[test]
    fn route_limit_is_counted_separately_from_the_global_limit() {
        let rl = limiter(100, 60).with_route_limit("/simulate", 2);
        assert_eq!(rl.route_limit("/simulate"), Some(2));
        assert_eq!(rl.route_limit("/health"), None);

        assert!(rl.check_with_limit("10.0.0.1 /simulate", 2).0);
        assert!(rl.check_with_limit("10.0.0.1 /simulate", 2).0);
        assert!(!rl.check_with_limit("10.0.0.1 /simulate", 2).0);
        // Another client and the global bucket are unaffected.
        assert!(rl.check_with_limit("10.0.0.2 /simulate", 2).0);
        assert!(rl.check_and_remaining("10.0.0.1").0);
    }

    #[test]
    fn check_with_limit_reports_remaining() {
        let rl = limiter(100, 60);
        assert_eq!(rl.check_with_limit("k", 3), (true, 2));
        assert_eq!(rl.check_with_limit("k", 3), (true, 1));
        assert_eq!(rl.check_with_limit("k", 3), (true, 0));
        assert_eq!(rl.check_with_limit("k", 3), (false, 0));
    }

    #[test]
    fn parses_route_rate_limits() {
        assert_eq!(
            parse_route_rate_limit("/simulate=10").unwrap(),
            ("/simulate".to_string(), 10)
        );
        assert_eq!(
            parse_route_rate_limit(" /routes/:name = 5 ").unwrap(),
            ("/routes/:name".to_string(), 5)
        );
        for bad in [
            "/simulate",
            "simulate=10",
            "/simulate=0",
            "/simulate=ten",
            "=5",
        ] {
            assert!(
                parse_route_rate_limit(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    fn remaining_counts_down_to_zero_then_saturates() {
        let rl = limiter(3, 60);
        assert_eq!(rl.check_and_remaining("10.1.0.1").1, 2);
        assert_eq!(rl.check_and_remaining("10.1.0.1").1, 1);
        let (allowed, remaining) = rl.check_and_remaining("10.1.0.1");
        assert!(allowed);
        assert_eq!(remaining, 0);
        let (allowed, remaining) = rl.check_and_remaining("10.1.0.1");
        assert!(!allowed);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn retry_after_secs_for_unknown_key_is_one() {
        let rl = limiter(2, 60);
        rl.check_and_remaining("10.2.0.1");
        assert_eq!(rl.retry_after_secs("10.2.0.99"), 1);
    }

    #[test]
    fn retry_after_secs_inside_active_window_is_at_least_one() {
        let rl = limiter(2, 60);
        rl.check_and_remaining("10.3.0.1");
        assert!(rl.retry_after_secs("10.3.0.1") >= 1);

        let exhausted = limiter(1, 60);
        exhausted.check_and_remaining("10.3.0.2");
        exhausted.check_and_remaining("10.3.0.2");
        assert!(exhausted.retry_after_secs("10.3.0.2") >= 1);
    }

    #[test]
    fn expired_window_resets_count_and_retry_after_secs() {
        // A 1-nanosecond window has always elapsed by the next call, so the
        // bucket deterministically takes the expired-window branch without
        // sleeping.
        let rl = RateLimiter::new(RateLimitConfig {
            max_requests: 1,
            window: Duration::from_nanos(1),
        });
        assert!(rl.check_and_remaining("10.4.0.1").0);
        // Window expired again: the counter resets and the call is allowed,
        // and `retry_after_secs` clamps an already-elapsed window to 1.
        let (allowed, remaining) = rl.check_and_remaining("10.4.0.1");
        assert!(allowed);
        assert_eq!(remaining, 0);
        assert_eq!(rl.retry_after_secs("10.4.0.1"), 1);
    }

    #[test]
    fn valid_rate_limit_args_accepted() {
        assert!(validate_rate_limit_args(100, 60).is_ok());
    }

    #[test]
    fn zero_window_secs_rejected() {
        let err = validate_rate_limit_args(100, 0).unwrap_err();
        assert!(err.to_string().contains("rate_limit_window_secs"));
    }

    #[test]
    fn zero_max_requests_rejected() {
        let err = validate_rate_limit_args(0, 60).unwrap_err();
        assert!(err.to_string().contains("rate_limit_max_requests"));
    }
}
