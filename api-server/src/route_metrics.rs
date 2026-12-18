//! Prometheus metrics for HTTP routes (Issue #1728).
//!
//! `route_metrics_middleware` records, for every request, a request count and
//! a duration histogram labelled by method, route and status. `GET /metrics`
//! serves them in the Prometheus text exposition format.
//!
//! The `route` label is the matched route pattern (e.g. `/routes/:name`), not
//! the raw path, so a client cannot create unbounded label values by varying
//! the path; requests that match no route are labelled `unmatched`.

use std::{fmt::Write, sync::Arc, time::Instant};

use axum::{
    body::Body,
    extract::{MatchedPath, State},
    http::{header, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use dashmap::DashMap;

/// Upper bounds, in seconds, of the request-duration histogram buckets.
pub const DURATION_BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Label value for requests that did not match any registered route.
pub const UNMATCHED_ROUTE: &str = "unmatched";

#[derive(Debug, Default, Clone)]
struct Histogram {
    /// Cumulative count per bucket in `DURATION_BUCKETS`.
    buckets: [u64; DURATION_BUCKETS.len()],
    sum: f64,
    count: u64,
}

impl Histogram {
    fn observe(&mut self, seconds: f64) {
        for (bucket, upper) in self.buckets.iter_mut().zip(DURATION_BUCKETS) {
            if seconds <= upper {
                *bucket += 1;
            }
        }
        self.sum += seconds;
        self.count += 1;
    }
}

/// Request counts and durations per route.
#[derive(Debug, Default)]
pub struct RouteMetrics {
    /// `(method, route, status)` → requests.
    requests: DashMap<(String, String, u16), u64>,
    /// `(method, route)` → duration histogram.
    durations: DashMap<(String, String), Histogram>,
}

impl RouteMetrics {
    /// Record one finished request.
    pub fn record(&self, method: &str, route: &str, status: u16, seconds: f64) {
        *self
            .requests
            .entry((method.to_string(), route.to_string(), status))
            .or_insert(0) += 1;
        self.durations
            .entry((method.to_string(), route.to_string()))
            .or_default()
            .observe(seconds);
    }

    /// Render every metric in the Prometheus text exposition format, sorted
    /// so the output is stable.
    pub fn render(&self) -> String {
        let mut out = String::new();

        let mut requests: Vec<_> = self
            .requests
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();
        requests.sort();
        out.push_str(
            "# HELP http_requests_total Total HTTP requests by method, route and status.\n",
        );
        out.push_str("# TYPE http_requests_total counter\n");
        for ((method, route, status), count) in requests {
            let _ = writeln!(
                out,
                "http_requests_total{{method=\"{}\",route=\"{}\",status=\"{}\"}} {}",
                escape(&method),
                escape(&route),
                status,
                count
            );
        }

        let mut durations: Vec<_> = self
            .durations
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        durations.sort_by(|a, b| a.0.cmp(&b.0));
        out.push_str(
            "# HELP http_request_duration_seconds HTTP request duration by method and route.\n",
        );
        out.push_str("# TYPE http_request_duration_seconds histogram\n");
        for ((method, route), histogram) in durations {
            let labels = format!(
                "method=\"{}\",route=\"{}\"",
                escape(&method),
                escape(&route)
            );
            for (upper, count) in DURATION_BUCKETS.iter().zip(histogram.buckets) {
                let _ = writeln!(
                    out,
                    "http_request_duration_seconds_bucket{{{labels},le=\"{upper}\"}} {count}"
                );
            }
            let _ = writeln!(
                out,
                "http_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {}",
                histogram.count
            );
            let _ = writeln!(
                out,
                "http_request_duration_seconds_sum{{{labels}}} {}",
                histogram.sum
            );
            let _ = writeln!(
                out,
                "http_request_duration_seconds_count{{{labels}}} {}",
                histogram.count
            );
        }

        out
    }
}

/// Escape a label value as the text format requires (`\`, `"` and newline).
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Records the request count and duration of every request it wraps.
pub async fn route_metrics_middleware(
    State(metrics): State<Arc<RouteMetrics>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let method = req.method().as_str().to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| UNMATCHED_ROUTE.to_string());
    let started = Instant::now();

    let response = next.run(req).await;

    metrics.record(
        &method,
        &route,
        response.status().as_u16(),
        started.elapsed().as_secs_f64(),
    );
    response
}

/// `GET /metrics`: the route metrics in the Prometheus text format.
pub async fn metrics_handler(State(metrics): State<Arc<RouteMetrics>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics.render(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_requests_by_method_route_and_status() {
        let metrics = RouteMetrics::default();
        metrics.record("GET", "/health", 200, 0.001);
        metrics.record("GET", "/health", 200, 0.002);
        metrics.record("POST", "/simulate", 429, 0.003);

        let text = metrics.render();
        assert!(text.contains("# TYPE http_requests_total counter"));
        assert!(
            text.contains("http_requests_total{method=\"GET\",route=\"/health\",status=\"200\"} 2")
        );
        assert!(text
            .contains("http_requests_total{method=\"POST\",route=\"/simulate\",status=\"429\"} 1"));
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let metrics = RouteMetrics::default();
        metrics.record("GET", "/routes", 200, 0.02);
        metrics.record("GET", "/routes", 200, 3.0);

        let text = metrics.render();
        let labels = "method=\"GET\",route=\"/routes\"";
        assert!(text.contains(&format!(
            "http_request_duration_seconds_bucket{{{labels},le=\"0.01\"}} 0"
        )));
        assert!(text.contains(&format!(
            "http_request_duration_seconds_bucket{{{labels},le=\"0.025\"}} 1"
        )));
        assert!(text.contains(&format!(
            "http_request_duration_seconds_bucket{{{labels},le=\"5\"}} 2"
        )));
        assert!(text.contains(&format!(
            "http_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} 2"
        )));
        assert!(text.contains(&format!(
            "http_request_duration_seconds_count{{{labels}}} 2"
        )));
    }

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
