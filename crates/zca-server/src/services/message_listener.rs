//! Realtime listener wiring — port of `setupMessageListener` (`api/utils.js`).
//!
//! Subscribes to the `zca` listener's broadcast stream and persists every message (realtime
//! + offline backfill) into SQLite. It drives the offline-backlog pull on `cipher_key`, and
//! the closed/disconnection recovery with a reconnect attempt. The original Kafka publish is
//! gone — messages are the thing we keep, and they live in SQLite.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::sleep;

use zca::listen::ListenerEvent;
use zca::models::ThreadType;
use zca::API;

use crate::session::{self, AppState};

/// `setupMessageListener(api, sessionId, onReconnect)` — starts the listener and spawns
/// the event-forwarding loop.
pub fn setup_message_listener(state: Arc<AppState>, api: Arc<API>, session_id: String) {
    tracing::info!("Bắt đầu lắng nghe tin nhắn cho session {session_id}");

    // Nạp sẵn danh bạ + nhóm (tên/avatar) để UI resolve tên ngay sau khi đăng nhập; phát SSE
    // `directory` khi xong để client tải lại /conversations.
    crate::services::directory::populate_directory(
        state.store.clone(),
        api.clone(),
        api.get_context().uid.clone(),
        state.realtime.clone(),
        session_id.clone(),
    );

    let mut rx = api.listener.subscribe();
    api.listener.start();

    tokio::spawn(async move {
        let uid = api.get_context().uid.clone();

        loop {
            match rx.recv().await {
                Ok(event) => {
                    if handle_event(&state, &api, &session_id, &uid, event).await {
                        // `closed` handler asked us to stop this loop.
                        break;
                    }
                }
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!("[Session {session_id}] Listener lagged, dropped {n} events");
                }
                Err(RecvError::Closed) => {
                    tracing::info!("[Session {session_id}] Listener channel closed");
                    break;
                }
            }
        }
    });
}

/// `v != null ? String(v) : ""` — số cũng stringify (id thường là số lớn dạng string/number).
fn value_to_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Số trang hàng đợi offline tối đa mỗi loại (user/group) cho MỘT đợt — chặn vòng lặp vô hạn nếu
/// server cứ báo `more`. 50 tin/trang → 600 trang ≈ 30.000 tin, đủ cho nghỉ nhiều ngày ở nhóm đông.
const BACKFILL_MAX_PAGES: u32 = 600;
/// Một chuỗi phân trang không nhận thêm trang nào quá mốc này coi như đã chết (cho phép đợt mới).
const BACKFILL_STALL_MS: i64 = 30_000;

/// Trạng thái phân trang của MỘT hàng đợi (user hoặc group).
#[derive(Default)]
struct QueueState {
    pages: u32,       // số trang đã xin trong đợt này
    cursor: String,   // actionId đã gửi ở yêu cầu gần nhất (chống xin lặp không tiến)
    active: bool,     // đang có chuỗi phân trang chạy
    last_at: i64,     // thời điểm (ms) gửi yêu cầu gần nhất
    received: usize,  // tổng tin nhận trong đợt (để log)
}

/// Trạng thái backfill theo session (chia sẻ trong `AppState.backfill`).
#[derive(Default)]
pub struct BackfillState {
    user: QueueState,
    group: QueueState,
}

impl BackfillState {
    fn queue(&mut self, thread_type: ThreadType) -> &mut QueueState {
        if thread_type == ThreadType::User { &mut self.user } else { &mut self.group }
    }
}

/// Khoá `meta` lưu actionId cuối đã xử lý của một hàng đợi offline — BỀN qua các lần chạy, để lần
/// kết nối sau xin tiếp đúng từ chỗ đã dừng (như `pollId[...].lastId` của Zalo PC).
/// Con trỏ hàng đợi offline lưu theo TÀI KHOẢN (uid): đăng xuất rồi quét QR lại (phiên mới) vẫn bù
/// tiếp từ chỗ cũ thay vì kéo lại từ đầu. Khoá cũ theo session (`legacy_cursor_key`) chỉ còn để đọc.
fn cursor_key(uid: &str, thread_type: ThreadType) -> String {
    let queue = if thread_type == ThreadType::User { "510" } else { "511" };
    format!("offline_last_action:uid:{uid}:{queue}")
}

fn legacy_cursor_key(session_id: &str, thread_type: ThreadType) -> String {
    let queue = if thread_type == ThreadType::User { "510" } else { "511" };
    format!("offline_last_action:{session_id}:{queue}")
}

/// Nếu tin mới nhất đã cũ hơn mốc này → coi như có GIÁN ĐOẠN → chạy bù lịch sử nhóm qua REST.
const GAP_THRESHOLD_MS: i64 = 10 * 60 * 1000; // 10 phút
/// Số nhóm tối đa bù mỗi lần (ưu tiên nhóm hoạt động gần đây) + giãn cách để tránh 429.
const GROUP_HISTORY_MAX: usize = 50;
const GROUP_HISTORY_DELAY_MS: u64 = 500;

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Bù lịch sử nhóm qua REST (getGroupChatHistory) MẶC ĐỊNH TẮT: endpoint `/api/group/history` của
/// zca-js hiện trả 404 (Zalo đã đổi). Bật lại bằng env `ZCA_GROUP_HISTORY_BACKFILL=1` KHI tìm được
/// endpoint đúng (cần capture traffic Zalo PC thật).
pub fn group_history_enabled() -> bool {
    std::env::var("ZCA_GROUP_HISTORY_BACKFILL").map(|v| v == "1").unwrap_or(false)
}

/// Khởi động một đợt bù tin offline cho user+group: xin hàng đợi offline của Zalo TỪ actionId cuối
/// đã lưu (lần đầu chưa có → từ đầu hàng đợi), rồi `handle_event` đi tiếp từng trang cho tới khi
/// server báo hết (`more=false`). Dùng chung cho CipherKey (reconnect) và handler `/backfill`.
/// Một hàng đợi đang chạy dở thì KHÔNG khởi động chồng (CipherKey và app thường gọi sát nhau).
/// Trả `floor_ts` (ts mới nhất đã có) để nơi gọi quyết định có chạy bù lịch sử nhóm hay không.
pub async fn start_backfill(state: &Arc<AppState>, api: &Arc<API>, session_id: &str) -> i64 {
    let uid = api.get_context().uid.clone();
    let floor = state.store.newest_message_ts(&uid).await;
    let now = now_ms();
    for thread_type in [ThreadType::User, ThreadType::Group] {
        let saved = state
            .store
            .meta_get(&cursor_key(&uid, thread_type))
            .or_else(|| state.store.meta_get(&legacy_cursor_key(session_id, thread_type)));
        {
            let mut map = state.backfill.lock().await;
            let q = map.entry(session_id.to_string()).or_default().queue(thread_type);
            if q.active && now - q.last_at < BACKFILL_STALL_MS {
                tracing::info!("[Session {session_id}] Backfill (type={thread_type:?}) đang chạy — bỏ qua yêu cầu trùng");
                continue;
            }
            *q = QueueState { pages: 1, cursor: saved.clone().unwrap_or_default(), active: true, last_at: now, received: 0 };
        }
        tracing::info!(
            "[Session {session_id}] Bắt đầu backfill (type={thread_type:?}) từ actionId={}",
            saved.as_deref().unwrap_or("<đầu hàng đợi>")
        );
        api.listener.request_old_messages(thread_type, saved.as_deref(), true);
        // Bù luôn cảm xúc đã lỡ trong lúc offline (sự kiện `old_reactions` → bảng reactions, tự
        // phân trang tới hết hàng đợi).
        reaction_pages().lock().unwrap().remove(&(session_id.to_string(), thread_type == ThreadType::Group));
        api.listener.request_old_reactions(thread_type, None);
    }
    floor
}

/// Bù LỊCH SỬ NHÓM qua REST cho các nhóm đã biết (ưu tiên hoạt động gần đây), rate-limit để tránh
/// 429. Đây là nguồn DUY NHẤT lấy lại được tin nhóm đã lỡ khi server offline lâu.
pub async fn sync_group_histories(state: Arc<AppState>, api: Arc<API>, session_id: String) {
    let uid = api.get_context().uid.clone();
    let groups = state.store.group_conv_ids(&uid).await;
    let total = groups.len().min(GROUP_HISTORY_MAX);
    tracing::info!("[Session {session_id}] Bù lịch sử nhóm: {total} nhóm (getGroupChatHistory)...");
    let mut touched = 0usize;
    for grid in groups.into_iter().take(GROUP_HISTORY_MAX) {
        match api.get_group_chat_history(&grid, 50).await {
            Ok(data) => {
                // `data` có thể là object {groupMsgs:[...]} hoặc CHUỖI JSON.
                let obj = match data.as_str() {
                    Some(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                    None => data,
                };
                if let Some(arr) = obj.get("groupMsgs").and_then(|v| v.as_array()) {
                    if !arr.is_empty() {
                        let envelopes: Vec<Value> =
                            arr.iter().map(|m| zca::models::group_message(&uid, m.clone())).collect();
                        state.store.upsert_zalo_messages(&uid, &session_id, &envelopes, true).await;
                        for m in &envelopes {
                            crate::services::directory::note_sender_from_message(&state.store, m).await;
                        }
                        touched += 1;
                    }
                }
            }
            Err(e) => tracing::warn!("[Session {session_id}] getGroupChatHistory {grid} lỗi: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(GROUP_HISTORY_DELAY_MS)).await;
    }
    tracing::info!("[Session {session_id}] Bù lịch sử nhóm xong ({touched} nhóm có dữ liệu).");
    if touched > 0 {
        let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
            session_id: session_id.clone(),
            event: "resync".to_string(),
            data: json!({ "reason": "group_history" }),
        });
    }
}

/// Cursor (msgId cũ nhất) + ts nhỏ nhất của một trang backlog — để quyết định có xin trang kế không.
fn oldest_of_page(messages: &[Value]) -> (String, i64) {
    let mut oldest_id = String::new();
    let mut min_ts = i64::MAX;
    for m in messages {
        let d = m.get("data");
        let ts = d.and_then(|d| d.get("ts")).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0);
        if ts < min_ts {
            min_ts = ts;
            oldest_id = d
                .and_then(|d| d.get("msgId"))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
        }
    }
    if min_ts == i64::MAX {
        min_ts = 0;
    }
    (oldest_id, min_ts)
}

/// Handle a single event. Returns `true` when the forwarding loop should terminate.
/// Lưu một envelope tin (shape listener: {type, threadId, data:{…}}) vào SQLite rồi đẩy realtime
/// "message" cho client SSE — cùng shape chuẩn hoá với GET /messages.
pub(crate) async fn persist_and_publish(state: &Arc<AppState>, uid: &str, session_id: &str, msg: Value) {
    state
        .store
        .upsert_zalo_messages(uid, session_id, std::slice::from_ref(&msg), false)
        .await;
    // Best-effort: ghi tên người gửi từ dName (nếu có) để nhóm hiện tên ngay.
    crate::services::directory::note_sender_from_message(&state.store, &msg).await;
    // Best-effort live fan-out to connected SSE clients (Err = no subscribers). Publish
    // the SAME normalized camelCase shape as GET /messages so clients have one parser;
    // fall back to the raw envelope if the message isn't persistable (shouldn't happen here).
    let mut data = crate::services::store::normalize_envelope(&msg, uid, session_id)
        .unwrap_or(msg);
    // Enrich name/avatar người gửi (cùng shape /messages) để UI hiện tên ngay realtime.
    if let Value::Object(map) = &mut data {
        if let Some(from) = map.get("fromId").and_then(Value::as_str) {
            let from = from.to_string();
            if let Some((name, avatar)) = state.store.resolve_profile(&from).await {
                map.insert("name".into(), json!(name));
                map.insert("avatar".into(), json!(avatar));
            }
            map.insert("colorId".into(), json!(state.store.canonical_uid(&from).await));
        }
    }
    let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
        session_id: session_id.to_string(),
        event: "message".to_string(),
        data,
    });
}

/// Tên hiển thị của `id` trong sự kiện nhóm: "Bạn" nếu là chính tài khoản; dName trong
/// `updateMembers`; tên đã cache trong store; cuối cùng là "Một thành viên".
async fn member_name(state: &Arc<AppState>, uid: &str, id: &str, members: &[Value]) -> String {
    if id == uid {
        return "Bạn".into();
    }
    if let Some(name) = members
        .iter()
        .find(|m| value_to_str(m.get("id")) == id)
        .map(|m| value_to_str(m.get("dName")))
        .filter(|n| !n.is_empty())
    {
        return name;
    }
    match state.store.resolve_profile(id).await {
        Some((name, _)) if !name.is_empty() => name,
        _ => "Một thành viên".into(),
    }
}

/// Dựng envelope tin hệ thống `group.event` từ control `act_type=group` (xem zca-js GroupEvent).
/// None với các act không liên quan tới thành viên (pin/board/setting…) hoặc thiếu dữ liệu.
async fn group_event_message(state: &Arc<AppState>, uid: &str, content: &Value) -> Option<Value> {
    let act = content.get("act").and_then(Value::as_str).unwrap_or("");
    // `data` có thể là chuỗi JSON hoặc object.
    let data = match content.get("data") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok()?,
        Some(v) => v.clone(),
        None => return None,
    };
    let group_id = value_to_str(data.get("groupId"));
    if group_id.is_empty() {
        return None;
    }
    let members: Vec<Value> = data.get("updateMembers").and_then(Value::as_array).cloned().unwrap_or_default();
    let member_ids: Vec<String> = members.iter().map(|m| value_to_str(m.get("id"))).filter(|s| !s.is_empty()).collect();
    if member_ids.is_empty() {
        return None;
    }
    let mut names = Vec::new();
    for id in &member_ids {
        names.push(member_name(state, uid, id, &members).await);
    }
    let who = names.join(", ");
    let source_id = value_to_str(data.get("sourceId"));
    let by_other = !source_id.is_empty() && !member_ids.contains(&source_id);
    let source = if by_other { member_name(state, uid, &source_id, &members).await } else { String::new() };

    let text = match act {
        "join" if by_other => format!("{source} đã thêm {who} vào nhóm"),
        "join" => format!("{who} đã tham gia nhóm"),
        "leave" => format!("{who} đã rời nhóm"),
        "remove_member" if by_other => format!("{source} đã xoá {who} khỏi nhóm"),
        "remove_member" => format!("{who} đã bị xoá khỏi nhóm"),
        "block_member" if by_other => format!("{source} đã chặn {who} khỏi nhóm"),
        "block_member" => format!("{who} đã bị chặn khỏi nhóm"),
        "add_admin" if by_other => format!("{source} đã bổ nhiệm {who} làm phó nhóm"),
        "add_admin" => format!("{who} đã trở thành phó nhóm"),
        "remove_admin" if by_other => format!("{source} đã xoá quyền phó nhóm của {who}"),
        "remove_admin" => format!("{who} không còn là phó nhóm"),
        _ => return None,
    };

    let ts = data
        .get("time")
        .and_then(|t| t.as_i64().or_else(|| t.as_str().and_then(|s| s.parse().ok())))
        .filter(|t| *t > 0)
        .unwrap_or_else(now_ms);
    // cliMsgId ổn định theo (act, thời điểm, thành viên) → nhận trùng control thì upsert không nhân đôi.
    let cli_msg_id = format!("gevt-{act}-{ts}-{}", member_ids.join("_"));
    Some(json!({
        "type": 1,
        "threadId": group_id,
        "isSelf": source_id == uid,
        "data": {
            "msgId": "",
            "cliMsgId": cli_msg_id,
            "msgType": "group.event",
            "uidFrom": if source_id.is_empty() { member_ids[0].clone() } else { source_id },
            "idTo": group_id,
            "ts": ts,
            "content": text,
        },
    }))
}

async fn handle_event(
    state: &Arc<AppState>,
    api: &Arc<API>,
    session_id: &str,
    uid: &str,
    event: ListenerEvent,
) -> bool {
    match event {
        ListenerEvent::Message(mut msg) => {
            if let Value::Object(map) = &mut msg {
                map.insert("session_id".into(), json!(session_id));
            }
            tracing::info!("[Session {session_id}] Received message");

            // THU HỒI: Zalo gửi lệnh thu hồi dưới dạng "message" type `chat.undo` với content là OBJECT
            // {cliMsgId:<tin gốc>, deleteMsg, destId}. → đánh dấu tin GỐC là recalled + báo client (SSE
            // "undo") để đổi hiển thị NGAY; KHÔNG lưu/hiện lệnh này như một tin riêng (tránh nhân đôi).
            // (chat.undo content CHUỖI "Tin nhắn đã được thu hồi" = placeholder từ backup → để luồng
            // thường hiển thị như một dòng đã-thu-hồi.)
            if let Some(norm) = crate::services::store::normalize_envelope(&msg, uid, session_id) {
                if norm.get("type").and_then(Value::as_str) == Some("chat.undo") {
                    if let Some(obj) = norm.get("content").and_then(Value::as_object) {
                        let cli = value_to_str(obj.get("cliMsgId"));
                        let gmid = value_to_str(obj.get("globalMsgId").or_else(|| obj.get("msgId")));
                        let conv = norm.get("convId").and_then(Value::as_str).unwrap_or_default().to_string();
                        if !conv.is_empty() && (!cli.is_empty() || !gmid.is_empty()) {
                            state.store.mark_recalled(uid, &conv, &cli, &gmid).await;
                            let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                                session_id: session_id.to_string(),
                                event: "undo".to_string(),
                                data: json!({ "convId": conv, "cliMsgId": cli, "msgId": gmid }),
                            });
                            return false;
                        }
                    }
                }
            }

            persist_and_publish(state, uid, session_id, msg).await;
            false
        }

        // BACKFILL: một trang hàng đợi offline (cmd 510/511). Server trả tin theo thứ tự TĂNG DẦN kể từ
        // actionId đã gửi, kèm `more` + `lastActionId`. Lưu trang, GHI BỀN con trỏ mới, rồi nếu còn
        // (`more`) thì xin trang kế bằng `lastActionId` — cho tới khi bắt kịp hiện tại.
        ListenerEvent::OldMessages { messages, thread_type, more, last_action_id } => {
            let n = state
                .store
                .upsert_zalo_messages(uid, session_id, &messages, true)
                .await;
            // Bắt tên người gửi từ `dName` của TỪNG tin backlog (giống path realtime) — nếu không
            // thì thành viên nhóm (id ngắn, không resolve được qua getprofiles) sẽ mãi hiện id số.
            for m in &messages {
                crate::services::directory::note_sender_from_message(&state.store, m).await;
            }
            let (_, min_ts) = oldest_of_page(&messages);
            // Con trỏ mới → lưu bền NGAY (kể cả trang cuối) để lần sau xin tiếp từ đây.
            if let Some(id) = last_action_id.as_deref() {
                state.store.meta_set(&cursor_key(uid, thread_type), id);
            }
            // Quyết định xin trang kế hay dừng — lấy lock trạng thái NGẮN (không giữ qua await).
            let next_cursor: Option<String> = {
                let mut map = state.backfill.lock().await;
                let q = map.entry(session_id.to_string()).or_default().queue(thread_type);
                q.received += messages.len();
                tracing::info!(
                    "[Session {session_id}] Backfill old_messages (type={thread_type:?}, trang {}): nhận {}, SQLite {n}, min_ts={min_ts}, more={more}, lastActionId={}",
                    q.pages,
                    messages.len(),
                    last_action_id.as_deref().unwrap_or("-")
                );
                let next = last_action_id.clone().filter(|id| more && *id != q.cursor);
                match next {
                    Some(id) if q.pages < BACKFILL_MAX_PAGES => {
                        q.cursor = id.clone();
                        q.pages += 1;
                        q.last_at = now_ms();
                        Some(id)
                    }
                    other => {
                        if other.is_some() {
                            tracing::warn!(
                                "[Session {session_id}] Backfill (type={thread_type:?}) chạm cap {BACKFILL_MAX_PAGES} trang — dừng; lần kết nối sau sẽ xin tiếp từ con trỏ đã lưu."
                            );
                        }
                        tracing::info!(
                            "[Session {session_id}] Backfill (type={thread_type:?}) xong: {} trang, {} tin",
                            q.pages,
                            q.received
                        );
                        q.active = false;
                        None // dừng phân trang
                    }
                }
            };
            match next_cursor {
                Some(c) => api.listener.request_old_messages(thread_type, Some(&c), false),
                None => {
                    // Tin backfill của người lạ dùng id NGẮN → dời về `userId` DÀI (nếu đã biết qua
                    // profiles) để không tách thành hội thoại trùng với tin realtime.
                    if thread_type == ThreadType::User {
                        state.store.consolidate_dm_ids(uid).await;
                    }
                    // XONG backfill cho loại này → báo app RECONCILE. Quan trọng khi CHỈ socket Zalo
                    // chết còn SSE app↔server vẫn sống (backfill không tự đẩy SSE từng tin).
                    let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                        session_id: session_id.to_string(),
                        event: "resync".to_string(),
                        data: json!({ "reason": "backfill" }),
                    });
                }
            }
            false
        }

        // Encryption handshake done (reconnect) → pull offline backlog (phân trang). Nếu có GIÁN
        // ĐOẠN (tin mới nhất quá cũ / DB trống) thì bù thêm lịch sử nhóm qua REST.
        ListenerEvent::CipherKey(_) => {
            let floor = start_backfill(state, api, session_id).await;
            if group_history_enabled() && (floor == 0 || now_ms() - floor > GAP_THRESHOLD_MS) {
                tokio::spawn(sync_group_histories(state.clone(), api.clone(), session_id.to_string()));
            }
            false
        }

        ListenerEvent::Connected => {
            tracing::info!("[Session {session_id}] Connected");
            false
        }

        // Sync events are consumed by the dedicated sync flow. EXCEPT: ghim/bỏ ghim hội thoại từ
        // thiết bị khác đến dưới dạng control `act_type:"pinned_convers"` (RE từ Zalo PC:
        // `_processPinnedConversationCtrl`, data.pinIds + data.action 1=ghim/2=bỏ). Phát "pin_changed"
        // để UI tự đồng-bộ-lại tức thì (nguồn chuẩn: GET /pinned-conversations).
        ListenerEvent::SyncEvent(content) => {
            let act_type = content.get("act_type").and_then(Value::as_str).unwrap_or("");
            if act_type == "pinned_convers" {
                tracing::info!("[Session {session_id}] 📌 pinned_convers control → phát pin_changed");
                let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                    session_id: session_id.to_string(),
                    event: "pin_changed".to_string(),
                    data: json!({ "actType": "pinned_convers" }),
                });
            }
            false
        }

        ListenerEvent::Error(err) => {
            tracing::error!("[Session {session_id}] Error event: {err}");
            false
        }

        ListenerEvent::Closed { code, reason } => {
            tracing::info!("[Session {session_id}] Session closed (code: {code}, reason: {reason})");
            api.listener.stop();

            // Reconnect LẶP với backoff để SỐNG QUA gián đoạn mạng dài (vd suspend/mất mạng qua đêm —
            // đúng ca "Connection timed out" khiến tin nhắn ngừng về). `reconnect_session` đã retry nội
            // bộ vài lần; nếu vẫn fail mà credentials CÒN (lỗi mạng tạm) → chờ rồi thử lại. Chỉ bỏ cuộc
            // khi credentials không còn (đăng xuất / creds hỏng đã soft-delete → read_credentials = None).
            let mut backoff_s = 15u64;
            loop {
                tracing::info!("[Session {session_id}] Attempting reconnect after closed event...");
                if session::reconnect_session(state.clone(), session_id, None).await {
                    tracing::info!("[Session {session_id}] Reconnected successfully after closed event");
                    return true; // a new listener loop now owns this session
                }
                if state.store.read_credentials(session_id).await.is_none() {
                    tracing::info!(
                        "[Session {session_id}] Không còn credentials → ngừng reconnect, dọn dẹp"
                    );
                    break;
                }
                tracing::warn!(
                    "[Session {session_id}] Reconnect thất bại (mạng?), thử lại sau {backoff_s}s..."
                );
                sleep(Duration::from_secs(backoff_s)).await;
                backoff_s = (backoff_s * 2).min(300); // tối đa 5 phút giữa các lần thử
            }

            // Hết credentials (đăng xuất) → drop khỏi bộ nhớ.
            if state.remove_session(session_id).await {
                tracing::info!("[Session {session_id}] Session removed from memory");
            }
            tracing::info!("[Session {session_id}] Cleanup completed");
            true
        }

        ListenerEvent::Disconnected { .. } => {
            tracing::info!("[Session {session_id}] Disconnection event");
            tracing::info!("[Session {session_id}] Auto-reconnecting after disconnection...");
            if state.store.read_credentials(session_id).await.is_none() {
                tracing::info!("[Session {session_id}] No credentials found for reconnect");
            }
            false
        }

        // Incoming voice/video call signaling (act: request/ringring/answer/cancel/endcall/…).
        ListenerEvent::Other { event, data } if event == "call" => {
            let act = data.get("act").and_then(Value::as_str).unwrap_or("");
            tracing::info!("[Session {session_id}] 📞 call event: act={act}");
            false
        }

        // Người khác đã xem tin: lưu lại + báo client vẽ dòng "Đã đọc".
        ListenerEvent::Other { event, data } if event == "seen_messages" || event == "delivered_messages" => {
            let str_of = |v: &Value, k: &str| value_to_str(v.get(k));
            let mut items: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
            for e in data.as_array().into_iter().flatten() {
                let group = str_of(e, "groupId");
                let readers: Vec<String> = e
                    .get("seenUids")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|u| value_to_str(Some(u))).filter(|u| !u.is_empty() && u != "0" && u != uid).collect())
                    .unwrap_or_default();
                // Nhóm, và mọi sự kiện "đã nhận", chỉ có nghĩa khi có tên người xem; chat riêng: người xem = người kia.
                if readers.is_empty() && (event == "delivered_messages" || !group.is_empty()) {
                    continue;
                }
                let conv = if group.is_empty() { str_of(e, "idTo") } else { group.clone() };
                items.push((conv, vec![str_of(e, "msgId"), str_of(e, "realMsgId")], if group.is_empty() { Vec::new() } else { readers }));
            }
            if !items.is_empty() {
                let (store, realtime) = (state.store.clone(), state.realtime.clone());
                let (session_id, uid) = (session_id.to_string(), uid.to_string());
                let at = now_ms();
                tokio::spawn(async move {
                    let mut convs: Vec<String> = Vec::new();
                    for (conv, ids, readers) in items {
                        let mut res = store.seen_add(&uid, &conv, &ids, &readers, at);
                        // Người kia xem ngay khi vừa gửi: bản ghi tin của mình có thể chưa kịp lưu.
                        if res.is_err() {
                            sleep(Duration::from_millis(1500)).await;
                            res = store.seen_add(&uid, &conv, &ids, &readers, at);
                        }
                        if let Ok(Some(conv)) = res {
                            if !convs.contains(&conv) {
                                convs.push(conv);
                            }
                        }
                    }
                    for conv in convs {
                        let _ = realtime.send(crate::services::realtime::RealtimeEvent {
                            session_id: session_id.clone(),
                            event: "seen".to_string(),
                            data: json!({ "convId": conv }),
                        });
                    }
                });
            }
            false
        }

        // Thu hồi tin: đánh dấu tin trong DB + báo client để đổi hiển thị thành "đã thu hồi".
        ListenerEvent::Other { event, data } if event == "undo" => {
            let conv_id = value_to_str(data.get("threadId"));
            let d = data.get("data").cloned().unwrap_or(Value::Null);
            let content = d.get("content").cloned().unwrap_or(Value::Null);
            // cliMsgId của tin GỐC có thể nằm ở content.cliMsgId (thực tế quan sát), hoặc
            // content.deleteMsg.cliMsgId, hoặc d.cliMsgId — thử lần lượt.
            let cli = value_to_str(
                content
                    .get("cliMsgId")
                    .or_else(|| content.get("deleteMsg").and_then(|x| x.get("cliMsgId")))
                    .or_else(|| d.get("cliMsgId")),
            );
            let gmid = value_to_str(
                content
                    .get("globalMsgId")
                    .or_else(|| content.get("msgId"))
                    .or_else(|| d.get("globalMsgId"))
                    .or_else(|| d.get("msgId")),
            );
            if !conv_id.is_empty() && (!cli.is_empty() || !gmid.is_empty()) {
                state.store.mark_recalled(uid, &conv_id, &cli, &gmid).await;
                let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                    session_id: session_id.to_string(),
                    event: "undo".to_string(),
                    data: json!({ "convId": conv_id, "cliMsgId": cli, "msgId": gmid }),
                });
            }
            false
        }

        // Sự kiện nhóm (vào/rời/bị xoá/bổ nhiệm phó nhóm…): Zalo KHÔNG gửi chúng dưới dạng tin nhắn
        // (không có trong lịch sử) → tự dựng một tin hệ thống `group.event`, lưu + đẩy realtime như tin
        // thường để khung chat hiện dòng "X đã tham gia nhóm" (canh giữa, mờ).
        ListenerEvent::Other { event, data } if event == "group_event" => {
            let act = data.get("act").and_then(Value::as_str).unwrap_or("").to_string();
            tracing::info!("[Session {session_id}] group_event: act={act}");
            // Bảng ghim của nhóm đổi → client hỏi lại danh sách tin ghim. Đổi ảnh / tên nhóm → hỏi lại thông tin nhóm.
            let pins = act.ends_with("pin_topic") || act == "remove_topic";
            let info = act == "update_avatar" || act == "update";
            if pins || info {
                let inner = match data.get("data") {
                    Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                    Some(v) => v.clone(),
                    None => Value::Null,
                };
                let group_id = value_to_str(inner.get("groupId").or_else(|| inner.get("group_id")));
                if info && !group_id.is_empty() {
                    crate::services::directory::refresh_stale_groups(
                        state.store.clone(), api.clone(), state.realtime.clone(), session_id.to_string(), vec![group_id.clone()], true,
                    );
                }
                if pins && !group_id.is_empty() {
                    let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                        session_id: session_id.to_string(),
                        event: "pinned_messages".to_string(),
                        data: json!({ "convId": group_id }),
                    });
                }
            }
            if let Some(msg) = group_event_message(state, uid, &data).await {
                persist_and_publish(state, uid, session_id, msg).await;
            }
            false
        }

        // Cảm xúc realtime (612) / cảm xúc cũ khi kết nối lại (610/611): lưu bảng `reactions` rồi đẩy
        // SSE `reaction` (bộ cảm xúc ĐÃ GỘP của tin) để client vẽ lại chip.
        // Kết bạn / huỷ kết bạn xảy ra ở ĐẦU KIA hoặc thiết bị khác (vd người kia vừa đồng ý lời mời):
        // cập nhật danh bạ (nhãn "Người lạ" tính theo bảng contacts) + báo client đổi nhãn ngay.
        ListenerEvent::Other { event, data } if event == "friend_event" => {
            let act = data.get("act").and_then(Value::as_str).unwrap_or("").to_string();
            if act == "add" || act == "remove" {
                // `data` là uid người kia — chuỗi, số, hoặc chuỗi JSON của một trong hai.
                let friend = match data.get("data") {
                    Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                        Ok(Value::String(v)) => v,
                        Ok(Value::Number(n)) => n.to_string(),
                        _ => s.clone(),
                    },
                    Some(Value::Number(n)) => n.to_string(),
                    _ => String::new(),
                };
                tracing::info!("[Session {session_id}] friend_event: act={act} uid={friend}");
                if !friend.is_empty() {
                    let is_friend = act == "add";
                    if is_friend {
                        state.store.add_contact(uid, &friend, "", "").await;
                    } else {
                        state.store.remove_contact(uid, &friend).await;
                    }
                    let ids = state.store.user_id_aliases(&friend).await;
                    let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                        session_id: session_id.to_string(),
                        event: "friendship".to_string(),
                        data: json!({ "ids": ids, "isFriend": is_friend }),
                    });
                }
            } else {
                tracing::debug!("[Session {session_id}] friend_event: act={act}");
            }
            false
        }

        ListenerEvent::Other { event, data } if event == "reaction" => {
            apply_reaction(state, uid, session_id, &data).await;
            false
        }
        ListenerEvent::Other { event, data } if event == "old_reactions" => {
            let list = data.get("reactions").and_then(Value::as_array).cloned().unwrap_or_default();
            for r in &list {
                apply_reaction(state, uid, session_id, r).await;
            }
            // Phân trang: hàng đợi trả từ cũ → mới; xin tiếp bằng lastActionId tới khi hết.
            let is_group = data.get("isGroup").and_then(Value::as_bool).unwrap_or(false);
            let more = data.get("more").and_then(Value::as_bool).unwrap_or(false);
            let last = value_to_str(data.get("lastActionId"));
            let next = {
                let mut pages = reaction_pages().lock().unwrap();
                let entry = pages.entry((session_id.to_string(), is_group)).or_insert((0, String::new()));
                entry.0 += 1;
                tracing::info!(
                    "[Session {session_id}] old_reactions (group={is_group}, trang {}): {} cảm xúc, more={more}, lastActionId={last}, keys={}",
                    entry.0,
                    list.len(),
                    data.get("payloadKeys").map(|k| k.to_string()).unwrap_or_default()
                );
                // `more` có thể vắng → vẫn xin tiếp khi trang khác rỗng & con trỏ tiến lên.
                let advance = !last.is_empty() && last != entry.1 && (more || !list.is_empty());
                if advance && entry.0 < OLD_REACTION_MAX_PAGES {
                    entry.1 = last.clone();
                    Some(last)
                } else {
                    None
                }
            };
            if let Some(id) = next {
                let ty = if is_group { ThreadType::Group } else { ThreadType::User };
                api.listener.request_old_reactions(ty, Some(&id));
            }
            false
        }

        // Named long-tail events (reaction, typing, seen, …) — logged, not persisted.
        ListenerEvent::Other { event, .. } => {
            tracing::debug!("[Session {session_id}] {event} event");
            false
        }

        ListenerEvent::Raw(_) => false,
    }
}

/// Lưu một sự kiện cảm xúc (envelope `models::reaction`) + phát realtime nếu dữ liệu đổi.
///
/// Dạng `data`: `{ uidFrom, ts, content: { rMsg:[{gMsgID, cMsgID}], rIcon, rType } }` — `content`
/// có thể còn là chuỗi JSON. `rIcon` rỗng / `rType` -1 = gỡ cảm xúc.
async fn apply_reaction(state: &Arc<AppState>, uid: &str, session_id: &str, envelope: &Value) {
    let conv_id = value_to_str(envelope.get("threadId"));
    let d = envelope.get("data").cloned().unwrap_or(Value::Null);
    let content = match d.get("content") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    let reactor = value_to_str(d.get("uidFrom"));
    let ts = value_to_str(d.get("ts")).parse::<i64>().unwrap_or(0);
    let r_type = content.get("rType").and_then(Value::as_i64).unwrap_or(0);
    let icon = if r_type == -1 { String::new() } else { value_to_str(content.get("rIcon")) };
    let Some(targets) = content.get("rMsg").and_then(Value::as_array) else { return };
    for t in targets {
        let msg_id = value_to_str(t.get("gMsgID"));
        let cli_msg_id = value_to_str(t.get("cMsgID"));
        if msg_id.is_empty() || msg_id == "0" {
            continue;
        }
        if !state.store.upsert_reaction(uid, &msg_id, &cli_msg_id, &reactor, &icon, ts).await {
            continue;
        }
        let reactions = state.store.message_reactions(uid, &msg_id, &cli_msg_id).await;
        let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
            session_id: session_id.to_string(),
            event: "reaction".to_string(),
            data: json!({ "convId": conv_id, "msgId": msg_id, "cliMsgId": cli_msg_id, "reactions": reactions }),
        });
    }
}

/// Số trang `old_reactions` tối đa mỗi đợt (chặn vòng lặp nếu server Zalo cứ trả cùng con trỏ).
const OLD_REACTION_MAX_PAGES: u32 = 100;

/// Trạng thái phân trang cảm xúc cũ: (sessionId, isGroup) → (số trang đã xin, con trỏ cuối).
fn reaction_pages() -> &'static std::sync::Mutex<std::collections::HashMap<(String, bool), (u32, String)>> {
    static PAGES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(String, bool), (u32, String)>>> =
        std::sync::OnceLock::new();
    PAGES.get_or_init(Default::default)
}
