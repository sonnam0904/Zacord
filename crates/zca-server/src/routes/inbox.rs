// SPDX-License-Identifier: GPL-3.0-or-later
//
// Hộp thư đến (kiểu Discord) — các API phụ trợ:
//   GET    /:sessionId/mentions?limit=&beforeTs=        tin trong nhóm nhắc tới mình (@tên / @All)
//   GET    /:sessionId/scheduled                         tin hẹn giờ chưa gửi / gửi lỗi
//   POST   /:sessionId/scheduled                         {threadId, type, message?, attachments?, mentions?, quote?, sendAt}
//   PATCH  /:sessionId/scheduled/:id                     {sendAt} — đổi giờ / "Gửi ngay" / thử lại
//   DELETE /:sessionId/scheduled/:id
//   GET    /:sessionId/friend-requests                   lời mời kết bạn đã nhận
//   POST   /:sessionId/friend-requests/:userId/accept|reject
//
// Tin hẹn giờ do `services::scheduler` gửi (gọi lại POST /send của chính server khi đến hạn).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::session::{api_err, body_or_empty, get_str, now_ms_i64, ok, require_session, thread_type_num};
use crate::error::bad_request;
use crate::session::AppState;

#[derive(Deserialize)]
pub struct PageQuery {
    limit: Option<usize>,
    #[serde(rename = "beforeTs")]
    before_ts: Option<i64>,
}

pub async fn mentions(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<PageQuery>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let limit = q.limit.unwrap_or(30).clamp(1, 200);
    let messages = state.store.mentions(&uid, limit, q.before_ts.unwrap_or(0)).await;
    ok(json!({ "count": messages.len(), "messages": messages }))
}

/// `GET /:sessionId/me` — id của chính mình (id dài + các id ngắn) và tên hiển thị: client dùng để bỏ
/// qua tin do mình gửi khi báo thông báo mới.
pub async fn me(State(state): State<Arc<AppState>>, Path(session_id): Path<String>) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let (ids, names) = state.store.own_ids(&uid).await;
    ok(json!({ "uid": uid, "ids": ids, "names": names }))
}

#[derive(Deserialize)]
pub struct BankQuery {
    #[serde(rename = "convId")]
    conv_id: Option<String>,
}

/// `GET /:sessionId/bank-accounts?convId=` — Ví QR (tài khoản ngân hàng đã lưu).
pub async fn list_bank_accounts(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(q): Query<BankQuery>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    let conv = q.conv_id.filter(|c| !c.is_empty());
    ok(json!({ "accounts": state.store.bank_accounts(&uid, conv.as_deref()).await }))
}

/// `POST /:sessionId/bank-accounts` — lưu tài khoản ngân hàng {convId, threadType, bin, bankName, account,
/// holder, amount, purpose, vietqr, qrImage, logo, label, msgId, cliMsgId}.
pub async fn save_bank_account(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    match state.store.save_bank_account(&uid, &b).await {
        Some(id) => ok(json!({ "success": true, "id": id })),
        None => bad_request("Thiếu số tài khoản"),
    }
}

pub async fn delete_bank_account(
    State(state): State<Arc<AppState>>,
    Path((session_id, id)): Path<(String, i64)>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    ok(json!({ "success": state.store.delete_bank_account(&uid, id).await }))
}

pub async fn list_scheduled(State(state): State<Arc<AppState>>, Path(session_id): Path<String>) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    ok(json!({ "scheduled": state.store.list_scheduled(&uid).await }))
}

pub async fn add_scheduled(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(thread_id) = get_str(&b, "threadId") else { return bad_request("Missing required parameter: threadId") };
    let message = b.get("message").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let attachments = b.get("attachments").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    if message.is_empty() && attachments == 0 {
        return bad_request("Tin hẹn giờ cần nội dung hoặc file đính kèm");
    }
    let send_at = b.get("sendAt").and_then(Value::as_i64).unwrap_or(0);
    if send_at <= now_ms_i64() {
        return bad_request("Thời điểm gửi phải ở tương lai");
    }
    let uid = session.api.get_context().uid.clone();
    // Body lưu nguyên để gửi qua POST /send lúc đến hạn (bỏ sendAt).
    let mut send_body = b.clone();
    if let Some(o) = send_body.as_object_mut() {
        o.remove("sendAt");
    }
    let preview = if message.is_empty() { format!("📎 {attachments} file đính kèm") } else { message.clone() };
    match state
        .store
        .add_scheduled(&uid, &session_id, &thread_id, thread_type_num(&b), &send_body, &preview, send_at)
        .await
    {
        Some(id) => ok(json!({ "success": true, "id": id })),
        None => crate::error::internal("Không lưu được tin hẹn giờ"),
    }
}

pub async fn delete_scheduled(
    State(state): State<Arc<AppState>>,
    Path((session_id, id)): Path<(String, i64)>,
) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let uid = session.api.get_context().uid.clone();
    ok(json!({ "success": state.store.delete_scheduled(&uid, id).await }))
}

pub async fn reschedule(
    State(state): State<Arc<AppState>>,
    Path((session_id, id)): Path<(String, i64)>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let send_at = b.get("sendAt").and_then(Value::as_i64).unwrap_or_else(now_ms_i64);
    let uid = session.api.get_context().uid.clone();
    ok(json!({ "success": state.store.reschedule(&uid, id, send_at).await }))
}

/// Lời mời kết bạn ĐÃ NHẬN (recommType 2) từ danh sách gợi ý của Zalo.
pub async fn friend_requests(State(state): State<Arc<AppState>>, Path(session_id): Path<String>) -> Response {
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    match session.api.get_friend_recommendations().await {
        Ok(data) => {
            let requests: Vec<Value> = data
                .get("recommItems")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| item.get("dataInfo"))
                .filter(|info| info.get("recommType").and_then(Value::as_i64) == Some(2))
                .map(|info| {
                    let s = |k: &str| info.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    let name = if s("displayName").is_empty() { s("zaloName") } else { s("displayName") };
                    json!({
                        "userId": s("userId"),
                        "name": name,
                        "avatar": s("avatar"),
                        "message": info.pointer("/recommInfo/message").and_then(Value::as_str).unwrap_or(""),
                        "time": info.get("recommTime").and_then(Value::as_i64).unwrap_or(0),
                        "seen": info.get("isSeenFriendReq").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect();
            ok(json!({ "count": requests.len(), "requests": requests }))
        }
        Err(e) => api_err(e),
    }
}

/// Body tuỳ chọn `{name, avatar}` (tên/avatar người gửi lời mời) → ghi luôn vào danh bạ khi chấp nhận.
pub async fn answer_friend_request(
    State(state): State<Arc<AppState>>,
    Path((session_id, user_id, action)): Path<(String, String, String)>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let result = match action.as_str() {
        "accept" => session.api.accept_friend_request(&user_id).await,
        "reject" => session.api.reject_friend_request(&user_id).await,
        _ => return bad_request("action phải là accept hoặc reject"),
    };
    match result {
        Ok(data) => {
            if action == "accept" {
                // Thành bạn bè ngay → hội thoại hết nhãn "Người lạ" mà không chờ nạp lại danh bạ.
                let owner = session.api.get_context().uid.clone();
                let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                state.store.add_contact(&owner, &user_id, &s("name"), &s("avatar")).await;
            }
            ok(json!({ "success": true, "data": data }))
        }
        Err(e) => api_err(e),
    }
}
