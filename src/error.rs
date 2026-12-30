use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Canonical error codes returned in `{ "error": { "code", ... } }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidRequest,
    ValidationFailed,
    Unauthenticated,
    Forbidden,
    LimitReached,
    NotFound,
    Conflict,
    PayloadTooLarge,
    UnsupportedMediaType,
    RateLimited,
    PrinterOffline,
    AiUpstreamError,
    InternalError,
}

impl ErrorCode {
    pub const fn http_status(self) -> StatusCode {
        match self {
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::ValidationFailed => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::LimitReached => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::PrinterOffline => StatusCode::SERVICE_UNAVAILABLE,
            Self::AiUpstreamError => StatusCode::BAD_GATEWAY,
            Self::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::PrinterOffline | Self::AiUpstreamError | Self::InternalError
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("{0}")]
    InvalidRequest(String),

    #[error("{message}")]
    ValidationFailed {
        message: String,
        details: Option<Value>,
    },

    #[error("{0}")]
    Unauthenticated(String),

    #[error("{0}")]
    Forbidden(String),

    #[error("{message}")]
    LimitReached {
        message: String,
        details: Option<Value>,
    },

    #[error("Resource not found")]
    NotFound,

    #[error("{message}")]
    NotFoundWithMessage { message: String },

    #[error("{message}")]
    Conflict {
        message: String,
        details: Option<Value>,
    },

    #[error("Payload exceeds maximum size of {max_bytes} bytes")]
    PayloadTooLarge {
        max_bytes: usize,
        actual_bytes: Option<usize>,
    },

    #[error("{0}")]
    UnsupportedMediaType(String),

    #[error("{message}")]
    RateLimited {
        retry_after_secs: u64,
        message: String,
    },

    #[error("{0}")]
    PrinterOffline(String),

    #[error("{0}")]
    AiUpstreamError(String),

    #[error("{0}")]
    Internal(String),
}

impl CoreError {
    pub fn invalid_request(msg: impl Into<String>) -> Self {
        Self::InvalidRequest(msg.into())
    }

    pub fn validation(msg: impl Into<String>) -> Self {
        Self::ValidationFailed {
            message: msg.into(),
            details: None,
        }
    }

    pub fn validation_with_details(msg: impl Into<String>, details: Value) -> Self {
        Self::ValidationFailed {
            message: msg.into(),
            details: Some(details),
        }
    }

    pub fn unauthenticated(msg: impl Into<String>) -> Self {
        Self::Unauthenticated(msg.into())
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::Forbidden(msg.into())
    }

    pub fn limit_reached(msg: impl Into<String>, details: Option<Value>) -> Self {
        Self::LimitReached {
            message: msg.into(),
            details,
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFoundWithMessage {
            message: msg.into(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict {
            message: msg.into(),
            details: None,
        }
    }

    pub fn conflict_with_details(msg: impl Into<String>, details: Value) -> Self {
        Self::Conflict {
            message: msg.into(),
            details: Some(details),
        }
    }

    pub fn unsupported_media_type(msg: impl Into<String>) -> Self {
        Self::UnsupportedMediaType(msg.into())
    }

    pub fn rate_limited(retry_after_secs: u64, msg: impl Into<String>) -> Self {
        Self::RateLimited {
            retry_after_secs: retry_after_secs.max(1),
            message: msg.into(),
        }
    }

    pub fn printer_offline(msg: impl Into<String>) -> Self {
        Self::PrinterOffline(msg.into())
    }

    pub fn ai_upstream(msg: impl Into<String>) -> Self {
        Self::AiUpstreamError(msg.into())
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }

    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidRequest(_) => ErrorCode::InvalidRequest,
            Self::ValidationFailed { .. } => ErrorCode::ValidationFailed,
            Self::Unauthenticated(_) => ErrorCode::Unauthenticated,
            Self::Forbidden(_) => ErrorCode::Forbidden,
            Self::LimitReached { .. } => ErrorCode::LimitReached,
            Self::NotFound | Self::NotFoundWithMessage { .. } => ErrorCode::NotFound,
            Self::Conflict { .. } => ErrorCode::Conflict,
            Self::PayloadTooLarge { .. } => ErrorCode::PayloadTooLarge,
            Self::UnsupportedMediaType(_) => ErrorCode::UnsupportedMediaType,
            Self::RateLimited { .. } => ErrorCode::RateLimited,
            Self::PrinterOffline(_) => ErrorCode::PrinterOffline,
            Self::AiUpstreamError(_) => ErrorCode::AiUpstreamError,
            Self::Internal(_) => ErrorCode::InternalError,
        }
    }

    pub fn status_code(&self) -> StatusCode {
        self.code().http_status()
    }

    pub fn to_envelope(&self) -> ErrorEnvelope {
        let code = self.code();
        let details = match self {
            Self::ValidationFailed { details, .. }
            | Self::LimitReached { details, .. }
            | Self::Conflict { details, .. } => details.clone(),
            Self::PayloadTooLarge {
                max_bytes,
                actual_bytes,
            } => Some(serde_json::json!({
                "maxBytes": max_bytes,
                "actualBytes": actual_bytes,
            })),
            Self::RateLimited {
                retry_after_secs, ..
            } => Some(serde_json::json!({
                "retryAfterSeconds": retry_after_secs,
            })),
            _ => None,
        };
        ErrorEnvelope {
            error: ErrorBody {
                code,
                message: self.to_string(),
                retryable: code.retryable(),
                details,
            },
        }
    }
}

impl IntoResponse for CoreError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let retry_after = match &self {
            Self::RateLimited {
                retry_after_secs, ..
            } => Some(*retry_after_secs),
            _ => None,
        };
        let body = serde_json::to_vec(&self.to_envelope())
            .unwrap_or_else(|_| br#"{"error":{"code":"INTERNAL_ERROR","message":"Serialization failed","retryable":true,"details":null}}"#.to_vec());

        let mut resp = Response::new(axum::body::Body::from(body));
        *resp.status_mut() = status;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(secs) = retry_after {
            if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
        }
        resp
    }
}
