use std::fmt;

/// A user-facing failure with a stable API classification.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Ambiguous(String),
    #[error("{0}")]
    Unavailable(String),
    /// A transport or remote-service failure that a later attempt can retry.
    #[error("{0}")]
    Transient(String),
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
}

impl Error {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::Busy(message.into())
    }

    pub fn ambiguous(message: impl Into<String>) -> Self {
        Self::Ambiguous(message.into())
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(message.into())
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self::Transient(message.into())
    }

    pub fn internal(message: impl fmt::Display) -> Self {
        Self::Internal(message.to_string())
    }

    /// Whether a later attempt can succeed without changing the request.
    ///
    /// HTTP failures are classified where the request is made: transport and
    /// remote-service failures become `Transient`, while request construction,
    /// redirect policy, status, and response decoding failures stay permanent.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_))
    }

    /// Stable machine-readable classification used in JSON error bodies.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid_request",
            Self::NotFound(_) => "not_found",
            Self::Conflict(_) => "conflict",
            Self::Busy(_) => "busy",
            Self::Ambiguous(_) => "ambiguous",
            Self::Unavailable(_) => "unavailable",
            Self::Transient(_) => "transient",
            Self::Internal(_) | Self::Io(_) | Self::Database(_) | Self::Json(_) | Self::Http(_) => {
                "internal"
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
