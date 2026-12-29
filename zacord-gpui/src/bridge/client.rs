// SPDX-License-Identifier: GPL-3.0-or-later
//
// zca-bridge — ZcaClient: client REST + SSE tới zca-server (Rust).
//
// Lớp backend-client của Zacord: gom mọi thao tác gửi/nhận tin, thông tin user & room về một nơi,
// mỗi method khớp một endpoint của zca-server (crates/zca-server/src/routes/session.rs).
//
// Mọi method REST là BLOCKING (ureq) — UI gọi chúng trên background executor qua `ui::api(...)`.
// Các luồng SSE (login QR, sync, realtime) chạy trên thread riêng và đẩy sự kiện qua channel.

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use serde_json::{Value, json};

use super::types::{
    Contact, Conversation, GifInfo, GroupInfo, Message, Reaction, ReadState, Reader, StickerInfo, StickerPack, ThreadType, UserInfo, jarr, jstr,
    num_str,
};

/// Lỗi API: thông điệp + mã HTTP (0 nếu lỗi mạng / lỗi từ SSE).
#[derive(Clone, Debug)]
pub struct ApiError {
    pub message: String,
    pub status: u16,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// Sự kiện của luồng đăng nhập QR (GET /session/register).
#[derive(Clone, Debug)]
pub enum LoginEvent {
    Qr(String),      // data:image/png;base64,...
    Success(String), // sessionId
    Error(String),
    /// Telegram: server chưa có `api_id` / `api_hash` (hoặc bị từ chối — kèm lý do) → hiện ô nhập.
    NeedApi(String),
    /// Telegram: tài khoản bật mật khẩu hai lớp → hiện ô nhập mật khẩu (kèm gợi ý, lỗi của lần nhập trước).
    Password { hint: String, error: String },
}

/// Sự kiện của luồng đồng bộ tin cũ (POST /session/:id/sync-messages).
#[derive(Clone, Debug)]
pub enum SyncEvent {
    Progress(String),
    Done { conversations: i64, messages: i64 },
    Error(String),
}

/// Sự kiện realtime (GET /session/:id/events).
#[derive(Clone, Debug)]
pub enum ServerEvent {
    /// Một tin nhắn mới tới.
    Message(Message),
    /// Nội dung một tin vừa đổi (người gửi sửa tin — Lotus / Telegram).
    Edited(Message),
    /// Một tin bị thu hồi.
    Undo { conv_id: String, cli_msg_id: String, msg_id: String },
    /// Server vừa resolve xong tên/avatar: {profiles:{uid:{name,avatar}}, groups:{gid:{name,avatar}}}.
    Directory(Value),
    /// Cảm xúc của một tin đổi (ai đó bày tỏ / gỡ) — `reactions` là bộ ĐÃ GỘP mới nhất.
    Reaction { conv_id: String, msg_id: String, cli_msg_id: String, reactions: Vec<Reaction> },
    /// Số tin chưa đọc theo máy chủ (Lotus Chat): [(conv_id, số)] — thay hẳn số đang hiện.
    Unread(Vec<(String, i64)>),
    /// Telegram: hội thoại vừa tắt / bật thông báo ở thiết bị khác — (conv_id, mốc hết tắt ms; 0 = bật, -1 = mãi).
    Mute(String, i64),
    /// Ghim/bỏ ghim hội thoại thay đổi ở thiết bị khác.
    PinChanged,
    /// Danh sách TIN ghim trong một hội thoại vừa đổi (ai đó ghim / bỏ ghim) — conv_id.
    PinnedMessagesChanged(String),
    /// Có người vừa đọc tin của tôi trong hội thoại này — conv_id.
    Seen(String),
    /// Kho bảo mật đổi (đặt/đổi/xoá mã, ẩn/bỏ ẩn hội thoại) — có thể từ thiết bị khác (Lotus Chat).
    SecureFolderChanged,
    /// Kết bạn / huỷ kết bạn xảy ra phía Zalo (vd người kia vừa đồng ý) — mọi id (dài/ngắn) của người đó.
    Friendship { ids: Vec<String>, is_friend: bool },
    /// Thư viện trên máy vừa tải xong ảnh / video / file của một tin (đã ghi vào `local_media`).
    MediaSaved { conv_id: String },
    /// Tiến độ tải tệp đính kèm lên Zalo (byte, cộng mọi tệp của một lần gửi có `upload_id`).
    UploadProgress { upload_id: String, sent: u64, total: u64 },
    /// Stream SSE mở/đóng.
    StateChanged(bool),
    /// SSE vừa KẾT NỐI LẠI sau khi rớt (hoặc server phát `resync`) → UI nên reconcile.
    Reconnected,
}

/// Cờ huỷ cho một luồng SSE dài (sync). Huỷ = thread dừng ở block kế tiếp, không phát thêm sự kiện.
#[derive(Clone, Default)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Loại tài khoản (kênh chat) Zacord quản lý: Zalo (qua zca-server), Lotus Chat (qua locord-server) hoặc
/// Telegram (qua telecord-server).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AccountKind {
    #[default]
    Zalo,
    Lotus,
    Telegram,
}

impl AccountKind {
    pub const ALL: [AccountKind; 3] = [AccountKind::Zalo, AccountKind::Lotus, AccountKind::Telegram];

    /// Thứ tự trong [`AccountKind::ALL`] (chỉ số bảng icon, khung…).
    pub fn index(self) -> usize {
        self as usize
    }

    /// Tên dịch vụ hiển thị cho người dùng.
    pub fn service_name(self) -> &'static str {
        match self {
            AccountKind::Zalo => "Zalo",
            AccountKind::Lotus => "Lotus Chat",
            AccountKind::Telegram => "Telegram",
        }
    }

    /// Tên ngắn (nhãn trên rail, nhãn kênh ở các danh sách gộp).
    pub fn short_name(self) -> &'static str {
        match self {
            AccountKind::Zalo => "Zalo",
            AccountKind::Lotus => "Lotus",
            AccountKind::Telegram => "Telegram",
        }
    }

    /// Màu thương hiệu của dịch vụ (nền ô rail khi chọn, vạch khung đang dùng, nhãn kênh).
    pub fn accent(self) -> u32 {
        match self {
            AccountKind::Zalo => 0x0068ff,
            AccountKind::Lotus => 0x8e2a8e,
            AccountKind::Telegram => 0x2aabee,
        }
    }

    /// Mã kênh dạng chữ ("zalo" | "lotus" | "telegram") — ghi trong dữ liệu lưu / truyền giữa các phần của app.
    pub fn slug(self) -> &'static str {
        match self {
            AccountKind::Zalo => "zalo",
            AccountKind::Lotus => "lotus",
            AccountKind::Telegram => "telegram",
        }
    }

    pub fn from_slug(slug: &str) -> Option<AccountKind> {
        AccountKind::ALL.into_iter().find(|k| k.slug() == slug)
    }

    /// Khoá settings riêng của tài khoản: Zalo giữ tên cũ (tương thích cấu hình đã có), kênh khác thêm tiền tố.
    pub fn setting_key(self, key: &str) -> String {
        match self {
            AccountKind::Zalo => key.to_string(),
            other => format!("{}.{key}", other.slug()),
        }
    }

    /// Backend kiểu MTProto (Lotus Chat, Telegram): tin theo định dạng phẳng (`bridge::lotus_content`), lịch sử
    /// và số chưa đọc do máy chủ giữ, lọc ảnh / tệp / link trên máy chủ.
    pub fn is_mtproto(self) -> bool {
        self != AccountKind::Zalo
    }
}

/// Trạng thái kho bảo mật (GET /secure-folder — Lotus Chat).
#[derive(Clone, Debug, Default)]
pub struct VaultStatus {
    pub has_password: bool,
    pub hidden_ids: Vec<String>,
    /// Đang bị khoá do nhập sai nhiều lần tới mốc này (ms, 0 = không).
    pub locked_until: i64,
}

struct Inner {
    kind: AccountKind,
    base_url: String,
    session_id: RwLock<String>,
    /// Token phiên kho bảo mật (Lotus — cấp khi mở khoá, gửi kèm header `X-Vault-Token`). Rỗng = đang khoá.
    vault_token: RwLock<String>,
    agent: ureq::Agent,
    /// Thế hệ của event stream: tăng mỗi lần start/stop → thread cũ tự thoát.
    event_gen: AtomicU64,
}

/// Toàn bộ API mà UI cần. Clone rẻ (Arc) — truyền thoải mái vào closure nền.
#[derive(Clone)]
pub struct ZcaClient {
    inner: Arc<Inner>,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

pub const API_TOKEN_HEADER: &str = "X-Zacord-Token";

/// Mã gọi ba máy chủ nội bộ, sinh từ khoá chính trong kho khoá của hệ điều hành ("" = không mở được kho).
pub fn api_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| zacord_keystore::get().map(|k| k.api_token()).unwrap_or_default())
}

/// Parse một block SSE ("event: x\ndata: {...}") thành (event, json). None nếu không có payload hợp lệ.
fn parse_sse_block(block: &str) -> Option<(String, Value)> {
    let mut event = String::new();
    let mut data = String::new();
    for line in block.split('\n') {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.trim());
        }
    }
    if data.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(&data) {
        Ok(v @ Value::Object(_)) => Some((event, v)),
        _ => None,
    }
}

/// Đọc một response SSE theo từng block (phân tách bằng dòng trống), gọi `on_block` cho mỗi block
/// hợp lệ. `on_block` trả false → dừng đọc. Trả Err nếu kết nối lỗi giữa chừng.
fn read_sse(resp: ureq::Response, mut on_block: impl FnMut(&str, &Value) -> bool) -> std::io::Result<()> {
    let mut reader = BufReader::new(resp.into_reader());
    let mut block = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(()); // server đóng stream
        }
        if line.trim_end_matches(['\r', '\n']).is_empty() {
            if let Some((ev, data)) = parse_sse_block(&block) {
                if !on_block(&ev, &data) {
                    return Ok(());
                }
            }
            block.clear();
        } else {
            block.push_str(&line);
        }
    }
}

fn to_api_error(err: ureq::Error) -> ApiError {
    match err {
        ureq::Error::Status(status, resp) => {
            let fallback = format!("HTTP {status}");
            let message = resp
                .into_json::<Value>()
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or(fallback);
            ApiError { message, status }
        }
        ureq::Error::Transport(t) => ApiError { message: t.to_string(), status: 0 },
    }
}

fn read_json(resp: Result<ureq::Response, ureq::Error>) -> ApiResult<Value> {
    let resp = resp.map_err(to_api_error)?;
    // Body rỗng / không phải JSON → object rỗng (giống QJsonDocument().object()).
    Ok(resp.into_json::<Value>().unwrap_or_else(|_| json!({})))
}

/// Mã hoá một giá trị query string (chỉ giữ ký tự an toàn).
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl ZcaClient {
    /// base_url mặc định http://localhost:29467 (biến `base_url` trong Postman).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_kind(AccountKind::Zalo, base_url)
    }

    /// Client tới backend của một loại tài khoản: Zalo (zca-server) hoặc Lotus Chat (locord-server) —
    /// hai server nói cùng giao thức REST + SSE.
    pub fn with_kind(kind: AccountKind, base_url: impl Into<String>) -> Self {
        // Mọi request tới máy chủ nội bộ mang mã của Zacord (máy chủ từ chối chương trình khác).
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .middleware(|req: ureq::Request, next: ureq::MiddlewareNext| next.handle(req.set(API_TOKEN_HEADER, api_token())))
            .build();
        ZcaClient {
            inner: Arc::new(Inner {
                kind,
                base_url: base_url.into().trim_end_matches('/').to_string(),
                session_id: RwLock::new(String::new()),
                vault_token: RwLock::new(String::new()),
                agent,
                event_gen: AtomicU64::new(0),
            }),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.inner.base_url
    }

    /// Loại tài khoản (Zalo / Lotus Chat) mà client này phục vụ.
    pub fn kind(&self) -> AccountKind {
        self.inner.kind
    }

    /// Chỉ Lotus Chat (kho bảo mật, Convo, nhắc hẹn qua Lota…).
    pub fn is_lotus(&self) -> bool {
        self.inner.kind == AccountKind::Lotus
    }

    pub fn is_zalo(&self) -> bool {
        self.inner.kind == AccountKind::Zalo
    }

    /// Lotus Chat hoặc Telegram — xem [`AccountKind::is_mtproto`].
    pub fn is_mtproto(&self) -> bool {
        self.inner.kind.is_mtproto()
    }

    /// Gắn kênh nguồn cho tin vừa parse → `parse_content` chọn đúng bộ diễn giải (`lotus` = định dạng phẳng
    /// của locord-server / telecord-server).
    pub fn tag(&self, mut m: Message) -> Message {
        m.lotus = self.is_mtproto();
        m.account = self.inner.kind;
        m
    }

    fn tag_conv(&self, mut c: Conversation) -> Conversation {
        c.latest = self.tag(c.latest);
        c
    }

    /// Khoá settings riêng của tài khoản (`sessionId` của Zalo giữ nguyên tên cũ; Lotus → `lotus.sessionId`).
    pub fn setting_key(&self, key: &str) -> String {
        self.inner.kind.setting_key(key)
    }

    /// Session hiện hành — gán sau khi login QR thành công.
    pub fn set_session_id(&self, session_id: impl Into<String>) {
        *self.inner.session_id.write().unwrap() = session_id.into();
    }

    pub fn session_id(&self) -> String {
        self.inner.session_id.read().unwrap().clone()
    }

    /// {base}/session/{sessionId}/{suffix}
    fn endpoint(&self, suffix: &str) -> String {
        format!("{}/session/{}/{}", self.inner.base_url, self.session_id(), suffix)
    }

    // ---- thư viện ảnh / video / file trên máy (không theo phiên) ----------------------------

    fn root_endpoint(&self, suffix: &str) -> String {
        format!("{}/{}", self.inner.base_url, suffix)
    }

    /// GET /media-library — cấu hình + thống kê + tác vụ đang chạy.
    pub fn media_library(&self) -> ApiResult<Value> {
        read_json(self.inner.agent.get(&self.root_endpoint("media-library")).timeout(REQUEST_TIMEOUT).call())
    }

    /// PATCH /media-library {enabled?, dir?, includeFiles?, maxFileMb?}
    pub fn update_media_library(&self, body: Value) -> ApiResult<Value> {
        read_json(
            self.inner.agent.request("PATCH", &self.root_endpoint("media-library")).timeout(REQUEST_TIMEOUT).send_json(body),
        )
    }

    /// POST /media-library/<export|import|retry> {path, password?}
    /// `password` (export / import): mật khẩu bảo vệ lịch sử clipboard đi kèm bản sao lưu.
    pub fn media_library_action(&self, action: &str, path: &str, password: Option<&str>) -> ApiResult<Value> {
        let mut body = json!({ "path": path });
        if let Some(pw) = password {
            body["password"] = json!(pw);
        }
        read_json(
            self.inner
                .agent
                .post(&self.root_endpoint(&format!("media-library/{action}")))
                .timeout(REQUEST_TIMEOUT)
                .send_json(body),
        )
    }

    // ---- lịch sử Clipboard Manager (lưu mã hoá trong DB của server) -------------------------

    /// GET /clipboard → các mục [{text, ts, pinned, external}], mới nhất trước.
    pub fn clipboard_list(&self) -> ApiResult<Vec<Value>> {
        let v = read_json(self.inner.agent.get(&self.root_endpoint("clipboard")).timeout(REQUEST_TIMEOUT).call())?;
        Ok(v["items"].as_array().cloned().unwrap_or_default())
    }

    /// POST /clipboard/<add|pin|remove|clear|purge>
    pub fn clipboard_call(&self, action: &str, body: Value) -> ApiResult<Value> {
        read_json(
            self.inner
                .agent
                .post(&self.root_endpoint(&format!("clipboard/{action}")))
                .timeout(REQUEST_TIMEOUT)
                .send_json(body),
        )
    }

    // ---- helpers HTTP ------------------------------------------------------------

    pub fn get_json(&self, suffix: &str) -> ApiResult<Value> {
        read_json(self.with_vault(self.inner.agent.get(&self.endpoint(suffix))).timeout(REQUEST_TIMEOUT).call())
    }

    /// Gắn token kho bảo mật (nếu đang mở) để server cho đọc / gửi vào hội thoại đã ẩn.
    fn with_vault(&self, req: ureq::Request) -> ureq::Request {
        let token = self.inner.vault_token.read().map(|t| t.clone()).unwrap_or_default();
        if token.is_empty() { req } else { req.set("X-Vault-Token", &token) }
    }

    pub fn post_json(&self, suffix: &str, body: Value) -> ApiResult<Value> {
        self.send_json_verb("POST", suffix, body)
    }

    /// POST/PUT/DELETE kèm body JSON.
    pub fn send_json_verb(&self, verb: &str, suffix: &str, body: Value) -> ApiResult<Value> {
        read_json(
            self.with_vault(self.inner.agent.request(verb, &self.endpoint(suffix)))
                .timeout(REQUEST_TIMEOUT)
                .send_json(body),
        )
    }

    // ---- Kho bảo mật (Lotus Chat: messages.*SecureFolderPassword, setSecretArchived) ------

    /// GET /secure-folder → trạng thái kho.
    pub fn secure_folder_status(&self) -> ApiResult<VaultStatus> {
        let o = self.get_json("secure-folder")?;
        Ok(VaultStatus {
            has_password: o.get("hasPassword").and_then(Value::as_bool).unwrap_or(false),
            hidden_ids: o
                .get("hiddenIds")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
            locked_until: o.get("lockedUntil").and_then(Value::as_i64).unwrap_or(0),
        })
    }

    /// Đặt mã khóa lần đầu.
    pub fn secure_folder_set(&self, pin: &str) -> ApiResult<Value> {
        self.post_json("secure-folder/password", json!({ "password": pin }))
    }

    pub fn secure_folder_change(&self, current: &str, pin: &str) -> ApiResult<Value> {
        self.post_json("secure-folder/password/change", json!({ "current": current, "password": pin }))
    }

    /// Bỏ mã khóa — server trả mọi hội thoại trong kho về danh sách chính.
    pub fn secure_folder_delete(&self, current: &str) -> ApiResult<Value> {
        self.post_json("secure-folder/password/delete", json!({ "current": current }))
    }

    /// "Quên mã khóa?" → server gửi OTP về số điện thoại đăng ký.
    pub fn secure_folder_request_otp(&self) -> ApiResult<Value> {
        self.post_json("secure-folder/otp", json!({}))
    }

    pub fn secure_folder_reset(&self, otp: &str, pin: &str) -> ApiResult<Value> {
        self.post_json("secure-folder/password/reset", json!({ "otp": otp, "password": pin }))
    }

    /// Mở khóa: nhớ token phiên rồi trả các hội thoại trong kho.
    pub fn secure_folder_unlock(&self, pin: &str) -> ApiResult<Vec<Conversation>> {
        let o = self.post_json("secure-folder/unlock", json!({ "password": pin }))?;
        if let Ok(mut t) = self.inner.vault_token.write() {
            *t = o.get("token").and_then(Value::as_str).unwrap_or("").to_string();
        }
        Ok(o.get("conversations")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| self.tag_conv(Conversation::from_json(v))).collect())
            .unwrap_or_default())
    }

    /// Khoá lại: huỷ token phía server rồi quên nó ở client (quên trước, kể cả khi mạng lỗi).
    pub fn secure_folder_lock(&self) -> ApiResult<Value> {
        let token = self.inner.vault_token.write().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default();
        if token.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        read_json(
            self.inner
                .agent
                .post(&self.endpoint("secure-folder/lock"))
                .set("X-Vault-Token", &token)
                .timeout(REQUEST_TIMEOUT)
                .send_json(json!({})),
        )
    }

    /// Ẩn hội thoại vào kho (`hide = true`) / bỏ ra (cần đang mở kho).
    pub fn secure_folder_hide(&self, thread_id: &str, hide: bool) -> ApiResult<Value> {
        self.post_json("secure-folder/hide", json!({ "threadId": thread_id, "hide": hide }))
    }

    // ---- Đăng nhập (SSE) -----------------------------------------------------------

    /// GET /session/register — stream SSE: event `qrcode` (ảnh base64), `success` (sessionId), `error`.
    /// Lưu ý: /register KHÔNG có sessionId trong path (tạo session mới).
    pub fn register_via_qr(&self) -> UnboundedReceiver<LoginEvent> {
        let (tx, rx) = unbounded();
        let this = self.clone();
        std::thread::spawn(move || {
            this.wait_ready();
            let url = format!("{}/session/register", this.inner.base_url);
            let resp = this.inner.agent.get(&url).set("Accept", "text/event-stream").call();
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.unbounded_send(LoginEvent::Error(to_api_error(e).message));
                    return;
                }
            };
            let _ = read_sse(resp, |ev, data| {
                let sent = match ev {
                    "qrcode" => tx.unbounded_send(LoginEvent::Qr(jstr(data, "qrCode"))),
                    "success" => {
                        let sid = jstr(data, "sessionId");
                        this.set_session_id(sid.clone());
                        tx.unbounded_send(LoginEvent::Success(sid))
                    }
                    "error" => tx.unbounded_send(LoginEvent::Error(jstr(data, "message"))),
                    "need_api" => tx.unbounded_send(LoginEvent::NeedApi(jstr(data, "error"))),
                    "password" => {
                        tx.unbounded_send(LoginEvent::Password { hint: jstr(data, "hint"), error: jstr(data, "error") })
                    }
                    _ => Ok(()),
                };
                sent.is_ok() // UI đã đóng → dừng đọc
            });
        });
        rx
    }

    /// Telegram: POST /config {apiId, apiHash} — `api_id` / `api_hash` người dùng lấy ở my.telegram.org.
    pub fn telegram_set_api(&self, api_id: &str, api_hash: &str) -> ApiResult<Value> {
        let url = self.root_endpoint("config");
        read_json(self.inner.agent.post(&url).timeout(REQUEST_TIMEOUT).send_json(json!({ "apiId": api_id.trim(), "apiHash": api_hash.trim() })))
    }

    /// Telegram: POST /login/password {password} — mật khẩu hai lớp cho luồng đăng nhập đang chờ. Kết quả
    /// (thành công / sai mật khẩu) về qua luồng SSE của [`Self::register_via_qr`].
    pub fn telegram_password(&self, password: &str) -> ApiResult<Value> {
        let url = self.root_endpoint("login/password");
        read_json(self.inner.agent.post(&url).timeout(REQUEST_TIMEOUT).send_json(json!({ "password": password })))
    }

    /// Chờ backend sẵn sàng (GET /healthz, tối đa 15 giây): server Lotus / Telegram được bật mà không chặn việc mở
    /// cửa sổ, nên lời gọi đầu tiên có thể tới trước khi nó nghe cổng. Chỉ gọi ở luồng nền.
    pub fn wait_ready(&self) {
        let url = self.root_endpoint("healthz");
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(15) {
            match self.inner.agent.get(&url).timeout(Duration::from_secs(2)).call() {
                Err(ureq::Error::Transport(_)) => std::thread::sleep(Duration::from_millis(200)),
                _ => return,
            }
        }
    }

    /// GET /session/:id — trạng thái phiên; Ok(true) nếu đang đăng nhập. Dùng để auto-login.
    pub fn session_status(&self, session_id: &str) -> ApiResult<bool> {
        let url = format!("{}/session/{}", self.inner.base_url, session_id);
        let v = read_json(self.inner.agent.get(&url).timeout(REQUEST_TIMEOUT).call())?;
        Ok(v.get("isLoggedIn").and_then(Value::as_bool).unwrap_or(false))
    }

    /// DELETE /session/:id — đăng xuất: server ngắt kết nối + xoá phiên đã lưu (không tự nối lại nữa).
    /// Dừng luồng realtime và quên phiên / token kho bảo mật ở client kể cả khi server báo lỗi.
    pub fn logout(&self) -> ApiResult<Value> {
        let session_id = self.session_id();
        self.stop_event_stream();
        if let Ok(mut t) = self.inner.vault_token.write() {
            t.clear();
        }
        let url = format!("{}/session/{}", self.inner.base_url, session_id);
        let result = read_json(self.inner.agent.delete(&url).timeout(REQUEST_TIMEOUT).call());
        self.set_session_id(String::new());
        result
    }

    /// POST /session/:id/reconnect — đăng nhập lại bằng credentials đã lưu (không cần QR).
    pub fn reconnect(&self, session_id: &str) -> ApiResult<Value> {
        let url = format!("{}/session/{}/reconnect", self.inner.base_url, session_id);
        let v = read_json(self.inner.agent.post(&url).timeout(REQUEST_TIMEOUT).send_json(json!({})))?;
        self.set_session_id(session_id);
        Ok(v)
    }

    // ---- Đọc (dựng UI) -------------------------------------------------------------

    /// GET /conversations → danh sách dialogs (kèm name/avatar đã resolve).
    pub fn conversations(&self) -> ApiResult<Vec<Conversation>> {
        let o = self.get_json("conversations")?;
        Ok(jarr(&o, "conversations").iter().map(|v| self.tag_conv(Conversation::from_json(v))).collect())
    }

    /// GET /contacts → danh bạ bạn bè đã lưu (để bắt đầu DM).
    pub fn contacts(&self) -> ApiResult<Vec<Contact>> {
        let o = self.get_json("contacts")?;
        Ok(jarr(&o, "contacts").iter().map(Contact::from_json).collect())
    }

    /// POST /read {threadId, ts?} — đặt mốc đã đọc một hội thoại.
    pub fn mark_read(&self, thread_id: &str, ts: i64) -> ApiResult<Value> {
        let mut body = json!({ "threadId": thread_id });
        if ts > 0 {
            body["ts"] = json!(ts);
        }
        self.post_json("read", body)
    }

    /// POST /read-all — baseline tất cả đã đọc (lần đăng nhập đầu).
    pub fn mark_all_read(&self) -> ApiResult<Value> {
        self.post_json("read-all", json!({}))
    }

    /// POST /backfill — xin server bù tin offline (phân trang). Gọi lúc app khởi động để bắt kịp tin
    /// đã lỡ KỂ CẢ khi phiên đang-live (không reconnect → CipherKey không tự backfill).
    pub fn request_backfill(&self) -> ApiResult<Value> {
        self.post_json("backfill", json!({}))
    }

    /// GET /messages?threadId=&limit=&beforeTs= → lịch sử 1 hội thoại (mới nhất trước).
    /// before_ts = 0 → trang mới nhất; truyền ts của tin cũ nhất trang trước để phân trang lùi.
    pub fn messages(&self, thread_id: &str, limit: usize, before_ts: i64) -> ApiResult<Vec<Message>> {
        let mut suffix = format!("messages?threadId={}&limit={}", url_encode(thread_id), limit);
        if before_ts > 0 {
            suffix.push_str(&format!("&beforeTs={before_ts}"));
        }
        let o = self.get_json(&suffix)?;
        Ok(jarr(&o, "messages").iter().map(|v| self.tag(Message::from_json(v))).collect())
    }

    /// Tin của tôi trong hội thoại đã được đọc tới đâu.
    pub fn read_state(&self, thread_id: &str, ty: ThreadType) -> ApiResult<ReadState> {
        let o = self.get_json(&format!("read-state?threadId={}&type={}", url_encode(thread_id), ty.as_str()))?;
        Ok(ReadState {
            supported: o.get("supported").and_then(Value::as_bool).unwrap_or(false),
            max_id: super::types::jnum(&o, "maxId"),
            max_ts: super::types::jnum(&o, "maxTs"),
        })
    }

    /// Ai đã đọc tin `m` của tôi → (danh sách, lời giải thích của máy chủ khi không cho biết đủ).
    pub fn readers(&self, thread_id: &str, ty: ThreadType, m: &Message) -> ApiResult<(Vec<Reader>, String)> {
        let o = self.get_json(&format!(
            "readers?threadId={}&type={}&msgId={}&ts={}",
            url_encode(thread_id), ty.as_str(), url_encode(&m.msg_id), m.ts
        ))?;
        let list = jarr(&o, "readers")
            .iter()
            .map(|r| Reader { id: jstr(r, "userId"), name: jstr(r, "name"), avatar: jstr(r, "avatar"), at: super::types::jnum(r, "at") })
            .collect();
        Ok((list, jstr(&o, "note")))
    }

    fn messages_page(&self, thread_id: &str, limit: usize, at: &str) -> ApiResult<(Vec<Message>, bool)> {
        let o = self.get_json(&format!("messages?threadId={}&limit={limit}&{at}", url_encode(thread_id)))?;
        let list = jarr(&o, "messages").iter().map(|v| self.tag(Message::from_json(v))).collect();
        Ok((list, o.get("hasNewer").and_then(Value::as_bool).unwrap_or(false)))
    }

    /// Đoạn lịch sử quanh một tin (mới → cũ) + còn tin mới hơn đoạn này không. Không có tin đó → danh sách rỗng.
    pub fn messages_around(&self, thread_id: &str, limit: usize, msg_id: &str, cli_msg_id: &str) -> ApiResult<(Vec<Message>, bool)> {
        // Lotus / Telegram: hai id là một; Zalo có thể chỉ biết cliMsgId.
        let id = if msg_id.is_empty() && self.is_mtproto() { cli_msg_id } else { msg_id };
        self.messages_page(thread_id, limit, &format!("aroundId={}&aroundCliId={}", url_encode(id), url_encode(cli_msg_id)))
    }

    /// Trang tin ngay sau tin `m` (mới → cũ) + còn tin mới hơn nữa không.
    pub fn messages_after(&self, thread_id: &str, limit: usize, m: &Message) -> ApiResult<(Vec<Message>, bool)> {
        self.messages_page(thread_id, limit, &format!("afterId={}&afterTs={}", url_encode(&m.msg_id), m.ts))
    }

    /// Các tin đang ghim trong hội thoại (tin nên hiện trước đứng đầu).
    pub fn pinned_messages(&self, thread_id: &str, ty: ThreadType) -> ApiResult<Vec<Message>> {
        let o = self.get_json(&format!("pinned-messages?threadId={}&type={}", url_encode(thread_id), ty.as_str()))?;
        Ok(jarr(&o, "messages").iter().map(|v| self.tag(Message::from_json(v))).collect())
    }

    /// Tin ảnh + video của hội thoại (mới → cũ) kèm tổng số — lưới "Ảnh / Video" ở sidebar phải.
    /// Phần tử thứ 3: còn trang sau không (`hasMore` của locord-server; server không báo → còn nếu trang có tin).
    pub fn media_messages(&self, thread_id: &str, limit: usize, before_ts: i64) -> ApiResult<(Vec<Message>, i64, bool)> {
        let mut suffix =
            format!("messages?threadId={}&limit={}&types=chat.photo,chat.video.msg", url_encode(thread_id), limit);
        if before_ts > 0 {
            suffix.push_str(&format!("&beforeTs={before_ts}"));
        }
        let o = self.get_json(&suffix)?;
        let total = o.get("total").and_then(Value::as_i64).unwrap_or(0);
        let msgs: Vec<Message> = jarr(&o, "messages").iter().map(|v| self.tag(Message::from_json(v))).collect();
        let has_more = o.get("hasMore").and_then(Value::as_bool).unwrap_or(!msgs.is_empty());
        Ok((msgs, total, has_more))
    }

    /// Tin theo loại (`types` = "file" / "link"…) kèm tổng số — Lotus lọc bằng messages.search (đủ lịch sử).
    /// `before_ts` > 0 → trang cũ hơn mốc đó.
    pub fn typed_messages(&self, thread_id: &str, types: &str, limit: usize, before_ts: i64) -> ApiResult<(Vec<Message>, i64, bool)> {
        let mut suffix = format!("messages?threadId={}&limit={limit}&types={types}", url_encode(thread_id));
        if before_ts > 0 {
            suffix.push_str(&format!("&beforeTs={before_ts}"));
        }
        let o = self.get_json(&suffix)?;
        let total = o.get("total").and_then(Value::as_i64).unwrap_or(0);
        let msgs: Vec<Message> = jarr(&o, "messages").iter().map(|v| self.tag(Message::from_json(v))).collect();
        let has_more = o.get("hasMore").and_then(Value::as_bool).unwrap_or(!msgs.is_empty());
        Ok((msgs, total, has_more))
    }

    /// POST /user-info {userId}
    pub fn user_info(&self, user_id: &str) -> ApiResult<UserInfo> {
        Ok(UserInfo::from_json(&self.post_json("user-info", json!({ "userId": user_id }))?))
    }

    /// URL avatar BẢN LỚN của một user (POST /user-info {userId, avatarSize}). Zalo hiện trả tối đa
    /// ~240px. Chuỗi rỗng nếu không lấy được.
    pub fn user_avatar_large(&self, user_id: &str) -> ApiResult<String> {
        let o = self.post_json("user-info", json!({ "userId": user_id, "avatarSize": 240 }))?;
        Ok(UserInfo::from_json(&o).avatar_url)
    }

    /// GET /groups/:groupId
    pub fn group_info(&self, group_id: &str) -> ApiResult<GroupInfo> {
        Ok(GroupInfo::from_json(&self.get_json(&format!("groups/{group_id}"))?))
    }

    // ---- Users & Friends -----------------------------------------------------------

    /// POST /find-user {phoneNumber} → tìm người theo SĐT.
    pub fn find_user_by_phone(&self, phone: &str) -> ApiResult<Value> {
        self.post_json("find-user", json!({ "phoneNumber": phone }))
    }

    /// POST /find-user-by-link {link} → tìm tài khoản từ SĐT / link zalo.me (cá nhân, username, OA).
    /// data: {uid, display_name, zalo_name, avatar, isOA, source}.
    pub fn find_user_by_link(&self, link: &str) -> ApiResult<Value> {
        self.post_json("find-user-by-link", json!({ "link": link }))
    }

    /// POST /friend-request {userId, message, source, srcParams} → gửi lời mời kết bạn (kèm NGUỒN).
    pub fn send_friend_request(&self, user_id: &str, message: &str, source: &super::FriendSource) -> ApiResult<Value> {
        self.post_json(
            "friend-request",
            json!({
                "userId": user_id,
                "message": message,
                "source": source.code(),
                "srcParams": source.params(user_id),
            }),
        )
    }

    /// POST /undo-friend-request {userId} → thu hồi lời mời.
    pub fn undo_friend_request(&self, user_id: &str) -> ApiResult<Value> {
        self.post_json("undo-friend-request", json!({ "userId": user_id }))
    }

    /// GET /friend-request/:userId → trạng thái kết bạn.
    pub fn friend_request_status(&self, user_id: &str) -> ApiResult<Value> {
        self.get_json(&format!("friend-request/{user_id}"))
    }

    /// GET /user-qr/:userId → mã QR danh thiếp của người đó (trả URL ảnh QR).
    /// Lotus không có ảnh QR: trả "link:<url hồ sơ>" để GUI tự vẽ QR từ link (rỗng = không có).
    pub fn user_qr(&self, user_id: &str) -> ApiResult<String> {
        let o = self.get_json(&format!("user-qr/{user_id}"))?;
        let (qr, link) = o.get("data").map(|d| (jstr(d, "qr"), jstr(d, "link"))).unwrap_or_default();
        Ok(if qr.is_empty() && !link.is_empty() { format!("link:{link}") } else { qr })
    }

    // ---- Groups --------------------------------------------------------------------

    /// POST /group-members {memberIds:[...]} → profile thành viên.
    pub fn group_members(&self, member_ids: &[String]) -> ApiResult<Value> {
        self.post_json("group-members", json!({ "memberIds": member_ids }))
    }

    /// POST /group/create {name, members:[...]} → (id nhóm mới, id những người không thêm được).
    pub fn create_group(&self, name: &str, members: &[String]) -> ApiResult<(String, Vec<String>)> {
        let o = self.post_json("group/create", json!({ "name": name, "members": members }))?;
        let data = o.get("data").unwrap_or(&Value::Null);
        let gid = jstr(data, "groupId");
        if gid.is_empty() {
            return Err(ApiError { message: "máy chủ không trả nhóm vừa tạo".into(), status: 0 });
        }
        let missing = jarr(data, "errorMembers")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string())))
            .collect();
        Ok((gid, missing))
    }

    /// POST /group-member/add {groupId, memberIds:[...]}
    pub fn add_group_members(&self, group_id: &str, member_ids: &[String]) -> ApiResult<Value> {
        self.post_json("group-member/add", json!({ "groupId": group_id, "memberIds": member_ids }))
    }

    /// POST /group-member/remove {groupId, memberIds:[...]}
    pub fn remove_group_members(&self, group_id: &str, member_ids: &[String]) -> ApiResult<Value> {
        self.post_json("group-member/remove", json!({ "groupId": group_id, "memberIds": member_ids }))
    }

    /// POST /group/name {groupId, name}
    pub fn change_group_name(&self, group_id: &str, name: &str) -> ApiResult<Value> {
        self.post_json("group/name", json!({ "groupId": group_id, "name": name }))
    }

    /// POST /group/leave {groupId, silent} — rời nhóm. `silent` chỉ có tác dụng với Zalo.
    pub fn leave_group(&self, group_id: &str, silent: bool) -> ApiResult<Value> {
        self.post_json("group/leave", json!({ "groupId": group_id, "silent": silent }))
    }

    /// GET /mutual-groups/:userId → nhóm chung với user.
    pub fn mutual_groups(&self, user_id: &str) -> ApiResult<Value> {
        self.get_json(&format!("mutual-groups/{user_id}"))
    }

    /// GET /group/:groupId/invite-link → link mời vào nhóm (Lotus; tạo mới nếu nhóm chưa có).
    pub fn group_invite_link(&self, group_id: &str) -> ApiResult<String> {
        Ok(jstr(&self.get_json(&format!("group/{group_id}/invite-link"))?, "link"))
    }

    /// GET /group/:groupId/members → danh sách thành viên nhóm (đã lưu, kèm tên/avatar).
    pub fn group_member_list(&self, group_id: &str) -> ApiResult<Value> {
        self.get_json(&format!("group/{group_id}/members"))
    }

    // ---- Stickers ------------------------------------------------------------------

    /// POST /suggest-stickers {keyword} → gợi ý sticker (trả mảng id trong data.stickerIds).
    pub fn suggest_stickers(&self, keyword: &str) -> ApiResult<Value> {
        self.post_json("suggest-stickers", json!({ "keyword": keyword }))
    }

    /// POST /stickers {stickerIds:[...]} → chi tiết (url/cateId/type) của các sticker.
    pub fn sticker_details(&self, ids: &[String]) -> ApiResult<Value> {
        // Zalo cần number.
        let nums: Vec<i64> = ids.iter().map(|s| s.parse::<i64>().unwrap_or(0)).collect();
        self.post_json("stickers", json!({ "stickerIds": nums }))
    }

    /// Bóc danh sách StickerInfo từ response /stickers: { data: [..] } hoặc { data: { stickers: [..] } }.
    pub fn parse_sticker_details(d: &Value) -> Vec<StickerInfo> {
        let mut arr = jarr(d, "data");
        if arr.is_empty() {
            if let Some(inner) = d.get("data") {
                arr = jarr(inner, "stickers"); // đôi khi bọc thêm 1 tầng
            }
        }
        arr.iter().map(StickerInfo::from_json).filter(|s| !s.id.is_empty()).collect()
    }

    /// Tiện ích: suggest(keyword) → stickerDetails → danh sách StickerInfo (có url để hiển thị).
    /// Chỉ Zalo có kho gợi ý theo chữ đang gõ.
    pub fn suggest_sticker_details(&self, keyword: &str) -> ApiResult<Vec<StickerInfo>> {
        if self.is_mtproto() {
            return Ok(Vec::new());
        }
        let o = self.suggest_stickers(keyword)?;
        // data.stickerIds = [123, 456, ...]
        let ids: Vec<String> = o
            .get("data")
            .map(|d| jarr(d, "stickerIds"))
            .unwrap_or(&[])
            .iter()
            .map(num_str)
            .filter(|s| !s.is_empty())
            .take(24) // đủ cho thanh gợi ý
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(Self::parse_sticker_details(&self.sticker_details(&ids)?))
    }

    /// POST /send-sticker {threadId, type, stickerId, cateId, stickerType}
    pub fn send_sticker(
        &self,
        thread_id: &str,
        ty: ThreadType,
        sticker_id: &str,
        cate_id: &str,
        sticker_type: &str,
    ) -> ApiResult<Value> {
        self.post_json(
            "send-sticker",
            json!({
                "threadId": thread_id, "type": ty.as_str(),
                "stickerId": sticker_id, "cateId": cate_id, "stickerType": sticker_type, "message": "",
            }),
        )
    }

    // ---- Kho sticker / GIF (bảng chọn) ---------------------------------------------

    /// POST /media {kind, keyword?, id?, limit?} → dữ liệu thô của Zalo trong `data`.
    fn media(&self, body: Value) -> ApiResult<Value> {
        Ok(self.post_json("media", body)?.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Danh sách bộ sticker (mới nhất trước).
    pub fn sticker_packs(&self) -> ApiResult<Vec<StickerPack>> {
        let data = self.media(json!({ "kind": "stickerCategories" }))?;
        Ok(data
            .as_array()
            .map(|a| a.iter().map(StickerPack::from_json).filter(|p| !p.id.is_empty()).collect())
            .unwrap_or_default())
    }

    /// Các sticker của một bộ.
    pub fn sticker_pack(&self, cate_id: &str) -> ApiResult<Vec<StickerInfo>> {
        Ok(Self::sticker_infos(&self.media(json!({ "kind": "stickerCategory", "id": cate_id }))?))
    }

    /// Lotus / Telegram: sticker vừa dùng + yêu thích của tài khoản (máy chủ giữ). Zalo lưu trên máy — xem MediaPicker.
    pub fn recent_stickers(&self) -> ApiResult<Vec<StickerInfo>> {
        Ok(Self::sticker_infos(&self.media(json!({ "kind": "stickerRecent" }))?))
    }

    fn sticker_infos(data: &Value) -> Vec<StickerInfo> {
        data.as_array().into_iter().flatten().map(StickerInfo::from_json).filter(|s| !s.id.is_empty()).collect()
    }

    /// Tìm sticker theo từ khoá: Zalo trả [{sticker_id, cate_id, type}] — url ảnh dựng được từ id.
    pub fn search_stickers(&self, keyword: &str) -> ApiResult<Vec<StickerInfo>> {
        let data = self.media(json!({ "kind": "stickerSearch", "keyword": keyword, "limit": 40 }))?;
        if self.is_mtproto() {
            return Ok(Self::sticker_infos(&data));
        }
        Ok(data
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|o| {
                        let id = num_str(o.get("sticker_id").unwrap_or(&Value::Null));
                        StickerInfo {
                            url: format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={id}&size=130"),
                            cate_id: num_str(o.get("cate_id").unwrap_or(&Value::Null)),
                            r#type: num_str(o.get("type").unwrap_or(&Value::Null)),
                            id,
                            // Kết quả tìm kiếm không kèm số khung/nhịp → hiện tĩnh trong bảng chọn.
                            ..Default::default()
                        }
                    })
                    .filter(|s| !s.id.is_empty())
                    .collect()
            })
            .unwrap_or_default())
    }

    /// GET /search-messages?q=&threadId=&limit= — tìm tin theo nội dung (không dấu), toàn bộ hoặc 1 hội thoại.
    pub fn search_messages(&self, query: &str, thread_id: Option<&str>, limit: usize) -> ApiResult<Vec<Value>> {
        let mut url = format!("search-messages?q={}&limit={limit}", urlencode(query));
        if let Some(t) = thread_id.filter(|t| !t.is_empty()) {
            url.push_str(&format!("&threadId={}", urlencode(t)));
        }
        let o = self.get_json(&url)?;
        let data = o.get("data").unwrap_or(&o);
        Ok(jarr(data, "messages").to_vec())
    }

    /// Các kho ảnh động dùng được cho kênh này, theo thứ tự thử. Lotus Chat không có kho riêng → mượn kho của Zalo
    /// (tệp .gif thật), không có thì của Telegram; locord-server tải ảnh về rồi gửi lên Lotus.
    fn gif_sources(&self) -> ApiResult<Vec<ZcaClient>> {
        if !self.is_lotus() {
            return Ok(vec![self.clone()]);
        }
        let slots = signed_in().lock().unwrap();
        let out: Vec<ZcaClient> =
            [AccountKind::Zalo, AccountKind::Telegram].iter().filter_map(|k| slots[k.index()].clone()).collect();
        if out.is_empty() {
            let message = "Lotus Chat không có kho ảnh động riêng. Hãy đăng nhập thêm Zalo hoặc Telegram để dùng kho của kênh đó.";
            return Err(ApiError { message: message.into(), status: 0 });
        }
        Ok(out)
    }

    /// Hỏi lần lượt từng kho: lấy kết quả đầu tiên có ảnh; mọi kho đều lỗi → lỗi của kho cuối.
    fn first_gif_source<T>(&self, ask: impl Fn(&ZcaClient) -> ApiResult<Vec<T>>) -> ApiResult<Vec<T>> {
        let mut last = Ok(Vec::new());
        for source in self.gif_sources()? {
            match ask(&source) {
                Ok(list) if !list.is_empty() => return Ok(list),
                other => last = other,
            }
        }
        last
    }

    /// GIF thịnh hành (keyword rỗng) hoặc theo từ khoá.
    pub fn gifs(&self, keyword: &str) -> ApiResult<Vec<GifInfo>> {
        self.first_gif_source(|c| c.own_gifs(keyword))
    }

    fn own_gifs(&self, keyword: &str) -> ApiResult<Vec<GifInfo>> {
        let body = if keyword.is_empty() {
            json!({ "kind": "gifTrending", "limit": 30 })
        } else {
            json!({ "kind": "gifSearch", "keyword": keyword, "limit": 30 })
        };
        let data = self.media(body)?;
        let list: Vec<GifInfo> =
            jarr(&data, "data_list").iter().map(GifInfo::from_json).filter(|g| !g.url.is_empty()).collect();
        // Chỉ nhớ kết quả của Zalo: link ảnh động Telegram có hạn dùng.
        if !keyword.is_empty() && self.kind() == AccountKind::Zalo {
            if let Ok(mut cache) = gif_search_cache().lock() {
                cache.insert(crate::ui::fold_vn(keyword.trim()), list.clone());
            }
        }
        Ok(list)
    }

    /// Kết quả `gifs(keyword)` đã có trong phiên (tìm lại → hiện ngay, khỏi chờ máy chủ).
    pub fn cached_gifs(&self, keyword: &str) -> Option<Vec<GifInfo>> {
        if self.kind() == AccountKind::Telegram {
            return None;
        }
        gif_search_cache().lock().ok()?.get(&crate::ui::fold_vn(keyword.trim())).cloned()
    }

    /// Chủ đề GIF gợi ý: (tên hiển thị, từ khoá tìm, icon).
    pub fn gif_topics(&self) -> ApiResult<Vec<(String, String, String)>> {
        self.first_gif_source(|c| c.own_gif_topics())
    }

    fn own_gif_topics(&self) -> ApiResult<Vec<(String, String, String)>> {
        let data = self.media(json!({ "kind": "gifCategories", "limit": 20 }))?;
        Ok(jarr(&data, "data_list")
            .iter()
            .map(|o| (jstr(o, "name"), jstr(o, "enName"), jstr(o, "icon")))
            .filter(|(name, keyword, _)| !name.is_empty() && !keyword.is_empty())
            .collect())
    }

    /// POST /send-gif — gửi một GIF (kết quả tìm kiếm) theo URL.
    pub fn send_gif(&self, thread_id: &str, ty: ThreadType, gif: &GifInfo) -> ApiResult<Value> {
        self.post_json(
            "send-gif",
            json!({
                "threadId": thread_id, "type": ty.as_str(), "href": gif.url, "thumb": gif.preview,
                "width": gif.width, "height": gif.height, "contentId": gif.id,
            }),
        )
    }

    // ---- Polls / Labels ------------------------------------------------------------

    /// POST /poll {groupId, question, options:[...], ...}
    pub fn create_poll(&self, body: Value) -> ApiResult<Value> {
        self.post_json("poll", body)
    }

    /// POST /poll/details {pollId}
    pub fn poll_details(&self, poll_id: &str) -> ApiResult<Value> {
        self.post_json("poll/details", json!({ "pollId": poll_id }))
    }

    /// GET /labels
    pub fn labels(&self) -> ApiResult<Value> {
        self.get_json("labels")
    }

    // ---- Tin nhắn nhanh (quick messages) -------------------------------------------

    /// GET /quick-messages → { data: { cursor, version, items:[{id,keyword,message:{title}}] } }
    pub fn quick_messages(&self) -> ApiResult<Value> {
        self.get_json("quick-messages")
    }

    /// POST /quick-message {keyword, title}
    pub fn add_quick_message(&self, keyword: &str, title: &str) -> ApiResult<Value> {
        self.post_json("quick-message", json!({ "keyword": keyword, "title": title }))
    }

    /// PUT /quick-message {itemId, keyword, title}
    pub fn update_quick_message(&self, item_id: i64, keyword: &str, title: &str) -> ApiResult<Value> {
        self.send_json_verb("PUT", "quick-message", json!({ "itemId": item_id, "keyword": keyword, "title": title }))
    }

    /// DELETE /quick-message {itemIds:[...]}
    pub fn remove_quick_message(&self, item_ids: &[i64]) -> ApiResult<Value> {
        self.send_json_verb("DELETE", "quick-message", json!({ "itemIds": item_ids }))
    }

    // ---- Messaging extras ----------------------------------------------------------

    /// POST /send-link {threadId, type, link, msg}
    pub fn send_link(&self, thread_id: &str, ty: ThreadType, link: &str, msg: &str) -> ApiResult<Value> {
        self.post_json("send-link", json!({ "threadId": thread_id, "type": ty.as_str(), "link": link, "msg": msg }))
    }

    /// POST /send-card {threadId, type, userId} — chia sẻ THẺ LIÊN HỆ của một người (danh thiếp).
    /// Dùng cho "@người" trong chat 1-1 (Zalo không có mention 1-1, thay bằng gửi thẻ liên hệ).
    pub fn send_card(&self, thread_id: &str, ty: ThreadType, user_id: &str) -> ApiResult<Value> {
        self.post_json("send-card", json!({ "threadId": thread_id, "type": ty.as_str(), "userId": user_id }))
    }

    /// POST /send-bank-card — gửi thẻ "Tài khoản ngân hàng" gốc của Zalo (có QR, nút chuyển khoản).
    pub fn send_bank_card(&self, thread_id: &str, ty: ThreadType, bin: &str, account: &str, holder: &str) -> ApiResult<Value> {
        let bin_num = bin.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(bin));
        self.post_json(
            "send-bank-card",
            json!({ "threadId": thread_id, "type": ty.as_str(), "binBank": bin_num, "numAccBank": account, "nameAccBank": holder }),
        )
    }

    // ---- Gửi -----------------------------------------------------------------------

    /// POST /send {threadId,type,message,ttl,quote?,mentions?}
    /// `quote` Null = tin thường; có dữ liệu = trả lời (đính kèm trích dẫn tin gốc).
    /// `mentions` rỗng = không nhắc; mỗi phần tử {pos,len,uid} (server chỉ áp dụng cho nhóm).
    pub fn send_text(
        &self,
        thread_id: &str,
        ty: ThreadType,
        message: &str,
        quote: &Value,
        mentions: &[Value],
    ) -> ApiResult<Value> {
        let mut body = json!({ "threadId": thread_id, "type": ty.as_str(), "message": message, "ttl": 0 });
        if quote.as_object().is_some_and(|m| !m.is_empty()) {
            body["quote"] = quote.clone(); // trả lời → đính kèm trích dẫn
        }
        if !mentions.is_empty() {
            body["mentions"] = Value::Array(mentions.to_vec()); // nhắc tên → server dựng mentionInfo
        }
        self.post_json("send", body)
    }

    /// POST /send {threadId,type,message,attachments:[url hoặc đường dẫn file cục bộ...]}
    /// Upload có thể lâu (file lớn + chờ Zalo xử lý) → timeout riêng 10 phút.
    /// POST /send {attachments:[{url,name}]} — gửi lại file từ URL (chuyển tiếp) GIỮ nguyên tên gốc
    /// (`name`); server tải URL về rồi upload lên hội thoại đích.
    pub fn send_named_attachments(&self, thread_id: &str, ty: ThreadType, files: &[(String, String)]) -> ApiResult<Value> {
        let attachments: Vec<Value> = files.iter().map(|(url, name)| json!({ "url": url, "name": name })).collect();
        read_json(
            self.inner
                .agent
                .request("POST", &self.endpoint("send"))
                .timeout(Duration::from_secs(900))
                .send_json(json!({ "threadId": thread_id, "type": ty.as_str(), "message": "", "attachments": attachments })),
        )
    }

    pub fn send_attachments(
        &self,
        thread_id: &str,
        ty: ThreadType,
        message: &str,
        attachment_urls: &[String],
    ) -> ApiResult<Value> {
        self.send_attachments_tracked(thread_id, ty, message, attachment_urls, "")
    }

    /// Như [`Self::send_attachments`], kèm `upload_id` (không rỗng) → server phát realtime
    /// `upload_progress` {uploadId, sent, total} trong lúc tải tệp lên Zalo ([`ServerEvent::UploadProgress`]).
    pub fn send_attachments_tracked(
        &self,
        thread_id: &str,
        ty: ThreadType,
        message: &str,
        attachment_urls: &[String],
        upload_id: &str,
    ) -> ApiResult<Value> {
        let mut body = json!({
            "threadId": thread_id, "type": ty.as_str(), "message": message, "attachments": attachment_urls,
        });
        if !upload_id.is_empty() {
            body["uploadId"] = json!(upload_id);
        }
        read_json(
            self.inner
                .agent
                .request("POST", &self.endpoint("send"))
                .timeout(Duration::from_secs(600))
                .send_json(body),
        )
    }

    /// POST /typing {threadId,type,destType}
    pub fn send_typing(&self, thread_id: &str, ty: ThreadType) -> ApiResult<Value> {
        let mut body = json!({ "threadId": thread_id, "type": ty.as_str() });
        if ty == ThreadType::User {
            body["destType"] = json!(3); // 3 = User (xem Postman)
        }
        self.post_json("typing", body)
    }

    /// POST /edit-message {threadId,type,msgId,message,mentions?} — sửa chữ của tin mình đã gửi (Lotus / Telegram).
    pub fn edit_message(&self, thread_id: &str, ty: ThreadType, msg_id: &str, message: &str, mentions: &[Value]) -> ApiResult<Value> {
        self.post_json(
            "edit-message",
            json!({ "threadId": thread_id, "type": ty.as_str(), "msgId": msg_id, "message": message, "mentions": mentions }),
        )
    }

    /// POST /undo-message {threadId,type,msgId,cliMsgId}
    pub fn undo_message(&self, thread_id: &str, ty: ThreadType, msg_id: &str, cli_msg_id: &str) -> ApiResult<Value> {
        self.post_json(
            "undo-message",
            json!({ "threadId": thread_id, "type": ty.as_str(), "msgId": msg_id, "cliMsgId": cli_msg_id }),
        )
    }

    /// POST /send-reaction {threadId,type,msgId,cliMsgId,icon}
    /// `icon` là mã cảm xúc Zalo (vd "/-strong", ":>", "/-heart").
    pub fn send_reaction(
        &self,
        thread_id: &str,
        ty: ThreadType,
        msg_id: &str,
        cli_msg_id: &str,
        icon: &str,
    ) -> ApiResult<Value> {
        self.post_json(
            "send-reaction",
            json!({ "threadId": thread_id, "type": ty.as_str(), "msgId": msg_id, "cliMsgId": cli_msg_id, "icon": icon }),
        )
    }

    /// POST /send-reaction {threadId,type,msgId,cliMsgId,remove:true} — gỡ cảm xúc của mình khỏi tin.
    pub fn remove_reaction(&self, thread_id: &str, ty: ThreadType, msg_id: &str, cli_msg_id: &str) -> ApiResult<Value> {
        self.post_json(
            "send-reaction",
            json!({ "threadId": thread_id, "type": ty.as_str(), "msgId": msg_id, "cliMsgId": cli_msg_id, "remove": true }),
        )
    }

    /// POST /forward-message {threadIds,type,message,reference?}
    /// Chuyển tiếp nội dung `message` tới nhiều hội thoại. `reference` (tuỳ chọn) = tin gốc.
    pub fn forward_message(
        &self,
        thread_ids: &[String],
        ty: ThreadType,
        message: &str,
        reference: &Value,
    ) -> ApiResult<Value> {
        let mut body = json!({ "threadIds": thread_ids, "type": ty.as_str(), "message": message });
        if reference.as_object().is_some_and(|m| !m.is_empty()) {
            body["reference"] = reference.clone();
        }
        self.post_json("forward-message", body)
    }

    /// POST /forward-message {threadIds,type,fromThreadId,messages:[{msgId,text}]} — Lotus Chat / Telegram: máy chủ
    /// tự chép các tin gốc (cả ảnh / tệp). `text` chỉ để Lotus dự phòng khi máy chủ không nhận lệnh chuyển tiếp.
    pub fn forward_original(&self, to: &str, ty: ThreadType, from: &str, messages: &[Value]) -> ApiResult<Value> {
        read_json(
            self.with_vault(self.inner.agent.request("POST", &self.endpoint("forward-message")))
                .timeout(Duration::from_secs(600)) // có thể phải chờ máy chủ giới hạn tần suất
                .send_json(json!({ "threadIds": [to], "type": ty.as_str(), "fromThreadId": from, "messages": messages })),
        )
    }

    /// POST /forward-message {threadIds,type,mediaInfo,mediaType,reference?}
    /// Chuyển tiếp MEDIA (ảnh/video/file): `media_info` = object nội dung tin gốc, `media_type` = mã msgType.
    pub fn forward_media(
        &self,
        thread_ids: &[String],
        ty: ThreadType,
        media_info: &Value,
        media_type: i64,
        reference: &Value,
    ) -> ApiResult<Value> {
        let mut body =
            json!({ "threadIds": thread_ids, "type": ty.as_str(), "mediaInfo": media_info, "mediaType": media_type });
        if reference.as_object().is_some_and(|m| !m.is_empty()) {
            body["reference"] = reference.clone();
        }
        self.post_json("forward-message", body)
    }

    /// POST /unread-mark {threadId,type} — đánh dấu hội thoại CHƯA ĐỌC.
    pub fn add_unread_mark(&self, thread_id: &str, ty: ThreadType) -> ApiResult<Value> {
        self.post_json("unread-mark", json!({ "threadId": thread_id, "type": ty.as_str() }))
    }

    /// POST /pin-conversation {threadId,type,pin} — ghim/bỏ ghim hội thoại (đồng bộ Zalo).
    pub fn pin_conversation(&self, thread_id: &str, ty: ThreadType, pin: bool) -> ApiResult<Value> {
        self.post_json("pin-conversation", json!({ "threadId": thread_id, "type": ty.as_str(), "pin": pin }))
    }

    /// POST /pin-message {threadId,type,msgId,cliMsgId,pin} — ghim/bỏ ghim một tin trong hội thoại.
    /// `only_me`: ghim riêng cho tôi (chỉ nơi máy chủ có — xem `has_private_pins`).
    pub fn pin_message(&self, thread_id: &str, ty: ThreadType, msg_id: &str, cli_msg_id: &str, pin: bool, only_me: bool) -> ApiResult<Value> {
        // Lotus / Telegram: hai id là một.
        let msg_id = if msg_id.is_empty() && self.is_mtproto() { cli_msg_id } else { msg_id };
        self.post_json(
            "pin-message",
            json!({ "threadId": thread_id, "type": ty.as_str(), "msgId": msg_id, "cliMsgId": cli_msg_id, "pin": pin, "onlyMe": only_me }),
        )
    }

    /// Máy chủ của kênh có "ghim riêng cho tôi" cho loại hội thoại này không: Lotus Chat có ở mọi nơi, Telegram chỉ
    /// ở chat riêng, Zalo không có. Không có → GUI giữ ghim riêng trên máy (`ui::local_pins`).
    pub fn has_private_pins(&self, ty: ThreadType) -> bool {
        match self.inner.kind {
            AccountKind::Lotus => true,
            AccountKind::Telegram => ty == ThreadType::User,
            AccountKind::Zalo => false,
        }
    }

    /// POST /remove-friend {userId} — huỷ kết bạn.
    pub fn remove_friend(&self, user_id: &str) -> ApiResult<Value> {
        self.post_json("remove-friend", json!({ "userId": user_id }))
    }

    /// POST /block-user {userId} — chặn người dùng.
    pub fn block_user(&self, user_id: &str) -> ApiResult<Value> {
        self.post_json("block-user", json!({ "userId": user_id }))
    }

    /// POST /block-oa {userId, block} — chặn / bỏ chặn Official Account.
    pub fn block_oa(&self, user_id: &str, block: bool) -> ApiResult<Value> {
        self.post_json("block-oa", json!({ "userId": user_id, "block": block }))
    }

    /// POST /friend-alias {userId, alias} — đặt biệt danh bạn bè (alias rỗng → xoá biệt danh).
    pub fn set_friend_alias(&self, user_id: &str, alias: &str) -> ApiResult<Value> {
        self.post_json("friend-alias", json!({ "userId": user_id, "alias": alias }))
    }

    /// POST /mute {threadId,type,mute,duration} — tắt/bật thông báo hội thoại (đồng bộ Zalo).
    /// `duration_secs` <= 0 → tắt cho tới khi bật lại.
    pub fn set_mute(&self, thread_id: &str, ty: ThreadType, mute: bool, duration_secs: i64) -> ApiResult<Value> {
        self.post_json(
            "mute",
            json!({ "threadId": thread_id, "type": ty.as_str(), "mute": mute, "duration": duration_secs }),
        )
    }

    /// GET /folders — thư mục hội thoại trên máy chủ (Telegram: Cài đặt → Thư mục chat), theo thứ tự của dịch vụ.
    pub fn folders(&self) -> ApiResult<Vec<Value>> {
        Ok(jarr(&self.get_json("folders")?, "folders").to_vec())
    }

    /// POST /folder-member — thêm / bỏ hội thoại khỏi một thư mục Telegram → danh sách thư mục mới. `exclude` = bỏ mà hội
    /// thoại vẫn lọt vào nhờ loại của thư mục.
    pub fn set_folder_member(&self, folder_id: &str, conv_id: &str, member: bool, exclude: bool) -> ApiResult<Vec<Value>> {
        let body = json!({ "folderId": folder_id, "convId": conv_id, "member": member, "exclude": exclude });
        Ok(jarr(&self.post_json("folder-member", body)?, "folders").to_vec())
    }

    /// GET /pinned-conversations — danh sách convId đã ghim trên server (đã gỡ tiền tố g/u).
    pub fn pinned_conversations(&self) -> ApiResult<Vec<String>> {
        let o = self.get_json("pinned-conversations")?;
        Ok(jarr(&o, "pinned").iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
    }

    // ---- Nhắc hẹn ------------------------------------------------------------------

    /// POST /reminder {threadId,type,title,emoji?,startTime?,repeat?} — tạo nhắc hẹn.
    pub fn create_reminder(
        &self,
        thread_id: &str,
        ty: ThreadType,
        title: &str,
        emoji: &str,
        start_time: i64,
        repeat: i32,
    ) -> ApiResult<Value> {
        let mut body = json!({ "threadId": thread_id, "type": ty.as_str(), "title": title, "repeat": repeat });
        if !emoji.is_empty() {
            body["emoji"] = json!(emoji);
        }
        if start_time > 0 {
            body["startTime"] = json!(start_time);
        }
        let saved = self.post_json("reminder", body)?;
        if self.kind() == AccountKind::Telegram {
            super::lota_mirror::created(&saved, title, start_time, repeat);
        }
        Ok(saved)
    }

    /// PUT /reminder {threadId,type,topicId,title,emoji?,startTime?,repeat?} — sửa nhắc hẹn.
    #[allow(clippy::too_many_arguments)]
    pub fn edit_reminder(
        &self,
        thread_id: &str,
        ty: ThreadType,
        topic_id: &str,
        title: &str,
        emoji: &str,
        start_time: i64,
        repeat: i32,
    ) -> ApiResult<Value> {
        let mut body =
            json!({ "threadId": thread_id, "type": ty.as_str(), "topicId": topic_id, "title": title, "repeat": repeat });
        if !emoji.is_empty() {
            body["emoji"] = json!(emoji);
        }
        if start_time > 0 {
            body["startTime"] = json!(start_time);
        }
        let saved = self.send_json_verb("PUT", "reminder", body)?;
        if self.kind() == AccountKind::Telegram {
            super::lota_mirror::edited(&saved, title, start_time, repeat);
        }
        Ok(saved)
    }

    /// DELETE /reminder {threadId,type,reminderId} — xoá nhắc hẹn.
    pub fn remove_reminder(&self, thread_id: &str, ty: ThreadType, reminder_id: &str) -> ApiResult<Value> {
        let done = self.send_json_verb(
            "DELETE",
            "reminder",
            json!({ "threadId": thread_id, "type": ty.as_str(), "reminderId": reminder_id }),
        )?;
        if self.kind() == AccountKind::Telegram {
            super::lota_mirror::deleted(reminder_id);
        }
        Ok(done)
    }

    /// GET /reminders?threadId=&type= — nhắc hẹn của MỘT hội thoại.
    pub fn list_reminders(&self, thread_id: &str, ty: ThreadType) -> ApiResult<Value> {
        self.get_json(&format!("reminders?threadId={}&type={}", url_encode(thread_id), ty.as_str()))
    }

    /// GET /reminders/inbox — GOM nhắc hẹn mọi hội thoại (hộp thư đến).
    pub fn reminders_inbox(&self) -> ApiResult<Value> {
        self.get_json("reminders/inbox")
    }

    // ---- Hộp thư đến: Đề cập / Đã lên lịch / Lời mời kết bạn ------------------------

    /// Tin trong nhóm nhắc tới mình (@tên / @All), mới nhất trước. `before_ts` > 0 → trang cũ hơn.
    pub fn mentions(&self, limit: usize, before_ts: i64) -> ApiResult<Value> {
        self.get_json(&format!("mentions?limit={limit}&beforeTs={before_ts}"))
    }

    // ---- Ví QR (tài khoản ngân hàng đã lưu) ------------------------------------------

    /// Client của Ví QR: ví chung nằm ở zca-server (luôn chạy), dùng được cả khi chưa đăng nhập kênh nào.
    pub fn wallet() -> ZcaClient {
        wallet_client().get().cloned().unwrap_or_else(|| ZcaClient::new("http://127.0.0.1:29467"))
    }

    /// main.rs báo địa chỉ zca-server lúc khởi động.
    pub fn set_wallet_server(base_url: &str) {
        let _ = wallet_client().set(ZcaClient::new(base_url));
    }

    /// `source` = Some(kênh, hội thoại) → chỉ tài khoản đã lưu từ hội thoại đó.
    pub fn wallet_accounts(&self, source: Option<(AccountKind, &str)>) -> ApiResult<Vec<crate::bridge::bankcard::SavedAccount>> {
        let suffix = match source {
            Some((kind, conv)) => format!("wallet?kind={}&convId={}", kind.slug(), urlencode(conv)),
            None => "wallet".to_string(),
        };
        let v = read_json(self.inner.agent.get(&self.root_endpoint(&suffix)).timeout(REQUEST_TIMEOUT).call())?;
        Ok(jarr(&v, "accounts").iter().map(crate::bridge::bankcard::SavedAccount::from_json).collect())
    }

    /// Lưu tài khoản (body: kind, convId, threadType, bin, bankName, account, holder, amount, purpose, vietqr,
    /// qrImage, logo, label, msgId, cliMsgId).
    pub fn wallet_save(&self, body: Value) -> ApiResult<Value> {
        read_json(self.inner.agent.post(&self.root_endpoint("wallet")).timeout(REQUEST_TIMEOUT).send_json(body))
    }

    pub fn wallet_delete(&self, id: i64) -> ApiResult<Value> {
        read_json(self.inner.agent.delete(&self.root_endpoint(&format!("wallet/{id}"))).timeout(REQUEST_TIMEOUT).call())
    }

    /// Kênh này đang đăng nhập (cửa sổ chính báo qua [`set_signed_in`]).
    pub fn is_signed_in(&self) -> bool {
        signed_in().lock().unwrap()[self.kind().index()].is_some()
    }

    /// GET /info → hồ sơ Zalo của CHÍNH tài khoản đang đăng nhập: `data.profile` {displayName, avatar,
    /// phoneNumber, username, sdob, status, bizPkg…}.
    pub fn account_info(&self) -> ApiResult<Value> {
        self.get_json("info")
    }

    /// Id của chính mình (dài + ngắn) và tên hiển thị.
    pub fn me(&self) -> ApiResult<Value> {
        self.get_json("me")
    }

    pub fn scheduled_messages(&self) -> ApiResult<Value> {
        self.get_json("scheduled")
    }

    /// Hẹn giờ gửi tin `text` (+ file `attachments`) vào `thread_id` lúc `send_at` (ms).
    pub fn schedule_message(
        &self,
        thread_id: &str,
        ty: ThreadType,
        text: &str,
        attachments: &[String],
        send_at: i64,
    ) -> ApiResult<Value> {
        let mut body = json!({
            "threadId": thread_id,
            "type": if ty == ThreadType::Group { "group" } else { "user" },
            "sendAt": send_at,
        });
        if !text.trim().is_empty() {
            body["message"] = json!(text);
        }
        if !attachments.is_empty() {
            body["attachments"] = json!(attachments);
        }
        self.post_json("scheduled", body)
    }

    pub fn delete_scheduled(&self, id: i64) -> ApiResult<Value> {
        self.send_json_verb("DELETE", &format!("scheduled/{id}"), json!({}))
    }

    /// Đổi giờ gửi; `send_at` = 0 → gửi ngay (cũng dùng để thử lại tin lỗi).
    pub fn reschedule(&self, id: i64, send_at: i64) -> ApiResult<Value> {
        let body = if send_at > 0 { json!({ "sendAt": send_at }) } else { json!({}) };
        self.send_json_verb("PATCH", &format!("scheduled/{id}"), body)
    }

    pub fn friend_requests(&self) -> ApiResult<Value> {
        self.get_json("friend-requests")
    }

    /// `accept` = true chấp nhận, false từ chối.
    /// `name`/`avatar` của người gửi lời mời → server ghi luôn vào danh bạ khi chấp nhận.
    pub fn answer_friend_request(&self, user_id: &str, accept: bool, name: &str, avatar: &str) -> ApiResult<Value> {
        self.post_json(
            &format!("friend-requests/{user_id}/{}", if accept { "accept" } else { "reject" }),
            json!({ "name": name, "avatar": avatar }),
        )
    }

    // ---- Đồng bộ tin cũ từ điện thoại (SSE) ----------------------------------------

    /// POST /sync-messages — stream SSE: `progress` (message), `done` (convs,msgs), `error`.
    /// Trả receiver sự kiện + cờ huỷ. `timeout_ms` <= 0 → mặc định server.
    pub fn sync_messages(&self, timeout_ms: i64) -> (UnboundedReceiver<SyncEvent>, CancelFlag) {
        let (tx, rx) = unbounded();
        let cancel = CancelFlag::default();
        let flag = cancel.clone();
        let this = self.clone();
        std::thread::spawn(move || {
            let mut body = json!({});
            if timeout_ms > 0 {
                body["timeoutMs"] = json!(timeout_ms);
            }
            let resp = this
                .inner
                .agent
                .post(&this.endpoint("sync-messages"))
                .set("Accept", "text/event-stream")
                .send_json(body);
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    if !flag.is_cancelled() {
                        let _ = tx.unbounded_send(SyncEvent::Error(to_api_error(e).message));
                    }
                    return;
                }
            };
            let result = read_sse(resp, |ev, data| {
                if flag.is_cancelled() {
                    return false;
                }
                let sent = match ev {
                    "progress" => tx.unbounded_send(SyncEvent::Progress(jstr(data, "message"))),
                    "done" => tx.unbounded_send(SyncEvent::Done {
                        conversations: data.get("conversations").and_then(Value::as_i64).unwrap_or(0),
                        messages: data.get("messages").and_then(Value::as_i64).unwrap_or(0),
                    }),
                    "error" => tx.unbounded_send(SyncEvent::Error({ let m = jstr(data, "message"); if m.is_empty() { jstr(data, "error") } else { m } })),
                    _ => Ok(()),
                };
                sent.is_ok()
            });
            if let Err(e) = result {
                if !flag.is_cancelled() {
                    let _ = tx.unbounded_send(SyncEvent::Error(e.to_string()));
                }
            }
        });
        (rx, cancel)
    }

    // ---- Realtime (SSE) ------------------------------------------------------------

    /// GET /events — mở stream SSE trên thread riêng, đẩy `ServerEvent` qua channel trả về.
    /// Tự reconnect với backoff khi rớt (server restart / blip mạng) cho tới khi `stop_event_stream`
    /// (hoặc receiver bị drop). Lần có dữ liệu lại sau khi rớt → phát `Reconnected` để UI reconcile.
    pub fn start_event_stream(&self) -> UnboundedReceiver<ServerEvent> {
        let (tx, rx) = unbounded();
        let generation = self.inner.event_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let this = self.clone();
        std::thread::spawn(move || this.run_event_stream(generation, tx));
        rx
    }

    /// Chủ động dừng stream realtime → không auto-reconnect nữa.
    pub fn stop_event_stream(&self) {
        self.inner.event_gen.fetch_add(1, Ordering::SeqCst);
    }

    fn run_event_stream(&self, generation: u64, tx: UnboundedSender<ServerEvent>) {
        let alive = |this: &ZcaClient| this.inner.event_gen.load(Ordering::SeqCst) == generation;
        let mut retry_ms: u64 = 1000;
        let mut reconnecting = false;
        while alive(self) {
            let resp = self.inner.agent.get(&self.endpoint("events")).set("Accept", "text/event-stream").call();
            if let Ok(resp) = resp {
                if tx.unbounded_send(ServerEvent::StateChanged(true)).is_err() {
                    return;
                }
                let mut saw_data = false;
                let _ = read_sse(resp, |ev, data| {
                    if !alive(self) {
                        return false;
                    }
                    let mut ok = true;
                    if !saw_data {
                        saw_data = true;
                        retry_ms = 1000; // kết nối khoẻ → reset backoff
                        if reconnecting {
                            ok &= tx.unbounded_send(ServerEvent::Reconnected).is_ok(); // bù tin đã lỡ
                        }
                    }
                    let event = match ev {
                        "message" => Some(ServerEvent::Message(self.tag(Message::from_json(data)))),
                        "edited" => Some(ServerEvent::Edited(self.tag(Message::from_json(data)))),
                        "directory" => Some(ServerEvent::Directory(data.clone())),
                        "undo" => Some(ServerEvent::Undo {
                            conv_id: jstr(data, "convId"),
                            cli_msg_id: jstr(data, "cliMsgId"),
                            msg_id: jstr(data, "msgId"),
                        }),
                        "reaction" => Some(ServerEvent::Reaction {
                            conv_id: jstr(data, "convId"),
                            msg_id: jstr(data, "msgId"),
                            cli_msg_id: jstr(data, "cliMsgId"),
                            reactions: Reaction::list(data),
                        }),
                        "unread" => Some(ServerEvent::Unread(
                            jarr(data, "items").iter().map(|i| (jstr(i, "convId"), super::types::jnum(i, "unread"))).collect(),
                        )),
                        "mute" => Some(ServerEvent::Mute(jstr(data, "convId"), super::types::jnum(data, "mutedUntil"))),
                        "pin_changed" => Some(ServerEvent::PinChanged),
                        "pinned_messages" => Some(ServerEvent::PinnedMessagesChanged(jstr(data, "convId"))),
                        "seen" => Some(ServerEvent::Seen(jstr(data, "convId"))),
                        "secure_folder_changed" => Some(ServerEvent::SecureFolderChanged),
                        "friendship" => Some(ServerEvent::Friendship {
                            ids: data
                                .get("ids")
                                .and_then(Value::as_array)
                                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                                .unwrap_or_default(),
                            is_friend: data.get("isFriend").and_then(Value::as_bool).unwrap_or(false),
                        }),
                        "upload_progress" => Some(ServerEvent::UploadProgress {
                            upload_id: jstr(data, "uploadId"),
                            sent: data.get("sent").and_then(Value::as_u64).unwrap_or(0),
                            total: data.get("total").and_then(Value::as_u64).unwrap_or(0),
                        }),
                        "media_saved" => {
                            super::local_media::register(data, data.get("content").unwrap_or(&Value::Null));
                            Some(ServerEvent::MediaSaved { conv_id: jstr(data, "threadId") })
                        }
                        // Server vừa backfill xong (vd sau khi socket Zalo chết rồi reconnect) → UI nạp lại.
                        "resync" => Some(ServerEvent::Reconnected),
                        _ => None,
                    };
                    if let Some(event) = event {
                        ok &= tx.unbounded_send(event).is_ok();
                    }
                    ok
                });
                if tx.unbounded_send(ServerEvent::StateChanged(false)).is_err() {
                    return;
                }
            }
            if !alive(self) || tx.is_closed() {
                return;
            }
            // Auto-reconnect với backoff tăng dần (tối đa 30s).
            reconnecting = true;
            std::thread::sleep(Duration::from_millis(retry_ms));
            retry_ms = (retry_ms * 2).min(30_000);
        }
    }
}

/// Client các kênh đang đăng nhập (theo `AccountKind::index`) — để kênh này mượn kho ảnh động của kênh khác.
fn signed_in() -> &'static std::sync::Mutex<[Option<ZcaClient>; 3]> {
    static S: std::sync::Mutex<[Option<ZcaClient>; 3]> = std::sync::Mutex::new([None, None, None]);
    &S
}

fn wallet_client() -> &'static std::sync::OnceLock<ZcaClient> {
    static W: std::sync::OnceLock<ZcaClient> = std::sync::OnceLock::new();
    &W
}

/// Cửa sổ chính báo một kênh vừa đăng nhập / đăng xuất.
pub fn set_signed_in(client: &ZcaClient, on: bool) {
    signed_in().lock().unwrap()[client.kind().index()] = on.then(|| client.clone());
}

/// Tải bytes của một URL bất kỳ (ảnh/avatar/file) — có RETRY vì khi mở room hàng loạt ảnh tải đồng
/// thời, một số request lẻ bị reset/timeout. Trả None nếu hết lượt vẫn lỗi / body rỗng.
fn gif_search_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<GifInfo>>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<GifInfo>>>> =
        std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// Percent-encode một giá trị query (giữ nguyên ký tự an toàn RFC 3986).
fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn fetch_bytes(url: &str, retries: u32) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::sync::OnceLock;
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(10)).timeout(Duration::from_secs(120)).build()
    });
    for attempt in 0..=retries {
        if let Ok(resp) = agent.get(url).call() {
            let mut buf = Vec::new();
            if resp.into_reader().take(256 * 1024 * 1024).read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                return Some(buf);
            }
        }
        if attempt < retries {
            std::thread::sleep(Duration::from_millis(400));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_block_parsing() {
        let (ev, data) = parse_sse_block("event: qrcode\ndata: {\"qrCode\":\"abc\"}").unwrap();
        assert_eq!(ev, "qrcode");
        assert_eq!(jstr(&data, "qrCode"), "abc");
        assert!(parse_sse_block("event: ping").is_none());
        assert!(parse_sse_block("data: not-json").is_none());
    }

    #[test]
    fn query_encoding() {
        assert_eq!(url_encode("a b&c=1"), "a%20b%26c%3D1");
        assert_eq!(url_encode("2066197262842869307"), "2066197262842869307");
    }
}

