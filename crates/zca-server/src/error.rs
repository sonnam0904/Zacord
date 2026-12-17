//! App error → axum response mapping, plus small JSON-response helpers that let the
//! route handlers reproduce the exact status/body shapes of the Express controllers.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

/// Build a JSON response with an explicit status code (the Express `res.status(x).json(y)`).
pub fn json_status(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// `res.status(404).json({ error })`.
pub fn not_found(msg: &str) -> Response {
    json_status(StatusCode::NOT_FOUND, json!({ "error": msg }))
}

/// `res.status(401).json({ error })`. (Kept for parity; handlers currently inline 401s.)
#[allow(dead_code)]
pub fn unauthorized(msg: &str) -> Response {
    json_status(StatusCode::UNAUTHORIZED, json!({ "error": msg }))
}

/// `res.status(400).json({ error })`.
pub fn bad_request(msg: &str) -> Response {
    json_status(StatusCode::BAD_REQUEST, json!({ "error": msg }))
}

/// `res.status(500).json({ error })`.
pub fn internal(msg: &str) -> Response {
    json_status(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": msg }))
}

/// Top-level app error. Handlers mostly build responses directly, but `?` on an
/// unexpected internal failure lands here as a 500 `{ error }`, matching the JS
/// `catch (error) { res.status(500).json({ error: error.message }) }` fallback.
#[allow(dead_code)]
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    Internal(String),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            AppError::Internal(msg) => internal(&msg),
        }
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        AppError::Internal(e.to_string())
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(e: rusqlite::Error) -> Self {
        AppError::Internal(e.to_string())
    }
}

/// Extract the optional Zalo error code from a `zca` error (mirrors `error.code` in JS,
/// used by `findUserByPhone` (216) and `undoMessage`).
pub fn zca_error_code(e: &zca::errors::Error) -> Option<i64> {
    match e {
        zca::errors::Error::Api(api) => api.code,
        _ => None,
    }
}
