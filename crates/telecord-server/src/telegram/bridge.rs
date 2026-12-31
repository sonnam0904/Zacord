// SPDX-License-Identifier: GPL-3.0-or-later
//
// Cầu nối REST + SSE (bề mặt mà GUI Zacord gọi) ↔ máy chủ Telegram qua MTProto. Cùng hợp đồng với
// locord-server (Lotus Chat) nên GUI dùng chung một client.
//
//   GET  /session/register        đăng nhập QR: auth.exportLoginToken → SSE `qrcode` (tg://login?token=…)
//                                  → quét bằng app Telegram → [`password` nếu bật mật khẩu hai lớp] → `success`
//                                  (chưa có api_id → SSE `need_api`, GUI gửi POST /config)
//   GET  /conversations           messages.getDialogs
//   GET  /messages?threadId=…     messages.getHistory (types=… → messages.search theo bộ lọc)
//   POST /send                    messages.sendMessage / upload.saveFilePart + messages.sendMedia
//   POST /read {threadId}         messages.readHistory / channels.readHistory
//   GET  /events                  SSE: tin mới, cảm xúc, số chưa đọc… từ updates của máy chủ
//   GET  /backup/latest           bản sao lưu Zacord (.7z) mới nhất trong Tin nhắn đã lưu
//   POST /backup/upload|download  {path, …} chạy nền; GET /backup/status = tiến độ
//   GET  /media/…                 ảnh / tệp / avatar tải qua upload.getFile (Telegram không có URL công khai)
//
// Mã hội thoại: user → "<id>", nhóm thường → "-<id>", channel / siêu nhóm → "-100<id>".
// Phiên (auth key + api_id / api_hash) lưu ở ~/.config/Zacord/telegram-session.json (quyền 600): ai có tệp này
// là dùng được tài khoản.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::convert::{self, conv_of_peer, parse_conv, ConvRef, FileRef};
use super::media::{self, Media, Outgoing};
use super::mtproto::{AppInfo, Client, RpcError};
use super::{srp, BUILT_IN_DCS, MAIN_DC};
use crate::tl::{self, hex, i64v, unhex, Reader, Writer};
use crate::{now_ms, respond, s, sse_head, Request};

/// Một lượt upload.getFile (tối đa của Telegram).
const CHUNK: u64 = 1 << 20;
/// Tệp nhỏ hơn mức này tải hết rồi mới trả (và lưu đệm); lớn hơn thì vừa tải vừa trả.
const INLINE_MAX: u64 = 8 << 20;
/// Tìm bản sao lưu trong chừng này trang (100 tệp / trang) của Tin nhắn đã lưu.
const BACKUP_PAGES: usize = 30;

#[derive(Clone, Debug, Default, PartialEq)]
struct Unread {
    count: i64,
    read_max: i64, // id tin cuối đã đọc
    top: i64,      // id tin mới nhất đã biết (mốc gửi khi đánh dấu đã đọc)
    out_max: i64,  // id tin mới nhất của TÔI mà người khác đã đọc
}

#[derive(Default)]
struct Cache {
    users: HashMap<i64, Value>,
    chats: HashMap<i64, Value>, // chat + channel, theo id
    /// username (chữ thường) → id người dùng — tra `@tên` trong tin.
    usernames: HashMap<String, i64>,
    pinned: Vec<String>,
    last_conversations: Option<Value>,
    conv_at: i64,
    /// Hội thoại có trong danh sách gần nhất — tin của hội thoại lạ làm danh sách phải lấy lại.
    known: HashSet<String>,
    /// Tóm tắt tin đã thấy theo "conv:id" → (nội dung ngắn, convId người gửi) — khối trích dẫn khi trả lời.
    msg_summary: HashMap<String, (String, String)>,
    /// (convId, ts ms) → id tin nhỏ nhất có mốc đó — đổi `beforeTs` của GUI ra offset_id khi phân trang.
    id_at_ts: HashMap<(String, i64), i64>,
    /// Số chưa đọc theo hội thoại — luôn là số của máy chủ; tin vừa đến được cộng tạm rồi hỏi lại.
    unread: HashMap<String, Unread>,
    unread_dirty: HashSet<String>,
    /// Sổ ảnh / tệp đã gặp ("p<id>" / "d<id>") — xem convert::FileRef.
    files: HashMap<String, FileRef>,
    /// Tin đã phát cho GUI ("conv:id") — máy chủ có thể đưa cùng một tin qua update lẫn getDifference.
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    /// id tin (không phải của channel) → hội thoại: updateDeleteMessages chỉ mang id.
    msg_conv: HashMap<i64, String>,
    /// pts của từng channel (updates.getChannelDifference).
    channel_pts: HashMap<i64, i64>,
    /// Channel đang mở ở GUI → hỏi phần chênh đều đặn (máy chủ không cam kết đẩy mọi update của channel).
    watch: Option<i64>,
    /// Thư mục hội thoại của Telegram (messages.getDialogFilters) đã đổi sang dạng của GUI; None = cần lấy lại.
    folders: Option<Value>,
    /// Id của bot tìm ảnh động (@gif) sau lần tra đầu tiên.
    gif_bot: Option<i64>,
}

/// Trạng thái dòng update chung (https://core.telegram.org/api/updates).
#[derive(Default, Clone, Copy)]
struct UpdState {
    pts: i64,
    qts: i64,
    date: i64,
}

enum Pts {
    Apply,
    Skip,
    Gap,
}

pub struct Telegram {
    this: Weak<Telegram>,
    /// "http://127.0.0.1:<cổng>" — gốc của các URL ảnh / tệp trả cho GUI.
    base_url: String,
    api: Mutex<Option<(i32, String)>>,
    client: Mutex<Option<Arc<Client>>>,
    connect_flight: Mutex<()>,
    dc: Mutex<i32>,
    dc_addrs: Mutex<HashMap<i32, String>>,
    /// Kết nối tải tệp ở DC khác DC nhà (ảnh / tệp nằm ở DC của người tải lên).
    file_clients: Mutex<HashMap<i32, Arc<Client>>>,
    file_keys: Mutex<HashMap<i32, [u8; 256]>>,
    file_flight: Mutex<()>,
    me: Mutex<Option<Value>>,
    /// Đang kiểm tra phiên đã lưu lúc khởi động.
    restoring: AtomicBool,
    cache: Mutex<Cache>,
    subscribers: Mutex<Vec<Sender<String>>>,
    login_signal: Arc<(Mutex<u64>, Condvar)>,
    /// Luồng đăng nhập đang chờ mật khẩu hai lớp (POST /login/password đẩy vào).
    password_tx: Mutex<Option<Sender<String>>>,
    /// Lượt đăng nhập mới nhất: mở lại hộp đăng nhập → lượt cũ (có thể chưa biết kết nối đã đóng) tự dừng.
    login_turn: AtomicU64,
    upd: Mutex<UpdState>,
    need_diff: AtomicBool,
    need_channel_diff: Mutex<HashSet<i64>>,
    conv_flight: Mutex<()>,
    /// Lượt gửi / tải bản sao lưu gần nhất (chỉ một lượt mỗi lúc).
    transfer: Mutex<Transfer>,
}

/// Tiến độ gửi / tải bản sao lưu (GET /backup/status).
#[derive(Clone, Default)]
struct Transfer {
    running: bool,
    done: u64,
    total: u64,
    error: String,
}

/// Tên tệp do Zacord đặt khi sao lưu ("zacord-sao-luu-20261230-1720.7z"). Chỉ nhận tên an toàn để ghi ra đĩa.
fn is_backup_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with("zacord-sao-luu-")
        && lower.ends_with(".7z")
        && name.len() <= 120
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ' | '(' | ')'))
}

/// Bản sao lưu mới nhất trong một trang tin (máy chủ trả mới → cũ; vẫn lấy id lớn nhất cho chắc).
fn newest_backup(page: &[Value]) -> Option<&Value> {
    page.iter()
        .filter(|m| m["media"]["document"]["_"] == "document" && is_backup_name(&convert::doc_name(&m["media"]["document"])))
        .max_by_key(|m| i64v(&m["id"]))
}

fn home_dir() -> PathBuf {
    // HOME không có (thường gặp trên Windows) → USERPROFILE.
    PathBuf::from(std::env::var_os("HOME").filter(|h| !h.is_empty()).or_else(|| std::env::var_os("USERPROFILE")).unwrap_or_default())
}

/// Khoá con mã hoá tệp phiên.
const SESSION_PURPOSE: &str = "telegram-session";

fn session_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home_dir().join(".config"));
    base.join("Zacord").join("telegram-session.json")
}

/// Lịch hẹn của hội thoại Telegram: Telegram không có nhắc hẹn theo hội thoại → Zacord tự giữ trên máy.
fn reminders_path() -> PathBuf {
    session_path().with_file_name("telegram-reminders.json")
}

fn load_reminders() -> Vec<Value> {
    std::fs::read_to_string(reminders_path()).ok().and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok()).unwrap_or_default()
}

fn save_reminders(list: &[Value]) -> Result<(), String> {
    let path = reminders_path();
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).map_err(|e| format!("không tạo được {}: {e}", dir.display()))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(list).unwrap_or_default())
        .and_then(|_| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("không ghi được lịch hẹn: {e}"))
}

/// Thư mục đệm ảnh / tệp đã tải.
fn media_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Zacord").join("cache"))
    } else if cfg!(target_os = "macos") {
        Some(home_dir().join("Library/Caches/Zacord"))
    } else {
        std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()).map(|d| PathBuf::from(d).join("zacord"))
    };
    base.unwrap_or_else(|| home_dir().join(".cache").join("zacord")).join("telegram-media")
}

/// Bỏ tệp đệm không đụng tới quá 30 ngày.
fn prune_media_cache() {
    let Ok(entries) = std::fs::read_dir(media_dir()) else { return };
    let limit = Duration::from_secs(30 * 24 * 3600);
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > limit);
        if old || e.file_name().to_string_lossy().ends_with(".part") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Base64 bảng URL, không đệm `=` — token trong `tg://login?token=…`.
fn b64url(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..=c.len() {
            out.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
        }
    }
    out
}

fn random_id() -> String {
    i64::from_le_bytes(crate::crypto::random_bytes(8).try_into().unwrap()).to_string()
}

fn err(code: i32, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message)
}

/// "<id bộ>:<access_hash>" (mã bộ sticker trao đổi với GUI).
fn parse_set(s: &str) -> Option<(i64, i64)> {
    let (id, hash) = s.split_once(':')?;
    Some((id.parse().ok()?, hash.parse().ok()?)).filter(|s: &(i64, i64)| s.0 != 0)
}

fn unique_by_id(list: Vec<Value>, max: usize) -> Vec<Value> {
    let mut seen = HashSet::new();
    list.into_iter().filter(|v| seen.insert(v["id"].to_string())).take(max).collect()
}

fn forward_query(from: Value, ids: &[i64], to: Value) -> Value {
    let random: Vec<String> = ids.iter().map(|_| random_id()).collect();
    json!({ "_": "messages.forwardMessages", "from_peer": from, "id": ids, "random_id": random, "to_peer": to })
}

fn unknown_conv() -> RpcError {
    err(404, "không rõ hội thoại")
}

/// Ghi số chưa đọc từ `dialogs` máy chủ vừa trả → các hội thoại có số THAY ĐỔI.
fn note_unread(map: &mut HashMap<String, Unread>, dialogs: &Value) -> Vec<(String, i64)> {
    let mut changed = Vec::new();
    for d in dialogs.as_array().into_iter().flatten().filter(|d| d["_"] == "dialog") {
        let Some(conv) = conv_of_peer(&d["peer"]) else { continue };
        // "Đánh dấu chưa đọc" (không có tin mới) → tính là 1 để hội thoại vẫn hiện chưa xem.
        let count = i64v(&d["unread_count"]).max((d["unread_mark"] == true) as i64);
        let u = map.entry(conv.clone()).or_default();
        if u.count != count {
            changed.push((conv, count));
        }
        *u = Unread { count, read_max: i64v(&d["read_inbox_max_id"]), top: i64v(&d["top_message"]).max(u.top), out_max: i64v(&d["read_outbox_max_id"]).max(u.out_max) };
    }
    changed
}

/// Ghi đè `unread` trong danh sách hội thoại (có thể là bản nhớ tạm) bằng số mới nhất đã biết.
fn patch_unread(map: &HashMap<String, Unread>, v: &mut Value) {
    for c in v["conversations"].as_array_mut().into_iter().flatten() {
        if let Some(u) = c["convId"].as_str().and_then(|id| map.get(id)) {
            c["unread"] = json!(u.count);
        }
    }
}

/// Mốc hết tắt thông báo (ms) theo `peerNotifySettings`: 0 = đang bật, -1 = tắt tới khi bật lại.
fn muted_until(settings: &Value) -> i64 {
    match i64v(&settings["mute_until"]) {
        t if t <= now_ms() / 1000 => 0,
        t if t >= i32::MAX as i64 => -1,
        t => t * 1000,
    }
}

impl Telegram {
    fn empty(base_url: String) -> Arc<Telegram> {
        Arc::new_cyclic(|this| Telegram {
            this: this.clone(),
            base_url,
            api: Mutex::new(None),
            client: Mutex::new(None),
            connect_flight: Mutex::new(()),
            dc: Mutex::new(MAIN_DC),
            dc_addrs: Mutex::new(HashMap::new()),
            file_clients: Mutex::new(HashMap::new()),
            file_keys: Mutex::new(HashMap::new()),
            file_flight: Mutex::new(()),
            me: Mutex::new(None),
            restoring: AtomicBool::new(false),
            cache: Mutex::new(Cache::default()),
            subscribers: Mutex::new(Vec::new()),
            login_signal: Arc::new((Mutex::new(0), Condvar::new())),
            password_tx: Mutex::new(None),
            login_turn: AtomicU64::new(0),
            upd: Mutex::new(UpdState::default()),
            need_diff: AtomicBool::new(false),
            need_channel_diff: Mutex::new(HashSet::new()),
            conv_flight: Mutex::new(()),
            transfer: Mutex::new(Transfer::default()),
        })
    }

    /// Đối tượng rỗng: không đọc phiên đã lưu, không mạng, không luồng nền.
    #[cfg(test)]
    fn for_test() -> Arc<Telegram> {
        let t = Self::empty("http://127.0.0.1:1".into());
        *t.me.lock().unwrap() = Some(json!({ "_": "user", "id": "1", "first_name": "Tôi" }));
        t
    }

    pub fn new(base_url: String) -> Arc<Telegram> {
        let tg = Self::empty(base_url);
        // api_id / api_hash: biến môi trường (như telegram-tt) được ưu tiên hơn tệp phiên.
        let env_api = std::env::var("TELEGRAM_API_ID")
            .ok()
            .and_then(|id| id.trim().parse::<i32>().ok())
            .zip(std::env::var("TELEGRAM_API_HASH").ok().map(|h| h.trim().to_string()).filter(|h| !h.is_empty()));
        // Tệp phiên được mã hoá bằng khoá trong kho khoá của hệ điều hành; tệp chưa mã hoá của bản cũ → mã hoá lại ngay.
        let (saved, plain) = match zacord_keystore::read_sealed_file(&session_path(), SESSION_PURPOSE) {
            Ok(Some((text, plain))) => (serde_json::from_str::<Value>(&text).ok(), plain),
            Ok(None) => (None, false),
            Err(e) => {
                eprintln!("telegram: không đọc được phiên đã lưu ({e}) — cần đăng nhập lại");
                (None, false)
            }
        };
        if let (Some(v), true) = (&saved, plain) {
            match zacord_keystore::write_sealed_file(&session_path(), SESSION_PURPOSE, &v.to_string()) {
                Ok(()) => eprintln!("telegram: đã mã hoá tệp phiên"),
                Err(e) => eprintln!("telegram: chưa mã hoá được tệp phiên: {e}"),
            }
        }
        let mut key = None;
        if let Some(v) = &saved {
            let file_api = v["apiId"].as_i64().map(|id| id as i32).zip(v["apiHash"].as_str().map(str::to_string));
            *tg.api.lock().unwrap() = file_api;
            *tg.dc.lock().unwrap() = v["dc"].as_i64().unwrap_or(MAIN_DC as i64) as i32;
            let read_key = |h: &Value| h.as_str().and_then(unhex).and_then(|k| <[u8; 256]>::try_from(k).ok());
            key = read_key(&v["authKey"]);
            let mut keys = tg.file_keys.lock().unwrap();
            for (dc, k) in v["fileKeys"].as_object().into_iter().flatten() {
                if let (Ok(dc), Some(k)) = (dc.parse(), read_key(k)) {
                    keys.insert(dc, k);
                }
            }
        }
        if env_api.is_some() {
            *tg.api.lock().unwrap() = env_api;
        }
        {
            let mut api = tg.api.lock().unwrap();
            if api.is_none() {
                *api = super::profile::builtin();
            }
        }
        tg.spawn_sync_loop();
        std::thread::spawn(prune_media_cache);
        // Có phiên cũ → kiểm tra còn hiệu lực (ở nền, không chặn việc mở cổng HTTP).
        if let Some(key) = key.filter(|_| tg.api.lock().unwrap().is_some()) {
            tg.restoring.store(true, Ordering::SeqCst);
            let t = tg.clone();
            std::thread::spawn(move || {
                t.restore(key);
                t.restoring.store(false, Ordering::SeqCst);
            });
        }
        tg
    }

    // ---- phiên ----

    fn restore(&self, key: [u8; 256]) {
        let dc = *self.dc.lock().unwrap();
        // Rớt mạng / máy chủ bận → thử lại; chỉ 401 mới là phiên hỏng thật.
        let mut last = err(-1, "chưa thử");
        for attempt in 0..10 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(6));
            }
            let connected = self.client.lock().unwrap().as_ref().is_some_and(|c| c.is_alive());
            if !connected {
                if let Err(e) = self.connect(dc, Some(key)) {
                    last = e;
                    continue;
                }
            }
            match self.fetch_me() {
                Ok(_) => {
                    eprintln!("telegram: đã đăng nhập (phiên đã lưu)");
                    self.start_updates();
                    return;
                }
                Err(e) if e.code == 401 => {
                    // Phiên bị thu hồi (đăng xuất từ thiết bị khác…) → bỏ khoá, giữ api_id; lần sau quét QR lại.
                    eprintln!("telegram: phiên đã lưu không dùng được ({e}) — cần đăng nhập lại");
                    if let Some(c) = self.client.lock().unwrap().take() {
                        c.close();
                    }
                    self.save_session();
                    return;
                }
                Err(e) => last = e,
            }
        }
        eprintln!("telegram: chưa đăng nhập lại được ({last}) — giữ nguyên phiên đã lưu");
    }

    fn save_session(&self) {
        let path = session_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let mut body = json!({ "dc": *self.dc.lock().unwrap() });
        // Giá trị lấy từ biến môi trường cũng được lưu: lần chạy sau không cần đặt lại.
        // Cặp có sẵn trong ứng dụng thì không ghi ra tệp.
        if let Some((id, hash)) = self.api.lock().unwrap().clone().filter(|a| super::profile::builtin().as_ref() != Some(a)) {
            body["apiId"] = json!(id);
            body["apiHash"] = json!(hash);
        }
        if let Some(c) = self.client.lock().unwrap().as_ref() {
            body["authKey"] = json!(hex(&c.auth_key));
        }
        let keys: serde_json::Map<String, Value> =
            self.file_keys.lock().unwrap().iter().map(|(dc, k)| (dc.to_string(), json!(hex(k)))).collect();
        body["fileKeys"] = Value::Object(keys);
        if let Err(e) = zacord_keystore::write_sealed_file(&path, SESSION_PURPOSE, &body.to_string()) {
            eprintln!("telegram: không lưu được phiên: {e}");
        }
    }

    fn app_info(&self) -> Result<AppInfo, RpcError> {
        let api_id = self.api.lock().unwrap().as_ref().map(|a| a.0).ok_or_else(|| err(400, "Chưa có api_id / api_hash của Telegram."))?;
        let system = match std::env::consts::OS {
            "linux" => "Linux",
            "macos" => "macOS",
            "windows" => "Windows",
            other => other,
        };
        Ok(AppInfo { api_id, device: "Zacord".into(), system: system.into(), version: env!("CARGO_PKG_VERSION").into() })
    }

    fn dc_addr(&self, dc: i32) -> String {
        if let Some(a) = self.dc_addrs.lock().unwrap().get(&dc) {
            return a.clone();
        }
        let (_, ip, port) = BUILT_IN_DCS.iter().find(|d| d.0 == dc).copied().unwrap_or(BUILT_IN_DCS[1]);
        format!("{ip}:{port}")
    }

    /// Kết nối DC `dc` làm kết nối chính. `key` = None → tạo auth key mới (chưa gắn tài khoản).
    fn connect(&self, dc: i32, key: Option<[u8; 256]>) -> Result<Arc<Client>, RpcError> {
        let (client, updates) = Client::connect(dc, &self.dc_addr(dc), key, self.app_info()?)?;
        // RPC đầu tiên của kết nối mang invokeWithLayer(initConnection…); help.getConfig cho luôn bảng DC.
        match client.invoke(&json!({ "_": "help.getConfig" })) {
            Ok(c) => {
                let mut addrs = self.dc_addrs.lock().unwrap();
                for d in c["dc_options"].as_array().into_iter().flatten() {
                    let plain = d["ipv6"] != true && d["cdn"] != true && d["tcpo_only"] != true && d["media_only"] != true;
                    if let (true, Some(id), Some(ip), Some(port)) = (plain, d["id"].as_i64(), d["ip_address"].as_str(), d["port"].as_i64()) {
                        addrs.entry(id as i32).or_insert_with(|| format!("{ip}:{port}"));
                    }
                }
            }
            // Sai api_id thì mọi RPC sau cũng hỏng → báo ngay cho lớp trên.
            Err(e) if e.message.starts_with("API_ID") => {
                client.close();
                return Err(e);
            }
            Err(e) => eprintln!("telegram: help.getConfig lỗi: {e}"),
        }
        if let Some(old) = self.client.lock().unwrap().replace(client.clone()) {
            old.close();
        }
        *self.dc.lock().unwrap() = dc;
        self.save_session();
        self.spawn_update_loop(updates);
        Ok(client)
    }

    /// Client đang dùng; rớt kết nối thì nối lại bằng auth key cũ; chưa có thì tạo mới.
    fn client(&self) -> Result<Arc<Client>, RpcError> {
        let _one = self.connect_flight.lock().unwrap();
        let current = self.client.lock().unwrap().clone();
        match current {
            Some(c) if c.is_alive() => Ok(c),
            Some(c) => {
                let c = self.connect(c.dc, Some(c.auth_key))?;
                // Nối lại sau khi rớt: có thể đã lỡ update → lấy phần chênh.
                self.need_diff.store(true, Ordering::SeqCst);
                Ok(c)
            }
            None => {
                let dc = *self.dc.lock().unwrap();
                self.connect(dc, None)
            }
        }
    }

    /// Gọi một hàm của Telegram. Tự xử lý: chuyển DC (303), FLOOD_WAIT ngắn, rớt kết nối giữa chừng.
    fn call(&self, q: Value) -> Result<Value, RpcError> {
        let mut flood_waited = false;
        for attempt in 0..3 {
            let c = self.client()?;
            let e = match c.invoke(&q) {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            if e.code == 303 {
                // PHONE_MIGRATE_n / NETWORK_MIGRATE_n / USER_MIGRATE_n: tài khoản ở DC khác.
                let dc = e.message.rsplit('_').next().and_then(|n| n.parse::<i32>().ok()).ok_or_else(|| e.clone())?;
                eprintln!("telegram: máy chủ báo {} → chuyển sang DC {dc}", e.message);
                let _one = self.connect_flight.lock().unwrap();
                self.connect(dc, None)?;
                continue;
            }
            if let Some(secs) = e.number("FLOOD_WAIT_").or(e.number("FLOOD_PREMIUM_WAIT_")) {
                if secs <= 20 && !flood_waited {
                    flood_waited = true;
                    std::thread::sleep(Duration::from_secs(secs as u64 + 1));
                    continue;
                }
                return Err(err(420, format!("Telegram yêu cầu chờ {secs} giây rồi thử lại.")));
            }
            if e.code == -1 && !c.is_alive() && attempt == 0 {
                continue; // rớt kết nối lúc đang chờ → nối lại, gọi lại một lần
            }
            if e.code == 401 && self.logged_in() && matches!(e.message.as_str(), "AUTH_KEY_UNREGISTERED" | "SESSION_REVOKED" | "SESSION_EXPIRED" | "USER_DEACTIVATED") {
                eprintln!("telegram: phiên đã bị thu hồi ({e}) — cần đăng nhập lại");
                self.forget_login();
            }
            return Err(e);
        }
        Err(err(-1, "Telegram không xử lý được yêu cầu (thử lại sau)."))
    }

    /// Quên đăng nhập ở máy (không gọi máy chủ): đóng kết nối, bỏ auth key, cắt SSE. Giữ api_id / api_hash.
    fn forget_login(&self) {
        *self.me.lock().unwrap() = None;
        *self.cache.lock().unwrap() = Cache::default();
        *self.upd.lock().unwrap() = UpdState::default();
        if let Some(c) = self.client.lock().unwrap().take() {
            c.close();
        }
        for (_, c) in self.file_clients.lock().unwrap().drain() {
            c.close();
        }
        self.file_keys.lock().unwrap().clear();
        self.save_session();
        self.subscribers.lock().unwrap().clear();
    }

    /// Đăng xuất: báo máy chủ huỷ khoá phiên (auth.logOut, cố gắng) rồi quên phiên ở máy.
    pub fn logout(&self) {
        if self.logged_in() {
            if let Err(e) = self.call(json!({ "_": "auth.logOut" })) {
                eprintln!("telegram: auth.logOut lỗi (bỏ qua, vẫn xoá phiên ở máy): {e}");
            }
        }
        self.forget_login();
        eprintln!("telegram: đã đăng xuất");
    }

    pub fn logged_in(&self) -> bool {
        self.me.lock().unwrap().is_some()
    }

    fn my_id(&self) -> i64 {
        self.me.lock().unwrap().as_ref().map(|u| i64v(&u["id"])).unwrap_or(0)
    }

    fn fetch_me(&self) -> Result<Value, RpcError> {
        let v = self.call(json!({ "_": "users.getUsers", "id": [{ "_": "inputUserSelf" }] }))?;
        let me = v.as_array().and_then(|a| a.first()).cloned().filter(|u| u["_"] == "user");
        let me = me.ok_or_else(|| err(401, "chưa đăng nhập"))?;
        self.ingest_users(std::slice::from_ref(&me));
        *self.me.lock().unwrap() = Some(me.clone());
        Ok(me)
    }

    /// updates.getState: lấy mốc pts hiện tại và báo máy chủ bắt đầu đẩy update cho kết nối này.
    fn start_updates(&self) {
        match self.call(json!({ "_": "updates.getState" })) {
            Ok(st) => *self.upd.lock().unwrap() = UpdState { pts: i64v(&st["pts"]), qts: i64v(&st["qts"]), date: i64v(&st["date"]) },
            Err(e) => eprintln!("telegram: updates.getState lỗi: {e}"),
        }
    }

    // ---- bộ nhớ đệm user / chat ----

    fn ingest_users(&self, users: &[Value]) {
        let mut c = self.cache.lock().unwrap();
        for u in users {
            let id = i64v(&u["id"]);
            let mut u = u.clone();
            // Bản rút gọn không mang cờ danh bạ → giữ cờ đã biết, không thì bạn bè thành "Người lạ".
            if u["min"] == true {
                for k in ["contact", "mutual_contact"] {
                    if let Some(v) = c.users.get(&id).and_then(|o| o.get(k)).cloned() {
                        u[k] = v;
                    }
                }
            }
            // Bản "min" (rút gọn) mang access_hash chỉ dùng được hạn chế → giữ bản đầy đủ đã có.
            if u["min"] == true || u.get("access_hash").is_none() {
                if let Some(old) = c.users.get(&id).filter(|o| o["min"] != true) {
                    if let Some(h) = old.get("access_hash") {
                        u["access_hash"] = h.clone();
                        u.as_object_mut().unwrap().remove("min");
                    }
                    for k in ["phone", "photo"] {
                        if u.get(k).is_none() {
                            if let Some(v) = old.get(k) {
                                u[k] = v.clone();
                            }
                        }
                    }
                }
            }
            if let Some(name) = u["username"].as_str().filter(|n| !n.is_empty()) {
                c.usernames.insert(name.to_lowercase(), id);
            }
            c.users.insert(id, u);
        }
    }

    fn ingest_chats(&self, chats: &[Value]) {
        let mut c = self.cache.lock().unwrap();
        for ch in chats {
            let id = i64v(&ch["id"]);
            let mut ch = ch.clone();
            if ch["min"] == true || (ch["_"] == "channel" && ch.get("access_hash").is_none()) {
                if let Some(h) = c.chats.get(&id).filter(|o| o["min"] != true).and_then(|o| o.get("access_hash")) {
                    ch["access_hash"] = h.clone();
                }
            }
            c.chats.insert(id, ch);
        }
    }

    fn ingest(&self, v: &Value) {
        if let Some(u) = v["users"].as_array() {
            self.ingest_users(u);
        }
        if let Some(c) = v["chats"].as_array() {
            self.ingest_chats(c);
        }
    }

    fn user_name(&self, id: i64) -> String {
        let c = self.cache.lock().unwrap();
        let Some(u) = c.users.get(&id) else { return format!("Người dùng {id}") };
        if u["deleted"] == true || u["_"] == "userEmpty" {
            return "Tài khoản đã xoá".into();
        }
        let full = [u["first_name"].as_str(), u["last_name"].as_str()].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
        if !full.is_empty() {
            return full;
        }
        u["username"].as_str().filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Người dùng {id}"))
    }

    /// Tên của một bên chat theo convId (người dùng, nhóm, kênh).
    fn peer_name(&self, conv: &str) -> String {
        match parse_conv(conv) {
            Some(ConvRef::User(id)) => self.user_name(id),
            Some(ConvRef::Chat(id)) | Some(ConvRef::Channel(id)) => {
                self.cache.lock().unwrap().chats.get(&id).and_then(|c| c["title"].as_str()).filter(|t| !t.is_empty()).unwrap_or("Nhóm").to_string()
            }
            None => conv.to_string(),
        }
    }

    /// Tên hội thoại: như `peer_name`, riêng chat với chính mình là "Tin nhắn đã lưu".
    fn conv_name(&self, conv: &str) -> String {
        if conv == self.my_id().to_string() {
            return "Tin nhắn đã lưu".into();
        }
        self.peer_name(conv)
    }

    /// URL avatar (tải qua /media/avatar): cần `photo_id` trong user.photo / chat.photo.
    fn peer_avatar(&self, conv: &str) -> String {
        let c = self.cache.lock().unwrap();
        let photo = match parse_conv(conv) {
            Some(ConvRef::User(id)) => c.users.get(&id).map(|u| &u["photo"]),
            Some(ConvRef::Chat(id)) | Some(ConvRef::Channel(id)) => c.chats.get(&id).map(|ch| &ch["photo"]),
            None => None,
        };
        match photo.filter(|p| matches!(p["_"].as_str(), Some("userProfilePhoto" | "chatPhoto"))).map(|p| i64v(&p["photo_id"])) {
            Some(id) if id != 0 => format!("{}/media/avatar/{conv}/{id}.jpg", self.base_url),
            _ => String::new(),
        }
    }

    fn input_user(&self, id: i64) -> Value {
        if id == self.my_id() {
            return json!({ "_": "inputUserSelf" });
        }
        let hash = self.cache.lock().unwrap().users.get(&id).map(|u| i64v(&u["access_hash"])).unwrap_or(0);
        json!({ "_": "inputUser", "user_id": id, "access_hash": hash.to_string() })
    }

    fn input_channel(&self, id: i64) -> Option<Value> {
        let hash = self.cache.lock().unwrap().chats.get(&id).map(|c| i64v(&c["access_hash"]))?;
        Some(json!({ "_": "inputChannel", "channel_id": id, "access_hash": hash.to_string() }))
    }

    fn input_peer(&self, conv: &str) -> Option<Value> {
        Some(match parse_conv(conv)? {
            ConvRef::User(id) if id == self.my_id() => json!({ "_": "inputPeerSelf" }),
            ConvRef::User(id) => {
                let hash = self.cache.lock().unwrap().users.get(&id).map(|u| i64v(&u["access_hash"]))?;
                json!({ "_": "inputPeerUser", "user_id": id, "access_hash": hash.to_string() })
            }
            ConvRef::Chat(id) => json!({ "_": "inputPeerChat", "chat_id": id }),
            ConvRef::Channel(id) => {
                let hash = self.cache.lock().unwrap().chats.get(&id).map(|c| i64v(&c["access_hash"]))?;
                json!({ "_": "inputPeerChannel", "channel_id": id, "access_hash": hash.to_string() })
            }
        })
    }

    /// Kênh phát tin (broadcast), không phải nhóm.
    fn is_broadcast(&self, conv: &str) -> bool {
        match parse_conv(conv) {
            Some(ConvRef::Channel(id)) => self.cache.lock().unwrap().chats.get(&id).is_some_and(|c| c["broadcast"] == true),
            _ => false,
        }
    }

    // ---- tin nhắn → JSON của GUI ----

    fn message_json(&self, m: &Value) -> Option<Value> {
        let conv = conv_of_peer(&m["peer_id"])?;
        let group = conv.starts_with('-');
        let out = m["out"] == true;
        let me = self.my_id();
        // Người gửi: mình (tin đi), from_id nếu có, không thì chính bên kia (chat riêng) / kênh (tin của kênh).
        let from = if out { me.to_string() } else { conv_of_peer(&m["from_id"]).unwrap_or_else(|| conv.clone()) };
        let id = i64v(&m["id"]);
        let text = m["message"].as_str().unwrap_or("");
        let mut reg = Vec::new();
        let (ty, content) = match m["_"].as_str()? {
            "message" => convert::media_content(&m["media"], text, (&conv, id), &m["grouped_id"], &self.base_url, &mut reg),
            "messageService" => {
                let who = |uid: i64| if uid == me { "Bạn".to_string() } else { self.user_name(uid) };
                let actor = if from == me.to_string() { "Bạn".to_string() } else { self.peer_name(&from) };
                let actor_id = from.parse().unwrap_or(0);
                convert::service_content(&m["action"], actor_id, &actor, self.is_broadcast(&conv), out, &who, &self.base_url, (&conv, id), &mut reg)
            }
            _ => return None,
        };
        let ids = id.to_string();
        {
            let mut c = self.cache.lock().unwrap();
            for f in reg {
                c.files.insert(f.key(), f);
            }
            // Nhớ tóm tắt để tin trả lời sau này dựng được khối trích dẫn.
            c.msg_summary.insert(format!("{conv}:{id}"), (convert::summary_of(&ty, &content), from.clone()));
            if !conv.starts_with("-100") {
                c.msg_conv.insert(id, conv.clone());
            }
        }
        let mut o = json!({
            "convId": conv, "threadType": if group { 1 } else { 0 },
            "msgId": ids, "cliMsgId": ids, "fromId": from,
            "type": ty, "content": content, "ts": i64v(&m["date"]) * 1000,
            "name": self.peer_name(&from), "avatar": self.peer_avatar(&from),
            "reactions": self.reactions_json(&m["reactions"]),
        });
        let lookup = |name: &str| self.cache.lock().unwrap().usernames.get(&name.to_lowercase()).copied();
        let mentions = convert::mentions_json(text, &m["entities"], &lookup);
        if !mentions.is_empty() {
            o["mentions"] = json!(mentions);
        }
        let links = convert::links_json(text, &m["entities"]);
        if !links.is_empty() {
            o["links"] = json!(links);
        }
        // Trả lời tin khác (cùng hội thoại) → khối trích dẫn theo định dạng GUI.
        let reply = &m["reply_to"];
        let reply_id = i64v(&reply["reply_to_msg_id"]);
        if reply["_"] == "messageReplyHeader" && reply_id > 0 && reply.get("reply_to_peer_id").is_none() {
            let known = self.cache.lock().unwrap().msg_summary.get(&format!("{conv}:{reply_id}")).cloned();
            let (mut msg, owner) = known.unwrap_or_else(|| ("Tin nhắn".into(), String::new()));
            if let Some(q) = reply["quote_text"].as_str().filter(|q| !q.is_empty()) {
                msg = q.to_string();
            }
            o["quote"] = json!({
                "globalMsgId": reply_id.to_string(), "cliMsgId": reply_id.to_string(), "msg": msg,
                "ownerId": if owner.is_empty() { "0" } else { owner.as_str() },
                "fromD": if owner.is_empty() { String::new() } else { self.peer_name(&owner) },
            });
        }
        // Tin chuyển tiếp → ghi nguồn.
        let fwd = &m["fwd_from"];
        if fwd.is_object() {
            let name = fwd["from_name"]
                .as_str()
                .map(str::to_string)
                .filter(|n| !n.is_empty())
                .or_else(|| conv_of_peer(&fwd["from_id"]).map(|p| self.peer_name(&p)))
                .unwrap_or_else(|| "Ẩn danh".into());
            o["forwardFrom"] = json!(name);
        }
        if i64v(&m["edit_date"]) > 0 && m["edit_hide"] != true {
            o["edited"] = json!(true);
        }
        Some(o)
    }

    /// `messageReactions` → danh sách cảm xúc theo định dạng GUI ({icon, count, mine, users, names}).
    fn reactions_json(&self, r: &Value) -> Value {
        let my = self.my_id().to_string();
        let icon_of = |reaction: &Value| match reaction["_"].as_str() {
            Some("reactionEmoji") => Some(convert::reaction_code(reaction["emoticon"].as_str().unwrap_or(""))),
            Some("reactionCustomEmoji") => Some("✨".to_string()),
            Some("reactionPaid") => Some("⭐".to_string()),
            _ => None,
        };
        let recent = r["recent_reactions"].as_array().map(Vec::as_slice).unwrap_or_default();
        let mut out: Vec<Value> = Vec::new();
        for rc in r["results"].as_array().into_iter().flatten() {
            let Some(icon) = icon_of(&rc["reaction"]) else { continue };
            let mut users: Vec<String> = recent
                .iter()
                .filter(|p| icon_of(&p["reaction"]).as_deref() == Some(icon.as_str()))
                .filter_map(|p| conv_of_peer(&p["peer_id"]))
                .collect();
            let mine = rc.get("chosen_order").is_some() || users.contains(&my);
            users.retain(|u| *u != my);
            if mine {
                users.insert(0, my.clone());
            }
            let names: Vec<String> = users.iter().map(|u| if *u == my { "Bạn".to_string() } else { self.peer_name(u) }).collect();
            let count = rc["count"].as_i64().unwrap_or(1).max(1);
            // Nhiều emoji tuỳ biến cùng hiện một biểu tượng → gộp.
            if let Some(same) = out.iter_mut().find(|o| o["icon"] == icon.as_str()) {
                same["count"] = json!(same["count"].as_i64().unwrap_or(0) + count);
                continue;
            }
            out.push(json!({ "icon": icon, "count": count, "mine": mine, "users": users, "names": names }));
        }
        json!(out)
    }

    fn broadcast(&self, event: &str, data: &Value) {
        let frame = format!("event: {event}\ndata: {data}\n\n");
        self.subscribers.lock().unwrap().retain(|tx| tx.send(frame.clone()).is_ok());
    }

    // ---- updates từ máy chủ ----

    fn spawn_update_loop(&self, rx: Receiver<Value>) {
        let this = self.this.clone();
        std::thread::spawn(move || {
            for v in rx {
                let Some(tg) = this.upgrade() else { return };
                tg.on_update(&v, true);
            }
        });
    }

    /// Đối chiếu pts của một update với mốc đang giữ: đúng kế tiếp → áp dụng; đã qua → bỏ; hụt → lấy phần chênh.
    fn check_pts(&self, pts: i64, count: i64) -> Pts {
        let mut u = self.upd.lock().unwrap();
        if u.pts == 0 || pts == 0 {
            return Pts::Apply; // chưa có mốc (đang đăng nhập)
        }
        if pts == u.pts + count {
            u.pts = pts;
            Pts::Apply
        } else if pts < u.pts + count {
            if count == 0 { Pts::Apply } else { Pts::Skip }
        } else {
            Pts::Gap
        }
    }

    fn check_channel_pts(&self, channel: i64, pts: i64, count: i64) -> Pts {
        let mut c = self.cache.lock().unwrap();
        let Some(local) = c.channel_pts.get(&channel).copied().filter(|p| *p > 0 && pts > 0) else {
            if pts > 0 {
                c.channel_pts.insert(channel, pts);
            }
            return Pts::Apply;
        };
        if pts == local + count {
            c.channel_pts.insert(channel, pts);
            Pts::Apply
        } else if pts < local + count {
            if count == 0 { Pts::Apply } else { Pts::Skip }
        } else {
            Pts::Gap
        }
    }

    /// Kết quả kiểu messages.affectedMessages (đọc / xoá tin) cũng làm tăng pts chung.
    fn note_affected(&self, res: &Value) {
        if res.get("pts").is_some() {
            if let Pts::Gap = self.check_pts(i64v(&res["pts"]), i64v(&res["pts_count"])) {
                self.need_diff.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Một gói `Updates` (máy chủ đẩy về, hoặc kết quả của RPC gửi tin…). `check` = đối chiếu pts.
    fn on_update(&self, v: &Value, check: bool) {
        let my = self.my_id();
        let note_date = |d: &Value| {
            let mut u = self.upd.lock().unwrap();
            u.date = u.date.max(i64v(d));
        };
        match v["_"].as_str().unwrap_or("") {
            "updatesTooLong" => self.need_diff.store(true, Ordering::SeqCst),
            "updates" | "updatesCombined" => {
                self.ingest(v);
                for u in v["updates"].as_array().into_iter().flatten() {
                    self.on_single_update(u, check);
                }
                note_date(&v["date"]);
            }
            "updateShort" => {
                self.on_single_update(&v["update"], check);
                note_date(&v["date"]);
            }
            "updateShortMessage" | "updateShortChatMessage" => {
                let chat = v["_"] == "updateShortChatMessage";
                let out = v["out"] == true;
                let (peer, from) = if chat {
                    (json!({ "_": "peerChat", "chat_id": v["chat_id"] }), i64v(&v["from_id"]))
                } else {
                    (json!({ "_": "peerUser", "user_id": v["user_id"] }), if out { my } else { i64v(&v["user_id"]) })
                };
                // Người gửi chưa có trong bộ nhớ đệm → cần bản đầy đủ (tên, access_hash) → lấy qua phần chênh.
                let known = self.cache.lock().unwrap().users.contains_key(&from);
                if check && (!known || matches!(self.check_pts(i64v(&v["pts"]), i64v(&v["pts_count"])), Pts::Gap)) {
                    self.need_diff.store(true, Ordering::SeqCst);
                    return;
                }
                let mut m = json!({
                    "_": "message", "id": v["id"], "date": v["date"], "message": v["message"], "peer_id": peer,
                    "from_id": { "_": "peerUser", "user_id": from },
                });
                for k in ["out", "fwd_from", "reply_to", "entities"] {
                    if let Some(x) = v.get(k) {
                        m[k] = x.clone();
                    }
                }
                self.emit_message(&m);
                note_date(&v["date"]);
            }
            _ => self.on_single_update(v, check),
        }
    }

    fn on_single_update(&self, u: &Value, check: bool) {
        let kind = u["_"].as_str().unwrap_or("");
        // Update của channel (tin mới / sửa / xoá, ghim, xem trước link… — mang `channel_id` hoặc tin thuộc
        // channel) đếm pts riêng theo từng channel; còn lại dùng pts chung.
        let channel = match kind {
            "updateNewChannelMessage" | "updateEditChannelMessage" => match parse_conv(&conv_of_peer(&u["message"]["peer_id"]).unwrap_or_default()) {
                Some(ConvRef::Channel(id)) => Some(id),
                _ => None,
            },
            _ => u.get("channel_id").map(i64v).filter(|id| *id > 0),
        };
        if check && u.get("pts").is_some() && kind != "updateReadChannelInbox" && kind != "updateChannelTooLong" {
            let (pts, count) = (i64v(&u["pts"]), i64v(&u["pts_count"]));
            match channel {
                Some(id) => match self.check_channel_pts(id, pts, count) {
                    Pts::Apply => {}
                    Pts::Skip => return,
                    Pts::Gap => {
                        self.need_channel_diff.lock().unwrap().insert(id);
                        return;
                    }
                },
                None => match self.check_pts(pts, count) {
                    Pts::Apply => {}
                    Pts::Skip => return,
                    Pts::Gap => {
                        self.need_diff.store(true, Ordering::SeqCst);
                        return;
                    }
                },
            }
        }
        match kind {
            "updateNewMessage" | "updateNewChannelMessage" => self.emit_message(&u["message"]),
            // Máy chủ báo "sửa" cả khi chỉ đổi cảm xúc / xem trước link → gửi nguyên tin, GUI vẽ lại tại chỗ.
            "updateEditMessage" | "updateEditChannelMessage" => {
                if let Some(j) = self.message_json(&u["message"]) {
                    self.broadcast("edited", &j);
                    self.broadcast("reaction", &json!({ "convId": j["convId"], "msgId": j["msgId"], "cliMsgId": j["cliMsgId"], "reactions": j["reactions"] }));
                }
            }
            "updateDeleteMessages" => {
                for id in u["messages"].as_array().into_iter().flatten().map(i64v) {
                    let conv = self.cache.lock().unwrap().msg_conv.remove(&id);
                    if let Some(conv) = conv {
                        self.emit_deleted(&conv, id);
                    }
                }
            }
            "updateDeleteChannelMessages" => {
                let conv = format!("-100{}", i64v(&u["channel_id"]));
                for id in u["messages"].as_array().into_iter().flatten().map(i64v) {
                    self.emit_deleted(&conv, id);
                }
            }
            "updateChannelTooLong" => {
                self.need_channel_diff.lock().unwrap().insert(i64v(&u["channel_id"]));
            }
            // Vào / rời / bị xoá khỏi kênh, nhóm → danh sách hội thoại đổi.
            "updateChannel" | "updateChat" | "updateChatParticipants" => {
                self.cache.lock().unwrap().conv_at = 0;
            }
            // Ghim / bỏ ghim / đổi thứ tự từ thiết bị khác → cập nhật tập ghim + báo GUI tải lại.
            "updateDialogPinned" => {
                let Some(conv) = conv_of_peer(&u["peer"]["peer"]) else { return };
                {
                    let mut c = self.cache.lock().unwrap();
                    c.pinned.retain(|x| x != &conv);
                    if u["pinned"] == true {
                        c.pinned.insert(0, conv);
                    }
                    c.conv_at = 0;
                }
                self.broadcast("pin_changed", &json!({}));
            }
            "updatePinnedDialogs" => {
                {
                    let mut c = self.cache.lock().unwrap();
                    if let Some(order) = u["order"].as_array() {
                        c.pinned = order.iter().filter_map(|p| conv_of_peer(&p["peer"])).collect();
                    }
                    c.conv_at = 0;
                }
                self.broadcast("pin_changed", &json!({}));
            }
            // Người khác vừa đọc tin của tôi.
            "updateReadHistoryOutbox" | "updateReadChannelOutbox" => {
                let conv = match channel {
                    Some(id) => Some(format!("-100{id}")),
                    None => conv_of_peer(&u["peer"]),
                };
                let Some(conv) = conv else { return };
                {
                    let mut c = self.cache.lock().unwrap();
                    let e = c.unread.entry(conv.clone()).or_default();
                    e.out_max = e.out_max.max(i64v(&u["max_id"]));
                }
                self.broadcast("seen", &json!({ "convId": conv }));
            }
            // Đã đọc ở thiết bị khác (hoặc ở đây): máy chủ báo luôn số còn chưa đọc.
            "updateReadHistoryInbox" | "updateReadChannelInbox" => {
                let conv = if kind == "updateReadChannelInbox" { Some(format!("-100{}", i64v(&u["channel_id"]))) } else { conv_of_peer(&u["peer"]) };
                let Some(conv) = conv else { return };
                let (left, max) = (i64v(&u["still_unread_count"]).max(0), i64v(&u["max_id"]));
                {
                    let mut c = self.cache.lock().unwrap();
                    let e = c.unread.entry(conv.clone()).or_default();
                    e.count = left;
                    e.read_max = e.read_max.max(max);
                    c.unread_dirty.insert(conv.clone());
                }
                self.broadcast_unread(&[(conv, left)]);
            }
            "updateDialogUnreadMark" => {
                if let Some(conv) = conv_of_peer(&u["peer"]["peer"]) {
                    self.cache.lock().unwrap().unread_dirty.insert(conv);
                }
            }
            // Tắt / bật thông báo ở thiết bị khác → GUI đổi theo ngay.
            "updateNotifySettings" => {
                self.cache.lock().unwrap().conv_at = 0;
                if let Some(conv) = conv_of_peer(&u["peer"]["peer"]) {
                    self.broadcast("mute", &json!({ "convId": conv, "mutedUntil": muted_until(&u["notify_settings"]) }));
                }
            }
            // Ghim / bỏ ghim TIN trong hội thoại → GUI hỏi lại danh sách tin ghim.
            "updatePinnedMessages" | "updatePinnedChannelMessages" => {
                let conv = match channel {
                    Some(id) => Some(format!("-100{id}")),
                    None => conv_of_peer(&u["peer"]),
                };
                if let Some(conv) = conv {
                    self.broadcast("pinned_messages", &json!({ "convId": conv }));
                }
            }
            // Thư mục hội thoại đổi ở thiết bị khác → bỏ bản nhớ; GUI nạp lại cùng lượt đồng bộ ghim.
            "updateDialogFilter" | "updateDialogFilterOrder" | "updateDialogFilters" => {
                self.cache.lock().unwrap().folders = None;
                self.broadcast("pin_changed", &json!({}));
            }
            "updateMessageReactions" => {
                let Some(conv) = conv_of_peer(&u["peer"]) else { return };
                let id = i64v(&u["msg_id"]).to_string();
                let reactions = self.reactions_json(&u["reactions"]);
                self.broadcast("reaction", &json!({ "convId": conv, "msgId": id, "cliMsgId": id, "reactions": reactions }));
            }
            "updateLoginToken" => {
                let (lock, cv) = &*self.login_signal;
                *lock.lock().unwrap() += 1;
                cv.notify_all();
            }
            _ => {}
        }
    }

    fn emit_deleted(&self, conv: &str, id: i64) {
        let ids = id.to_string();
        {
            let mut c = self.cache.lock().unwrap();
            c.unread_dirty.insert(conv.to_string());
            c.msg_summary.remove(&format!("{conv}:{id}"));
        }
        self.broadcast("undo", &json!({ "convId": conv, "msgId": ids, "cliMsgId": ids }));
    }

    /// Phát một tin cho GUI (mỗi tin một lần dù tới qua update, kết quả RPC hay phần chênh).
    fn emit_message(&self, m: &Value) {
        let Some(j) = self.message_json(m) else { return };
        let Some(conv) = j["convId"].as_str() else { return };
        let id = i64v(&m["id"]);
        {
            let mut c = self.cache.lock().unwrap();
            let key = format!("{conv}:{id}");
            if !c.seen.insert(key.clone()) {
                return;
            }
            c.seen_order.push_back(key);
            if c.seen_order.len() > 5000 {
                if let Some(old) = c.seen_order.pop_front() {
                    c.seen.remove(&old);
                }
            }
            if !c.known.contains(conv) {
                c.conv_at = 0; // hội thoại mới → lượt sau lấy lại danh sách
            }
        }
        self.broadcast("message", &j);
        self.count_new_message(m, &j);
    }

    /// updates.getDifference: lấy mọi thứ đã lỡ kể từ mốc pts đang giữ.
    fn get_difference(&self) -> Result<(), RpcError> {
        for _ in 0..20 {
            let st = *self.upd.lock().unwrap();
            if st.pts == 0 {
                self.start_updates();
                return Ok(());
            }
            let res = self.call(json!({ "_": "updates.getDifference", "pts": st.pts, "date": st.date, "qts": st.qts }))?;
            let set = |s: &Value| *self.upd.lock().unwrap() = UpdState { pts: i64v(&s["pts"]), qts: i64v(&s["qts"]), date: i64v(&s["date"]) };
            match res["_"].as_str().unwrap_or("") {
                "updates.differenceEmpty" => {
                    self.upd.lock().unwrap().date = i64v(&res["date"]);
                    return Ok(());
                }
                kind @ ("updates.difference" | "updates.differenceSlice") => {
                    self.ingest(&res);
                    for m in res["new_messages"].as_array().into_iter().flatten() {
                        self.emit_message(m);
                    }
                    for u in res["other_updates"].as_array().into_iter().flatten() {
                        self.on_single_update(u, false);
                    }
                    if kind == "updates.difference" {
                        set(&res["state"]);
                        return Ok(());
                    }
                    set(&res["intermediate_state"]);
                }
                "updates.differenceTooLong" => {
                    // Lỡ quá nhiều: nhận mốc mới, GUI nạp lại danh sách + hội thoại đang mở.
                    self.upd.lock().unwrap().pts = i64v(&res["pts"]);
                    self.cache.lock().unwrap().conv_at = 0;
                    self.broadcast("resync", &json!({}));
                    return Ok(());
                }
                other => return Err(err(-1, format!("updates.getDifference trả kiểu lạ: {other}"))),
            }
        }
        Ok(())
    }

    /// updates.getChannelDifference cho một channel / siêu nhóm.
    fn get_channel_difference(&self, id: i64) -> Result<(), RpcError> {
        let Some(channel) = self.input_channel(id) else { return Ok(()) };
        let conv = format!("-100{id}");
        for _ in 0..5 {
            let pts = self.cache.lock().unwrap().channel_pts.get(&id).copied().unwrap_or(0);
            if pts <= 0 {
                // Chưa biết mốc: lấy từ hội thoại (kèm số chưa đọc).
                self.cache.lock().unwrap().unread_dirty.insert(conv);
                return Ok(());
            }
            let res = self.call(json!({
                "_": "updates.getChannelDifference", "channel": channel, "filter": { "_": "channelMessagesFilterEmpty" }, "pts": pts, "limit": 100,
            }))?;
            self.ingest(&res);
            let set = |p: i64| {
                if p > 0 {
                    self.cache.lock().unwrap().channel_pts.insert(id, p);
                }
            };
            match res["_"].as_str().unwrap_or("") {
                "updates.channelDifferenceEmpty" => set(i64v(&res["pts"])),
                "updates.channelDifference" => {
                    set(i64v(&res["pts"]));
                    for m in res["new_messages"].as_array().into_iter().flatten() {
                        self.emit_message(m);
                    }
                    for u in res["other_updates"].as_array().into_iter().flatten() {
                        self.on_single_update(u, false);
                    }
                }
                "updates.channelDifferenceTooLong" => {
                    set(i64v(&res["dialog"]["pts"]));
                    let changed = note_unread(&mut self.cache.lock().unwrap().unread, &json!([res["dialog"]]));
                    self.broadcast_unread(&changed);
                    let mut msgs: Vec<&Value> = res["messages"].as_array().into_iter().flatten().collect();
                    msgs.sort_by_key(|m| i64v(&m["id"]));
                    for m in msgs {
                        self.emit_message(m);
                    }
                }
                other => return Err(err(-1, format!("updates.getChannelDifference trả kiểu lạ: {other}"))),
            }
            if res["final"] == true {
                break;
            }
        }
        Ok(())
    }

    // ---- số chưa đọc ----

    fn broadcast_unread(&self, items: &[(String, i64)]) {
        if !items.is_empty() {
            let items: Vec<Value> = items.iter().map(|(c, n)| json!({ "convId": c, "unread": n })).collect();
            self.broadcast("unread", &json!({ "items": items }));
        }
    }

    /// Tin vừa đến: cộng tạm để badge hiện ngay, rồi hẹn hỏi lại số thật. GUI không tự cộng.
    fn count_new_message(&self, m: &Value, j: &Value) {
        let Some(conv) = j["convId"].as_str() else { return };
        let id = i64v(&m["id"]);
        let mut c = self.cache.lock().unwrap();
        c.unread_dirty.insert(conv.to_string());
        let u = c.unread.entry(conv.to_string()).or_default();
        // Tin đã tính rồi (số của máy chủ đã gồm tin này) → không cộng nữa.
        let fresh = id > u.top && id > u.read_max;
        u.top = u.top.max(id);
        if fresh && m["out"] != true && j["type"] != "service" {
            u.count += 1;
            let item = [(conv.to_string(), u.count)];
            drop(c);
            self.broadcast_unread(&item);
        }
    }

    /// Luồng nền (mỗi giây): lấy phần chênh khi phát hiện hụt update, hỏi lại số chưa đọc của các hội thoại
    /// vừa đổi; mỗi phút đối chiếu lại (bù update bị lỡ); channel đang mở thì hỏi phần chênh mỗi 10 giây.
    fn spawn_sync_loop(&self) {
        let this = self.this.clone();
        std::thread::spawn(move || {
            let (mut full_at, mut watch_at, mut unread_at) = (now_ms(), now_ms(), 0i64);
            loop {
                std::thread::sleep(Duration::from_millis(1000));
                let Some(t) = this.upgrade() else { return };
                if !t.logged_in() {
                    continue;
                }
                let now = now_ms();
                let listening = !t.subscribers.lock().unwrap().is_empty();
                let full = listening && now - full_at > 60_000;
                if full {
                    full_at = now;
                }
                let mut failed = false;
                if t.need_diff.swap(false, Ordering::SeqCst) || full {
                    if let Err(e) = t.get_difference() {
                        eprintln!("telegram: lấy phần chênh update lỗi: {e}");
                        failed = true;
                    }
                }
                let mut channels: Vec<i64> = t.need_channel_diff.lock().unwrap().drain().collect();
                if listening && now - watch_at > 10_000 {
                    watch_at = now;
                    channels.extend(t.cache.lock().unwrap().watch);
                }
                channels.sort_unstable();
                channels.dedup();
                for id in channels {
                    if let Err(e) = t.get_channel_difference(id) {
                        eprintln!("telegram: lấy phần chênh của kênh lỗi: {e}");
                        failed = true;
                    }
                }
                if listening && now - unread_at >= 1500 {
                    unread_at = now;
                    if let Err(e) = t.sync_unread(full) {
                        eprintln!("telegram: đồng bộ số chưa đọc lỗi: {e}");
                        failed = true;
                    }
                }
                drop(t);
                if failed {
                    std::thread::sleep(Duration::from_secs(10));
                }
            }
        });
    }

    fn sync_unread(&self, full: bool) -> Result<(), RpcError> {
        let convs: Vec<String> = {
            let mut c = self.cache.lock().unwrap();
            let mut set = std::mem::take(&mut c.unread_dirty);
            if full {
                set.extend(c.unread.iter().filter(|(_, u)| u.count > 0).map(|(k, _)| k.clone()));
            }
            set.into_iter().collect()
        };
        for chunk in convs.chunks(50) {
            let peers: Vec<Value> = chunk.iter().filter_map(|c| self.input_peer(c)).map(|p| json!({ "_": "inputDialogPeer", "peer": p })).collect();
            if peers.is_empty() {
                continue;
            }
            let res = self.call(json!({ "_": "messages.getPeerDialogs", "peers": peers }))?;
            self.ingest(&res);
            let (changed, known_top) = {
                let mut c = self.cache.lock().unwrap();
                for d in res["dialogs"].as_array().into_iter().flatten() {
                    if let (Some(ConvRef::Channel(id)), Some(pts)) = (conv_of_peer(&d["peer"]).as_deref().and_then(parse_conv), d["pts"].as_i64()) {
                        c.channel_pts.entry(id).or_insert(pts);
                    }
                }
                // Tin cuối đã biết của từng hội thoại TRƯỚC khi nhận số mới.
                let known_top: HashMap<String, i64> = c.unread.iter().map(|(k, u)| (k.clone(), u.top)).collect();
                (note_unread(&mut c.unread, &res["dialogs"]), known_top)
            };
            self.broadcast_unread(&changed);
            // Tin cuối của hội thoại MỚI HƠN tin cuối đã biết = update bị lỡ → phát bù. (Tin cũ của hội thoại
            // chưa từng mở không phải tin mới: không phát, kẻo GUI báo thông báo.)
            let mut msgs: Vec<&Value> = res["messages"].as_array().into_iter().flatten().collect();
            msgs.sort_by_key(|m| i64v(&m["date"]));
            for m in msgs {
                let newer = conv_of_peer(&m["peer_id"]).and_then(|c| known_top.get(&c).copied()).is_some_and(|top| i64v(&m["id"]) > top);
                if newer {
                    self.emit_message(m);
                }
            }
        }
        Ok(())
    }

    // ---- đăng nhập QR (+ mật khẩu hai lớp) ----

    /// Chờ GUI gửi api_id / api_hash (POST /config). false = GUI đã đóng màn đăng nhập.
    fn wait_api(&self, stream: &TcpStream, send: &dyn Fn(&str, Value) -> bool, error: Option<&str>, turn: u64) -> bool {
        if !send("need_api", json!({ "error": error.unwrap_or("") })) {
            return false;
        }
        let mut ticks = 0u32;
        while self.api.lock().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(300));
            ticks += 1;
            if self.stale_login(turn) {
                return false;
            }
            if ticks % 30 == 0 && (&*stream).write_all(b": ping\n\n").is_err() {
                return false;
            }
        }
        true
    }

    fn stale_login(&self, turn: u64) -> bool {
        self.login_turn.load(Ordering::SeqCst) != turn
    }

    fn qr_login(&self, stream: &TcpStream) {
        let turn = self.login_turn.fetch_add(1, Ordering::SeqCst) + 1;
        // Đánh thức lượt cũ đang chờ quét mã để nó dừng ngay.
        {
            let (lock, cv) = &*self.login_signal;
            *lock.lock().unwrap() += 1;
            cv.notify_all();
        }
        let send = |event: &str, data: Value| (&*stream).write_all(format!("event: {event}\ndata: {data}\n\n").as_bytes()).is_ok();
        while self.restoring.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(200));
        }
        if self.logged_in() {
            send("success", json!({ "sessionId": "telegram" }));
            return;
        }
        if self.api.lock().unwrap().is_none() && !self.wait_api(stream, &send, None, turn) {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(600);
        let mut last_url = String::new();
        while Instant::now() < deadline {
            if self.stale_login(turn) {
                return;
            }
            if self.logged_in() {
                send("success", json!({ "sessionId": "telegram" }));
                return;
            }
            let Some((api_id, api_hash)) = self.api.lock().unwrap().clone() else { return };
            let res = self.call(json!({ "_": "auth.exportLoginToken", "api_id": api_id, "api_hash": api_hash, "except_ids": [] }));
            let res = match res {
                Ok(v) => v,
                Err(e) if e.message == "SESSION_PASSWORD_NEEDED" => return self.password_login(stream, &send, turn),
                Err(e) if e.message.starts_with("API_ID") => {
                    // api_id / api_hash sai → bỏ, xin lại.
                    eprintln!("telegram: [đăng nhập] {e}");
                    *self.api.lock().unwrap() = None;
                    if let Some(c) = self.client.lock().unwrap().take() {
                        c.close();
                    }
                    self.save_session();
                    if !self.wait_api(stream, &send, Some("Telegram không nhận api_id / api_hash này. Kiểm tra lại ở my.telegram.org."), turn) {
                        return;
                    }
                    continue;
                }
                Err(e) => {
                    eprintln!("telegram: [đăng nhập] auth.exportLoginToken lỗi: {e}");
                    send("error", json!({ "message": format!("Telegram: {}", e.message) }));
                    return;
                }
            };
            match self.login_step(res, stream, &send, &mut last_url, turn) {
                Some(true) => continue,
                _ => return,
            }
        }
        send("error", json!({ "message": "Hết thời gian chờ quét mã QR." }));
    }

    /// Xử lý một câu trả lời `auth.LoginToken`. Some(true) = xin token tiếp; None / Some(false) = xong / dừng.
    fn login_step(&self, res: Value, stream: &TcpStream, send: &dyn Fn(&str, Value) -> bool, last_url: &mut String, turn: u64) -> Option<bool> {
        match res["_"].as_str().unwrap_or("") {
            "auth.loginToken" => {
                let token = unhex(res["token"].as_str().unwrap_or("")).unwrap_or_default();
                let url = format!("tg://login?token={}", b64url(&token));
                if url != *last_url {
                    if !send("qrcode", json!({ "qrCode": url })) {
                        return None; // GUI đã đóng màn đăng nhập
                    }
                    *last_url = url;
                }
                // Chờ updateLoginToken (đã quét) hoặc token hết hạn (tối đa 25 giây / lượt).
                let left = (i64v(&res["expires"]) - now_ms() / 1000).clamp(3, 25) as u64;
                let (lock, cv) = &*self.login_signal;
                let seen = *lock.lock().unwrap();
                let _ = cv.wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(left), |n| *n == seen);
                if (&*stream).write_all(b": ping\n\n").is_err() {
                    return None;
                }
                Some(true)
            }
            "auth.loginTokenMigrateTo" => {
                // Tài khoản nằm ở DC khác: nối sang đó (auth key mới) rồi nhập token.
                let dc = res["dc_id"].as_i64().unwrap_or(MAIN_DC as i64) as i32;
                eprintln!("telegram: [đăng nhập] tài khoản ở DC {dc} → chuyển DC");
                if let Err(e) = self.connect(dc, None) {
                    send("error", json!({ "message": format!("Không kết nối được DC {dc} của Telegram: {}", e.message) }));
                    return None;
                }
                match self.call(json!({ "_": "auth.importLoginToken", "token": res["token"] })) {
                    Ok(v) if v["_"] == "auth.loginTokenSuccess" => {
                        self.finish_login(&v["authorization"], send);
                        None
                    }
                    Ok(v) => {
                        eprintln!("telegram: [đăng nhập] importLoginToken trả {}", v["_"]);
                        Some(true)
                    }
                    Err(e) if e.message == "SESSION_PASSWORD_NEEDED" => {
                        self.password_login(stream, send, turn);
                        None
                    }
                    Err(e) => {
                        send("error", json!({ "message": format!("Telegram: {}", e.message) }));
                        None
                    }
                }
            }
            "auth.loginTokenSuccess" => {
                self.finish_login(&res["authorization"], send);
                None
            }
            other => {
                send("error", json!({ "message": format!("Telegram trả kiểu lạ: {other}") }));
                None
            }
        }
    }

    /// Tài khoản bật mật khẩu hai lớp: báo GUI hiện ô nhập, nhận mật khẩu qua POST /login/password, chứng minh
    /// với máy chủ bằng SRP (mật khẩu không gửi đi).
    fn password_login(&self, stream: &TcpStream, send: &dyn Fn(&str, Value) -> bool, turn: u64) {
        let mut error = String::new();
        for _ in 0..10 {
            let pw = match self.call(json!({ "_": "account.getPassword" })) {
                Ok(v) => v,
                Err(e) => {
                    send("error", json!({ "message": format!("Telegram: {}", e.message) }));
                    return;
                }
            };
            let (tx, rx) = std::sync::mpsc::channel();
            {
                let mut slot = self.password_tx.lock().unwrap();
                // Lượt cũ không được giành kênh nhận mật khẩu của lượt mới.
                if self.stale_login(turn) {
                    return;
                }
                *slot = Some(tx);
            }
            if !send("password", json!({ "hint": pw["hint"].as_str().unwrap_or(""), "error": error })) {
                return;
            }
            // Chờ người dùng gõ (tối đa 10 phút); ping để biết GUI còn mở màn đăng nhập.
            let mut password = None;
            for _ in 0..40 {
                match rx.recv_timeout(Duration::from_secs(15)) {
                    Ok(p) => {
                        password = Some(p);
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if self.stale_login(turn) || (&*stream).write_all(b": ping\n\n").is_err() {
                            return;
                        }
                    }
                    Err(_) => return, // lượt đăng nhập mới hơn đã thay kênh này
                }
            }
            // Bỏ đầu nhận: gửi mật khẩu lúc không ai chờ → POST /login/password trả 409.
            drop(rx);
            let Some(password) = password else {
                send("error", json!({ "message": "Hết thời gian chờ nhập mật khẩu." }));
                return;
            };
            let check = match srp::check(&pw, &password) {
                Ok(c) => c,
                Err(message) => {
                    send("error", json!({ "message": message }));
                    return;
                }
            };
            match self.call(json!({ "_": "auth.checkPassword", "password": check })) {
                Ok(auth) => return self.finish_login(&auth, send),
                Err(e) if e.message == "PASSWORD_HASH_INVALID" => error = "Mật khẩu không đúng.".into(),
                Err(e) if e.message == "SRP_ID_INVALID" => error = "Phiên xác thực đã hết hạn, hãy nhập lại.".into(),
                Err(e) => {
                    send("error", json!({ "message": format!("Telegram: {}", e.message) }));
                    return;
                }
            }
        }
        send("error", json!({ "message": "Nhập sai mật khẩu quá nhiều lần." }));
    }

    fn finish_login(&self, auth: &Value, send: &dyn Fn(&str, Value) -> bool) {
        let user = &auth["user"];
        if auth["_"] != "auth.authorization" || user["_"] != "user" {
            send("error", json!({ "message": "Telegram chưa cấp phiên đăng nhập (tài khoản chưa đăng ký?)." }));
            return;
        }
        self.ingest_users(std::slice::from_ref(user));
        *self.me.lock().unwrap() = Some(user.clone());
        self.save_session();
        self.start_updates();
        eprintln!("telegram: đăng nhập thành công");
        send("success", json!({ "sessionId": "telegram" }));
    }

    // ---- REST: hội thoại ----

    /// Danh sách hội thoại. Mỗi lúc một lượt (lượt đến sau đợi rồi dùng kết quả vừa có); kết quả dùng lại 15 giây
    /// trừ khi có thay đổi cấu trúc (hội thoại mới, ghim, tắt thông báo).
    fn conversations(&self) -> Result<Value, RpcError> {
        let _flight = self.conv_flight.lock().unwrap();
        {
            let c = self.cache.lock().unwrap();
            if now_ms() - c.conv_at < 15_000 {
                if let Some(v) = &c.last_conversations {
                    let mut v = v.clone();
                    patch_unread(&c.unread, &mut v);
                    return Ok(v);
                }
            }
        }
        let mut v = match self.conversations_fetch() {
            Ok(v) => v,
            Err(e) if e.code == 401 => return Err(e),
            // Lỗi tạm (FLOOD_WAIT, rớt mạng) → dùng kết quả trước nếu có.
            Err(e) => match self.cache.lock().unwrap().last_conversations.clone() {
                Some(v) => {
                    eprintln!("telegram: messages.getDialogs lỗi: {e} → dùng kết quả trước");
                    v
                }
                None => return Err(e),
            },
        };
        let mut c = self.cache.lock().unwrap();
        c.conv_at = now_ms();
        patch_unread(&c.unread, &mut v);
        Ok(v)
    }

    /// Mọi trang messages.getDialogs của một thư mục (0 = chính, 1 = lưu trữ), tối đa `max_pages` trang.
    fn dialogs_of_folder(&self, folder: i32, max_pages: usize) -> Result<Value, RpcError> {
        let mut all = json!({ "dialogs": [], "messages": [], "chats": [], "users": [] });
        let mut seen: HashSet<String> = HashSet::new();
        let (mut date, mut id, mut peer) = (0i64, 0i64, json!({ "_": "inputPeerEmpty" }));
        for page in 0..max_pages {
            let q = json!({
                "_": "messages.getDialogs", "folder_id": folder, "offset_date": date, "offset_id": id, "offset_peer": peer, "limit": 100, "hash": 0,
            });
            let res = match self.call(q) {
                Ok(v) => v,
                Err(e) if page == 0 => return Err(e),
                Err(e) => {
                    eprintln!("telegram: getDialogs trang sau lỗi: {e}");
                    break;
                }
            };
            self.ingest(&res);
            let dialogs = res["dialogs"].as_array().cloned().unwrap_or_default();
            let fresh = dialogs.iter().filter(|d| conv_of_peer(&d["peer"]).is_some_and(|c| seen.insert(c))).count();
            for key in ["dialogs", "messages", "chats", "users"] {
                if let (Some(dst), Some(src)) = (all[key].as_array_mut(), res[key].as_array()) {
                    dst.extend(src.iter().cloned());
                }
            }
            // `messages.dialogs` = đã đủ; `dialogsSlice` = còn trang sau (mốc = tin cuối của hội thoại cuối có tin).
            if res["_"] != "messages.dialogsSlice" || fresh == 0 || seen.len() as i64 >= i64v(&res["count"]) {
                break;
            }
            let msgs = res["messages"].as_array().map(Vec::as_slice).unwrap_or_default();
            let next = dialogs.iter().rev().find_map(|d| {
                let conv = conv_of_peer(&d["peer"])?;
                let top = i64v(&d["top_message"]);
                let m = msgs.iter().find(|m| i64v(&m["id"]) == top && conv_of_peer(&m["peer_id"]).as_deref() == Some(conv.as_str()))?;
                Some((i64v(&m["date"]), top, self.input_peer(&conv)?))
            });
            match next {
                Some(n) => (date, id, peer) = n,
                None => break,
            }
        }
        Ok(all)
    }

    fn conversations_fetch(&self) -> Result<Value, RpcError> {
        let main = self.dialogs_of_folder(0, 6)?;
        // Thư mục Lưu trữ của Telegram: nhánh phụ, lỗi thì bỏ qua.
        let archived = self.dialogs_of_folder(1, 2).unwrap_or_else(|e| {
            eprintln!("telegram: getDialogs (lưu trữ) lỗi: {e}");
            Value::Null
        });
        let (mut out, mut seen, mut pinned) = (Vec::new(), HashSet::new(), Vec::new());
        for (res, is_archived) in [(&main, false), (&archived, true)] {
            {
                let mut c = self.cache.lock().unwrap();
                note_unread(&mut c.unread, &res["dialogs"]);
                for d in res["dialogs"].as_array().into_iter().flatten() {
                    if let (Some(ConvRef::Channel(id)), Some(pts)) = (conv_of_peer(&d["peer"]).as_deref().and_then(parse_conv), d["pts"].as_i64()) {
                        // Chỉ nhận mốc khi chưa có: mốc đang giữ gắn với các tin đã phát cho GUI.
                        c.channel_pts.entry(id).or_insert(pts);
                    }
                }
            }
            let msgs = res["messages"].as_array().map(Vec::as_slice).unwrap_or_default();
            for d in res["dialogs"].as_array().into_iter().flatten().filter(|d| d["_"] == "dialog") {
                let Some(conv) = conv_of_peer(&d["peer"]) else { continue };
                if !seen.insert(conv.clone()) {
                    continue;
                }
                // Nhóm đã nâng cấp thành siêu nhóm / nhóm đã rời: Telegram vẫn giữ vỏ → bỏ.
                if let Some(ConvRef::Chat(id) | ConvRef::Channel(id)) = parse_conv(&conv) {
                    let c = self.cache.lock().unwrap();
                    let gone = c.chats.get(&id).is_some_and(|ch| {
                        ch.get("migrated_to").is_some() || ch["deactivated"] == true || matches!(ch["_"].as_str(), Some("chatForbidden" | "channelForbidden"))
                    });
                    if gone {
                        continue;
                    }
                }
                if d["pinned"] == true && !is_archived {
                    pinned.push(conv.clone());
                }
                let mut o = self.dialog_json(&conv, d, msgs);
                o["mutedUntil"] = json!(if is_archived { -1 } else { muted_until(&d["notify_settings"]) });
                o["isArchived"] = json!(is_archived);
                out.push(o);
            }
        }
        let v = json!({ "conversations": out });
        let mut c = self.cache.lock().unwrap();
        c.pinned = pinned;
        c.known = seen;
        c.last_conversations = Some(v.clone());
        Ok(v)
    }

    fn dialog_json(&self, conv: &str, d: &Value, msgs: &[Value]) -> Value {
        let group = conv.starts_with('-');
        let top = i64v(&d["top_message"]);
        let last = msgs
            .iter()
            .find(|m| i64v(&m["id"]) == top && conv_of_peer(&m["peer_id"]).as_deref() == Some(conv))
            .and_then(|m| self.message_json(m));
        let mut o = last.unwrap_or_else(|| json!({ "convId": conv, "threadType": if group { 1 } else { 0 }, "ts": 0, "content": "", "type": "text" }));
        // Nhóm: tên người gửi tin cuối (GUI hiện "Tên: nội dung"); `name` bên dưới thành tên hội thoại.
        // Kênh phát tin: người gửi chính là kênh → không lặp tên.
        if group && !self.is_broadcast(conv) {
            if o["fromId"].as_str() == Some(self.my_id().to_string().as_str()) {
                o["senderIsMe"] = json!(true);
            } else if let Some(n) = o["name"].as_str().filter(|n| !n.is_empty()) {
                o["senderName"] = json!(n);
            }
        }
        o["name"] = json!(self.conv_name(conv));
        o["avatar"] = json!(self.peer_avatar(conv));
        o["isChannel"] = json!(self.is_broadcast(conv));
        let mut stranger = false;
        // Chat riêng: bot / người ngoài danh bạ — thư mục của Telegram lọc theo các loại này.
        if let Some(ConvRef::User(id)) = parse_conv(conv) {
            let c = self.cache.lock().unwrap();
            if let Some(u) = c.users.get(&id) {
                let bot = u["bot"] == true;
                o["isBot"] = json!(bot);
                let non_contact = !bot && !in_contacts(u) && u["self"] != true;
                o["isNonContact"] = json!(non_contact);
                // Nhãn "Người lạ": bỏ tài khoản đã xoá và tài khoản thông báo của Telegram.
                stranger = non_contact && u["deleted"] != true && id != SERVICE_USER;
            }
        }
        o["unread"] = json!(d["unread_count"].as_i64().unwrap_or(0).max((d["unread_mark"] == true) as i64));
        o["lastReadTs"] = json!(0);
        o["isOa"] = json!(false);
        o["isStranger"] = json!(stranger);
        o["messageCount"] = json!(1);
        o
    }

    /// Thư mục hội thoại của Telegram (Cài đặt → Thư mục chat) theo dạng thư mục của GUI:
    /// [{id: "tg-<id>", name, icon, color, include, exclude, types, excludeTypes}] đúng thứ tự trên Telegram.
    /// Thêm / bỏ một hội thoại khỏi thư mục Telegram → danh sách thư mục mới. Luôn sửa trên bản vừa lấy từ máy chủ để
    /// không ghi đè thay đổi làm ở thiết bị khác.
    fn set_folder_member(&self, b: &Value) -> Result<Value, RpcError> {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _turn = ONE_AT_A_TIME.lock().unwrap();
        let conv = s(b, "convId");
        let id: i64 = s(b, "folderId").trim_start_matches("tg-").parse().map_err(|_| err(400, "thư mục không hợp lệ"))?;
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let res = self.call(json!({ "_": "messages.getDialogFilters" }))?;
        let mut filter = res["filters"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["_"] != "dialogFilterDefault" && i64v(&f["id"]) == id)
            .cloned()
            .ok_or_else(|| err(404, "thư mục này không còn trên Telegram"))?;
        convert::edit_folder(&mut filter, conv, peer, self.my_id(), b["member"] == true, b["exclude"] == true).map_err(|e| err(400, e))?;
        self.call(json!({ "_": "messages.updateDialogFilter", "id": id, "filter": filter })).map_err(|e| {
            if e.message.contains("TOO_MUCH") || e.message.contains("TOO_MANY") {
                err(400, "thư mục đã đủ số hội thoại Telegram cho phép")
            } else {
                e
            }
        })?;
        self.cache.lock().unwrap().folders = None;
        self.folders()
    }

    fn folders(&self) -> Result<Value, RpcError> {
        if let Some(v) = self.cache.lock().unwrap().folders.clone() {
            return Ok(v);
        }
        let res = self.call(json!({ "_": "messages.getDialogFilters" }))?;
        let me = self.my_id();
        let list: Vec<Value> = res["filters"].as_array().into_iter().flatten().filter_map(|f| convert::folder_json(f, me)).collect();
        let v = json!({ "folders": list });
        self.cache.lock().unwrap().folders = Some(v.clone());
        Ok(v)
    }

    /// Tạo / sửa / xoá lịch hẹn của một hội thoại (lưu trên máy; hiện ở Lịch và Hộp thư đến của Zacord).
    ///   POST   {threadId, title, startTime(ms), repeat(0..3), emoji?} → {data: {reminderId}}
    ///   PUT    {topicId, title, startTime, repeat}
    ///   DELETE {reminderId}
    fn reminder_action(&self, method: &str, b: &Value) -> (&'static str, Value) {
        let fail = |status: &'static str, msg: &str| (status, json!({ "error": msg }));
        let title = s(b, "title").trim().to_string();
        let (start, repeat) = (b["startTime"].as_i64().unwrap_or(0), b["repeat"].as_i64().unwrap_or(0).clamp(0, 3));
        let mut list = load_reminders();
        let id = match method {
            "POST" => {
                let conv = s(b, "threadId");
                if title.is_empty() || start <= 0 {
                    return fail("400 Bad Request", "Cần nội dung và thời điểm nhắc hẹn.");
                }
                if parse_conv(conv).is_none() {
                    return fail("404 Not Found", "Không rõ hội thoại.");
                }
                // Id tăng dần, không trùng dù tạo hai lịch trong cùng mili giây.
                let last = list.iter().map(|r| i64v(&r["reminderId"])).max().unwrap_or(0);
                let id = now_ms().max(last + 1).to_string();
                list.push(json!({
                    "reminderId": id, "threadId": conv, "type": if conv.starts_with('-') { "group" } else { "user" },
                    "title": title, "emoji": b["emoji"].as_str().unwrap_or("⏰"), "creatorId": self.my_id().to_string(),
                    "threadName": self.conv_name(conv), "startTime": start, "repeat": repeat,
                }));
                id
            }
            "PUT" => {
                let id = s(b, "topicId").to_string();
                let Some(r) = list.iter_mut().find(|r| r["reminderId"] == id.as_str()) else {
                    return fail("404 Not Found", "Không tìm thấy nhắc hẹn.");
                };
                if title.is_empty() {
                    return fail("400 Bad Request", "Cần nội dung nhắc hẹn.");
                }
                r["title"] = json!(title);
                r["repeat"] = json!(repeat);
                if start > 0 {
                    r["startTime"] = json!(start);
                }
                if let Some(e) = b["emoji"].as_str() {
                    r["emoji"] = json!(e);
                }
                id
            }
            _ => {
                let id = s(b, "reminderId").to_string();
                let before = list.len();
                list.retain(|r| r["reminderId"] != id.as_str());
                if list.len() == before {
                    return fail("404 Not Found", "Không tìm thấy nhắc hẹn.");
                }
                id
            }
        };
        match save_reminders(&list) {
            Ok(()) => {
                let thread = list.iter().find(|r| r["reminderId"] == id.as_str()).map(|r| r["threadName"].clone()).unwrap_or(json!(""));
                ("200 OK", json!({ "ok": true, "data": { "reminderId": id, "threadName": thread } }))
            }
            Err(e) => ("500 Internal Server Error", json!({ "error": e })),
        }
    }

    /// Lịch hẹn đã lưu (`conv` rỗng = mọi hội thoại), tên hội thoại lấy theo hiện tại.
    fn reminders(&self, conv: &str) -> Value {
        let list: Vec<Value> = load_reminders()
            .into_iter()
            .filter(|r| conv.is_empty() || r["threadId"] == conv)
            .map(|mut r| {
                if let Some(id) = r["threadId"].as_str().filter(|id| self.input_peer(id).is_some()) {
                    r["threadName"] = json!(self.conv_name(id));
                }
                r
            })
            .collect();
        json!({ "reminders": list })
    }

    // ---- REST: lịch sử, tìm kiếm ----

    fn note_page(&self, conv: &str, raw: &[Value]) {
        let mut c = self.cache.lock().unwrap();
        for m in raw {
            let (ts, id) = (i64v(&m["date"]) * 1000, i64v(&m["id"]));
            if ts > 0 && id > 0 {
                let e = c.id_at_ts.entry((conv.to_string(), ts)).or_insert(id);
                *e = (*e).min(id);
            }
        }
    }

    /// Lịch sử tin trước mốc `before_ts` (ms; 0 = mới nhất). Mốc thời gian đổi ra `offset_id` (id nhỏ nhất của
    /// tin có đúng mốc đó, đã ghi khi trả các trang trước) để không sót / lặp tin cùng giây; không tra được thì
    /// dùng offset_date.
    fn history(&self, conv: &str, limit: i32, before_ts: i64) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let offset_id = if before_ts > 0 { self.cache.lock().unwrap().id_at_ts.get(&(conv.to_string(), before_ts)).copied().unwrap_or(0) } else { 0 };
        let offset_date = if offset_id > 0 || before_ts <= 0 { 0 } else { before_ts / 1000 };
        if before_ts <= 0 {
            // Trang mới nhất = GUI vừa mở hội thoại này → channel thì theo dõi phần chênh.
            let watch = match parse_conv(conv) {
                Some(ConvRef::Channel(id)) => Some(id),
                _ => None,
            };
            self.cache.lock().unwrap().watch = watch;
        }
        let raw = self.history_raw(conv, peer, offset_id, offset_date, 0, limit.clamp(1, 100))?;
        let msgs = self.convert_page(conv, &raw);
        Ok(json!({ "total": msgs.len(), "messages": msgs }))
    }

    /// Một lượt messages.getHistory (tin mới → cũ), ghi lại những gì các lượt sau cần. `add_offset` âm = lùi về phía
    /// tin mới hơn `offset_id` chừng ấy tin.
    fn history_raw(&self, conv: &str, peer: Value, offset_id: i64, offset_date: i64, add_offset: i32, limit: i32) -> Result<Vec<Value>, RpcError> {
        let res = self.call(json!({
            "_": "messages.getHistory", "peer": peer, "offset_id": offset_id, "offset_date": offset_date, "add_offset": add_offset,
            "limit": limit, "max_id": 0, "min_id": 0, "hash": 0,
        }))?;
        self.ingest(&res);
        let raw: Vec<Value> = res["messages"].as_array().cloned().unwrap_or_default();
        self.note_page(conv, &raw);
        if let (Some(ConvRef::Channel(id)), Some(pts)) = (parse_conv(conv), res["pts"].as_i64()) {
            self.cache.lock().unwrap().channel_pts.entry(id).or_insert(pts);
        }
        // Tin trong trang đã tới GUI qua REST → không phát lại qua SSE khi phần chênh trả về.
        let mut c = self.cache.lock().unwrap();
        for m in &raw {
            let key = format!("{conv}:{}", i64v(&m["id"]));
            if c.seen.insert(key.clone()) {
                c.seen_order.push_back(key);
            }
        }
        Ok(raw)
    }

    /// Đoạn lịch sử quanh tin `id` (nửa mới hơn, nửa cũ hơn) — nhảy thẳng tới tin cũ bằng một lượt hỏi.
    fn history_around(&self, conv: &str, id: i64, limit: i32) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let half = (limit / 2).clamp(5, 50);
        let raw = self.history_raw(conv, peer, id, 0, -half, half * 2)?;
        let newer = raw.iter().filter(|m| i64v(&m["id"]) > id).count() as i32;
        // Nửa mới gồm cả chính tin `id` → đủ half - 1 tin mới hơn nghĩa là có thể còn nữa.
        Ok(json!({ "messages": self.convert_page(conv, &raw), "hasNewer": newer >= half - 1 }))
    }

    /// Trang tin ngay SAU tin `id` (mới hơn), mới → cũ.
    fn history_after(&self, conv: &str, id: i64, limit: i32) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let limit = limit.clamp(1, 100);
        let mut raw = self.history_raw(conv, peer, id + 1, 0, -limit, limit)?;
        // Gần tin mới nhất: máy chủ trả bù cả tin cũ cho đủ trang.
        raw.retain(|m| i64v(&m["id"]) > id);
        Ok(json!({ "messages": self.convert_page(conv, &raw), "hasNewer": raw.len() as i32 >= limit }))
    }

    /// Đọc lại một số tin theo id (tin được trả lời nằm ngoài trang, làm mới file_reference).
    fn fetch_messages(&self, conv: &str, ids: &[i64]) -> Result<Value, RpcError> {
        let id: Vec<Value> = ids.iter().map(|i| json!({ "_": "inputMessageID", "id": i })).collect();
        let q = match parse_conv(conv) {
            Some(ConvRef::Channel(ch)) => json!({ "_": "channels.getMessages", "channel": self.input_channel(ch).ok_or_else(unknown_conv)?, "id": id }),
            _ => json!({ "_": "messages.getMessages", "id": id }),
        };
        let res = self.call(q)?;
        self.ingest(&res);
        Ok(res)
    }

    /// Chuyển một trang tin (máy chủ trả mới → cũ): ghi tóm tắt CẢ trang trước (tin được trả lời thường cũ hơn
    /// tin trả lời); tin được trả lời nằm ngoài trang → xin riêng một lượt.
    fn convert_page(&self, conv: &str, raw: &[Value]) -> Vec<Value> {
        for m in raw.iter().rev() {
            let _ = self.message_json(m);
        }
        let missing: Vec<i64> = {
            let c = self.cache.lock().unwrap();
            let mut ids: Vec<i64> = raw
                .iter()
                .filter(|m| m["reply_to"].get("reply_to_peer_id").is_none())
                .map(|m| i64v(&m["reply_to"]["reply_to_msg_id"]))
                .filter(|&r| r > 0 && !c.msg_summary.contains_key(&format!("{conv}:{r}")))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        if !missing.is_empty() {
            match self.fetch_messages(conv, &missing) {
                Ok(res) => {
                    for m in res["messages"].as_array().into_iter().flatten() {
                        let _ = self.message_json(m);
                    }
                }
                Err(e) => eprintln!("telegram: đọc tin được trả lời lỗi: {e}"),
            }
        }
        raw.iter().filter_map(|m| self.message_json(m)).filter(|j| j["convId"] == conv).collect()
    }

    /// messages.search theo bộ lọc (ảnh + video / tài liệu / link) → {messages, total, hasMore} như GET /messages.
    fn search_filter(&self, conv: &str, filter: &str, limit: i32, before_ts: i64) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let offset_id = if before_ts > 0 {
            match self.cache.lock().unwrap().id_at_ts.get(&(conv.to_string(), before_ts)).copied() {
                Some(id) => id,
                None => return Ok(json!({ "messages": [], "total": 0, "hasMore": false })),
            }
        } else {
            0
        };
        let limit = limit.clamp(1, 100);
        let res = self.call(json!({
            "_": "messages.search", "peer": peer, "q": "", "filter": { "_": filter }, "min_date": 0, "max_date": 0,
            "offset_id": offset_id, "add_offset": 0, "limit": limit, "max_id": 0, "min_id": 0, "hash": 0,
        }))?;
        self.ingest(&res);
        let raw = res["messages"].as_array().cloned().unwrap_or_default();
        self.note_page(conv, &raw);
        // `messages.messages` = đã đủ; bản Slice / channelMessages kèm tổng số.
        let total = if res["_"] == "messages.messages" { raw.len() as i64 } else { i64v(&res["count"]) };
        let has_more = res["_"] != "messages.messages" && raw.len() as i32 >= limit;
        let msgs = self.convert_page(conv, &raw);
        Ok(json!({ "messages": msgs, "total": total, "hasMore": has_more }))
    }

    /// Tin của tôi đã được đọc tới đâu: `{supported, maxId}`.
    fn read_state(&self, conv: &str) -> Result<Value, RpcError> {
        // Kênh phát tin không có "đã đọc" (chỉ có lượt xem); Tin nhắn đã lưu chỉ có mình tôi.
        if self.is_broadcast(conv) || conv == self.my_id().to_string() {
            return Ok(json!({ "supported": false }));
        }
        let known = self.cache.lock().unwrap().unread.get(conv).map_or(0, |u| u.out_max);
        if known == 0 {
            let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
            let res = self.call(json!({ "_": "messages.getPeerDialogs", "peers": [{ "_": "inputDialogPeer", "peer": peer }] }))?;
            self.ingest(&res);
            let max = res["dialogs"].as_array().into_iter().flatten().map(|d| i64v(&d["read_outbox_max_id"])).max().unwrap_or(0);
            let mut c = self.cache.lock().unwrap();
            if let Some(u) = c.unread.get_mut(conv) {
                u.out_max = u.out_max.max(max);
            }
            return Ok(json!({ "supported": true, "maxId": max }));
        }
        Ok(json!({ "supported": true, "maxId": known }))
    }

    /// Ai đã đọc tin `id` của tôi: `{readers: [{userId, name, avatar, at}], note?}` (`at` ms, 0 = không rõ).
    fn readers(&self, conv: &str, id: i64) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let reader = |uid: i64, at: i64| json!({ "userId": uid.to_string(), "name": self.user_name(uid), "avatar": self.peer_avatar(&uid.to_string()), "at": at * 1000 });
        if let Some(ConvRef::User(uid)) = parse_conv(conv) {
            return match self.call(json!({ "_": "messages.getOutboxReadDate", "peer": peer, "msg_id": id })) {
                Ok(res) => Ok(json!({ "readers": [reader(uid, i64v(&res["date"]))] })),
                // Đã đọc nhưng máy chủ không cho biết lúc nào (quyền riêng tư của một trong hai bên / tin quá cũ).
                Err(e) if e.message != "MESSAGE_NOT_READ_YET" && read_note(&e.message).is_some() => {
                    Ok(json!({ "readers": [reader(uid, 0)], "note": read_note(&e.message) }))
                }
                Err(e) if read_note(&e.message).is_some() => Ok(json!({ "readers": [], "note": read_note(&e.message) })),
                Err(e) => Err(e),
            };
        }
        let res = match self.call(json!({ "_": "messages.getMessageReadParticipants", "peer": peer, "msg_id": id })) {
            Ok(v) => v,
            Err(e) => return read_note(&e.message).map(|note| json!({ "readers": [], "note": note })).ok_or(e),
        };
        let mut list: Vec<(i64, i64)> = res.as_array().into_iter().flatten().map(|r| (i64v(&r["user_id"]), i64v(&r["date"]))).filter(|r| r.0 != self.my_id()).collect();
        list.sort_by_key(|r| std::cmp::Reverse(r.1));
        // Máy chủ chỉ trả id → người chưa gặp thì đọc danh sách thành viên để có tên.
        let stranger = { let c = self.cache.lock().unwrap(); list.iter().any(|r| !c.users.contains_key(&r.0)) };
        if stranger {
            let _ = self.group_full(conv);
        }
        Ok(json!({ "readers": list.into_iter().map(|(uid, at)| reader(uid, at)).collect::<Vec<_>>() }))
    }

    /// Các tin đang ghim trong hội thoại (mới → cũ), cùng dạng với GET /messages.
    fn pinned_messages(&self, conv: &str) -> Result<Value, RpcError> {
        self.search_filter(conv, "inputMessagesFilterPinned", 100, 0)
    }

    /// Tìm tin theo nội dung (ô tìm kiếm trên thanh tiêu đề): trong một hội thoại → messages.search; mọi hội
    /// thoại → messages.searchGlobal. Trả {messages: [{convId, threadType, msgId, cliMsgId, name, fromId,
    /// colorId, avatar, text, ts}]} như zca-server.
    fn search_text(&self, query: &str, thread: &str, limit: i32) -> Result<Value, RpcError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(json!({ "messages": [] }));
        }
        let limit = limit.clamp(1, 100);
        let empty = json!({ "_": "inputMessagesFilterEmpty" });
        let q = if thread.is_empty() {
            json!({
                "_": "messages.searchGlobal", "q": query, "filter": empty, "min_date": 0, "max_date": 0, "offset_rate": 0,
                "offset_peer": { "_": "inputPeerEmpty" }, "offset_id": 0, "limit": limit,
            })
        } else {
            json!({
                "_": "messages.search", "peer": self.input_peer(thread).ok_or_else(unknown_conv)?, "q": query, "filter": empty, "min_date": 0,
                "max_date": 0, "offset_id": 0, "add_offset": 0, "limit": limit, "max_id": 0, "min_id": 0, "hash": 0,
            })
        };
        let res = self.call(q)?;
        self.ingest(&res);
        let hits: Vec<Value> = res["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| self.message_json(m))
            .map(|j| {
                let ty = j["type"].as_str().unwrap_or("text");
                let text = j["content"].as_str().map(str::to_string).unwrap_or_else(|| {
                    // Ảnh / tệp có chú thích: chữ tìm thấy nằm ở chú thích.
                    j["content"]["caption"].as_str().filter(|c| !c.is_empty()).map(str::to_string).unwrap_or_else(|| convert::summary_of(ty, &j["content"]))
                });
                json!({
                    "convId": j["convId"], "threadType": j["threadType"], "msgId": j["msgId"], "cliMsgId": j["cliMsgId"],
                    "name": j["name"], "fromId": j["fromId"], "colorId": j["fromId"], "avatar": j["avatar"], "text": text, "ts": j["ts"],
                })
            })
            .collect();
        Ok(json!({ "messages": hits }))
    }

    // ---- REST: gửi ----

    /// Kết quả gửi tin: updateShortSentMessage (chat riêng / nhóm thường) hoặc updates → hiện tin của mình ngay.
    fn emit_sent(&self, conv: &str, text: &str, res: &Value, reply_to: i64) -> Value {
        let msg_id = match res["_"].as_str().unwrap_or("") {
            "updateShortSentMessage" => {
                if let Pts::Gap = self.check_pts(i64v(&res["pts"]), i64v(&res["pts_count"])) {
                    self.need_diff.store(true, Ordering::SeqCst);
                }
                let peer = match parse_conv(conv) {
                    Some(ConvRef::User(id)) => json!({ "_": "peerUser", "user_id": id }),
                    Some(ConvRef::Chat(id)) => json!({ "_": "peerChat", "chat_id": id }),
                    Some(ConvRef::Channel(id)) => json!({ "_": "peerChannel", "channel_id": id }),
                    None => Value::Null,
                };
                let mut m = json!({ "_": "message", "out": true, "id": res["id"], "date": res["date"], "message": text, "peer_id": peer });
                // Gói xác nhận rút gọn không nhắc lại tin được trả lời → tự gắn, không thì mất khối trích dẫn.
                if reply_to > 0 {
                    m["reply_to"] = json!({ "_": "messageReplyHeader", "reply_to_msg_id": reply_to });
                }
                for k in ["media", "entities"] {
                    if let Some(x) = res.get(k) {
                        m[k] = x.clone();
                    }
                }
                self.emit_message(&m);
                res["id"].clone()
            }
            _ => {
                self.on_update(res, true);
                // updateMessageID {id, random_id}: id tin vừa gửi.
                res["updates"].as_array().into_iter().flatten().find(|u| u["_"] == "updateMessageID").map(|u| u["id"].clone()).unwrap_or(Value::Null)
            }
        };
        let id = if msg_id.is_null() { Value::Null } else { json!(i64v(&msg_id).to_string()) };
        json!({ "ok": true, "msgId": id, "cliMsgId": id })
    }

    /// Tag người do GUI gửi ([{pos, len, uid}]) → thực thể của Telegram.
    fn mention_entities(&self, mentions: &Value) -> Vec<Value> {
        mentions
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let uid = i64v(&m["uid"]);
                let (pos, len) = (m["pos"].as_i64()?, m["len"].as_i64()?);
                // Tra riêng một câu lệnh: `input_user` bên dưới cũng khoá bộ nhớ đệm.
                let known = self.cache.lock().unwrap().users.contains_key(&uid);
                (uid > 0 && len > 0 && known)
                    .then(|| json!({ "_": "inputMessageEntityMentionName", "offset": pos, "length": len, "user_id": self.input_user(uid) }))
            })
            .collect()
    }

    fn send_text(&self, conv: &str, text: &str, reply_to: i64, mentions: &Value) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let mut q = json!({ "_": "messages.sendMessage", "peer": peer, "message": text, "random_id": random_id() });
        if reply_to > 0 {
            q["reply_to"] = json!({ "_": "inputReplyToMessage", "reply_to_msg_id": reply_to });
        }
        let entities = self.mention_entities(mentions);
        if !entities.is_empty() {
            q["entities"] = json!(entities);
        }
        let res = self.call(q)?;
        Ok(self.emit_sent(conv, text, &res, reply_to))
    }

    /// Sửa chữ của tin mình đã gửi (messages.editMessage).
    fn edit_message(&self, conv: &str, id: i64, text: &str, mentions: &Value) -> Result<Value, RpcError> {
        if id <= 0 || text.trim().is_empty() {
            return Err(err(400, "thiếu tin cần sửa hoặc nội dung mới"));
        }
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let mut q = json!({ "_": "messages.editMessage", "peer": peer, "id": id, "message": text });
        let entities = self.mention_entities(mentions);
        if !entities.is_empty() {
            q["entities"] = json!(entities);
        }
        match self.call(q) {
            Ok(res) => self.on_update(&res, true),
            Err(e) if e.message.contains("MESSAGE_NOT_MODIFIED") => {}
            Err(e) => return Err(e),
        }
        Ok(json!({ "ok": true }))
    }

    /// Chuyển tiếp các tin (messages.forwardMessages): máy chủ chép nguyên tin, kể cả ảnh / tệp, và ghi nguồn.
    fn forward_messages(&self, from: &str, ids: &[i64], to: &str) -> Result<(), RpcError> {
        if ids.is_empty() || ids.iter().any(|id| *id <= 0) {
            return Err(err(400, "tin này chưa có trên máy chủ"));
        }
        let source = self.input_peer(from).ok_or_else(unknown_conv)?;
        let target = self.input_peer(to).ok_or_else(unknown_conv)?;
        let res = self.call(forward_query(source, ids, target))?;
        self.on_update(&res, true);
        Ok(())
    }

    /// Đẩy một tệp lên Telegram (upload.saveFilePart / saveBigFilePart) → `InputFile`.
    fn upload(&self, o: &Outgoing, progress: &mut dyn FnMut(u64)) -> Result<Value, RpcError> {
        let fail = |m: String| err(400, m);
        let file_id = i64::from_le_bytes(crate::crypto::random_bytes(8).try_into().unwrap());
        let (parts, big) = (o.parts(), o.size > media::BIG_FILE);
        // Tệp lớn gửi lâu: chịu được mạng chập chờn lâu hơn trước khi bỏ cả lượt.
        let max_tries = if big { 10 } else { 3 };
        let method = if big { "upload.saveBigFilePart" } else { "upload.saveFilePart" };
        let ctor = tl::ctor(method).map_err(|e| fail(e.0))?.id;
        for ix in 0..parts {
            let bytes = o.part(ix).map_err(fail)?;
            // Ghi tay (không qua JSON): mỗi phần 512 KB, tránh đổi sang hex.
            let mut w = Writer::new(ctor);
            w.i64(file_id).i32(ix as i32);
            if big {
                w.i32(parts as i32);
            }
            w.bytes(&bytes);
            let mut tries = 0;
            loop {
                match self.client()?.invoke_raw(&w.0) {
                    Ok(_) => break,
                    Err(e) => {
                        tries += 1;
                        let wait = e.number("FLOOD_WAIT_").filter(|s| *s <= 30);
                        if tries > max_tries || (wait.is_none() && e.code != -1) {
                            return Err(e);
                        }
                        std::thread::sleep(Duration::from_secs(wait.unwrap_or(1) as u64 + 1));
                    }
                }
            }
            progress(bytes.len() as u64);
        }
        Ok(if big {
            json!({ "_": "inputFileBig", "id": file_id.to_string(), "parts": parts, "name": o.name })
        } else {
            json!({ "_": "inputFile", "id": file_id.to_string(), "parts": parts, "name": o.name, "md5_checksum": "" })
        })
    }

    // ---- ảnh động ----

    /// Bot tìm ảnh động của Telegram (@gif) — các app chính thức cũng tìm qua bot này.
    fn gif_bot(&self) -> Result<Value, RpcError> {
        let known = self.cache.lock().unwrap().gif_bot;
        let id = match known {
            Some(id) => id,
            None => {
                let res = self.call(json!({ "_": "contacts.resolveUsername", "username": "gif" }))?;
                self.ingest(&res);
                let id = i64v(&res["peer"]["user_id"]);
                if id == 0 {
                    return Err(err(404, "không tìm thấy bot ảnh động của Telegram"));
                }
                self.cache.lock().unwrap().gif_bot = Some(id);
                id
            }
        };
        Ok(self.input_user(id))
    }

    /// Đổi các tệp ảnh động sang dạng của bảng chọn, ghi sổ để tải ảnh xem trước và gửi theo id.
    fn gif_list<'a>(&self, docs: impl Iterator<Item = &'a Value>) -> Vec<Value> {
        let mut reg = Vec::new();
        let out = docs.filter_map(|d| convert::gif_json(d, &self.base_url, &mut reg)).collect();
        self.register_files(reg);
        out
    }

    fn sticker_list<'a>(&self, docs: impl Iterator<Item = &'a Value>) -> Vec<Value> {
        let mut reg = Vec::new();
        let out = docs.filter_map(|d| convert::sticker_json(d, &self.base_url, &mut reg)).collect();
        self.register_files(reg);
        out
    }

    fn register_files(&self, reg: Vec<FileRef>) {
        let mut cache = self.cache.lock().unwrap();
        for mut f in reg {
            // Tệp đã gặp trong một tin: giữ nguồn tin đó để còn làm mới file_reference.
            if let Some(old) = cache.files.get(&f.key()) {
                (f.conv, f.msg_id) = (old.conv.clone(), old.msg_id);
            }
            cache.files.insert(f.key(), f);
        }
    }

    // ---- sticker (bộ sticker của chính tài khoản Telegram) ----

    /// Các bộ đã cài; tài khoản chưa cài bộ nào → các bộ Telegram đang giới thiệu.
    fn sticker_sets(&self) -> Result<Vec<Value>, RpcError> {
        let usable = |s: &&Value| s["_"] == "stickerSet" && s["masks"] != true && s["emojis"] != true && s["archived"] != true;
        let all = self.call(json!({ "_": "messages.getAllStickers", "hash": "0" }))?;
        let mut sets: Vec<Value> = all["sets"].as_array().into_iter().flatten().filter(usable).cloned().collect();
        if sets.is_empty() {
            let featured = self.call(json!({ "_": "messages.getFeaturedStickers", "hash": "0" }))?;
            sets = featured["sets"].as_array().into_iter().flatten().map(|c| &c["set"]).filter(usable).cloned().collect();
        }
        Ok(sets)
    }

    fn sticker_packs(&self) -> Result<Value, RpcError> {
        let packs: Vec<Value> = self
            .sticker_sets()?
            .iter()
            .map(|s| {
                let (id, hash) = (i64v(&s["id"]), i64v(&s["access_hash"]));
                json!({ "id": format!("{id}:{hash}"), "name": s["title"], "iconUrl": format!("{}/media/stickerset/{id}/{hash}.webp", self.base_url) })
            })
            .collect();
        Ok(json!({ "data": packs }))
    }

    fn sticker_set(&self, id: i64, hash: i64) -> Result<Vec<Value>, RpcError> {
        let set = json!({ "_": "inputStickerSetID", "id": id.to_string(), "access_hash": hash.to_string() });
        let res = self.call(json!({ "_": "messages.getStickerSet", "stickerset": set, "hash": 0 }))?;
        Ok(self.sticker_list(res["documents"].as_array().into_iter().flatten()))
    }

    /// Sticker vừa dùng + yêu thích, đồng bộ với các máy khác của tài khoản.
    fn recent_stickers(&self) -> Result<Value, RpcError> {
        let recent = self.call(json!({ "_": "messages.getRecentStickers", "hash": "0" }))?;
        let faved = self.call(json!({ "_": "messages.getFavedStickers", "hash": "0" })).unwrap_or(Value::Null);
        let docs = [&recent, &faved].into_iter().flat_map(|r| r["stickers"].as_array().into_iter().flatten());
        Ok(json!({ "data": unique_by_id(self.sticker_list(docs), 40) }))
    }

    /// Emoji → sticker gắn emoji đó; chữ → bộ đã cài có tên chứa từ khoá, rồi tới kho chung của Telegram.
    fn search_stickers(&self, keyword: &str) -> Result<Value, RpcError> {
        if keyword.is_empty() {
            return Ok(json!({ "data": [] }));
        }
        if !keyword.chars().any(char::is_alphanumeric) {
            let res = self.call(json!({ "_": "messages.getStickers", "emoticon": keyword, "hash": "0" }))?;
            return Ok(json!({ "data": unique_by_id(self.sticker_list(res["stickers"].as_array().into_iter().flatten()), 60) }));
        }
        let mut out = Vec::new();
        let needle = keyword.to_lowercase();
        let mine = self.sticker_sets().unwrap_or_default();
        for s in mine.iter().filter(|s| s["title"].as_str().unwrap_or("").to_lowercase().contains(&needle)).take(3) {
            out.extend(self.sticker_set(i64v(&s["id"]), i64v(&s["access_hash"])).unwrap_or_default());
        }
        let found = self.call(json!({ "_": "messages.searchStickers", "q": keyword, "emoticon": "", "lang_code": ["vi", "en"], "offset": 0, "limit": 40, "hash": "0" }));
        match found {
            Ok(res) => out.extend(self.sticker_list(res["stickers"].as_array().into_iter().flatten())),
            Err(e) if out.is_empty() => return Err(e),
            Err(_) => {}
        }
        Ok(json!({ "data": unique_by_id(out, 60) }))
    }

    /// Gửi sticker có sẵn trên Telegram (chỉ gửi mã). `set` = "<id bộ>:<access_hash>": lấy lại mã khi server vừa khởi động
    /// lại hoặc file_reference hết hạn.
    fn send_sticker(&self, conv: &str, id: i64, set: &str) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let set = parse_set(set);
        for attempt in 0..2 {
            let known = self.cache.lock().unwrap().files.get(&format!("d{id}")).cloned();
            let file = match (known, set) {
                (Some(f), _) if attempt == 0 => Some(f),
                (_, Some((sid, hash))) => {
                    self.sticker_set(sid, hash)?;
                    self.cache.lock().unwrap().files.get(&format!("d{id}")).cloned()
                }
                _ => None,
            };
            let Some(f) = file else { break };
            let doc = json!({ "_": "inputDocument", "id": f.id.to_string(), "access_hash": f.access_hash.to_string(), "file_reference": f.file_reference });
            let q = json!({ "_": "messages.sendMedia", "peer": peer, "media": { "_": "inputMediaDocument", "id": doc }, "message": "", "random_id": random_id() });
            match self.call(q) {
                Ok(res) => return Ok(self.emit_sent(conv, "", &res, 0)),
                Err(e) if e.message.starts_with("FILE_REFERENCE_") => continue,
                Err(e) if e.message.contains("SEND_STICKERS_FORBIDDEN") => return Err(err(403, "nhóm này không cho gửi sticker")),
                Err(e) => return Err(e),
            }
        }
        Err(err(410, "sticker này đã hết hạn, hãy mở lại bảng chọn rồi gửi"))
    }

    /// Ảnh đại diện một bộ (cột trái bảng chọn) = sticker đầu tiên của bộ; lưu đệm trên đĩa.
    fn serve_set_icon(&self, stream: &TcpStream, id: i64, hash: i64) {
        let path = media_dir().join(format!("s{id}"));
        // Bảng chọn xin mọi ảnh cùng lúc → lấy lần lượt cho khỏi bị giới hạn tần suất.
        static ONE: Mutex<()> = Mutex::new(());
        if !path.is_file() {
            let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
            let icon = self.sticker_set(id, hash).and_then(|list| {
                let first = list.iter().find(|s| s["stickerUrl"] != "").ok_or_else(|| err(404, "bộ sticker không có ảnh tĩnh"))?;
                let url = first["stickerUrl"].as_str().unwrap_or("");
                let f = self.cache.lock().unwrap().files.get(&format!("d{}", first["id"].as_str().unwrap_or(""))).cloned();
                let f = f.ok_or_else(|| err(404, "không có ảnh"))?;
                let thumb = url.split_once("/thumb/").and_then(|(_, t)| t.split('.').next()).unwrap_or("");
                let mut dc = f.dc;
                self.fetch_all(&mut dc, &Self::location_of(&f, thumb))
            });
            match icon {
                Ok(bytes) => store(&path, &bytes),
                Err(e) => {
                    eprintln!("telegram: ảnh bộ sticker {id} lỗi: {e}");
                    return http_error(stream, "404 Not Found");
                }
            }
        }
        serve_file(stream, &path, "image/webp", None)
    }

    /// Tìm ảnh động; từ khoá rỗng = thịnh hành (bot không trả gì → ảnh động đã lưu của tài khoản).
    fn gifs(&self, keyword: &str) -> Result<Value, RpcError> {
        let found = self.gif_bot().and_then(|bot| {
            self.call(json!({ "_": "messages.getInlineBotResults", "bot": bot, "peer": { "_": "inputPeerSelf" }, "query": keyword, "offset": "" }))
        });
        let mut list = match &found {
            Ok(res) => self.gif_list(res["results"].as_array().into_iter().flatten().map(|r| &r["document"])),
            Err(_) => Vec::new(),
        };
        if list.is_empty() && keyword.is_empty() {
            if let Ok(saved) = self.call(json!({ "_": "messages.getSavedGifs", "hash": "0" })) {
                list = self.gif_list(saved["gifs"].as_array().into_iter().flatten());
            }
        }
        if list.is_empty() {
            found?;
        }
        Ok(json!({ "data": { "data_list": list } }))
    }

    /// Gửi ảnh động đã hiện trong bảng chọn: tệp có sẵn trên Telegram nên chỉ gửi mã, không tải lên lại.
    fn send_gif(&self, conv: &str, id: i64) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let stale = || err(410, "ảnh động này đã hết hạn, hãy tìm lại rồi gửi");
        let f = self.cache.lock().unwrap().files.get(&format!("d{id}")).cloned().ok_or_else(stale)?;
        let doc = json!({ "_": "inputDocument", "id": f.id.to_string(), "access_hash": f.access_hash.to_string(), "file_reference": f.file_reference });
        let res = self
            .call(json!({ "_": "messages.sendMedia", "peer": peer, "media": { "_": "inputMediaDocument", "id": doc }, "message": "", "random_id": random_id() }))
            .map_err(|e| if e.message.starts_with("FILE_REFERENCE_") { stale() } else { e })?;
        Ok(self.emit_sent(conv, "", &res, 0))
    }

    /// Gửi lần lượt từng tệp (giữ đúng thứ tự); chú thích đi kèm tệp đầu tiên gửi được. Tệp lỗi không chặn tệp
    /// sau: liệt kê ở `failed` như zca-server. Lỗi hết → Err.
    fn send_attachments(&self, conv: &str, text: &str, items: &[Value], upload_id: &str, reply_to: i64) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let mut failed: Vec<String> = Vec::new();
        let mut ready: Vec<Outgoing> = Vec::new();
        for item in items {
            let Some((src, name)) = media::source(item) else { continue };
            match media::prepare(&src, &name) {
                Ok(o) => ready.push(o),
                Err(e) => failed.push(format!("{name}: {e}")),
            }
        }
        if ready.is_empty() {
            return Err(err(400, if failed.is_empty() { "không có tệp nào để gửi".into() } else { failed.join("; ") }));
        }
        let total: u64 = ready.iter().map(|o| o.size).sum();
        let (mut sent, mut percent) = (0u64, 0u64);
        let mut progress = |n: u64| {
            sent += n;
            // Chỉ báo khi % đổi để không dội SSE.
            let now = sent.min(total) * 100 / total.max(1);
            if !upload_id.is_empty() && now != percent {
                percent = now;
                self.broadcast("upload_progress", &json!({ "uploadId": upload_id, "threadId": conv, "sent": sent.min(total), "total": total }));
            }
        };
        let (mut caption, mut reply, mut last) = (text, reply_to, None);
        for o in &ready {
            let sent = self.upload(o, &mut progress).and_then(|file| {
                let mut attributes = vec![json!({ "_": "documentAttributeFilename", "file_name": o.name })];
                let media = match o.media {
                    Media::Photo { .. } => json!({ "_": "inputMediaUploadedPhoto", "file": file }),
                    Media::Gif { w, h } | Media::ImageFile { w, h } => {
                        attributes.push(json!({ "_": "documentAttributeImageSize", "w": w, "h": h }));
                        if matches!(o.media, Media::Gif { .. }) {
                            attributes.push(json!({ "_": "documentAttributeAnimated" }));
                        }
                        json!({ "_": "inputMediaUploadedDocument", "file": file, "mime_type": o.mime, "attributes": attributes,
                                "force_file": matches!(o.media, Media::ImageFile { .. }) })
                    }
                    Media::File => json!({ "_": "inputMediaUploadedDocument", "file": file, "mime_type": o.mime, "attributes": attributes }),
                };
                let mut q = json!({ "_": "messages.sendMedia", "peer": peer, "media": media, "message": caption, "random_id": random_id() });
                if reply > 0 {
                    q["reply_to"] = json!({ "_": "inputReplyToMessage", "reply_to_msg_id": reply });
                }
                self.call(q)
            });
            match sent {
                Ok(res) => {
                    last = Some(self.emit_sent(conv, caption, &res, reply));
                    (caption, reply) = ("", 0);
                }
                Err(e) => {
                    eprintln!("telegram: gửi tệp lỗi ({:?}, {} byte): {e}", o.media, o.size);
                    failed.push(format!("{}: {}", o.name, e.message));
                }
            }
        }
        match last {
            Some(mut v) => {
                v["failed"] = json!(failed);
                Ok(v)
            }
            None => Err(err(400, failed.join("; "))),
        }
    }

    /// Đánh dấu đã đọc trên máy chủ tới tin mới nhất đã biết (app Telegram ở máy khác cũng về 0).
    fn read(&self, conv: &str) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let top = self.cache.lock().unwrap().unread.get(conv).map(|u| u.top).unwrap_or(0);
        let res = match parse_conv(conv) {
            Some(ConvRef::Channel(id)) => {
                self.call(json!({ "_": "channels.readHistory", "channel": self.input_channel(id).ok_or_else(unknown_conv)?, "max_id": top }))
            }
            _ => self.call(json!({ "_": "messages.readHistory", "peer": peer, "max_id": top })).inspect(|r| self.note_affected(r)),
        };
        // Thành công hay không cũng hỏi lại: badge theo số thật của máy chủ.
        let mut c = self.cache.lock().unwrap();
        c.unread_dirty.insert(conv.to_string());
        res?;
        if let Some(u) = c.unread.get_mut(conv).filter(|u| u.top == top) {
            u.count = 0;
            u.read_max = top;
        }
        // Có tin mới tới trong lúc gửi yêu cầu → vẫn còn chưa đọc, không báo 0.
        let left = c.unread.get(conv).map(|u| u.count).unwrap_or(0);
        drop(c);
        self.broadcast_unread(&[(conv.to_string(), left)]);
        Ok(json!({ "ok": true }))
    }

    /// Bày tỏ / gỡ cảm xúc (messages.sendReaction). `code` = mã cảm xúc GUI gửi lên.
    fn send_reaction(&self, conv: &str, msg_id: i64, code: Option<&str>) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let mut q = json!({ "_": "messages.sendReaction", "peer": peer, "msg_id": msg_id, "add_to_recent": true });
        // Không kèm `reaction` = gỡ cảm xúc của mình.
        if let Some(code) = code {
            let emoji = convert::reaction_emoji(code).ok_or_else(|| err(400, "Telegram không có cảm xúc này."))?;
            q["reaction"] = json!([{ "_": "reactionEmoji", "emoticon": emoji }]);
        }
        let res = self.call(q).map_err(|e| match e.message.as_str() {
            "REACTION_INVALID" => err(400, "Hội thoại này không cho dùng cảm xúc đó."),
            _ => e,
        })?;
        self.on_update(&res, true);
        Ok(json!({ "ok": true }))
    }

    /// Thu hồi (xoá với mọi người).
    fn delete_message(&self, conv: &str, msg_id: i64) -> Result<Value, RpcError> {
        let res = match parse_conv(conv) {
            Some(ConvRef::Channel(id)) => {
                let res = self.call(json!({ "_": "channels.deleteMessages", "channel": self.input_channel(id).ok_or_else(unknown_conv)?, "id": [msg_id] }))?;
                if let Pts::Gap = self.check_channel_pts(id, i64v(&res["pts"]), i64v(&res["pts_count"])) {
                    self.need_channel_diff.lock().unwrap().insert(id);
                }
                res
            }
            Some(_) => self.call(json!({ "_": "messages.deleteMessages", "revoke": true, "id": [msg_id] })).inspect(|r| self.note_affected(r))?,
            None => return Err(unknown_conv()),
        };
        if i64v(&res["pts_count"]) == 0 {
            return Err(err(400, "Telegram không cho xoá tin này (quá hạn hoặc không phải tin của bạn)."));
        }
        self.cache.lock().unwrap().msg_conv.remove(&msg_id);
        self.emit_deleted(conv, msg_id);
        Ok(json!({ "ok": true }))
    }

    /// Ghim / bỏ ghim hội thoại trên Telegram (messages.toggleDialogPin).
    fn toggle_pin(&self, conv: &str, pin: bool) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        self.call(json!({ "_": "messages.toggleDialogPin", "pinned": pin, "peer": { "_": "inputDialogPeer", "peer": peer } })).map_err(|e| {
            if e.message.starts_with("PINNED_DIALOGS_TOO_MUCH") { err(400, "Telegram đã đủ số hội thoại ghim cho phép.") } else { e }
        })?;
        let mut c = self.cache.lock().unwrap();
        c.pinned.retain(|x| x != conv);
        if pin {
            c.pinned.insert(0, conv.to_string());
        }
        c.conv_at = 0;
        Ok(json!({ "ok": true }))
    }

    /// Ghim / bỏ ghim một TIN trong hội thoại (messages.updatePinnedMessage), không báo chuông. `only_me`: ghim
    /// riêng cho tôi — Telegram chỉ có ở chat riêng (`pm_oneside`); nhóm / kênh thì GUI tự giữ ghim riêng trên máy.
    fn pin_message(&self, conv: &str, msg_id: i64, pin: bool, only_me: bool) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        if msg_id <= 0 {
            return Err(err(400, "Thiếu msgId của tin cần ghim."));
        }
        let one_side = pin && only_me;
        if one_side && conv.starts_with('-') {
            return Err(err(400, "Telegram không có ghim riêng trong nhóm / kênh."));
        }
        let res = self
            .call(json!({ "_": "messages.updatePinnedMessage", "silent": true, "unpin": !pin, "pm_oneside": one_side, "peer": peer, "id": msg_id }))
            .map_err(|e| {
                if e.message.starts_with("CHAT_ADMIN_REQUIRED") || e.message.starts_with("CHAT_WRITE_FORBIDDEN") {
                    err(403, "Bạn không có quyền ghim tin trong hội thoại này.")
                } else {
                    e
                }
            })?;
        self.on_update(&res, true);
        self.broadcast("pinned_messages", &json!({ "convId": conv }));
        Ok(json!({ "ok": true, "pinned": pin }))
    }

    /// Tắt / bật thông báo của hội thoại (đồng bộ với app Telegram). `secs` ≤ 0 = tới khi bật lại.
    fn set_mute(&self, conv: &str, mute: bool, secs: i64) -> Result<Value, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        let until = match (mute, secs) {
            (false, _) => 0,
            (true, s) if s > 0 => now_ms() / 1000 + s,
            (true, _) => i32::MAX as i64,
        };
        self.call(json!({
            "_": "account.updateNotifySettings", "peer": { "_": "inputNotifyPeer", "peer": peer },
            "settings": { "_": "inputPeerNotifySettings", "mute_until": until },
        }))?;
        self.cache.lock().unwrap().conv_at = 0;
        Ok(json!({ "ok": true }))
    }

    // ---- REST: hồ sơ, nhóm ----

    fn profile(&self, uid: i64) -> Value {
        let u = self.cache.lock().unwrap().users.get(&uid).cloned().unwrap_or(Value::Null);
        let phone = u["phone"].as_str().filter(|p| !p.is_empty()).map(|p| format!("+{p}")).unwrap_or_default();
        json!({
            "userId": uid.to_string(), "displayName": self.user_name(uid), "avatar": self.peer_avatar(&uid.to_string()),
            "phoneNumber": phone, "username": u["username"].as_str().unwrap_or(""), "isBot": u["bot"] == true,
        })
    }

    /// Danh bạ (contacts.getContacts) → [{userId, displayName, avatar, phone}].
    fn contacts(&self) -> Result<Value, RpcError> {
        let res = self.call(json!({ "_": "contacts.getContacts", "hash": 0 }))?;
        self.ingest(&res);
        let me = self.my_id();
        let mut list: Vec<Value> = res["contacts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| i64v(&c["user_id"]))
            .filter(|&id| id != 0 && id != me)
            .map(|id| {
                let p = self.profile(id);
                json!({ "userId": p["userId"], "displayName": p["displayName"], "avatar": p["avatar"], "phone": p["phoneNumber"] })
            })
            .collect();
        list.sort_by_key(|c| c["displayName"].as_str().unwrap_or("").to_lowercase());
        Ok(json!({ "contacts": list }))
    }

    /// Thông tin nhóm / kênh + danh sách thành viên (kèm tên / avatar).
    fn group_full(&self, conv: &str) -> Result<(Value, Vec<Value>), RpcError> {
        let (mut admins, mut creator, mut member_ids) = (Vec::new(), String::new(), Vec::new());
        let (about, total) = match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => {
                let res = self.call(json!({ "_": "messages.getFullChat", "chat_id": id }))?;
                self.ingest(&res);
                for p in res["full_chat"]["participants"]["participants"].as_array().into_iter().flatten() {
                    let uid = i64v(&p["user_id"]);
                    match p["_"].as_str().unwrap_or("") {
                        "chatParticipantCreator" => creator = uid.to_string(),
                        "chatParticipantAdmin" => admins.push(uid.to_string()),
                        _ => {}
                    }
                    member_ids.push(uid);
                }
                (res["full_chat"]["about"].as_str().unwrap_or("").to_string(), member_ids.len() as i64)
            }
            Some(ConvRef::Channel(id)) => {
                let channel = self.input_channel(id).ok_or_else(unknown_conv)?;
                let res = self.call(json!({ "_": "channels.getFullChannel", "channel": channel }))?;
                self.ingest(&res);
                let full = &res["full_chat"];
                // Kênh phát tin / nhóm ẩn thành viên: máy chủ từ chối → chỉ có tổng số.
                let q = json!({ "_": "channels.getParticipants", "channel": channel, "filter": { "_": "channelParticipantsRecent" }, "offset": 0, "limit": 200, "hash": 0 });
                if let Ok(parts) = self.call(q) {
                    self.ingest(&parts);
                    for p in parts["participants"].as_array().into_iter().flatten() {
                        let uid = if p.get("user_id").is_some() { i64v(&p["user_id"]) } else { i64v(&p["peer"]["user_id"]) };
                        if uid == 0 {
                            continue;
                        }
                        match p["_"].as_str().unwrap_or("") {
                            "channelParticipantCreator" => creator = uid.to_string(),
                            "channelParticipantAdmin" => admins.push(uid.to_string()),
                            _ => {}
                        }
                        member_ids.push(uid);
                    }
                }
                (full["about"].as_str().unwrap_or("").to_string(), full["participants_count"].as_i64().unwrap_or(member_ids.len() as i64))
            }
            _ => return Err(err(400, "không phải là nhóm")),
        };
        let members: Vec<Value> = member_ids.iter().map(|&uid| self.profile(uid)).collect();
        let ids: Vec<String> = member_ids.iter().map(i64::to_string).collect();
        let info = json!({
            "groupId": conv, "name": self.conv_name(conv), "avt": self.peer_avatar(conv), "desc": about, "memberIds": ids,
            "totalMember": total.max(ids.len() as i64), "creatorId": creator, "adminIds": admins,
        });
        Ok((info, members))
    }

    /// Link mời: link đang có (exported_invite) → không có thì tạo (messages.exportChatInvite).
    fn invite_link(&self, conv: &str) -> Result<String, RpcError> {
        let peer = self.input_peer(conv).ok_or_else(unknown_conv)?;
        // Nhóm / kênh công khai: link theo username.
        if let Some(ConvRef::Channel(id)) = parse_conv(conv) {
            let name = self.cache.lock().unwrap().chats.get(&id).and_then(|c| c["username"].as_str().map(str::to_string)).filter(|n| !n.is_empty());
            if let Some(name) = name {
                return Ok(format!("https://t.me/{name}"));
            }
        }
        let full = match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => self.call(json!({ "_": "messages.getFullChat", "chat_id": id })),
            Some(ConvRef::Channel(id)) => self.call(json!({ "_": "channels.getFullChannel", "channel": self.input_channel(id).ok_or_else(unknown_conv)? })),
            _ => return Err(err(400, "không phải là nhóm")),
        };
        if let Some(link) = full.ok().and_then(|f| f["full_chat"]["exported_invite"]["link"].as_str().map(str::to_string)).filter(|l| !l.is_empty()) {
            return Ok(link);
        }
        let res = self.call(json!({ "_": "messages.exportChatInvite", "peer": peer })).map_err(|e| match e.message.as_str() {
            "CHAT_ADMIN_REQUIRED" => err(403, "Chỉ quản trị viên mới tạo được link mời."),
            _ => e,
        })?;
        res["link"].as_str().filter(|l| !l.is_empty()).map(str::to_string).ok_or_else(|| err(400, "máy chủ không trả link mời"))
    }

    /// Tạo nhóm thường (messages.createChat). Người chặn người lạ thêm vào nhóm nằm trong `missing_invitees` →
    /// `errorMembers` (nhóm vẫn được tạo). Cùng khuôn trả về với zca-server.
    fn create_group(&self, title: &str, users: &[i64]) -> Result<Value, RpcError> {
        let title = title.trim();
        if title.is_empty() || users.is_empty() {
            return Err(err(400, "Cần tên nhóm và ít nhất một thành viên."));
        }
        let list: Vec<Value> = users.iter().map(|&u| self.input_user(u)).collect();
        let res = self.call(json!({ "_": "messages.createChat", "users": list, "title": title })).map_err(|e| match e.message.as_str() {
            "USERS_TOO_FEW" | "USER_PRIVACY_RESTRICTED" => err(403, "Những người đã chọn không cho phép thêm họ vào nhóm."),
            "USER_RESTRICTED" | "PEER_FLOOD" => err(403, "Telegram đang tạm giới hạn tài khoản này tạo nhóm. Hãy thử lại sau."),
            _ => e,
        })?;
        let (conv, missing) = convert::created_group(&res).ok_or_else(|| err(500, "máy chủ không trả nhóm vừa tạo"))?;
        // Danh sách hội thoại đã đổi → lượt sau lấy lại.
        self.cache.lock().unwrap().conv_at = 0;
        self.on_update(&res["updates"], true);
        Ok(json!({ "success": true, "data": { "groupId": conv, "errorMembers": missing } }))
    }

    /// Máy chủ báo thành công nhưng kèm người không cho phép bị thêm vào nhóm (`missing_invitees`) → câu lỗi từng người.
    fn refused_invites(&self, res: &Value) -> Vec<String> {
        let list = res["missing_invitees"].as_array().into_iter().flatten();
        list.map(|m| format!("{} không cho phép người khác thêm vào nhóm", self.user_name(i64v(&m["user_id"])))).collect()
    }

    fn add_members(&self, conv: &str, users: &[i64]) -> Result<Value, RpcError> {
        let mut errors = Vec::new();
        match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => {
                for &uid in users {
                    match self.call(json!({ "_": "messages.addChatUser", "chat_id": id, "user_id": self.input_user(uid), "fwd_limit": 100 })) {
                        Ok(res) => {
                            self.on_update(&res["updates"], true);
                            errors.extend(self.refused_invites(&res));
                        }
                        Err(e) => errors.push(format!("{}: {}", self.user_name(uid), e.message)),
                    }
                }
            }
            Some(ConvRef::Channel(id)) => {
                let list: Vec<Value> = users.iter().map(|&u| self.input_user(u)).collect();
                match self.call(json!({ "_": "channels.inviteToChannel", "channel": self.input_channel(id).ok_or_else(unknown_conv)?, "users": list })) {
                    Ok(res) => {
                        self.on_update(&res["updates"], true);
                        errors = self.refused_invites(&res);
                    }
                    Err(e) => errors = users.iter().map(|&u| format!("{}: {}", self.user_name(u), e.message)).collect(),
                }
            }
            _ => return Err(err(400, "không phải là nhóm")),
        }
        if errors.len() == users.len() && !users.is_empty() {
            return Err(err(400, errors.join("; ")));
        }
        Ok(json!({ "ok": true, "errors": errors }))
    }

    fn leave_group(&self, conv: &str) -> Result<Value, RpcError> {
        let res = match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => self.call(json!({ "_": "messages.deleteChatUser", "chat_id": id, "user_id": { "_": "inputUserSelf" } }))?,
            Some(ConvRef::Channel(id)) => self.call(json!({ "_": "channels.leaveChannel", "channel": self.input_channel(id).ok_or_else(unknown_conv)? }))?,
            _ => return Err(err(400, "không phải là nhóm")),
        };
        {
            // Danh sách hội thoại đã đổi → lượt sau lấy lại, bỏ số chưa đọc của nhóm này.
            let mut c = self.cache.lock().unwrap();
            c.conv_at = 0;
            c.unread.remove(conv);
            c.unread_dirty.remove(conv);
        }
        self.on_update(&res, true);
        Ok(json!({ "ok": true }))
    }

    fn rename_group(&self, conv: &str, title: &str) -> Result<Value, RpcError> {
        let (id, res) = match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => (id, self.call(json!({ "_": "messages.editChatTitle", "chat_id": id, "title": title }))?),
            Some(ConvRef::Channel(id)) => {
                (id, self.call(json!({ "_": "channels.editTitle", "channel": self.input_channel(id).ok_or_else(unknown_conv)?, "title": title }))?)
            }
            _ => return Err(err(400, "không phải là nhóm")),
        };
        if let Some(ch) = self.cache.lock().unwrap().chats.get_mut(&id) {
            ch["title"] = json!(title);
        }
        self.on_update(&res, true);
        Ok(json!({ "ok": true }))
    }

    /// Nhóm chung với một người (messages.getCommonChats) → [{groupId, name, avatar}].
    fn common_chats(&self, uid: i64) -> Result<Value, RpcError> {
        let res = self.call(json!({ "_": "messages.getCommonChats", "user_id": self.input_user(uid), "max_id": 0, "limit": 100 }))?;
        self.ingest(&res);
        let groups: Vec<Value> = res["chats"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let id = i64v(&c["id"]);
                let conv = match c["_"].as_str()? {
                    "channel" => format!("-100{id}"),
                    "chat" => format!("-{id}"),
                    _ => return None,
                };
                Some(json!({ "groupId": conv, "name": c["title"].as_str().unwrap_or(""), "avatar": self.peer_avatar(&conv) }))
            })
            .collect();
        Ok(json!({ "groups": groups }))
    }

    // ---- sao lưu Zacord trong Tin nhắn đã lưu ----

    /// Tin mang bản sao lưu mới nhất; None = chưa có bản nào.
    fn latest_backup(&self) -> Result<Option<Value>, RpcError> {
        let mut offset_id = 0;
        for _ in 0..BACKUP_PAGES {
            let res = self.call(json!({
                "_": "messages.search", "peer": { "_": "inputPeerSelf" }, "q": "", "filter": { "_": "inputMessagesFilterDocument" },
                "min_date": 0, "max_date": 0, "offset_id": offset_id, "add_offset": 0, "limit": 100, "max_id": 0, "min_id": 0, "hash": 0,
            }))?;
            self.ingest(&res);
            let page = res["messages"].as_array().map(Vec::as_slice).unwrap_or_default();
            if let Some(m) = newest_backup(page) {
                return Ok(Some(m.clone()));
            }
            let next = page.iter().map(|m| i64v(&m["id"])).filter(|id| *id > 0).min().unwrap_or(0);
            if next == 0 || next == offset_id {
                break;
            }
            offset_id = next;
        }
        Ok(None)
    }

    /// {found, name, size, date (ms), fileId} — ghi luôn tệp vào sổ để `download_backup` tải được.
    fn latest_backup_json(&self) -> Result<Value, RpcError> {
        let Some(m) = self.latest_backup()? else { return Ok(json!({ "found": false })) };
        let _ = self.message_json(&m);
        let d = &m["media"]["document"];
        Ok(json!({
            "found": true, "name": convert::doc_name(d), "size": i64v(&d["size"]), "date": i64v(&m["date"]) * 1000,
            "fileId": i64v(&d["id"]).to_string(),
        }))
    }

    /// Chạy `work` ở luồng riêng, tiến độ ở `transfer`. Đang có lượt khác → Err.
    fn start_transfer(&self, work: impl FnOnce(&Telegram) -> Result<(), RpcError> + Send + 'static) -> Result<Value, RpcError> {
        {
            let mut t = self.transfer.lock().unwrap();
            if t.running {
                return Err(err(400, "đang gửi / tải một bản sao lưu khác"));
            }
            *t = Transfer { running: true, ..Default::default() };
        }
        let this = self.this.clone();
        std::thread::spawn(move || {
            let Some(tg) = this.upgrade() else { return };
            let result = work(&tg);
            let mut t = tg.transfer.lock().unwrap();
            t.running = false;
            if let Err(e) = result {
                eprintln!("telegram: bản sao lưu lỗi: {e}");
                t.error = if e.message.is_empty() { "lỗi không rõ".into() } else { e.message };
            }
        });
        Ok(json!({ "ok": true }))
    }

    /// Gửi tệp `path` vào Tin nhắn đã lưu với tên `name`.
    fn upload_backup(&self, path: &str, name: &str, caption: &str) -> Result<Value, RpcError> {
        if !is_backup_name(name) {
            return Err(err(400, "tên bản sao lưu không hợp lệ"));
        }
        let file = media::prepare(path, name).map_err(|m| err(400, m))?;
        let caption = caption.to_string();
        self.start_transfer(move |tg| {
            tg.transfer.lock().unwrap().total = file.size;
            let input = tg.upload(&file, &mut |n| tg.transfer.lock().unwrap().done += n)?;
            let media = json!({
                "_": "inputMediaUploadedDocument", "file": input, "mime_type": file.mime, "force_file": true,
                "attributes": [{ "_": "documentAttributeFilename", "file_name": file.name }],
            });
            let res = tg.call(json!({
                "_": "messages.sendMedia", "peer": { "_": "inputPeerSelf" }, "media": media, "message": caption, "random_id": random_id(),
            }))?;
            tg.emit_sent(&tg.my_id().to_string(), &caption, &res, 0);
            Ok(())
        })
    }

    /// Tải tệp `file_id` (từ `latest_backup_json`) về `path`; ghi ra tệp .part trước, đủ dung lượng mới đổi tên.
    fn download_backup(&self, file_id: &str, path: &str) -> Result<Value, RpcError> {
        let key = format!("d{file_id}");
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.file_name().and_then(|n| n.to_str()).is_some_and(is_backup_name) {
            return Err(err(400, "đường dẫn lưu không hợp lệ"));
        }
        let file = self.cache.lock().unwrap().files.get(&key).cloned().ok_or_else(|| err(404, "không còn thấy bản sao lưu này"))?;
        self.start_transfer(move |tg| {
            tg.transfer.lock().unwrap().total = file.size;
            let part = path.with_extension("7z.part");
            let result = tg.fetch_to(&key, file, &part);
            if let Err(e) = result.and_then(|()| std::fs::rename(&part, &path).map_err(|e| err(400, format!("không ghi được tệp: {e}")))) {
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
            Ok(())
        })
    }

    fn fetch_to(&self, key: &str, mut file: FileRef, part: &std::path::Path) -> Result<(), RpcError> {
        let disk = |e: std::io::Error| err(400, format!("không ghi được tệp: {e}"));
        let mut out = std::fs::File::create(part).map_err(disk)?;
        let (mut dc, mut offset, mut tries) = (file.dc, 0u64, 0);
        while offset < file.size {
            match self.get_chunk(&mut dc, &Self::location_of(&file, ""), offset, CHUNK) {
                Ok(bytes) if bytes.is_empty() => return Err(err(400, "tệp trên Telegram bị thiếu dữ liệu")),
                Ok(bytes) => {
                    out.write_all(&bytes).map_err(disk)?;
                    offset += bytes.len() as u64;
                    tries = 0;
                    self.transfer.lock().unwrap().done = offset;
                }
                // Tham chiếu tệp hết hạn → đọc lại tin để lấy bản mới; mất mạng → chờ rồi tải tiếp từ chỗ dở.
                Err(e) if tries < 10 && e.message.starts_with("FILE_REFERENCE_") => {
                    tries += 1;
                    file = self.refresh_ref(key).ok_or(e)?;
                }
                Err(e) if tries < 10 && e.code == -1 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_secs(2));
                }
                Err(e) => return Err(e),
            }
        }
        out.sync_all().map_err(disk)
    }

    // ---- tải ảnh / tệp về (upload.getFile) ----

    /// Kết nối tới DC giữ tệp. DC nhà → kết nối chính; DC khác → kết nối riêng, mượn đăng nhập bằng
    /// auth.exportAuthorization / importAuthorization (khoá của từng DC được lưu lại cho lần sau).
    fn file_client(&self, dc: i32) -> Result<Arc<Client>, RpcError> {
        let main = self.client()?;
        if dc == main.dc || dc <= 0 {
            return Ok(main);
        }
        let _one = self.file_flight.lock().unwrap();
        if let Some(c) = self.file_clients.lock().unwrap().get(&dc).filter(|c| c.is_alive()) {
            return Ok(c.clone());
        }
        let saved = self.file_keys.lock().unwrap().get(&dc).copied();
        let (client, _updates) = Client::connect(dc, &self.dc_addr(dc), saved, self.app_info()?)?;
        if saved.is_none() {
            self.import_auth(&client)?;
        }
        if let Some(old) = self.file_clients.lock().unwrap().insert(dc, client.clone()) {
            old.close();
        }
        Ok(client)
    }

    fn import_auth(&self, client: &Client) -> Result<(), RpcError> {
        let exported = self.call(json!({ "_": "auth.exportAuthorization", "dc_id": client.dc }))?;
        client.invoke(&json!({ "_": "auth.importAuthorization", "id": exported["id"], "bytes": exported["bytes"] }))?;
        self.file_keys.lock().unwrap().insert(client.dc, client.auth_key);
        self.save_session();
        Ok(())
    }

    /// Một đoạn của tệp. `dc` được cập nhật nếu máy chủ báo tệp nằm ở DC khác (FILE_MIGRATE_n).
    fn get_chunk(&self, dc: &mut i32, location: &Value, offset: u64, limit: u64) -> Result<Vec<u8>, RpcError> {
        let q = json!({ "_": "upload.getFile", "precise": true, "location": location, "offset": offset.to_string(), "limit": limit });
        let body = tl::encode(&q).map_err(|e| err(-1, e.0))?;
        let file_ctor = tl::ctor("upload.file").map_err(|e| err(-1, e.0))?.id;
        let mut last = err(-1, "không tải được tệp");
        for _ in 0..4 {
            let client = self.file_client(*dc)?;
            let home_dc = *self.dc.lock().unwrap();
            match client.invoke_raw(&body) {
                Ok(raw) => {
                    // upload.file type:storage.FileType mtime:int bytes:bytes — đọc tay, tránh đổi 1 MB sang hex.
                    let mut r = Reader::new(&raw);
                    let parsed = (|| {
                        if r.u32().ok()? != file_ctor {
                            return None;
                        }
                        r.u32().ok()?;
                        r.i32().ok()?;
                        r.bytes().ok().map(<[u8]>::to_vec)
                    })();
                    return parsed.ok_or_else(|| err(501, "Tệp này nằm trên CDN của Telegram — Zacord chưa tải được."));
                }
                Err(e) if e.code == 303 => match e.message.rsplit('_').next().and_then(|n| n.parse().ok()) {
                    Some(new_dc) => *dc = new_dc,
                    None => return Err(e),
                },
                // Khoá của DC này chưa / hết được uỷ quyền → mượn đăng nhập lại.
                Err(e) if e.code == 401 && client.dc != home_dc => {
                    self.import_auth(&client)?;
                    last = e;
                }
                Err(e) => match e.number("FLOOD_WAIT_").filter(|s| *s <= 20) {
                    Some(secs) => {
                        std::thread::sleep(Duration::from_secs(secs as u64 + 1));
                        last = e;
                    }
                    None if e.code == -1 && !client.is_alive() => last = e,
                    None => return Err(e),
                },
            }
        }
        Err(last)
    }

    fn fetch_all(&self, dc: &mut i32, location: &Value) -> Result<Vec<u8>, RpcError> {
        let mut out = Vec::new();
        loop {
            let chunk = self.get_chunk(dc, location, out.len() as u64, CHUNK)?;
            let done = (chunk.len() as u64) < CHUNK;
            out.extend_from_slice(&chunk);
            if done || out.len() as u64 > 64 * CHUNK {
                return Ok(out);
            }
        }
    }

    /// Vị trí tải của một ảnh / tệp trong sổ. `thumb` = cỡ ảnh ("" = tệp gốc).
    fn location_of(f: &FileRef, thumb: &str) -> Value {
        json!({
            "_": if f.photo { "inputPhotoFileLocation" } else { "inputDocumentFileLocation" },
            "id": f.id.to_string(), "access_hash": f.access_hash.to_string(), "file_reference": f.file_reference, "thumb_size": thumb,
        })
    }

    /// file_reference hết hạn → đọc lại tin chứa ảnh / tệp để lấy bản mới.
    fn refresh_ref(&self, key: &str) -> Option<FileRef> {
        let old = self.cache.lock().unwrap().files.get(key).cloned()?;
        if old.msg_id == 0 && old.set.0 != 0 {
            self.sticker_set(old.set.0, old.set.1).ok()?;
            return self.cache.lock().unwrap().files.get(key).cloned().filter(|f| f.file_reference != old.file_reference);
        }
        let res = self.fetch_messages(&old.conv, &[old.msg_id]).ok()?;
        for m in res["messages"].as_array().into_iter().flatten() {
            let _ = self.message_json(m);
        }
        self.cache.lock().unwrap().files.get(key).cloned().filter(|f| f.file_reference != old.file_reference)
    }

    /// GET /media/… — trả ảnh / tệp / avatar (tải qua MTProto, có lưu đệm trên đĩa).
    ///   /media/photo/<id>/<cỡ>.jpg        ảnh trong tin
    ///   /media/doc/<id>/<tên tệp>         tệp / video / tin thoại
    ///   /media/doc/<id>/thumb/<cỡ>.jpg    ảnh thu nhỏ của tệp
    ///   /media/avatar/<convId>/<photo_id>.jpg
    ///   /media/stickerset/<id>/<access_hash>.webp   ảnh đại diện bộ sticker
    fn serve_media(&self, stream: &TcpStream, segs: &[&str], range: Option<(u64, Option<u64>)>) {
        let not_found = || http_error(stream, "404 Not Found");
        let stem = |s: &str| s.split('.').next().unwrap_or("").to_string();
        let ok_id = |s: &str| !s.is_empty() && s.len() <= 24 && s.chars().all(|c| c.is_ascii_digit() || c == '-');
        let ok_size = |s: &str| !s.is_empty() && s.len() <= 4 && s.chars().all(|c| c.is_ascii_alphanumeric());
        // (khoá sổ, tên tệp đệm, cỡ ảnh thu nhỏ, kiểu nội dung, là tệp gốc)
        let (key, cache_name, thumb, mut mime, whole) = match segs {
            ["photo", id, size] if ok_id(id) && ok_size(&stem(size)) => (format!("p{id}"), format!("p{id}_{}", stem(size)), stem(size), "image/jpeg".to_string(), false),
            ["doc", id, "thumb", size] if ok_id(id) && ok_size(&stem(size)) => (format!("d{id}"), format!("d{id}_{}", stem(size)), stem(size), "image/jpeg".to_string(), false),
            ["doc", id, _name] if ok_id(id) => (format!("d{id}"), format!("d{id}"), String::new(), String::new(), true),
            ["avatar", conv, photo] if ok_id(conv) && ok_id(&stem(photo)) => return self.serve_avatar(stream, conv, &stem(photo)),
            ["stickerset", id, hash] if ok_id(id) && ok_id(&stem(hash)) => {
                return self.serve_set_icon(stream, id.parse().unwrap_or(0), stem(hash).parse().unwrap_or(0));
            }
            _ => return not_found(),
        };
        let path = media_dir().join(&cache_name);
        let Some(mut file_ref) = self.cache.lock().unwrap().files.get(&key).cloned() else {
            // Server vừa khởi động lại: chưa gặp lại tin chứa tệp này → chỉ còn bản đệm (nếu có).
            return if path.is_file() { serve_file(stream, &path, "application/octet-stream", range) } else { not_found() };
        };
        if whole {
            mime = if file_ref.mime.is_empty() { "application/octet-stream".into() } else { file_ref.mime.clone() };
        }
        if path.is_file() {
            return serve_file(stream, &path, &mime, range);
        }
        let mut dc = file_ref.dc;
        for attempt in 0..2 {
            let location = Self::location_of(&file_ref, &thumb);
            let result = if whole && file_ref.size > INLINE_MAX {
                self.stream_document(stream, &mut dc, &location, file_ref.size, &mime, range, &path)
            } else {
                self.fetch_all(&mut dc, &location).map(|bytes| {
                    store(&path, &bytes);
                    serve_bytes(stream, &bytes, &mime, range);
                })
            };
            match result {
                Ok(()) => return,
                Err(e) if attempt == 0 && e.message.starts_with("FILE_REFERENCE_") => match self.refresh_ref(&key) {
                    Some(fresh) => file_ref = fresh,
                    None => return http_error(stream, "410 Gone"),
                },
                // Đã gửi dở phần đầu cho client → chỉ còn cách đóng kết nối.
                Err(e) if e.code == -2 => return,
                Err(e) => {
                    eprintln!("telegram: tải {cache_name} lỗi: {e}");
                    return http_error(stream, if e.code == 501 { "501 Not Implemented" } else { "502 Bad Gateway" });
                }
            }
        }
    }

    fn serve_avatar(&self, stream: &TcpStream, conv: &str, photo_id: &str) {
        let path = media_dir().join(format!("a{photo_id}"));
        if path.is_file() {
            return serve_file(stream, &path, "image/jpeg", None);
        }
        let dc = {
            let c = self.cache.lock().unwrap();
            let photo = match parse_conv(conv) {
                Some(ConvRef::User(id)) => c.users.get(&id).map(|u| &u["photo"]),
                Some(ConvRef::Chat(id)) | Some(ConvRef::Channel(id)) => c.chats.get(&id).map(|ch| &ch["photo"]),
                None => None,
            };
            photo.and_then(|p| p["dc_id"].as_i64())
        };
        let (Some(mut dc), Some(peer)) = (dc.map(|d| d as i32), self.input_peer(conv)) else { return http_error(stream, "404 Not Found") };
        let location = json!({ "_": "inputPeerPhotoFileLocation", "peer": peer, "photo_id": photo_id });
        match self.fetch_all(&mut dc, &location) {
            Ok(bytes) if !bytes.is_empty() => {
                store(&path, &bytes);
                serve_bytes(stream, &bytes, "image/jpeg", None);
            }
            Ok(_) => http_error(stream, "404 Not Found"),
            Err(e) => {
                if std::env::var_os("TELEGRAM_DEBUG").is_some() {
                    eprintln!("telegram: tải avatar {conv} lỗi: {e}");
                }
                http_error(stream, "502 Bad Gateway")
            }
        }
    }

    /// Tệp lớn: vừa tải từng đoạn 1 MB vừa trả cho client (trình phát video chạy ngay, tua bằng Range). Đọc trọn
    /// từ đầu tới cuối thì lưu đệm lại. Lỗi sau khi đã gửi header → mã -2 (không trả lời lần hai được).
    #[allow(clippy::too_many_arguments)]
    fn stream_document(
        &self,
        stream: &TcpStream,
        dc: &mut i32,
        location: &Value,
        total: u64,
        mime: &str,
        range: Option<(u64, Option<u64>)>,
        cache_path: &std::path::Path,
    ) -> Result<(), RpcError> {
        let start = range.map(|r| r.0).unwrap_or(0);
        let end = range.and_then(|r| r.1).unwrap_or(total - 1).min(total - 1);
        if start > end {
            http_error(stream, "416 Range Not Satisfiable");
            return Ok(());
        }
        let mut offset = start / CHUNK * CHUNK;
        // Đoạn đầu tải trước khi gửi header: lỗi (hết hạn file_reference…) còn báo được bằng mã HTTP.
        let mut chunk = self.get_chunk(dc, location, offset, CHUNK)?;
        let mut w = stream;
        let head = format!(
            "HTTP/1.1 {}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{}Connection: close\r\n\r\n",
            if range.is_some() { "206 Partial Content" } else { "200 OK" },
            end - start + 1,
            if range.is_some() { format!("Content-Range: bytes {start}-{end}/{total}\r\n") } else { String::new() },
        );
        w.write_all(head.as_bytes()).map_err(|_| err(-2, "client đóng kết nối"))?;
        let whole = start == 0 && end == total - 1;
        let part = cache_path.with_extension("part");
        let mut keep = if whole { std::fs::create_dir_all(media_dir()).ok().and_then(|_| std::fs::File::create(&part).ok()) } else { None };
        loop {
            let (from, to) = (start.max(offset), (end + 1).min(offset + chunk.len() as u64));
            if from < to && w.write_all(&chunk[(from - offset) as usize..(to - offset) as usize]).is_err() {
                // Trình phát đóng kết nối (tua / dừng) → thôi tải.
                drop(keep.take());
                let _ = std::fs::remove_file(&part);
                return Err(err(-2, "client đóng kết nối"));
            }
            if let Some(f) = keep.as_mut() {
                if f.write_all(&chunk).is_err() {
                    keep = None;
                }
            }
            offset += CHUNK;
            if offset > end || (chunk.len() as u64) < CHUNK {
                break;
            }
            chunk = match self.get_chunk(dc, location, offset, CHUNK) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("telegram: tải tệp dở dang: {e}");
                    drop(keep.take());
                    let _ = std::fs::remove_file(&part);
                    return Err(err(-2, e.message));
                }
            };
        }
        if keep.take().is_some() {
            let _ = std::fs::rename(&part, cache_path);
        }
        Ok(())
    }

    // ---- định tuyến REST ----

    pub fn handle(self: &Arc<Self>, stream: TcpStream, req: Request) {
        let segs: Vec<String> = req.path.trim_matches('/').split('/').map(|p| crate::pct_decode(p, false)).collect();
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        let q = |k: &str| req.query.iter().find(|p| p.0 == k).map(|p| p.1.clone()).unwrap_or_default();
        let b = &req.body;
        let reply = |r: Result<Value, RpcError>| match r {
            Ok(v) => respond(&stream, "200 OK", &v),
            Err(e) => {
                let status = match e.code {
                    401 => "401 Unauthorized",
                    400 | 403 | 404 | 420 => "400 Bad Request",
                    _ => "502 Bad Gateway",
                };
                respond(&stream, status, &json!({ "error": format!("Telegram: {}", e.message) }))
            }
        };
        match (req.method.as_str(), segs.as_slice()) {
            ("GET", ["healthz"]) => respond(&stream, "200 OK", &json!({ "ok": true, "mode": "telegram", "loggedIn": self.logged_in() })),
            ("GET", ["media", rest @ ..]) => self.serve_media(&stream, rest, req.range),
            // api_id / api_hash (https://my.telegram.org): đã có chưa / đặt mới.
            ("GET", ["config"]) => respond(&stream, "200 OK", &json!({ "hasApi": self.api.lock().unwrap().is_some() })),
            ("POST", ["config"]) => {
                let id = i64v(&b["apiId"]);
                let hash = s(b, "apiHash").trim().to_lowercase();
                if id <= 0 || id > i32::MAX as i64 || hash.len() != 32 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    return respond(&stream, "400 Bad Request", &json!({ "error": "api_id phải là số, api_hash gồm 32 ký tự hex (xem my.telegram.org)." }));
                }
                if self.logged_in() {
                    return respond(&stream, "409 Conflict", &json!({ "error": "Đang đăng nhập — đăng xuất Telegram trước khi đổi api_id." }));
                }
                // Kết nối cũ (nếu có) mang api_id cũ trong initConnection → bỏ, lần gọi tới tạo kết nối mới.
                if let Some(c) = self.client.lock().unwrap().take() {
                    c.close();
                }
                *self.api.lock().unwrap() = Some((id as i32, hash));
                self.save_session();
                respond(&stream, "200 OK", &json!({ "ok": true }))
            }
            ("POST", ["login", "password"]) => {
                let sent = self.password_tx.lock().unwrap().as_ref().is_some_and(|tx| tx.send(s(b, "password").to_string()).is_ok());
                if sent {
                    respond(&stream, "200 OK", &json!({ "ok": true }))
                } else {
                    respond(&stream, "409 Conflict", &json!({ "error": "Không có phiên đăng nhập nào đang chờ mật khẩu." }))
                }
            }
            ("GET", ["session", "register"]) => {
                if sse_head(&stream) {
                    self.qr_login(&stream);
                }
            }
            ("GET", ["session", _]) => respond(&stream, "200 OK", &json!({ "isLoggedIn": self.logged_in() })),
            ("DELETE", ["session", _]) => {
                self.logout();
                respond(&stream, "200 OK", &json!({ "message": "Đã đăng xuất" }))
            }
            // "Đăng nhập lại bằng phiên đã lưu": chờ lượt kiểm tra phiên lúc khởi động xong.
            ("POST", ["session", _, "reconnect"]) => {
                let started = Instant::now();
                while self.restoring.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(45) {
                    std::thread::sleep(Duration::from_millis(200));
                }
                if self.logged_in() {
                    respond(&stream, "200 OK", &json!({ "ok": true }))
                } else if self.restoring.load(Ordering::SeqCst) {
                    respond(&stream, "503 Service Unavailable", &json!({ "error": "Đang kết nối tới Telegram…" }))
                } else {
                    respond(&stream, "401 Unauthorized", &json!({ "error": "Chưa đăng nhập Telegram." }))
                }
            }
            ("GET", ["session", _, "events"]) => {
                let (tx, rx) = std::sync::mpsc::channel::<String>();
                self.subscribers.lock().unwrap().push(tx);
                if !sse_head(&stream) {
                    return;
                }
                let mut w = &stream;
                loop {
                    let frame = match rx.recv_timeout(Duration::from_secs(15)) {
                        Ok(f) => f,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => ": ping\n\n".to_string(),
                        Err(_) => return,
                    };
                    if w.write_all(frame.as_bytes()).is_err() || w.flush().is_err() {
                        return;
                    }
                }
            }
            // Mọi endpoint theo phiên còn lại cần đăng nhập.
            (_, ["session", _, ..]) if !self.logged_in() => respond(&stream, "401 Unauthorized", &json!({ "error": "Chưa đăng nhập Telegram." })),
            ("GET", ["session", _, "backup", "latest"]) => reply(self.latest_backup_json()),
            ("GET", ["session", _, "backup", "status"]) => {
                let t = self.transfer.lock().unwrap().clone();
                respond(&stream, "200 OK", &json!({ "running": t.running, "done": t.done, "total": t.total, "error": t.error }))
            }
            ("POST", ["session", _, "backup", "upload"]) => reply(self.upload_backup(s(b, "path"), s(b, "name"), s(b, "caption"))),
            ("POST", ["session", _, "backup", "download"]) => reply(self.download_backup(s(b, "fileId"), s(b, "path"))),
            ("GET", ["session", _, "conversations"]) => reply(self.conversations()),
            ("GET", ["session", _, "messages"]) => {
                let (conv, before) = (q("threadId"), q("beforeTs").parse().unwrap_or(0));
                // types=chat.photo,chat.video.msg… (lưới Ảnh / Video, File, Link ở sidebar phải) → lọc trên máy chủ.
                let types = q("types");
                if !types.is_empty() {
                    let filter = if types.contains("file") || types.contains("doc") {
                        "inputMessagesFilterDocument"
                    } else if types.contains("link") || types.contains("url") {
                        "inputMessagesFilterUrl"
                    } else if !types.contains("video") {
                        "inputMessagesFilterPhotos"
                    } else if !types.contains("photo") {
                        "inputMessagesFilterVideo"
                    } else {
                        "inputMessagesFilterPhotoVideo"
                    };
                    return reply(self.search_filter(&conv, filter, q("limit").parse().unwrap_or(30), before));
                }
                let limit = q("limit").parse().unwrap_or(50);
                let id = |k: &str| q(k).parse::<i64>().ok().filter(|id| *id > 0);
                if !q("aroundId").is_empty() || !q("afterId").is_empty() {
                    return match (id("aroundId"), id("afterId")) {
                        (Some(id), _) => reply(self.history_around(&conv, id, limit)),
                        (_, Some(id)) => reply(self.history_after(&conv, id, limit)),
                        _ => respond(&stream, "400 Bad Request", &json!({ "error": "Id tin nhắn không hợp lệ." })),
                    };
                }
                reply(self.history(&conv, limit, before))
            }
            ("GET", ["session", _, "read-state"]) => reply(self.read_state(&q("threadId"))),
            ("GET", ["session", _, "readers"]) => reply(self.readers(&q("threadId"), q("msgId").parse().unwrap_or(0))),
            ("GET", ["session", _, "pinned-messages"]) => reply(self.pinned_messages(&q("threadId"))),
            ("POST", ["session", _, "send"]) => {
                let (conv, text) = (s(b, "threadId"), s(b, "message"));
                let reply_to = i64v(&b["quote"]["msgId"]).max(i64v(&b["quote"]["globalMsgId"]));
                if let Some(items) = b["attachments"].as_array().filter(|a| !a.is_empty()) {
                    return reply(self.send_attachments(conv, text.trim(), items, s(b, "uploadId"), reply_to));
                }
                if text.trim().is_empty() {
                    return respond(&stream, "400 Bad Request", &json!({ "error": "Tin nhắn rỗng." }));
                }
                reply(self.send_text(conv, text, reply_to, &b["mentions"]))
            }
            // Bảng chọn sticker / ảnh động.
            ("POST", ["session", _, "media"]) if s(b, "kind").starts_with("sticker") => match s(b, "kind") {
                "stickerCategories" => reply(self.sticker_packs()),
                "stickerCategory" => match parse_set(s(b, "id")) {
                    Some((id, hash)) => reply(self.sticker_set(id, hash).map(|list| json!({ "data": list }))),
                    None => reply(Err(err(400, "bộ sticker không hợp lệ"))),
                },
                "stickerRecent" => reply(self.recent_stickers()),
                _ => reply(self.search_stickers(s(b, "keyword").trim())),
            },
            ("POST", ["session", _, "send-sticker"]) => reply(self.send_sticker(s(b, "threadId"), i64v(&b["stickerId"]), s(b, "cateId"))),
            ("POST", ["session", _, "media"]) if s(b, "kind").starts_with("gif") => match s(b, "kind") {
                "gifCategories" => respond(&stream, "200 OK", &gif_topics()),
                _ => reply(self.gifs(s(b, "keyword").trim())),
            },
            ("POST", ["session", _, "send-gif"]) => reply(self.send_gif(s(b, "threadId"), i64v(&b["contentId"]))),
            // Chuyển tiếp nguyên các tin gốc tới nhiều hội thoại.
            ("POST", ["session", _, "forward-message"]) => {
                let ids: Vec<i64> = b["messages"].as_array().into_iter().flatten().map(|m| i64v(&m["msgId"])).collect();
                let (mut sent, mut errors) = (0, Vec::new());
                for conv in b["threadIds"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    match self.forward_messages(s(b, "fromThreadId"), &ids, conv) {
                        Ok(_) => sent += 1,
                        Err(e) => errors.push(format!("{}: {}", self.conv_name(conv), e.message)),
                    }
                }
                reply(if sent == 0 { Err(err(400, errors.join("; "))) } else { Ok(json!({ "ok": true, "errors": errors })) })
            }
            ("POST", ["session", _, "read"]) => reply(self.read(s(b, "threadId"))),
            ("POST", ["session", _, "send-reaction"]) => {
                let remove = b["remove"].as_bool().unwrap_or(false);
                reply(self.send_reaction(s(b, "threadId"), i64v(&b["msgId"]), (!remove).then_some(s(b, "icon"))))
            }
            ("POST", ["session", _, "edit-message"]) => {
                reply(self.edit_message(s(b, "threadId"), i64v(&b["msgId"]), s(b, "message"), &b["mentions"]))
            }
            ("POST", ["session", _, "undo-message"]) => reply(self.delete_message(s(b, "threadId"), i64v(&b["msgId"]))),
            ("POST", ["session", _, "pin-message"]) => {
                reply(self.pin_message(s(b, "threadId"), i64v(&b["msgId"]), b["pin"].as_bool().unwrap_or(true), b["onlyMe"].as_bool().unwrap_or(false)))
            }
            ("POST", ["session", _, "pin-conversation"]) => reply(self.toggle_pin(s(b, "threadId"), b["pin"].as_bool().unwrap_or(true))),
            ("POST", ["session", _, "mute"]) => reply(self.set_mute(s(b, "threadId"), b["mute"].as_bool().unwrap_or(true), i64v(&b["duration"]))),
            ("POST", ["session", _, "unread-mark"]) => {
                let peer = self.input_peer(s(b, "threadId")).ok_or_else(unknown_conv);
                let res = peer.and_then(|p| self.call(json!({ "_": "messages.markDialogUnread", "unread": true, "peer": { "_": "inputDialogPeer", "peer": p } })));
                self.cache.lock().unwrap().unread_dirty.insert(s(b, "threadId").to_string());
                reply(res.map(|_| json!({ "ok": true })))
            }
            ("POST", ["session", _, "typing"]) => {
                // Báo "đang gõ": cố gắng, lỗi cũng không sao.
                if let Some(peer) = self.input_peer(s(b, "threadId")) {
                    let _ = self.client().and_then(|c| c.invoke(&json!({ "_": "messages.setTyping", "peer": peer, "action": { "_": "sendMessageTypingAction" } })));
                }
                respond(&stream, "200 OK", &json!({ "ok": true }))
            }
            ("GET", ["session", _, "search-messages"]) => reply(self.search_text(&q("q"), &q("threadId"), q("limit").parse().unwrap_or(40))),
            ("GET", ["session", _, "contacts"]) => reply(self.contacts()),
            ("GET", ["session", _, "info"]) => respond(&stream, "200 OK", &json!({ "data": { "profile": self.profile(self.my_id()) } })),
            ("GET", ["session", _, "me"]) => {
                let id = self.my_id().to_string();
                respond(&stream, "200 OK", &json!({ "ids": [id], "userId": id, "displayName": self.user_name(self.my_id()) }))
            }
            ("GET", ["session", _, "folders"]) => reply(self.folders()),
            ("POST", ["session", _, "folder-member"]) => reply(self.set_folder_member(b)),
            ("POST" | "PUT" | "DELETE", ["session", _, "reminder"]) => {
                let (status, body) = self.reminder_action(&req.method, b);
                respond(&stream, status, &body)
            }
            ("GET", ["session", _, "reminders", "inbox"]) => respond(&stream, "200 OK", &self.reminders("")),
            ("GET", ["session", _, "reminders"]) => respond(&stream, "200 OK", &self.reminders(&q("threadId"))),
            ("GET", ["session", _, "pinned-conversations"]) => {
                let pinned = self.cache.lock().unwrap().pinned.clone();
                respond(&stream, "200 OK", &json!({ "pinned": pinned }))
            }
            ("GET", ["session", _, "groups", gid]) => reply(self.group_full(gid).map(|(info, _)| info)),
            ("GET", ["session", _, "group", gid, "members"]) => reply(self.group_full(gid).map(|(info, members)| {
                // Nhóm đông chỉ lấy được một phần → kèm tổng số để GUI biết danh sách có đủ không.
                json!({ "members": members, "totalMember": info["totalMember"] })
            })),
            ("GET", ["session", _, "group", gid, "invite-link"]) => reply(self.invite_link(gid).map(|link| json!({ "link": link }))),
            ("POST", ["session", _, "group-member", "add"]) => {
                let ids: Vec<i64> = b["memberIds"].as_array().into_iter().flatten().map(i64v).collect();
                reply(self.add_members(s(b, "groupId"), &ids))
            }
            ("POST", ["session", _, "group", "create"]) => {
                let ids: Vec<i64> = b["members"].as_array().into_iter().flatten().map(i64v).filter(|id| *id != 0).collect();
                reply(self.create_group(s(b, "name"), &ids))
            }
            ("POST", ["session", _, "group", "leave"]) => reply(self.leave_group(s(b, "groupId"))),
            ("POST", ["session", _, "group", "name"]) => reply(self.rename_group(s(b, "groupId"), s(b, "name"))),
            // Hồ sơ nhiều người (hộp thoại "Thành viên"): lấy từ bộ nhớ đệm users.
            ("POST", ["session", _, "group-members"]) => {
                let members: Vec<Value> = b["memberIds"].as_array().into_iter().flatten().map(|id| self.profile(i64v(id))).collect();
                respond(&stream, "200 OK", &json!({ "members": members }))
            }
            ("POST", ["session", _, "user-info"]) => respond(&stream, "200 OK", &self.profile(i64v(&b["userId"]))),
            // Telegram không có "kết bạn": người trong danh bạ coi như bạn.
            ("GET", ["session", _, "friend-request", uid]) => {
                let id: i64 = uid.parse().unwrap_or(0);
                let contact = self.cache.lock().unwrap().users.get(&id).is_some_and(in_contacts);
                respond(&stream, "200 OK", &json!({ "data": { "is_friend": i32::from(contact), "is_requesting": 0, "is_requested": 0 } }))
            }
            ("GET", ["session", _, "mutual-groups", uid]) => reply(self.common_chats(uid.parse().unwrap_or(0))),
            // QR hồ sơ: mã hoá link t.me/<username>. Chưa đặt username → không có QR.
            ("GET", ["session", _, "user-qr", uid]) => {
                let p = self.profile(uid.parse().unwrap_or(0));
                let username = p["username"].as_str().unwrap_or("");
                let link = if username.is_empty() { String::new() } else { format!("https://t.me/{username}") };
                respond(&stream, "200 OK", &json!({ "data": { "qr": "", "link": link } }))
            }
            (_, ["session", _, "backfill"]) | (_, ["session", _, "read-all"]) => respond(&stream, "200 OK", &json!({ "ok": true })),
            ("GET", _) => respond(&stream, "200 OK", &json!({})),
            _ => respond(&stream, "501 Not Implemented", &json!({ "error": "Tính năng này Zacord chưa nối với Telegram." })),
        }
    }
}

// ---- trả tệp qua HTTP ----

/// Tài khoản gửi thông báo của Telegram (mã đăng nhập…).
const SERVICE_USER: i64 = 777000;

fn in_contacts(u: &Value) -> bool {
    u["contact"] == true || u["mutual_contact"] == true
}

/// Lỗi "ai đã đọc" của Telegram → câu giải thích (None = lỗi khác).
fn read_note(error: &str) -> Option<&'static str> {
    Some(match error {
        "CHAT_TOO_BIG" => "Nhóm quá đông — Telegram không cho biết ai đã đọc.",
        "MSG_TOO_OLD" | "MESSAGE_TOO_OLD" => "Tin đã quá cũ — Telegram chỉ giữ danh sách người đọc trong vài ngày.",
        "MESSAGE_NOT_READ_YET" => "Chưa ai đọc tin này.",
        "USER_PRIVACY_RESTRICTED" => "Người này ẩn thời điểm đọc tin.",
        "YOUR_PRIVACY_RESTRICTED" => "Bạn đang ẩn thời điểm đọc tin của mình nên Telegram cũng không cho xem của người khác.",
        _ => return None,
    })
}

/// Chủ đề gợi ý ở trang chủ bảng chọn ảnh động (Telegram không có danh sách này): tên hiển thị → từ khoá tìm.
fn gif_topics() -> Value {
    let topics = [
        ("Haha", "haha"),
        ("Yêu thích", "love"),
        ("Vỗ tay", "applause"),
        ("Đồng ý", "thumbs up"),
        ("Cảm ơn", "thank you"),
        ("Xin chào", "hello"),
        ("Chúc mừng", "congratulations"),
        ("Buồn", "sad"),
        ("Bất ngờ", "surprised"),
        ("Tạm biệt", "bye"),
        ("Mèo", "cat"),
    ];
    let list: Vec<Value> = topics.iter().map(|(name, keyword)| json!({ "name": name, "enName": keyword, "icon": "" })).collect();
    json!({ "data": { "data_list": list } })
}

fn http_error(mut stream: &TcpStream, status: &str) {
    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

fn store(path: &std::path::Path, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(media_dir());
    let tmp = path.with_extension("part");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Khoảng byte cần trả trong `total` byte: (đầu, cuối gồm cả, có phải trả một phần).
fn span(total: u64, range: Option<(u64, Option<u64>)>) -> Option<(u64, u64, bool)> {
    if total == 0 {
        return None;
    }
    match range {
        None => Some((0, total - 1, false)),
        Some((start, end)) => {
            let end = end.unwrap_or(total - 1).min(total - 1);
            (start <= end).then_some((start, end, true))
        }
    }
}

fn media_head(mime: &str, total: u64, start: u64, end: u64, partial: bool) -> String {
    format!(
        "HTTP/1.1 {}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nCache-Control: private, max-age=86400\r\n{}Connection: close\r\n\r\n",
        if partial { "206 Partial Content" } else { "200 OK" },
        end - start + 1,
        if partial { format!("Content-Range: bytes {start}-{end}/{total}\r\n") } else { String::new() },
    )
}

fn serve_bytes(mut stream: &TcpStream, bytes: &[u8], mime: &str, range: Option<(u64, Option<u64>)>) {
    let Some((start, end, partial)) = span(bytes.len() as u64, range) else { return http_error(stream, "416 Range Not Satisfiable") };
    let _ = stream.write_all(media_head(mime, bytes.len() as u64, start, end, partial).as_bytes());
    let _ = stream.write_all(&bytes[start as usize..=end as usize]);
}

fn serve_file(mut stream: &TcpStream, path: &std::path::Path, mime: &str, range: Option<(u64, Option<u64>)>) {
    let Ok(mut f) = std::fs::File::open(path) else { return http_error(stream, "404 Not Found") };
    let total = f.metadata().map(|m| m.len()).unwrap_or(0);
    let Some((start, end, partial)) = span(total, range) else { return http_error(stream, "416 Range Not Satisfiable") };
    if f.seek(SeekFrom::Start(start)).is_err() || stream.write_all(media_head(mime, total, start, end, partial).as_bytes()).is_err() {
        return;
    }
    let _ = std::io::copy(&mut f.take(end - start + 1), &mut stream);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(rx: &std::sync::mpsc::Receiver<String>, event: &str) -> Vec<Value> {
        rx.try_iter()
            .filter(|f: &String| f.starts_with(&format!("event: {event}\n")))
            .map(|f| serde_json::from_str(f.split("data: ").nth(1).unwrap().trim()).unwrap())
            .collect()
    }

    /// Tin trả lời vừa gửi (máy chủ xác nhận bằng gói rút gọn) vẫn có khối trích dẫn.
    #[test]
    fn sent_reply_keeps_quote() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        t.emit_message(&msg(20, json!({ "_": "peerUser", "user_id": "7" }), 7, "câu hỏi"));
        let ack = |id: i64| json!({ "_": "updateShortSentMessage", "out": true, "id": id, "pts": 0, "pts_count": 0, "date": 100 });
        t.emit_sent("7", "trả lời", &ack(21), 20);
        t.emit_sent("7", "tin thường", &ack(22), 0);
        let sent = frames(&rx, "message");
        assert_eq!((sent[1]["quote"]["globalMsgId"].as_str(), sent[1]["quote"]["msg"].as_str()), (Some("20"), Some("câu hỏi")));
        assert!(sent[2].get("quote").is_none());
    }

    /// Tin vừa sửa → GUI nhận nguyên nội dung mới.
    #[test]
    fn edits_reach_gui() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        let mut m = msg(21, json!({ "_": "peerUser", "user_id": "7" }), 7, "bản mới");
        m["edit_date"] = json!(1_800_000_000);
        t.on_single_update(&json!({ "_": "updateEditMessage", "message": m, "pts": 0, "pts_count": 0 }), true);
        let e = frames(&rx, "edited").remove(0);
        assert_eq!((e["msgId"].as_str(), e["content"].as_str(), e["edited"].as_bool()), (Some("21"), Some("bản mới"), Some(true)));
        let q = json!({ "_": "messages.editMessage", "peer": { "_": "inputPeerSelf" }, "id": 5, "message": "abc" });
        assert_eq!(tl::encode(&q).unwrap().len(), 4 + 4 + 4 + 4 + 4);
    }

    /// Lệnh chuyển tiếp ghi được theo đúng schema: mỗi tin một random_id.
    #[test]
    fn forward_query_encodes() {
        let q = forward_query(json!({ "_": "inputPeerSelf" }), &[5, 8], json!({ "_": "inputPeerChat", "chat_id": 3 }));
        assert_eq!((q["id"].clone(), q["random_id"].as_array().unwrap().len()), (json!([5, 8]), 2));
        // ctor + flags + inputPeerSelf + Vector<int>(2) + Vector<long>(2) + inputPeerChat
        assert_eq!(tl::encode(&q).unwrap().len(), 4 + 4 + 4 + (8 + 2 * 4) + (8 + 2 * 8) + (4 + 8));
    }

    fn listen(t: &Telegram) -> std::sync::mpsc::Receiver<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        t.subscribers.lock().unwrap().push(tx);
        rx
    }

    fn msg(id: i64, peer: Value, from: i64, text: &str) -> Value {
        json!({ "_": "message", "id": id, "date": 1700000000 + id, "message": text, "peer_id": peer, "from_id": { "_": "peerUser", "user_id": from.to_string() } })
    }

    #[test]
    fn qr_token_is_unpadded_base64url() {
        assert_eq!(b64url(b"a"), "YQ");
        assert_eq!(b64url(b"ab"), "YWI");
        assert_eq!(b64url(b"abc"), "YWJj");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn finds_newest_zacord_backup() {
        let doc = |id: i64, name: &str| json!({ "_": "message", "id": id, "media": { "_": "messageMediaDocument", "document": {
            "_": "document", "id": id, "mime_type": "application/x-7z-compressed", "attributes": [{ "_": "documentAttributeFilename", "file_name": name }] } } });
        let page = [
            doc(9, "anh-cuoi.7z"),
            json!({ "_": "message", "id": 8, "message": "zacord-sao-luu-x.7z" }),
            doc(5, "zacord-sao-luu-20261230-172000.7z"),
            doc(7, "zacord-sao-luu-20261231-080000.7z"),
        ];
        assert_eq!(newest_backup(&page).unwrap()["id"], 7);
        assert!(newest_backup(&page[..2]).is_none());
        // Tên được dùng làm tên tệp trên máy → không nhận đường dẫn.
        assert!(!is_backup_name("zacord-sao-luu-../../x.7z") && !is_backup_name("zacord-sao-luu-1.7z.exe"));
    }

    #[test]
    fn backup_requests_encode() {
        let input = json!({ "_": "inputFileBig", "id": "5", "parts": 40, "name": "a.7z" });
        for q in [
            json!({ "_": "messages.search", "peer": { "_": "inputPeerSelf" }, "q": "", "filter": { "_": "inputMessagesFilterDocument" },
                "min_date": 0, "max_date": 0, "offset_id": 0, "add_offset": 0, "limit": 100, "max_id": 0, "min_id": 0, "hash": 0 }),
            json!({ "_": "messages.sendMedia", "peer": { "_": "inputPeerSelf" }, "message": "x", "random_id": random_id(), "media": {
                "_": "inputMediaUploadedDocument", "file": input, "mime_type": "application/x-7z-compressed", "force_file": true,
                "attributes": [{ "_": "documentAttributeFilename", "file_name": "a.7z" }] } }),
        ] {
            tl::encode(&q).unwrap();
        }
    }

    #[test]
    fn message_json_resolves_names_peers_and_quotes() {
        let t = Telegram::for_test();
        t.ingest_users(&[json!({ "_": "user", "id": "7", "access_hash": "99", "first_name": "Trần", "last_name": "An", "username": "An_Tran",
            "photo": { "_": "userProfilePhoto", "photo_id": "555", "dc_id": 5 } })]);
        t.ingest_chats(&[json!({ "_": "channel", "id": "9", "access_hash": "12", "title": "Tin tức", "broadcast": true })]);
        // Chat riêng: tin đến không có from_id → người gửi là bên kia.
        let j = t.message_json(&json!({ "_": "message", "id": 3, "date": 10, "message": "chào @an_tran", "peer_id": { "_": "peerUser", "user_id": "7" },
            "entities": [{ "_": "messageEntityMention", "offset": 5, "length": 8 }] })).unwrap();
        assert_eq!((j["convId"].as_str(), j["fromId"].as_str(), j["name"].as_str(), j["threadType"].as_i64()), (Some("7"), Some("7"), Some("Trần An"), Some(0)));
        assert_eq!(j["avatar"], "http://127.0.0.1:1/media/avatar/7/555.jpg");
        assert_eq!(j["mentions"][0]["uid"], "7");
        assert_eq!(j["ts"], 10_000);
        // Tin mình gửi trả lời tin trên → khối trích dẫn có nội dung + tên người được trả lời.
        let j = t.message_json(&json!({ "_": "message", "out": true, "id": 4, "date": 11, "message": "ừ", "peer_id": { "_": "peerUser", "user_id": "7" },
            "reply_to": { "_": "messageReplyHeader", "reply_to_msg_id": 3 } })).unwrap();
        assert_eq!((j["fromId"].as_str(), j["quote"]["msg"].as_str(), j["quote"]["fromD"].as_str()), (Some("1"), Some("chào @an_tran"), Some("Trần An")));
        // Tin của kênh phát tin: người gửi là chính kênh.
        let j = t.message_json(&json!({ "_": "message", "id": 8, "date": 12, "message": "bản tin", "peer_id": { "_": "peerChannel", "channel_id": "9" } })).unwrap();
        assert_eq!((j["convId"].as_str(), j["fromId"].as_str(), j["name"].as_str(), j["threadType"].as_i64()), (Some("-1009"), Some("-1009"), Some("Tin tức"), Some(1)));
        // Bản "min" không được ghi đè access_hash đầy đủ.
        t.ingest_users(&[json!({ "_": "user", "id": "7", "min": true, "access_hash": "1", "first_name": "Trần" })]);
        assert_eq!(t.input_peer("7").unwrap()["access_hash"], "99");
        assert_eq!(t.input_peer("1").unwrap()["_"], "inputPeerSelf");
        assert!(t.input_peer("-1008").is_none());
    }

    /// Dòng update: pts đúng kế tiếp → phát; lặp → bỏ; hụt → hẹn lấy phần chênh, không phát.
    #[test]
    fn pinned_message_updates_reach_gui() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        t.on_single_update(&json!({ "_": "updatePinnedMessages", "pinned": true, "peer": { "_": "peerUser", "user_id": 9 }, "messages": [4], "pts": 1, "pts_count": 1 }), false);
        t.on_single_update(&json!({ "_": "updatePinnedChannelMessages", "channel_id": 7, "messages": [4], "pts": 1, "pts_count": 1 }), false);
        assert_eq!(frames(&rx, "pinned_messages"), vec![json!({ "convId": "9" }), json!({ "convId": "-1007" })]);
    }

    #[test]
    fn read_receipts_reach_gui() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        t.on_single_update(&json!({ "_": "updateReadHistoryOutbox", "peer": { "_": "peerUser", "user_id": 9 }, "max_id": 40, "pts": 1, "pts_count": 1 }), false);
        t.on_single_update(&json!({ "_": "updateReadChannelOutbox", "channel_id": 7, "max_id": 12 }), true);
        t.on_single_update(&json!({ "_": "updateReadHistoryOutbox", "peer": { "_": "peerUser", "user_id": 9 }, "max_id": 30, "pts": 1, "pts_count": 1 }), false);
        assert_eq!(frames(&rx, "seen").len(), 3);
        assert_eq!(t.read_state("9").unwrap(), json!({ "supported": true, "maxId": 40 }));
        assert_eq!(t.read_state("-1007").unwrap()["maxId"], 12);
        let peer = json!({ "_": "inputPeerSelf" });
        for m in ["messages.getMessageReadParticipants", "messages.getOutboxReadDate"] {
            assert!(tl::encode(&json!({ "_": m, "peer": peer, "msg_id": 5 })).is_ok());
        }
        assert!(read_note("CHAT_TOO_BIG").is_some() && read_note("PEER_ID_INVALID").is_none());
    }

    #[test]
    fn stickers_use_telegram_sets() {
        let set = json!({ "_": "inputStickerSetID", "id": "9", "access_hash": "-3" });
        for q in [
            json!({ "_": "messages.getAllStickers", "hash": "0" }),
            json!({ "_": "messages.getFeaturedStickers", "hash": "0" }),
            json!({ "_": "messages.getStickerSet", "stickerset": set, "hash": 0 }),
            json!({ "_": "messages.getRecentStickers", "hash": "0" }),
            json!({ "_": "messages.getFavedStickers", "hash": "0" }),
            json!({ "_": "messages.getStickers", "emoticon": "😀", "hash": "0" }),
            json!({ "_": "messages.searchStickers", "q": "mèo", "emoticon": "", "lang_code": ["vi", "en"], "offset": 0, "limit": 40, "hash": "0" }),
        ] {
            assert!(tl::encode(&q).is_ok(), "{q}");
        }
        assert_eq!(parse_set("9:-3"), Some((9, -3)));
        assert_eq!((parse_set("0:0"), parse_set("10398")), (None, None));

        let t = Telegram::for_test();
        let doc = |id: &str, mime: &str, thumbs: Value| json!({ "_": "document", "id": id, "access_hash": "5", "file_reference": "ab", "mime_type": mime, "size": "10", "dc_id": 2,
            "thumbs": thumbs, "attributes": [{ "_": "documentAttributeSticker", "alt": "😀", "stickerset": set }] });
        let m = json!([{ "_": "photoSize", "type": "m", "w": 128, "h": 128, "size": 1 }]);
        // Kiểu lạ không có ảnh nào hiện được → bỏ.
        let docs = [doc("1", "image/webp", json!([])), doc("2", "application/x-tgsticker", m), doc("3", "application/x-la", json!([]))];
        let list = t.sticker_list(docs.iter());
        assert_eq!(list.iter().map(|s| s["id"].as_str().unwrap()).collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(list[1]["cateId"], "9:-3");
        assert!(list[1]["stickerUrl"].as_str().unwrap().ends_with("/media/doc/2/thumb/m.jpg"));
        assert!(list[1]["animUrl"].as_str().unwrap().ends_with(".tgs") && list[0]["animUrl"] == "");
        assert_eq!(t.cache.lock().unwrap().files["d2"].set, (9, -3));
        assert_eq!(unique_by_id([list.clone(), list].concat(), 40).len(), 2);
    }

    #[test]
    fn gif_requests_fit_schema() {
        let user = json!({ "_": "inputUser", "user_id": 5, "access_hash": "7" });
        let doc = json!({ "_": "inputDocument", "id": "77", "access_hash": "5", "file_reference": "ab" });
        for q in [
            json!({ "_": "contacts.resolveUsername", "username": "gif" }),
            json!({ "_": "messages.getInlineBotResults", "bot": user, "peer": { "_": "inputPeerSelf" }, "query": "", "offset": "" }),
            json!({ "_": "messages.getSavedGifs", "hash": "0" }),
            json!({ "_": "messages.sendMedia", "peer": { "_": "inputPeerSelf" }, "media": { "_": "inputMediaDocument", "id": doc }, "message": "", "random_id": random_id() }),
        ] {
            assert!(tl::encode(&q).is_ok(), "{q}");
        }
        // Ảnh động không còn trong sổ → báo tìm lại, không gửi bừa.
        let t = Telegram::for_test();
        t.ingest_users(&[json!({ "_": "user", "id": 9, "access_hash": "1", "first_name": "A" })]);
        assert_eq!(t.send_gif("9", 77).unwrap_err().code, 410);
    }

    #[test]
    fn pts_sequence_and_dedupe() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        t.ingest_users(&[json!({ "_": "user", "id": "7", "access_hash": "1", "first_name": "An" })]);
        t.upd.lock().unwrap().pts = 100;
        let peer = json!({ "_": "peerUser", "user_id": "7" });
        let upd = |id: i64, pts: i64| json!({ "_": "updateNewMessage", "message": msg(id, peer.clone(), 7, "hi"), "pts": pts, "pts_count": 1 });
        t.on_update(&json!({ "_": "updateShort", "update": upd(5, 101), "date": 1 }), true);
        assert_eq!(frames(&rx, "message").len(), 1);
        t.on_update(&json!({ "_": "updateShort", "update": upd(5, 101), "date": 1 }), true); // máy chủ đẩy lặp
        assert!(frames(&rx, "message").is_empty());
        t.on_update(&json!({ "_": "updateShort", "update": upd(7, 103), "date": 1 }), true); // hụt pts 102
        assert!(frames(&rx, "message").is_empty());
        assert!(t.need_diff.load(Ordering::SeqCst));
        assert_eq!(t.upd.lock().unwrap().pts, 101);
        // Phần chênh trả cả hai tin; tin 5 đã phát rồi nên chỉ 6 và 7 tới GUI.
        for id in [5, 6, 7] {
            t.emit_message(&msg(id, peer.clone(), 7, "hi"));
        }
        let got: Vec<String> = frames(&rx, "message").iter().map(|m| m["msgId"].as_str().unwrap().to_string()).collect();
        assert_eq!(got, ["6", "7"]);
        // Channel đếm pts riêng.
        t.ingest_chats(&[json!({ "_": "channel", "id": "9", "access_hash": "1", "title": "K", "megagroup": true })]);
        let ch = |id: i64, pts: i64| json!({ "_": "updateNewChannelMessage", "message": msg(id, json!({ "_": "peerChannel", "channel_id": "9" }), 7, "x"), "pts": pts, "pts_count": 1 });
        t.on_single_update(&ch(1, 50), true);
        t.on_single_update(&ch(2, 51), true);
        t.on_single_update(&ch(4, 53), true);
        assert_eq!(frames(&rx, "message").len(), 2);
        assert!(t.need_channel_diff.lock().unwrap().contains(&9));
    }

    #[test]
    fn unread_follows_server_and_realtime() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        let last = |rx: &std::sync::mpsc::Receiver<String>| frames(rx, "unread").last().map(|v| v["items"][0].clone());
        let dialogs = json!([
            { "_": "dialog", "peer": { "_": "peerChat", "chat_id": "7" }, "unread_count": 2, "read_inbox_max_id": 10, "top_message": 12 },
            { "_": "dialog", "peer": { "_": "peerUser", "user_id": "3" }, "unread_count": 0, "unread_mark": true, "top_message": 4 },
            { "_": "dialogFolder" },
        ]);
        let changed = note_unread(&mut t.cache.lock().unwrap().unread, &dialogs);
        assert_eq!(changed, vec![("-7".to_string(), 2), ("3".to_string(), 1)]);
        assert!(note_unread(&mut t.cache.lock().unwrap().unread, &dialogs).is_empty());
        let chat = json!({ "_": "peerChat", "chat_id": "7" });
        t.emit_message(&msg(13, chat.clone(), 5, "mới"));
        assert_eq!(last(&rx), Some(json!({ "convId": "-7", "unread": 3 })));
        let mut out = msg(14, chat.clone(), 1, "của mình");
        out["out"] = json!(true);
        t.emit_message(&out);
        assert_eq!(last(&rx), None);
        t.on_single_update(&json!({ "_": "updateReadHistoryInbox", "peer": chat, "max_id": 14, "still_unread_count": 0, "pts": 0, "pts_count": 0 }), true);
        assert_eq!(last(&rx), Some(json!({ "convId": "-7", "unread": 0 })));
        t.on_single_update(&json!({ "_": "updateReadChannelInbox", "channel_id": "5", "max_id": 9, "still_unread_count": 4, "pts": 77 }), true);
        assert_eq!(last(&rx), Some(json!({ "convId": "-1005", "unread": 4 })));
        // Danh sách nhớ tạm mang số cũ → được thay bằng số mới.
        let mut v = json!({ "conversations": [{ "convId": "-7", "unread": 9 }, { "convId": "99", "unread": 2 }] });
        patch_unread(&t.cache.lock().unwrap().unread, &mut v);
        assert_eq!((&v["conversations"][0]["unread"], &v["conversations"][1]["unread"]), (&json!(0), &json!(2)));
    }

    #[test]
    fn deletes_and_reactions_reach_gui() {
        let t = Telegram::for_test();
        let rx = listen(&t);
        t.emit_message(&msg(21, json!({ "_": "peerUser", "user_id": "7" }), 7, "sẽ bị xoá"));
        t.on_single_update(&json!({ "_": "updateDeleteMessages", "messages": [21, 22], "pts": 0, "pts_count": 0 }), true);
        assert_eq!(frames(&rx, "undo"), vec![json!({ "convId": "7", "msgId": "21", "cliMsgId": "21" })]);
        t.on_single_update(&json!({ "_": "updateMessageReactions", "peer": { "_": "peerUser", "user_id": "7" }, "msg_id": 5, "reactions": {
            "_": "messageReactions", "results": [
                { "_": "reactionCount", "reaction": { "_": "reactionEmoji", "emoticon": "👍" }, "count": 2, "chosen_order": 0 },
                { "_": "reactionCount", "reaction": { "_": "reactionEmoji", "emoticon": "🔥" }, "count": 1 },
            ],
            "recent_reactions": [{ "_": "messagePeerReaction", "peer_id": { "_": "peerUser", "user_id": "7" }, "reaction": { "_": "reactionEmoji", "emoticon": "👍" } }],
        } }), true);
        let r = frames(&rx, "reaction").remove(0);
        assert_eq!(r["reactions"][0], json!({ "icon": "/-strong", "count": 2, "mine": true, "users": ["1", "7"], "names": ["Bạn", "Người dùng 7"] }));
        assert_eq!((r["reactions"][1]["icon"].as_str(), r["reactions"][1]["mine"].as_bool()), (Some("🔥"), Some(false)));
    }

    /// Lịch hẹn lưu trên máy: tạo → liệt kê theo hội thoại → sửa → xoá. (Test duy nhất đụng tệp cấu hình: trỏ
    /// XDG_CONFIG_HOME sang thư mục tạm.)
    #[test]
    fn reminders_are_kept_locally() {
        let dir = std::env::temp_dir().join(format!("telecord-reminder-test-{}", std::process::id()));
        // SAFETY: không test nào khác đọc biến này.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &dir) };
        let t = Telegram::for_test();
        t.ingest_users(&[json!({ "_": "user", "id": "7", "access_hash": "1", "first_name": "Tuấn" })]);
        let make = |conv: &str, title: &str| t.reminder_action("POST", &json!({ "threadId": conv, "title": title, "startTime": 1_800_000_000_000i64, "repeat": 2 }));
        assert_eq!(make("7", "").0, "400 Bad Request");
        assert_eq!(make("abc", "x").0, "404 Not Found");
        let (status, a) = make("7", " Gọi lại khách ");
        assert_eq!(status, "200 OK");
        assert_eq!(a["data"]["threadName"], "Tuấn");
        let (_, b) = make("-1009", "Họp nhóm");
        let (id_a, id_b) = (a["data"]["reminderId"].as_str().unwrap().to_string(), b["data"]["reminderId"].as_str().unwrap().to_string());
        assert_ne!(id_a, id_b);
        let mine = t.reminders("7");
        assert_eq!(mine["reminders"].as_array().unwrap().len(), 1);
        let r = &mine["reminders"][0];
        assert_eq!((r["title"].as_str(), r["threadName"].as_str(), r["type"].as_str(), r["repeat"].as_i64()), (Some("Gọi lại khách"), Some("Tuấn"), Some("user"), Some(2)));
        assert_eq!(t.reminders("")["reminders"].as_array().unwrap().len(), 2);
        assert_eq!(t.reminders("")["reminders"][1]["type"], "group");
        assert_eq!(t.reminder_action("PUT", &json!({ "topicId": id_a, "title": "Gọi lại lúc khác", "startTime": 5, "repeat": 0 })).0, "200 OK");
        assert_eq!(t.reminders("7")["reminders"][0]["title"], "Gọi lại lúc khác");
        assert_eq!(t.reminder_action("DELETE", &json!({ "reminderId": id_b })).0, "200 OK");
        assert_eq!(t.reminder_action("DELETE", &json!({ "reminderId": id_b })).0, "404 Not Found");
        assert_eq!(t.reminders("")["reminders"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mute_changes_reach_gui() {
        assert_eq!(muted_until(&json!({})), 0);
        assert_eq!(muted_until(&json!({ "mute_until": 5 })), 0);
        assert_eq!(muted_until(&json!({ "mute_until": i32::MAX })), -1);
        let soon = now_ms() / 1000 + 3600;
        assert_eq!(muted_until(&json!({ "mute_until": soon })), soon * 1000);
        let t = Telegram::for_test();
        let rx = listen(&t);
        let peer = json!({ "_": "notifyPeer", "peer": { "_": "peerUser", "user_id": "7" } });
        t.on_single_update(&json!({ "_": "updateNotifySettings", "peer": peer, "notify_settings": {} }), true);
        assert_eq!(frames(&rx, "mute"), vec![json!({ "convId": "7", "mutedUntil": 0 })]);
    }

    /// Lượt đăng nhập cũ thức dậy sau khi có lượt mới: không được đụng kênh nhận mật khẩu của lượt mới.
    #[test]
    fn stale_login_turn_is_detected() {
        let t = Telegram::for_test();
        let old = t.login_turn.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(!t.stale_login(old));
        let new = t.login_turn.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(t.stale_login(old) && !t.stale_login(new));
    }

    #[test]
    fn byte_ranges() {
        assert_eq!(span(100, None), Some((0, 99, false)));
        assert_eq!(span(100, Some((10, None))), Some((10, 99, true)));
        assert_eq!(span(100, Some((10, Some(500)))), Some((10, 99, true)));
        assert_eq!(span(100, Some((100, None))), None);
        assert_eq!(span(0, None), None);
    }
}
