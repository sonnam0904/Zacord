//! Credential value type consumed by the login/reconnect flow.
//!
//! Persistence lives in SQLite (`services::store`), so this is just the in-memory shape that
//! `readCredentials` returns — the cookie array + imei + userAgent needed to log back in.

use serde_json::Value;

/// The minimal shape consumed by login/reconnect (`readCredentials` return value).
#[derive(Debug, Clone)]
pub struct StoredCredentials {
    pub cookie: Vec<Value>,
    pub imei: String,
    pub user_agent: String,
}

impl StoredCredentials {
    /// JS: `credentials.cookie && credentials.imei && credentials.userAgent`.
    pub fn is_complete(&self) -> bool {
        !self.cookie.is_empty() && !self.imei.is_empty() && !self.user_agent.is_empty()
    }
}
