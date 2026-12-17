//! `zca` — a Rust port of the `zca-js` unofficial Zalo client.
//!
//! Layout mirrors the TypeScript source:
//!   - [`crypto`], [`cookies`], [`http`], [`context`] — the shared protocol foundation.
//!   - [`login`] / [`login_qr`] — the two login flows.
//!   - [`listen`] — the realtime websocket listener.
//!   - [`zalo`] — the `Zalo` entry point and the `API` registry (endpoint methods in `apis`).
//!   - [`sync`] — the "Đồng bộ tin nhắn" mobile-backup message sync.
//!   - [`models`] — enums + message-reshaping helpers.

pub mod apis;
pub mod context;
pub mod cookies;
pub mod crypto;
pub mod errors;
pub mod http;
pub mod listen;
pub mod login;
pub mod login_qr;
pub mod models;
pub mod sync;
pub mod zalo;

pub use context::{Context, Options};
pub use errors::{Error, Result, ZaloApiError};
pub use login_qr::{QrCallback, QrEvent, QrResult};
pub use models::ThreadType;
pub use zalo::{Credentials, API, Zalo};
