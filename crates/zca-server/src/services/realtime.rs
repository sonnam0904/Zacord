//! Realtime fan-out hub — bridges the per-session `zca` listener to any number of HTTP
//! clients over Server-Sent Events.
//!
//! The message listener already persists every incoming message to SQLite
//! (`message_listener.rs`). Here we *also* publish a lightweight copy onto a process-wide
//! `tokio::sync::broadcast` channel so that connected UIs (the Zacord client) can render
//! messages the instant they arrive instead of polling. Persistence stays the source of
//! truth; this channel is a best-effort live feed (a slow/absent subscriber never blocks the
//! listener, and `broadcast` simply drops events for laggards).

use serde::Serialize;
use tokio::sync::broadcast;

/// One live event addressed to a specific session. `event` mirrors the SSE event name
/// (`"message"`, `"typing"`, `"seen"`, …); `data` is the raw Zalo envelope / payload.
#[derive(Clone, Debug, Serialize)]
pub struct RealtimeEvent {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub event: String,
    pub data: serde_json::Value,
}

/// Broadcast sender shared in `AppState`. Clone to publish; `subscribe()` for each SSE client.
pub type RealtimeTx = broadcast::Sender<RealtimeEvent>;

/// Create the hub. Capacity is the number of in-flight events a subscriber may fall behind
/// before it starts dropping (reported as `Lagged`); the UI reconciles via the REST history
/// endpoints, so a bounded buffer is fine.
pub fn channel() -> RealtimeTx {
    broadcast::channel(512).0
}
