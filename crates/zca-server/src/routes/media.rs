// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thư viện ảnh / video / file trên máy (services::media_library) — dùng chung mọi phiên:
//   GET   /media-library            trạng thái: cấu hình, số file, dung lượng, đang chờ, tác vụ đang chạy
//   PATCH /media-library            {enabled?, dir?, includeFiles?, maxFileMb?} — đổi dir → chuyển file
//   POST  /media-library/export     {path, password?} — sao lưu TOÀN BỘ (database + ảnh / video / file) thành .7z;
//                                   có password → kèm lịch sử clipboard mã hoá bằng khoá sinh từ mật khẩu
//   POST  /media-library/import     {path, password?} — khôi phục .7z: gộp database (không trùng) + giải nén ảnh /
//                                   video / file; password mở lịch sử clipboard đi kèm (sai → dừng, chưa gộp gì)
//   POST  /media-library/retry      thử tải lại các file lỗi / bị bỏ qua

use std::sync::Arc;

use axum::extract::State;
use axum::response::Response;
use axum::Json;
use serde_json::{json, Value};

use super::session::{body_or_empty, ok};
use crate::error::bad_request;
use crate::services::media_library;
use crate::session::AppState;

pub async fn status(State(state): State<Arc<AppState>>) -> Response {
    ok(media_library::status(&state.store))
}

pub async fn update(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    match media_library::update(&state.store, &b) {
        Ok(()) => ok(media_library::status(&state.store)),
        Err(e) => bad_request(&e),
    }
}

fn password_arg(b: &Value) -> Option<String> {
    b.get("password").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_string)
}

fn path_arg(b: &Value) -> Option<String> {
    b.get("path").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_string)
}

pub async fn export(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    let Some(path) = path_arg(&b) else { return bad_request("Thiếu path") };
    match media_library::start_export(&state.store, &path, password_arg(&b)) {
        Ok(()) => ok(json!({ "success": true })),
        Err(e) => bad_request(&e),
    }
}

pub async fn import(State(state): State<Arc<AppState>>, body: Option<Json<Value>>) -> Response {
    let b = body_or_empty(body);
    let Some(path) = path_arg(&b) else { return bad_request("Thiếu path") };
    match media_library::start_import(&state.store, &path, password_arg(&b)) {
        Ok(()) => ok(json!({ "success": true })),
        Err(e) => bad_request(&e),
    }
}

pub async fn retry(State(state): State<Arc<AppState>>) -> Response {
    media_library::retry_failed(&state.store);
    ok(json!({ "success": true }))
}
