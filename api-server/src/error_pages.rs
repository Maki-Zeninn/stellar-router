use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};

use crate::state::AppState;
use crate::types::{ErrorCode, ErrorResponse};

/// A custom error page: a zero-argument factory that produces the response
/// for a given HTTP status code.
pub type CustomErrorPage = Arc<dyn Fn() -> Response + Send + Sync>;

/// Registry of custom response bodies keyed by HTTP status code.
pub struct CustomErrorPages {
    pages: Mutex<HashMap<StatusCode, CustomErrorPage>>,
}

impl CustomErrorPages {
    pub fn new() -> Self {
        Self {
            pages: Mutex::new(HashMap::new()),
        }
    }

    /// Registers a custom page for `status`.
    pub fn set(&self, status: StatusCode, page: CustomErrorPage) {
        if let Ok(mut pages) = self.pages.lock() {
            pages.insert(status, page);
        }
    }

    /// Returns the registered page for `status`, if any.
    pub fn get(&self, status: StatusCode) -> Option<CustomErrorPage> {
        self.pages
            .lock()
            .ok()
            .and_then(|pages| pages.get(&status).cloned())
    }
}

/// Builds the standard JSON `ErrorResponse` as a custom page for `status`.
///
/// This is the default page installed for 404 and 500 so clients get the
/// same branded JSON body whether the status comes from a handler or from
/// the custom error page middleware.
pub fn json_error_page(
    status: StatusCode,
    code: ErrorCode,
    message: impl Into<String>,
) -> CustomErrorPage {
    let message = message.into();
    Arc::new(move || {
        let body = Json(ErrorResponse::new(code.clone(), message.clone()));
        (status, body).into_response()
    })
}

/// Middleware that swaps in a registered custom page for any response
/// whose status code has a custom page.
pub async fn custom_error_page_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let response = next.run(req).await;
    let status = response.status();
    if let Some(page) = state.custom_error_pages.get(status) {
        return page();
    }
    response
}
