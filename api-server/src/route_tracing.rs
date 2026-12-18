//! Distributed tracing for route requests (Issue #1748).
//!
//! Every request gets a `route_match` span. The span carries the matched route
//! pattern, HTTP method, response status, and - when the caller supplied a
//! W3C `traceparent` header - the upstream trace/span identifiers. This is the
//! shape expected by `tracing-opentelemetry`, so wiring an OpenTelemetry layer
//! later only needs an exporter; the instrumentation already exists.

use axum::{
    body::Body,
    http::{header, HeaderValue, Request},
    middleware::Next,
    response::Response,
};
use tracing::{info_span, Instrument, Span};

/// Name of the span created for every route request.
pub const ROUTE_SPAN_NAME: &str = "route_match";

/// Parsed W3C trace context from an incoming `traceparent` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub parent_span_id: String,
    pub sampled: bool,
}

impl TraceContext {
    /// Parses the W3C `traceparent` format:
    /// `version-trace_id-parent_span_id-flags`.
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('-');
        let version = parts.next()?;
        let trace_id = parts.next()?;
        let parent_span_id = parts.next()?;
        let flags = parts.next()?;
        if parts.next().is_some() {
            return None;
        }

        if version.len() != 2
            || trace_id.len() != 32
            || parent_span_id.len() != 16
            || flags.len() != 2
            || !version.chars().all(|c| c.is_ascii_hexdigit())
            || !trace_id.chars().all(|c| c.is_ascii_hexdigit())
            || !parent_span_id.chars().all(|c| c.is_ascii_hexdigit())
            || !flags.chars().all(|c| c.is_ascii_hexdigit())
        {
            return None;
        }

        // All-zero IDs are explicitly invalid in the W3C specification.
        if trace_id.chars().all(|c| c == '0') || parent_span_id.chars().all(|c| c == '0') {
            return None;
        }

        let sampled = u8::from_str_radix(flags, 16).ok()? & 0x01 == 1;
        Some(Self {
            trace_id: trace_id.to_ascii_lowercase(),
            parent_span_id: parent_span_id.to_ascii_lowercase(),
            sampled,
        })
    }

    /// Parses a `traceparent` header value.
    pub fn from_header(value: &HeaderValue) -> Option<Self> {
        value.to_str().ok().and_then(Self::parse)
    }
}

/// Returns the route pattern used for tracing and circuit-breaker keys.
///
/// Axum does not expose the matched route to middleware, so this mirrors the
/// patterns registered in `build_app`.
pub(crate) fn route_pattern(path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    match path {
        "/health" => "/health".to_string(),
        "/ready" => "/ready".to_string(),
        "/simulate" => "/simulate".to_string(),
        "/routes" => "/routes".to_string(),
        "/ws" => "/ws".to_string(),
        "/openapi.json" => "/openapi.json".to_string(),
        _ if path.starts_with("/routes/") => "/routes/{name}".to_string(),
        _ if path.starts_with("/docs") => "/docs/{tail}".to_string(),
        other => other.to_string(),
    }
}

/// Middleware that opens a `route_match` span and records the response status.
pub async fn route_tracing_middleware(req: Request<Body>, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let pattern = route_pattern(&path);
    let trace_context = req
        .headers()
        .get("traceparent")
        .and_then(TraceContext::from_header);

    let span = info_span!(
        "route_match",
        otel_name = %pattern,
        otel_kind = "server",
        http_method = %method,
        http_route = %pattern,
        route_path = %path,
        http_status_code = tracing::field::Empty,
        trace_id = tracing::field::Empty,
        parent_span_id = tracing::field::Empty,
        trace_sampled = tracing::field::Empty,
    );

    if let Some(context) = &trace_context {
        record_trace_context(&span, context);
    }

    let mut response = next.run(req).instrument(span.clone()).await;
    span.record("http_status_code", response.status().as_u16());

    if let Some(context) = &trace_context {
        if let Ok(value) = HeaderValue::from_str(&context.trace_id) {
            response.headers_mut().insert("x-trace-id", value);
        }
    }

    response
}

fn record_trace_context(span: &Span, context: &TraceContext) {
    span.record("trace_id", context.trace_id.as_str());
    span.record("parent_span_id", context.parent_span_id.as_str());
    span.record("trace_sampled", context.sampled);
}

/// Builds the same span used by [`route_tracing_middleware`]. Exposed so
/// handlers or tests can create child spans with the route attributes.
pub fn route_span(method: &axum::http::Method, path: &str) -> Span {
    let pattern = route_pattern(path);
    info_span!(
        "route_match",
        otel_name = %pattern,
        otel_kind = "server",
        http_method = %method,
        http_route = %pattern,
        route_path = %path,
        http_status_code = tracing::field::Empty,
    )
}

/// Adds a response header indicating the trace identifier, if any.
pub fn attach_trace_header(response: &mut Response, context: &TraceContext) {
    if let Ok(value) = HeaderValue::from_str(&context.trace_id) {
        response.headers_mut().insert("x-trace-id", value);
    }
}

/// Returns the standard W3C trace-context header name.
pub fn traceparent_header() -> header::HeaderName {
    header::HeaderName::from_static("traceparent")
}

#[cfg(test)]
mod tests {
    use super::{TraceContext, route_pattern};

    #[test]
    fn parses_valid_traceparent() {
        let context =
            TraceContext::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
                .unwrap();
        assert_eq!(context.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(context.parent_span_id, "00f067aa0ba902b7");
        assert!(context.sampled);
    }

    #[test]
    fn rejects_malformed_traceparent() {
        assert!(TraceContext::parse("not-a-traceparent").is_none());
        assert!(TraceContext::parse("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_none());
    }

    #[test]
    fn maps_dynamic_routes_to_patterns() {
        assert_eq!(route_pattern("/routes/dex"), "/routes/{name}");
        assert_eq!(route_pattern("/health"), "/health");
        assert_eq!(route_pattern("/unknown"), "/unknown");
    }
}
