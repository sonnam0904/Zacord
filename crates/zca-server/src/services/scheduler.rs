// SPDX-License-Identifier: GPL-3.0-or-later
//
// Gửi tin nhắn hẹn giờ (bảng `scheduled_messages`): mỗi 10 giây lấy các tin đến hạn rồi gửi bằng cách
// gọi POST /session/<id>/send của CHÍNH server — dùng lại toàn bộ logic gửi (resolve id DM, file đính
// kèm, mention, trích dẫn). Lỗi → status 'failed' + lý do (client cho thử lại / xoá).

use std::sync::Arc;
use std::time::Duration;

use crate::session::AppState;

pub fn spawn(state: Arc<AppState>, port: u16) {
    tokio::spawn(async move {
        state.store.reset_sending_scheduled().await;
        let http = reqwest::Client::new();
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        loop {
            tick.tick().await;
            let now = chrono::Utc::now().timestamp_millis();
            for (id, uid, saved_session, body) in state.store.take_due_scheduled(now).await {
                // Gửi qua phiên ĐANG SỐNG của tài khoản (đăng xuất rồi đăng nhập lại → phiên mới); tài
                // khoản đang đăng xuất → giữ lại, gửi khi đăng nhập lại.
                let Some(session_id) = live_session_for(&state, &uid, &saved_session).await else {
                    state.store.requeue_scheduled(id).await;
                    continue;
                };
                let url = format!("http://127.0.0.1:{port}/session/{session_id}/send");
                let result = http
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(body)
                    .timeout(Duration::from_secs(300))
                    .send()
                    .await;
                let error = match result {
                    Ok(resp) if resp.status().is_success() => None,
                    Ok(resp) => {
                        let code = resp.status();
                        let text = resp.text().await.unwrap_or_default();
                        Some(format!("HTTP {code}: {}", text.chars().take(300).collect::<String>()))
                    }
                    Err(e) => Some(e.to_string()),
                };
                match &error {
                    None => tracing::info!("[scheduler] Đã gửi tin hẹn giờ #{id}"),
                    Some(e) => tracing::warn!("[scheduler] Gửi tin hẹn giờ #{id} lỗi: {e}"),
                }
                state.store.finish_scheduled(id, error.as_deref()).await;
            }
        }
    });
}

/// Phiên đang sống của tài khoản `uid` (ưu tiên phiên lúc hẹn giờ nếu còn sống).
async fn live_session_for(state: &Arc<AppState>, uid: &str, preferred: &str) -> Option<String> {
    let sessions = state.sessions.read().await;
    if sessions.contains_key(preferred) {
        return Some(preferred.to_string());
    }
    sessions.iter().find(|(_, s)| s.api.get_context().uid == uid).map(|(id, _)| id.clone())
}
