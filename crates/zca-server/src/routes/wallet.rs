// SPDX-License-Identifier: GPL-3.0-or-later
//
// Ví QR — tài khoản ngân hàng đã lưu. Ví chung của máy, không cần đăng nhập kênh chat nào; nội dung được mã hoá trong
// SQLite (Store::wallet_*).
//   GET    /wallet?kind=&convId=   {accounts: […]} mới nhất trước; có convId → chỉ mục lưu từ hội thoại đó của kênh `kind`
//   POST   /wallet                 {kind, convId, threadType, bin, bankName, account, holder, amount, purpose, vietqr,
//                                   qrImage, logo, label, msgId, cliMsgId} → {id}
//   DELETE /wallet/:id

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use super::session::{body_or_empty, ok};
use crate::error::bad_request;
use crate::session::AppState;

#[derive(Deserialize)]
pub struct WalletQuery {
    kind: Option<String>,
    #[serde(rename = "convId")]
    conv_id: Option<String>,
}

pub async fn list(State(state): State<Arc<AppState>>, Query(q): Query<WalletQuery>) -> Response {
    let mut accounts = state.store.wallet_list();
    if let Some(conv) = q.conv_id.filter(|c| !c.is_empty()) {
        let kind = q.kind.unwrap_or_else(|| "zalo".into());
        accounts.retain(|a| a["convId"] == conv.as_str() && a["kind"] == kind.as_str());
    }
    ok(json!({ "accounts": accounts }))
}

pub async fn save(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    if b.get("account").and_then(Value::as_str).is_none_or(|a| a.trim().is_empty()) {
        return bad_request("Thiếu số tài khoản");
    }
    match state.store.wallet_save(&b) {
        Some(id) => ok(json!({ "success": true, "id": id })),
        None => crate::error::internal("Không ghi được Ví QR"),
    }
}

pub async fn remove(State(state): State<Arc<AppState>>, Path(id): Path<i64>) -> Response {
    ok(json!({ "success": state.store.wallet_delete(id) }))
}
