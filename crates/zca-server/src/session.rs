//! The in-memory `sessions` registry plus the reconnect/cleanup orchestration —
//! ports the `sessions` Map and `reconnectSession` / `autoReconnectAllSessions` /
//! `cleanupSession` logic from `sessionController.js` and `utils.js`.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;
use tokio::time::{sleep, Duration};

use zca::context::Options;
use zca::{Credentials, Zalo, API};

use crate::config::Config;
use crate::models::StoredCredentials;
use crate::services::message_listener;
use crate::services::realtime::RealtimeTx;
use crate::services::store::Store;

/// One live session — the `{ zalo, api, qrCode }` object stored in the JS `sessions` Map.
pub struct Session {
    pub api: Arc<API>,
    /// Last QR data URL, if the session was created via QR (informational).
    pub qr_code: Option<String>,
}

impl Session {
    pub fn is_logged_in(&self) -> bool {
        self.api.is_logged_in()
    }
}

/// `sessions = new Map()` — id → session, behind an async RwLock.
pub type SessionRegistry = RwLock<HashMap<String, Arc<Session>>>;

/// Shared application state injected into every axum handler as `State<Arc<AppState>>`.
pub struct AppState {
    pub config: Config,
    pub sessions: SessionRegistry,
    pub store: Store,
    /// Process-wide live feed; the message listener publishes here, SSE clients subscribe.
    pub realtime: RealtimeTx,
    /// Trạng thái phân trang backfill theo session — CHIA SẺ giữa listener loop (xử lý trang) và
    /// handler `/backfill` (app chủ động xin bù khi khởi động phiên đang-live, lúc KHÔNG có reconnect
    /// → CipherKey không chạy → backfill không tự kích hoạt).
    pub backfill: tokio::sync::Mutex<HashMap<String, crate::services::message_listener::BackfillState>>,
}

impl AppState {
    pub async fn get_session(&self, session_id: &str) -> Option<Arc<Session>> {
        self.sessions.read().await.get(session_id).cloned()
    }

    pub async fn insert_session(&self, session_id: &str, session: Arc<Session>) {
        self.sessions.write().await.insert(session_id.to_string(), session);
    }

    pub async fn remove_session(&self, session_id: &str) -> bool {
        self.sessions.write().await.remove(session_id).is_some()
    }
}

/// Build the `Zalo` client with the same options the JS passed (`selfListen: true`).
/// (`imageMetadataGetter` is an upload-time concern handled inside the `zca` crate.)
pub(crate) fn new_zalo() -> Zalo {
    let mut opts = Options::default();
    opts.self_listen = true;
    Zalo::new(opts)
}

/// Snapshot the current (rotated) cookie/imei/userAgent out of a live context — the
/// JS `{ cookie: ctx.cookie.toJSON()?.cookies, imei, userAgent }`.
pub fn credentials_from_context(api: &API) -> StoredCredentials {
    let ctx = api.get_context();
    StoredCredentials {
        cookie: ctx.cookie.to_json_array(),
        imei: ctx.imei.clone(),
        user_agent: ctx.user_agent.clone(),
    }
}

/// `isTransientNetworkError` — don't discard credentials on a temporary network blip.
fn is_transient_network_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "econnreset", "etimedout", "econnrefused", "enotfound", "eai_again", "network",
        "socket hang up", "fetch failed", "timeout", "aborted",
    ]
    .iter()
    .any(|kw| m.contains(kw))
}

/// `reconnectSession(sessionId, credentials?)` — login with retry/backoff, register the
/// session, attach the realtime listener, and persist refreshed credentials on success.
pub async fn reconnect_session(
    state: Arc<AppState>,
    session_id: &str,
    credentials: Option<StoredCredentials>,
) -> bool {
    tracing::info!("Reconnecting session: {session_id}");

    let credentials = match credentials {
        Some(c) => c,
        None => {
            tracing::info!("No credentials provided, trying to get from storage...");
            match state.store.read_credentials(session_id).await {
                Some(c) => c,
                None => {
                    tracing::info!("No credentials found in storage for session: {session_id}");
                    return false;
                }
            }
        }
    };

    if !credentials.is_complete() {
        tracing::info!("Invalid credentials format for session: {session_id}");
        return false;
    }

    let max_retries = state.config.reconnect_max_retries.max(1);
    let base_delay = state.config.reconnect_retry_delay_ms;

    let mut api: Option<API> = None;
    let mut last_err = String::new();

    for attempt in 1..=max_retries {
        let zalo = new_zalo();
        let login_creds = Credentials {
            imei: credentials.imei.clone(),
            cookie: credentials.cookie.clone(),
            user_agent: credentials.user_agent.clone(),
            language: None,
        };
        match zalo.login(login_creds).await {
            Ok(a) => {
                api = Some(a);
                last_err.clear();
                break;
            }
            Err(e) => {
                last_err = e.to_string();
                tracing::info!(
                    "[Session {session_id}] Login attempt {attempt}/{max_retries} failed: {last_err}"
                );
                if attempt < max_retries {
                    let delay = base_delay * 2u64.pow(attempt - 1);
                    tracing::info!("[Session {session_id}] Retrying login in {}s...", delay / 1000);
                    sleep(Duration::from_millis(delay)).await;
                }
            }
        }
    }

    let api = match api {
        Some(a) => Arc::new(a),
        None => {
            tracing::info!("[Session {session_id}] All {max_retries} login attempts failed: {last_err}");
            if is_transient_network_error(&last_err) {
                tracing::info!(
                    "[Session {session_id}] Network error detected, keeping credentials for later reconnect"
                );
            } else {
                state.store.soft_delete_credentials(session_id).await;
                tracing::info!("Đã soft delete credentials lỗi cho session {session_id}");
            }
            return false;
        }
    };

    let session = Arc::new(Session { api: api.clone(), qr_code: None });
    state.insert_session(session_id, session).await;

    // Attach the realtime listener (with self as the reconnect callback).
    message_listener::setup_message_listener(state.clone(), api.clone(), session_id.to_string());

    // Persist freshly rotated credentials.
    if api.is_logged_in() {
        let fresh = credentials_from_context(&api);
        state.store.save_credentials(session_id, &fresh).await;
        tracing::info!("Updated credentials saved successfully");
    }

    tracing::info!("Session reconnected successfully: {session_id}");
    true
}

/// `autoReconnectAllSessions()` — reconnect every saved session on boot (from SQLite).
pub async fn auto_reconnect_all_sessions(state: Arc<AppState>) {
    tracing::info!("Starting auto reconnect for all saved sessions...");
    tracing::info!("Searching for credentials in SQLite...");

    let creds = state.store.find_all_active().await;
    tracing::info!("Found credentials count: {}", creds.len());
    if creds.is_empty() {
        tracing::info!("No credentials found, skipping auto reconnect");
        return;
    }
    for (session_id, c) in creds {
        tracing::info!("Processing credential for session: {session_id}");
        if c.is_complete() {
            tracing::info!("Found valid credentials for session: {session_id}");
            reconnect_session(state.clone(), &session_id, Some(c)).await;
        } else {
            tracing::info!("Invalid or incomplete credentials for session: {session_id}");
        }
    }

    tracing::info!("Auto reconnect completed");
}

/// `cleanupSession(sessionId, reason)` — stop the listener, soft-delete credentials, and
/// remove the session from the map. Used by the manual `DELETE /session/:id` path.
pub async fn cleanup_session(state: Arc<AppState>, session_id: &str, reason: &str) -> bool {
    tracing::info!("[Session {session_id}] Starting session cleanup ({reason})...");

    let session = match state.get_session(session_id).await {
        Some(s) => s,
        None => {
            tracing::info!("[Session {session_id}] Session not found");
            return false;
        }
    };

    // Stop listener.
    session.api.listener.stop();
    tracing::info!("[Session {session_id}] Listener stopped");

    // A manual cleanup soft-deletes the credentials so it won't auto-reconnect next boot.
    state.store.soft_delete_credentials(session_id).await;

    state.remove_session(session_id).await;
    tracing::info!("[Session {session_id}] Session removed from memory");
    tracing::info!("[Session {session_id}] Cleanup completed successfully");
    true
}
