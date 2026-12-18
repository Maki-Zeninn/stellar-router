//! Deprecation and sunset response headers (Issue #1751).
//!
//! Clients should not have to read the changelog to discover that a route is
//! going away. [`DeprecationRegistry`] stores deprecation metadata and
//! [`deprecation_middleware`] adds the standard `Deprecation`, `Sunset`, and
//! `Link` headers to responses for matching routes.
//!
//! See RFC 8594 (`Sunset`) and RFC 9745 (`Deprecation`).

use std::{
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, Request},
    middleware::Next,
    response::Response,
};

use crate::state::AppState;

/// Metadata describing a deprecated route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeprecationInfo {
    /// Route path or pattern (for example `/v1/routes` or `/routes/:name`).
    pub path: String,
    /// Value for the `Deprecation` header. `None` emits `Deprecation: true`.
    pub deprecated_at: Option<String>,
    /// Value for the `Sunset` header (an HTTP-date).
    pub sunset: Option<String>,
    /// Optional URL for the `Link: <...>; rel="deprecation"` header.
    pub link: Option<String>,
    /// Optional human-readable message added as a `Warning` header.
    pub message: Option<String>,
}

impl DeprecationInfo {
    /// Creates metadata for a deprecated route.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            deprecated_at: None,
            sunset: None,
            link: None,
            message: None,
        }
    }

    /// Sets the `Deprecation` header to an HTTP-date or other RFC 9745 value.
    pub fn with_deprecated_at(mut self, value: impl Into<String>) -> Self {
        self.deprecated_at = Some(value.into());
        self
    }

    /// Sets the `Deprecation` header from a [`SystemTime`].
    pub fn with_deprecated_since(mut self, time: SystemTime) -> Self {
        self.deprecated_at = Some(format_http_date(time));
        self
    }

    /// Sets the `Sunset` header.
    pub fn with_sunset(mut self, value: impl Into<String>) -> Self {
        self.sunset = Some(value.into());
        self
    }

    /// Sets the `Sunset` header from a [`SystemTime`].
    pub fn with_sunset_at(mut self, time: SystemTime) -> Self {
        self.sunset = Some(format_http_date(time));
        self
    }

    /// Sets the documentation/migration link.
    pub fn with_link(mut self, value: impl Into<String>) -> Self {
        self.link = Some(value.into());
        self
    }

    /// Sets the warning message.
    pub fn with_message(mut self, value: impl Into<String>) -> Self {
        self.message = Some(value.into());
        self
    }
}

/// A collection of deprecated routes.
#[derive(Debug, Clone, Default)]
pub struct DeprecationRegistry {
    entries: Vec<DeprecationInfo>,
}

impl DeprecationRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder-style registration.
    pub fn with(mut self, info: DeprecationInfo) -> Self {
        self.register(info);
        self
    }

    /// Registers a route as deprecated, with a sunset date string.
    pub fn deprecate_route(
        mut self,
        path: impl Into<String>,
        sunset: impl Into<String>,
    ) -> Self {
        self.register(DeprecationInfo::new(path).with_sunset(sunset));
        self
    }

    /// Registers a route as deprecated, with a [`SystemTime`] sunset.
    pub fn deprecate_route_at(
        mut self,
        path: impl Into<String>,
        sunset: SystemTime,
    ) -> Self {
        self.register(DeprecationInfo::new(path).with_sunset_at(sunset));
        self
    }

    /// Adds or replaces metadata for a route.
    pub fn register(&mut self, info: DeprecationInfo) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|entry| entry.path == info.path)
        {
            *existing = info;
        } else {
            self.entries.push(info);
        }
    }

    /// Mutating convenience for callers that already own the registry.
    pub fn deprecate(&mut self, path: impl Into<String>, sunset: impl Into<String>) {
        self.register(DeprecationInfo::new(path).with_sunset(sunset));
    }

    /// Returns metadata for the most specific matching route.
    pub fn find(&self, path: &str) -> Option<&DeprecationInfo> {
        let path = path.split('?').next().unwrap_or(path);
        self.entries
            .iter()
            .filter(|entry| route_matches(&entry.path, path))
            .max_by_key(|entry| entry.path.len())
    }

    /// Returns all registered entries.
    pub fn entries(&self) -> &[DeprecationInfo] {
        &self.entries
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn route_matches(pattern: &str, path: &str) -> bool {
    if pattern == path {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/*") {
        return path == prefix || path.starts_with(&format!("{prefix}/"));
    }
    if !pattern.contains('{') && !pattern.contains(':') {
        return path.starts_with(&format!("{pattern}/"));
    }

    let pattern_segments: Vec<&str> = pattern.trim_matches('/').split('/').collect();
    let path_segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if pattern_segments.len() != path_segments.len() {
        return false;
    }
    pattern_segments
        .iter()
        .zip(path_segments.iter())
        .all(|(pattern, value)| {
            pattern.starts_with('{')
                || pattern.starts_with(':')
                || pattern == value
        })
}

/// Middleware that adds deprecation headers to matching responses.
pub async fn deprecation_middleware(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let info = state.deprecations.find(&path).cloned();
    let mut response = next.run(req).await;

    if let Some(info) = info {
        add_deprecation_headers(response.headers_mut(), &info);
    }

    response
}

fn add_deprecation_headers(headers: &mut HeaderMap, info: &DeprecationInfo) {
    let deprecation = info
        .deprecated_at
        .clone()
        .unwrap_or_else(|| "true".to_string());
    insert(headers, "deprecation", &deprecation);
    insert(headers, "x-api-deprecated", "true");

    if let Some(sunset) = &info.sunset {
        insert(headers, "sunset", sunset);
    }
    if let Some(link) = &info.link {
        insert(
            headers,
            "link",
            &format!("<{link}>; rel=\"deprecation\""),
        );
    }
    if let Some(message) = &info.message {
        let message = message.replace('"', "'");
        insert(headers, "warning", &format!("299 - \"{message}\""));
    }
}

fn insert(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        headers.insert(name, value);
    }
}

/// Formats a [`SystemTime`] as an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`).
pub fn format_http_date(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    let weekday = weekday_name((days + 4).rem_euclid(7));

    format!(
        "{weekday}, {day:02} {} {year:04} {hour:02}:{minute:02}:{second:02} GMT",
        month_name(month)
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

fn weekday_name(index: i64) -> &'static str {
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    NAMES[index as usize % 7]
}

fn month_name(month: u32) -> &'static str {
    const NAMES: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    NAMES[(month.saturating_sub(1) as usize).min(11)]
}

impl fmt::Display for DeprecationInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::{DeprecationInfo, DeprecationRegistry, format_http_date};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn formats_an_imf_fixdate() {
        let time = UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(format_http_date(time), "Sun, 06 Nov 1994 08:49:37 GMT");
    }

    #[test]
    fn matches_dynamic_and_wildcard_routes() {
        let registry = DeprecationRegistry::new()
            .deprecate_route("/routes/:name", "Wed, 21 Oct 2026 07:28:00 GMT")
            .deprecate_route("/v1/*", "Wed, 21 Oct 2026 07:28:00 GMT");
        assert!(registry.find("/routes/dex").is_some());
        assert!(registry.find("/v1/quote").is_some());
        assert!(registry.find("/health").is_none());
    }

    #[test]
    fn builder_sets_standard_header_values() {
        let info = DeprecationInfo::new("/old")
            .with_deprecated_at("true")
            .with_sunset("Wed, 21 Oct 2026 07:28:00 GMT")
            .with_link("https://example.com/migrate")
            .with_message("use /new instead");
        assert_eq!(info.deprecated_at.as_deref(), Some("true"));
        assert_eq!(
            info.sunset.as_deref(),
            Some("Wed, 21 Oct 2026 07:28:00 GMT")
        );
    }
}
