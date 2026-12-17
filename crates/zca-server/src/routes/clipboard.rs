// SPDX-License-Identifier: GPL-3.0-or-later
//
// Lịch sử Clipboard Manager của app (dùng chung mọi phiên). Nội dung được MÃ HOÁ trong SQLite
// (AES-256-GCM, khoá dẫn xuất HKDF-SHA-512 — services::vault); API trả bản giải mã cho app trên máy.
//   GET  /clipboard          [{text, ts, pinned, external}] mới nhất trước
//   POST /clipboard/add      {text, external?, ts?, pinned?}  hoặc  {items: [ {…}, … ]} (nhập hàng loạt)
//   POST /clipboard/pin      {text, pinned}
//   POST /clipboard/remove   {text}
//   POST /clipboard/clear    {keepPinned?: true}
//   POST /clipboard/purge    {retentionHours, maxItems}

use std::sync::Arc;

use axum::extract::State;
use axum::response::Response;
use axum::Json;
use serde_json::{json, Value};

use super::session::{body_or_empty, ok};
use crate::error::bad_request;
use crate::session::AppState;

fn text_arg(b: &Value) -> Option<&str> {
    b.get("text").and_then(Value::as_str).filter(|t| !t.is_empty())
}

pub async fn list(State(state): State<Arc<AppState>>) -> Response {
    ok(json!({ "items": state.store.clip_list() }))
}

pub async fn add(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    let items: Vec<Value> = match b.get("items").and_then(Value::as_array) {
        Some(items) => items.clone(),
        None => vec![b],
    };
    let now = chrono::Utc::now().timestamp_millis();
    let mut added = 0;
    for it in &items {
        let Some(text) = text_arg(it) else { continue };
        let ts = it.get("ts").and_then(Value::as_i64).filter(|t| *t > 0).unwrap_or(now);
        let external = it.get("external").and_then(Value::as_bool).unwrap_or(false);
        let pinned = it.get("pinned").and_then(Value::as_bool);
        state.store.clip_add(text, ts, external, pinned);
        added += 1;
    }
    if added == 0 {
        return bad_request("Thiếu text");
    }
    ok(json!({ "success": true, "added": added }))
}

pub async fn pin(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    let Some(text) = text_arg(&b) else { return bad_request("Thiếu text") };
    state.store.clip_set_pinned(text, b.get("pinned").and_then(Value::as_bool).unwrap_or(true));
    ok(json!({ "success": true }))
}

pub async fn remove(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    let Some(text) = text_arg(&b) else { return bad_request("Thiếu text") };
    state.store.clip_remove(text);
    ok(json!({ "success": true }))
}

pub async fn clear(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    state.store.clip_clear(b.get("keepPinned").and_then(Value::as_bool).unwrap_or(true));
    ok(json!({ "success": true }))
}

pub async fn purge(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    let hours = b.get("retentionHours").and_then(Value::as_i64).unwrap_or(0);
    let max = b.get("maxItems").and_then(Value::as_i64).unwrap_or(0);
    state.store.clip_purge(hours, max);
    ok(json!({ "success": true }))
}
