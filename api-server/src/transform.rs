//! Route-level request/response transformation hooks (Issue #1753).
//!
//! A route can register a [`Transform`] whose `before` hook rewrites the
//! incoming request and whose `after` hook rewrites the outgoing response.
//! Hooks are asynchronous so they may read, rewrite and replace bodies —
//! which is what makes format conversion possible without touching handlers.
//!
//! The registry is keyed by route pattern and is shared through `AppState`.
//! Matching supports `*` (any suffix), `?` (one character) and literal
//! characters. Exact patterns take precedence over wildcard patterns.

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::State,
    http::{Request, Response},
    middleware::Next,
};
use dashmap::DashMap;
use std::sync::Arc;

/// Default cap used by [`read_request_body`] and [`read_response_body`].
pub const DEFAULT_MAX_TRANSFORM_BYTES: usize = 1024 * 1024;

/// A before/after hook pair that can be registered for a route pattern.
///
/// Both methods have a default no-op implementation, so implementations only
/// need to override the side they care about.
#[async_trait]
pub trait Transform: Send + Sync {
    /// Human-readable name, useful for diagnostics.
    fn name(&self) -> &str;

    /// Called before the handler. May mutate headers, URI and body.
    async fn before(&self, _req: &mut Request<Body>) {}

    /// Called after the handler, in reverse registration order. May mutate
    /// headers, status and body.
    async fn after(&self, _resp: &mut Response) {}
}

/// Thread-safe registry of route pattern -> transforms.
#[derive(Clone, Default)]
pub struct TransformRegistry {
    transforms: Arc<DashMap<String, Vec<Arc<dyn Transform>>>>,
}

impl TransformRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a transform for a route pattern. Registering the same
    /// pattern twice appends to the chain rather than replacing it.
    pub fn register(
        &self,
        pattern: impl Into<String>,
        transform: Arc<dyn Transform>,
    ) {
        self.transforms
            .entry(pattern.into())
            .or_default()
            .push(transform);
    }

    /// Number of route patterns with registered transforms.
    pub fn len(&self) -> usize {
        self.transforms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.transforms.is_empty()
    }

    /// Returns transforms whose pattern matches `path`, most specific first.
    pub fn matching(&self, path: &str) -> Vec<Arc<dyn Transform>> {
        let mut matched: Vec<(u8, usize, String, Arc<dyn Transform>)> = Vec::new();
        for entry in self.transforms.iter() {
            let pattern = entry.key();
            if pattern_matches(pattern, path) {
                let specificity = if pattern.contains('*') || pattern.contains('?') {
                    0
                } else {
                    1
                };
                for transform in entry.value() {
                    matched.push((
                        specificity,
                        pattern.len(),
                        pattern.clone(),
                        Arc::clone(transform),
                    ));
                }
            }
        }
        // Highest specificity first, then longest pattern, then a stable
        // alphabetical tie-breaker so hook order is deterministic.
        matched.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        matched.into_iter().map(|(_, _, _, t)| t).collect()
    }
}

/// Matches a pattern against a path. `*` matches any suffix, `?` matches any
/// single character; all other characters match literally. The algorithm is
/// linear in the length of the input and never backtracks exponentially.
fn pattern_matches(pattern: &str, path: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = path.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut after_star = 0usize;

    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            after_star = si;
            pi += 1;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            after_star += 1;
            si = after_star;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Reads and removes the request body so a hook can rewrite it.
pub async fn read_request_body(
    req: &mut Request<Body>,
    limit: usize,
) -> Result<Bytes, axum::Error> {
    let body = std::mem::replace(req.body_mut(), Body::empty());
    to_bytes(body, limit).await
}

/// Reads the response body without removing it, then restores it.
pub async fn read_response_body(
    resp: &mut Response,
    limit: usize,
) -> Result<Bytes, axum::Error> {
    let body = std::mem::replace(resp.body_mut(), Body::empty());
    let bytes = to_bytes(body, limit).await?;
    *resp.body_mut() = Body::from(bytes.clone());
    Ok(bytes)
}

/// Replaces the request body with transformed bytes.
pub fn set_request_body(req: &mut Request<Body>, bytes: Bytes) {
    *req.body_mut() = Body::from(bytes);
}

/// Replaces the response body with transformed bytes.
pub fn set_response_body(resp: &mut Response, bytes: Bytes) {
    *resp.body_mut() = Body::from(bytes);
}

/// Middleware that runs registered hooks around the handler.
pub async fn transform_middleware(
    State(state): State<crate::state::AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let matched = state.transforms.matching(&path);

    for transform in &matched {
        transform.before(&mut req).await;
    }
    let mut response = next.run(req).await;
    // Unwind in reverse order so nested transforms mirror the request chain.
    for transform in matched.iter().rev() {
        transform.after(&mut response).await;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse};

    struct HeaderTransform;

    #[async_trait]
    impl Transform for HeaderTransform {
        fn name(&self) -> &str {
            "header"
        }
        async fn before(&self, req: &mut Request<Body>) {
            req.headers_mut()
                .insert("x-before", "yes".parse().unwrap());
        }
        async fn after(&self, resp: &mut Response) {
            resp.headers_mut()
                .insert("x-after", "yes".parse().unwrap());
        }
    }

    struct BodyTransform;

    #[async_trait]
    impl Transform for BodyTransform {
        fn name(&self) -> &str {
            "body"
        }
        async fn before(&self, req: &mut Request<Body>) {
            let bytes = read_request_body(req, 1024).await.unwrap_or_default();
            let upper = String::from_utf8_lossy(&bytes).to_uppercase();
            set_request_body(req, Bytes::from(upper));
        }
        async fn after(&self, resp: &mut Response) {
            let bytes = read_response_body(resp, 1024).await.unwrap_or_default();
            let wrapped = format!("[{}]", String::from_utf8_lossy(&bytes));
            set_response_body(resp, Bytes::from(wrapped));
        }
    }

    #[test]
    fn pattern_matching_handles_wildcards() {
        assert!(pattern_matches("/api/*", "/api/users"));
        assert!(pattern_matches("/api/*", "/api/"));
        assert!(pattern_matches("/item/?", "/item/1"));
        assert!(!pattern_matches("/item/?", "/item/12"));
        assert!(pattern_matches("/exact", "/exact"));
        assert!(!pattern_matches("/exact", "/other"));
    }

    #[test]
    fn registry_matches_and_orders_transforms() {
        let registry = TransformRegistry::new();
        registry.register("/api/*", Arc::new(HeaderTransform));
        registry.register("/api/exact", Arc::new(BodyTransform));

        let matched = registry.matching("/api/exact");
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].name(), "body", "exact pattern must win");
        assert_eq!(matched[1].name(), "header");

        assert_eq!(registry.len(), 2);
        assert!(!registry.is_empty());
        assert!(registry.matching("/other").is_empty());
    }

    #[tokio::test]
    async fn hooks_mutate_request_and_response() {
        let transform = HeaderTransform;
        let mut req = Request::builder()
            .uri("/api/echo")
            .body(Body::empty())
            .unwrap();
        transform.before(&mut req).await;
        assert_eq!(req.headers()["x-before"], "yes");

        let mut resp = StatusCode::OK.into_response();
        transform.after(&mut resp).await;
        assert_eq!(resp.headers()["x-after"], "yes");
    }

    #[tokio::test]
    async fn body_hook_rewrites_request_and_response() {
        let transform = BodyTransform;

        let mut req = Request::builder()
            .uri("/api/echo")
            .body(Body::from("hello"))
            .unwrap();
        transform.before(&mut req).await;
        let bytes = to_bytes(req.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], b"HELLO");

        let mut resp = (StatusCode::OK, Body::from("hi")).into_response();
        transform.after(&mut resp).await;
        let bytes = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&bytes[..], b"[hi]");
    }
}
