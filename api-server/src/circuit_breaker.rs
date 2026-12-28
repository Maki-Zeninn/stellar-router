//! Circuit breaker middleware for route handlers (Issue #1747).
//!
//! A circuit breaker stops forwarding requests to a route that keeps failing.
//! It has the usual three states:
//!
//! * `Closed` - requests pass through and failures are counted.
//! * `Open` - requests are rejected immediately with `503 Service Unavailable`
//!   until the cool-down period elapses.
//! * `HalfOpen` - a small number of probe requests are allowed through. A
//!   successful probe closes the breaker; a failed probe opens it again.
//!
//! The implementation deliberately uses a short critical section and never
//! holds the lock across an `await`, so a slow downstream cannot block health
//! checks or other routes.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::State,
    http::{header, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{
    route_tracing::route_pattern,
    state::AppState,
    types::{ErrorCode, ErrorResponse},
};

/// The state of a circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    #[default]
    Closed,
    Open,
    HalfOpen,
}

impl CircuitState {
    /// Stable value used in response headers and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half-open",
        }
    }
}

/// Tuning for a [`CircuitBreaker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    /// Consecutive failures required to open the breaker.
    pub failure_threshold: u32,
    /// Successful half-open probes required to close the breaker.
    pub success_threshold: u32,
    /// How long the breaker stays open before allowing probes.
    pub open_timeout: Duration,
    /// Maximum concurrent probe requests while half-open.
    pub half_open_max_requests: u32,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            success_threshold: 2,
            open_timeout: Duration::from_secs(30),
            half_open_max_requests: 1,
        }
    }
}

impl CircuitBreakerConfig {
    /// Validates the configuration, returning a human-readable error.
    pub fn validate(&self) -> Result<(), String> {
        if self.failure_threshold == 0 {
            return Err("failure_threshold must be greater than zero".to_string());
        }
        if self.success_threshold == 0 {
            return Err("success_threshold must be greater than zero".to_string());
        }
        if self.open_timeout.is_zero() {
            return Err("open_timeout must be greater than zero".to_string());
        }
        if self.half_open_max_requests == 0 {
            return Err("half_open_max_requests must be greater than zero".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct BreakerInner {
    state: CircuitState,
    consecutive_failures: u32,
    half_open_successes: u32,
    half_open_in_flight: u32,
    opened_at: Option<Instant>,
}

impl BreakerInner {
    fn refresh(&mut self, config: &CircuitBreakerConfig) {
        if self.state != CircuitState::Open {
            return;
        }
        if self
            .opened_at
            .is_some_and(|opened_at| opened_at.elapsed() >= config.open_timeout)
        {
            self.state = CircuitState::HalfOpen;
            self.half_open_successes = 0;
            self.half_open_in_flight = 0;
            self.opened_at = None;
        }
    }

    fn open(&mut self) {
        self.state = CircuitState::Open;
        self.opened_at = Some(Instant::now());
        self.consecutive_failures = 0;
        self.half_open_successes = 0;
        self.half_open_in_flight = 0;
    }

    fn close(&mut self) {
        self.state = CircuitState::Closed;
        self.opened_at = None;
        self.consecutive_failures = 0;
        self.half_open_successes = 0;
        self.half_open_in_flight = 0;
    }

    fn retry_after_secs(&self, config: &CircuitBreakerConfig) -> u64 {
        match self.opened_at {
            Some(opened_at) => config
                .open_timeout
                .saturating_sub(opened_at.elapsed())
                .as_secs()
                .max(1),
            None => config.open_timeout.as_secs().max(1),
        }
    }
}

/// A single circuit breaker.
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    config: Arc<CircuitBreakerConfig>,
    inner: Arc<Mutex<BreakerInner>>,
}

impl CircuitBreaker {
    /// Creates a breaker with the supplied configuration.
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            config: Arc::new(config),
            inner: Arc::new(Mutex::new(BreakerInner::default())),
        }
    }

    /// Creates a breaker with the default configuration.
    pub fn with_defaults() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }

    /// The active configuration.
    pub fn config(&self) -> &CircuitBreakerConfig {
        &self.config
    }

    /// Returns the current state, transitioning `Open` to `HalfOpen` when the
    /// cool-down period has elapsed.
    pub fn state(&self) -> CircuitState {
        let mut inner = self.inner.lock().expect("circuit breaker lock poisoned");
        inner.refresh(&self.config);
        inner.state
    }

    /// Asks permission to send a request through the breaker.
    ///
    /// Returns [`CircuitBreakerError::Open`] when the route is currently
    /// shedding traffic.
    pub fn before_request(&self) -> Result<(), CircuitBreakerError> {
        let mut inner = self.inner.lock().expect("circuit breaker lock poisoned");
        inner.refresh(&self.config);
        match inner.state {
            CircuitState::Closed => Ok(()),
            CircuitState::Open => Err(CircuitBreakerError::Open {
                retry_after_secs: inner.retry_after_secs(&self.config),
            }),
            CircuitState::HalfOpen => {
                if inner.half_open_in_flight < self.config.half_open_max_requests {
                    inner.half_open_in_flight += 1;
                    Ok(())
                } else {
                    Err(CircuitBreakerError::Open {
                        retry_after_secs: inner.retry_after_secs(&self.config),
                    })
                }
            }
        }
    }

    /// Alias for [`CircuitBreaker::before_request`].
    pub fn allow_request(&self) -> Result<(), CircuitBreakerError> {
        self.before_request()
    }

    /// Records a successful downstream call.
    pub fn record_success(&self) {
        let mut inner = self.inner.lock().expect("circuit breaker lock poisoned");
        inner.refresh(&self.config);
        match inner.state {
            CircuitState::Closed => {
                inner.consecutive_failures = 0;
            }
            CircuitState::HalfOpen => {
                inner.half_open_in_flight = inner.half_open_in_flight.saturating_sub(1);
                inner.half_open_successes += 1;
                if inner.half_open_successes >= self.config.success_threshold {
                    inner.close();
                }
            }
            CircuitState::Open => {}
        }
    }

    /// Records a failed downstream call.
    pub fn record_failure(&self) {
        let mut inner = self.inner.lock().expect("circuit breaker lock poisoned");
        inner.refresh(&self.config);
        match inner.state {
            CircuitState::Closed => {
                inner.consecutive_failures += 1;
                if inner.consecutive_failures >= self.config.failure_threshold {
                    inner.open();
                }
            }
            CircuitState::HalfOpen => {
                inner.half_open_in_flight = inner.half_open_in_flight.saturating_sub(1);
                inner.open();
            }
            CircuitState::Open => {}
        }
    }

    /// Records the outcome of an HTTP response. Only 5xx responses count as
    /// downstream failures; client errors and throttling do not trip the
    /// breaker.
    pub fn record_status(&self, status: StatusCode) {
        if status.is_server_error() {
            self.record_failure();
        } else {
            self.record_success();
        }
    }

    /// Forces the breaker open. Useful for tests and operational runbooks.
    pub fn trip(&self) {
        self.inner
            .lock()
            .expect("circuit breaker lock poisoned")
            .open();
    }

    /// Forces the breaker closed and clears all counters.
    pub fn reset(&self) {
        self.inner
            .lock()
            .expect("circuit breaker lock poisoned")
            .close();
    }

    /// Forces the breaker into the half-open state for testing or recovery.
    pub fn force_half_open(&self) {
        let mut inner = self.inner.lock().expect("circuit breaker lock poisoned");
        inner.state = CircuitState::HalfOpen;
        inner.opened_at = None;
        inner.half_open_successes = 0;
        inner.half_open_in_flight = 0;
    }
}

/// Error returned when a request is rejected by an open breaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CircuitBreakerError {
    Open { retry_after_secs: u64 },
}

impl CircuitBreakerError {
    /// Seconds a client should wait before retrying.
    pub fn retry_after_secs(&self) -> u64 {
        match self {
            Self::Open { retry_after_secs } => *retry_after_secs,
        }
    }
}

impl fmt::Display for CircuitBreakerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { retry_after_secs } => {
                write!(f, "circuit breaker is open; retry after {retry_after_secs}s")
            }
        }
    }
}

impl std::error::Error for CircuitBreakerError {}

/// A registry of breakers keyed by route pattern.
#[derive(Clone)]
pub struct CircuitBreakerRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    enabled: AtomicBool,
    config: Mutex<CircuitBreakerConfig>,
    breakers: Mutex<HashMap<String, CircuitBreaker>>,
}

impl fmt::Debug for CircuitBreakerRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CircuitBreakerRegistry")
            .field("enabled", &self.enabled())
            .field(
                "config",
                &*self
                    .inner
                    .config
                    .lock()
                    .expect("circuit breaker config lock poisoned"),
            )
            .finish_non_exhaustive()
    }
}

impl Default for CircuitBreakerRegistry {
    fn default() -> Self {
        Self::new(CircuitBreakerConfig::default())
    }
}

impl CircuitBreakerRegistry {
    /// Creates an enabled registry using `config`.
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                enabled: AtomicBool::new(true),
                config: Mutex::new(config),
                breakers: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Creates a disabled registry. Middleware passes every request through.
    pub fn disabled() -> Self {
        let registry = Self::default();
        registry.set_enabled(false);
        registry
    }

    /// Enables or disables the registry.
    pub fn set_enabled(&self, enabled: bool) {
        self.inner.enabled.store(enabled, Ordering::SeqCst);
    }

    /// Whether the registry is enabled.
    pub fn enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::SeqCst)
    }

    /// The configuration used for newly created breakers.
    pub fn config(&self) -> CircuitBreakerConfig {
        self.inner
            .config
            .lock()
            .expect("circuit breaker config lock poisoned")
            .clone()
    }

    /// Returns (creating if needed) the breaker for a route pattern.
    pub fn breaker_for(&self, route: &str) -> Option<CircuitBreaker> {
        if !self.enabled() {
            return None;
        }
        let config = self.config();
        let mut breakers = self
            .inner
            .breakers
            .lock()
            .expect("circuit breaker registry lock poisoned");
        Some(
            breakers
                .entry(route.to_string())
                .or_insert_with(|| CircuitBreaker::new(config))
                .clone(),
        )
    }

    /// Returns an existing breaker without creating one.
    pub fn existing_breaker(&self, route: &str) -> Option<CircuitBreaker> {
        self.inner
            .breakers
            .lock()
            .expect("circuit breaker registry lock poisoned")
            .get(route)
            .cloned()
    }

    /// Replaces the configuration and resets every breaker.
    pub fn reset_with_config(&self, config: CircuitBreakerConfig) {
        *self
            .inner
            .config
            .lock()
            .expect("circuit breaker config lock poisoned") = config;
        self.inner
            .breakers
            .lock()
            .expect("circuit breaker registry lock poisoned")
            .clear();
    }
}

/// Middleware that rejects requests when the route's breaker is open.
pub async fn circuit_breaker_middleware(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let pattern = route_pattern(req.uri().path());
    let Some(breaker) = state.circuit_breakers.breaker_for(&pattern) else {
        return next.run(req).await;
    };

    if let Err(error) = breaker.before_request() {
        let mut response = (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(ErrorResponse::new(
                ErrorCode::CircuitOpen,
                error.to_string(),
            )),
        )
            .into_response();
        insert_header(response.headers_mut(), header::RETRY_AFTER, &error.retry_after_secs().to_string());
        insert_header(
            response.headers_mut(),
            header::HeaderName::from_static("x-circuit-breaker-state"),
            CircuitState::Open.as_str(),
        );
        return response;
    }

    let mut response = next.run(req).await;
    breaker.record_status(response.status());
    let state = breaker.state();
    insert_header(
        response.headers_mut(),
        header::HeaderName::from_static("x-circuit-breaker-state"),
        state.as_str(),
    );
    response
}

fn insert_header(
    headers: &mut axum::http::HeaderMap,
    name: header::HeaderName,
    value: &str,
) {
    if let Ok(value) = axum::http::HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

#[cfg(test)]
mod tests {
    use super::{CircuitBreaker, CircuitBreakerConfig, CircuitState};
    use std::time::Duration;

    fn breaker() -> CircuitBreaker {
        CircuitBreaker::new(CircuitBreakerConfig {
            failure_threshold: 2,
            success_threshold: 1,
            open_timeout: Duration::from_millis(10),
            half_open_max_requests: 1,
        })
    }

    #[test]
    fn opens_after_the_failure_threshold() {
        let breaker = breaker();
        assert_eq!(breaker.state(), CircuitState::Closed);
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Closed);
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(breaker.allow_request().is_err());
    }

    #[test]
    fn half_open_success_closes_the_breaker() {
        let breaker = breaker();
        breaker.trip();
        breaker.force_half_open();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        assert!(breaker.allow_request().is_ok());
        breaker.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[test]
    fn half_open_failure_reopens_the_breaker() {
        let breaker = breaker();
        breaker.trip();
        breaker.force_half_open();
        assert!(breaker.allow_request().is_ok());
        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
    }
}
