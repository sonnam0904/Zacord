// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thư mục hội thoại (kiểu Telegram): người dùng tự tạo thư mục (tên + icon + màu nhãn), chọn hội thoại
// cụ thể và/hoặc LOẠI hội thoại (bạn bè / người lạ / nhóm / Official Account) hiện trong thư mục, cộng
// danh sách loại trừ (hội thoại cụ thể, đã tắt âm, đã đọc). Rail bên trái liệt kê các thư mục; bấm một
// thư mục → danh sách hội thoại chỉ còn các hội thoại khớp; bấm icon Zacord → hiện tất cả.
//
// Trạng thái LOCAL (settings `chatFolders`), giống ghim / ưa thích / ghi chú.

use std::collections::HashSet;

use gpui::{
    App, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Stateful, Window, div,
    prelude::*, px, rgb,
};
use serde_json::{Value, json};

use crate::bridge::{AccountKind, ThreadType};
use crate::settings;
use crate::theme;
use crate::ui::message_dialogs::{PickItem, PickListDialog, PickResult};
use crate::ui::text_input::TextInput;
use crate::ui::{self, AppEvent, icons, images};

const KEY: &str = "chatFolders";
const KEY_ACTIVE: &str = "activeChatFolder";
const KEY_GREY_MIGRATED: &str = "chatFoldersStrangerGrey";

/// Loại hội thoại có thể đưa vào thư mục: (khoá, nhãn).
pub const INCLUDE_TYPES: &[(&str, &str)] =
    &[("contacts", "Bạn bè"), ("non_contacts", "Người lạ"), ("groups", "Nhóm"), ("oa", "Official Account")];
/// Loại hội thoại riêng của Lotus Chat (tab "Convo" / "Mặc kệ" của app Lotus).
pub const LOTUS_TYPES: &[(&str, &str)] = &[("convo", "Convo"), ("ignored", "Mặc kệ")];
/// Loại hội thoại của Telegram (như màn Thư mục chat của app Telegram).
pub const TELEGRAM_TYPES: &[(&str, &str)] =
    &[("contacts", "Danh bạ"), ("non_contacts", "Ngoài danh bạ"), ("groups", "Nhóm"), ("channels", "Kênh"), ("bots", "Bot")];
/// Loại hội thoại có thể loại trừ.
pub const EXCLUDE_TYPES: &[(&str, &str)] = &[("muted", "Đã tắt âm"), ("read", "Đã đọc")];
/// Bảng màu nhãn (chỉ số lưu trong `ChatFolder::color`).
/// Màu cuối (xám) = màu nhãn "Người lạ" — dùng cho thư mục Người lạ mặc định.
pub const COLORS: &[u32] = &[0xe5534b, 0xf0883e, 0x8b6cf0, 0x3fb950, 0x2fa8d8, 0x4f7ff0, 0xe0567f, GREY];
const GREY: u32 = 0x80848e;
const GREY_IX: usize = 7;
/// Màu cũ (xanh) của thư mục Người lạ mặc định — bản trước dùng màu này.
const OLD_STRANGER_COLOR: usize = 4;
const GROUPS_FOLDER_ID: &str = "default-groups";
const STRANGER_FOLDER_ID: &str = "default-non_contacts";
/// Icon chọn được cho thư mục.
pub const ICONS: &[&str] = &[
    "folder", "hash", "bubble", "person", "members", "star", "heart", "briefcase", "home", "book", "school", "gamepad", "music",
    "bell", "megaphone", "wallet", "gift", "bookmark", "phone", "image", "at", "pin", "clock", "gear", "sticker",
];

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ChatFolder {
    pub id: String,
    pub name: String,
    pub icon: String,
    /// Chỉ số trong `COLORS`; None = không gắn nhãn màu.
    pub color: Option<usize>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub types: Vec<String>,
    pub exclude_types: Vec<String>,
    /// Thư mục đồng bộ từ Telegram mà người dùng đã chọn lại icon / màu trong Zacord → giữ khi đồng bộ.
    pub custom_look: bool,
}

/// Thông tin một hội thoại cần để xét thuộc thư mục.
pub struct ConvFacts<'a> {
    pub id: &'a str,
    pub group: bool,
    pub oa: bool,
    pub stranger: bool,
    pub unread: bool,
    pub muted: bool,
    /// Lotus: tab "Mặc kệ" (Không làm phiền).
    pub ignored: bool,
    /// Lotus: hội thoại Convo.
    pub convo: bool,
    /// Telegram: kênh phát tin (loại "channels", tách khỏi "groups").
    pub channel: bool,
    /// Telegram: chat với bot (loại "bots").
    pub bot: bool,
    /// Telegram: nằm trong Lưu trữ (loại trừ được bằng "archived").
    pub archived: bool,
}

impl ChatFolder {
    pub fn new_empty() -> Self {
        ChatFolder { id: format!("f{}", chrono::Utc::now().timestamp_millis()), icon: "folder".into(), ..Default::default() }
    }

    /// Thư mục đồng bộ từ máy chủ (Telegram) — id mang tiền tố "tg-"; nội dung do máy chủ quyết định.
    pub fn is_synced(&self) -> bool {
        self.id.starts_with(SYNCED_PREFIX)
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let list = |k: &str| -> Vec<String> {
            v.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
        };
        let id = s("id");
        if id.is_empty() {
            return None;
        }
        Some(ChatFolder {
            id,
            name: s("name"),
            icon: Some(s("icon")).filter(|i| ICONS.contains(&i.as_str())).unwrap_or_else(|| "folder".into()),
            color: v.get("color").and_then(Value::as_u64).map(|c| c as usize).filter(|&c| c < COLORS.len()),
            include: list("include"),
            exclude: list("exclude"),
            types: list("types"),
            exclude_types: list("excludeTypes"),
            custom_look: v.get("customLook").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "icon": self.icon,
            "color": self.color,
            "include": self.include,
            "exclude": self.exclude,
            "types": self.types,
            "excludeTypes": self.exclude_types,
            "customLook": self.custom_look,
        })
    }

    /// Thư mục chỉ gồm đúng một loại `ty` (vd chỉ "non_contacts") — nhãn của nó trùng nhãn sẵn có ("Người lạ",
    /// "OA") nên không vẽ thêm ở dòng hội thoại.
    pub fn is_only_type(&self, ty: &str) -> bool {
        self.include.is_empty() && self.types.len() == 1 && self.types[0] == ty
    }

    pub fn color_rgb(&self) -> Option<u32> {
        self.color.and_then(|c| COLORS.get(c).copied())
    }

    /// Hội thoại `f` có hiện trong thư mục này không. Loại trừ thắng; rồi hội thoại được chọn riêng; rồi loại.
    pub fn matches(&self, f: &ConvFacts) -> bool {
        let has = |list: &[String], k: &str| list.iter().any(|x| x == k);
        if has(&self.exclude, f.id)
            || (f.muted && has(&self.exclude_types, "muted"))
            || (!f.unread && has(&self.exclude_types, "read"))
            || (f.archived && has(&self.exclude_types, "archived"))
        {
            return false;
        }
        if has(&self.include, f.id) {
            return true;
        }
        if f.convo {
            return has(&self.types, "convo");
        }
        if f.ignored && has(&self.types, "ignored") {
            return true;
        }
        // Telegram tách kênh phát tin khỏi nhóm, bot khỏi người dùng.
        if f.channel {
            return has(&self.types, "channels");
        }
        if f.bot {
            return has(&self.types, "bots");
        }
        let dm = !f.group && !f.oa;
        (f.group && has(&self.types, "groups"))
            || (f.oa && has(&self.types, "oa"))
            || (dm && f.stranger && has(&self.types, "non_contacts"))
            || (dm && !f.stranger && has(&self.types, "contacts"))
    }

    /// Hội thoại thuộc thư mục (dấu ✓ ở menu): đang hiện trong thư mục, hoặc được chọn đích danh nhưng tạm ẩn vì đã đọc /
    /// tắt âm.
    pub fn has_member(&self, f: &ConvFacts) -> bool {
        self.matches(f) || (self.include.iter().any(|x| x == f.id) && !self.exclude.iter().any(|x| x == f.id))
    }

    /// Đưa hội thoại `f` vào (`member = true`) / ra khỏi thư mục, sao cho sau đó `matches(f) == member`.
    pub fn set_member(&mut self, f: &ConvFacts, member: bool) {
        if member {
            self.exclude.retain(|x| x != f.id);
            if !self.matches(f) && !self.include.iter().any(|x| x == f.id) {
                self.include.push(f.id.to_string());
            }
        } else {
            self.include.retain(|x| x != f.id);
            // Vẫn khớp nhờ LOẠI hội thoại → loại trừ đích danh.
            if self.matches(f) {
                self.exclude.push(f.id.to_string());
            }
        }
    }

    fn is_valid(&self) -> bool {
        !self.name.trim().is_empty() && (!self.include.is_empty() || !self.types.is_empty())
    }
}

const SYNCED_PREFIX: &str = "tg-";

/// Ghép thư mục vừa lấy từ máy chủ (`remote`, đúng thứ tự của dịch vụ) vào danh sách đang có: thư mục đồng bộ
/// xếp theo thứ tự máy chủ, "Nhóm" tạo sẵn đứng trên cùng, thư mục tự tạo khác giữ nguyên phía sau; thư mục đồng bộ không còn trên
/// máy chủ thì bỏ. Icon / màu người dùng đã chọn lại trên máy cho thư mục đồng bộ được giữ.
pub fn merge_synced(local: &[ChatFolder], remote: Vec<ChatFolder>) -> Vec<ChatFolder> {
    let mut out: Vec<ChatFolder> = remote
        .into_iter()
        .filter(ChatFolder::is_synced)
        .map(|mut r| {
            if let Some(old) = local.iter().find(|l| l.id == r.id && l.custom_look) {
                r.icon = old.icon.clone();
                r.color = old.color;
                r.custom_look = true;
            }
            r
        })
        .collect();
    // "Nhóm" tạo sẵn đứng trên cùng, trước các thư mục của dịch vụ; thư mục tự tạo khác đứng sau.
    let has_synced = !out.is_empty();
    for l in local.iter().filter(|l| !l.is_synced()) {
        if has_synced && l.id == GROUPS_FOLDER_ID {
            out.insert(0, l.clone());
        } else {
            out.push(l.clone());
        }
    }
    out
}

/// Thư mục tạo sẵn cho người dùng mới: (tên, icon, màu, loại hội thoại). Xoá / sửa như thư mục thường.
const DEFAULTS: &[(&str, &str, usize, &str)] = &[("Nhóm", "hash", 3, "groups"), ("Người lạ", "person", GREY_IX, "non_contacts")];

/// Thêm cho Lotus Chat: thư mục ứng với tab "Convo" và "Mặc kệ" của app Lotus.
const LOTUS_DEFAULTS: &[(&str, &str, usize, &str)] = &[("Mặc kệ", "bell", GREY_IX, "ignored"), ("Convo", "bubble", 2, "convo")];
/// Cờ: đã thêm LOTUS_DEFAULTS vào cấu hình thư mục Lotus có sẵn (chỉ thêm một lần, xoá thì không tạo lại).
const KEY_LOTUS_TABS: &str = "chatFoldersLotusTabs";
/// Cờ: đã bỏ thư mục "Người lạ" mặc định khỏi cấu hình Lotus.
const KEY_LOTUS_NO_STRANGER: &str = "chatFoldersLotusNoStranger";
/// Cờ (theo kênh): đã đổi icon mặc định của thư mục "Nhóm" sang "#".
const KEY_GROUP_HASH: &str = "chatFoldersGroupHash";

/// Thư mục chỉ gồm loại Nhóm còn icon mặc định cũ → "#". Icon người dùng tự chọn thì giữ. Trả true nếu có đổi.
fn use_hash_icon(folders: &mut [ChatFolder]) -> bool {
    let mut changed = false;
    for f in folders.iter_mut().filter(|f| f.icon == "folder" && f.is_only_type("groups")) {
        f.icon = "hash".into();
        changed = true;
    }
    changed
}

fn defaults(kind: AccountKind) -> Vec<ChatFolder> {
    let lotus = if kind == AccountKind::Lotus { LOTUS_DEFAULTS } else { &[] };
    DEFAULTS
        .iter()
        // Lotus / Telegram: không tạo sẵn thư mục "Người lạ" (Lotus thay bằng "Mặc kệ"); nhãn ở từng người vẫn có.
        .filter(|d| !(kind.is_mtproto() && d.3 == "non_contacts"))
        .chain(lotus)
        .map(|&(name, icon, color, ty)| ChatFolder {
            id: format!("default-{ty}"),
            name: name.to_string(),
            icon: icon.to_string(),
            color: Some(color),
            include: Vec::new(),
            exclude: Vec::new(),
            types: vec![ty.to_string()],
            exclude_types: Vec::new(),
            custom_look: false,
        })
        .collect()
}

pub fn load(kind: AccountKind) -> Vec<ChatFolder> {
    match settings::get(&kind.setting_key(KEY)).and_then(|v| v.as_array().cloned()) {
        Some(a) => {
            let mut folders: Vec<ChatFolder> = a.iter().filter_map(ChatFolder::from_json).collect();
            // Đổi MỘT LẦN: thư mục chỉ gồm Người lạ còn màu xanh cũ → xám (cùng màu nhãn "Người lạ").
            // Sau đó người dùng chọn lại màu nào thì giữ màu đó.
            if !settings::get_bool(KEY_GREY_MIGRATED, false) {
                let mut changed = false;
                for f in folders.iter_mut() {
                    if (f.id == STRANGER_FOLDER_ID || f.is_only_type("non_contacts")) && f.color == Some(OLD_STRANGER_COLOR) {
                        f.color = Some(GREY_IX);
                        changed = true;
                    }
                }
                if changed {
                    save(kind, &folders);
                }
                settings::set(KEY_GREY_MIGRATED, Value::Bool(true));
            }
            // Đổi MỘT LẦN; sau đó người dùng chọn lại icon nào thì giữ icon đó.
            if !settings::get_bool(&kind.setting_key(KEY_GROUP_HASH), false) {
                if use_hash_icon(&mut folders) {
                    save(kind, &folders);
                }
                settings::set(&kind.setting_key(KEY_GROUP_HASH), Value::Bool(true));
            }
            // Lotus: thư mục "Người lạ" mặc định (chưa sửa) luôn rỗng → bỏ MỘT LẦN, "Mặc kệ" thế chỗ.
            if kind == AccountKind::Lotus && !settings::get_bool(&kind.setting_key(KEY_LOTUS_NO_STRANGER), false) {
                let before = folders.len();
                folders.retain(|f| !(f.id == STRANGER_FOLDER_ID && f.is_only_type("non_contacts") && f.exclude.is_empty()));
                if folders.len() != before {
                    // Đưa "Mặc kệ" (nếu đã có) lên ngay sau "Nhóm" — đúng chỗ thư mục cũ.
                    if let Some(ix) = folders.iter().position(|f| f.id == "default-ignored") {
                        let f = folders.remove(ix);
                        let at = folders.iter().position(|f| f.id == "default-groups").map_or(0, |i| i + 1);
                        folders.insert(at, f);
                    }
                    save(kind, &folders);
                }
                settings::set(&kind.setting_key(KEY_LOTUS_NO_STRANGER), Value::Bool(true));
            }
            // Lotus: cấu hình có từ trước khi có thư mục Convo / Mặc kệ → thêm MỘT LẦN.
            if kind == AccountKind::Lotus && !settings::get_bool(&kind.setting_key(KEY_LOTUS_TABS), false) {
                for f in defaults(kind) {
                    if LOTUS_DEFAULTS.iter().any(|d| f.is_only_type(d.3)) && !folders.iter().any(|x| x.id == f.id) {
                        folders.push(f);
                    }
                }
                save(kind, &folders);
                settings::set(&kind.setting_key(KEY_LOTUS_TABS), Value::Bool(true));
            }
            folders
        }
        // Chưa từng có cấu hình thư mục (lần đầu dùng) → tạo sẵn và lưu lại; sau đó người dùng xoá thì không tạo lại.
        None => {
            let folders = defaults(kind);
            save(kind, &folders);
            settings::set(&kind.setting_key(KEY_LOTUS_TABS), Value::Bool(true));
            settings::set(&kind.setting_key(KEY_GROUP_HASH), Value::Bool(true));
            folders
        }
    }
}

pub fn save(kind: AccountKind, folders: &[ChatFolder]) {
    settings::set(&kind.setting_key(KEY), Value::Array(folders.iter().map(ChatFolder::to_json).collect()));
}

pub fn load_active(kind: AccountKind) -> Option<String> {
    Some(settings::get_str(&kind.setting_key(KEY_ACTIVE))).filter(|s| !s.is_empty())
}

pub fn save_active(kind: AccountKind, id: Option<&str>) {
    settings::set(&kind.setting_key(KEY_ACTIVE), Value::String(id.unwrap_or("").to_string()));
}

// ---- Hộp thoại tạo / sửa thư mục ---------------------------------------------------------------

/// Một hội thoại chọn được trong hộp thoại (lấy từ danh sách hội thoại).
#[derive(Clone, Debug)]
pub struct CatalogItem {
    pub id: String,
    pub title: String,
    pub avatar: String,
    pub ty: ThreadType,
    /// Kênh chat của hội thoại (Lịch gộp hội thoại mọi kênh → tạo cuộc hẹn đúng tài khoản).
    pub kind: AccountKind,
}

#[derive(Clone, Debug)]
pub enum FolderEdit {
    Save(ChatFolder),
    Delete { id: String, name: String },
}

pub struct FolderEditor {
    folder: ChatFolder,
    is_new: bool,
    name: Entity<TextInput>,
    icon_picker: bool,
    catalog: Vec<CatalogItem>,
    /// Kênh chat → bộ loại hội thoại chọn được (Lotus: Convo / Mặc kệ; Telegram: Kênh / Bot…).
    kind: AccountKind,
}

impl EventEmitter<AppEvent> for FolderEditor {}
impl EventEmitter<FolderEdit> for FolderEditor {}

impl Focusable for FolderEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.read(cx).focus_handle(cx)
    }
}

impl FolderEditor {
    pub fn new(
        folder: Option<ChatFolder>,
        add_conv: Option<String>,
        catalog: Vec<CatalogItem>,
        kind: AccountKind,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_new = folder.is_none();
        let mut folder = folder.unwrap_or_else(ChatFolder::new_empty);
        if let Some(conv) = add_conv {
            folder.exclude.retain(|x| x != &conv);
            if !folder.include.contains(&conv) {
                folder.include.push(conv);
            }
        }
        let name = cx.new(|cx| TextInput::new("Tên thư mục (vd: Công việc)", cx));
        name.update(cx, |input, cx| input.set_text(folder.name.clone(), cx));
        cx.observe(&name, |_, _, cx| cx.notify()).detach();
        FolderEditor { folder, is_new, name, icon_picker: false, catalog, kind }
    }

    fn current(&self, cx: &App) -> ChatFolder {
        let mut f = self.folder.clone();
        f.name = self.name.read(cx).text().trim().to_string();
        f
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let f = self.current(cx);
        if !f.is_valid() && !f.is_synced() {
            return;
        }
        cx.emit(FolderEdit::Save(f));
        cx.emit(AppEvent::CloseModal);
    }

    /// Chọn hội thoại cho danh sách hiện trong (`exclude=false`) / loại trừ (`exclude=true`).
    fn pick(&mut self, exclude: bool, cx: &mut Context<Self>) {
        let current: HashSet<String> = if exclude { &self.folder.exclude } else { &self.folder.include }.iter().cloned().collect();
        let items: Vec<PickItem> = self
            .catalog
            .iter()
            .map(|c| PickItem { id: c.id.clone(), label: c.title.clone(), avatar: c.avatar.clone(), ty: c.ty, checked: current.contains(&c.id) })
            .collect();
        let (title, hint) = if exclude {
            ("Hội thoại loại trừ", "Các hội thoại được chọn sẽ KHÔNG hiện trong thư mục này.")
        } else {
            ("Thêm hội thoại vào thư mục", "Các hội thoại được chọn sẽ hiện trong thư mục này.")
        };
        let dialog = cx.new(|cx| PickListDialog::new(title, hint, "Xong", "Chưa có hội thoại nào", move || Ok(items), cx));
        cx.subscribe(&dialog, move |this, _, result: &PickResult, cx| {
            let ids: Vec<String> = result.0.iter().map(|i| i.id.clone()).collect();
            if exclude {
                this.folder.include.retain(|x| !ids.contains(x));
                this.folder.exclude = ids;
            } else {
                this.folder.exclude.retain(|x| !ids.contains(x));
                this.folder.include = ids;
            }
            cx.notify();
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    fn toggle_type(&mut self, key: &'static str, exclude: bool, cx: &mut Context<Self>) {
        let list = if exclude { &mut self.folder.exclude_types } else { &mut self.folder.types };
        if list.iter().any(|x| x == key) {
            list.retain(|x| x != key);
        } else {
            list.push(key.to_string());
        }
        cx.notify();
    }

    fn chip(id: (&'static str, usize), label: &'static str, on: bool) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(4.))
            .px(px(10.))
            .py(px(5.))
            .rounded(px(14.))
            .text_size(px(13.))
            .cursor_pointer()
            .map(|d| {
                if on {
                    d.bg(rgb(theme::BLURPLE)).text_color(rgb(theme::WHITE)).child(icons::icon("check", 12.0, theme::WHITE))
                } else {
                    d.bg(rgb(theme::BG_INPUT)).text_color(rgb(theme::TEXT)).hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                }
            })
            .child(label)
    }

    fn hint(text: &'static str) -> Div {
        div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(text)
    }

    /// Danh sách hội thoại đã chọn (hiện trong / loại trừ) + nút ✕ bỏ từng cái.
    fn conv_list(&self, exclude: bool, cx: &mut Context<Self>) -> Div {
        let ids = if exclude { &self.folder.exclude } else { &self.folder.include };
        let mut list = div().flex().flex_col().gap(px(2.));
        for (ix, id) in ids.iter().enumerate() {
            let (title, avatar) = self
                .catalog
                .iter()
                .find(|c| &c.id == id)
                .map(|c| (c.title.clone(), c.avatar.clone()))
                .unwrap_or_else(|| (id.clone(), String::new()));
            let id = id.clone();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(6.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(images::avatar(&avatar, &title, 28.0, cx))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(title)))
                    .child(
                        div()
                            .id((if exclude { "fe-ex-rm" } else { "fe-in-rm" }, ix))
                            .size(px(24.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon("close", 14.0, theme::TEXT_MUTED))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if exclude {
                                    this.folder.exclude.retain(|x| x != &id);
                                } else {
                                    this.folder.include.retain(|x| x != &id);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        list
    }

    fn add_button(id: &'static str, label: &'static str) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(6.))
            .py(px(6.))
            .rounded(px(4.))
            .cursor_pointer()
            .text_color(rgb(theme::LINK))
            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
            .child(
                div()
                    .size(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(rgb(theme::BLURPLE))
                    .child(icons::icon("plus", 16.0, theme::WHITE)),
            )
            .child(label)
    }
}

impl Render for FolderEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = &self.folder;
        // Đồng bộ từ Telegram → chỉ chọn icon / màu ở đây.
        let synced = folder.is_synced();
        let accent = folder.color_rgb().unwrap_or(theme::BLURPLE);
        let section = |title: &'static str| div().flex().flex_col().gap(px(8.)).child(ui::caption(title));

        // Icon + tên.
        let head = div()
            .flex()
            .items_center()
            .gap(px(14.))
            .child(
                div()
                    .id("fe-icon")
                    .size(px(56.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(rgb(accent))
                    .cursor_pointer()
                    .relative()
                    .child(icons::icon(&folder.icon, 28.0, theme::WHITE))
                    .child(
                        div()
                            .absolute()
                            .right(px(-2.))
                            .bottom(px(-2.))
                            .size(px(20.))
                            .rounded_full()
                            .bg(rgb(theme::BG_SIDEBAR))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icons::icon("chevron-down", 12.0, theme::TEXT)),
                    )
                    .tooltip(ui::tip("Chọn icon"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.icon_picker = !this.icon_picker;
                        cx.notify();
                    })),
            )
            .child(div().flex_1().flex().flex_col().gap(px(6.)).child(ui::caption("Tên thư mục")).map(|d| {
                if synced {
                    d.child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).child(SharedString::from(folder.name.clone())))
                        .child(Self::hint("Đồng bộ từ Telegram. Đổi tên thì làm trên app Telegram; thêm / bỏ hội thoại: chuột phải vào hội thoại đó."))
                } else {
                    d.child(ui::input_box(&self.name))
                }
            }));

        let icon_grid = self.icon_picker.then(|| {
            let mut grid = div().flex().flex_wrap().gap(px(6.)).p(px(8.)).bg(rgb(theme::BG_RAIL)).rounded(px(8.));
            for (ix, name) in ICONS.iter().enumerate() {
                let selected = folder.icon == *name;
                grid = grid.child(
                    div()
                        .id(("fe-icon-pick", ix))
                        .size(px(38.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .when(selected, |d| d.bg(rgb(accent)))
                        .when(!selected, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                        .child(icons::icon(name, 22.0, if selected { theme::WHITE } else { theme::TEXT_MUTED }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.folder.icon = (*name).to_string();
                            this.icon_picker = false;
                            cx.notify();
                        })),
                );
            }
            grid
        });

        // Hội thoại hiện trong thư mục.
        let mut type_chips = div().flex().flex_wrap().gap(px(6.));
        let (base, extra): (&'static [(&str, &str)], &'static [(&str, &str)]) = match self.kind {
            AccountKind::Zalo => (INCLUDE_TYPES, &[]),
            AccountKind::Lotus => (INCLUDE_TYPES, LOTUS_TYPES),
            AccountKind::Telegram => (TELEGRAM_TYPES, &[]),
        };
        for (ix, (key, label)) in base.iter().chain(extra).enumerate() {
            let on = folder.types.iter().any(|x| x == key);
            type_chips = type_chips.child(
                Self::chip(("fe-type", ix), label, on).on_click(cx.listener(move |this, _, _, cx| this.toggle_type(key, false, cx))),
            );
        }
        let included = section("Hội thoại trong thư mục")
            .child(type_chips)
            .child(Self::add_button("fe-add", "Thêm hội thoại…").on_click(cx.listener(|this, _, _, cx| this.pick(false, cx))))
            .child(self.conv_list(false, cx))
            .child(Self::hint("Chọn loại hội thoại và/hoặc từng hội thoại sẽ hiện trong thư mục này."));

        let archived: &'static [(&str, &str)] = if self.kind == AccountKind::Telegram { &[("archived", "Lưu trữ")] } else { &[] };
        let mut ex_chips = div().flex().flex_wrap().gap(px(6.));
        for (ix, (key, label)) in EXCLUDE_TYPES.iter().chain(archived).enumerate() {
            let on = folder.exclude_types.iter().any(|x| x == key);
            ex_chips = ex_chips.child(
                Self::chip(("fe-extype", ix), label, on).on_click(cx.listener(move |this, _, _, cx| this.toggle_type(key, true, cx))),
            );
        }
        let excluded = section("Loại trừ")
            .child(ex_chips)
            .child(Self::add_button("fe-exclude", "Thêm hội thoại loại trừ…").on_click(cx.listener(|this, _, _, cx| this.pick(true, cx))))
            .child(self.conv_list(true, cx))
            .child(Self::hint("Các hội thoại / loại hội thoại này sẽ không hiện trong thư mục."));

        // Màu nhãn.
        let mut colors = div().flex().items_center().gap(px(10.));
        for (ix, &c) in COLORS.iter().enumerate() {
            let selected = folder.color == Some(ix);
            colors = colors.child(
                div()
                    .id(("fe-color", ix))
                    .size(px(28.))
                    .rounded_full()
                    .bg(rgb(c))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(selected, |d| d.border_2().border_color(rgb(theme::WHITE)).child(icons::icon("check", 14.0, theme::WHITE)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.folder.color = Some(ix);
                        cx.notify();
                    })),
            );
        }
        colors = colors.child(
            div()
                .id("fe-color-none")
                .px(px(10.))
                .py(px(4.))
                .rounded(px(14.))
                .text_size(px(12.))
                .cursor_pointer()
                .map(|d| {
                    if folder.color.is_none() {
                        d.bg(rgb(theme::BLURPLE)).text_color(rgb(theme::WHITE))
                    } else {
                        d.bg(rgb(theme::BG_INPUT)).text_color(rgb(theme::TEXT))
                    }
                })
                .child("Không nhãn")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.folder.color = None;
                    cx.notify();
                })),
        );
        let color_section =
            section("Màu nhãn trong danh sách hội thoại").child(colors).child(Self::hint("Hội thoại thuộc thư mục sẽ có nhãn màu này."));

        let valid = synced || self.current(cx).is_valid();
        let footer = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .p(px(12.))
            .border_t_1()
            .border_color(rgb(theme::BORDER))
            .when(!self.is_new && !synced, |d| {
                let (id, name) = (self.folder.id.clone(), self.folder.name.clone());
                d.child(ui::danger_button("fe-delete", "Xoá thư mục").on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(FolderEdit::Delete { id: id.clone(), name: name.clone() });
                    cx.emit(AppEvent::CloseModal);
                })))
            })
            .child(div().flex_1())
            .child(ui::ghost_button("fe-cancel", "Huỷ").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(if valid {
                ui::primary_button("fe-save", if self.is_new { "Tạo thư mục" } else { "Lưu" })
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx)))
            } else {
                ui::disabled_button("fe-save", if self.is_new { "Tạo thư mục" } else { "Lưu" })
            });

        ui::dialog_card(480.)
            .h(px(660.))
            .bg(rgb(theme::BG_SIDEBAR))
            .child(ui::dialog_header(
                if self.is_new { "Thư mục mới" } else { "Sửa thư mục" },
                cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal)),
            ))
            .child(
                div()
                    .id("fe-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    .p(px(16.))
                    .child(head)
                    .children(icon_grid)
                    .when(!synced, |d| d.child(included).child(excluded))
                    .child(color_section)
                    .when(!valid, |d| {
                        d.child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::YELLOW))
                                .child("Cần đặt tên và chọn ít nhất một hội thoại hoặc một loại hội thoại."),
                        )
                    }),
            )
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(id: &str) -> ConvFacts<'_> {
        ConvFacts { id, group: false, oa: false, stranger: false, unread: false, muted: false, ignored: false, convo: false, channel: false, bot: false, archived: false }
    }

    #[test]
    fn default_folders() {
        let d = defaults(AccountKind::Zalo);
        assert_eq!(d.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Nhóm", "Người lạ"]);
        assert!(d.iter().all(|f| f.is_valid()));
        let l = defaults(AccountKind::Lotus);
        assert_eq!(l.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Nhóm", "Mặc kệ", "Convo"]);
    }

    #[test]
    fn group_folder_gets_hash_icon() {
        let folder = |icon: &str, types: &[&str]| ChatFolder {
            icon: icon.into(),
            types: types.iter().map(|t| t.to_string()).collect(),
            ..ChatFolder::new_empty()
        };
        let mut f = [folder("folder", &["groups"]), folder("star", &["groups"]), folder("folder", &["groups", "oa"])];
        assert!(use_hash_icon(&mut f));
        assert_eq!(f.iter().map(|f| f.icon.as_str()).collect::<Vec<_>>(), ["hash", "star", "folder"]);
        assert!(!use_hash_icon(&mut f));
        assert_eq!(ChatFolder::from_json(&f[0].to_json()).unwrap().icon, "hash");
    }

    #[test]
    fn lotus_convo_and_ignored() {
        let d = defaults(AccountKind::Lotus);
        let (groups, ignored, convo) = (&d[0], &d[1], &d[2]);
        let c = ConvFacts { group: true, convo: true, ..facts("-1") };
        assert!(convo.matches(&c) && !groups.matches(&c), "Convo chỉ thuộc thư mục Convo");
        let i = ConvFacts { group: true, ignored: true, muted: true, ..facts("-2") };
        assert!(ignored.matches(&i) && groups.matches(&i), "Mặc kệ vẫn là nhóm");
        assert!(!ignored.matches(&ConvFacts { group: true, ..facts("-3") }));
    }

    #[test]
    fn folder_matching_rules() {
        let mut f = ChatFolder { types: vec!["groups".into()], include: vec!["u1".into()], ..ChatFolder::new_empty() };
        assert!(f.matches(&facts("u1")), "chọn riêng");
        assert!(!f.matches(&facts("u2")), "DM không thuộc loại nhóm");
        assert!(f.matches(&ConvFacts { group: true, ..facts("g1") }), "nhóm theo loại");
        f.exclude_types.push("muted".into());
        assert!(!f.matches(&ConvFacts { group: true, muted: true, ..facts("g1") }), "loại trừ đã tắt âm");
        // Bỏ một nhóm (khớp theo loại) khỏi thư mục → vào danh sách loại trừ.
        let g2 = ConvFacts { group: true, ..facts("g2") };
        f.set_member(&g2, false);
        assert!(!f.matches(&g2));
        // Thêm lại → bỏ khỏi loại trừ (lại khớp theo loại, không cần chọn riêng).
        f.set_member(&g2, true);
        assert!(f.matches(&g2) && !f.include.contains(&"g2".to_string()));
        // Bỏ hội thoại chọn riêng → chỉ xoá khỏi danh sách chọn.
        f.set_member(&facts("u1"), false);
        assert!(!f.matches(&facts("u1")) && f.exclude.is_empty() && f.include.is_empty());
        let back = ChatFolder::from_json(&f.to_json()).unwrap();
        assert_eq!(back, f, "lưu / đọc lại settings giữ nguyên");
    }

    #[test]
    fn telegram_synced_folders() {
        let folder = |v: Value| ChatFolder::from_json(&v).unwrap();
        let f = folder(json!({"id": "tg-5", "name": "Tin", "types": ["channels", "bots"], "excludeTypes": ["archived"], "include": ["7"], "color": 3}));
        assert!(f.is_synced());
        // Kênh phát tin không tính là "nhóm"; bot không tính là "bạn bè".
        assert!(f.matches(&ConvFacts { group: true, channel: true, ..facts("-1001") }));
        assert!(!f.matches(&ConvFacts { group: true, ..facts("-2") }));
        assert!(f.matches(&ConvFacts { bot: true, ..facts("9") }));
        assert!(!f.matches(&ConvFacts { group: true, channel: true, archived: true, ..facts("-1001") }), "loại trừ Lưu trữ");
        assert!(f.matches(&facts("7")), "hội thoại chọn đích danh");
        let groups = folder(json!({"id": "x", "name": "Nhóm", "types": ["groups", "contacts"]}));
        assert!(!groups.matches(&ConvFacts { group: true, channel: true, ..facts("-1001") }));
        assert!(!groups.matches(&ConvFacts { bot: true, ..facts("9") }));

        // Ghép: thứ tự máy chủ trước, thư mục tự tạo giữ lại, thư mục đồng bộ đã xoá trên máy chủ bị bỏ,
        // icon / màu người dùng chọn lại trên máy được giữ.
        let local = vec![
            folder(json!({"id": "tg-9", "name": "Cũ", "types": ["groups"]})),
            folder(json!({"id": "default-groups", "name": "Nhóm", "types": ["groups"]})),
            folder(json!({"id": "tg-5", "name": "Tên cũ", "icon": "star", "types": ["groups"], "color": 1, "customLook": true})),
        ];
        let remote = vec![folder(json!({"id": "tg-7", "name": "Mới", "types": ["bots"]})), f.clone()];
        let merged = merge_synced(&local, remote);
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["default-groups", "tg-7", "tg-5"]);
        assert_eq!((merged[2].name.as_str(), merged[2].icon.as_str(), merged[2].color), ("Tin", "star", Some(1)));
        // Chưa chọn lại icon / màu trên máy → theo Telegram.
        let plain = vec![folder(json!({"id": "tg-5", "name": "Tin", "icon": "star", "types": ["groups"], "color": 1}))];
        let merged = merge_synced(&plain, vec![f]);
        assert_eq!((merged[0].icon.as_str(), merged[0].color), ("folder", Some(3)));
    }
}
