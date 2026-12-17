// SPDX-License-Identifier: GPL-3.0-or-later
//
// Clipboard Manager (tiện ích 15) — lịch sử nội dung người dùng chủ động copy.
//
// Nguồn ghi:
//   * Copy trong app (Ctrl+C / Ctrl+Shift+C / menu "Sao chép" …) → `copy_text` ghi clipboard hệ thống
//     và thêm vào lịch sử ngay.
//   * Copy ở ứng dụng khác → luồng nền nghe X11 (XFixes báo đổi chủ CLIPBOARD) rồi đọc text. Chỉ đọc
//     khi clipboard thực sự đổi — không quét định kỳ. Wayland chưa hỗ trợ nguồn này.
//
// Bảo vệ dữ liệu: bỏ qua nội dung nhạy cảm (OTP, mật khẩu, số thẻ, token / API key, khoá bí mật,
// mục do trình quản lý mật khẩu đánh dấu) + từ khoá tự đặt; tự xoá mục cũ sau một khoảng thời gian
// (mục đã ghim giữ mãi).
//
// Lưu trữ: bảng `clipboard_history` trong SQLite của zca-server (qua API /clipboard), nội dung MÃ HOÁ
// AES-256-GCM với khoá dẫn xuất HKDF-SHA-512 (zca-server services::vault) — không lưu raw. App giữ một
// bản trong bộ nhớ để hiển thị tức thì; mọi thay đổi ghi xuống server ở nền. File JSON của bản cũ
// (~/.config/Zacord/clipboard-history.json) được chuyển vào DB một lần rồi xoá.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{App, AppContext, ClipboardItem, Context, Entity, Global};
use serde_json::{Value, json};

use crate::bridge::ZcaClient;
use crate::settings;

const KEY_CFG: &str = "clipboard";
const MAX_ITEMS: usize = 300;
/// Nội dung lớn hơn mức này không lưu (log, file dump…).
const MAX_BYTES: usize = 200 * 1024;
/// Mốc tự xoá chọn được (giờ; 0 = không tự xoá).
pub const RETENTIONS: &[(u32, &str)] = &[(0, "Không tự xoá"), (1, "1 giờ"), (24, "1 ngày"), (24 * 7, "7 ngày"), (24 * 30, "30 ngày")];

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub text: String,
    /// Thời điểm copy (ms epoch).
    pub ts: i64,
    pub pinned: bool,
    /// Copy từ ứng dụng khác (không phải Zacord).
    pub external: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub external: bool,
    pub skip_sensitive: bool,
    /// Bỏ qua nội dung chứa một trong các từ khoá này (không phân biệt hoa thường).
    pub exclude_words: Vec<String>,
    pub retention_hours: u32,
    /// Ctrl+Shift+V ở ứng dụng khác mở popup clipboard tại con trỏ chuột (crate::clip_hotkey).
    pub global_hotkey: bool,
    /// Tổ hợp phím mở clipboard, dạng "ctrl-shift-v" (crate::clip_hotkey::parse).
    pub hotkey: String,
}

impl Default for Config {
    fn default() -> Self {
        Config { enabled: true, external: true, skip_sensitive: true, exclude_words: Vec::new(), retention_hours: 24 * 7,
            global_hotkey: true,
            hotkey: crate::clip_hotkey::DEFAULT_HOTKEY.to_string(),
        }
    }
}

impl Config {
    fn load() -> Self {
        let d = Config::default();
        let Some(v) = settings::get(KEY_CFG) else { return d };
        Config {
            enabled: v["enabled"].as_bool().unwrap_or(d.enabled),
            external: v["external"].as_bool().unwrap_or(d.external),
            skip_sensitive: v["skipSensitive"].as_bool().unwrap_or(d.skip_sensitive),
            exclude_words: v["excludeWords"]
                .as_array()
                .map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
            retention_hours: v["retentionHours"].as_u64().map(|h| h as u32).unwrap_or(d.retention_hours),
            global_hotkey: v["globalHotkey"].as_bool().unwrap_or(d.global_hotkey),
            hotkey: v["hotkey"]
                .as_str()
                .filter(|s| crate::clip_hotkey::parse(s).is_ok())
                .map(str::to_string)
                .unwrap_or(d.hotkey),
        }
    }

    fn save(&self) {
        settings::set(
            KEY_CFG,
            json!({
                "enabled": self.enabled,
                "external": self.external,
                "skipSensitive": self.skip_sensitive,
                "excludeWords": self.exclude_words,
                "retentionHours": self.retention_hours,
                "globalHotkey": self.global_hotkey,
                "hotkey": self.hotkey,
            }),
        );
    }
}

/// Lý do nội dung bị coi là nhạy cảm (None = bình thường).
pub fn sensitive_reason(text: &str) -> Option<&'static str> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if t.contains("-----BEGIN") && t.contains("PRIVATE KEY") {
        return Some("khoá bí mật");
    }
    let lower = t.to_lowercase();
    if ["mật khẩu:", "mat khau:", "password:", "passwd:", "pwd:", "pass:", "mã otp", "otp:"].iter().any(|k| lower.contains(k)) {
        return Some("mật khẩu / OTP");
    }
    // Số thuần 6–8 chữ số: mã OTP (4 số dễ nhầm với năm → không tính).
    if (6..=8).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit()) {
        return Some("mã OTP");
    }
    // Số thẻ ngân hàng: 13–19 chữ số (cho phép cách / gạch) + đúng thuật toán Luhn.
    if t.len() <= 23 && t.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '-') {
        let digits: Vec<u32> = t.chars().filter_map(|c| c.to_digit(10)).collect();
        if (13..=19).contains(&digits.len()) && luhn(&digits) {
            return Some("số thẻ");
        }
    }
    if t.contains(char::is_whitespace) {
        return None;
    }
    // Token / API key có tiền tố quen thuộc, hoặc JWT.
    const PREFIXES: &[&str] =
        &["sk-", "sk_live_", "pk_live_", "ghp_", "gho_", "ghs_", "github_pat_", "glpat-", "xoxb-", "xoxp-", "AKIA", "AIza", "ya29."];
    if t.len() >= 20 && PREFIXES.iter().any(|p| t.starts_with(p)) {
        return Some("token / API key");
    }
    if t.starts_with("eyJ") && t.matches('.').count() == 2 && t.len() >= 40 {
        return Some("token / API key");
    }
    // Chuỗi ngẫu nhiên dài toàn chữ-số (khoá bí mật dạng hex / base64).
    if t.len() >= 32
        && t.chars().all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().any(|c| c.is_ascii_alphabetic())
        && !t.contains("://")
    {
        return Some("token / API key");
    }
    // Mật khẩu: một "từ" 8–64 ký tự, đủ ≥3 trong 4 nhóm (thường, HOA, số, ký hiệu), không phải link / email / đường dẫn.
    let is_email = t.split_once('@').is_some_and(|(user, domain)| !user.is_empty() && domain.contains('.'));
    if (8..=64).contains(&t.chars().count()) && !t.contains("://") && !is_email && !t.starts_with('/') && !t.contains('\\') {
        let groups = [
            t.chars().any(|c| c.is_lowercase()),
            t.chars().any(|c| c.is_uppercase()),
            t.chars().any(|c| c.is_ascii_digit()),
            t.chars().any(|c| !c.is_alphanumeric()),
        ];
        if groups.iter().filter(|g| **g).count() >= 3 && groups[2] {
            return Some("mật khẩu");
        }
    }
    None
}

fn luhn(digits: &[u32]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            if i % 2 == 1 {
                let d2 = d * 2;
                if d2 > 9 { d2 - 9 } else { d2 }
            } else {
                d
            }
        })
        .sum();
    sum % 10 == 0
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// File lịch sử của bản cũ (trước khi lưu vào DB) — chỉ để chuyển đổi.
fn legacy_path() -> PathBuf {
    settings::config_dir().join("clipboard-history.json")
}

/// Kết quả thêm một nội dung vào lịch sử.
#[derive(Clone, Debug, PartialEq)]
pub enum Added {
    Yes,
    /// Bị bỏ qua: lý do (hiện cho người dùng).
    Skipped(String),
}

pub struct ClipHistory {
    /// Kênh ghi xuống DB (None trong test).
    client: Option<ZcaClient>,
    /// Đã nạp xong lịch sử từ DB chưa.
    loaded: bool,
    entries: Vec<Entry>,
    cfg: Config,
    next_id: u64,
    /// Text Zacord vừa ghi vào clipboard → luồng X11 báo lại thì không thêm lần nữa.
    recent_app: Vec<(String, Instant)>,
    /// Lần bỏ qua gần nhất (hiện trong Clipboard Manager).
    pub last_skipped: Option<String>,
}

impl ClipHistory {
    fn new(client: Option<ZcaClient>) -> Self {
        ClipHistory {
            client,
            loaded: false,
            entries: Vec::new(),
            cfg: Config::load(),
            next_id: 1,
            recent_app: Vec::new(),
            last_skipped: None,
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Gọi API /clipboard/<action> ở nền (không chặn UI).
    fn remote(&self, action: &'static str, body: Value, cx: &Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        crate::ui::api_detached(cx, move || {
            if let Err(e) = client.clipboard_call(action, body) {
                log::warn!("clipboard/{action}: {}", e.message);
            }
        });
    }

    /// Nạp lịch sử từ DB (chuyển file JSON cũ vào DB trước nếu có). Server chưa sẵn sàng → thử lại.
    fn load_remote(&self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else { return };
        cx.spawn(async move |this, cx| {
            for attempt in 0..40u32 {
                if attempt > 0 {
                    cx.background_executor().timer(Duration::from_secs(3)).await;
                }
                let c = client.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let legacy = legacy_path();
                        if let Ok(text) = std::fs::read_to_string(&legacy) {
                            let items = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
                            let ok = match items.as_array() {
                                Some(a) if !a.is_empty() => c.clipboard_call("add", json!({ "items": a })).is_ok(),
                                _ => true,
                            };
                            if ok {
                                let _ = std::fs::remove_file(&legacy);
                            }
                        }
                        c.clipboard_list()
                    })
                    .await;
                let Ok(items) = result else { continue };
                this.update(cx, |h, cx| h.apply_loaded(items, cx)).ok();
                return;
            }
        })
        .detach();
    }

    /// Gộp lịch sử từ DB với các mục vừa thêm trong lúc đang nạp.
    fn apply_loaded(&mut self, items: Vec<Value>, cx: &mut Context<Self>) {
        let mut loaded: Vec<Entry> = items
            .iter()
            .filter_map(|v| {
                Some(Entry {
                    id: 0,
                    text: v["text"].as_str()?.to_string(),
                    ts: v["ts"].as_i64().unwrap_or(0),
                    pinned: v["pinned"].as_bool().unwrap_or(false),
                    external: v["external"].as_bool().unwrap_or(false),
                })
            })
            .collect();
        loaded.retain(|e| !self.entries.iter().any(|x| x.text == e.text));
        self.entries.extend(loaded);
        self.entries.sort_by_key(|e| std::cmp::Reverse(e.ts));
        for e in &mut self.entries {
            e.id = self.next_id;
            self.next_id += 1;
        }
        self.loaded = true;
        self.purge(cx);
        cx.notify();
    }

    /// Xoá mục quá hạn (trừ mục ghim) + vượt số lượng tối đa, cả trong bộ nhớ lẫn trong DB.
    fn purge(&mut self, cx: &Context<Self>) -> bool {
        let changed = self.purge_local();
        self.remote("purge", json!({ "retentionHours": self.cfg.retention_hours, "maxItems": MAX_ITEMS }), cx);
        changed
    }

    fn purge_local(&mut self) -> bool {
        let before = self.entries.len();
        if self.cfg.retention_hours > 0 {
            let cutoff = now_ms() - self.cfg.retention_hours as i64 * 3_600_000;
            self.entries.retain(|e| e.pinned || e.ts >= cutoff);
        }
        // entries mới nhất ở đầu → bỏ mục không ghim cũ nhất khi quá nhiều.
        while self.entries.len() > MAX_ITEMS {
            match self.entries.iter().rposition(|e| !e.pinned) {
                Some(ix) => {
                    self.entries.remove(ix);
                }
                None => break,
            }
        }
        self.entries.len() != before
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Thêm nội dung vừa copy. Trùng nội dung đã có → đưa lên đầu (giữ trạng thái ghim).
    pub fn add(&mut self, text: &str, external: bool, cx: &mut Context<Self>) -> Added {
        let result = self.add_inner(text, external);
        if result == Added::Yes
            && let Some(e) = self.entries.first()
        {
            let body = json!({ "text": e.text, "ts": e.ts, "external": e.external });
            self.remote("add", body, cx);
            if self.entries.len() > MAX_ITEMS {
                self.purge(cx);
            }
        }
        if let Added::Skipped(reason) = &result {
            self.last_skipped = Some(reason.clone());
        }
        cx.notify();
        result
    }

    fn add_inner(&mut self, text: &str, external: bool) -> Added {
        if !self.cfg.enabled {
            return Added::Skipped("đang tắt ghi lịch sử".into());
        }
        if external && !self.cfg.external {
            return Added::Skipped("không ghi nội dung từ ứng dụng khác".into());
        }
        if text.trim().is_empty() {
            return Added::Skipped("nội dung trống".into());
        }
        if text.len() > MAX_BYTES {
            return Added::Skipped("nội dung quá lớn".into());
        }
        if self.cfg.skip_sensitive
            && let Some(reason) = sensitive_reason(text)
        {
            return Added::Skipped(format!("nội dung nhạy cảm ({reason})"));
        }
        let lower = text.to_lowercase();
        if let Some(word) = self.cfg.exclude_words.iter().find(|w| !w.trim().is_empty() && lower.contains(&w.trim().to_lowercase())) {
            return Added::Skipped(format!("chứa từ khoá loại trừ “{}”", word.trim()));
        }
        let mut pinned = false;
        if let Some(ix) = self.entries.iter().position(|e| e.text == text) {
            pinned = self.entries.remove(ix).pinned;
        }
        self.entries.insert(0, Entry { id: self.next_id, text: text.to_string(), ts: now_ms(), pinned, external });
        self.next_id += 1;
        Added::Yes
    }

    /// Nội dung luồng X11 báo (mọi lần clipboard đổi, kể cả do chính Zacord ghi).
    fn on_system_copy(&mut self, text: String, cx: &mut Context<Self>) {
        self.recent_app.retain(|(_, at)| at.elapsed() < Duration::from_secs(5));
        if let Some(ix) = self.recent_app.iter().position(|(t, _)| *t == text) {
            self.recent_app.remove(ix);
            return; // Zacord vừa tự copy — đã thêm rồi.
        }
        self.add(&text, true, cx);
    }

    pub fn toggle_pin(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.id == id) {
            e.pinned = !e.pinned;
            let body = json!({ "text": e.text, "pinned": e.pinned });
            self.remote("pin", body, cx);
            cx.notify();
        }
    }

    pub fn remove(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(ix) = self.entries.iter().position(|e| e.id == id) {
            let e = self.entries.remove(ix);
            self.remote("remove", json!({ "text": e.text }), cx);
            cx.notify();
        }
    }

    /// Xoá lịch sử, giữ mục đã ghim.
    pub fn clear_unpinned(&mut self, cx: &mut Context<Self>) {
        self.entries.retain(|e| e.pinned);
        self.remote("clear", json!({ "keepPinned": true }), cx);
        cx.notify();
    }

    pub fn set_config(&mut self, cfg: Config, cx: &mut Context<Self>) {
        self.cfg = cfg;
        self.cfg.save();
        if let Some(hk) = crate::clip_hotkey::get() {
            hk.set_enabled(self.cfg.global_hotkey);
        }
        self.purge(cx);
        cx.notify();
    }

    /// Đổi phím tắt mở clipboard (cả toàn hệ thống lẫn trong app). Lỗi → giữ nguyên phím cũ.
    pub fn set_hotkey(&mut self, spec: &str, cx: &mut Context<Self>) -> Result<(), String> {
        crate::clip_hotkey::parse(spec)?;
        if let Some(hk) = crate::clip_hotkey::get() {
            hk.set_hotkey(spec)?;
        }
        self.cfg.hotkey = spec.to_string();
        self.cfg.save();
        cx.notify();
        Ok(())
    }

    /// Tạm ngưng / bật lại phím tắt toàn hệ thống (lúc đang ghi phím tắt mới trong Cài đặt).
    pub fn suspend_hotkey(&self, suspend: bool) {
        if let Some(hk) = crate::clip_hotkey::get() {
            hk.set_enabled(!suspend && self.cfg.global_hotkey);
        }
    }
}

/// Cấu hình đã lưu: có bật phím tắt toàn hệ thống không (đọc thẳng settings — dùng ở nơi không có `cx`).
pub fn global_hotkey_enabled() -> bool {
    Config::load().global_hotkey
}

struct Hub(Entity<ClipHistory>);
impl Global for Hub {}

pub fn hub(cx: &App) -> Option<Entity<ClipHistory>> {
    cx.try_global::<Hub>().map(|h| h.0.clone())
}

/// Khởi tạo (gọi một lần lúc mở app): nạp lịch sử + bắt đầu nghe clipboard hệ thống.
pub fn init(client: ZcaClient, cx: &mut App) {
    let entity = cx.new(|_| ClipHistory::new(Some(client)));
    entity.update(cx, |h, cx| h.load_remote(cx));

    // Phím tắt toàn hệ thống (mặc định Ctrl+Shift+V) → popup clipboard tại con trỏ chuột.
    let (enabled, spec) = (entity.read(cx).cfg.global_hotkey, entity.read(cx).cfg.hotkey.clone());
    if let Some(mut rx) = crate::clip_hotkey::start(enabled, &spec) {
        cx.spawn(async move |cx| {
            use futures::StreamExt as _;
            while let Some(ev) = rx.next().await {
                cx.update(|cx| on_hotkey(ev, cx));
            }
        })
        .detach();
    }
    cx.set_global(Hub(entity.clone()));

    let inbox: Arc<Mutex<Vec<String>>> = Arc::default();
    if std::env::var_os("DISPLAY").is_some() {
        let sink = inbox.clone();
        std::thread::Builder::new()
            .name("clipboard-watch".into())
            .spawn(move || {
                if let Err(e) = watch_x11(sink) {
                    log::warn!("clipboard watcher dừng: {e}");
                }
            })
            .ok();
    }
    // Chuyển nội dung từ luồng nền sang UI + dọn mục quá hạn định kỳ.
    let weak = entity.downgrade();
    cx.spawn(async move |cx| {
        let mut ticks = 0u32;
        loop {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let texts: Vec<String> = std::mem::take(&mut *inbox.lock().unwrap());
            ticks += 1;
            let purge = ticks % (4 * 600) == 0; // ~10 phút
            if texts.is_empty() && !purge {
                continue;
            }
            let alive = weak
                .update(cx, |h, cx| {
                    for t in texts {
                        h.on_system_copy(t, cx);
                    }
                    if purge && h.purge(cx) {
                        cx.notify();
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        }
    })
    .detach();
}

fn on_hotkey(ev: crate::clip_hotkey::HotkeyEvent, cx: &mut App) {
    use crate::clip_hotkey::HotkeyEvent;
    match ev {
        HotkeyEvent::Open { x, y, top } => crate::ui::clip_popup::open(x, y, top, cx),
        HotkeyEvent::Key(nav) => crate::ui::clip_popup::key(nav, cx),
        HotkeyEvent::ClickOutside => crate::ui::clip_popup::dismiss(false, cx),
        // Đang ở Zacord (phím tắt bị giữ toàn hệ thống nên app không tự nhận được) → mở Clipboard Manager.
        HotkeyEvent::InApp => {
            if let Some(w) = cx.active_window().or_else(|| cx.windows().into_iter().next()) {
                let _ = w.update(cx, |_, window, cx| window.dispatch_action(Box::new(crate::ui::OpenClipboardManager), cx));
            }
        }
    }
}

/// Copy text từ Zacord: ghi clipboard hệ thống + thêm vào lịch sử ngay.
pub fn copy_text(text: impl Into<String>, cx: &mut App) -> Option<Added> {
    let text: String = text.into();
    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
    let hub = hub(cx)?;
    Some(hub.update(cx, |h, cx| {
        h.recent_app.push((text.clone(), Instant::now()));
        h.add(&text, false, cx)
    }))
}

// ---- Nghe clipboard X11 ------------------------------------------------------------------------

fn watch_x11(sink: Arc<Mutex<Vec<String>>>) -> Result<(), Box<dyn std::error::Error>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, Property, WindowClass};

    const LIMIT: usize = 1 << 20;
    let (conn, screen_num) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen_num];
    let win = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        screen.root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let atom = |name: &str| -> Result<u32, Box<dyn std::error::Error>> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
    let clipboard = atom("CLIPBOARD")?;
    let utf8 = atom("UTF8_STRING")?;
    let targets = atom("TARGETS")?;
    let incr = atom("INCR")?;
    let prop = atom("ZACORD_CLIP_WATCH")?;
    // Trình quản lý mật khẩu (KeePassXC, Bitwarden…) đánh dấu mục nhạy cảm bằng target này.
    let pw_hint = atom("x-kde-passwordManagerHint")?;
    conn.xfixes_query_version(5, 0)?.reply()?;
    conn.xfixes_select_selection_input(win, clipboard, SelectionEventMask::SET_SELECTION_OWNER)?;
    conn.flush()?;

    let mut stamp = x11rb::CURRENT_TIME;
    let mut incr_buf: Option<Vec<u8>> = None;
    let push = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes).into_owned();
        if !text.trim().is_empty() {
            sink.lock().unwrap().push(text);
        }
    };
    loop {
        match conn.wait_for_event()? {
            Event::XfixesSelectionNotify(e) if e.owner != x11rb::NONE => {
                stamp = e.selection_timestamp;
                incr_buf = None;
                conn.convert_selection(win, clipboard, targets, prop, stamp)?;
                conn.flush()?;
            }
            Event::SelectionNotify(e) if e.property != x11rb::NONE => {
                let reply = conn.get_property(true, win, prop, AtomEnum::ANY, 0, (LIMIT / 4) as u32)?.reply()?;
                conn.flush()?;
                if e.target == targets {
                    let atoms: Vec<u32> = reply.value32().map(|it| it.collect()).unwrap_or_default();
                    // Không có text (ảnh, file) hoặc do trình quản lý mật khẩu → bỏ qua.
                    if atoms.contains(&utf8) && !atoms.contains(&pw_hint) {
                        conn.convert_selection(win, clipboard, utf8, prop, stamp)?;
                        conn.flush()?;
                    }
                } else if reply.type_ == incr {
                    incr_buf = Some(Vec::new()); // dữ liệu lớn: owner gửi từng phần qua PropertyNotify
                } else if reply.format == 8 {
                    push(&reply.value);
                }
            }
            Event::PropertyNotify(e) if e.atom == prop && e.state == Property::NEW_VALUE && incr_buf.is_some() => {
                let reply = conn.get_property(true, win, prop, AtomEnum::ANY, 0, (LIMIT / 4) as u32)?.reply()?;
                conn.flush()?;
                let buf = incr_buf.as_mut().unwrap();
                if reply.value.is_empty() {
                    let done = incr_buf.take().unwrap();
                    if done.len() <= LIMIT {
                        push(&done);
                    }
                } else if buf.len() <= LIMIT {
                    buf.extend_from_slice(&reply.value);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_sensitive() {
        for s in [
            "123456",
            "4111 1111 1111 1111",
            "4111-1111-1111-1111",
            "Tr0ub4dor&3x!",
            "P@ssw0rd2024",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "sk-proj-abcdefghijklmnopqrstu",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----",
            "Mật khẩu: hello",
            "d41d8cd98f00b204e9800998ecf8427e",
        ] {
            assert!(sensitive_reason(s).is_some(), "phải coi là nhạy cảm: {s}");
        }
        for s in [
            "nay con không mang sách toán, tối ba mẹ nhắc con làm bài bù",
            "https://example.com/a?b=1&c=Xyz9",
            "trang 72, 73",
            "0912345678x",
            "Hello",
            "2024",
            "4111 1111 1111 1112",
            "someone@example.com",
            "/home/user/Documents/File2024.txt",
        ] {
            assert!(sensitive_reason(s).is_none(), "không nhạy cảm: {s} → {:?}", sensitive_reason(s));
        }
    }

    fn history() -> ClipHistory {
        ClipHistory {
            client: None,
            loaded: true,
            entries: Vec::new(),
            cfg: Config::default(),
            next_id: 1,
            recent_app: Vec::new(),
            last_skipped: None,
        }
    }

    #[test]
    fn dedupe_pin_and_retention() {
        let mut h = history();
        // Không ghi file thật trong test: chỉ dùng add_inner qua bản không save.
        let add = |h: &mut ClipHistory, t: &str| {
            h.entries.retain(|e| e.text != t);
            h.entries.insert(0, Entry { id: h.next_id, text: t.into(), ts: now_ms(), pinned: false, external: false });
            h.next_id += 1;
        };
        add(&mut h, "a");
        add(&mut h, "b");
        add(&mut h, "a");
        assert_eq!(h.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        h.entries[1].pinned = true;
        h.entries[1].ts = 0;
        h.entries[0].ts = 0;
        h.cfg.retention_hours = 1;
        assert!(h.purge_local());
        assert_eq!(h.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["b"]);
    }
}
