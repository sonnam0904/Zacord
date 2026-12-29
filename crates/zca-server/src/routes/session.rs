//! HTTP handlers — faithful port of `sessionController.js`, wired under `/session`.
//! Route paths match `sessionRoutes.js` exactly. Response shapes (success/message/data,
//! status codes) mirror the Express handlers.
//!
//! The `zca::API` endpoint methods are called per the documented black-box signatures;
//! where the JS controller passed multiple args (threadId, type, options), we bundle them
//! into the single `serde_json::Value` payload those signatures accept. Reconciled at
//! integration with the real `zca` crate.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::Duration;

use zca::login_qr::{QrCallback, QrEvent};
use zca::API;

use crate::error::{bad_request, internal, not_found, zca_error_code};
use crate::services::directory;
use crate::services::message_listener::setup_message_listener;
use crate::services::sync_messages::sync_messages_to_store;
use crate::session::{self, credentials_from_context, new_zalo, AppState, Session};
use crate::util::snowflake::{decode_snowflake, generate_snowflake};

/// Build the `/session` sub-router.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/register", get(register))
        .route("/decode/:sessionId", get(decode_session_id))
        .route("/:sessionId", get(get_session_status).delete(delete_session))
        .route("/:sessionId/reconnect", post(reconnect))
        .route("/:sessionId/send", post(send_message))
        .route("/:sessionId/typing", post(send_typing))
        .route("/:sessionId/user-info", post(get_user_info_by_user_id))
        .route("/:sessionId/oa-info", post(get_oa_info_by_user_id))
        .route("/:sessionId/noise-id", post(probe_noise_id))
        .route("/:sessionId/groups", get(get_all_group))
        .route("/:sessionId/groups/:groupId", get(get_group_info_by_id))
        .route("/:sessionId/group-members", post(get_group_member_info))
        .route("/:sessionId/labels", get(get_labels))
        .route("/:sessionId/quick-messages", get(get_quick_messages))
        .route(
            "/:sessionId/quick-message",
            post(add_quick_message).put(update_quick_message).delete(remove_quick_message),
        )
        .route("/:sessionId/friend-request", post(send_friend_request))
        .route("/:sessionId/friend-request/:userId", get(get_friend_request_status))
        .route("/:sessionId/user-qr/:userId", get(get_user_qr))
        .route("/:sessionId/backfill", post(trigger_backfill))
        .route("/:sessionId/undo-friend-request", post(undo_friend_request))
        .route("/:sessionId/remove-friend", post(remove_friend))
        .route("/:sessionId/block-user", post(block_user))
        .route("/:sessionId/unblock-user", post(unblock_user))
        .route("/:sessionId/block-oa", post(block_oa))
        .route("/:sessionId/friend-alias", post(change_friend_alias).delete(remove_friend_alias))
        .route("/:sessionId/mute", post(set_mute))
        .route("/:sessionId/call", post(make_call))
        .route("/:sessionId/call/end", post(call_end))
        .route("/:sessionId/call/cancel", post(call_cancel))
        .route("/:sessionId/call/answer", post(call_answer))
        .route("/:sessionId/send-video", post(send_video))
        .route("/:sessionId/undo-message", post(undo_message))
        .route("/:sessionId/send-reaction", post(send_reaction))
        .route("/:sessionId/forward-message", post(forward_message))
        .route("/:sessionId/unread-mark", post(add_unread_mark).delete(remove_unread_mark))
        .route("/:sessionId/reminder", post(create_reminder).put(edit_reminder).delete(remove_reminder))
        .route("/:sessionId/pinned-messages", get(list_pinned_messages))
        .route("/:sessionId/pin-message", post(pin_message))
        .route("/:sessionId/read-state", get(read_state))
        .route("/:sessionId/readers", get(list_readers))
        .route("/:sessionId/reminders", get(list_reminders))
        .route("/:sessionId/reminders/inbox", get(reminders_inbox))
        .route("/:sessionId/send-card", post(send_card))
        .route("/:sessionId/send-bank-card", post(send_bank_card))
        .route("/:sessionId/group/disperse", post(disperse_group))
        .route("/:sessionId/group/leave", post(leave_group))
        .route("/:sessionId/find-user", post(find_user_by_phone))
        .route("/:sessionId/find-user-by-link", post(crate::routes::user_link::find_user_by_link))
        .route("/:sessionId/friends", get(get_all_friend))
        .route("/:sessionId/info", get(get_session_info))
        .route("/:sessionId/poll", post(create_poll))
        .route("/:sessionId/poll/details", post(get_poll_details))
        .route("/:sessionId/poll/lock", post(lock_poll))
        .route("/:sessionId/group-member/remove", post(remove_user_from_group))
        .route("/:sessionId/group/create", post(create_group))
        .route("/:sessionId/group-member/add", post(add_user_to_group))
        .route("/:sessionId/stickers", post(get_sticker_details))
        .route("/:sessionId/send-sticker", post(send_sticker))
        .route("/:sessionId/suggest-stickers", post(suggest_sticker_by_keyword))
        .route("/:sessionId/media", post(media_query))
        .route("/:sessionId/send-gif", post(send_gif))
        .route("/:sessionId/auto-reconnect", post(auto_reconnect_session_by_id))
        .route("/:sessionId/group/avatar", post(change_group_avatar))
        .route("/:sessionId/group/name", post(change_group_name))
        .route("/:sessionId/group/link/enable", post(enable_group_link))
        .route("/:sessionId/send-link", post(send_link))
        .route("/:sessionId/sync-messages", post(sync_messages))
        // --- chat UI read side (Zacord) -------------------------------------------
        .route("/:sessionId/conversations", get(get_conversations))
        .route("/:sessionId/messages", get(get_messages))
        .route("/:sessionId/search-messages", get(search_messages))
        .route("/:sessionId/events", get(session_events))
        .route("/:sessionId/contacts", get(get_contacts))
        .route("/:sessionId/read", post(mark_read))
        .route("/:sessionId/read-all", post(mark_all_read))
        .route("/:sessionId/pin-conversation", post(pin_conversation))
        .route("/:sessionId/pinned-conversations", get(get_pinned_conversations))
        .route("/:sessionId/mutual-groups/:userId", get(get_mutual_groups))
        .route("/:sessionId/group/:groupId/members", get(get_group_member_list))
        // Hộp thư đến: Đề cập / Đã lên lịch / Lời mời kết bạn.
        .route("/:sessionId/mentions", get(super::inbox::mentions))
        .route("/:sessionId/me", get(super::inbox::me))
        .route("/:sessionId/scheduled", get(super::inbox::list_scheduled).post(super::inbox::add_scheduled))
        .route("/:sessionId/scheduled/:id", axum::routing::delete(super::inbox::delete_scheduled).patch(super::inbox::reschedule))
        .route("/:sessionId/friend-requests", get(super::inbox::friend_requests))
        .route("/:sessionId/friend-requests/:userId/:action", post(super::inbox::answer_friend_request))
}

// --- small helpers -----------------------------------------------------------------------

pub(crate) fn ok(body: Value) -> Response {
    (StatusCode::OK, Json(body)).into_response()
}

pub(crate) fn body_or_empty(body: Option<Json<Value>>) -> Value {
    body.map(|j| j.0).unwrap_or_else(|| json!({}))
}

/// `!value` truthiness for a required string/number field (empty string / missing → None).
pub(crate) fn get_str(b: &Value, key: &str) -> Option<String> {
    match b.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn is_group(b: &Value) -> bool {
    get_str(b, "type").as_deref() == Some("group")
}

pub(crate) fn thread_type_num(b: &Value) -> i64 {
    if is_group(b) {
        1
    } else {
        0
    }
}

/// Fetch a live session or return the JS `404 { error: "Session not found" }`.
pub(crate) async fn require_session(state: &AppState, id: &str) -> Result<Arc<Session>, Response> {
    state
        .get_session(id)
        .await
        .ok_or_else(|| not_found("Session not found"))
}

/// Map a `zca` API error to the JS `500 { error: message }`.
pub(crate) fn api_err(e: zca::errors::Error) -> Response {
    internal(&e.to_string())
}

// --- register (QR via SSE) --------------------------------------------------------------

/// `GET /session/register` — opens an SSE stream that emits `qrcode`, then `success` +
/// `close` on login (or `error`/`timeout`). The whole QR login runs in a spawned task;
/// the QR callback streams the image as soon as it arrives.
async fn register(State(state): State<Arc<AppState>>) -> Response {
    let session_id = generate_snowflake();
    let (tx, rx) = unbounded_channel::<Event>();

    // QR callback → `qrcode` / `error` events (mirrors the loginQR callback in JS).
    let tx_cb = tx.clone();
    let sid_cb = session_id.clone();
    let on_event: QrCallback = Arc::new(move |ev: QrEvent| match ev {
        QrEvent::QrCodeGenerated { image, .. } => {
            let qr_code = format!("data:image/png;base64,{image}");
            tracing::info!("Đã tạo mã QR, độ dài: {}", qr_code.len());
            let _ = tx_cb.send(sse("qrcode", json!({ "sessionId": sid_cb, "qrCode": qr_code })));
        }
        QrEvent::QrCodeDeclined { .. } => {
            tracing::info!("QR code declined, user is reject");
            let _ = tx_cb.send(sse("error", json!({ "message": "User reject login", "code": 3 })));
        }
        QrEvent::QrCodeExpired => {
            tracing::info!("QR code expired");
            let _ = tx_cb.send(sse("error", json!({ "message": "User reject login", "code": 3 })));
        }
        _ => {}
    });

    let sid = session_id.clone();
    let imei = state.store.device_imei(); // stable device id → avoids session pile-up (error 102)
    tokio::spawn(async move {
        let zalo = new_zalo();
        match zalo.login_qr(None, None, None, Some(imei), on_event).await {
            Ok(api) => {
                let api = Arc::new(api);
                let session = Arc::new(Session { api: api.clone(), qr_code: None });
                state.insert_session(&sid, session).await;

                // Persist credentials from the freshly logged-in context.
                let creds = credentials_from_context(&api);
                state.store.save_credentials(&sid, &creds).await;

                setup_message_listener(state.clone(), api.clone(), sid.clone());

                let _ = tx.send(sse("success", json!({ "sessionId": sid, "message": "Login successful" })));
                let _ = tx.send(sse("close", json!({ "sessionId": sid, "message": "Connection closed" })));
            }
            Err(e) => {
                let _ = tx.send(sse("error", json!({ "message": e.to_string() })));
            }
        }
        // tx drops here → stream terminates.
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|ev| (Ok::<Event, Infallible>(ev), rx))
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

fn sse(event: &str, data: Value) -> Event {
    Event::default().event(event).json_data(data).unwrap_or_else(|_| Event::default().event(event))
}

// --- chat UI read side (Zacord) ------------------------------------------------------
//
// The realtime listener persists every message to SQLite; these three endpoints expose that
// store to a client so a Discord-style UI can render a conversation list, scroll history,
// and receive new messages live — none of which the original write-only API offered.

/// `GET /:sessionId/conversations` — one entry per thread (latest message + total count),
/// newest first. Scoped to the logged-in account behind this session.
async fn get_conversations(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let conversations = state.store.list_conversations(&uid).await;
    let count = conversations.len();

    // Resolve nền tên/avatar cho hội thoại còn thiếu (user ngoài danh bạ / nhóm chưa nạp).
    let (mut users, mut groups) = (Vec::new(), Vec::new());
    for c in &conversations {
        let name = c.get("name").and_then(Value::as_str).unwrap_or("");
        let conv = c.get("convId").and_then(Value::as_str).unwrap_or("").to_string();
        if !name.is_empty() || conv.is_empty() {
            continue;
        }
        if c.get("threadType").and_then(Value::as_i64).unwrap_or(0) == 1 {
            groups.push(conv);
        } else {
            users.push(conv);
        }
    }
    if !users.is_empty() || !groups.is_empty() {
        directory::resolve_unknowns(
            state.store.clone(), session.api.clone(), state.realtime.clone(),
            session_id.clone(), users, groups,
        );
    }

    ok(json!({ "conversations": conversations, "count": count }))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
    limit: Option<usize>,
}

/// `GET /:sessionId/search-messages?q=&threadId=&limit=` — tìm tin nhắn theo nội dung (không dấu),
/// toàn bộ hội thoại hoặc chỉ `threadId`. Trả { messages: [...], count }.
async fn search_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let query = q.q.unwrap_or_default();
    if query.trim().is_empty() {
        return bad_request("Missing required parameter: q");
    }
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let thread = q.thread_id.filter(|t| !t.is_empty());
    let mut messages = state.store.search_messages(&uid, thread.as_deref(), &query, limit).await;
    // Hội thoại 1-1 có thể đang lưu dưới id dài (đã hợp nhất dual-id) → thử lại theo id dài.
    if messages.is_empty() {
        if let Some(thread) = thread.as_deref() {
            if let Some(long) = state.store.resolve_user_send_id(thread).await {
                messages = state.store.search_messages(&uid, Some(&long), &query, limit).await;
            }
        }
    }
    let count = messages.len();
    ok(json!({ "messages": messages, "count": count }))
}

#[derive(Deserialize)]
struct MessagesQuery {
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
    limit: Option<i64>,
    #[serde(rename = "beforeTs")]
    before_ts: Option<i64>,
    /// Lấy đoạn quanh một tin (id / cliMsgId) — nhảy tới tin cũ.
    #[serde(rename = "aroundId")]
    around_id: Option<String>,
    #[serde(rename = "aroundCliId")]
    around_cli_id: Option<String>,
    /// Lấy trang tin mới hơn mốc này (cuộn xuống sau khi đã nhảy tới tin cũ).
    #[serde(rename = "afterTs")]
    after_ts: Option<i64>,
    /// Lọc loại tin, phân cách bằng dấu phẩy (vd "chat.photo,chat.video.msg"); có lọc → kèm `total`.
    types: Option<String>,
}

/// `GET /:sessionId/mutual-groups/:userId` — các nhóm chung (có cả tôi và user này). Trả
/// { groups: [{groupId, name, avatar}], count }.
async fn get_mutual_groups(
    State(state): State<Arc<AppState>>,
    Path((session_id, user_id)): Path<(String, String)>,
) -> Response {
    if require_session(&state, &session_id).await.is_err() {
        return not_found("Session not found");
    }
    let groups = state.store.mutual_groups(&user_id).await;
    let count = groups.len();
    ok(json!({ "groups": groups, "count": count }))
}

/// `GET /:sessionId/group/:groupId/members` — danh sách thành viên nhóm (kèm tên/avatar đã lưu).
/// Đồng thời resolve nền tên những thành viên chưa biết. Trả { members: [...], count }.
async fn get_group_member_list(
    State(state): State<Arc<AppState>>,
    Path((session_id, group_id)): Path<(String, String)>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Resolve nền những thành viên chưa có tên.
    let missing = state.store.group_members_missing_profile(&group_id).await;
    if !missing.is_empty() {
        directory::resolve_unknowns(
            state.store.clone(), session.api.clone(), state.realtime.clone(),
            session_id.clone(), missing, Vec::new(),
        );
    }
    let members = state.store.group_member_list(&group_id).await;
    let count = members.len();
    ok(json!({ "members": members, "count": count }))
}

/// `POST /:sessionId/read` { threadId, ts? } — đặt mốc đã đọc cho một hội thoại (ts=0/bỏ → tin mới nhất).
async fn mark_read(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let thread_id = match get_str(&b, "threadId") {
        Some(t) => t,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let ts = b.get("ts").and_then(Value::as_i64).unwrap_or(0);
    state.store.mark_read(&uid, &thread_id, ts).await;
    ok(json!({ "success": true }))
}

/// `POST /:sessionId/read-all` — baseline: đánh dấu tất cả hội thoại đã đọc (gọi lần đăng nhập đầu).
async fn mark_all_read(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    state.store.mark_all_read(&uid).await;
    ok(json!({ "success": true }))
}

/// `GET /:sessionId/contacts` — danh bạ bạn bè đã lưu (bảng `contacts`) của tài khoản. Được
/// nạp sẵn sau đăng nhập và làm mới mỗi lần gọi `GET /friends`. Dùng để bắt đầu nhắn tin tới
/// người trong danh bạ. Trả { contacts: [{userId, displayName, avatar, phone}], count }.
async fn get_contacts(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let contacts = state.store.list_contacts(&uid).await;
    let count = contacts.len();
    ok(json!({ "contacts": contacts, "count": count }))
}

/// `GET /:sessionId/messages?threadId=&limit=&beforeTs=` — message history for one thread,
/// newest first. `beforeTs` pages backwards (strictly older than the cursor); `limit` is
/// clamped to 1..=200 (default 50).
async fn get_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<MessagesQuery>,
) -> Response {
    let thread_id = match q.thread_id {
        Some(t) if !t.is_empty() => t,
        _ => return bad_request("Missing required parameter: threadId"),
    };
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let before_ts = q.before_ts.unwrap_or(0).max(0);
    let types: Vec<String> = q
        .types
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let mut conv = thread_id.clone();
    let (around, around_cli) = (q.around_id.unwrap_or_default(), q.around_cli_id.unwrap_or_default());
    let after_ts = q.after_ts.unwrap_or(0);
    let mut has_newer = None;
    let mut messages = if !around.is_empty() || !around_cli.is_empty() {
        let mut found = state.store.find_message(&uid, &conv, &around, &around_cli).await;
        if found.is_none() {
            if let Some(long) = state.store.resolve_user_send_id(&thread_id).await {
                found = state.store.find_message(&uid, &long, &around, &around_cli).await;
                conv = long;
            }
        }
        match found.as_ref().and_then(|m| m.get("ts")).and_then(Value::as_i64) {
            Some(ts) => {
                let (mut list, more) = state.store.list_messages_after(&uid, &conv, ts, limit / 2).await;
                list.extend(state.store.list_messages_of_types(&uid, &conv, &types, limit / 2, ts + 1).await);
                has_newer = Some(more);
                list
            }
            // Tin chưa đồng bộ về máy này.
            None => return ok(json!({ "threadId": thread_id, "messages": [], "count": 0, "hasNewer": false })),
        }
    } else if after_ts > 0 {
        if let Some(long) = state.store.resolve_user_send_id(&thread_id).await {
            if state.store.newest_ts_of(&uid, &conv).await == 0 {
                conv = long;
            }
        }
        let (list, more) = state.store.list_messages_after(&uid, &conv, after_ts, limit).await;
        has_newer = Some(more);
        list
    } else {
        state.store.list_messages_of_types(&uid, &conv, &types, limit, before_ts).await
    };
    // Hội thoại id NGẮN vừa được hợp nhất sang `userId` DÀI (client còn giữ id cũ) → đọc theo id dài.
    if messages.is_empty() && has_newer.is_none() {
        if let Some(long) = state.store.resolve_user_send_id(&thread_id).await {
            messages = state.store.list_messages_of_types(&uid, &long, &types, limit, before_ts).await;
            conv = long;
        }
    }
    let total = if types.is_empty() { None } else { Some(state.store.count_messages_of_types(&uid, &conv, &types).await) };
    let count = messages.len();

    // Resolve nền tên/avatar người gửi còn thiếu (thành viên nhóm ngoài danh bạ).
    let mut senders = Vec::new();
    for m in &messages {
        let name = m.get("name").and_then(Value::as_str).unwrap_or("");
        let from = m.get("fromId").and_then(Value::as_str).unwrap_or("").to_string();
        if name.is_empty() && !from.is_empty() && !senders.contains(&from) {
            senders.push(from);
        }
    }
    if !senders.is_empty() {
        directory::resolve_unknowns(
            state.store.clone(), session.api.clone(), state.realtime.clone(),
            session_id.clone(), senders, Vec::new(),
        );
    }

    // Vừa mở hội thoại (trang tin mới nhất): hỏi lại nền xem ai trong đó có đổi ảnh đại diện không — mỗi người / nhóm
    // tối đa một lần mỗi 6 giờ. Cuộn tải thêm tin không hỏi.
    if types.is_empty() && before_ts == 0 && has_newer.is_none() {
        let mut people: Vec<String> = Vec::new();
        for m in &messages {
            let from = m.get("fromId").and_then(Value::as_str).unwrap_or("");
            if !from.is_empty() && !people.iter().any(|p| p == from) {
                people.push(from.to_string());
            }
        }
        directory::refresh_stale(state.store.clone(), session.api.clone(), state.realtime.clone(), session_id.clone(), people);
        if messages.iter().any(|m| m.get("threadType").and_then(Value::as_i64) == Some(1)) {
            directory::refresh_stale_groups(
                state.store.clone(), session.api.clone(), state.realtime.clone(), session_id.clone(), vec![conv.clone()], false,
            );
        }
    }

    ok(json!({ "threadId": thread_id, "messages": messages, "count": count, "total": total, "hasNewer": has_newer }))
}

/// `GET /:sessionId/events` — SSE live feed of this session's realtime events (currently
/// `message`). Subscribes to the process-wide broadcast hub and forwards only events whose
/// `sessionId` matches. A lagging client silently drops events and reconciles via the REST
/// history endpoints above.
async fn session_events(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    if require_session(&state, &session_id).await.is_err() {
        return not_found("Session not found");
    }
    let rx = state.realtime.subscribe();
    let stream = futures_util::stream::unfold((rx, session_id), |(mut rx, sid)| async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match rx.recv().await {
                Ok(ev) if ev.session_id == sid => {
                    return Some((Ok::<Event, Infallible>(sse(&ev.event, ev.data)), (rx, sid)));
                }
                Ok(_) => { /* event for another session — keep waiting */ }
                Err(RecvError::Lagged(_)) => { /* dropped events; client reconciles via REST */ }
                Err(RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

// --- status / lifecycle -----------------------------------------------------------------

async fn get_session_status(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    // getSessionFromDB: must exist (active) in storage.
    if !state.store.credential_exists(&session_id).await {
        return not_found("Session not found");
    }
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let decoded = match decode_snowflake(&session_id) {
        Ok(d) => d,
        Err(e) => return internal(&e),
    };
    ok(json!({
        "sessionId": session_id,
        "isLoggedIn": session.is_logged_in(),
        "qrCode": session.qr_code,
        "lastUpdated": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "domain": decoded.domain,
        "domainId": decoded.domain_id,
    }))
}

async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    if require_session(&state, &session_id).await.is_err() {
        return not_found("Session not found");
    }
    // Full cleanup: stop the listener, soft-delete credentials (so it won't auto-reconnect
    // on next boot), and drop from the registry.
    session::cleanup_session(state.clone(), &session_id, "Manual delete").await;
    ok(json!({ "message": "Session disconnected successfully" }))
}

/// `POST /:sessionId/reconnect` — reconnect using saved credentials.
async fn reconnect(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let credentials = match state.store.read_credentials(&session_id).await {
        Some(c) => c,
        None => return not_found("Credentials not found"),
    };
    let login_creds = zca::Credentials {
        imei: credentials.imei.clone(),
        cookie: credentials.cookie.clone(),
        user_agent: credentials.user_agent.clone(),
        language: None,
    };
    let zalo = new_zalo();
    match zalo.login(login_creds).await {
        Ok(api) => {
            let api = Arc::new(api);
            let session = Arc::new(Session { api: api.clone(), qr_code: None });
            state.insert_session(&session_id, session).await;
            setup_message_listener(state.clone(), api.clone(), session_id.clone());
            ok(json!({
                "sessionId": session_id,
                "qrCode": Value::Null,
                "message": "Session reconnected successfully",
            }))
        }
        Err(e) => internal(&e.to_string()),
    }
}

/// `POST /:sessionId/auto-reconnect`.
async fn auto_reconnect_session_by_id(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let credentials = state.store.read_credentials(&session_id).await;
    match credentials {
        Some(c) if c.is_complete() => {
            let success = session::reconnect_session(state.clone(), &session_id, Some(c)).await;
            if success {
                ok(json!({
                    "success": true,
                    "message": "Session reconnected successfully",
                    "sessionId": session_id,
                }))
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "success": false,
                        "message": "Failed to reconnect session",
                        "sessionId": session_id,
                    })),
                )
                    .into_response()
            }
        }
        _ => not_found(&format!(
            "Credentials not found or incomplete for sessionId: {session_id}"
        )),
    }
}

async fn decode_session_id(Path(session_id): Path<String>) -> Response {
    match decode_snowflake(&session_id) {
        Ok(decoded) => ok(json!({ "success": true, "data": decoded })),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": e })),
        )
            .into_response(),
    }
}

// --- messaging --------------------------------------------------------------------------

async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = get_str(&b, "threadId");
    let message = b.get("message").and_then(Value::as_str).map(str::to_string);
    let has_attachments = b.get("attachments").map(|v| !v.is_null()).unwrap_or(false);
    if thread_id.is_none() || (message.is_none() && !has_attachments) {
        return bad_request("Missing required parameters: threadId and message");
    }
    let mut thread_id = thread_id.unwrap();
    // DM: hội thoại có thể đang dùng id NGẮN (backup) nhưng Zalo API gửi cần `userId` DÀI → resolve.
    // Không resolve cho nhóm (groupId đã đúng). Thiếu mapping thì giữ nguyên.
    if !is_group(&b) {
        if let Some(long) = state.store.resolve_user_send_id(&thread_id).await {
            thread_id = long;
        }
    }

    // Download attachments to local files (zca upload expects paths).
    let mut attachment_paths: Vec<String> = vec![];
    if let Some(att) = b.get("attachments") {
        // Mỗi phần tử: chuỗi (đường dẫn/URL) HOẶC `{url, name}` — `name` = tên file gốc khi gửi lại
        // file từ URL Zalo (URL dạng `…/<hash>/<id>` không mang tên/đuôi → chuyển tiếp sẽ mất tên).
        let list: Vec<(String, Option<String>)> = match att {
            Value::Array(a) => a
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some((s.clone(), None)),
                    Value::Object(o) => o.get("url").and_then(Value::as_str).map(|u| {
                        let name = o.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty());
                        (u.to_string(), name.map(str::to_string))
                    }),
                    _ => None,
                })
                .collect(),
            Value::String(s) => vec![(s.clone(), None)],
            _ => vec![],
        };
        for (url, name) in list {
            // File CỤC BỘ (client desktop chạy cùng máy: đường dẫn tuyệt đối hoặc file://) → sao chép
            // vào thư mục tạm (bản gốc KHÔNG bị xoá ở bước dọn dẹp), giữ nguyên tên file.
            let saved = match local_attachment_path(&url) {
                Some(src) => copy_local_attachment(&src),
                None => match name {
                    Some(name) => save_attachment_named(&url, &name).await,
                    None => save_attachment(&url).await,
                },
            };
            if let Some(p) = saved {
                attachment_paths.push(p);
            }
        }
        if attachment_paths.is_empty() {
            return bad_request("Không đọc được file đính kèm nào");
        }
        tracing::info!("Đã xử lý {} file đính kèm", attachment_paths.len());
    }

    // NFC-normalize so mention positions line up (Vietnamese may arrive as NFD).
    let normalized = message.as_ref().map(|m| nfc_normalize(m));

    let mut message_obj = json!({ "msg": normalized });
    if let Some(q) = b.get("quote") {
        if !q.is_null() {
            message_obj["quote"] = q.clone();
        }
    }
    if let Some(mentions) = b.get("mentions").and_then(Value::as_array) {
        let resolved = resolve_positioned_mentions(normalized.as_deref().unwrap_or(""), mentions);
        if !resolved.is_empty() {
            message_obj["mentions"] = json!(resolved);
        }
    }
    if !attachment_paths.is_empty() {
        message_obj["attachments"] = json!(attachment_paths);
    }

    let payload = json!({
        "message": message_obj,
        "threadId": thread_id,
        "type": thread_type_num(&b),
    });

    // `uploadId` (client tự đặt) → phát tiến độ tải tệp lên Zalo qua realtime "upload_progress"
    // {uploadId, threadId, sent, total} (byte, cộng mọi tệp) — chỉ khi % đổi để không dội SSE.
    let progress: Option<zca::apis::UploadProgress> = match get_str(&b, "uploadId") {
        Some(upload_id) if !attachment_paths.is_empty() => {
            let realtime = state.realtime.clone();
            let (sid, tid) = (session_id.clone(), get_str(&b, "threadId").unwrap_or_default());
            let last_pct = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
            Some(std::sync::Arc::new(move |sent: u64, total: u64| {
                let pct = if total == 0 { 100 } else { (sent * 100 / total) as i64 };
                if last_pct.swap(pct, std::sync::atomic::Ordering::Relaxed) == pct {
                    return;
                }
                let _ = realtime.send(crate::services::realtime::RealtimeEvent {
                    session_id: sid.clone(),
                    event: "upload_progress".to_string(),
                    data: json!({ "uploadId": upload_id, "threadId": tid, "sent": sent, "total": total }),
                });
            }))
        }
        _ => None,
    };
    let result = session.api.send_message_with_progress(payload, progress).await;

    // Always clean up temp files (bản sao của file cục bộ nằm trong thư mục con riêng → xoá cả thư mục).
    for p in &attachment_paths {
        let _ = std::fs::remove_file(p);
        if let Some(parent) = std::path::Path::new(p).parent() {
            if parent.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("local-") || n.starts_with("fwd-")) {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    match result {
        Ok(result) => {
            if has_sent_msg_id(&result) {
                ok(json!({ "success": true, "message": "Message sent successfully", "data": result }))
            } else {
                tracing::warn!("send thất bại (Zalo không trả msgId) — data: {}", result);
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "success": false, "message": "Message sent failed", "data": result })),
                )
                    .into_response()
            }
        }
        Err(e) => {
            tracing::error!("send lỗi: {e}");
            api_err(e)
        }
    }
}

/// `result.message?.msgId || result.attachment?.[0]?.msgId` (also tolerates a top-level msgId).
fn has_sent_msg_id(result: &Value) -> bool {
    let msg_id = result
        .get("message")
        .and_then(|m| m.get("msgId"))
        .or_else(|| result.get("msgId"))
        .map(|v| !v.is_null())
        .unwrap_or(false);
    let att_id = result
        .get("attachment")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|a| a.get("msgId"))
        .map(|v| !v.is_null())
        .unwrap_or(false);
    msg_id || att_id
}

async fn send_typing(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    if get_str(&b, "type").is_none() {
        return bad_request("Missing required parameter: type");
    }
    let dest_type = get_str(&b, "destType");
    if !is_group(&b) && dest_type.is_none() {
        return bad_request("Missing required parameter: destType for User thread");
    }

    let mut options = json!({ "type": thread_type_num(&b) });
    if !is_group(&b) {
        options["destType"] = json!(dest_type);
    }
    let payload = json!({ "threadId": thread_id, "options": options });

    match session.api.send_typing_event(payload).await {
        Ok(result) => {
            if result.get("status").and_then(Value::as_i64) == Some(0) {
                ok(json!({ "success": true, "message": "Typing status sent successfully", "data": result }))
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "success": false, "message": "Failed to send typing status", "data": result })),
                )
                    .into_response()
            }
        }
        Err(e) => api_err(e),
    }
}

async fn get_user_info_by_user_id(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = b.get("userId");
    if user_id.map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: userId");
    }
    // Normalize: append `_0` where no underscore suffix is present.
    let ids: Vec<String> = match user_id.unwrap() {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Value::String(s) => vec![s.clone()],
        _ => vec![],
    };
    let ids: Vec<String> = ids
        .into_iter()
        .map(|id| if id.contains('_') { id } else { format!("{id}_0") })
        .collect();

    // get_user_infos nhận MẢNG id (get_user_info chỉ 1 id — nối phẩy sẽ hỏng với nhiều id).
    // `avatarSize` (tuỳ chọn): cỡ avatar muốn lấy (px) — app dùng để xem ảnh đại diện bản lớn.
    let avatar_size = b.get("avatarSize").and_then(Value::as_u64).map(|n| n.clamp(120, 2048) as u32);
    let v2 = session.api.get_user_infos_sized(&ids, avatar_size.unwrap_or(120)).await;
    let mut changed = v2
        .as_ref()
        .ok()
        .and_then(|r| r.get("changed_profiles").cloned())
        .unwrap_or_else(|| json!({}));
    // v2 (endpoint bạn bè) bỏ trống với NGƯỜI LẠ / OA → fallback getprofiles v1 (`friend_ids`).
    let got_v2 = changed.as_object().map(|m| !m.is_empty()).unwrap_or(false);
    if !got_v2 {
        let bare: Vec<String> =
            ids.iter().map(|id| id.split('_').next().unwrap_or(id).to_string()).collect();
        if let Ok(r) = session.api.get_profiles_v1(&bare).await {
            if r.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                changed = r;
            }
        }
    }
    // Chỉ lưu danh bạ với cỡ avatar mặc định (không ghi đè URL avatar nhỏ bằng bản lớn).
    if avatar_size.is_none() && changed.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
        let updated = directory::store_user_info(&state.store, &changed).await;
        directory::announce_profiles(&state.store, &state.realtime, &session_id, &updated).await;
    }
    match v2 {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Get user info successfully",
            "data": {
                "unchanged_profiles": result.get("unchanged_profiles"),
                "phonebook_version": result.get("phonebook_version"),
                "changed_profiles": changed,
            }
        })),
        // v2 lỗi (vd 114 vì toàn người lạ) nhưng v1 có thể đã resolve → vẫn trả changed.
        Err(_) if changed.as_object().map(|m| !m.is_empty()).unwrap_or(false) => ok(json!({
            "success": true,
            "message": "Get user info successfully",
            "data": { "changed_profiles": changed }
        })),
        Err(e) => api_err(e),
    }
}

// --- groups -----------------------------------------------------------------------------

async fn get_all_group(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let result = match session.api.get_all_groups().await {
        Ok(r) => r,
        Err(e) => return api_err(e),
    };

    let grid_ver = result.get("gridVerMap").cloned().unwrap_or(json!({}));
    let group_ids: Vec<String> = grid_ver
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    let mut group_details = vec![];
    for group_id in &group_ids {
        match session.api.get_group_info(group_id).await {
            Ok(info) => {
                let mut entry = json!({
                    "groupId": group_id,
                    "version": grid_ver.get(group_id),
                });
                if let Value::Object(info_map) = info {
                    if let Value::Object(entry_map) = &mut entry {
                        for (k, v) in info_map {
                            entry_map.insert(k, v);
                        }
                    }
                }
                group_details.push(entry);
            }
            Err(e) => {
                tracing::error!("Error getting info for group {group_id}: {e}");
                group_details.push(json!({ "groupId": group_id, "version": grid_ver.get(group_id) }));
            }
        }
    }

    ok(json!({
        "success": true,
        "message": "Get all groups successfully",
        "data": {
            "version": result.get("version"),
            "totalGroups": group_ids.len(),
            "groups": group_details,
        }
    }))
}

async fn get_group_info_by_id(
    State(state): State<Arc<AppState>>,
    Path((session_id, group_id)): Path<(String, String)>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if group_id.is_empty() {
        return bad_request("Missing required parameter: groupId");
    }
    match session.api.get_group_info(&group_id).await {
        Ok(result) => {
            // Cache tên + avatar nhóm để resolve hội thoại nhóm.
            if directory::store_group(&state.store, &group_id, &result).await {
                directory::announce_groups(&state.store, &state.realtime, &session_id, std::slice::from_ref(&group_id)).await;
            }
            let mut data = json!({ "groupId": group_id });
            if let (Value::Object(map), Value::Object(dest)) = (result, &mut data) {
                for (k, v) in map {
                    dest.insert(k, v);
                }
            }
            ok(json!({ "success": true, "message": "Get group info successfully", "data": data }))
        }
        Err(e) => api_err(e),
    }
}

async fn get_group_member_info(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let member_ids = b.get("memberIds");
    if member_ids.map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: memberIds");
    }
    let arr = to_array(member_ids.unwrap());
    match session.api.get_group_members_info(arr).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Get group members info successfully",
            "data": {
                "profiles": result.get("profiles"),
                "unchangeds_profile": result.get("unchangeds_profile"),
            }
        })),
        Err(e) => api_err(e),
    }
}

async fn remove_user_from_group(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    let member_ids = b.get("memberIds");
    if member_ids.map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: memberIds");
    }
    let arr = to_array(member_ids.unwrap());
    match session.api.remove_user_from_group(arr, &group_id).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Users removed from group successfully",
            "data": { "errorMembers": result.get("errorMembers").cloned().unwrap_or(json!([])) }
        })),
        Err(e) => api_err(e),
    }
}

async fn create_group(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let members = b.get("members").and_then(Value::as_array);
    if members.map(|m| m.is_empty()).unwrap_or(true) {
        return bad_request("Missing or invalid required parameter: members");
    }
    let name = get_str(&b, "name").unwrap_or_else(|| chrono::Utc::now().timestamp_millis().to_string());
    let payload = json!({
        "name": name,
        "members": b.get("members"),
        "avatarSource": b.get("avatarSource"),
    });
    match session.api.create_group(payload).await {
        Ok(result) => {
            let group_id = match result.get("groupId") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if !group_id.is_empty() {
                note_created_group(&state, &session.api, &session_id, &group_id, &name).await;
            }
            ok(json!({
                "success": true,
                "message": "Group created successfully",
                "data": {
                    "groupType": result.get("groupType"),
                    "sucessMembers": result.get("sucessMembers"),
                    "groupId": group_id,
                    "errorMembers": result.get("errorMembers"),
                    "error_data": result.get("error_data"),
                }
            }))
        }
        Err(e) => api_err(e),
    }
}

/// Nhóm vừa tạo chưa có tin nào, mà danh sách hội thoại dựng từ tin đã lưu → lưu tên nhóm + một dòng hệ thống
/// "Bạn đã tạo nhóm" để nhóm hiện ngay, rồi hỏi nền thông tin đầy đủ (ảnh, thành viên).
async fn note_created_group(state: &Arc<AppState>, api: &Arc<API>, session_id: &str, group_id: &str, name: &str) {
    let uid = api.get_context().uid.clone();
    let ts = chrono::Utc::now().timestamp_millis();
    state.store.upsert_group(group_id, name, "", None).await;
    let msg = json!({
        "type": 1,
        "threadId": group_id,
        "isSelf": true,
        "data": {
            "msgId": "",
            "cliMsgId": format!("gevt-create-{group_id}"),
            "msgType": "group.event",
            "uidFrom": uid,
            "idTo": group_id,
            "ts": ts,
            "content": format!("Bạn đã tạo nhóm “{name}”"),
        },
    });
    crate::services::message_listener::persist_and_publish(state, &uid, session_id, msg).await;
    directory::refresh_stale_groups(
        state.store.clone(), api.clone(), state.realtime.clone(), session_id.to_string(), vec![group_id.to_string()], true,
    );
}

async fn add_user_to_group(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    let member_ids = b.get("memberIds");
    if member_ids.map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: memberIds");
    }
    let arr = to_array(member_ids.unwrap());
    match session.api.add_user_to_group(arr, &group_id).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Users added to group successfully",
            "data": {
                "errorMemebers": result.get("errorMemebers").cloned().unwrap_or(json!([])),
                "error_data": result.get("error_data").cloned().unwrap_or(json!({})),
            }
        })),
        Err(e) => api_err(e),
    }
}

async fn disperse_group(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    match session.api.disperse_group(&group_id).await {
        Ok(_) => ok(json!({ "success": true, "message": "Group dispersed successfully" })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/group/leave` — rời nhóm. Body: `{ groupId, silent? }` (silent mặc định false).
async fn leave_group(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    let silent = b.get("silent").and_then(Value::as_bool).unwrap_or(false);
    match session.api.leave_group(&group_id, silent).await {
        // Zalo trả 200 kèm `memberError` khi nhóm từ chối (vd không còn là thành viên).
        Ok(r) if r.get("memberError").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) => {
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": "Zalo từ chối yêu cầu rời nhóm này." }))).into_response()
        }
        Ok(_) => ok(json!({ "success": true, "message": "Left group" })),
        Err(e) => api_err(e),
    }
}

async fn change_group_avatar(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    let avatar_url = match get_str(&b, "avatarUrl").or_else(|| get_str(&b, "avatarSource")) {
        Some(v) => v,
        None => return bad_request("Missing required parameter: avatarUrl"),
    };
    let avatar_path = match save_attachment(&avatar_url).await {
        Some(p) => p,
        None => return bad_request("Failed to download avatarUrl"),
    };
    let bytes = std::fs::read(&avatar_path);
    let _ = std::fs::remove_file(&avatar_path);
    let bytes = match bytes {
        Ok(b) => b,
        Err(e) => return internal(&format!("Failed to read avatar: {e}")),
    };
    match session.api.change_group_avatar(&group_id, bytes).await {
        Ok(result) => ok(json!({ "success": true, "message": "Group avatar changed successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

async fn change_group_name(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    let name = match get_str(&b, "name") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: name"),
    };
    match session.api.change_group_name(&group_id, &name).await {
        Ok(result) => ok(json!({ "success": true, "message": "Group name changed successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

async fn enable_group_link(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    match session.api.enable_group_link(&group_id).await {
        Ok(result) => ok(json!({ "success": true, "message": "Group link enabled successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

// --- labels / friends / account ---------------------------------------------------------

async fn get_labels(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match session.api.get_labels().await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Get labels successfully",
            "data": {
                "labelData": result.get("labelData"),
                "version": result.get("version"),
                "lastUpdateTime": result.get("lastUpdateTime"),
            }
        })),
        Err(e) => api_err(e),
    }
}

// --- quick messages (tin nhắn nhanh) ----------------------------------------------------

async fn get_quick_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match session.api.get_quick_message_list().await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Get quick messages successfully",
            "data": result,
        })),
        Err(e) => api_err(e),
    }
}

async fn add_quick_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let keyword = match get_str(&b, "keyword") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: keyword"),
    };
    // `title` là nội dung tin nhắn nhanh (có thể rỗng theo Zalo, nhưng ta yêu cầu để tránh item trống).
    let title = b.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    match session.api.add_quick_message(&keyword, &title).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Add quick message successfully",
            "data": result,
        })),
        Err(e) => api_err(e),
    }
}

async fn update_quick_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let item_id = match b.get("itemId").and_then(Value::as_i64) {
        Some(v) => v,
        None => return bad_request("Missing required parameter: itemId"),
    };
    let keyword = match get_str(&b, "keyword") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: keyword"),
    };
    let title = b.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    match session.api.update_quick_message(item_id, &keyword, &title).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Update quick message successfully",
            "data": result,
        })),
        Err(e) => api_err(e),
    }
}

async fn remove_quick_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Chấp nhận `itemIds: [..]` hoặc `itemId: n` (một id).
    let ids: Vec<i64> = match b.get("itemIds").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(Value::as_i64).collect(),
        None => match b.get("itemId").and_then(Value::as_i64) {
            Some(v) => vec![v],
            None => return bad_request("Missing required parameter: itemIds or itemId"),
        },
    };
    if ids.is_empty() {
        return bad_request("No valid item id provided");
    }
    match session.api.remove_quick_message(ids).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Remove quick message successfully",
            "data": result,
        })),
        Err(e) => api_err(e),
    }
}

async fn send_friend_request(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = match get_str(&b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    let user_id = long_user_id(&state, user_id).await;
    let message = b.get("message").and_then(Value::as_str).unwrap_or("");
    // Nguồn lời mời (mặc định 30 = từ trò chuyện, kèm {uidTo} như trước).
    let source = b.get("source").and_then(Value::as_i64).unwrap_or(30);
    let src_params = match b.get("srcParams") {
        Some(p) if p.is_object() => p.clone(),
        _ if source == 30 => json!({ "uidTo": user_id }),
        _ => Value::Null,
    };
    match session.api.send_friend_request(message, &user_id, source, Some(&src_params)).await {
        Ok(_) => ok(json!({ "success": true, "message": "Friend request sent successfully" })),
        Err(e) => {
            tracing::warn!("friend-request {user_id}: {e}");
            api_err(e)
        }
    }
}

/// `POST /:sessionId/undo-friend-request` — revoke a sent friend request. Body: `{ userId }`.
async fn undo_friend_request(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = match get_str(&b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    let user_id = long_user_id(&state, user_id).await;
    match session.api.undo_friend_request(&user_id).await {
        Ok(_) => ok(json!({ "success": true, "message": "Friend request undone successfully" })),
        Err(e) => {
            tracing::warn!("undo-friend-request {user_id}: {e}");
            api_err(e)
        }
    }
}

/// Id NGẮN (từ backup) → `userId` DÀI mà API bạn bè của Zalo yêu cầu (như `/send`). Không có mapping
/// thì giữ nguyên.
async fn long_user_id(state: &AppState, user_id: String) -> String {
    state.store.resolve_user_send_id(&user_id).await.unwrap_or(user_id)
}

/// Chạy một API "theo userId" (xoá bạn / chặn / bỏ chặn / xoá biệt danh). Body: `{ userId }`.
async fn user_action<F, Fut>(state: &AppState, session_id: &str, b: &Value, message: &str, f: F) -> Response
where
    F: FnOnce(Arc<Session>, String) -> Fut,
    Fut: std::future::Future<Output = zca::Result<Value>>,
{
    let session = match require_session(state, session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = match get_str(b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    match f(session, user_id).await {
        Ok(result) => ok(json!({ "success": true, "message": message, "data": result })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/remove-friend` — huỷ kết bạn. Body: `{ userId }`.
async fn remove_friend(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let resp =
        user_action(&state, &session_id, &b, "Friend removed", |s, uid| async move { s.api.remove_friend(&uid).await })
            .await;
    // Huỷ kết bạn thành công → bỏ khỏi danh bạ ngay (hội thoại hiện lại nhãn "Người lạ").
    if resp.status().is_success() {
        if let (Some(session), Some(uid)) = (state.get_session(&session_id).await, get_str(&b, "userId")) {
            let owner = session.api.get_context().uid.clone();
            state.store.remove_contact(&owner, &uid).await;
        }
    }
    resp
}

/// `POST /:sessionId/block-user` — chặn người dùng. Body: `{ userId }`.
async fn block_user(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    user_action(&state, &session_id, &b, "User blocked", |s, uid| async move { s.api.block_user(&uid).await }).await
}

/// `POST /:sessionId/unblock-user` — bỏ chặn người dùng. Body: `{ userId }`.
async fn unblock_user(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    user_action(&state, &session_id, &b, "User unblocked", |s, uid| async move { s.api.unblock_user(&uid).await })
        .await
}

/// `POST /:sessionId/block-oa` — chặn / bỏ chặn Official Account. Body: `{ userId, block }`
/// (`block` mặc định true).
async fn block_oa(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let block = b.get("block").and_then(Value::as_bool).unwrap_or(true);
    let message = if block { "OA blocked" } else { "OA unblocked" };
    user_action(&state, &session_id, &b, message, |s, uid| async move {
        let id = uid.split('_').next().unwrap_or(&uid).to_string();
        s.api.set_block_oa(&id, block).await
    })
    .await
}

/// `POST /:sessionId/friend-alias` — đặt biệt danh bạn bè. Body: `{ userId, alias }`
/// (`alias` rỗng → xoá biệt danh).
async fn change_friend_alias(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let alias = b.get("alias").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    user_action(&state, &session_id, &b, "Alias updated", |s, uid| async move {
        if alias.is_empty() { s.api.remove_friend_alias(&uid).await } else { s.api.change_friend_alias(&uid, &alias).await }
    })
    .await
}

/// `DELETE /:sessionId/friend-alias` — xoá biệt danh. Body: `{ userId }`.
async fn remove_friend_alias(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    user_action(&state, &session_id, &b, "Alias removed", |s, uid| async move { s.api.remove_friend_alias(&uid).await })
        .await
}

/// `POST /:sessionId/mute` — tắt/bật thông báo hội thoại.
/// Body: `{ threadId, type, mute?: bool (mặc định true), duration?: giây (-1 = tới khi bật lại) }`.
async fn set_mute(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let mute = b.get("mute").and_then(Value::as_bool).unwrap_or(true);
    let duration = b.get("duration").and_then(Value::as_i64).filter(|d| *d > 0).unwrap_or(-1);
    match session.api.set_mute(&thread_id, thread_type_num(&b) == 1, mute, duration).await {
        Ok(result) => ok(json!({ "success": true, "muted": mute, "data": result })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/call` — initiate a call (rings the callee). Body: `{ userId, video? }`.
/// Returns `{ callId, config }`. NOTE: media (audio/video) uses Zalo's native ZRTC layer which is
/// not ported — this only drives the signaling (the callee's device rings).
async fn make_call(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = match get_str(&b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    let video = b.get("video").and_then(Value::as_bool).unwrap_or(false);
    match session.api.request_call(&user_id, video).await {
        Ok(data) => ok(json!({
            "success": true,
            "message": "Call initiated (ringing). Media requires the native ZRTC layer.",
            "data": data
        })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/call/end` — end a call. Body: `{ userId, callId }`.
async fn call_end(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = match get_str(&b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    let call_id = match b.get("callId").and_then(Value::as_i64) {
        Some(v) => v,
        None => return bad_request("Missing required parameter: callId"),
    };
    match session.api.end_call(&user_id, call_id).await {
        Ok(_) => ok(json!({ "success": true, "message": "Call ended" })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/call/cancel` — cancel an outgoing call before answer. Body: `{ userId, callId, video? }`.
async fn call_cancel(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = match get_str(&b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    let call_id = match b.get("callId").and_then(Value::as_i64) {
        Some(v) => v,
        None => return bad_request("Missing required parameter: callId"),
    };
    let video = b.get("video").and_then(Value::as_bool).unwrap_or(false);
    match session.api.cancel_call(&user_id, call_id, video).await {
        Ok(_) => ok(json!({ "success": true, "message": "Call canceled" })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/call/answer` — accept an incoming call (signaling only; no media).
/// Body: `{ callerId, callId, rtpAddress, rtcpAddress, sessionId, video? }` — take these from the
/// incoming `call` event's config.
async fn call_answer(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let caller_id = match get_str(&b, "callerId").or_else(|| get_str(&b, "userId")) {
        Some(v) => v,
        None => return bad_request("Missing required parameter: callerId"),
    };
    let call_id = match b.get("callId").and_then(Value::as_i64) {
        Some(v) => v,
        None => return bad_request("Missing required parameter: callId"),
    };
    let rtp = get_str(&b, "rtpAddress").or_else(|| get_str(&b, "rtpIP")).unwrap_or_default();
    let rtcp = get_str(&b, "rtcpAddress").or_else(|| get_str(&b, "rtcpIP")).unwrap_or_default();
    let session_id_val = get_str(&b, "sessionId").or_else(|| get_str(&b, "sessId")).unwrap_or_default();
    let video = b.get("video").and_then(Value::as_bool).unwrap_or(false);
    match session.api.answer_call(&caller_id, call_id, &rtcp, &rtp, &session_id_val, video).await {
        Ok(data) => ok(json!({ "success": true, "message": "Call answered (signaling only, no media)", "data": data })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/backfill` — app CHỦ ĐỘNG xin bù tin offline (phân trang). Cần khi khởi động
/// app mà phiên ĐANG LIVE (không reconnect → CipherKey không chạy → backfill không tự kích hoạt).
async fn trigger_backfill(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    crate::services::message_listener::start_backfill(&state, &session.api, &session_id).await;
    // Bù lịch sử nhóm qua REST: chỉ chạy khi bật env (endpoint zca-js hiện 404 — xem ghi chú ở hàm).
    if crate::services::message_listener::group_history_enabled() {
        tokio::spawn(crate::services::message_listener::sync_group_histories(
            state.clone(),
            session.api.clone(),
            session_id.clone(),
        ));
    }
    ok(json!({ "success": true, "message": "Backfill triggered" }))
}

/// `GET /:sessionId/user-qr/:userId` — mã QR danh thiếp (contact QR) của một người. Trả
/// `{ data: { qr: "<url ảnh QR>" } }` lấy từ `mget-qr` (map uid→url).
async fn get_user_qr(
    State(state): State<Arc<AppState>>,
    Path((session_id, user_id)): Path<(String, String)>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if user_id.is_empty() {
        return bad_request("Missing required parameter: userId");
    }
    match session.api.get_qr(json!(user_id)).await {
        Ok(result) => {
            // Response là map { "<uid>": "<qr url>" }; lấy đúng url của user_id (fallback: giá trị đầu).
            let qr = result
                .get(&user_id)
                .and_then(Value::as_str)
                .or_else(|| result.as_object().and_then(|o| o.values().find_map(Value::as_str)))
                .unwrap_or_default()
                .to_string();
            ok(json!({ "success": true, "data": { "qr": qr } }))
        }
        Err(e) => api_err(e),
    }
}

async fn get_friend_request_status(
    State(state): State<Arc<AppState>>,
    Path((session_id, user_id)): Path<(String, String)>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    if user_id.is_empty() {
        return bad_request("Missing required parameter: userId");
    }
    let user_id = long_user_id(&state, user_id).await;
    match session.api.get_friend_request_status(&user_id).await {
        Ok(result) if !result.is_null() => ok(json!({
            "success": true,
            "message": "Get friend request status successfully",
            "data": result
        })),
        Ok(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "message": "Failed to get friend request status" })),
        )
            .into_response(),
        Err(e) => api_err(e),
    }
}

/// Pagination query (accepted for parity; `zca::API::get_all_friends` fetches all pages).
#[derive(Deserialize)]
#[allow(dead_code)]
struct FriendQuery {
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    page: Option<u32>,
}

async fn get_all_friend(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(_q): Query<FriendQuery>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    // JS passed (count, page); the documented signature takes no args. Pagination params
    // are accepted for API parity and reconciled with zca later.
    match session.api.get_all_friends().await {
        Ok(result) => {
            let friends = result.as_array().cloned().unwrap_or_default();
            // Lưu danh bạ + profiles để dùng khi nhắn tin tới người trong danh bạ / resolve tên.
            let uid = session.api.get_context().uid.clone();
            directory::store_friends(&state.store, &uid, &friends).await;
            let mapped: Vec<Value> = friends.iter().map(map_friend).collect();
            ok(json!({ "success": true, "message": "Get friends list successfully", "data": mapped }))
        }
        Err(e) => api_err(e),
    }
}

/// Resolve Official Account (OA) / doanh nghiệp theo id — getprofiles/v2 không trả OA (lỗi 114),
/// dùng `/api/enterprise/profiles` ({uids:[…]} id trần). Cache tên+avatar để resolve người gửi.
async fn get_oa_info_by_user_id(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let user_id = b.get("userId");
    if user_id.map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: userId");
    }
    // OA endpoint nhận id TRẦN (không hậu tố `_0`).
    let ids: Vec<String> = match user_id.unwrap() {
        Value::Array(a) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Value::String(s) => vec![s.clone()],
        _ => vec![],
    };
    let ids: Vec<String> =
        ids.into_iter().map(|id| id.split('_').next().unwrap_or(&id).to_string()).collect();

    // v1 (`friend_ids`) resolve được OA / người lạ mà v2 trả 114; enterprise/profiles làm dự phòng.
    let result = match session.api.get_profiles_v1(&ids).await {
        Ok(r) if r.as_object().map(|m| !m.is_empty()).unwrap_or(false) => r,
        _ => match session.api.get_enterprise_profiles(&ids).await {
            Ok(r) => r,
            Err(e) => return api_err(e),
        },
    };
    if result.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
        directory::store_user_info(&state.store, &result).await;
    }
    ok(json!({ "success": true, "message": "Get OA info successfully", "data": result }))
}

// PROBE tạm: đổi id ngắn → noise. body {fids:[...], gids:[...]}
async fn probe_noise_id(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let arr = |k: &str| -> Vec<String> {
        b.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string()))).collect())
            .unwrap_or_default()
    };
    match session.api.get_noise_id(&arr("fids"), &arr("gids")).await {
        Ok(r) => ok(json!({ "success": true, "data": r })),
        Err(e) => api_err(e),
    }
}

async fn get_session_info(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match session.api.fetch_account_info().await {
        Ok(result) => ok(json!({ "success": true, "message": "Get session info successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

async fn find_user_by_phone(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let phone = match get_str(&b, "phoneNumber") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: phoneNumber"),
    };
    match session.api.find_user(&phone).await {
        Ok(result) if !result.is_null() => ok(json!({
            "success": true,
            "message": "User found successfully",
            "data": {
                "avatar": result.get("avatar"), "cover": result.get("cover"),
                "status": result.get("status"), "gender": result.get("gender"),
                "dob": result.get("dob"), "sdob": result.get("sdob"),
                "globalId": result.get("globalId"), "bizPkg": result.get("bizPkg"),
                "uid": result.get("uid"), "zalo_name": result.get("zalo_name"),
                "display_name": result.get("display_name"),
            }
        })),
        Ok(_) => (StatusCode::NOT_FOUND, Json(json!({ "success": false, "message": "User not found" }))).into_response(),
        Err(e) => {
            // Special-case Zalo error code 216 → 404 "User not found".
            if zca_error_code(&e) == Some(216) {
                return (StatusCode::NOT_FOUND, Json(json!({ "success": false, "message": "User not found" }))).into_response();
            }
            api_err(e)
        }
    }
}

// --- media / cards / misc ----------------------------------------------------------------

async fn send_video(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let video_url = match get_str(&b, "videoUrl") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: videoUrl"),
    };
    let thumbnail_url = match get_str(&b, "thumbnailUrl") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: thumbnailUrl"),
    };
    let options = json!({
        "videoUrl": video_url,
        "thumbnailUrl": thumbnail_url,
        "msg": b.get("message"),
        "duration": b.get("duration").and_then(Value::as_i64).unwrap_or(0),
        "width": b.get("width").and_then(Value::as_i64).unwrap_or(1280),
        "height": b.get("height").and_then(Value::as_i64).unwrap_or(720),
        "ttl": b.get("ttl").and_then(Value::as_i64).unwrap_or(0),
    });
    let payload = json!({ "options": options, "threadId": thread_id, "type": thread_type_num(&b) });
    match session.api.send_video(payload).await {
        Ok(result) if !result.get("msgId").map(Value::is_null).unwrap_or(true) => ok(json!({
            "success": true, "message": "Video sent successfully", "data": { "msgId": result.get("msgId") }
        })),
        Ok(_) => (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "message": "Failed to send video" }))).into_response(),
        Err(e) => api_err(e),
    }
}

async fn undo_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let msg_id = match get_str(&b, "msgId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: msgId"),
    };
    let cli_msg_id = match get_str(&b, "cliMsgId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: cliMsgId"),
    };
    let payload = json!({
        "options": { "msgId": msg_id, "cliMsgId": cli_msg_id },
        "threadId": thread_id,
        "type": thread_type_num(&b),
    });
    match session.api.undo(payload).await {
        Ok(result) if result.get("status").and_then(Value::as_i64) == Some(0) => {
            ok(json!({ "success": true, "message": "Message undone successfully" }))
        }
        Ok(_) => (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "message": "Failed to undo message" }))).into_response(),
        Err(e) => {
            let code = zca_error_code(&e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "success": false, "error": e.to_string(), "code": code })),
            )
                .into_response()
        }
    }
}

/// `POST /:sessionId/send-reaction` — bày tỏ cảm xúc với một tin.
/// Body: `{ threadId, type, msgId, cliMsgId, icon, rType?, source? }`.
async fn send_reaction(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let msg_id = match get_str(&b, "msgId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: msgId"),
    };
    let cli_msg_id = match get_str(&b, "cliMsgId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: cliMsgId"),
    };
    // `remove: true` → gỡ cảm xúc của mình khỏi tin (không cần icon).
    let remove = b.get("remove").and_then(Value::as_bool).unwrap_or(false);
    let icon = match get_str(&b, "icon") {
        Some(v) => v,
        None if remove => String::new(),
        None => return bad_request("Missing required parameter: icon"),
    };
    let payload = json!({
        "threadId": thread_id,
        "type": thread_type_num(&b),
        "msgId": msg_id,
        "cliMsgId": cli_msg_id,
        "icon": icon,
        "remove": remove,
        "rType": b.get("rType"),
        "source": b.get("source"),
    });
    match session.api.add_reaction(payload).await {
        Ok(result) => {
            // Ghi ngay vào bảng reactions (không chờ sự kiện selfListen vọng về) → tải lại lịch sử
            // vẫn thấy cảm xúc của mình; đồng thời báo các client khác.
            let me = session.api.get_own_id();
            let stored_icon = if remove { "" } else { icon.as_str() };
            if state.store.upsert_reaction(&me, &msg_id, &cli_msg_id, &me, stored_icon, now_ms_i64()).await {
                let reactions = state.store.message_reactions(&me, &msg_id, &cli_msg_id).await;
                let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                    session_id: session_id.clone(),
                    event: "reaction".to_string(),
                    data: json!({ "convId": thread_id, "msgId": msg_id, "cliMsgId": cli_msg_id, "reactions": reactions }),
                });
            }
            ok(json!({ "success": true, "message": "Reaction sent successfully", "data": result }))
        }
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/forward-message` — chuyển tiếp một tin tới nhiều hội thoại.
/// Body: `{ threadIds: [..], type, message, ttl?, reference? }`.
async fn forward_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut thread_ids = b.get("threadIds").cloned().unwrap_or(Value::Null);
    if !thread_ids.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
        return bad_request("Missing required parameter: threadIds");
    }
    // DM có thể đang dùng id NGẮN (backup) nhưng Zalo cần `userId` DÀI — như `send_message`.
    if !is_group(&b) {
        for id in thread_ids.as_array_mut().into_iter().flatten() {
            if let Some(long) = state.store.resolve_user_send_id(id.as_str().unwrap_or_default()).await {
                *id = json!(long);
            }
        }
    }
    // MEDIA forward: body kèm `mediaInfo` (object nội dung gốc) + `mediaType` (số). Khi KHÔNG có
    // mediaInfo thì cần `message` (text forward).
    let has_media = b.get("mediaInfo").map(Value::is_object).unwrap_or(false);
    if !has_media && get_str(&b, "message").is_none() {
        return bad_request("Missing required parameter: message");
    }
    let payload = json!({
        "message": b.get("message").cloned().unwrap_or(Value::Null),
        "threadIds": thread_ids,
        "type": thread_type_num(&b),
        "ttl": b.get("ttl").and_then(Value::as_i64).unwrap_or(0),
        "reference": b.get("reference"),
        "mediaInfo": b.get("mediaInfo"),
        "mediaType": b.get("mediaType"),
    });
    match session.api.forward_message(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Message forwarded successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

/// `POST /:sessionId/unread-mark` — đánh dấu hội thoại CHƯA ĐỌC. Body: `{ threadId, type }`.
async fn add_unread_mark(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let payload = json!({ "threadId": thread_id, "type": thread_type_num(&b) });
    match session.api.add_unread_mark(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Marked as unread", "data": result })),
        Err(e) => api_err(e),
    }
}

/// `DELETE /:sessionId/unread-mark` — bỏ dấu CHƯA ĐỌC. Body: `{ threadId, type }`.
async fn remove_unread_mark(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let payload = json!({ "threadId": thread_id, "type": thread_type_num(&b) });
    match session.api.remove_unread_mark(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Unread mark removed", "data": result })),
        Err(e) => api_err(e),
    }
}

/// Danh sách ghim từ kết quả `/api/pinconvers/list` — `{ conversations: ["g<gid>", "u<uid>", "m1"], version }`:
/// bỏ "m1", gỡ tiền tố g/u để ra convId thuần (khớp convId zacord đang dùng).
fn parse_pinned(result: &Value) -> Vec<String> {
    result
        .get("conversations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "m1")
        .map(|s| if s.starts_with('g') || s.starts_with('u') { &s[1..] } else { s })
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
}

/// Lấy danh sách hội thoại ghim từ Zalo, lưu vào DB (`pinned_conversations`). Danh sách đổi so với
/// bản đã lưu (hoặc `notify`) → phát "pin_changed" để UI đồng bộ lại ngay. Trả (danh sách, version).
pub(crate) async fn refresh_pinned_conversations(
    state: &AppState,
    api: &zca::API,
    session_id: &str,
    uid: &str,
    notify: bool,
) -> Result<(Vec<String>, Value), zca::Error> {
    let result = api.get_pinned_conversations().await?;
    let pinned = parse_pinned(&result);
    let changed = !uid.is_empty() && state.store.set_pinned_conversations(uid, &pinned);
    if changed || notify {
        let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
            session_id: session_id.to_string(),
            event: "pin_changed".to_string(),
            data: json!({ "pinned": pinned }),
        });
    }
    Ok((pinned, result.get("version").cloned().unwrap_or(Value::Null)))
}

/// `POST /:sessionId/pin-conversation` — ghim/bỏ ghim hội thoại (đồng bộ server Zalo).
/// Body: `{ threadId, type, pin }` (pin=true → ghim, false → bỏ ghim; mặc định ghim).
async fn pin_conversation(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let is_group = thread_type_num(&b) == 1;
    let pin = b.get("pin").and_then(Value::as_bool).unwrap_or(true);
    let res = if pin {
        session.api.pin_conversation(&thread_id, is_group).await
    } else {
        session.api.unpin_conversation(&thread_id, is_group).await
    };
    match res {
        Ok(result) => {
            state.store.set_conversation_pinned(&session.api.get_context().uid, &thread_id, pin);
            ok(json!({ "success": true, "pinned": pin, "data": result }))
        }
        Err(e) => api_err(e),
    }
}

/// `GET /:sessionId/pinned-conversations` — danh sách hội thoại đã ghim trên server (id có tiền tố g/u).
async fn get_pinned_conversations(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    match refresh_pinned_conversations(&state, &session.api, &session_id, &uid, false).await {
        Ok((pinned, version)) => ok(json!({ "success": true, "pinned": pinned, "version": version })),
        // Zalo lỗi (mất mạng…) → trả bản đã lưu trong DB nếu có.
        Err(e) => {
            let cached = state.store.pinned_conversations(&uid);
            if cached.is_empty() {
                api_err(e)
            } else {
                ok(json!({ "success": true, "pinned": cached, "cached": true }))
            }
        }
    }
}

/// `POST /:sessionId/reminder` — tạo nhắc hẹn trong hội thoại.
/// Body: `{ threadId, type, title, emoji?, startTime?, repeat? }`.
async fn create_reminder(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let title = match get_str(&b, "title") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: title"),
    };
    let payload = json!({
        "threadId": thread_id,
        "type": thread_type_num(&b),
        "title": title,
        "emoji": b.get("emoji"),
        "startTime": b.get("startTime"),
        "repeat": b.get("repeat"),
    });
    match session.api.create_reminder(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Reminder created successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

/// `PUT /:sessionId/reminder` — sửa một nhắc hẹn.
/// Body: `{ threadId, type, topicId, title, emoji?, startTime?, repeat? }`.
async fn edit_reminder(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let topic_id = match get_str(&b, "topicId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: topicId"),
    };
    let title = match get_str(&b, "title") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: title"),
    };
    let payload = json!({
        "threadId": thread_id,
        "type": thread_type_num(&b),
        "topicId": topic_id,
        "title": title,
        "emoji": b.get("emoji"),
        "startTime": b.get("startTime"),
        "repeat": b.get("repeat"),
    });
    match session.api.edit_reminder(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Reminder updated successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

/// `DELETE /:sessionId/reminder` — xoá một nhắc hẹn. Body: `{ threadId, type, reminderId }`.
async fn remove_reminder(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let reminder_id = match get_str(&b, "reminderId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: reminderId"),
    };
    let payload = json!({ "threadId": thread_id, "type": thread_type_num(&b), "reminderId": reminder_id });
    match session.api.remove_reminder(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Reminder removed successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

/// Chuẩn hoá một nhắc hẹn (shape user/group khác nhau) về một dạng phẳng cho UI.
fn normalize_reminder(r: &Value, thread_id: &str, is_group: bool, thread_name: &str) -> Value {
    let id = r
        .get("reminderId")
        .or_else(|| r.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let title = r
        .get("params")
        .and_then(|p| p.get("title"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let creator = r
        .get("creatorUid")
        .or_else(|| r.get("creatorId"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    json!({
        "reminderId": id,
        "threadId": thread_id,
        "type": if is_group { "group" } else { "user" },
        "title": title,
        "startTime": r.get("startTime").and_then(Value::as_i64).unwrap_or(0),
        "repeat": r.get("repeat").and_then(Value::as_i64).unwrap_or(0),
        "emoji": r.get("emoji").and_then(Value::as_str).unwrap_or("⏰"),
        "creatorId": creator,
        "threadName": thread_name,
    })
}

#[derive(Deserialize)]
struct ReminderQuery {
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
    #[serde(rename = "type")]
    thread_type: Option<String>,
}

fn query_is_group(t: &Option<String>) -> bool {
    matches!(t.as_deref(), Some("group") | Some("1"))
}

/// Mục trong bảng ghim → tin dạng GET /messages (đủ để hiện trên thanh ghim). None = mục không phải tin nhắn (ghi
/// chú, bình chọn, nhắc hẹn).
fn pinned_topic_message(topic: &Value, conv: &str, my_uid: &str, is_group: bool) -> Option<Value> {
    let p = topic_params(topic)?;
    let text = |k: &str| match p.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let (msg_id, cli_msg_id) = (text("global_msg_id"), text("client_msg_id"));
    if [&msg_id, &cli_msg_id].iter().all(|id| id.is_empty() || *id == "0") {
        return None;
    }
    let from = match text("senderUid") {
        id if id == "0" => my_uid.to_string(),
        id => id,
    };
    let title = text("title");
    let shown = if !title.is_empty() {
        title
    } else if !text("thumb").is_empty() {
        "🖼 Hình ảnh".into()
    } else {
        "Tin nhắn".into()
    };
    // cliMsgId của Zalo thường là mốc thời gian (ms) lúc gửi → biết phải nạp lùi tới đâu khi nhảy tới tin.
    let ts = cli_msg_id.parse::<i64>().ok().filter(|t| (1_300_000_000_000..4_000_000_000_000).contains(t)).unwrap_or(0);
    Some(json!({
        "convId": conv, "threadType": if is_group { 1 } else { 0 }, "msgId": msg_id, "cliMsgId": cli_msg_id, "fromId": from,
        "name": text("senderName"), "type": "webchat", "msgType": 1, "content": shown, "ts": ts,
    }))
}

/// `params` của một mục trên bảng ghim (Zalo trả chuỗi JSON hoặc object).
fn topic_params(topic: &Value) -> Option<Value> {
    match topic.get("params") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
        Some(v) => Some(v.clone()),
        None => None,
    }
}

/// Bảng ghim của hội thoại: (các mục, version của bảng). Nhóm → `/api/board/pin/list`; chat riêng →
/// `/api/friendboard/list` (mỗi mục có thể là chuỗi JSON).
async fn pin_board(api: &zca::API, conv: &str, is_group: bool) -> Result<(Vec<Value>, Value), zca::errors::Error> {
    let list = |v: Option<&Value>| -> Vec<Value> {
        let parsed = match v {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        parsed
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| match t {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                t => Some(t.clone()),
            })
            .collect()
    };
    if is_group {
        let board = match api.get_pinned_topics(conv).await {
            Ok(v) => v,
            // 265 = "đã mới nhất" so với boardVersion 0 → nhóm chưa từng ghim gì.
            Err(zca::errors::Error::Api(e)) if e.code == Some(265) => Value::Null,
            Err(e) => return Err(e),
        };
        let items = list(["items", "topics"].iter().find_map(|k| board.get(*k).filter(|v| !v.is_null())));
        Ok((items, board.get("boardVersion").cloned().unwrap_or(json!(0))))
    } else {
        let board = api.get_friend_pinned_topics(conv).await?;
        let items = list(["data", "topics", "items"].iter().find_map(|k| board.get(*k).filter(|v| !v.is_null())));
        Ok((items, board.get("version").cloned().unwrap_or(json!(0))))
    }
}

/// `params` để ghim một tin (dạng GET /messages) — theo `getTopicDataFromMessage` của Zalo PC. Trả (params, emoji).
fn pin_topic_params(m: &Value, my_uid: &str) -> (Value, &'static str) {
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let from = match text(m, "fromId") {
        id if id.is_empty() || id == "0" => my_uid.to_string(),
        id => id,
    };
    let mut p = json!({
        "client_msg_id": text(m, "cliMsgId"), "global_msg_id": text(m, "msgId"),
        "senderUid": from, "senderName": text(m, "name"),
    });
    let content = m.get("content").cloned().unwrap_or(Value::Null);
    let thumb = ["thumb", "thumbUrl", "normalUrl", "href", "oriUrl"].iter().map(|k| text(&content, k)).find(|u| !u.is_empty()).unwrap_or_default();
    let title = match &content {
        Value::String(s) => s.clone(),
        c => [text(c, "title"), text(c, "description"), text(c, "desc")].into_iter().find(|t| !t.is_empty()).unwrap_or_default(),
    };
    // msg_type = CLI_MSG_TYPE_* của Zalo PC.
    let (msg_type, emoji) = match text(m, "type").as_str() {
        "chat.photo" => (32, "🌄"),
        "chat.doodle" => (37, "🌄"),
        "chat.gif" => (49, "🌄"),
        "chat.video.msg" => (44, "🎬"),
        "share.file" => (46, "📎"),
        "chat.sticker" => (36, "📌"),
        "chat.voice" => (31, "📌"),
        "chat.location.new" => (43, "📌"),
        "chat.recommended" => (38, "📎"),
        _ => (1, "📌"),
    };
    p["msg_type"] = json!(msg_type);
    match msg_type {
        32 | 37 | 49 | 44 => {
            p["thumb"] = json!(thumb);
            p["title"] = json!(title);
        }
        46 => {
            p["title"] = json!(title);
            p["extra"] = content.get("params").cloned().unwrap_or(Value::Null);
        }
        36 => p["extra"] = json!(content.to_string()),
        38 => {
            let action = text(&content, "action");
            p["href"] = json!(text(&content, "href"));
            p["thumb"] = json!(text(&content, "thumb"));
            p["title"] = json!(title);
            p["linkCaption"] = json!(title);
            p["extra"] = json!(json!({ "action": action }).to_string());
        }
        _ => p["title"] = json!(title),
    }
    (p, emoji)
}

/// Mục trên bảng ghim ứng với tin (msgId / cliMsgId) — "0" và rỗng không dùng để so.
fn find_pin_topic<'a>(items: &'a [Value], msg_id: &str, cli_msg_id: &str) -> Option<&'a Value> {
    let same = |p: &Value, k: &str, id: &str| {
        let v = match p.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        !id.is_empty() && id != "0" && v == id
    };
    items.iter().find(|t| topic_params(t).is_some_and(|p| same(&p, "global_msg_id", msg_id) || same(&p, "client_msg_id", cli_msg_id)))
}

/// `GET /:sessionId/pinned-messages?threadId=&type=` — các tin đang ghim, theo thứ tự trên bảng ghim (nhóm lẫn chat riêng).
async fn list_pinned_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<ReminderQuery>,
) -> Response {
    let conv = match &q.thread_id {
        Some(t) if !t.is_empty() => t.clone(),
        _ => return bad_request("Missing required parameter: threadId"),
    };
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let is_group = query_is_group(&q.thread_type);
    let items = match pin_board(&session.api, &conv, is_group).await {
        Ok((items, _)) => items,
        Err(e) if is_group => return api_err(e),
        // Bảng ghim chat riêng không phải tài khoản / hội thoại nào cũng có → coi như chưa ghim gì.
        Err(e) => {
            tracing::debug!("[Session {session_id}] bảng ghim chat riêng {conv}: {e}");
            Vec::new()
        }
    };
    let uid = session.api.get_context().uid.clone();
    let mut messages = Vec::new();
    for topic in &items {
        let Some(m) = pinned_topic_message(topic, &conv, &uid, is_group) else { continue };
        let id = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or_default();
        // Có tin gốc trong kho → dùng nó (đủ loại nội dung, tên người gửi, thời điểm thật).
        let stored = state.store.find_message(&uid, &conv, id("msgId"), id("cliMsgId")).await;
        messages.push(stored.unwrap_or(m));
    }
    ok(json!({ "messages": messages }))
}

/// `POST /:sessionId/pin-message` — ghim / bỏ ghim một tin (bảng ghim của nhóm hoặc của chat riêng).
/// Body: `{ threadId, type, msgId, cliMsgId, pin }` (pin mặc định true).
async fn pin_message(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let Some(conv) = get_str(&b, "threadId") else { return bad_request("Missing required parameter: threadId") };
    let (msg_id, cli_msg_id) = (get_str(&b, "msgId").unwrap_or_default(), get_str(&b, "cliMsgId").unwrap_or_default());
    if [&msg_id, &cli_msg_id].iter().all(|id| id.is_empty() || *id == "0") {
        return bad_request("Missing required parameter: msgId / cliMsgId");
    }
    let pin = b.get("pin").and_then(Value::as_bool).unwrap_or(true);
    let group = is_group(&b);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let api = &session.api;
    let uid = api.get_context().uid.clone();
    let result = if pin {
        let Some(m) = state.store.find_message(&uid, &conv, &msg_id, &cli_msg_id).await else {
            return not_found("Không tìm thấy tin cần ghim");
        };
        let (params, emoji) = pin_topic_params(&m, &uid);
        if group {
            api.pin_group_message(&conv, &params, emoji).await
        } else {
            match pin_board(api, &conv, false).await {
                Ok((_, version)) => api.pin_friend_message(&conv, &params, emoji, &version).await,
                Err(e) => Err(e),
            }
        }
    } else {
        match pin_board(api, &conv, group).await {
            Ok((items, version)) => match find_pin_topic(&items, &msg_id, &cli_msg_id) {
                Some(t) => {
                    let id = t.get("id").or_else(|| t.get("topicId")).cloned().unwrap_or(Value::Null);
                    let ty = t.get("type").or_else(|| t.get("topicType")).and_then(Value::as_i64).unwrap_or(2);
                    if group {
                        api.unpin_group_topic(&conv, &id, ty, &version).await
                    } else {
                        api.unpin_friend_topic(&conv, &id, ty, &version).await
                    }
                }
                None => Ok(Value::Null), // đã không còn trên bảng ghim
            },
            Err(e) => Err(e),
        }
    };
    match result {
        Ok(data) => {
            let _ = state.realtime.send(crate::services::realtime::RealtimeEvent {
                session_id: session_id.clone(),
                event: "pinned_messages".to_string(),
                data: json!({ "convId": conv }),
            });
            ok(json!({ "success": true, "pinned": pin, "data": data }))
        }
        Err(e) => api_err(e),
    }
}

#[derive(Deserialize)]
struct ReadersQuery {
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
    /// Thời điểm gửi (ms) của tin cần biết ai đã xem.
    ts: Option<i64>,
}

/// `GET /:sessionId/read-state?threadId=` — tin của tôi đã được xem tới đâu: `{supported, maxTs}` (ms; 0 = chưa ai xem).
async fn read_state(State(state): State<Arc<AppState>>, Path(session_id): Path<String>, Query(q): Query<ReadersQuery>) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let conv = q.thread_id.unwrap_or_default();
    let mine = state.store.user_id_aliases(&uid).await;
    // Cloud của tôi: không có người xem khác.
    if conv.is_empty() || mine.contains(&conv) {
        return ok(json!({ "supported": false }));
    }
    ok(json!({ "supported": true, "maxTs": state.store.seen_upto(&uid, &conv, &mine) }))
}

/// `GET /:sessionId/readers?threadId=&ts=` — ai đã xem tin gửi lúc `ts`: `{readers: [{userId, name, avatar, at}]}`.
async fn list_readers(State(state): State<Arc<AppState>>, Path(session_id): Path<String>, Query(q): Query<ReadersQuery>) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let (conv, ts) = (q.thread_id.unwrap_or_default(), q.ts.unwrap_or(0));
    let mine = state.store.user_id_aliases(&uid).await;
    let mut readers: Vec<Value> = Vec::new();
    let mut known: Vec<String> = Vec::new();
    let mut unnamed = Vec::new();
    for (id, at) in state.store.seen_readers(&uid, &conv, ts) {
        // Một người có thể xuất hiện dưới cả id ngắn lẫn id dài.
        let person = state.store.canonical_uid(&id).await;
        if mine.contains(&id) || mine.contains(&person) || known.contains(&person) {
            continue;
        }
        let (name, avatar) = state.store.resolve_profile(&id).await.unwrap_or_default();
        if name.is_empty() {
            unnamed.push(id.clone());
        }
        readers.push(json!({ "userId": id, "name": name, "avatar": avatar, "at": at }));
        known.push(person);
    }
    if !unnamed.is_empty() {
        directory::resolve_unknowns(
            state.store.clone(), session.api.clone(), state.realtime.clone(), session_id.clone(), unnamed, Vec::new(),
        );
    }
    ok(json!({ "readers": readers }))
}

/// `GET /:sessionId/reminders?threadId=&type=` — danh sách nhắc hẹn của MỘT hội thoại (đã chuẩn hoá).
async fn list_reminders(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<ReminderQuery>,
) -> Response {
    let thread_id = match q.thread_id {
        Some(t) if !t.is_empty() => t,
        _ => return bad_request("Missing required parameter: threadId"),
    };
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let is_group = query_is_group(&q.thread_type);
    let payload = json!({ "threadId": thread_id, "type": if is_group { 1 } else { 0 } });
    match session.api.get_list_reminder(payload).await {
        Ok(Value::Array(items)) => {
            let reminders: Vec<Value> = items
                .iter()
                .map(|r| normalize_reminder(r, &thread_id, is_group, ""))
                .collect();
            let count = reminders.len();
            ok(json!({ "reminders": reminders, "count": count }))
        }
        Ok(_) => ok(json!({ "reminders": [], "count": 0 })),
        Err(e) => api_err(e),
    }
}

/// `GET /:sessionId/reminders/inbox` — GOM nhắc hẹn của mọi hội thoại thành một hộp thư đến.
/// Quét tối đa 150 hội thoại gần nhất (concurrency 8) để tránh quá tải, log phần bị cắt.
async fn reminders_inbox(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Response {
    use futures_util::stream::{self, StreamExt};
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let convs = state.store.list_conversations(&uid).await;

    const SCAN_CAP: usize = 150;
    let total = convs.len();
    let scanned: Vec<(String, bool, String)> = convs
        .into_iter()
        .take(SCAN_CAP)
        .filter_map(|c| {
            let id = c.get("convId").and_then(Value::as_str)?.to_string();
            if id.is_empty() {
                return None;
            }
            let is_group = c.get("threadType").and_then(Value::as_i64).unwrap_or(0) == 1;
            let name = c.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            Some((id, is_group, name))
        })
        .collect();
    if total > SCAN_CAP {
        tracing::info!("reminders_inbox: quét {SCAN_CAP}/{total} hội thoại gần nhất (bỏ qua phần còn lại)");
    }

    let api = session.api.clone();
    let results: Vec<Value> = stream::iter(scanned)
        .map(|(thread_id, is_group, name)| {
            let api = api.clone();
            async move {
                let payload = json!({ "threadId": thread_id, "type": if is_group { 1 } else { 0 } });
                match api.get_list_reminder(payload).await {
                    Ok(Value::Array(items)) => items
                        .iter()
                        .map(|r| normalize_reminder(r, &thread_id, is_group, &name))
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                }
            }
        })
        .buffer_unordered(8)
        .collect::<Vec<Vec<Value>>>()
        .await
        .into_iter()
        .flatten()
        .collect();

    // Sắp xếp theo thời điểm nhắc tăng dần (sắp đến hạn lên đầu).
    let mut reminders = results;
    reminders.sort_by_key(|r| r.get("startTime").and_then(Value::as_i64).unwrap_or(0));
    let count = reminders.len();
    ok(json!({ "reminders": reminders, "count": count }))
}

async fn send_card(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let user_id = match get_str(&b, "userId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: userId"),
    };
    let options = json!({
        "userId": user_id,
        "phoneNumber": b.get("phoneNumber"),
        "ttl": b.get("ttl").and_then(Value::as_i64).unwrap_or(0),
    });
    let payload = json!({ "options": options, "threadId": thread_id, "type": thread_type_num(&b) });
    match session.api.send_card(payload).await {
        Ok(result) if !result.get("msgId").map(Value::is_null).unwrap_or(true) => ok(json!({
            "success": true, "message": "Card sent successfully", "data": { "msgId": result.get("msgId") }
        })),
        Ok(_) => (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "message": "Failed to send card" }))).into_response(),
        Err(e) => api_err(e),
    }
}

async fn send_bank_card(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    if b.get("binBank").map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: binBank");
    }
    if get_str(&b, "numAccBank").is_none() {
        return bad_request("Missing required parameter: numAccBank");
    }
    let payload = json!({
        "payload": {
            "binBank": b.get("binBank"),
            "numAccBank": b.get("numAccBank"),
            "nameAccBank": b.get("nameAccBank"),
        },
        "threadId": thread_id,
        "type": thread_type_num(&b),
    });
    match session.api.send_bank_card(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Bank card sent successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

async fn send_link(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let link = match get_str(&b, "link") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: link"),
    };
    let options = json!({ "link": link, "msg": b.get("msg"), "ttl": b.get("ttl") });
    let payload = json!({ "options": options, "threadId": thread_id, "type": thread_type_num(&b) });
    match session.api.send_link(payload).await {
        Ok(result) => ok(json!({ "success": true, "message": "Link sent successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

// --- polls ------------------------------------------------------------------------------

async fn create_poll(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let group_id = match get_str(&b, "groupId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: groupId"),
    };
    if get_str(&b, "question").is_none() {
        return bad_request("Missing required parameter: question");
    }
    let options = b.get("options").and_then(Value::as_array);
    if options.map(|o| o.is_empty()).unwrap_or(true) {
        return bad_request("Missing or invalid required parameter: options");
    }
    let poll_options = json!({
        "question": b.get("question"),
        "options": b.get("options"),
        "expiredTime": b.get("expiredTime").and_then(Value::as_i64).unwrap_or(0),
        "pinAct": b.get("pinAct").and_then(Value::as_bool).unwrap_or(false),
        "allowMultiChoices": b.get("allowMultiChoices").and_then(Value::as_bool).unwrap_or(false),
        "allowAddNewOption": b.get("allowAddNewOption").and_then(Value::as_bool).unwrap_or(false),
        "hideVotePreview": b.get("hideVotePreview").and_then(Value::as_bool).unwrap_or(false),
        "isAnonymous": b.get("isAnonymous").and_then(Value::as_bool).unwrap_or(false),
    });
    let payload = json!({ "options": poll_options, "groupId": group_id });
    match session.api.create_poll(payload).await {
        Ok(result) => ok(json!({
            "success": true,
            "message": "Poll created successfully",
            "data": {
                "creator": result.get("creator"), "question": result.get("question"),
                "options": result.get("options"), "joined": result.get("joined"),
                "closed": result.get("closed"), "poll_id": result.get("poll_id"),
                "allow_multi_choices": result.get("allow_multi_choices"),
                "allow_add_new_option": result.get("allow_add_new_option"),
                "is_anonymous": result.get("is_anonymous"), "poll_type": result.get("poll_type"),
                "created_time": result.get("created_time"), "updated_time": result.get("updated_time"),
                "expiried_time": result.get("expiried_time"),
                "is_hide_vote_preview": result.get("is_hide_vote_preview"),
                "num_vote": result.get("num_vote"),
            }
        })),
        Err(e) => api_err(e),
    }
}

async fn get_poll_details(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let poll_id = match get_str(&b, "pollId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: pollId"),
    };
    match session.api.get_poll_detail(&poll_id).await {
        Ok(result) => ok(json!({ "success": true, "message": "Get poll details successfully", "data": result })),
        Err(e) => api_err(e),
    }
}

async fn lock_poll(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let poll_id = match get_str(&b, "pollId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: pollId"),
    };
    match session.api.lock_poll(&poll_id).await {
        Ok(_) => ok(json!({ "success": true, "message": "Poll locked successfully" })),
        Err(e) => api_err(e),
    }
}

// --- stickers ---------------------------------------------------------------------------

async fn get_sticker_details(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let sticker_ids = b.get("stickerIds");
    if sticker_ids.map(Value::is_null).unwrap_or(true) {
        return bad_request("Missing required parameter: stickerIds");
    }
    let arr = to_array(sticker_ids.unwrap());
    if arr.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        return bad_request("stickerIds array cannot be empty");
    }
    match session.api.get_stickers_detail(arr).await {
        Ok(result) => {
            let mapped: Vec<Value> = result
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|s| {
                            json!({
                                "id": s.get("id"), "cateId": s.get("cateId"), "type": s.get("type"),
                                "stickerUrl": s.get("stickerUrl"),
                                "stickerSpriteUrl": s.get("stickerSpriteUrl"),
                                "stickerWebpUrl": s.get("stickerWebpUrl"),
                                "totalFrames": s.get("totalFrames"), "duration": s.get("duration"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if result.is_array() {
                ok(json!({ "success": true, "message": "Get sticker details successfully", "data": mapped }))
            } else {
                (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "message": "Failed to get sticker details" }))).into_response()
            }
        }
        Err(e) => api_err(e),
    }
}

async fn send_sticker(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let thread_id = match get_str(&b, "threadId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: threadId"),
    };
    let sticker_id = match get_str(&b, "stickerId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: stickerId"),
    };
    let cate_id = match get_str(&b, "cateId") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: cateId"),
    };
    let sticker_type = match get_str(&b, "stickerType") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: stickerType"),
    };
    let payload = json!({
        "sticker": { "id": sticker_id, "cateId": cate_id, "type": sticker_type },
        "threadId": thread_id,
        "type": thread_type_num(&b),
        "options": { "msg": b.get("message") },
    });
    match session.api.send_sticker(payload).await {
        Ok(result) if !result.get("msgId").map(Value::is_null).unwrap_or(true) => ok(json!({
            "success": true, "message": "Sticker sent successfully", "data": { "msgId": result.get("msgId") }
        })),
        Ok(_) => (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "message": "Failed to send sticker" }))).into_response(),
        Err(e) => api_err(e),
    }
}

/// `POST /media {kind, keyword?, id?, offset?, limit?}` — truy vấn kho sticker / GIF của Zalo cho bảng
/// chọn (picker) của client; trả NGUYÊN dữ liệu Zalo trong `data`.
///   kind: stickerCategories | stickerCategory | stickerCategoryInfo | stickerSearch
///       | gifTrending | gifSearch | gifCategories | gifsByCategory
async fn media_query(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let num = |k: &str, default: i64| {
        b.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(default)
    };
    let keyword = b.get("keyword").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (id, offset, limit) = (num("id", 0), num("offset", 0).max(0), num("limit", 30).clamp(1, 100));
    let api = &session.api;
    let result = match get_str(&b, "kind").as_deref() {
        Some("stickerCategories") => match api.get_sticker_categories().await {
            Ok(v) => Ok(resolve_sticker_categories(v).await),
            Err(e) => Err(e),
        },
        Some("stickerCategory") => api.get_sticker_category_stickers(id).await,
        Some("stickerCategoryInfo") => api.get_sticker_category_info(id).await,
        Some("stickerSearch") if !keyword.is_empty() => api.search_stickers(&keyword, limit).await,
        Some("gifTrending") => api.get_gif_trending(offset, limit).await,
        Some("gifSearch") if !keyword.is_empty() => api.search_gifs(&keyword, offset, limit).await,
        Some("gifCategories") => api.get_gif_categories(offset, limit).await,
        Some("gifsByCategory") => api.get_gifs_by_category(id, offset, limit).await,
        _ => return bad_request("Invalid kind or missing keyword"),
    };
    match result {
        Ok(data) => ok(json!({ "success": true, "data": data })),
        Err(e) => api_err(e),
    }
}

/// Zalo trả danh mục bộ sticker gián tiếp: `{ data: [], dataUrl, exCateIds }` — danh sách thật nằm ở
/// `dataUrl` (JSON tĩnh, gzip). Tải về, bỏ bộ ẩn/bị loại, mới nhất trước, chỉ giữ field client cần.
async fn resolve_sticker_categories(v: Value) -> Value {
    let mut list: Vec<Value> = v.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
    if list.is_empty() {
        if let Some(url) = v.get("dataUrl").and_then(Value::as_str).filter(|u| u.starts_with("http")) {
            let fetched = async {
                let resp = reqwest::Client::new().get(url).timeout(Duration::from_secs(20)).send().await.ok()?;
                resp.json::<Value>().await.ok()
            }
            .await;
            list = fetched.and_then(|d| d.as_array().cloned()).unwrap_or_default();
        }
    }
    let excluded: Vec<i64> = v
        .get("exCateIds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let int = |c: &Value, k: &str| c.get(k).and_then(Value::as_i64).unwrap_or(0);
    let mut out: Vec<Value> = list
        .iter()
        .filter(|c| int(c, "is_hidden") == 0 && int(c, "status") == 0 && int(c, "price") <= 0)
        .filter(|c| !excluded.contains(&int(c, "id")))
        .map(|c| {
            json!({
                "id": c.get("id"), "name": c.get("name"), "iconUrl": c.get("iconUrl"),
                "thumbImg": c.get("thumbImg"), "totalImage": c.get("totalImage"),
            })
        })
        .collect();
    out.sort_by_key(|c| std::cmp::Reverse(c.get("id").and_then(Value::as_i64).unwrap_or(0)));
    json!(out)
}

/// `POST /send-gif {threadId, type, href, thumb?, width?, height?, contentId?, src?}` — gửi GIF theo URL.
async fn send_gif(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let mut b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(mut thread_id) = get_str(&b, "threadId") else {
        return bad_request("Missing required parameter: threadId");
    };
    if get_str(&b, "href").is_none() {
        return bad_request("Missing required parameter: href");
    }
    if !is_group(&b) {
        if let Some(long) = state.store.resolve_user_send_id(&thread_id).await {
            thread_id = long;
        }
    }
    b["threadId"] = json!(thread_id);
    b["type"] = json!(thread_type_num(&b));
    match session.api.send_gif(b).await {
        Ok(result) if !result.get("msgId").map(Value::is_null).unwrap_or(true) => {
            ok(json!({ "success": true, "message": "GIF sent successfully", "data": result }))
        }
        Ok(result) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "message": "Failed to send GIF", "data": result })),
        )
            .into_response(),
        Err(e) => api_err(e),
    }
}

async fn suggest_sticker_by_keyword(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let keyword = match get_str(&b, "keyword") {
        Some(v) => v,
        None => return bad_request("Missing required parameter: keyword"),
    };
    match session.api.get_stickers(&keyword).await {
        Ok(result) if result.is_array() => ok(json!({
            "success": true,
            "message": "Get sticker suggestions successfully",
            "data": { "keyword": keyword, "stickerIds": result }
        })),
        Ok(_) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "message": "Failed to get sticker suggestions", "data": { "keyword": keyword, "stickerIds": [] } })),
        )
            .into_response(),
        Err(e) => api_err(e),
    }
}

// --- sync messages (SSE) ----------------------------------------------------------------

#[derive(Deserialize, Default)]
struct SyncBody {
    #[serde(rename = "timeoutMs")]
    timeout_ms: Option<u64>,
}

/// `POST /:sessionId/sync-messages` — SSE stream with `start | progress | done | error`.
async fn sync_messages(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let session = match state.get_session(&session_id).await {
        Some(s) => s,
        None => {
            return (StatusCode::NOT_FOUND, Json(json!({ "success": false, "error": "Session not found" }))).into_response()
        }
    };

    // Not logged in unless context has uid + secretKey.
    let ctx = session.api.get_context();
    if ctx.uid.is_empty() || !ctx.is_session() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "success": false, "error": "Session not logged in" }))).into_response();
    }

    let timeout_ms = body
        .and_then(|j| serde_json::from_value::<SyncBody>(j.0).ok())
        .and_then(|s| s.timeout_ms)
        .filter(|&t| t > 0)
        .unwrap_or(180_000);

    let uid = ctx.uid.clone();
    let api = session.api.clone();
    let (tx, rx) = unbounded_channel::<Event>();

    tokio::spawn(async move {
        let _ = tx.send(sse("start", json!({ "sessionId": session_id, "uid": uid })));

        let (ptx, mut prx) = unbounded_channel::<String>();
        let tx_fwd = tx.clone();
        let sid_fwd = session_id.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(m) = prx.recv().await {
                tracing::info!("[sync {sid_fwd}] {m}");
                let _ = tx_fwd.send(sse("progress", json!({ "message": m })));
            }
        });

        // Giữ bản sao để resolve tên/avatar SAU khi import xong (sync_messages_to_store nuốt `state`).
        let store2 = state.store.clone();
        let realtime2 = state.realtime.clone();
        let api2 = api.clone();
        let ptx2 = ptx.clone();
        let state2 = state.clone();

        match sync_messages_to_store(state, api, &session_id, timeout_ms, ptx).await {
            Ok(result) => {
                // Resolve TÊN + AVATAR cho user / nhóm / người lạ / OA của mọi hội thoại vừa đồng bộ:
                //  (1) danh bạ bạn bè + nhóm đang tham gia (get_all_friends / get_all_groups +
                //      get_group_info — các API Groups trong Postman),
                //  (2) người lạ + OA + người gửi trong nhóm (getprofiles v2→v1 fallback).
                // Danh bạ + nhóm mình tham gia (id dài) — nhanh.
                let _ = ptx2.send("Đang lấy danh bạ & nhóm...".to_string());
                directory::populate_directory_inner(
                    store2.clone(), api2.clone(), result.uid.clone(), realtime2.clone(), session_id.clone(),
                ).await;

                // ENRICH tin SYNC: id GỐC (ngắn) → znoise → id NOISE (dài) → getUserInfo/getGroupInfo
                // → lưu tên/avatar theo id ngắn. Đây là cách giải quyết dual-id cho tin cũ từ ĐT.
                let (users, groups) = store2.sync_resolve_targets(&result.uid).await;
                let _ = ptx2.send(format!(
                    "Đổi id ngắn→dài & lấy tên/avatar cho {} người + {} nhóm...",
                    users.len(), groups.len()
                ));
                let ptx_log = ptx2.clone();
                directory::enrich_synced(
                    &store2, &api2, &realtime2, &session_id, &result.uid, users, groups,
                    move |m| { let _ = ptx_log.send(m.to_string()); },
                ).await;
                let _ = ptx2.send("Đã lấy xong tên & avatar.".to_string());

                // Gộp hội thoại 1-1 trùng: tin backup mang id NGẮN, tin realtime mang userId DÀI → hai dòng
                // cùng một người (dòng id ngắn hiện "Người lạ"). Bảng đối chiếu ngắn→dài chỉ có SAU bước
                // enrich ở trên; lần gộp lúc nạp danh bạ (populate_directory_inner) chạy trước đó nên lần
                // đồng bộ đầu tiên trên máy mới gần như không gộp được ai.
                let moved = store2.consolidate_dm_ids(&result.uid).await;
                if moved > 0 {
                    let _ = ptx2.send(format!("Gộp hội thoại 1-1 trùng: dời {moved} tin sang id chính."));
                }

                // Trạng thái GHIM: bản sao lưu từ điện thoại không chứa → hỏi lại Zalo danh sách ghim,
                // lưu vào DB và báo UI (pin_changed) để các hội thoại ghim hiện đúng sau đồng bộ.
                let _ = ptx2.send("Đang cập nhật hội thoại đã ghim...".to_string());
                match refresh_pinned_conversations(&state2, &api2, &session_id, &result.uid, true).await {
                    Ok((pinned, _)) => {
                        let _ = ptx2.send(format!("Đã cập nhật {} hội thoại đã ghim.", pinned.len()));
                    }
                    Err(e) => {
                        let _ = ptx2.send(format!("Không lấy được danh sách ghim: {e}"));
                    }
                }

                let _ = tx.send(sse(
                    "done",
                    json!({ "success": true, "conversations": result.conversations, "messages": result.messages, "uid": result.uid }),
                ));
            }
            Err(e) => {
                tracing::error!("[sync {session_id}] error: {e}");
                let _ = tx.send(sse("error", json!({ "success": false, "error": e.to_string() })));
            }
        }
        drop(ptx2);
        let _ = forwarder.await;
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|ev| (Ok::<Event, Infallible>(ev), rx))
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

// --- utility functions ------------------------------------------------------------------

/// `Array.isArray(x) ? x : [x]`.
fn to_array(v: &Value) -> Value {
    match v {
        Value::Array(_) => v.clone(),
        other => json!([other]),
    }
}

/// Map a friend object to the explicit field subset the JS controller returned.
fn map_friend(f: &Value) -> Value {
    let keys = [
        "userId", "username", "displayName", "zaloName", "avatar", "bgavatar", "cover",
        "gender", "dob", "sdob", "status", "phoneNumber", "isFr", "isBlocked",
        "lastActionTime", "lastUpdateTime", "isActive", "key", "type", "isActivePC",
        "isActiveWeb", "isValid", "userKey", "accountStatus", "oaInfo", "user_mode",
        "globalId", "bizPkg", "createdTs", "oa_status",
    ];
    let mut obj = serde_json::Map::new();
    for k in keys {
        obj.insert(k.to_string(), f.get(k).cloned().unwrap_or(Value::Null));
    }
    Value::Object(obj)
}

/// Minimal Unicode NFC normalization. The JS used `String.prototype.normalize("NFC")`;
/// Rust's std has no normalizer, so we pass the string through unchanged (positions are
/// already byte-indexed here). Noted deviation — a `unicode-normalization` dep would make
/// this exact if NFD input proves common in practice.
fn nfc_normalize(s: &str) -> String {
    s.to_string()
}

/// `resolvePositionedMentions` — validate client-supplied `[{ uid, pos, len }]`.
fn resolve_positioned_mentions(message: &str, mentions: &[Value]) -> Vec<Value> {
    let msg_len = message.chars().count() as i64;
    let mut result = vec![];
    for m in mentions {
        let pos = m.get("pos").and_then(Value::as_i64);
        let len = m.get("len").and_then(Value::as_i64);
        let (pos, len) = match (pos, len) {
            (Some(p), Some(l)) => (p, l),
            _ => {
                tracing::warn!("Bỏ qua mention không đúng định dạng: {m}");
                continue;
            }
        };
        let uid = sanitize_uid(m.get("uid"));
        let uid = match uid {
            Some(u) => u,
            None => {
                tracing::warn!("Bỏ qua mention có uid không hợp lệ: {m}");
                continue;
            }
        };
        if pos < 0 || len <= 0 || pos + len > msg_len {
            tracing::warn!("Bỏ qua mention có pos/len vượt ngoài message: {m}");
            continue;
        }
        result.push(json!({ "pos": pos, "len": len, "uid": uid }));
    }
    result
}

/// `sanitizeUid` — keep digits only, `None` if nothing remains.
fn sanitize_uid(v: Option<&Value>) -> Option<String> {
    let s = match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return None,
    };
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

/// Đính kèm là file cục bộ? Nhận `file://…` hoặc đường dẫn tuyệt đối tới một file đang tồn tại.
fn local_attachment_path(src: &str) -> Option<std::path::PathBuf> {
    let raw = match src.strip_prefix("file://") {
        Some(rest) => zca::crypto::percent_decode(rest),
        None if src.starts_with('/') => src.to_string(),
        None => return None,
    };
    let path = std::path::PathBuf::from(raw);
    path.is_file().then_some(path)
}

/// Sao chép file cục bộ vào `./attachments/local-<ts>-<n>/<tên gốc>` rồi trả đường dẫn bản sao.
fn copy_local_attachment(src: &std::path::Path) -> Option<String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::path::Path::new("./attachments")
        .join(format!("local-{}-{seq}", chrono::Utc::now().timestamp_millis()));
    std::fs::create_dir_all(&dir).ok()?;
    let dst = dir.join(src.file_name()?);
    std::fs::copy(src, &dst).ok()?;
    Some(dst.to_string_lossy().to_string())
}

/// `saveAttachment(url)` — download to `./attachments/<clean> <ts><ext>`, returning the path.
/// Tải `url` về file mang ĐÚNG tên `name` (thư mục con riêng để không đè/không phải thêm hậu tố).
/// Dùng khi chuyển tiếp file Zalo: giữ nguyên tên + đuôi gốc. Link hết hạn (HTTP lỗi) → None.
async fn save_attachment_named(url: &str, name: &str) -> Option<String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let safe: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' || c == '\0' || c.is_control() { '_' } else { c })
        .collect();
    let safe = safe.trim().trim_start_matches('.').to_string();
    let safe = if safe.is_empty() { "file".to_string() } else { safe };
    let resp = reqwest::Client::new()
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36")
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::warn!("Không tải được file đính kèm {safe}: HTTP {}", resp.status());
        return None;
    }
    let dir = std::path::Path::new("./attachments").join(format!(
        "fwd-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(&safe);
    let bytes = resp.bytes().await.ok()?;
    std::fs::write(&path, &bytes).ok()?;
    let path_str = path.to_string_lossy().to_string();
    tracing::info!("Đã lưu file đính kèm: {path_str}");
    Some(path_str)
}

async fn save_attachment(url: &str) -> Option<String> {
    // Ảnh Zalo mặc định phục vụ biến thể `.jxl` (JPEG-XL): URL `.jxl` lại 301-redirect và không
    // decode được như ảnh → nếu gửi lại sẽ thành FILE `.jxl`. Biến thể `.jpg` (cùng path, đổi
    // `/jxl/`→`/jpg/` + đuôi) LUÔN tồn tại và trả JPEG 200 → đổi sang để tải/upload lại dạng ảnh.
    let rewritten = if url.contains("/jxl/") || url.ends_with(".jxl") {
        url.replace("/jxl/", "/jpg/").trim_end_matches(".jxl").to_string() + if url.ends_with(".jxl") { ".jpg" } else { "" }
    } else {
        url.to_string()
    };
    let url = rewritten.as_str();
    let base = url.split('?').next().unwrap_or(url);
    let file_name = base.rsplit('/').next().unwrap_or("file");
    let (stem, url_ext) = match file_name.rfind('.') {
        Some(i) => (&file_name[..i], file_name[i..].to_string()),
        None => (file_name, String::new()),
    };

    let client = reqwest::Client::new();
    // `Accept` ưu tiên định dạng ảnh chuẩn: ảnh Zalo có URL đuôi `.jxl` (JPEG-XL) phục vụ qua
    // content-negotiation — nếu không gợi ý, CDN trả JXL và ta coi là FILE (gửi .jxl thay vì ảnh).
    let resp = client
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36")
        .header("Accept", "image/jpeg,image/png,image/webp,image/gif,video/mp4,*/*;q=0.5")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::warn!("Không tải được file đính kèm {url}: HTTP {}", resp.status());
        return None;
    }

    // Phần mở rộng THEO Content-Type cho media (để `is_image`/upload nhận đúng loại); fallback = đuôi URL.
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let ext = match ctype.as_str() {
        "image/jpeg" | "image/jpg" => ".jpg".to_string(),
        "image/png" => ".png".to_string(),
        "image/webp" => ".webp".to_string(),
        "image/gif" => ".gif".to_string(),
        "video/mp4" => ".mp4".to_string(),
        _ => url_ext,
    };

    // Remove runs of >=10 digits (unix timestamps) with optional surrounding space/underscore.
    let cleaned = strip_timestamps(stem);
    let now = chrono::Utc::now().timestamp_millis();
    let output = if cleaned.is_empty() {
        format!("{now}{ext}")
    } else {
        format!("{cleaned} {now}{ext}")
    };

    let dir = std::path::Path::new("./attachments");
    if std::fs::create_dir_all(dir).is_err() {
        return None;
    }
    let path = dir.join(&output);

    let bytes = resp.bytes().await.ok()?;
    std::fs::write(&path, &bytes).ok()?;

    let path_str = path.to_string_lossy().to_string();
    tracing::info!("Đã lưu file đính kèm: {path_str} (content-type: {ctype})");
    Some(path_str)
}

/// Manual port of the `/[ _]?\d{10,}[ _]?/g → ' '` + whitespace-collapse cleanup.
fn strip_timestamps(stem: &str) -> String {
    let chars: Vec<char> = stem.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        // Count a digit run.
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        if j - i >= 10 {
            // Drop optional leading/trailing space/underscore around the run.
            while out.ends_with(' ') || out.ends_with('_') {
                out.pop();
            }
            out.push(' ');
            let mut k = j;
            if k < chars.len() && (chars[k] == ' ' || chars[k] == '_') {
                k += 1;
            }
            i = k;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    // Collapse runs of 2+ spaces, trim.
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.trim().to_string()
}

/// Epoch ms hiện tại.
pub(crate) fn now_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod pinned_tests {
    use super::{parse_pinned, pinned_topic_message};

    #[test]
    fn pinned_topics_become_messages() {
        let t = json!({ "id": "1", "params": "{\"global_msg_id\":\"77\",\"client_msg_id\":\"1766600000000\",\"senderUid\":\"0\",\"senderName\":\"An\",\"title\":\"họp 9h\"}" });
        let m = pinned_topic_message(&t, "g1", "me", true).unwrap();
        assert_eq!((&m["msgId"], &m["fromId"], &m["content"], &m["ts"]), (&json!("77"), &json!("me"), &json!("họp 9h"), &json!(1766600000000i64)));
        assert!(pinned_topic_message(&json!({ "params": "{\"title\":\"ghi chú\"}" }), "g1", "me", true).is_none());
        assert!(pinned_topic_message(&json!({ "params": {"global_msg_id": 0, "client_msg_id": "0"} }), "g1", "me", true).is_none());
    }

    #[test]
    fn message_becomes_pin_topic_and_is_found_again() {
        use super::{find_pin_topic, pin_topic_params};
        let m = json!({ "msgId": "77", "cliMsgId": "1766600000000", "fromId": "0", "name": "An", "type": "webchat", "content": "họp 9h" });
        let (p, emoji) = pin_topic_params(&m, "me");
        assert_eq!((&p["global_msg_id"], &p["senderUid"], &p["title"], &p["msg_type"], emoji), (&json!("77"), &json!("me"), &json!("họp 9h"), &json!(1), "📌"));
        let photo = json!({ "msgId": "78", "cliMsgId": "5", "fromId": "9", "type": "chat.photo", "content": { "href": "h", "thumb": "t", "title": "ảnh" } });
        let (p, _) = pin_topic_params(&photo, "me");
        assert_eq!((&p["thumb"], &p["title"], &p["msg_type"], &p["senderUid"]), (&json!("t"), &json!("ảnh"), &json!(32), &json!("9")));
        let board = [json!({ "id": 1, "type": 0, "params": "{\"title\":\"ghi chú\"}" }), json!({ "id": 2, "type": 2, "params": p.to_string() })];
        assert_eq!(find_pin_topic(&board, "78", "").unwrap()["id"], 2);
        assert_eq!(find_pin_topic(&board, "0", "5").unwrap()["id"], 2);
        assert!(find_pin_topic(&board, "0", "").is_none() && find_pin_topic(&board, "79", "6").is_none());
    }

    use serde_json::json;

    #[test]
    fn strips_prefix_and_skips_cloud() {
        let r = json!({ "conversations": ["g123", "u456", "m1", "", "789"], "version": 1 });
        assert_eq!(parse_pinned(&r), vec!["123", "456", "789"]);
        assert!(parse_pinned(&json!({})).is_empty());
    }
}
