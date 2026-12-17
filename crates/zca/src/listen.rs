//! Realtime websocket listener — port of `src/apis/listen.ts`.
//!
//! The JS `Listener` extends an EventEmitter. Here it drives a tokio task that owns the websocket
//! and publishes [`ListenerEvent`]s on a `broadcast` channel. Outgoing frames (ping,
//! requestOldMessages, sync triggers) go through an mpsc channel to the writer half.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::context::Context;
use crate::crypto;
use crate::http::make_url;
use crate::login::now_ms;
use crate::models::{self, ThreadType};

/// Close reasons (subset mirrored from `CloseReason`).
#[derive(Debug, Clone, Copy)]
pub enum CloseReason {
    ManualClosure = 1000,
    AbnormalClosure = 1006,
    DuplicateConnection = 3000,
    KickConnection = 3003,
}

/// Events published by the listener. Named variants carry the common realtime events; the long
/// tail (reaction, undo, typing, seen/delivered, friend/group events, upload) is delivered via
/// [`ListenerEvent::Other`] keyed by the JS event name so the app's generic handlers still fire.
#[derive(Debug, Clone)]
pub enum ListenerEvent {
    Connected,
    Disconnected { code: i64, reason: String },
    Closed { code: i64, reason: String },
    Error(String),
    Message(Value),
    /// Một trang hàng đợi offline (cmd 510/511). `more` = server còn trang kế; `last_action_id` =
    /// con trỏ để xin trang kế (và để LƯU LẠI, lần kết nối sau xin tiếp từ đó).
    OldMessages { messages: Vec<Value>, thread_type: ThreadType, more: bool, last_action_id: Option<String> },
    CipherKey(String),
    SyncEvent(Value),
    Raw(Value),
    /// `event` is the JS event name ("reaction", "undo", "typing", "group_event", ...).
    Other { event: String, data: Value },
}

/// The listener. Cheap to clone the handles via `Arc`; `start`/`stop` manage the task.
pub struct Listener {
    ctx: Arc<Context>,
    urls: Vec<String>,
    tx: broadcast::Sender<ListenerEvent>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    out_rx: Mutex<Option<mpsc::UnboundedReceiver<Vec<u8>>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    id: Arc<AtomicU64>,
}

impl Listener {
    pub fn new(ctx: Arc<Context>, urls: Vec<String>) -> Self {
        let (tx, _) = broadcast::channel(1024);
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        Self {
            ctx,
            urls,
            tx,
            out_tx,
            out_rx: Mutex::new(Some(out_rx)),
            task: Mutex::new(None),
            id: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Subscribe to the event bus.
    pub fn subscribe(&self) -> broadcast::Receiver<ListenerEvent> {
        self.tx.subscribe()
    }

    /// `start()` — connect and run the read/ping loop in a background task.
    pub fn start(&self) {
        if self.task.lock().unwrap().is_some() {
            return;
        }
        let Some(first) = self.urls.first().cloned() else {
            let _ = self.tx.send(ListenerEvent::Error("no ws url".into()));
            return;
        };
        let url = match make_url(&self.ctx, &first, &[("t", now_ms().to_string())], true) {
            Ok(u) => u,
            Err(e) => {
                let _ = self.tx.send(ListenerEvent::Error(e.to_string()));
                return;
            }
        };

        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        let out_rx = self.out_rx.lock().unwrap().take();
        let out_tx = self.out_tx.clone();
        let id = self.id.clone();

        let handle = tokio::spawn(async move {
            if let Err(e) = run_connection(ctx, url, tx.clone(), out_rx, out_tx, id).await {
                let _ = tx.send(ListenerEvent::Error(e.to_string()));
                let _ = tx.send(ListenerEvent::Closed { code: 1006, reason: e.to_string() });
            }
        });
        *self.task.lock().unwrap() = Some(handle);
    }

    /// `stop()` — abort the connection task.
    pub fn stop(&self) {
        if let Some(h) = self.task.lock().unwrap().take() {
            h.abort();
        }
    }

    /// Encode + queue a frame (header + JSON data). Mirrors `sendWs`.
    fn send_ws(&self, version: u8, cmd: u16, sub_cmd: u8, mut data: Value, require_id: bool) {
        if require_id {
            let n = self.id.fetch_add(1, Ordering::SeqCst);
            data["req_id"] = json!(format!("req_{n}"));
        }
        let frame = encode_frame(version, cmd, sub_cmd, &data);
        let _ = self.out_tx.send(frame);
    }

    /// `requestOldMessages` — hàng đợi tin OFFLINE (cmd 510 user / 511 group).
    ///
    /// Giao thức (RE từ Zalo PC `doGetOffline`/`onGotOffline`): con trỏ là **actionId**, KHÔNG phải
    /// msgId. Gửi `lastId` = actionId cuối đã xử lý (PC mặc định `1` khi chưa có) → server trả các tin
    /// SAU mốc đó theo thứ tự tăng dần, kèm `more` + `lastActionId`; trang kế gửi `first:false` +
    /// `lastId` = `lastActionId` vừa nhận. `lastId: null` khiến server trả lại ĐẦU hàng đợi (tin cũ
    /// nhất còn giữ) chứ không phải tin mới nhất.
    pub fn request_old_messages(&self, thread_type: ThreadType, last_action_id: Option<&str>, first: bool) {
        let cmd = if thread_type == ThreadType::User { 510 } else { 511 };
        let last_id = match last_action_id {
            Some(id) if !id.is_empty() => json!(id),
            _ => json!(1),
        };
        self.send_ws(1, cmd, 1, json!({ "first": first, "lastId": last_id, "preIds": [] }), true);
    }

    /// `requestMessageSync(data)` — mobile sync trigger (cmd 590). Returns the reqId.
    pub fn request_message_sync(&self, data: Value) -> String {
        let n = self.id.fetch_add(1, Ordering::SeqCst);
        let req_id = format!("sync_{n}");
        self.send_ws(1, 590, 0, json!({ "reqId": req_id, "data": data }), false);
        req_id
    }

    /// `requestOldReactions(threadType, lastId)` (cmd 610/611). Hàng đợi trả từ CŨ NHẤT khi
    /// `last_id = None`; xin trang kế bằng `lastActionId` của trang trước (giống 510/511).
    pub fn request_old_reactions(&self, thread_type: ThreadType, last_id: Option<&str>) {
        let cmd = if thread_type == ThreadType::User { 610 } else { 611 };
        let (first, last) = match last_id {
            Some(id) if !id.is_empty() => (false, json!(id)),
            _ => (true, Value::Null),
        };
        self.send_ws(1, cmd, 1, json!({ "first": first, "lastId": last, "preIds": [] }), true);
    }
}

/// Bóc `more` + `lastActionId` của một trang hàng đợi offline (số hoặc chuỗi đều nhận).
fn offline_cursor(payload: &Value) -> (bool, Option<String>) {
    let more = match payload.get("more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s == "1" || s == "true",
        _ => false,
    };
    let last = match payload.get("lastActionId") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    (more, last)
}

/// Build the 4-byte header + UTF-8 JSON body: `[version, cmdLo, cmdHi, subCmd] + json`.
fn encode_frame(version: u8, cmd: u16, sub_cmd: u8, data: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(data).unwrap_or_default();
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(version);
    out.push((cmd & 0xff) as u8);
    out.push((cmd >> 8) as u8);
    out.push(sub_cmd);
    out.extend_from_slice(&body);
    out
}

/// Parse `[version, cmd(u16 LE @1), subCmd @3]`.
fn get_header(buf: &[u8]) -> Option<(u8, u16, u8)> {
    if buf.len() < 4 {
        return None;
    }
    let version = buf[0];
    let cmd = u16::from_le_bytes([buf[1], buf[2]]);
    let sub_cmd = buf[3];
    Some((version, cmd, sub_cmd))
}

/// Chu kỳ gửi PING mức websocket (server trả PONG → watchdog biết kết nối còn sống).
const WS_PING_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// Chu kỳ kiểm tra của watchdog.
const WATCHDOG_EVERY: std::time::Duration = std::time::Duration::from_secs(5);
/// Không nhận được frame nào (kể cả PONG) quá lâu → coi như socket chết.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(100);
/// Đồng hồ thực nhảy hơn mức này giữa 2 lần kiểm tra (5s) → máy vừa ngủ dậy.
const SLEEP_JUMP: std::time::Duration = std::time::Duration::from_secs(45);

async fn run_connection(
    ctx: Arc<Context>,
    url: String,
    tx: broadcast::Sender<ListenerEvent>,
    out_rx: Option<mpsc::UnboundedReceiver<Vec<u8>>>,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    _id: Arc<AtomicU64>,
) -> crate::errors::Result<()> {
    // Build the upgrade request with Zalo's headers.
    let mut request = url
        .into_client_request()
        .map_err(|e| crate::errors::Error::Other(format!("ws request: {e}")))?;
    {
        let headers = request.headers_mut();
        let cookie = ctx.cookie.cookie_header_for_host("chat.zalo.me");
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        headers.insert("origin", HeaderValue::from_static("https://chat.zalo.me"));
        headers.insert("accept-encoding", HeaderValue::from_static("gzip, deflate, br"));
        headers.insert("accept-language", HeaderValue::from_static("en-US,en;q=0.9"));
        headers.insert("cache-control", HeaderValue::from_static("no-cache"));
        if let Ok(v) = HeaderValue::from_str(&ctx.user_agent) {
            headers.insert("user-agent", v);
        }
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            headers.insert("cookie", v);
        }
    }

    let (ws, _resp) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| crate::errors::Error::Other(format!("ws connect: {e}")))?;
    let (mut writer, mut reader) = ws.split();
    let _ = tx.send(ListenerEvent::Connected);

    // Writer task: drain the outgoing frame channel.
    let mut out_rx = out_rx.ok_or_else(|| crate::errors::Error::Other("listener already started".into()))?;
    // Kèm PING mức websocket định kỳ: server bắt buộc trả PONG → luôn có frame về, nhờ đó watchdog
    // bên dưới phân biệt được "tài khoản im lặng" với "kết nối đã chết".
    let writer_task = tokio::spawn(async move {
        let mut ws_ping = tokio::time::interval(WS_PING_EVERY);
        ws_ping.tick().await; // tick đầu trả về ngay
        loop {
            let sent = tokio::select! {
                frame = out_rx.recv() => match frame {
                    Some(frame) => writer.send(WsMessage::Binary(frame)).await,
                    None => break,
                },
                _ = ws_ping.tick() => writer.send(WsMessage::Ping(Vec::new())).await,
            };
            if sent.is_err() {
                break;
            }
        }
    });

    // Ping interval, enabled after cipher_key.
    let ping_interval_ms = ctx
        .socket_settings()
        .and_then(|s| s.get("ping_interval"))
        .and_then(|v| v.as_i64())
        .unwrap_or(60_000)
        .max(1_000) as u64;
    let mut ping_timer: Option<tokio::task::JoinHandle<()>> = None;
    let mut cipher_key: Option<String> = None;

    // Watchdog: socket có thể CHẾT ÂM THẦM (máy ngủ/đổi mạng → TCP half-open, không ai gửi Close) —
    // khi đó `reader.next()` treo vĩnh viễn và tin nhắn ngừng về. Phát hiện bằng: (1) quá lâu không nhận
    // được frame nào (kể cả PONG), (2) đồng hồ thực nhảy vọt (máy vừa thức dậy từ suspend — đồng hồ
    // monotonic của tokio đứng yên lúc ngủ nên chỉ (1) thì phải chờ thêm cả phút), (3) tác vụ ghi đã chết.
    // Rồi phát `Closed` để tầng trên reconnect.
    let mut last_rx = tokio::time::Instant::now();
    let mut last_wall = std::time::SystemTime::now();
    let mut watchdog = tokio::time::interval(WATCHDOG_EVERY);
    let dead = |reason: &str| {
        let _ = tx.send(ListenerEvent::Error(reason.to_string()));
        let _ = tx.send(ListenerEvent::Closed { code: 1006, reason: reason.to_string() });
    };

    loop {
        let msg = tokio::select! {
            msg = reader.next() => msg,
            _ = watchdog.tick() => {
                let wall = std::time::SystemTime::now();
                let wall_gap = wall.duration_since(last_wall).unwrap_or_default();
                last_wall = wall;
                if wall_gap > SLEEP_JUMP {
                    dead(&format!("system resumed after {}s asleep — socket stale", wall_gap.as_secs()));
                    break;
                }
                if last_rx.elapsed() > IDLE_TIMEOUT {
                    dead(&format!("no data from server for {}s — socket dead", last_rx.elapsed().as_secs()));
                    break;
                }
                if writer_task.is_finished() {
                    dead("websocket writer stopped — socket dead");
                    break;
                }
                continue;
            }
        };
        let Some(msg) = msg else {
            // Stream kết thúc không kèm Close frame → vẫn phải báo để reconnect.
            dead("websocket stream ended");
            break;
        };
        last_rx = tokio::time::Instant::now();
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                // Lỗi ĐỌC socket (vd "Connection timed out") = kết nối CHẾT, vòng lặp sắp thoát →
                // phải phát CẢ `Closed` để tầng trên kích hoạt reconnect (giống nhánh lỗi connect +
                // nhánh nhận Close frame). Nếu chỉ phát `Error`, listener chết âm thầm không hồi phục.
                let _ = tx.send(ListenerEvent::Error(e.to_string()));
                let _ = tx.send(ListenerEvent::Closed { code: 1006, reason: e.to_string() });
                break;
            }
        };

        let data = match msg {
            WsMessage::Binary(b) => b,
            WsMessage::Close(frame) => {
                let (code, reason) = frame
                    .map(|f| (u16::from(f.code) as i64, f.reason.to_string()))
                    .unwrap_or((1006, String::new()));
                let _ = tx.send(ListenerEvent::Disconnected { code, reason: reason.clone() });
                let _ = tx.send(ListenerEvent::Closed { code, reason });
                break;
            }
            _ => continue,
        };

        let Some((version, cmd, sub_cmd)) = get_header(&data) else { continue };
        let body = &data[4..];
        if body.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let _ = tx.send(ListenerEvent::Raw(json!({
            "version": version, "cmd": cmd, "subCmd": sub_cmd, "parsed": parsed,
        })));

        if let Err(e) = dispatch(
            &ctx,
            version,
            cmd,
            sub_cmd,
            &parsed,
            &mut cipher_key,
            &tx,
            &out_tx,
            &mut ping_timer,
            ping_interval_ms,
        ) {
            let _ = tx.send(ListenerEvent::Error(e.to_string()));
        }
    }

    if let Some(t) = ping_timer.take() {
        t.abort();
    }
    writer_task.abort();
    Ok(())
}

/// Decode an encrypted event payload (`{data, encrypt}`) and return the inner `.data`.
fn decode_event(parsed: &Value, cipher_key: Option<&str>) -> crate::errors::Result<Value> {
    let data = parsed.get("data").and_then(|d| d.as_str()).unwrap_or("");
    let encrypt = parsed.get("encrypt").and_then(|e| e.as_i64()).unwrap_or(0);
    let decoded = crypto::decode_event_data(data, encrypt, cipher_key)?;
    Ok(decoded.get("data").cloned().unwrap_or(Value::Null))
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    ctx: &Arc<Context>,
    version: u8,
    cmd: u16,
    sub_cmd: u8,
    parsed: &Value,
    cipher_key: &mut Option<String>,
    tx: &broadcast::Sender<ListenerEvent>,
    out_tx: &mpsc::UnboundedSender<Vec<u8>>,
    ping_timer: &mut Option<tokio::task::JoinHandle<()>>,
    ping_interval_ms: u64,
) -> crate::errors::Result<()> {
    let uid = &ctx.uid;
    let self_listen = ctx.options.self_listen;
    let ck = cipher_key.as_deref();

    // cipher_key handshake (v1/cmd1/sub1 with "key").
    if version == 1 && cmd == 1 && sub_cmd == 1 {
        if let Some(key) = parsed.get("key").and_then(|k| k.as_str()) {
            *cipher_key = Some(key.to_string());
            let _ = tx.send(ListenerEvent::CipherKey(key.to_string()));
            if let Some(t) = ping_timer.take() {
                t.abort();
            }
            let out = out_tx.clone();
            *ping_timer = Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(ping_interval_ms));
                loop {
                    interval.tick().await;
                    let frame = encode_frame(1, 2, 1, &json!({ "eventId": now_ms() }));
                    if out.send(frame).is_err() {
                        break;
                    }
                }
            }));
        }
        return Ok(());
    }

    // User messages (501 / 551).
    if version == 1 && (cmd == 501 || cmd == 551) && sub_cmd == 0 {
        let payload = decode_event(parsed, ck)?;
        for m in user_msgs(&payload) {
            emit_message_or_undo(uid, m.clone(), false, self_listen, tx);
        }
        return Ok(());
    }

    // Group messages (521).
    if version == 1 && cmd == 521 && sub_cmd == 0 {
        let payload = decode_event(parsed, ck)?;
        if let Some(msgs) = payload.get("groupMsgs").and_then(|m| m.as_array()) {
            for m in msgs {
                emit_message_or_undo(uid, m.clone(), true, self_listen, tx);
            }
        }
        return Ok(());
    }

    // Controls (601): uploads, group/friend events, and the sync control plane.
    if version == 1 && cmd == 601 && sub_cmd == 0 {
        let payload = decode_event(parsed, ck)?;
        if let Some(controls) = payload.get("controls").and_then(|c| c.as_array()) {
            for control in controls {
                let content = control.get("content").cloned().unwrap_or(Value::Null);
                let act_type = content.get("act_type").and_then(|a| a.as_str()).unwrap_or("");
                let act = content.get("act").and_then(|a| a.as_str()).unwrap_or("");
                match act_type {
                    "file_done" => {
                        let data = json!({
                            "fileUrl": content.get("data").and_then(|d| d.get("url")).cloned().unwrap_or(Value::Null),
                            "fileId": content.get("fileId").cloned().unwrap_or(Value::Null),
                        });
                        let _ = tx.send(ListenerEvent::Other { event: "upload_attachment".into(), data });
                    }
                    "group" if act != "join_reject" => {
                        let _ = tx.send(ListenerEvent::Other { event: "group_event".into(), data: content });
                    }
                    "fr" if act != "req" => {
                        let _ = tx.send(ListenerEvent::Other { event: "friend_event".into(), data: content });
                    }
                    "group" | "fr" => { /* ignored duplicate (join_reject / req) */ }
                    // Incoming voice/video call signaling (act: request/ringring/answer/cancel/
                    // endcall/reject/busy). The media itself is handled by the native ZRTC layer.
                    "voip" => {
                        let _ = tx.send(ListenerEvent::Other { event: "call".into(), data: content });
                    }
                    _ => {
                        // Sync control plane (syncmsgmb / transfer_sync2 / transfer_msg ...).
                        let _ = tx.send(ListenerEvent::SyncEvent(content));
                    }
                }
            }
        }
        return Ok(());
    }

    // Reactions (612 realtime).
    if cmd == 612 {
        let payload = decode_event(parsed, ck)?;
        for (key, is_group) in [("reacts", false), ("reactGroups", true)] {
            if let Some(arr) = payload.get(key).and_then(|r| r.as_array()) {
                for r in arr {
                    let mut r = r.clone();
                    if let Some(c) = r.get("content").and_then(|c| c.as_str()) {
                        if let Ok(v) = serde_json::from_str::<Value>(c) {
                            r["content"] = v;
                        }
                    }
                    let reaction = models::reaction(uid, r, is_group);
                    if reaction.get("isSelf").and_then(|s| s.as_bool()).unwrap_or(false) && !self_listen {
                        continue;
                    }
                    let _ = tx.send(ListenerEvent::Other { event: "reaction".into(), data: reaction });
                }
            }
        }
        return Ok(());
    }

    // Old reactions (610 / 611).
    if cmd == 610 || cmd == 611 {
        let payload = decode_event(parsed, ck)?;
        let is_group = cmd == 611;
        let key = if is_group { "reactGroups" } else { "reacts" };
        let raw: Vec<Value> = payload.get(key).and_then(|r| r.as_array()).cloned().unwrap_or_default();
        let (more, mut last_action_id) = offline_cursor(&payload);
        // Không có lastActionId ở gốc → lấy actionId lớn nhất trong trang.
        if last_action_id.is_none() {
            last_action_id = raw
                .iter()
                .filter_map(|r| match r.get("actionId") {
                    Some(Value::String(s)) => s.parse::<i64>().ok(),
                    Some(Value::Number(n)) => n.as_i64(),
                    _ => None,
                })
                .max()
                .map(|n| n.to_string());
        }
        let reacts: Vec<Value> = raw.into_iter().map(|r| models::reaction(uid, r, is_group)).collect();
        let keys: Vec<String> = payload.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
        let _ = tx.send(ListenerEvent::Other {
            event: "old_reactions".into(),
            data: json!({
                "reactions": reacts,
                "isGroup": is_group,
                "more": more,
                "lastActionId": last_action_id,
                "payloadKeys": keys,
            }),
        });
        return Ok(());
    }

    // Old messages backlog (510 user / 511 group, subCmd 1).
    if cmd == 510 && sub_cmd == 1 {
        let payload = decode_event(parsed, ck)?;
        let messages: Vec<Value> = user_msgs(&payload).map(|m| models::user_message(uid, m.clone())).collect();
        let (more, last_action_id) = offline_cursor(&payload);
        let _ = tx.send(ListenerEvent::OldMessages { messages, thread_type: ThreadType::User, more, last_action_id });
        return Ok(());
    }
    if cmd == 511 && sub_cmd == 1 {
        let payload = decode_event(parsed, ck)?;
        let messages: Vec<Value> = payload
            .get("groupMsgs")
            .and_then(|m| m.as_array())
            .map(|a| a.iter().map(|m| models::group_message(uid, m.clone())).collect())
            .unwrap_or_default();
        let (more, last_action_id) = offline_cursor(&payload);
        let _ = tx.send(ListenerEvent::OldMessages { messages, thread_type: ThreadType::Group, more, last_action_id });
        return Ok(());
    }

    // Typing (602).
    if cmd == 602 && sub_cmd == 0 {
        let payload = decode_event(parsed, ck)?;
        if let Some(actions) = payload.get("actions").and_then(|a| a.as_array()) {
            for action in actions {
                if action.get("act_type").and_then(|a| a.as_str()) == Some("typing") {
                    if let Some(d) = action.get("data").and_then(|d| d.as_str()) {
                        if let Ok(v) = serde_json::from_str::<Value>(&format!("{{{d}}}")) {
                            let _ = tx.send(ListenerEvent::Other { event: "typing".into(), data: v });
                        }
                    }
                }
            }
        }
        return Ok(());
    }

    // Seen / delivered (502 user, 522 group).
    if (cmd == 502 || cmd == 522) && sub_cmd == 0 {
        let payload = decode_event(parsed, ck)?;
        if let Some(d) = payload.get("delivereds").filter(|d| d.as_array().map(|a| !a.is_empty()).unwrap_or(false)) {
            let _ = tx.send(ListenerEvent::Other { event: "delivered_messages".into(), data: d.clone() });
        }
        let seen_key = if cmd == 522 { "groupSeens" } else { "seens" };
        if let Some(s) = payload.get(seen_key).filter(|s| s.as_array().map(|a| !a.is_empty()).unwrap_or(false)) {
            let _ = tx.send(ListenerEvent::Other { event: "seen_messages".into(), data: s.clone() });
        }
        return Ok(());
    }

    // Duplicate connection (3000) — ask the socket to close.
    if version == 1 && cmd == 3000 && sub_cmd == 0 {
        let _ = tx.send(ListenerEvent::Closed {
            code: CloseReason::DuplicateConnection as i64,
            reason: "Another connection is opened".into(),
        });
    }

    Ok(())
}

/// Emit a `Message` or an `undo` Other, applying the self-listen filter.
fn emit_message_or_undo(
    uid: &str,
    raw: Value,
    is_group: bool,
    self_listen: bool,
    tx: &broadcast::Sender<ListenerEvent>,
) {
    let is_undo = raw
        .get("content")
        .map(|c| c.is_object() && c.get("deleteMsg").is_some())
        .unwrap_or(false);

    if is_undo {
        let u = models::undo(uid, raw, is_group);
        if u.get("isSelf").and_then(|s| s.as_bool()).unwrap_or(false) && !self_listen {
            return;
        }
        let _ = tx.send(ListenerEvent::Other { event: "undo".into(), data: u });
    } else {
        let m = if is_group {
            models::group_message(uid, raw)
        } else {
            models::user_message(uid, raw)
        };
        if m.get("isSelf").and_then(|s| s.as_bool()).unwrap_or(false) && !self_listen {
            return;
        }
        let _ = tx.send(ListenerEvent::Message(m));
    }
}

/// Mảng tin 1-1 trong payload: `msgs` (cá nhân) + `pageMsgs` (Official Account — Zalo PC xử lý y như
/// `msgs`, xem `_decryptMsgE2ee`). Thiếu `pageMsgs` → tin OA (cả nhận lẫn tự gửi) không bao giờ hiện.
const USER_MSG_KEYS: &[&str] = &["msgs", "pageMsgs"];

fn user_msgs(payload: &Value) -> impl Iterator<Item = &Value> {
    USER_MSG_KEYS
        .iter()
        .filter_map(|k| payload.get(*k).and_then(Value::as_array))
        .flatten()
}
