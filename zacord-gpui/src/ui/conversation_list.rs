// SPDX-License-Identifier: GPL-3.0-or-later
//
// ConversationList — sidebar: danh sách hội thoại (DM/nhóm) kiểu Discord — mỗi dòng có avatar +
// tên thật + preview + thời gian + badge chưa đọc; hội thoại GHIM nổi lên đầu. Dưới cùng là user
// panel. Phát `ConvListEvent` khi chọn hội thoại / bấm "Bạn bè" / bánh răng.
//
// Chuột phải một dòng → menu ngữ cảnh kiểu Discord: Đánh dấu đã đọc, Ghim, Ưa thích, Hồ sơ, Ghi chú
// (chỉ mình thấy), Biệt danh, Đóng trò chuyện, Mời vào nhóm ›, Xoá bạn, Chặn, Tắt âm ›.
// Ưa thích / ghi chú / đóng trò chuyện là trạng thái LOCAL (settings); biệt danh, tắt âm, xoá bạn,
// chặn, mời vào nhóm gọi API Zalo qua zca-server.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{Datelike, Local, TimeZone, Timelike};
use gpui::{
    AnyElement, Context, Div, Edges, EventEmitter, FontWeight, MouseButton, MouseDownEvent, Pixels, Point,
    SharedString, Stateful, UniformListScrollHandle, Window, anchored, deferred, div, prelude::*, px, relative, rgb,
    uniform_list,
};
use serde_json::{Map, Value};

use crate::bridge::{AccountKind, Conversation, Message, ThreadType, VaultStatus, ZcaClient, parse_content};
use crate::ui::secure_vault::{VaultDialog, VaultMode, VaultOutcome};
use crate::settings;
use crate::theme;
use crate::ui::chat_folders::{self, CatalogItem, ChatFolder, ConvFacts};
use crate::ui::message_dialogs::{ConfirmDialog, Confirmed, PromptDialog, PromptResult};
use crate::ui::{self, icons, images};

#[derive(Clone, Debug)]
pub enum ConvListEvent {
    /// Chọn một hội thoại: id, loại, tiêu đề + số chưa đọc + mốc đã đọc (để dựng vạch MỚI).
    Selected {
        thread_id: String,
        ty: ThreadType,
        title: String,
        unread: i64,
        #[allow(dead_code)] // mốc đã đọc: giữ như bản Qt (vạch MỚI hiện dựng theo số chưa đọc)
    last_read_ts: i64,
        avatar_url: String,
        is_oa: bool,
        is_stranger: bool,
    },
    /// Bấm "Bạn bè" (mở màn danh bạ).
    FriendsRequested,
    /// Bấm "Tạo nhóm".
    CreateGroupRequested,
    /// Bấm bánh răng → mở popup Cài đặt.
    SettingsRequested,
    /// Có hội thoại mới chưa rõ tên/avatar → xin tải lại /conversations (debounce ở MainWindow).
    NeedsRefresh,
    /// Menu chuột phải → Ghim/Bỏ ghim (MainWindow cập nhật list + nút header + đồng bộ Zalo).
    TogglePin { thread_id: String, ty: ThreadType },
    /// Menu chuột phải → "Hồ sơ".
    OpenProfile { uid: String, name: String, avatar: String },
    /// Tên hiển thị của hội thoại đổi (đặt/xoá biệt danh) → cập nhật header chat + sidebar phải.
    Renamed { thread_id: String, title: String },
    /// Ghi chú riêng của hội thoại đổi → vẽ lại sidebar phải.
    NoteChanged,
    /// Vừa xoá bạn → hội thoại thành "người lạ" (cập nhật header chat).
    Unfriended { thread_id: String },
    /// Mở hộp thoại tạo (folder_id None) / sửa thư mục; `add_conv` = hội thoại thêm sẵn vào thư mục mới.
    EditFolder { folder_id: Option<String>, add_conv: Option<String> },
    /// Hội thoại đang mở vừa bị khoá vào kho bảo mật (Lotus) hoặc vừa rời nhóm → khu chat + sidebar phải phải đóng nó lại.
    CloseThread { thread_id: String },
    /// Nút đăng xuất ở user panel góc dưới.
    LogoutRequested,
}

/// Flyout đang mở trong menu chuột phải.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubMenu {
    None,
    Invite, // "Mời Vào Nhóm ›"
    Mute,   // "Tắt âm ›"
    Folders, // "Thêm vào thư mục ›"
}

/// Menu chuột phải đang mở cho một hội thoại.
struct ConvMenu {
    conv_id: String,
    pos: Point<Pixels>,
    sub: SubMenu,
}

/// Mốc tắt âm: (nhãn, số giây). `-1` = cho tới khi bật lại, `UNTIL_8AM` = tới 8:00 sáng kế tiếp.
const UNTIL_8AM: i64 = -2;
const MUTE_PRESETS: &[(&str, i64)] = &[
    ("Trong 15 phút", 15 * 60),
    ("Trong 1 giờ", 3600),
    ("Trong 3 giờ", 3 * 3600),
    ("Trong 8 giờ", 8 * 3600),
    ("Trong 24 giờ", 24 * 3600),
    ("Cho đến 8:00 sáng", UNTIL_8AM),
    ("Cho đến khi tôi bật lại", -1),
];

const MENU_W: f32 = 220.0;

// Khoá settings của các trạng thái local.
const KEY_FAVORITES: &str = "favoriteConvs";
const KEY_NOTES: &str = "convNotes"; // convId → ghi chú
const KEY_ALIASES: &str = "convAliases"; // convId → biệt danh
const KEY_CLOSED: &str = "closedConvs"; // convId → ts tin cuối lúc đóng (ẩn tới khi có tin mới hơn)
const KEY_MUTED: &str = "mutedConvs"; // convId → hết hạn (ms), -1 = vô thời hạn

fn load_map<T>(key: &str, conv: impl Fn(&Value) -> Option<T>) -> HashMap<String, T> {
    settings::get(key)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|(k, v)| conv(v).map(|t| (k.clone(), t)))
        .collect()
}

fn save_map<T: Clone + Into<Value>>(key: &str, map: &HashMap<String, T>) {
    let obj: Map<String, Value> = map.iter().map(|(k, v)| (k.clone(), v.clone().into())).collect();
    settings::set(key, Value::Object(obj));
}

/// Ghi chú riêng ("chỉ hiển thị cho bạn") của một hội thoại — đọc thẳng settings, dùng cho sidebar phải.
/// Biệt danh người dùng tự đặt cho hội thoại ("" nếu không có).
pub fn conv_alias(kind: AccountKind, conv_id: &str) -> String {
    settings::get(&kind.setting_key(KEY_ALIASES))
        .and_then(|v| v.get(conv_id).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

pub fn conv_note(kind: AccountKind, conv_id: &str) -> String {
    settings::get(&kind.setting_key(KEY_NOTES))
        .and_then(|v| v.get(conv_id).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    Local::now().timestamp_millis()
}

/// Ép kiểu closure hành động menu (để suy ra lifetime higher-ranked cho tham số).
fn menu_action<F>(f: F) -> F
where
    F: Fn(&mut ConversationList, &str, &mut Context<ConversationList>) + 'static,
{
    f
}

/// Số giây từ bây giờ tới 8:00 sáng kế tiếp.
fn secs_until_8am() -> i64 {
    let now = Local::now();
    let today_8 = now.date_naive().and_hms_opt(8, 0, 0).expect("8:00 hợp lệ");
    let target = if now.hour() >= 8 { today_8 + chrono::Duration::days(1) } else { today_8 };
    (target - now.naive_local()).num_seconds().max(60)
}

/// Một dòng hội thoại.
#[derive(Clone, Debug, Default)]
struct Row {
    conv_id: String,
    ty: ThreadType,
    title: String,
    avatar_url: String,
    preview: String,
    ts: i64,
    unread: i64,
    last_read_ts: i64,
    is_oa: bool,       // Official Account
    is_stranger: bool, // người chưa kết bạn
    is_ignored: bool,  // Lotus "Mặc kệ"
    is_convo: bool,    // Lotus Convo
    /// Nhóm: người gửi tin cuối hiện trước preview ("Tên: …"); "" = không hiện. `preview_color` = id tô màu tên.
    preview_sender: String,
    preview_color: String,
}

/// Tài khoản Zalo đang đăng nhập (user panel góc dưới sidebar).
#[derive(Clone, Default)]
struct Account {
    uid: String,
    name: SharedString,
    avatar: String,
    phone: String,
    username: String,
    birthday: String,
    status: String,
    package: String,
}

pub struct ConversationList {
    client: ZcaClient,
    rows: Vec<Row>,             // luôn sắp: ghim → ưa thích → còn lại, mỗi nhóm theo ts giảm dần
    visible: Vec<usize>,        // chỉ số trong `rows` chưa "đóng" (mọi thư mục)
    shown: Vec<usize>,          // `visible` lọc theo thư mục đang chọn — các dòng thật sự vẽ
    folders: Vec<ChatFolder>,   // thư mục hội thoại (local)
    active_folder: Option<String>, // thư mục đang xem (None = tất cả)
    pinned: HashSet<String>,    // convId đã ghim (bền qua settings)
    favorites: HashSet<String>, // convId ưa thích (local)
    notes: HashMap<String, String>,
    aliases: HashMap<String, String>,
    closed: HashMap<String, i64>,
    muted: HashMap<String, i64>,
    /// Telegram: hội thoại đang tắt thông báo TRÊN MÁY CHỦ → mốc hết tắt (ms, -1 = mãi). Với Telegram đây là nguồn
    /// duy nhất (`muted` lưu trên máy chỉ dùng cho Zalo / Lotus) nên bật lại trên điện thoại là theo ngay.
    server_muted: HashMap<String, i64>,
    /// Telegram: loại của từng hội thoại theo máy chủ → (kênh phát tin, bot, ngoài danh bạ, trong Lưu trữ) —
    /// thư mục đồng bộ từ Telegram lọc theo các loại này.
    kinds: HashMap<String, (bool, bool, bool, bool)>,
    selected: Option<String>,
    menu: Option<ConvMenu>,
    toast: Option<(SharedString, bool)>, // (nội dung, là lỗi?) — tự ẩn sau vài giây
    toast_gen: u64,
    account: Account,
    scroll: UniformListScrollHandle,
    vault: Vault,
}


/// Kho bảo mật (Lotus "Kho bảo mật"). Bất biến: `rows` chỉ chứa hội thoại trong kho khi `open`.
#[derive(Default)]
struct Vault {
    has_pin: bool,
    hidden: HashSet<String>,
    open: bool,
    /// Tăng mỗi lần mở/khoá → hẹn giờ tự khoá của lần mở cũ tự bỏ.
    generation: u64,
}

/// Kho đang mở mà không thao tác gì trong chừng này → tự khoá (server cấp token 15 phút).
const VAULT_AUTO_LOCK: Duration = Duration::from_secs(10 * 60);

impl EventEmitter<ConvListEvent> for ConversationList {}

const ROW_H: f32 = 56.0;

impl ConversationList {
    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        // Nhãn thời gian ("14 phút"…) trôi theo đồng hồ → vẽ lại mỗi phút để không bị đứng yên.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Mỗi tài khoản (Zalo / Lotus) một bộ trạng thái local riêng (khoá settings có tiền tố).
        let kind = client.kind();
        let key = |k: &str| kind.setting_key(k);
        ConversationList {
            rows: Vec::new(),
            visible: Vec::new(),
            shown: Vec::new(),
            folders: chat_folders::load(kind),
            active_folder: chat_folders::load_active(kind),
            pinned: settings::get_string_list(&key("pinnedConvs")).into_iter().collect(),
            favorites: settings::get_string_list(&key(KEY_FAVORITES)).into_iter().collect(),
            notes: load_map(&key(KEY_NOTES), |v| v.as_str().map(str::to_string)),
            aliases: load_map(&key(KEY_ALIASES), |v| v.as_str().map(str::to_string)),
            closed: load_map(&key(KEY_CLOSED), Value::as_i64),
            muted: load_map(&key(KEY_MUTED), Value::as_i64),
            server_muted: HashMap::new(),
            kinds: HashMap::new(),
            client,
            selected: None,
            menu: None,
            toast: None,
            toast_gen: 0,
            account: Account { name: "Tài khoản".into(), ..Default::default() },
            scroll: UniformListScrollHandle::new(),
            vault: Vault::default(),
        }
    }

    /// Nạp hồ sơ tài khoản đang đăng nhập (response của GET /info) vào user panel góc dưới.
    pub fn set_account(&mut self, info: &Value, cx: &mut Context<Self>) {
        let profile = info.get("data").and_then(|d| d.get("profile")).unwrap_or(&Value::Null);
        let text = |key: &str| profile.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let name = [text("displayName"), text("zaloName")].into_iter().find(|n| !n.is_empty());
        let Some(name) = name else {
            return;
        };
        // "+84912345678" → "0912 345 678".
        let raw = text("phoneNumber");
        let digits = match raw.strip_prefix("+84").or_else(|| raw.strip_prefix("84").filter(|_| raw.len() == 11)) {
            Some(rest) => format!("0{rest}"),
            None => raw,
        };
        let phone = if digits.len() == 10 && digits.chars().all(|c| c.is_ascii_digit()) {
            format!("{} {} {}", &digits[..4], &digits[4..7], &digits[7..])
        } else {
            digits
        };
        let package = profile
            .get("bizPkg")
            .and_then(|p| p.get("pkgName"))
            .and_then(|n| n.get("VI"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        self.account = Account {
            uid: text("userId"),
            name: name.into(),
            avatar: text("avatar"),
            phone,
            username: text("username"),
            birthday: text("sdob"),
            status: text("status"),
            package,
        };
        cx.notify();
    }

    /// Đã đăng xuất: xoá danh sách hội thoại, hồ sơ tài khoản và trạng thái kho bảo mật đang mở (cấu hình
    /// local như thư mục, ghim, biệt danh vẫn giữ cho lần đăng nhập sau).
    pub fn reset_session(&mut self, cx: &mut Context<Self>) {
        self.rows.clear();
        self.server_muted.clear();
        self.kinds.clear();
        self.visible.clear();
        self.shown.clear();
        self.selected = None;
        self.menu = None;
        self.account = Account { name: "Tài khoản".into(), ..Default::default() };
        self.vault = Vault { generation: self.vault.generation + 1, ..Vault::default() };
        cx.notify();
    }

    /// Tài khoản đang đăng nhập (avatar URL, tên) — `None` khi chưa nạp được hồ sơ (GET /info).
    pub fn account_identity(&self) -> Option<(String, String)> {
        (!self.account.uid.is_empty() || !self.account.avatar.is_empty())
            .then(|| (self.account.avatar.clone(), self.account.name.to_string()))
    }

    fn preview_for(m: &Message) -> String {
        parse_content(m).summary().replace('\n', " ")
    }

    /// Nhóm: tên người gửi tin cuối cho dòng preview ("Bạn" nếu là mình); tin hệ thống / DM → "".
    fn sender_label(m: &Message, name: &str, is_me: bool) -> String {
        if m.thread_type != ThreadType::Group || parse_content(m).kind == crate::bridge::Kind::System {
            return String::new();
        }
        if is_me { "Bạn".to_string() } else { name.to_string() }
    }

    fn list_sender(c: &Conversation) -> String {
        Self::sender_label(&c.latest, &c.sender_name, c.sender_is_me)
    }

    /// Mốc thời gian tin cuối kiểu Discord/Zalo: "Vừa xong" / "14 phút" / "2 giờ" / "Hôm qua" /
    /// "07/08" (dd/MM, kèm năm nếu khác năm hiện tại).
    pub fn format_time(ts_ms: i64) -> String {
        if ts_ms <= 0 {
            return String::new();
        }
        let now = Local::now();
        let diff = now.timestamp_millis() - ts_ms; // ms kể từ tin cuối
        if diff < 60_000 {
            return "Vừa xong".into();
        }
        if diff < 3_600_000 {
            return format!("{} phút", diff / 60_000);
        }
        let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() else {
            return String::new();
        };
        let (today, day) = (now.date_naive(), dt.date_naive());
        if day == today {
            return format!("{} giờ", diff / 3_600_000);
        }
        if Some(day) == today.pred_opt() {
            return "Hôm qua".into();
        }
        if day.year() == today.year() { dt.format("%d/%m").to_string() } else { dt.format("%d/%m/%Y").to_string() }
    }

    /// Sắp lại: hội thoại GHIM nổi lên đầu, rồi ƯA THÍCH; trong mỗi nhóm theo ts giảm dần.
    fn resort(&mut self) {
        let (pinned, favs) = (&self.pinned, &self.favorites);
        self.rows.sort_by(|a, b| {
            let (pa, pb) = (pinned.contains(&a.conv_id), pinned.contains(&b.conv_id));
            let (fa, fb) = (favs.contains(&a.conv_id), favs.contains(&b.conv_id));
            pb.cmp(&pa).then(fb.cmp(&fa)).then(b.ts.cmp(&a.ts))
        });
    }

    // ---- thư mục hội thoại ----

    fn facts<'a>(&self, row: &'a Row) -> ConvFacts<'a> {
        let (channel, bot, non_contact, archived) = self.kinds.get(&row.conv_id).copied().unwrap_or_default();
        ConvFacts {
            channel,
            bot,
            archived,
            id: &row.conv_id,
            group: row.ty == ThreadType::Group,
            oa: row.is_oa,
            stranger: row.is_stranger || non_contact,
            unread: row.unread > 0,
            muted: row.is_ignored || self.is_muted(&row.conv_id),
            ignored: row.is_ignored,
            convo: row.is_convo,
        }
    }

    pub fn folders(&self) -> &[ChatFolder] {
        &self.folders
    }

    pub fn active_folder(&self) -> Option<&str> {
        self.active_folder.as_deref()
    }

    /// Chọn thư mục đang xem (None = tất cả hội thoại).
    pub fn set_active_folder(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        // Rời màn kho bảo mật (chọn thư mục khác trên rail) → khoá kho lại.
        if self.vault.open {
            self.lock_vault(cx);
        }
        let id = id.filter(|id| self.folders.iter().any(|f| &f.id == id));
        if self.active_folder != id {
            self.active_folder = id;
            chat_folders::save_active(self.client.kind(), self.active_folder.as_deref());
            self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        }
        cx.notify();
    }

    /// Tạo mới / cập nhật thư mục (theo id).
    pub fn upsert_folder(&mut self, folder: ChatFolder, cx: &mut Context<Self>) {
        match self.folders.iter_mut().find(|f| f.id == folder.id) {
            // Thư mục đồng bộ từ Telegram: chỉ nhận icon / màu, nội dung do Telegram quyết định.
            Some(f) if f.is_synced() => {
                f.icon = folder.icon;
                f.color = folder.color;
                f.custom_look = true;
            }
            Some(f) => *f = folder,
            None => self.folders.push(folder),
        }
        chat_folders::save(self.client.kind(), &self.folders);
        cx.notify();
    }

    /// Thư mục vừa lấy từ máy chủ (Telegram) → ghép vào danh sách thư mục (xem `chat_folders::merge_synced`).
    pub fn sync_server_folders(&mut self, remote: &[Value], cx: &mut Context<Self>) {
        let remote: Vec<ChatFolder> = remote.iter().filter_map(ChatFolder::from_json).collect();
        let merged = chat_folders::merge_synced(&self.folders, remote);
        if merged == self.folders {
            return;
        }
        self.folders = merged;
        chat_folders::save(self.client.kind(), &self.folders);
        // Thư mục đang xem vừa bị xoá trên máy chủ → về "tất cả hội thoại".
        if self.active_folder.as_ref().is_some_and(|id| !self.folders.iter().any(|f| &f.id == id)) {
            self.set_active_folder(None, cx);
        }
        cx.notify();
    }

    pub fn delete_folder(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.folders.iter().any(|f| f.id == id && f.is_synced()) {
            return; // xoá trên Telegram; xoá ở đây thì lượt đồng bộ tới lại hiện
        }
        self.folders.retain(|f| f.id != id);
        chat_folders::save(self.client.kind(), &self.folders);
        if self.active_folder.as_deref() == Some(id) {
            self.set_active_folder(None, cx);
        }
        cx.notify();
    }

    /// Đổi chỗ được không: còn chỗ và cả hai thư mục đều tự tạo trên máy (thư mục Telegram giữ thứ tự của Telegram).
    pub fn can_move_folder(&self, id: &str, delta: isize) -> bool {
        let Some(ix) = self.folders.iter().position(|f| f.id == id) else { return false };
        let Some(other) = ix.checked_add_signed(delta).and_then(|to| self.folders.get(to)) else { return false };
        !self.folders[ix].is_synced() && !other.is_synced()
    }

    /// Đổi vị trí thư mục `id` lên (-1) / xuống (+1) trên rail.
    pub fn move_folder(&mut self, id: &str, delta: isize, cx: &mut Context<Self>) {
        if !self.can_move_folder(id, delta) {
            return;
        }
        let Some(ix) = self.folders.iter().position(|f| f.id == id) else { return };
        self.folders.swap(ix, (ix as isize + delta) as usize);
        chat_folders::save(self.client.kind(), &self.folders);
        cx.notify();
    }

    /// Tổng số tin chưa đọc (không tính hội thoại tắt âm / đã đóng) của các hội thoại thuộc thư mục.
    /// (tin chưa đọc của hội thoại bật thông báo, của hội thoại tắt âm) trong thư mục — `None` = mọi hội thoại.
    pub fn folder_unread(&self, folder: Option<&ChatFolder>) -> (i64, i64) {
        let (mut loud, mut muted) = (0, 0);
        for r in self.rows.iter().filter(|r| r.unread > 0 && !self.is_closed(r)) {
            if folder.is_some_and(|f| !f.matches(&self.facts(r))) {
                continue;
            }
            if r.is_ignored || self.is_muted(&r.conv_id) {
                muted += r.unread;
            } else {
                loud += r.unread;
            }
        }
        (loud, muted)
    }

    /// Mọi hội thoại (để chọn trong hộp thoại thư mục).
    pub fn conv_catalog(&self) -> Vec<CatalogItem> {
        self.rows
            .iter()
            .map(|r| CatalogItem {
                id: r.conv_id.clone(),
                title: self.display_title(r).to_string(),
                avatar: r.avatar_url.clone(),
                ty: r.ty,
                kind: self.client.kind(),
            })
            .collect()
    }

    /// Thêm / bỏ hội thoại khỏi một thư mục (menu chuột phải).
    fn toggle_in_folder(&mut self, folder_id: &str, conv_id: &str, cx: &mut Context<Self>) {
        let Some(row) = self.row_by_id(conv_id).cloned() else { return };
        let facts = self.facts(&row);
        let muted = facts.muted;
        let Some(folder) = self.folders.iter_mut().find(|f| f.id == folder_id) else { return };
        let facts = ConvFacts { muted, ..facts };
        let member = folder.has_member(&facts);
        folder.set_member(&facts, !member);
        let (name, still) = (folder.name.clone(), folder.matches(&facts));
        if folder.is_synced() {
            // Đổi ngay trên màn hình, rồi ghi lên Telegram; máy chủ trả danh sách thật → ghép lại.
            let exclude = folder.exclude.iter().any(|x| x == conv_id);
            let (client, fid, cid, label) = (self.client.clone(), folder.id.clone(), conv_id.to_string(), name.clone());
            ui::api(
                cx,
                move || {
                    let result = client.set_folder_member(&fid, &cid, !member, exclude);
                    // Lỗi → lấy lại bản trên Telegram để bỏ thay đổi tạm trên màn hình.
                    let actual = if result.is_err() { client.folders().ok() } else { None };
                    (result, actual)
                },
                move |this, (result, actual), cx| match result {
                    Ok(folders) => {
                        this.sync_server_folders(&folders, cx);
                        this.show_toast(if member { format!("Đã bỏ khỏi “{label}”") } else { format!("Đã thêm vào “{label}”") }, false, cx);
                    }
                    Err(e) => {
                        if let Some(folders) = actual {
                            this.sync_server_folders(&folders, cx);
                        }
                        this.show_toast(format!("Không đổi được thư mục “{label}”: {}", e.message), true, cx);
                    }
                },
            );
        }
        chat_folders::save(self.client.kind(), &self.folders);
        if !member && !still {
            // Bị loại trừ theo loại (đã tắt âm / đã đọc) nên thêm đích danh vẫn không hiện.
            self.show_toast(format!("Đã thêm vào “{name}”, nhưng thư mục đang loại trừ hội thoại tắt âm / đã đọc"), true, cx);
        }
        cx.notify();
    }

    /// Thư mục có nhãn màu mà hội thoại thuộc về (bỏ thư mục đang xem) — vẽ nhãn ở dòng.
    fn row_tags(&self, row: &Row) -> Vec<(String, u32)> {
        let facts = self.facts(row);
        self.folders
            .iter()
            .filter(|f| self.active_folder.as_deref() != Some(f.id.as_str()))
            // Thư mục Telegram gom mọi chat riêng (vd "Personal") → nhãn hiện ở gần như mọi dòng, không có ích → bỏ.
            .filter(|f| !(f.is_synced() && f.types.iter().any(|t| t == "contacts" || t == "non_contacts")))
            // Trùng nhãn đã vẽ sẵn ("Người lạ" / "OA" / dấu "#" của nhóm) → bỏ.
            .filter(|f| {
                !(row.is_stranger && f.is_only_type("non_contacts"))
                    && !(row.is_oa && f.is_only_type("oa"))
                    && !(row.is_ignored && f.is_only_type("ignored"))
                    && !(row.ty == ThreadType::Group && f.is_only_type("groups"))
            })
            .filter_map(|f| f.color_rgb().filter(|_| f.matches(&facts)).map(|c| (f.name.clone(), c)))
            .collect()
    }

    /// Tên hiển thị: biệt danh (nếu đã đặt) thay cho tên thật.
    fn display_title<'a>(&'a self, row: &'a Row) -> &'a str {
        self.aliases.get(&row.conv_id).filter(|a| !a.is_empty()).map(String::as_str).unwrap_or(&row.title)
    }

    /// Trạng thái tắt âm do máy chủ giữ (Telegram)?
    fn mute_on_server(&self) -> bool {
        self.client.kind() == AccountKind::Telegram
    }

    /// Telegram: hội thoại vừa tắt / bật thông báo ở thiết bị khác. Hội thoại trong Lưu trữ luôn tính là tắt âm.
    pub fn apply_server_mute(&mut self, conv_id: &str, until: i64, cx: &mut Context<Self>) {
        let archived = self.kinds.get(conv_id).is_some_and(|k| k.3);
        if until == 0 && !archived {
            self.server_muted.remove(conv_id);
        } else {
            self.server_muted.insert(conv_id.to_string(), if archived { -1 } else { until });
        }
        cx.notify();
    }

    /// Hội thoại đang tắt âm (chưa hết hạn)?
    pub fn is_muted(&self, conv_id: &str) -> bool {
        let map = if self.mute_on_server() { &self.server_muted } else { &self.muted };
        map.get(conv_id).is_some_and(|&until| until < 0 || until > now_ms())
    }

    /// Hội thoại đã "đóng" và chưa có tin mới hơn mốc đóng → ẩn khỏi danh sách.
    fn is_closed(&self, row: &Row) -> bool {
        self.closed.get(&row.conv_id).is_some_and(|&ts| row.ts <= ts)
    }

    /// Mở lại hội thoại đã đóng (khi được chọn / có tin mới).
    fn reopen(&mut self, conv_id: &str) {
        if self.closed.remove(conv_id).is_some() {
            save_map(&self.client.setting_key(KEY_CLOSED), &self.closed);
        }
    }

    fn row_mut(&mut self, conv_id: &str) -> Option<&mut Row> {
        self.rows.iter_mut().find(|r| r.conv_id == conv_id)
    }

    /// Nạp/đổ lại toàn bộ danh sách (có name/avatar đã resolve từ server).
    pub fn set_conversations(&mut self, convs: &[Conversation], cx: &mut Context<Self>) {
        // /conversations không bao giờ trả hội thoại trong kho → giữ lại các dòng kho khi đang mở.
        let kept: Vec<Row> = if self.vault.open {
            self.rows.iter().filter(|r| self.vault.hidden.contains(&r.conv_id)).cloned().collect()
        } else {
            Vec::new()
        };
        self.server_muted = convs.iter().filter(|c| c.muted_until != 0).map(|c| (c.latest.conv_id.clone(), c.muted_until)).collect();
        self.kinds = convs
            .iter()
            .filter(|c| c.is_channel || c.is_bot || c.is_non_contact || c.is_archived)
            .map(|c| (c.latest.conv_id.clone(), (c.is_channel, c.is_bot, c.is_non_contact, c.is_archived)))
            .collect();
        self.rows = convs
            .iter()
            .filter(|c| !self.vault.hidden.contains(&c.latest.conv_id))
            .map(|c| Row {
                conv_id: c.latest.conv_id.clone(),
                ty: c.latest.thread_type,
                title: if c.name.is_empty() { c.latest.conv_id.clone() } else { c.name.clone() },
                avatar_url: c.avatar.clone(),
                preview: Self::preview_for(&c.latest),
                preview_sender: Self::list_sender(c),
                preview_color: c.latest.color_id.clone(),
                ts: c.latest.ts,
                unread: c.unread,
                last_read_ts: c.last_read_ts,
                is_oa: c.is_oa,
                is_stranger: c.is_stranger,
                is_ignored: c.is_ignored,
                is_convo: c.is_convo,
            })
            .chain(kept)
            .collect();
        // Dev: `ZACORD_FAKE_UNREAD=<convId>:<n>,…` giả lập tin chưa đọc (thử badge thư mục).
        if let Ok(spec) = std::env::var("ZACORD_FAKE_UNREAD") {
            for (id, n) in spec.split(',').filter_map(|p| p.split_once(':')) {
                if let (Some(row), Ok(n)) = (self.rows.iter_mut().find(|r| r.conv_id == id), n.parse()) {
                    row.unread = n;
                }
            }
        }
        // Hội thoại đang mở coi như đã đọc.
        if let Some(sel) = self.selected.clone() {
            if let Some(row) = self.row_mut(&sel) {
                row.unread = 0;
            }
        }
        self.resort();
        cx.notify();
    }

    /// Tin cuối của hội thoại vừa được sửa → đổi preview, giữ nguyên vị trí và số chưa đọc.
    pub fn apply_edit(&mut self, m: &Message, cx: &mut Context<Self>) {
        let preview = Self::preview_for(m);
        if let Some(row) = self.row_mut(&m.conv_id).filter(|row| row.ts == m.ts) {
            row.preview = preview;
            cx.notify();
        }
    }

    /// Tin mới realtime → cập nhật preview + đưa lên đầu (giữ nguyên tên/avatar hội thoại).
    /// `incr_unread`: tăng badge chưa đọc (khi hội thoại không đang mở).
    pub fn bump_conversation(&mut self, m: &Message, incr_unread: bool, cx: &mut Context<Self>) {
        // Tin của hội thoại trong kho đang khoá: không lộ dòng, preview hay badge.
        if self.is_vault_locked(&m.conv_id) {
            return;
        }
        let preview = Self::preview_for(m);
        let is_me = !self.account.uid.is_empty() && m.from_id == self.account.uid;
        let sender = Self::sender_label(m, &m.sender_name, is_me);
        let color = m.color_id.clone();
        match self.row_mut(&m.conv_id) {
            Some(row) => {
                // Tin đến muộn nhưng cũ hơn tin mới nhất đã hiển thị → bỏ qua (giữ preview + vị trí).
                if m.ts < row.ts {
                    return;
                }
                row.preview = preview;
                row.preview_sender = sender;
                row.preview_color = color;
                row.ts = m.ts;
                if incr_unread {
                    row.unread += 1;
                }
            }
            None => {
                // Hội thoại mới xuất hiện realtime: với DM, tên/avatar người gửi là đúng; với NHÓM thì
                // không được dùng tên người gửi (sẽ "nhầm nhóm") → tạm để id, và xin refresh để server
                // cấp tên/avatar nhóm thật.
                let (title, avatar_url) = if m.thread_type == ThreadType::Group {
                    (m.conv_id.clone(), String::new())
                } else {
                    (
                        if m.sender_name.is_empty() { m.conv_id.clone() } else { m.sender_name.clone() },
                        m.sender_avatar.clone(),
                    )
                };
                self.rows.push(Row {
                    conv_id: m.conv_id.clone(),
                    ty: m.thread_type,
                    title,
                    avatar_url,
                    preview,
                    preview_sender: sender,
                    preview_color: color,
                    ts: m.ts,
                    unread: if incr_unread { 1 } else { 0 },
                    ..Default::default()
                });
                cx.emit(ConvListEvent::NeedsRefresh);
            }
        }
        // Hội thoại đã "đóng" có tin mới hơn mốc đóng → hiện lại.
        if self.closed.get(&m.conv_id).is_some_and(|&ts| m.ts > ts) {
            self.reopen(&m.conv_id);
        }
        self.resort();
        cx.notify();
    }

    /// Số chưa đọc do máy chủ báo (Lotus) → thay số đang hiện. Hội thoại đang mở luôn coi như đã đọc.
    pub fn apply_unread(&mut self, items: &[(String, i64)], cx: &mut Context<Self>) {
        let mut changed = false;
        for (id, n) in items {
            let n = if self.selected.as_deref() == Some(id) { 0 } else { *n };
            if let Some(row) = self.row_mut(id).filter(|r| r.unread != n) {
                row.unread = n;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// Xoá badge chưa đọc của một hội thoại (khi mở nó).
    pub fn clear_unread(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if let Some(row) = self.row_mut(conv_id) {
            row.unread = 0;
            cx.notify();
        }
    }

    /// Đánh dấu hội thoại đang mở (tô nền dòng) — dùng khi mở thread không qua click sidebar.
    pub fn set_selected(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        self.reopen(conv_id);
        self.selected = Some(conv_id.to_string());
        self.clear_unread(conv_id, cx);
        cx.notify();
    }

    fn apply_resolved(&mut self, resolved: &HashMap<String, (String, String)>, ty: ThreadType, cx: &mut Context<Self>) {
        for (id, (name, avatar)) in resolved {
            let Some(row) = self.rows.iter_mut().find(|r| &r.conv_id == id && r.ty == ty) else { continue };
            if !name.is_empty() {
                row.title = name.clone();
            }
            if !avatar.is_empty() {
                row.avatar_url = avatar.clone();
            }
        }
        cx.notify();
    }

    /// Cập nhật TẠI CHỖ tên+avatar cho các hội thoại user. `resolved`: id → (name, avatarUrl).
    pub fn apply_profiles(&mut self, resolved: &HashMap<String, (String, String)>, cx: &mut Context<Self>) {
        self.apply_resolved(resolved, ThreadType::User, cx);
    }

    /// Như `apply_profiles` cho hội thoại nhóm.
    pub fn apply_groups(&mut self, resolved: &HashMap<String, (String, String)>, cx: &mut Context<Self>) {
        self.apply_resolved(resolved, ThreadType::Group, cx);
    }

    fn save_pinned(&self) {
        settings::set_string_list(&self.client.setting_key("pinnedConvs"), self.pinned.iter().cloned());
    }

    pub fn is_pinned(&self, conv_id: &str) -> bool {
        self.pinned.contains(conv_id)
    }

    /// Ghim/bỏ ghim hội thoại (local, lưu settings) rồi sắp lại. Trả về trạng thái mới (true = vừa ghim).
    pub fn toggle_pin(&mut self, conv_id: &str, cx: &mut Context<Self>) -> bool {
        let now_pinned = !self.pinned.contains(conv_id);
        if now_pinned {
            self.pinned.insert(conv_id.to_string());
        } else {
            self.pinned.remove(conv_id);
        }
        self.save_pinned();
        self.resort();
        cx.notify();
        now_pinned
    }

    /// Đồng bộ trạng thái ghim từ SERVER (2 chiều): đặt lại tập ghim theo `server_pins`.
    pub fn sync_pinned(&mut self, server_pins: HashSet<String>, cx: &mut Context<Self>) {
        if server_pins == self.pinned {
            return; // không đổi → khỏi làm gì
        }
        self.pinned = server_pins;
        self.save_pinned();
        self.resort();
        cx.notify();
    }

    /// Mở hội thoại theo id như thể người dùng click vào dòng đó. false nếu không có trong danh sách.
    /// Hội thoại khớp `query` theo tên/biệt danh (không dấu) — cho ô tìm kiếm trên thanh tiêu đề.
    /// Trả (id, loại, tên hiển thị, avatar), khớp ĐẦU tên lên trước, tối đa `limit`.
    pub fn search_names(&self, query: &str, limit: usize) -> Vec<(String, ThreadType, String, String)> {
        let q = super::fold_vn(query.trim());
        if q.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(bool, &Row)> = self
            .rows
            .iter()
            .filter_map(|r| {
                let title = super::fold_vn(self.display_title(r));
                let raw = super::fold_vn(&r.title);
                if title.contains(&q) || raw.contains(&q) {
                    Some((!(title.starts_with(&q) || raw.starts_with(&q)), r))
                } else {
                    None
                }
            })
            .collect();
        hits.sort_by_key(|(not_prefix, _)| *not_prefix);
        hits.into_iter()
            .take(limit)
            .map(|(_, r)| (r.conv_id.clone(), r.ty, self.display_title(r).to_string(), r.avatar_url.clone()))
            .collect()
    }

    /// Tên hiển thị + avatar + loại của hội thoại `conv_id` (nếu có trong danh sách).
    pub fn conv_info(&self, conv_id: &str) -> Option<(String, String, ThreadType)> {
        self.rows
            .iter()
            .find(|r| r.conv_id == conv_id)
            .map(|r| (self.display_title(r).to_string(), r.avatar_url.clone(), r.ty))
    }

    pub fn open_by_id(&mut self, conv_id: &str, cx: &mut Context<Self>) -> bool {
        match self.rows.iter().position(|r| r.conv_id == conv_id) {
            Some(ix) => {
                self.select_row(ix, cx);
                true
            }
            None => false,
        }
    }

    fn select_row(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get_mut(ix) else { return };
        let title = self
            .aliases
            .get(&row.conv_id)
            .filter(|a| !a.is_empty())
            .cloned()
            .unwrap_or_else(|| row.title.clone());
        let event = ConvListEvent::Selected {
            thread_id: row.conv_id.clone(),
            ty: row.ty,
            title,
            unread: row.unread,
            last_read_ts: row.last_read_ts,
            avatar_url: row.avatar_url.clone(),
            is_oa: row.is_oa,
            is_stranger: row.is_stranger,
        };
        row.unread = 0; // mở → coi như đã đọc
        self.selected = Some(row.conv_id.clone());
        cx.emit(event);
        cx.notify();
    }

    // ---- menu chuột phải -----------------------------------------------------------------

    fn open_menu(&mut self, conv_id: &str, pos: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(ConvMenu { conv_id: conv_id.to_string(), pos, sub: SubMenu::None });
        cx.notify();
    }

    /// Dev (`ZACORD_OPEN_DIALOG=convmenu[:mute|invite]`): mở menu chuột phải cho DM đầu tiên để chụp ảnh UI.
    pub fn debug_open_menu(&mut self, sub: &str, cx: &mut Context<Self>) {
        let Some(&ix) = self.visible.iter().find(|&&ix| self.rows[ix].ty == ThreadType::User && !self.rows[ix].is_oa) else {
            return;
        };
        let id = self.rows[ix].conv_id.clone();
        let pos = gpui::point(px(180.), px(150.) + px(ROW_H) * self.visible.iter().position(|&v| v == ix).unwrap_or(0).min(8) as f32);
        self.open_menu(&id, pos, cx);
        match sub {
            "unfriend" => {
                self.close_menu(cx);
                self.remove_friend(&id, cx);
            }
            "mute" => self.set_sub(SubMenu::Mute, cx),
            "invite" => self.set_sub(SubMenu::Invite, cx),
            "folders" => self.set_sub(SubMenu::Folders, cx),
            _ => {}
        }
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    fn set_sub(&mut self, sub: SubMenu, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.menu {
            if menu.sub != sub {
                menu.sub = sub;
                cx.notify();
            }
        }
    }

    // ---- kho bảo mật ----------------------------------------------------------------------

    /// Hội thoại trong kho và kho đang KHOÁ → không được lộ ở bất kỳ đâu (danh sách, thông báo…).
    pub fn is_vault_locked(&self, conv_id: &str) -> bool {
        !self.vault.open && self.vault.hidden.contains(conv_id)
    }

    /// Nạp trạng thái kho từ server (khởi động / `secure_folder_changed` / kết nối lại).
    pub fn set_vault_status(&mut self, status: &VaultStatus, cx: &mut Context<Self>) {
        let hidden: HashSet<String> = status.hidden_ids.iter().cloned().collect();
        let released: Vec<String> = self.vault.hidden.difference(&hidden).cloned().collect();
        self.vault.has_pin = status.has_password;
        self.vault.hidden = hidden;
        if !self.vault.has_pin && self.vault.open {
            self.vault.open = false;
            self.vault.generation += 1;
        }
        self.drop_locked_rows(cx);
        // Hội thoại vừa được bỏ khỏi kho (ở đây hoặc thiết bị khác) mà chưa có dòng → xin nạp lại.
        if released.iter().any(|id| self.row_by_id(id).is_none()) {
            cx.emit(ConvListEvent::NeedsRefresh);
        }
        self.resort();
        cx.notify();
    }

    /// Gỡ các dòng thuộc kho đang khoá; nếu hội thoại đang mở là một trong số đó → đóng nó.
    fn drop_locked_rows(&mut self, cx: &mut Context<Self>) {
        if self.vault.open {
            return;
        }
        let hidden = &self.vault.hidden;
        self.rows.retain(|r| !hidden.contains(&r.conv_id));
        if let Some(sel) = self.selected.clone().filter(|s| hidden.contains(s)) {
            self.selected = None;
            cx.emit(ConvListEvent::CloseThread { thread_id: sel });
        }
    }

    fn open_vault_dialog(&mut self, mode: VaultMode, then_hide: Option<String>, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let dialog = cx.new(|cx| VaultDialog::new(client, mode, cx));
        cx.subscribe(&dialog, move |this, _, outcome: &VaultOutcome, cx| {
            match outcome {
                VaultOutcome::PinSet => {
                    this.vault.has_pin = true;
                    this.show_toast("Đã bật mã bảo vệ cho kho bảo mật", false, cx);
                    if let Some(id) = then_hide.clone() {
                        this.hide_in_vault(&id, cx);
                    }
                }
                VaultOutcome::Unlocked(convs) => this.enter_vault(convs, cx),
                // Server đã huỷ mọi phiên đang mở → khoá ở đây cho khớp.
                VaultOutcome::PinChanged => {
                    this.lock_vault(cx);
                    this.show_toast("Đã đổi mã bảo vệ", false, cx);
                }
                VaultOutcome::PinReset => {
                    this.lock_vault(cx);
                    this.show_toast("Đã đặt lại mã khóa kho bảo mật", false, cx);
                }
                VaultOutcome::PinRemoved => {
                    this.vault = Vault { generation: this.vault.generation + 1, ..Vault::default() };
                    this.show_toast("Đã xóa mã bảo vệ — các đoạn chat đã trở lại danh sách", false, cx);
                    cx.emit(ConvListEvent::NeedsRefresh);
                }
            }
            cx.notify();
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Bấm mục "Kho bảo mật" ở sidebar: chưa có mã → đặt mã; đang khoá → nhập mã; đang mở → khoá.
    pub fn toggle_vault(&mut self, cx: &mut Context<Self>) {
        if self.vault.open {
            self.lock_vault(cx);
        } else if self.vault.has_pin {
            self.open_vault_dialog(VaultMode::Unlock, None, cx);
        } else {
            self.open_vault_dialog(VaultMode::Setup, None, cx);
        }
    }

    /// Mở khoá thành công: đưa các hội thoại trong kho vào danh sách và chuyển sang màn kho.
    fn enter_vault(&mut self, convs: &[Conversation], cx: &mut Context<Self>) {
        self.vault.open = true;
        self.vault.generation += 1;
        for c in convs {
            self.vault.hidden.insert(c.latest.conv_id.clone());
            self.rows.retain(|r| r.conv_id != c.latest.conv_id);
            self.rows.push(Row {
                conv_id: c.latest.conv_id.clone(),
                ty: c.latest.thread_type,
                title: if c.name.is_empty() { c.latest.conv_id.clone() } else { c.name.clone() },
                avatar_url: c.avatar.clone(),
                preview: Self::preview_for(&c.latest),
                preview_sender: Self::list_sender(c),
                preview_color: c.latest.color_id.clone(),
                ts: c.latest.ts,
                unread: c.unread,
                last_read_ts: c.last_read_ts,
                is_oa: c.is_oa,
                is_stranger: c.is_stranger,
                is_ignored: c.is_ignored,
                is_convo: c.is_convo,
            });
        }
        self.resort();
        self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        let generation = self.vault.generation;
        ui::after(cx, VAULT_AUTO_LOCK, move |this, cx| {
            if this.vault.open && this.vault.generation == generation {
                this.lock_vault(cx);
                this.show_toast("Kho bảo mật đã tự khóa lại", false, cx);
            }
        });
        cx.notify();
    }

    /// Dev (`ZACORD_OPEN_DIALOG=vault[:mã]`): mở hộp nhập mã, hoặc mở kho luôn bằng `pin`.
    pub fn debug_vault(&mut self, pin: &str, cx: &mut Context<Self>) {
        if pin.is_empty() {
            return self.toggle_vault(cx);
        }
        let (client, pin) = (self.client.clone(), pin.to_string());
        ui::api(cx, move || client.secure_folder_unlock(&pin), |this, res, cx| match res {
            Ok(convs) => this.enter_vault(&convs, cx),
            Err(e) => this.show_toast(format!("Lỗi: {}", e.message), true, cx),
        });
    }

    /// Khoá kho: huỷ token phiên, gỡ các dòng kho, đóng hội thoại kho đang mở.
    pub fn lock_vault(&mut self, cx: &mut Context<Self>) {
        let was_open = std::mem::replace(&mut self.vault.open, false);
        self.vault.generation += 1;
        let client = self.client.clone();
        ui::api_detached(cx, move || client.secure_folder_lock());
        if was_open {
            self.drop_locked_rows(cx);
            self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        }
        cx.notify();
    }

    /// Menu chuột phải → "Ẩn vào kho bảo mật" (chưa có mã → đặt mã trước rồi ẩn tiếp).
    fn hide_in_vault(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if !self.vault.has_pin {
            self.open_vault_dialog(VaultMode::Setup, Some(conv_id.to_string()), cx);
            return;
        }
        let id = conv_id.to_string();
        let dialog = cx.new(|cx| {
            ConfirmDialog::new(
                "Ẩn đoạn chat bảo mật",
                "Đoạn chat này sẽ được ẩn vào kho bảo mật. Chỉ bạn mới có thể mở bằng mã khóa kho bảo mật.",
                "Ẩn",
                false,
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, _: &Confirmed, cx| {
            let (id, id2) = (id.clone(), id.clone());
            this.run_api(
                move |client| client.secure_folder_hide(&id2, true),
                "Đã ẩn vào kho bảo mật".into(),
                move |this, cx| {
                    this.vault.hidden.insert(id.clone());
                    this.drop_locked_rows(cx);
                    cx.notify();
                },
                cx,
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Menu chuột phải (khi đang mở kho) → "Bỏ khỏi kho bảo mật".
    fn unhide_from_vault(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let (id, id2) = (conv_id.to_string(), conv_id.to_string());
        self.run_api(
            move |client| client.secure_folder_hide(&id2, false),
            "Đã bỏ khỏi kho bảo mật".into(),
            move |this, cx| {
                this.vault.hidden.remove(&id);
                cx.notify();
            },
            cx,
        );
    }

    fn row_by_id(&self, conv_id: &str) -> Option<&Row> {
        self.rows.iter().find(|r| r.conv_id == conv_id)
    }

    /// Hiện thông báo ngắn ở chân sidebar (tự ẩn sau 3 giây).
    pub fn show_toast(&mut self, text: impl Into<SharedString>, is_error: bool, cx: &mut Context<Self>) {
        self.toast_gen += 1;
        let generation = self.toast_gen;
        self.toast = Some((text.into(), is_error));
        cx.notify();
        ui::after(cx, Duration::from_secs(3), move |this, cx| {
            if this.toast_gen == generation {
                this.toast = None;
                cx.notify();
            }
        });
    }

    /// Chạy một lời gọi API ở nền rồi báo kết quả bằng toast; `on_ok` cập nhật UI khi thành công.
    fn run_api<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(ZcaClient) -> crate::bridge::ApiResult<T> + Send + 'static,
        ok_text: String,
        on_ok: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        ui::api(cx, move || work(client), move |this, result, cx| match result {
            Ok(_) => {
                on_ok(this, cx);
                this.show_toast(ok_text, false, cx);
            }
            Err(err) => this.show_toast(format!("Lỗi: {}", err.message), true, cx),
        });
    }

    /// Hội thoại có tin chưa đọc (bỏ hội thoại tắt thông báo / đã đóng), mới nhất trước:
    /// (convId, loại, tên hiển thị, avatar, số tin chưa đọc, ts tin cuối).
    pub fn unread_convs(&self) -> Vec<(String, ThreadType, String, String, i64, i64)> {
        // Duyệt `rows` (không dùng `visible`: chỉ được tính khi danh sách được VẼ — tài khoản đang ẩn /
        // chưa vẽ lần nào sẽ báo 0 chưa đọc cho Hộp thư đến gộp các kênh).
        self.rows
            .iter()
            .filter(|r| !self.is_closed(r) && !self.vault.hidden.contains(&r.conv_id))
            .filter(|r| r.unread > 0 && !self.is_muted(&r.conv_id))
            .map(|r| (r.conv_id.clone(), r.ty, self.display_title(r).to_string(), r.avatar_url.clone(), r.unread, r.ts))
            .collect()
    }

    /// Vừa kết bạn / huỷ kết bạn với `user_id` → đổi nhãn "Người lạ" ngay.
    pub fn set_stranger(&mut self, user_id: &str, is_stranger: bool, cx: &mut Context<Self>) {
        log::info!(
            "set_stranger({user_id}, {is_stranger}): row={:?}",
            self.rows.iter().find(|r| r.conv_id == user_id).map(|r| (r.ty, r.is_oa, r.is_stranger))
        );
        if let Some(row) = self.row_mut(user_id) {
            if row.ty == ThreadType::User && !row.is_oa {
                row.is_stranger = is_stranger;
                cx.notify();
            }
        }
    }

    /// "Đánh Dấu Đã Đọc" từ nơi khác (Hộp thư đến).
    pub fn mark_read_public(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        self.mark_read(conv_id, cx);
    }

    /// "Đánh Dấu Đã Đọc": xoá badge + đặt mốc đã đọc trên server.
    fn mark_read(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if let Some(row) = self.row_mut(conv_id) {
            row.unread = 0;
        }
        let (client, id) = (self.client.clone(), conv_id.to_string());
        ui::api_detached(cx, move || client.mark_read(&id, 0));
        cx.notify();
    }

    fn toggle_favorite(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if !self.favorites.remove(conv_id) {
            self.favorites.insert(conv_id.to_string());
        }
        settings::set_string_list(&self.client.setting_key(KEY_FAVORITES), self.favorites.iter().cloned());
        self.resort();
        cx.notify();
    }

    /// "Đóng trò chuyện": ẩn khỏi danh sách tới khi có tin mới (hoặc mở lại từ danh bạ/hồ sơ).
    fn close_conversation(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let Some(ts) = self.row_by_id(conv_id).map(|r| r.ts) else { return };
        self.closed.insert(conv_id.to_string(), ts);
        save_map(&self.client.setting_key(KEY_CLOSED), &self.closed);
        self.show_toast("Đã đóng trò chuyện — sẽ hiện lại khi có tin mới", false, cx);
    }

    /// Popup sửa ghi chú riêng (chỉ lưu trên máy này).
    fn edit_note(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let current = self.notes.get(conv_id).cloned().unwrap_or_default();
        let dialog = cx.new(|cx| {
            PromptDialog::new(
                if current.is_empty() { "Thêm ghi chú" } else { "Sửa ghi chú" },
                "Ghi chú chỉ hiển thị cho bạn (lưu trên máy này). Để trống để xoá.",
                "Bấm để thêm ghi chú",
                current,
                "Lưu",
                cx,
            )
        });
        let id = conv_id.to_string();
        cx.subscribe(&dialog, move |this, _, PromptResult(text), cx| {
            if text.is_empty() {
                this.notes.remove(&id);
            } else {
                this.notes.insert(id.clone(), text.clone());
            }
            save_map(&this.client.setting_key(KEY_NOTES), &this.notes);
            cx.emit(ConvListEvent::NoteChanged);
            cx.notify();
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Popup đặt biệt danh bạn bè → /friend-alias (đồng bộ Zalo) + đổi tên hiển thị tại chỗ.
    fn edit_alias(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let Some(row) = self.row_by_id(conv_id) else { return };
        let real_name = row.title.clone();
        let current = self.aliases.get(conv_id).cloned().unwrap_or_default();
        let dialog = cx.new(|cx| {
            PromptDialog::new(
                "Thêm Biệt danh Bạn bè",
                format!("Biệt danh cho {real_name} (đồng bộ lên Zalo). Để trống để xoá biệt danh."),
                real_name.clone(),
                current,
                "Lưu",
                cx,
            )
        });
        let id = conv_id.to_string();
        cx.subscribe(&dialog, move |this, _, PromptResult(alias), cx| {
            let (id, alias, real_name) = (id.clone(), alias.clone(), real_name.clone());
            let ok_text = if alias.is_empty() { "Đã xoá biệt danh".to_string() } else { format!("Đã đặt biệt danh “{alias}”") };
            let (id2, alias2) = (id.clone(), alias.clone());
            this.run_api(
                move |client| client.set_friend_alias(&id2, &alias2),
                ok_text,
                move |this, cx| {
                    if alias.is_empty() {
                        this.aliases.remove(&id);
                    } else {
                        this.aliases.insert(id.clone(), alias.clone());
                    }
                    save_map(&this.client.setting_key(KEY_ALIASES), &this.aliases);
                    let title = if alias.is_empty() { real_name } else { alias };
                    cx.emit(ConvListEvent::Renamed { thread_id: id, title });
                    cx.notify();
                },
                cx,
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Hỏi xác nhận rồi mới chạy `then` (xoá bạn / chặn).
    fn confirm(
        &mut self,
        title: String,
        body: String,
        label: &'static str,
        then: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let dialog = cx.new(|cx| ConfirmDialog::new(title, body, label, true, cx));
        cx.subscribe(&dialog, move |this, _, _: &Confirmed, cx| then(this, cx)).detach();
        ui::open_modal(dialog, cx);
    }

    fn remove_friend(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let Some(row) = self.row_by_id(conv_id) else { return };
        let name = self.display_title(row).to_string();
        let id = conv_id.to_string();
        self.confirm(
            format!("Xoá '{name}'"),
            format!("Bạn có chắc muốn xoá {name} khỏi danh sách bạn bè không?"),
            "Xoá Bạn",
            move |this, cx| {
                let id = id.clone();
                let id2 = id.clone();
                this.run_api(
                    move |client| client.remove_friend(&id2),
                    "Đã xoá bạn".into(),
                    move |this, cx| {
                        if let Some(row) = this.row_mut(&id) {
                            row.is_stranger = true;
                        }
                        cx.emit(ConvListEvent::Unfriended { thread_id: id.clone() });
                        cx.notify();
                    },
                    cx,
                );
            },
            cx,
        );
    }

    fn block_user(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let Some(row) = self.row_by_id(conv_id) else { return };
        let name = self.display_title(row).to_string();
        let id = conv_id.to_string();
        self.confirm(
            format!("Chặn '{name}'"),
            format!("{name} sẽ không thể nhắn tin cho bạn nữa. Bạn có chắc muốn chặn không?"),
            "Chặn",
            move |this, cx| {
                let id = id.clone();
                this.run_api(move |client| client.block_user(&id), "Đã chặn".into(), |_, _| {}, cx);
            },
            cx,
        );
    }

    /// "Rời nhóm trong im lặng" (Zalo) / "Rời nhóm" (Lotus: giao thức không có kiểu rời im lặng → nói rõ
    /// trong hộp xác nhận). Rời xong thì ẩn hội thoại; tin cũ vẫn còn trên máy.
    fn leave_group(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        let Some(row) = self.row_by_id(conv_id) else { return };
        let name = self.display_title(row).to_string();
        let id = conv_id.to_string();
        let silent = self.client.is_zalo();
        let body = if silent {
            format!("Bạn sẽ rời nhóm “{name}”. Nhóm không hiện thông báo bạn đã rời, và bạn không nhận tin nhắn của nhóm nữa.")
        } else {
            format!(
                "Bạn sẽ rời nhóm “{name}” và không nhận tin nhắn của nhóm nữa.\n\nLưu ý: {} không hỗ trợ rời trong im lặng — các thành viên sẽ thấy thông báo bạn đã rời nhóm.",
                self.client.kind().service_name()
            )
        };
        self.confirm(
            format!("Rời nhóm '{name}'"),
            body,
            "Rời nhóm",
            move |this, cx| {
                let (id, gid) = (id.clone(), id.clone());
                let done = if silent { "Đã rời nhóm trong im lặng" } else { "Đã rời nhóm" };
                this.run_api(
                    move |client| client.leave_group(&gid, silent),
                    done.into(),
                    move |this, cx| {
                        // Thông báo "đã rời nhóm" có thể tới ngay sau đó → mốc ẩn lùi thêm 2 phút để nó không
                        // làm hội thoại hiện lại. Được thêm vào nhóm về sau thì tin mới vẫn mở lại như thường.
                        this.closed.insert(id.clone(), now_ms() + 120_000);
                        save_map(&this.client.setting_key(KEY_CLOSED), &this.closed);
                        if this.selected.as_deref() == Some(id.as_str()) {
                            this.selected = None;
                            cx.emit(ConvListEvent::CloseThread { thread_id: id.clone() });
                        }
                        cx.notify();
                    },
                    cx,
                );
            },
            cx,
        );
    }

    /// "Mời Vào Nhóm › <nhóm>": thêm người của DM này vào nhóm đã chọn.
    fn invite_to_group(&mut self, user_id: &str, group_id: &str, group_name: &str, cx: &mut Context<Self>) {
        let (uid, gid) = (user_id.to_string(), group_id.to_string());
        self.run_api(
            move |client| client.add_group_members(&gid, &[uid]),
            format!("Đã mời vào nhóm {group_name}"),
            |_, _| {},
            cx,
        );
    }

    /// Tắt âm trong `secs` giây (`-1` = vô thời hạn, `UNTIL_8AM`) hoặc bật âm lại (`None`).
    fn set_mute(&mut self, conv_id: &str, secs: Option<i64>, cx: &mut Context<Self>) {
        let Some(ty) = self.row_by_id(conv_id).map(|r| r.ty) else { return };
        let secs = secs.map(|s| if s == UNTIL_8AM { secs_until_8am() } else { s });
        let on_server = self.mute_on_server();
        let map = if on_server { &mut self.server_muted } else { &mut self.muted };
        let before = map.get(conv_id).copied();
        match secs {
            Some(s) => map.insert(conv_id.to_string(), if s < 0 { -1 } else { now_ms() + s * 1000 }),
            None => map.remove(conv_id),
        };
        if !on_server {
            // Dọn các mốc đã hết hạn.
            let now = now_ms();
            self.muted.retain(|_, until| *until < 0 || *until > now);
            save_map(&self.client.setting_key(KEY_MUTED), &self.muted);
        }
        cx.notify();
        let id = conv_id.to_string();
        let ok_text = if secs.is_some() { "Đã tắt âm hội thoại" } else { "Đã bật âm hội thoại" };
        if on_server {
            let (client, conv) = (self.client.clone(), id.clone());
            ui::api(cx, move || client.set_mute(&id, ty, secs.is_some(), secs.unwrap_or(-1)), move |this, result, cx| match result {
                Ok(_) => this.show_toast(ok_text, false, cx),
                Err(e) => {
                    // Máy chủ không nhận → trả về trạng thái cũ.
                    this.apply_server_mute(&conv, before.unwrap_or(0), cx);
                    this.show_toast(format!("Lỗi: {}", e.message), true, cx);
                }
            });
            return;
        }
        self.run_api(
            move |client| client.set_mute(&id, ty, secs.is_some(), secs.unwrap_or(-1)),
            ok_text.into(),
            |_, _| {},
            cx,
        );
    }

    /// Một mục menu (chữ, không icon) kiểu Discord. `danger` → chữ đỏ, hover nền đỏ.
    pub(crate) fn menu_item(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, enabled: bool, danger: bool) -> Stateful<Div> {
        let color = if !enabled {
            theme::TEXT_DISABLED
        } else if danger {
            theme::RED
        } else {
            theme::TEXT
        };
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(8.))
            .py(px(7.))
            .rounded(px(4.))
            .text_color(rgb(color))
            .when(enabled, |d| {
                d.cursor_pointer().hover(move |s| {
                    if danger { s.bg(rgb(theme::RED)).text_color(rgb(theme::WHITE)) } else { s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)) }
                })
            })
            .child(div().flex_1().min_w_0().truncate().child(label.into()))
    }

    /// Rê vào một mục thường → đóng flyout đang mở.
    fn unhover(cx: &mut Context<Self>) -> impl Fn(&bool, &mut Window, &mut gpui::App) + 'static {
        cx.listener(|this: &mut Self, hovered: &bool, _, cx| {
            if *hovered {
                this.set_sub(SubMenu::None, cx)
            }
        })
    }

    pub(crate) fn menu_separator() -> Div {
        div().h(px(1.)).mx(px(6.)).my(px(4.)).bg(rgb(theme::SEP))
    }

    pub(crate) fn menu_panel() -> Div {
        div()
            .flex()
            .flex_col()
            .p(px(6.))
            .bg(rgb(theme::BG_MENU))
            .border_1()
            .border_color(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .shadow_lg()
            .text_size(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .occlude()
    }

    /// Menu con bên phải một mục: ngang hàng với mục đó, chạm mép cửa sổ thì tự đẩy vào trong cho thấy trọn.
    fn flyout(list: impl IntoElement) -> Div {
        div()
            .absolute()
            .left(relative(1.))
            .top(px(-6.))
            // Khe 10px nằm trong vùng của menu con → rê chuột qua không bị đóng.
            .child(anchored().snap_to_window_with_margin(Edges::all(px(8.))).child(div().pl(px(10.)).child(list)))
    }

    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let row = self.row_by_id(&menu.conv_id)?;
        let id = row.conv_id.clone();
        let ty = row.ty;
        let is_dm = ty == ThreadType::User;
        let is_friend = is_dm && !row.is_oa && !row.is_stranger;
        let title = self.display_title(row).to_string();
        let avatar = row.avatar_url.clone();
        let pinned = self.pinned.contains(&id);
        let favorite = self.favorites.contains(&id);
        let muted = self.is_muted(&id);
        let has_note = self.notes.get(&id).is_some_and(|n| !n.is_empty());
        let has_alias = self.aliases.get(&id).is_some_and(|a| !a.is_empty());
        let unread = row.unread > 0;
        let sub = menu.sub;

        // Click một mục: đóng menu rồi chạy hành động với convId của dòng.
        macro_rules! act {
            ($body:expr) => {{
                let id = id.clone();
                let f = menu_action($body);
                cx.listener(move |this: &mut Self, _, _, cx| {
                    this.close_menu(cx);
                    f(this, &id, cx);
                })
            }};
        }

        let mut panel = Self::menu_panel()
            .w(px(MENU_W))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)))
            .child(
                Self::menu_item("cm-read", "Đánh Dấu Đã Đọc", unread, false)
                    .on_hover(Self::unhover(cx))
                    .when(unread, |d| d.on_click(act!(|this: &mut Self, id: &str, cx| this.mark_read(id, cx)))),
            )
            .child(Self::menu_separator())
            .child(
                Self::menu_item("cm-pin", if pinned { "Bỏ Ghim" } else { "Ghim" }, true, false)
                    .on_hover(Self::unhover(cx))
                    .child(icons::icon("pin", 16.0, theme::TEXT_MUTED))
                    .on_click(act!(move |_: &mut Self, id: &str, cx: &mut Context<Self>| {
                        cx.emit(ConvListEvent::TogglePin { thread_id: id.to_string(), ty })
                    })),
            )
            .child(
                Self::menu_item("cm-fav", if favorite { "Xoá khỏi Ưa thích" } else { "Thêm vào Ưa thích" }, true, false)
                    .on_hover(Self::unhover(cx))
                    .child(icons::icon("star", 16.0, if favorite { theme::YELLOW } else { theme::TEXT_MUTED }))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.toggle_favorite(id, cx))),
            )
            .child(Self::menu_separator());

        if is_dm {
            let (name, avatar) = (title.clone(), avatar.clone());
            panel = panel.child(Self::menu_item("cm-profile", "Hồ sơ", true, false).on_hover(Self::unhover(cx)).on_click(act!(
                move |_: &mut Self, id: &str, cx: &mut Context<Self>| {
                    cx.emit(ConvListEvent::OpenProfile { uid: id.to_string(), name: name.clone(), avatar: avatar.clone() })
                }
            )));
        }
        // "Thêm ghi chú" + dòng phụ "Chỉ hiển thị cho bạn" (hoặc trích ghi chú hiện có).
        let note_sub: SharedString = match self.notes.get(&id) {
            Some(n) if !n.is_empty() => ui::ellipsize(n, 28).into(),
            _ => "Chỉ hiển thị cho bạn".into(),
        };
        panel = panel.child(
            div()
                .id("cm-note")
                .flex()
                .flex_col()
                .px(px(8.))
                .py(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_color(rgb(theme::TEXT))
                .hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
                .child(if has_note { "Sửa ghi chú" } else { "Thêm ghi chú" })
                .child(div().text_size(px(12.)).font_weight(FontWeight::NORMAL).text_color(rgb(theme::TEXT_DIM)).truncate().child(note_sub))
                .on_hover(Self::unhover(cx))
                .on_click(act!(|this: &mut Self, id: &str, cx| this.edit_note(id, cx))),
        );
        if is_friend {
            panel = panel.child(
                Self::menu_item("cm-alias", if has_alias { "Sửa Biệt danh Bạn bè" } else { "Thêm Biệt danh Bạn bè" }, true, false)
                    .on_hover(Self::unhover(cx))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.edit_alias(id, cx))),
            );
        }
        // Kho bảo mật (chỉ Lotus Chat: messages.setSecretArchived).
        if self.client.is_lotus() {
            panel = panel.child(if self.vault.hidden.contains(&id) {
                Self::menu_item("cm-vault", "Bỏ khỏi kho bảo mật", true, false)
                    .on_hover(Self::unhover(cx))
                    .child(icons::icon("lock", 15.0, theme::TEXT_MUTED))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.unhide_from_vault(id, cx)))
            } else {
                Self::menu_item("cm-vault", "Ẩn vào kho bảo mật", true, false)
                    .on_hover(Self::unhover(cx))
                    .child(icons::icon("lock", 15.0, theme::TEXT_MUTED))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.hide_in_vault(id, cx)))
            });
        }
        panel = panel.child(
            Self::menu_item("cm-close", "Đóng trò chuyện", true, false)
                .on_hover(Self::unhover(cx))
                .on_click(act!(|this: &mut Self, id: &str, cx| this.close_conversation(id, cx))),
        );

        if is_dm && !row.is_oa {
            panel = panel.child(Self::menu_separator());
            // ---- "Mời Vào Nhóm ›" — flyout liệt kê các nhóm có trong danh sách hội thoại ----
            let groups: Vec<(String, String, String)> = self
                .rows
                .iter()
                .filter(|r| r.ty == ThreadType::Group)
                .map(|r| (r.conv_id.clone(), self.display_title(r).to_string(), r.avatar_url.clone()))
                .collect();
            let mut invite = div().relative().child(
                Self::menu_item("cm-invite", "Mời Vào Nhóm", true, false)
                    .when(sub == SubMenu::Invite, |d| d.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
                    .child(icons::icon("chevron-right", 14.0, theme::TEXT_MUTED))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| if *hovered { this.set_sub(SubMenu::Invite, cx) }))
                    .on_click(cx.listener(|this, _, _, cx| this.set_sub(SubMenu::Invite, cx))),
            );
            if sub == SubMenu::Invite {
                let mut list = div().id("cm-invite-list").max_h(px(320.)).overflow_y_scroll().flex().flex_col();
                if groups.is_empty() {
                    list = list.child(Self::menu_item("cm-invite-empty", "Chưa có nhóm nào", false, false));
                }
                for (ix, (gid, gname, gavatar)) in groups.into_iter().enumerate() {
                    let uid = id.clone();
                    let label = gname.clone();
                    list = list.child(
                        div()
                            .id(("cm-invite-group", ix))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_color(rgb(theme::TEXT))
                            .hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
                            .child(images::avatar(&gavatar, &gname, 20.0, cx))
                            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(label)))
                            // mouse_down (không phải click): flyout nằm ngoài khung menu chính nên
                            // on_mouse_down_out của menu sẽ đóng menu trước khi kịp nhả chuột.
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.close_menu(cx);
                                    this.invite_to_group(&uid, &gid, &gname, cx);
                                }),
                            ),
                    );
                }
                invite = invite.child(
                    Self::flyout(Self::menu_panel().w(px(240.)).child(list)),
                );
            }
            panel = panel.child(invite);
            if is_friend {
                panel = panel.child(
                    Self::menu_item("cm-unfriend", "Xóa Bạn", true, false)
                        .on_hover(Self::unhover(cx))
                        .on_click(act!(|this: &mut Self, id: &str, cx| this.remove_friend(id, cx))),
                );
            }
            panel = panel.child(
                Self::menu_item("cm-block", "Chặn", true, true)
                    .on_hover(Self::unhover(cx))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.block_user(id, cx))),
            );
        }

        // ---- "Thêm vào thư mục ›" — flyout: các thư mục (✓ = đang thuộc) + "Thư mục mới…" ----
        panel = panel.child(Self::menu_separator());
        let mut folders_item = div().relative().child(
            Self::menu_item("cm-folders", "Thêm / bỏ khỏi thư mục", true, false)
                .when(sub == SubMenu::Folders, |d| d.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
                .child(icons::icon("chevron-right", 14.0, theme::TEXT_MUTED))
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| if *hovered { this.set_sub(SubMenu::Folders, cx) }))
                .on_click(cx.listener(|this, _, _, cx| this.set_sub(SubMenu::Folders, cx))),
        );
        if sub == SubMenu::Folders {
            let facts = self.facts(row);
            let mut list = Self::menu_panel().w(px(220.));
            // Nhiều thư mục → cuộn trong danh sách; "Thư mục mới…" luôn thấy.
            let mut rows = div().id("cm-folder-list").flex().flex_col().max_h(px(380.)).overflow_y_scroll();
            for (ix, folder) in self.folders.iter().enumerate() {
                let member = folder.has_member(&facts);
                let (fid, cid) = (folder.id.clone(), id.clone());
                rows = rows.child(
                    div()
                        .id(("cm-folder", ix))
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_color(rgb(theme::TEXT))
                        .hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
                        .child(icons::icon(&folder.icon, 16.0, folder.color_rgb().unwrap_or(theme::TEXT_MUTED)))
                        .child(div().flex_1().min_w_0().truncate().child(SharedString::from(folder.name.clone())))
                        .when(member, |d| d.child(icons::icon("check", 14.0, theme::GREEN)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.close_menu(cx);
                                this.toggle_in_folder(&fid, &cid, cx);
                            }),
                        ),
                );
            }
            if !self.folders.is_empty() {
                list = list.child(rows).child(Self::menu_separator());
            }
            let cid = id.clone();
            list = list.child(Self::menu_item("cm-folder-new", "Thư mục mới…", true, false).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    cx.emit(ConvListEvent::EditFolder { folder_id: None, add_conv: Some(cid.clone()) });
                }),
            ));
            folders_item = folders_item.child(Self::flyout(list));
        }
        panel = panel.child(folders_item);

        // ---- "Tắt âm @tên ›" (flyout mốc thời gian) / "Bật âm" khi đang tắt ----
        panel = panel.child(Self::menu_separator());
        let at_name = format!("@{}", ui::ellipsize(&title, 16));
        if muted {
            panel = panel.child(
                Self::menu_item("cm-unmute", format!("Bật âm {at_name}"), true, false)
                    .on_hover(Self::unhover(cx))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.set_mute(id, None, cx))),
            );
        } else {
            let mut mute = div().relative().child(
                Self::menu_item("cm-mute", format!("Tắt âm {at_name}"), true, false)
                    .when(sub == SubMenu::Mute, |d| d.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
                    .child(icons::icon("chevron-right", 14.0, theme::TEXT_MUTED))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| if *hovered { this.set_sub(SubMenu::Mute, cx) }))
                    .on_click(cx.listener(|this, _, _, cx| this.set_sub(SubMenu::Mute, cx))),
            );
            if sub == SubMenu::Mute {
                let mut list = Self::menu_panel().w(px(210.));
                for (ix, (label, secs)) in MUTE_PRESETS.iter().enumerate() {
                    let (id, secs) = (id.clone(), *secs);
                    list = list.child(Self::menu_item(("cm-mute-preset", ix), *label, true, false).on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            this.set_mute(&id, Some(secs), cx);
                        }),
                    ));
                }
                // Mục cuối menu → flyout neo ĐÁY để không tràn xuống dưới cửa sổ.
                mute = mute.child(Self::flyout(list));
            }
            panel = panel.child(mute);
        }
        if ty == ThreadType::Group {
            let label = if self.client.is_zalo() { "Rời nhóm trong im lặng" } else { "Rời nhóm" };
            panel = panel.child(Self::menu_separator()).child(
                Self::menu_item("cm-leave", label, true, true)
                    .on_hover(Self::unhover(cx))
                    .on_click(act!(|this: &mut Self, id: &str, cx| this.leave_group(id, cx))),
            );
        }

        Some(
            deferred(anchored().position(menu.pos).snap_to_window_with_margin(Edges::all(px(8.))).child(panel))
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// Đã cuộn xuống quá ~3 dòng → hiện nút "Lên đầu danh sách". GPUI tự notify view khi danh sách
    /// cuộn nên đọc offset lúc vẽ là đủ.
    fn is_scrolled_down(&self) -> bool {
        let offset = self.scroll.0.borrow().base_handle.offset();
        -f32::from(offset.y) > 200.0
    }

    fn render_toast(&self) -> Option<AnyElement> {
        let (text, is_error) = self.toast.as_ref()?;
        Some(
            div()
                .flex_none()
                .mx(px(8.))
                .mb(px(6.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(6.))
                .bg(rgb(if *is_error { theme::RED } else { theme::BG_MENU }))
                .text_size(px(13.))
                .text_color(rgb(theme::WHITE))
                .child(text.clone())
                .into_any_element(),
        )
    }

    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = &self.rows[ix];
        let pinned = self.pinned.contains(&row.conv_id);
        let favorite = self.favorites.contains(&row.conv_id);
        let muted = self.is_muted(&row.conv_id);
        let selected = self.selected.as_deref() == Some(row.conv_id.as_str());
        // Dòng đang mở menu chuột phải → giữ nền hover (như Discord).
        let menu_open = self.menu.as_ref().is_some_and(|m| m.conv_id == row.conv_id);
        let unread = row.unread;
        let time = Self::format_time(row.ts);
        let title = self.display_title(row).to_string();
        let conv_id = row.conv_id.clone();
        let tags = self.row_tags(row);

        div()
            .id(("conv", ix))
            .h(px(ROW_H))
            .px(px(8.))
            .py(px(1.))
            .child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(selected, |d| d.bg(rgb(theme::BG_SELECTED)))
                    .when(!selected && menu_open, |d| d.bg(rgb(theme::BG_HOVER)))
                    .when(!selected, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    // Tắt âm → mờ cả dòng (như kênh bị tắt tiếng của Discord), trừ khi đang mở.
                    .when(muted && !selected, |d| d.opacity(0.55))
                    .child(images::avatar(&row.avatar_url, &row.title, 34.0, cx))
                    // Cột giữa: [tên (cắt …)] [OA] [Người lạ] / preview
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    // Nhóm: "#" trước tên, như tiêu đề khung chat nhóm.
                                    .when(row.ty == ThreadType::Group, |d| {
                                        d.child(
                                            div()
                                                .flex_none()
                                                .text_size(px(16.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::TEXT_FAINT))
                                                .child("#"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(15.))
                                            .map(|d| {
                                                if unread > 0 && !muted {
                                                    // đậm + sáng khi chưa đọc
                                                    d.font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_BRIGHT))
                                                } else if selected {
                                                    d.font_weight(FontWeight::MEDIUM).text_color(rgb(theme::WHITE))
                                                } else {
                                                    d.font_weight(FontWeight::MEDIUM).text_color(rgb(theme::TEXT))
                                                }
                                            })
                                            .child(SharedString::from(title)),
                                    )
                                    .when(favorite, |d| d.child(icons::icon("star", 12.0, theme::YELLOW)))
                                    .when(row.is_oa, |d| d.child(ui::oa_badge()))
                                    .when(row.is_stranger, |d| d.child(ui::stranger_badge()))
                                    .when(row.is_ignored, |d| d.child(ui::ignored_badge()))
                                    // Nhãn màu của thư mục chứa hội thoại (kiểu Telegram).
                                    .children(tags.into_iter().take(2).map(|(name, color)| {
                                        // Cùng khung với nhãn OA / Người lạ (ui::badge): cao 16px, chữ giữa nhãn.
                                        div()
                                            .flex_none()
                                            .max_w(px(80.))
                                            .h(px(16.))
                                            .line_height(px(16.))
                                            .pt(px(2.))
                                            .flex()
                                            .items_center()
                                            .px(px(5.))
                                            .rounded(px(4.))
                                            .bg(theme::alpha(color, 0.22))
                                            .text_size(px(10.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(color))
                                            .child(div().min_w_0().truncate().child(SharedString::from(name)))
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_size(px(12.))
                                    .text_color(rgb(theme::TEXT_DIM))
                                    .when(!row.preview_sender.is_empty(), |d| {
                                        let color = if row.preview_sender == "Bạn" {
                                            rgb(theme::TEXT_MUTED)
                                        } else {
                                            theme::name_color_in(&row.conv_id, &row.preview_color)
                                        };
                                        d.child(
                                            div()
                                                .flex_none()
                                                .max_w(px(130.))
                                                .truncate()
                                                .text_color(color)
                                                .child(SharedString::from(format!("{}:\u{a0}", row.preview_sender))),
                                        )
                                    })
                                    .child(div().min_w_0().truncate().child(super::emoji::rich_text(row.preview.clone(), 12.0))),
                            ),
                    )
                    // Cột phải: [pin + thời gian] ở TRÊN, badge chưa đọc ở DƯỚI.
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.))
                                    .when(muted, |d| d.child(icons::icon("volume-mute", 13.0, theme::TEXT_DIM)))
                                    .when(pinned, |d| d.child(icons::icon("pin", 13.0, theme::TEXT_DIM)))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgb(theme::TEXT_DIM))
                                            .child(SharedString::from(time)),
                                    ),
                            )
                            .when(unread > 0, |d| {
                                d.child(
                                    div()
                                        .min_w(px(18.))
                                        .h(px(18.))
                                        .px(px(5.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(9.))
                                        .bg(rgb(if muted { theme::GREY_BTN } else { theme::RED }))
                                        .text_color(rgb(theme::WHITE))
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::BOLD)
                                        .child(SharedString::from(if unread > 99 {
                                            "99+".to_string()
                                        } else {
                                            unread.to_string()
                                        })),
                                )
                            }),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select_row(ix, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.open_menu(&conv_id, event.position, cx)),
            )
            .into_any_element()
    }
}

impl ConversationList {
    /// Một nút nửa hàng ở đầu sidebar (icon + chữ).
    fn top_button(id: &'static str, icon: &str, label: &'static str) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .flex_1()
            .min_w_0()
            .px(px(6.))
            .py(px(8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(px(6.))
            .text_size(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(theme::TEXT_MUTED))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::TEXT)))
            .child(icons::icon(icon, 18.0, theme::TEXT_MUTED))
            .child(div().min_w_0().truncate().child(label))
    }

    /// Mục "Kho bảo mật" dưới "Bạn bè": ổ khoá + số hội thoại trong kho; đang mở → nổi bật, bấm để khoá.
    fn render_vault_entry(&self, cx: &mut Context<Self>) -> AnyElement {
        let (open, count) = (self.vault.open, self.vault.hidden.len());
        let tip = match (self.vault.has_pin, open) {
            (false, _) => "Đặt mã khóa 6 số để ẩn các đoạn chat riêng tư",
            (true, false) => "Nhập mã khóa để xem các đoạn chat đã ẩn",
            (true, true) => "Khóa kho bảo mật và quay lại danh sách",
        };
        let fg = if open { theme::WHITE } else { theme::TEXT_MUTED };
        div()
            .id("vault-entry")
            .flex_none()
            .mx(px(8.))
            .px(px(8.))
            .py(px(8.))
            .flex()
            .items_center()
            .gap(px(12.))
            .rounded(px(6.))
            .text_size(px(15.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(fg))
            .cursor_pointer()
            .when(open, |d| d.bg(rgb(theme::BG_SELECTED)))
            .when(!open, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::TEXT))))
            .child(div().w(px(22.)).flex().justify_center().child(icons::icon("lock", 18.0, fg)))
            .child(div().flex_1().child(if open { "Khóa kho bảo mật" } else { "Kho bảo mật" }))
            .when(count > 0 && self.vault.has_pin, |d| {
                d.child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(count.to_string())))
            })
            .tooltip(ui::tip(tip))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_vault(cx)))
            .into_any_element()
    }
}

impl Render for ConversationList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Bỏ các hội thoại đã "đóng" khỏi danh sách hiển thị.
        self.visible = (0..self.rows.len()).filter(|&ix| !self.is_closed(&self.rows[ix])).collect();
        let vault_open = self.vault.open;
        // Kho đang mở → màn kho chỉ gồm các hội thoại trong kho; ngoài ra không bao giờ vẽ chúng.
        let folder = if vault_open {
            None
        } else {
            self.active_folder.as_ref().and_then(|id| self.folders.iter().find(|f| &f.id == id)).cloned()
        };
        let in_vault = |this: &Self, ix: usize| this.vault.hidden.contains(&this.rows[ix].conv_id);
        self.shown = match &folder {
            _ if vault_open => self.visible.iter().copied().filter(|&ix| in_vault(self, ix)).collect(),
            Some(f) => {
                self.visible.iter().copied().filter(|&ix| !in_vault(self, ix) && f.matches(&self.facts(&self.rows[ix]))).collect()
            }
            None => self.visible.iter().copied().filter(|&ix| !in_vault(self, ix)).collect(),
        };
        let caption: SharedString = match &folder {
            _ if vault_open => "Kho bảo mật · đang mở".into(),
            Some(f) => format!("Thư mục · {}", f.name).into(),
            None => "Tin nhắn trực tiếp".into(),
        };
        let folder_id = folder.as_ref().map(|f| f.id.clone());
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_SIDEBAR))
            // Header kiểu "tên server" của Discord.
            .child(
                div()
                    .h(px(48.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(16.))
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(self.client.kind().service_name())
                    .child(icons::icon("chevron-down", 14.0, theme::TEXT_BRIGHT)),
            )
            // Hai nút chia đôi: "Bạn bè" (mở danh bạ) bên trái, "Tạo nhóm" bên phải.
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap(px(4.))
                    .mx(px(8.))
                    .mt(px(4.))
                    .child(
                        Self::top_button("friends", "members", "Bạn bè")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ConvListEvent::FriendsRequested))),
                    )
                    .child(
                        Self::top_button("create-group", "addmember", "Tạo nhóm")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ConvListEvent::CreateGroupRequested))),
                    ),
            )
            .when(self.client.is_lotus(), |d| d.child(self.render_vault_entry(cx)))
            // Nhãn category.
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .px(px(16.))
                    .pt(px(16.))
                    .pb(px(4.))
                    .child(div().flex_1().min_w_0().truncate().child(ui::caption(caption)))
                    .when_some(folder_id.clone(), |d, id| {
                        d.child(
                            div()
                                .id("folder-edit")
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(rgb(theme::TEXT_DIM))
                                .cursor_pointer()
                                .hover(|s| s.text_color(rgb(theme::TEXT)))
                                .child("Sửa")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ConvListEvent::EditFolder { folder_id: Some(id.clone()), add_conv: None })
                                })),
                        )
                    }),
            )
            .when(vault_open, |d| {
                let link = |id: &'static str, label: &'static str| {
                    div()
                        .id(id)
                        .text_size(px(12.))
                        .text_color(rgb(theme::TEXT_DIM))
                        .cursor_pointer()
                        .hover(|s| s.text_color(rgb(theme::TEXT)))
                        .child(label)
                };
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .gap(px(12.))
                        .px(px(16.))
                        .pb(px(6.))
                        .child(link("vault-change", "Đổi mã bảo vệ").on_click(
                            cx.listener(|this, _, _, cx| this.open_vault_dialog(VaultMode::Change, None, cx)),
                        ))
                        .child(link("vault-remove", "Xóa mã bảo vệ").on_click(
                            cx.listener(|this, _, _, cx| this.open_vault_dialog(VaultMode::Remove, None, cx)),
                        )),
                )
                .when(self.shown.is_empty(), |d| {
                    d.child(
                        div()
                            .flex_none()
                            .px(px(16.))
                            .py(px(12.))
                            .text_size(px(13.))
                            .text_color(rgb(theme::TEXT_DIM))
                            .child("Kho bảo mật đang trống. Chuột phải một hội thoại → “Ẩn vào kho bảo mật”."),
                    )
                })
            })
            .when(folder_id.is_some() && self.shown.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .px(px(16.))
                        .py(px(12.))
                        .text_size(px(13.))
                        .text_color(rgb(theme::TEXT_DIM))
                        .child("Thư mục chưa có hội thoại nào. Chuột phải một hội thoại → “Thêm / bỏ khỏi thư mục”, hoặc bấm “Sửa”."),
                )
            })
            // Danh sách hội thoại (+ nút "Lên đầu danh sách" khi đã cuộn xuống).
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        uniform_list(
                            "conversations",
                            self.shown.len(),
                            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                                range
                                    .filter_map(|ix| this.shown.get(ix).copied())
                                    .map(|ix| this.render_row(ix, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .flex_1(),
                    )
                    .when(self.is_scrolled_down(), |d| {
                        d.child(
                            div()
                                .id("conv-scroll-top")
                                .absolute()
                                .right(px(14.))
                                .bottom(px(12.))
                                .size(px(36.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(rgb(theme::BG_PANEL))
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .shadow_lg()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BLURPLE)))
                                .occlude()
                                .child(icons::icon("arrow-up", 18.0, theme::TEXT_BRIGHT))
                                .tooltip(ui::tip("Lên đầu danh sách"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .children(self.render_toast())
            .children(self.render_menu(cx))
            // User panel (góc dưới).
            .child(
                div()
                    .h(px(52.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .bg(rgb(theme::BG_PANEL))
                    // Avatar + tên + SĐT của tài khoản đang đăng nhập; rê chuột → đủ thông tin, bấm → hồ sơ.
                    .child({
                        let account = self.account.clone();
                        let known = !account.uid.is_empty();
                        let subtitle = if account.phone.is_empty() { "Trực tuyến".to_string() } else { account.phone.clone() };
                        let details: Vec<String> = [
                            ("", account.name.to_string()),
                            ("SĐT: ", account.phone.clone()),
                            ("Tên người dùng: ", account.username.clone()),
                            ("Ngày sinh: ", account.birthday.clone()),
                            ("Trạng thái: ", account.status.clone()),
                            ("Gói: ", account.package.clone()),
                            ("ID: ", account.uid.clone()),
                        ]
                        .into_iter()
                        .filter(|(_, value)| !value.is_empty())
                        .map(|(label, value)| format!("{label}{value}"))
                        .collect();
                        div()
                            .id("up-account")
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .p(px(4.))
                            .rounded(px(4.))
                            .child(
                                div()
                                    .relative()
                                    .flex_none()
                                    .child(images::avatar(&account.avatar, &account.name, 32.0, cx))
                                    // chấm xanh "trực tuyến" kiểu Discord
                                    .child(
                                        div()
                                            .absolute()
                                            .right(px(-2.))
                                            .bottom(px(-2.))
                                            .size(px(12.))
                                            .rounded_full()
                                            .bg(rgb(theme::GREEN))
                                            .border_2()
                                            .border_color(rgb(theme::BG_PANEL)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(theme::TEXT_BRIGHT))
                                            .child(account.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(12.))
                                            .text_color(rgb(theme::TEXT_MUTED))
                                            .child(subtitle),
                                    ),
                            )
                            .when(known, |d| {
                                d.cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                                    .tooltip(ui::tip(details.join("\n")))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(ConvListEvent::OpenProfile {
                                            uid: account.uid.clone(),
                                            name: account.name.to_string(),
                                            avatar: account.avatar.clone(),
                                        })
                                    }))
                            })
                    })
                    .child(ui::icon_button("up-mic", "mic", "Micro"))
                    .child(ui::icon_button("up-logout", "logout", "Đăng xuất").on_click(
                        cx.listener(|_, _, _, cx| cx.emit(ConvListEvent::LogoutRequested)),
                    ))
                    .child(
                        ui::icon_button("up-settings", "gear", "Cài đặt")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ConvListEvent::SettingsRequested))),
                    ),
            )
    }
}
