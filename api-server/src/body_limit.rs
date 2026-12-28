//! Per-route request body size limits (Issue #1746).
//!
//! The API server used to enforce a single 1 MiB body limit for every route.
//! That is too small for upload-style routes and too large for small JSON
//! endpoints. [`RouteBodyLimits`] keeps a default limit plus per-path
//! overrides and [`body_limit_middleware`] enforces the selected limit before
//! the request reaches a handler.
//!
//! Sizes accept the familiar suffixes used by configuration files:
//!
//! ```ignore
//! let limit = BodySizeLimit::parse("10mb").unwrap();
//! assert_eq!(limit.bytes(), 10 * 1024 * 1024);
//! ```

use std::{
    collections::HashMap,
    fmt,
    str::FromStr,
};

use axum::{
    body::{self, Body},
    extract::State,
    http::{header, HeaderValue, Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{
    state::AppState,
    types::{ErrorCode, ErrorResponse},
};

/// Default maximum body size: 1 MiB, matching the historical global limit.
pub const DEFAULT_BODY_LIMIT_BYTES: u64 = 1024 * 1024;

/// A parsed body size limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BodySizeLimit {
    bytes: u64,
}

impl BodySizeLimit {
    /// Creates a limit from a byte count.
    ///
    /// A zero-byte limit is rejected because it would make every request with
    /// a body fail in a way that is difficult to diagnose.
    pub fn from_bytes(bytes: u64) -> Result<Self, BodyLimitError> {
        if bytes == 0 {
            return Err(BodyLimitError::Zero);
        }
        Ok(Self { bytes })
    }

    /// Parses a human-readable size such as `10mb`, `512kb`, or `1048576`.
    ///
    /// Binary suffixes are used (`kb` = 1024 bytes), matching the body-limit
    /// conventions used by most Rust HTTP servers.
    pub fn parse(value: impl AsRef<str>) -> Result<Self, BodyLimitError> {
        let raw = value.as_ref().trim();
        if raw.is_empty() {
            return Err(BodyLimitError::Empty);
        }

        let normalized = raw.to_ascii_lowercase();
        let split_at = normalized
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(normalized.len());
        let (number, unit) = normalized.split_at(split_at);
        let number = number.trim();
        if number.is_empty() || number == "." {
            return Err(BodyLimitError::Invalid(raw.to_string()));
        }

        let amount: f64 = number
            .parse()
            .map_err(|_| BodyLimitError::Invalid(raw.to_string()))?;
        if !amount.is_finite() || amount <= 0.0 {
            return Err(BodyLimitError::Invalid(raw.to_string()));
        }

        let multiplier: u64 = match unit.trim() {
            "" | "b" | "byte" | "bytes" => 1,
            "k" | "kb" | "kib" => 1024,
            "m" | "mb" | "mib" => 1024 * 1024,
            "g" | "gb" | "gib" => 1024 * 1024 * 1024,
            other => return Err(BodyLimitError::UnknownUnit(other.to_string())),
        };

        let bytes = (amount * multiplier as f64).round();
        if bytes < 1.0 || bytes > u64::MAX as f64 {
            return Err(BodyLimitError::Invalid(raw.to_string()));
        }

        Self::from_bytes(bytes as u64)
    }

    /// The limit in bytes.
    pub fn bytes(self) -> u64 {
        self.bytes
    }
}

impl Default for BodySizeLimit {
    fn default() -> Self {
        Self {
            bytes: DEFAULT_BODY_LIMIT_BYTES,
        }
    }
}

impl fmt::Display for BodySizeLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.bytes)
    }
}

impl FromStr for BodySizeLimit {
    type Err = BodyLimitError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Errors returned while parsing or registering a body limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyLimitError {
    /// The value was empty.
    Empty,
    /// A size could not be parsed.
    Invalid(String),
    /// The suffix is not supported.
    UnknownUnit(String),
    /// A zero-byte limit was requested.
    Zero,
    /// A route pattern was not an absolute path.
    InvalidPath(String),
}

impl fmt::Display for BodyLimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "body limit must not be empty"),
            Self::Invalid(value) => write!(f, "invalid body limit: {value}"),
            Self::UnknownUnit(unit) => write!(f, "unknown body-limit unit: {unit}"),
            Self::Zero => write!(f, "body limit must be greater than zero"),
            Self::InvalidPath(path) => {
                write!(f, "body-limit route must start with '/': {path}")
            }
        }
    }
}

impl std::error::Error for BodyLimitError {}

/// Per-route body limits with a fallback default.
#[derive(Debug, Clone)]
pub struct RouteBodyLimits {
    default_limit: BodySizeLimit,
    limits: HashMap<String, BodySizeLimit>,
}

impl Default for RouteBodyLimits {
    fn default() -> Self {
        Self {
            default_limit: BodySizeLimit::default(),
            limits: HashMap::new(),
        }
    }
}

impl RouteBodyLimits {
    /// Creates an empty configuration with the default 1 MiB limit.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty configuration with a custom default limit.
    pub fn with_default(limit: BodySizeLimit) -> Self {
        Self {
            default_limit: limit,
            limits: HashMap::new(),
        }
    }

    /// Returns the fallback limit applied to routes without an override.
    pub fn default_limit(&self) -> BodySizeLimit {
        self.default_limit
    }

    /// Replaces the fallback limit.
    pub fn set_default_limit(&mut self, limit: BodySizeLimit) {
        self.default_limit = limit;
    }

    /// Builder-style `router.limit_body('/upload', '10mb')` equivalent.
    pub fn limit_body(
        mut self,
        path: impl Into<String>,
        size: impl AsRef<str>,
    ) -> Result<Self, BodyLimitError> {
        self.set_limit(path, size)?;
        Ok(self)
    }

    /// Registers an override for `path`.
    ///
    /// Patterns may be exact paths (`/upload`) or wildcard prefixes
    /// (`/upload/*`). A plain path also matches its child segments.
    pub fn set_limit(
        &mut self,
        path: impl Into<String>,
        size: impl AsRef<str>,
    ) -> Result<(), BodyLimitError> {
        let path = path.into();
        if !path.starts_with('/') {
            return Err(BodyLimitError::InvalidPath(path));
        }
        let limit = BodySizeLimit::parse(size)?;
        self.limits.insert(path, limit);
        Ok(())
    }

    /// Returns the most specific limit registered for `path`.
    pub fn limit_for(&self, path: &str) -> BodySizeLimit {
        let path = path.split('?').next().unwrap_or(path);
        let mut best: Option<(&str, BodySizeLimit)> = None;
        for (pattern, limit) in &self.limits {
            if pattern_matches(pattern, path) {
                let is_better = best
                    .as_ref()
                    .map(|(current, _)| pattern.len() > current.len())
                    .unwrap_or(true);
                if is_better {
                    best = Some((pattern.as_str(), *limit));
                }
            }
        }
        best.map(|(_, limit)| limit).unwrap_or(self.default_limit)
    }

    /// All configured overrides.
    pub fn entries(&self) -> impl Iterator<Item = (&str, BodySizeLimit)> {
        self.limits
            .iter()
            .map(|(path, limit)| (path.as_str(), *limit))
    }
}

fn pattern_matches(pattern: &str, path: &str) -> bool {
    if pattern == path {
        return true;
    }

    if let Some(prefix) = pattern.strip_suffix("/*") {
        return path == prefix || path.starts_with(&format!("{prefix}/"));
    }

    // A registered route also owns its child paths (`/upload` -> `/upload/x`).
    path.starts_with(&format!("{pattern}/"))
}

/// Middleware that enforces the configured per-route body limit.
pub async fn body_limit_middleware(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    enforce_body_limit(&state.body_limits, req, next).await
}

/// Enforces `limits` for a single request.
///
/// The body is buffered up to the configured limit so chunked requests
/// without a `Content-Length` header are protected too. Requests without a
/// body (`GET`, `HEAD`, `OPTIONS`, ...) pass through untouched, which keeps
/// WebSocket upgrades and CORS preflights working.
pub async fn enforce_body_limit(
    limits: &RouteBodyLimits,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let limit = limits.limit_for(&path);

    if req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|declared| declared > limit.bytes())
    {
        return payload_too_large(&path, limit);
    }

    if !method_can_have_body(req.method()) {
        return next.run(req).await;
    }

    let (parts, req_body) = req.into_parts();
    let buffered = match body::to_bytes(req_body, limit.bytes() as usize + 1).await {
        Ok(bytes) => bytes,
        Err(_) => return payload_too_large(&path, limit),
    };

    if buffered.len() as u64 > limit.bytes() {
        return payload_too_large(&path, limit);
    }

    let req = Request::from_parts(parts, Body::from(buffered));
    next.run(req).await
}

fn method_can_have_body(method: &Method) -> bool {
    method != Method::GET
        && method != Method::HEAD
        && method != Method::OPTIONS
        && method != Method::CONNECT
        && method != Method::TRACE
}

fn payload_too_large(path: &str, limit: BodySizeLimit) -> Response {
    let mut response = (
        StatusCode::PAYLOAD_TOO_LARGE,
        axum::Json(ErrorResponse::new(
            ErrorCode::PayloadTooLarge,
            format!(
                "request body for '{path}' exceeds the configured limit of {} bytes",
                limit.bytes()
            ),
        )),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::{BodySizeLimit, RouteBodyLimits};

    #[test]
    fn parses_common_body_size_units() {
        assert_eq!(BodySizeLimit::parse("1kb").unwrap().bytes(), 1024);
        assert_eq!(BodySizeLimit::parse("10mb").unwrap().bytes(), 10 * 1024 * 1024);
        assert_eq!(BodySizeLimit::parse("1 MiB").unwrap().bytes(), 1024 * 1024);
        assert_eq!(BodySizeLimit::parse("1048576").unwrap().bytes(), 1_048_576);
    }

    #[test]
    fn rejects_invalid_body_sizes() {
        assert!(BodySizeLimit::parse("").is_err());
        assert!(BodySizeLimit::parse("0mb").is_err());
        assert!(BodySizeLimit::parse("10parsecs").is_err());
        assert!(BodySizeLimit::parse("-1mb").is_err());
    }

    #[test]
    fn selects_the_most_specific_route_limit() {
        let limits = RouteBodyLimits::new()
            .limit_body("/upload", "10mb")
            .unwrap()
            .limit_body("/upload/avatar", "2mb")
            .unwrap();

        assert_eq!(limits.limit_for("/upload").bytes(), 10 * 1024 * 1024);
        assert_eq!(
            limits.limit_for("/upload/avatar").bytes(),
            2 * 1024 * 1024
        );
        assert_eq!(
            limits.limit_for("/upload/document").bytes(),
            10 * 1024 * 1024
        );
        assert_eq!(limits.limit_for("/simulate").bytes(), 1024 * 1024);
    }
}
