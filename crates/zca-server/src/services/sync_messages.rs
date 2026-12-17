//! Phone → PC message sync — faithful port of `api/services/syncMessagesService.js`.
//!
//! Luồng (khớp bản gốc, KHÔNG dùng get_backupmsginfo):
//!   1. `MessageSync::request_backup()` (REST pull_mobile_msg) → điện thoại hiện prompt.
//!   2. Nhận control push `syncmsg_info` qua listener `sync_event` — chứa `url` + `encrypted_key`.
//!   3. Tải blob trực tiếp từ `url` (host trans-bin) bằng cookie gộp đa-domain + UA Zalo PC.
//!   4. RSA-unwrap `encrypted_key` → giải mã streaming ZDB4.0 → ghi từng file `.db` ra temp.
//!   5. Đọc ChatContent mỗi `.db` → upsert vào SQLite theo `(uid, convId, cliMsgId)`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{timeout, Duration, Instant};

use zca::listen::ListenerEvent;
use zca::sync::endpoints::ZALO_PC_UA;
use zca::sync::{decrypt_zdb4_stream, BackupConversationDb, BackupFormat, MessageSync, MessageSyncOptions};
use zca::API;

use crate::services::store::MessageRow;
use crate::session::AppState;

/// Result returned to the `done` SSE event.
#[derive(Debug, Serialize)]
pub struct SyncResult {
    pub conversations: usize,
    pub messages: u64,
    pub uid: String,
}

/// `syncMessagesToMongo(api, { sessionId, timeoutMs, onProgress })` → now writes to SQLite.
pub async fn sync_messages_to_store(
    state: Arc<AppState>,
    api: Arc<API>,
    session_id: &str,
    timeout_ms: u64,
    progress: UnboundedSender<String>,
) -> anyhow::Result<SyncResult> {
    let ctx = api.get_context();
    let log = |m: &str| {
        let _ = progress.send(m.to_string());
    };

    // Subscribe BEFORE triggering so we don't miss the `syncmsg_info` control push.
    let mut rx = api.listener.subscribe();

    let sync = MessageSync::new(ctx.clone(), MessageSyncOptions::default())
        .map_err(|e| anyhow::anyhow!("MessageSync init lỗi: {e}"))?;

    log("Gửi yêu cầu đồng bộ, hãy xác nhận trên điện thoại...");
    sync.request_backup(None, 0, 0, 0, String::new())
        .await
        .map_err(|e| anyhow::anyhow!("request_backup lỗi: {e}"))?;

    let deadline = Duration::from_millis(timeout_ms);
    let start = Instant::now();

    loop {
        let remaining = deadline
            .checked_sub(start.elapsed())
            .ok_or_else(|| anyhow::anyhow!("Hết thời gian chờ đồng bộ (timeout)"))?;

        let event = match timeout(remaining, rx.recv()).await {
            Err(_) => anyhow::bail!("Hết thời gian chờ đồng bộ (timeout)"),
            Ok(Err(RecvError::Closed)) => anyhow::bail!("Listener channel closed"),
            Ok(Err(RecvError::Lagged(_))) => continue,
            Ok(Ok(ev)) => ev,
        };

        // Only sync control events matter here (port of `onSyncEvent`).
        let content = match event {
            ListenerEvent::SyncEvent(v) => v,
            _ => continue,
        };

        // `info = typeof ev.data === "string" ? JSON.parse(ev.data) : ev.data`
        let info = match content.get("data") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
            Some(other) => other.clone(),
            None => Value::Null,
        };
        let act = content.get("act").and_then(Value::as_str).unwrap_or("");
        tracing::info!(
            "[sync {session_id}] sync event act={act:?} cmd={:?} info={}",
            content.get("cmd"),
            redact_info(&info)
        );

        if act == "user_confirm" {
            let user_action = info.get("user_action").and_then(Value::as_i64).unwrap_or(-1);
            if user_action == 0 {
                anyhow::bail!("Người dùng từ chối trên điện thoại");
            }
            log("Điện thoại đã xác nhận, chờ backup...");
            continue;
        }

        // Chỉ xử lý syncmsg_info đầu tiên có `url`; sau khi xong thì return luôn nên không
        // cần cờ handlingBackup như bản JS (ở đó onSyncEvent là callback chạy nhiều lần).
        let url = match info.get("url").and_then(Value::as_str) {
            Some(u) if act == "syncmsg_info" => u.to_string(),
            _ => continue,
        };

        // (3) Tải blob: cookie gộp đa-domain (chat/zalo/id) + UA Zalo PC (trans-bin cần cả hai).
        log("Backup sẵn sàng, đang tải...");
        let cookie = ctx.cookie.merged_auth_cookie();
        let raw = download_blob(&url, &cookie, session_id, &log).await?;

        // (4) RSA-unwrap khoá + giải mã streaming ZDB4.0 → ghi từng file ra temp.
        let encrypted_key = info.get("encrypted_key").and_then(Value::as_str).unwrap_or_default();
        let key_hex = sync
            .key_session
            .decrypt_key(encrypted_key, BackupFormat::CrossV2)
            .map_err(|e| anyhow::anyhow!("RSA unwrap khoá lỗi: {e}"))?;
        let uid = info
            .get("uid")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ctx.uid.clone());

        let tmp_dir = make_tmp_dir(&uid)?;
        log("Đang giải mã (streaming)...");
        {
            let tmp_dir = tmp_dir.clone();
            decrypt_zdb4_stream(&raw, &key_hex, |name, data| {
                let path = tmp_dir.join(sanitize_name(name));
                std::fs::write(&path, data)
                    .map_err(|e| zca::errors::Error::Io(e))?;
                Ok(())
            })
            .map_err(|e| anyhow::anyhow!("decryptZdb4 lỗi: {e}"))?;
        }

        // (5) Đọc từng .db → SQLite.
        let db_files: Vec<PathBuf> = std::fs::read_dir(&tmp_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("db"))
            .collect();
        log(&format!("Giải mã xong {} hội thoại, đang ghi SQLite...", db_files.len()));

        let mut messages = 0u64;
        let total = db_files.len();
        for (i, db) in db_files.iter().enumerate() {
            match read_db_to_rows(db, &uid, session_id) {
                Ok(rows) => messages += state.store.upsert_messages(&rows).await,
                Err(e) => log(&format!("Bỏ qua {}: {e}", db.display())),
            }
            // Progress every 25 conversations (or on the last) so it's clear it's advancing.
            if (i + 1) % 25 == 0 || i + 1 == total {
                log(&format!("Đã ghi {}/{} hội thoại, {} tin...", i + 1, total, messages));
            }
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);

        return Ok(SyncResult {
            conversations: db_files.len(),
            messages,
            uid,
        });
    }
}

/// Bản rút gọn của `info` để ghi log: bỏ `encrypted_key` và query string của URL (chứa token).
fn redact_info(info: &Value) -> String {
    let mut v = info.clone();
    if let Some(obj) = v.as_object_mut() {
        for (k, val) in obj.iter_mut() {
            if k.contains("key") {
                *val = Value::String("<redacted>".into());
            } else if let Some(s) = val.as_str() {
                if s.starts_with("http") {
                    *val = Value::String(redact_url(s));
                }
            }
        }
    }
    let s = v.to_string();
    if s.len() > 800 { format!("{}…", &s[..s.floor_char_boundary(800)]) } else { s }
}

/// `scheme://host/path` (bỏ query/fragment).
fn redact_url(u: &str) -> String {
    match url::Url::parse(u) {
        Ok(p) => format!("{}://{}{}", p.scheme(), p.host_str().unwrap_or("?"), p.path()),
        Err(_) => "<url không hợp lệ>".into(),
    }
}

/// Tải blob backup từ trans-bin. Điện thoại có thể báo `syncmsg_info` ngay khi vừa upload xong
/// một phần, nên trans-bin đôi khi trả 404/5xx vài giây đầu → thử lại có backoff (~1 phút) trước
/// khi bỏ cuộc. Lỗi cuối ghi kèm host/path để chẩn đoán.
async fn download_blob(
    url: &str,
    cookie: &str,
    session_id: &str,
    log: &impl Fn(&str),
) -> anyhow::Result<Vec<u8>> {
    const DELAYS: [u64; 7] = [2, 3, 5, 8, 10, 15, 20];
    let client = reqwest::Client::new();
    let mut last = String::new();
    for attempt in 0..=DELAYS.len() {
        if attempt > 0 {
            let d = DELAYS[attempt - 1];
            log(&format!("{last} — thử lại sau {d}s (lần {attempt}/{})...", DELAYS.len()));
            tokio::time::sleep(Duration::from_secs(d)).await;
        }
        let resp = match client
            .get(url)
            .header("User-Agent", ZALO_PC_UA)
            .header("Cookie", cookie)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last = format!("Tải blob lỗi mạng: {e}");
                tracing::warn!("[sync {session_id}] {last} ({})", redact_url(url));
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(resp.bytes().await?.to_vec());
        }
        let body = resp.text().await.unwrap_or_default();
        let body: String = body.chars().take(300).collect();
        last = format!("Tải blob thất bại: HTTP {status}");
        tracing::warn!("[sync {session_id}] {last} url={} body={body:?}", redact_url(url));
        // 4xx khác 404/408/425/429 là lỗi quyền/định dạng — thử lại vô ích.
        if (400..500).contains(&status) && ![404, 408, 425, 429].contains(&status) {
            break;
        }
    }
    anyhow::bail!("{last} ({})", redact_url(url))
}

/// BinNet parser cho import: luôn parse bằng port thuần Rust [`zca::sync::parse_bin_net`] để khôi
/// phục ảnh/file synced. Nếu đặt env `ZCA_DUMP_BINNET=<dir>` thì ĐỒNG THỜI lưu blob thô ra file
/// (để đối chiếu với oracle native khi cần) — vẫn parse bình thường nên không mất media.
fn binnet_parser() -> zca::sync::BinNetParser {
    let dump_dir = std::env::var("ZCA_DUMP_BINNET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|d| std::fs::create_dir_all(d).is_ok());
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    Box::new(move |bin: &[u8]| {
        if let Some(dir) = &dump_dir {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            bin.hash(&mut h);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("binnet_{:016x}_{}_{}.bin", h.finish(), bin.len(), n);
            let _ = std::fs::write(dir.join(name), bin);
        }
        zca::sync::parse_bin_net(bin)
    })
}

/// Read one decrypted CrossV2 `.db` (ChatContent) → upsert rows (port of `importDbFile`).
/// Giữ conv_id = id GỐC (ngắn) của backup; việc hợp nhất sang id canonical do `enrich_synced`
/// (nhóm: rekey short→noise) và `consolidate_dm_ids` (DM: short→userId) đảm nhiệm SAU import.
fn read_db_to_rows(db: &std::path::Path, uid: &str, session_id: &str) -> anyhow::Result<Vec<MessageRow>> {
    let conv = BackupConversationDb::open(db, uid.to_string(), Some(binnet_parser()))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let msgs = conv.iterate_messages(2000).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(msgs
        .iter()
        .map(|m| MessageRow {
            uid: uid.to_string(),
            session_id: session_id.to_string(),
            conv_id: m.thread_id.clone(),
            thread_type: u8::from(m.thread_type) as i64,
            msg_id: m.global_msg_id.clone(),
            cli_msg_id: m.cli_msg_id.clone(),
            from_id: m.from_id.clone(),
            msg_type: m.msg_type,
            type_: m.r#type.clone(),
            content: m.content.clone(),
            attach_data: m
                .attach_data
                .as_ref()
                .map(|v| serde_json::to_string(v).unwrap_or_default()),
            local_path: m.local_path.clone().unwrap_or_default(),
            ttl: m.ttl,
            ts: m.ts,
        })
        .collect())
}

/// Create a unique temp dir for this sync run (`mkdtemp` equivalent).
fn make_tmp_dir(uid: &str) -> anyhow::Result<PathBuf> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("zca-sync-{uid}-{nanos}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Keep decrypted filenames to a safe basename (defensive against path traversal in `name`).
fn sanitize_name(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}
