//! Error types — port of `src/Errors/*`.

use std::fmt;

/// Mirrors `ZaloApiError` (message + optional Zalo error code).
#[derive(Debug, Clone)]
pub struct ZaloApiError {
    pub message: String,
    pub code: Option<i64>,
}

impl ZaloApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: None }
    }
    pub fn with_code(message: impl Into<String>, code: i64) -> Self {
        Self { message: message.into(), code: Some(code) }
    }
}

impl fmt::Display for ZaloApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            Some(c) => write!(f, "ZaloApiError({}): {}", c, self.message),
            None => write!(f, "ZaloApiError: {}", self.message),
        }
    }
}

impl std::error::Error for ZaloApiError {}

/// Crate-wide error. Most fallible paths surface a [`ZaloApiError`]; the other
/// variants wrap transport/parse failures the JS version handled via `try/catch`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Api(#[from] ZaloApiError),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("url error: {0}")]
    Url(#[from] url::ParseError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("{0}")]
    Other(String),
}

impl Error {
    pub fn msg(m: impl Into<String>) -> Self {
        Error::Api(ZaloApiError::new(m))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
