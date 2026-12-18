use crate::error_pages::CustomErrorPages;
use crate::ip_filter::IpFilter;
use crate::rate_limit::RateLimiter;
use dashmap::DashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::broadcast;

use crate::{rpc::SorobanRpcClient, types::TransactionStatusEvent};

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
    /// IP allow/deny configuration applied by the IP filter middleware.
    pub ip_filter: IpFilter,
    /// Custom response bodies keyed by HTTP status code.
    pub custom_error_pages: Arc<CustomErrorPages>,
}

impl AppState {
    pub fn new(
        rpc_url: String,
        execution_contract_id: String,
        router_core_contract_id: String,
        rate_limiter: RateLimiter,
        rpc_timeout_secs: u64,
    ) -> Self {
        Self::new_with_case_insensitive_routes(
            rpc_url,
            execution_contract_id,
            router_core_contract_id,
            rate_limiter,
            rpc_timeout_secs,
            false,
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
            ip_filter: IpFilter::allow_all(),
            custom_error_pages: Arc::new(CustomErrorPages::new()),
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

    /// Builder-style setter for the IP filter configuration.
    pub fn with_ip_filter(mut self, ip_filter: IpFilter) -> Self {
        self.ip_filter = ip_filter;
        self
    }

    /// Builder-style setter for the custom error pages registry.
    pub fn with_custom_error_pages(mut self, custom_error_pages: Arc<CustomErrorPages>) -> Self {
        self.custom_error_pages = custom_error_pages;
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
