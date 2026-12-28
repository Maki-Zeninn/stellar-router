use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::state::AppState;

/// Configuration for IP-based access control.
///
/// An empty filter allows every client; a filter with `allowed` set only
/// allows the listed IPs; `denied` always wins over `allowed`.
#[derive(Debug, Clone, Default)]
pub struct IpFilter {
    allowed: Vec<IpAddr>,
    denied: Vec<IpAddr>,
}

impl IpFilter {
    /// A filter with no restrictions: every client is allowed.
    pub fn allow_all() -> Self {
        Self::default()
    }

    /// Builds a filter from explicit allow and deny lists.
    pub fn new(allowed: Vec<IpAddr>, denied: Vec<IpAddr>) -> Self {
        Self { allowed, denied }
    }

    /// Parses a comma-separated list of IPs (e.g. "127.0.0.1,10.0.0.1").
    pub fn parse_list(values: &[String]) -> Vec<IpAddr> {
        values
            .iter()
            .flat_map(|value| value.split(','))
            .filter_map(|value| value.trim().parse::<IpAddr>().ok())
            .collect()
    }

    /// Returns true if `ip` may proceed.
    pub fn is_allowed(&self, ip: IpAddr) -> bool {
        if self.denied.contains(&ip) {
            return false;
        }
        if !self.allowed.is_empty() && !self.allowed.contains(&ip) {
            return false;
        }
        true
    }
}

/// Middleware that rejects requests from clients whose IP is not allowed.
///
/// The client IP is read from the `ConnectInfo<SocketAddr>` request
/// extension, which is populated because the server is served with
/// `into_make_service_with_connect_info`. When no connect info is
/// available (e.g. in unit tests), the request is allowed through.
pub async fn ip_filter_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(connect_info) = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
    {
        let ip = connect_info.0.ip();
        if !state.ip_filter.is_allowed(ip) {
            return (StatusCode::FORBIDDEN, "Forbidden").into_response();
        }
    }
    next.run(req).await
}
