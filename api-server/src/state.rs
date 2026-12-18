use crate::{
    body_limit::{BodyLimitError, RouteBodyLimits},
    circuit_breaker::{CircuitBreakerConfig, CircuitBreakerRegistry},
    deprecation::{DeprecationInfo, DeprecationRegistry},
    rate_limit::RateLimiter,
    rpc::SorobanRpcClient,
    types::TransactionStatusEvent,
};
use dashmap::DashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::broadcast;

pub const MAX_WS_CONNECTIONS: usize = 100;
pub const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 100;

#[derive(Clone)]
pub struct AppState {
    pub rpc: SorobanRpcClient,
    #[allow(dead_code)]
    pub execution_contract_id: String,
    pub router_core_contract_id: String,
    pub rate_limiter: RateLimiter,
    pub tx_status_tx: broadcast::Sender<TransactionStatusEvent>,
    pub tx_subscribers: Arc<DashMap<String, usize>>,
    pub ws_connection_count: Arc<AtomicUsize>,
    /// When true, route matching ignores case (e.g. `/Users` matches `/users`).
    /// Defaults to false to preserve case-sensitive matching.
    pub case_insensitive_routes: bool,
    pub registered_route_names: Arc<DashMap<String, ()>>,
    /// Per-route request body limits (Issue #1746).
    pub body_limits: RouteBodyLimits,
    /// Per-route circuit breakers (Issue #1747).
    pub circuit_breakers: CircuitBreakerRegistry,
    /// Deprecated routes and their sunset metadata (Issue #1751).
    pub deprecations: DeprecationRegistry,
    /// Whether to create route-match tracing spans (Issue #1748).
    pub route_tracing: bool,
}

impl AppState {
    pub fn new(
        rpc_url: String,
        execution_contract_id: String,
        router_core_contract_id: String,
        rate_limiter: RateLimiter,
        rpc_timeout_secs: u64,
        case_insensitive_routes: bool,
    ) -> Self {
        Self::new_with_case_insensitive_routes(
            rpc_url,
            execution_contract_id,
            router_core_contract_id,
            rate_limiter,
            rpc_timeout_secs,
            case_insensitive_routes,
        )
    }

    pub fn new_with_case_insensitive_routes(
        rpc_url: String,
        execution_contract_id: String,
        router_core_contract_id: String,
        rate_limiter: RateLimiter,
        rpc_timeout_secs: u64,
        case_insensitive_routes: bool,
    ) -> Self {
        let (tx_status_tx, _) = broadcast::channel(1000);
        Self {
            rpc: SorobanRpcClient::with_timeout(
                rpc_url,
                Some(router_core_contract_id.clone()),
                rpc_timeout_secs,
            ),

            execution_contract_id,
            router_core_contract_id,
            rate_limiter,
            tx_status_tx,
            tx_subscribers: Arc::new(DashMap::new()),
            ws_connection_count: Arc::new(AtomicUsize::new(0)),
            case_insensitive_routes,
            registered_route_names: Arc::new(DashMap::new()),
            body_limits: RouteBodyLimits::default(),
            circuit_breakers: CircuitBreakerRegistry::default(),
            deprecations: DeprecationRegistry::default(),
            route_tracing: true,
        }
    }

    /// Registers a route name, returning an error if the name is already in use.
    pub fn register_route_name(&self, name: &str) -> Result<(), String> {
        match self.registered_route_names.entry(name.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(_) => {
                Err(format!("route name '{}' is already registered", name))
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(());
                Ok(())
            }
        }
    }

    /// Builder-style setter for enabling case-insensitive route matching.
    pub fn with_case_insensitive_routes(mut self, enabled: bool) -> Self {
        self.case_insensitive_routes = enabled;
        self
    }

    /// Builder-style per-route body limit, mirroring
    /// `router.limit_body('/upload', '10mb')` from Issue #1746.
    pub fn limit_body(
        mut self,
        path: impl Into<String>,
        size: impl AsRef<str>,
    ) -> Result<Self, BodyLimitError> {
        self.body_limits.set_limit(path, size)?;
        Ok(self)
    }

    /// Alias for [`AppState::limit_body`].
    pub fn with_body_limit(
        self,
        path: impl Into<String>,
        size: impl AsRef<str>,
    ) -> Result<Self, BodyLimitError> {
        self.limit_body(path, size)
    }

    /// Mutating variant of [`AppState::limit_body`].
    pub fn set_body_limit(
        &mut self,
        path: impl Into<String>,
        size: impl AsRef<str>,
    ) -> Result<(), BodyLimitError> {
        self.body_limits.set_limit(path, size)
    }

    /// Replaces the circuit-breaker configuration.
    pub fn with_circuit_breaker_config(mut self, config: CircuitBreakerConfig) -> Self {
        self.circuit_breakers = CircuitBreakerRegistry::new(config);
        self
    }

    /// Replaces the circuit-breaker registry.
    pub fn with_circuit_breakers(mut self, registry: CircuitBreakerRegistry) -> Self {
        self.circuit_breakers = registry;
        self
    }

    /// Disables circuit breaking (useful for tests and local development).
    pub fn without_circuit_breaker(mut self) -> Self {
        self.circuit_breakers = CircuitBreakerRegistry::disabled();
        self
    }

    /// Registers deprecation metadata for a route.
    pub fn with_deprecation(mut self, info: DeprecationInfo) -> Self {
        self.deprecations.register(info);
        self
    }

    /// Builder-style route deprecation with a sunset date string.
    pub fn deprecate_route(
        mut self,
        path: impl Into<String>,
        sunset: impl Into<String>,
    ) -> Self {
        self.deprecations.deprecate(path, sunset);
        self
    }

    /// Enables or disables route-match tracing spans.
    pub fn with_route_tracing(mut self, enabled: bool) -> Self {
        self.route_tracing = enabled;
        self
    }

    /// Publishes a status event to every `/ws` client subscribed to
    /// `event.tx_id`. Called by `handlers::simulate` when the request carries
    /// a `tx_id`.
    pub fn broadcast_status(&self, event: TransactionStatusEvent) {
        let _ = self.tx_status_tx.send(event);
    }

    pub fn add_subscriber(&self, tx_id: String) {
        self.tx_subscribers
            .entry(tx_id)
            .and_modify(|count| *count += 1)
            .or_insert(1);
    }

    pub fn remove_subscriber(&self, tx_id: &str) {
        if let Some(mut entry) = self.tx_subscribers.get_mut(tx_id) {
            if *entry > 1 {
                *entry -= 1;
            } else {
                drop(entry);
                self.tx_subscribers.remove(tx_id);
            }
        }
    }

    /// Returns true if a new connection was accepted, false if the limit is reached.
    pub fn try_acquire_ws_connection(&self) -> bool {
        // `fetch_update` is deprecated in favour of `try_update` on newer
        // toolchains, but the Docker images still build with Rust 1.88.
        #[allow(deprecated)]
        self.ws_connection_count
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                if current < MAX_WS_CONNECTIONS {
                    Some(current + 1)
                } else {
                    None
                }
            })
            .is_ok()
    }

    pub fn release_ws_connection(&self) {
        self.ws_connection_count.fetch_sub(1, Ordering::SeqCst);
    }
}
