//! HMAC authentication middleware for data endpoints.

use std::time::Instant;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header::CONTENT_LENGTH};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hiraeth_fetch::hmac::{SIGNATURE_HEADER, TIMESTAMP_HEADER};
use hiraeth_fetch::http::new_request_id;
use serde_json::json;

use crate::error::ApiError;
use crate::logging::log_event;
use crate::state::AppState;

/// Request correlation id attached by the middleware.
#[derive(Debug, Clone)]
pub struct RequestId(pub String);

const REQUEST_ID_HEADER: &str = "x-request-id";

/// Reject unsigned, stale, or incorrectly signed data requests.
///
/// Fail closed: when no token is configured, every request through this
/// middleware is rejected even if it carries headers. The body is capped
/// before HMAC verification so an unauthenticated caller cannot buffer an
/// unbounded payload.
pub async fn require_hmac(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let started = Instant::now();
    let request_id = new_request_id();
    let method = request.method().clone();
    let path = request.uri().path().to_string();

    match authenticate(&state, request, &request_id).await {
        Ok(request) => {
            let response = next.run(request).await;
            log_event(
                "info",
                "fetchd.request",
                &[
                    ("method", json!(method.as_str())),
                    ("path", json!(path)),
                    ("status", json!(response.status().as_u16())),
                    ("duration_ms", json!(started.elapsed().as_millis() as u64)),
                    ("request_id", json!(request_id)),
                ],
            );
            with_request_id(response, &request_id)
        }
        Err(error) => {
            log_event(
                "warn",
                "fetchd.request",
                &[
                    ("method", json!(method.as_str())),
                    ("path", json!(path)),
                    ("status", json!(error.status.as_u16())),
                    ("duration_ms", json!(started.elapsed().as_millis() as u64)),
                    ("request_id", json!(request_id)),
                    ("error_code", json!(error.code_str())),
                ],
            );
            with_request_id(error.into_response(), &request_id)
        }
    }
}

async fn authenticate(
    state: &AppState,
    request: Request,
    request_id: &str,
) -> Result<Request, ApiError> {
    let Some(authenticator) = state.authenticator() else {
        return Err(ApiError::unauthorized(
            "request signing is not configured; all data requests are rejected",
        ));
    };

    let (mut parts, body) = request.into_parts();
    let declared = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    if declared.is_some_and(|length| length > state.max_request_bytes) {
        return Err(ApiError::too_large("request body is too large"));
    }

    let bytes = to_bytes(body, state.max_request_bytes)
        .await
        .map_err(|_| ApiError::too_large("request body is too large or unreadable"))?;

    let timestamp = parts
        .headers
        .get(TIMESTAMP_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let signature = parts
        .headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");

    authenticator
        .verify_now(timestamp, signature, &bytes)
        .map_err(|_| ApiError::unauthorized("request signature is missing or invalid"))?;

    parts.extensions.insert(RequestId(request_id.to_string()));
    Ok(Request::from_parts(parts, Body::from(bytes)))
}

fn with_request_id(mut response: Response, request_id: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    response
}
