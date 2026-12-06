//! Typed HTTP error envelope compatible with the sidecar client.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hiraeth_fetch::adapters::AdapterError;
use hiraeth_fetch::http::FetchError;
use hiraeth_fetch::manifest::ManifestError;
use hiraeth_fetch::obscura::ObscuraError;
use hiraeth_fetch::scrape::ScrapeError;
use serde_json::json;

/// Stable error codes for the fetch service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Unauthorized,
    InvalidRequest,
    BlockedTarget,
    TooLarge,
    FetchFailed,
    InternalError,
}

impl ErrorCode {
    /// Stable machine string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::InvalidRequest => "invalid_request",
            Self::BlockedTarget => "blocked_target",
            Self::TooLarge => "too_large",
            Self::FetchFailed => "fetch_failed",
            Self::InternalError => "internal_error",
        }
    }
}

/// One typed API failure.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub message: String,
}

impl ApiError {
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: ErrorCode::Unauthorized,
            message: message.into(),
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: ErrorCode::InvalidRequest,
            message: message.into(),
        }
    }

    pub fn blocked_target(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: ErrorCode::BlockedTarget,
            message: message.into(),
        }
    }

    pub fn too_large(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: ErrorCode::TooLarge,
            message: message.into(),
        }
    }

    pub fn fetch_failed(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            code: ErrorCode::FetchFailed,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: ErrorCode::InternalError,
            message: message.into(),
        }
    }

    pub fn not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: ErrorCode::InvalidRequest,
            message: "route not found".to_string(),
        }
    }

    pub fn code_str(&self) -> &'static str {
        self.code.as_str()
    }

    /// Map a manifest lookup/validation failure.
    pub fn from_manifest(error: ManifestError) -> Self {
        Self::invalid_request(error.to_string())
    }

    /// Map an adapter failure.
    pub fn from_adapter(error: AdapterError) -> Self {
        match error {
            AdapterError::Fetch(error) => Self::from_fetch(error),
            AdapterError::Unsupported(kind) => Self::invalid_request(format!(
                "provider adapter is not implemented: {}",
                kind.as_str()
            )),
            AdapterError::Manifest(message) => Self::invalid_request(message),
            AdapterError::Schema(_) | AdapterError::Parse(_) => {
                Self::fetch_failed("provider response could not be parsed")
            }
        }
    }

    /// Map a bounded fetch failure.
    pub fn from_fetch(error: FetchError) -> Self {
        match error {
            FetchError::Policy(_) => Self::blocked_target("target is not permitted"),
            FetchError::TooLarge { .. } => {
                Self::too_large("provider response exceeded the body cap")
            }
            FetchError::HttpStatus(status) => {
                Self::fetch_failed(format!("provider returned HTTP {status}"))
            }
            FetchError::ContentTypeNotAllowed(_) | FetchError::MissingContentType => {
                Self::fetch_failed("provider returned an unsupported content type")
            }
            FetchError::RedirectLimit | FetchError::MissingRedirectLocation => {
                Self::fetch_failed("provider redirect chain was rejected")
            }
            _ => Self::fetch_failed("provider fetch failed"),
        }
    }

    /// Map a scrape/detail failure.
    pub fn from_scrape(error: ScrapeError) -> Self {
        match error {
            ScrapeError::Manifest(message) => Self::invalid_request(message),
            ScrapeError::NotScrape(_) => {
                Self::invalid_request("provider is not declared as scrape-mode")
            }
            ScrapeError::Obscura(error) => Self::from_obscura(error),
            ScrapeError::Html(_) => Self::fetch_failed("scrape output could not be parsed"),
            ScrapeError::Policy(_) => Self::blocked_target("target is not permitted"),
            ScrapeError::Registry(error) => Self::from_manifest(error),
        }
    }

    fn from_obscura(error: ObscuraError) -> Self {
        match error {
            ObscuraError::Policy(_) => Self::blocked_target("target is not permitted"),
            ObscuraError::TooLarge { .. } => Self::too_large("scrape output exceeded the body cap"),
            ObscuraError::NotConfigured => Self::fetch_failed("obscura is not configured"),
            ObscuraError::BinaryMissing(_) => Self::fetch_failed("obscura binary is missing"),
            ObscuraError::Timeout { .. } => Self::fetch_failed("obscura navigation timed out"),
            ObscuraError::Empty => Self::fetch_failed("obscura returned an empty document"),
            _ => Self::fetch_failed("obscura fetch failed"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "detail": {
                "code": self.code.as_str(),
                "message": self.message,
            }
        }));
        (self.status, body).into_response()
    }
}
