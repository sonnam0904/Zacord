// SPDX-License-Identifier: GPL-3.0-or-later
//
// ui — toàn bộ giao diện GPUI của Zacord + các tiện ích dùng chung:
//
//   AppEvent            sự kiện "toàn cục" mà mọi view/dialog phát lên MainWindow (mở DM, hồ sơ…)
//   open_modal(view,cx) đẩy một dialog lên ngăn xếp modal của MainWindow (thay cho QDialog::exec)
//   api / api_detached  chạy một lời gọi ZcaClient (blocking) ở nền rồi trả kết quả về view
//   after               hẹn giờ một lần (QTimer::singleShot)
//   các widget nhỏ      nút, tooltip, khung dialog, ô nhập có nền…

pub mod bank_logo;
pub mod bookmarks;
pub mod local_pins;
pub mod debug_dump;
pub mod emoji;
pub mod forward;
pub mod inbox;
pub mod inbox_notifier;
pub mod qr_view;
pub mod wallet;
pub mod emoji_data;
pub mod icons;
pub mod images;
pub mod text_input;

pub mod add_friend;
pub mod backup_password;
pub mod banner;
pub mod audio_player;
pub mod completion_popup;
pub mod contacts;
pub mod create_group;
pub mod chat_folders;
pub mod chat_scrollbar;
pub mod clip_popup;
pub mod calendar;
pub mod clipboard_manager;
pub mod conversation_list;
pub mod file_viewer;
pub mod focus;
pub mod video_viewer;
pub mod global_search;
pub mod group_members;
pub mod image_viewer;
pub mod info_panel;
pub mod json_view;
pub mod login;
pub mod main_window;
pub mod media_picker;
pub mod message_dialogs;
pub mod message_render;
pub mod message_view;
pub mod minimap;
pub mod open_with;
pub mod readers;
pub mod reminders;
pub mod secure_vault;
pub mod settings_dialog;
pub mod sheet_view;
pub mod sticker_anim;
pub mod user_profile;

use std::time::Duration;

use gpui::{
    AnyView, App, ClickEvent, Context, Div, Entity, EventEmitter, Focusable, FontWeight, Global, Render,
    SharedString, Stateful, WeakEntity, Window, div, prelude::*, px, rgb,
};
use serde_json::Value;

use crate::bridge::{FriendSource, ThreadType, UserInfo};
use crate::theme;
use text_input::TextInput;

gpui::actions!(
    zacord,
    [
        /// Ctrl+Shift+C (và Ctrl+C khi ô nhập không có vùng chọn): copy đoạn chữ đang bôi đen trong tin nhắn.
        CopySelection,
        /// Mở Clipboard Manager để dán lại nội dung đã copy. Phím tắt (mặc định Ctrl+Shift+V) đổi được
        /// trong Cài đặt → Tiện ích nên KHÔNG gắn cứng ở keymap: MainWindow so phím với cấu hình.
        OpenClipboardManager,
    ]
);

/// Phím tắt toàn cửa sổ (MainWindow xử lý). Ô nhập có vùng chọn thì Ctrl+(Shift+)C của ô nhập được
/// ưu tiên; không có vùng chọn → rơi xuống `CopySelection`.
pub fn bind_global_keys(cx: &mut App) {
    cx.bind_keys([
        gpui::KeyBinding::new("ctrl-shift-c", CopySelection, None),
        gpui::KeyBinding::new("ctrl-c", CopySelection, None),
    ]);
}

/// Tổ hợp phím chuẩn hoá ("ctrl-shift-v") của một lần nhấn — để so với / lưu làm phím tắt clipboard.
pub fn keystroke_spec(ks: &gpui::Keystroke) -> String {
    let m = &ks.modifiers;
    crate::clip_hotkey::spec_from(m.control, m.alt, m.shift, m.platform, &ks.key)
}

/// Phím tắt mở clipboard đang cấu hình ("ctrl-shift-v").
pub fn clipboard_hotkey(cx: &App) -> String {
    crate::clip_history::hub(cx)
        .map(|h| h.read(cx).config().hotkey.clone())
        .unwrap_or_else(|| crate::clip_hotkey::DEFAULT_HOTKEY.to_string())
}

/// Sự kiện mà các view/dialog phát lên để MainWindow xử lý (tương đương các signal Qt nối về
/// MainWindow). Mọi dialog mở qua `open_modal` PHẢI `impl EventEmitter<AppEvent>`.
#[derive(Clone, Debug)]
pub enum AppEvent {
    /// Đóng dialog vừa phát sự kiện này (QDialog::accept/reject).
    CloseModal,
    /// Mở chat 1-1 với một người.
    OpenDm { uid: String, name: String },
    /// Mở một nhóm.
    OpenGroup { gid: String, name: String },
    /// Mở hồ sơ một người (UserProfileDialog). `name`/`avatar` = thông tin nơi bấm đã biết (có thể
    /// rỗng) → dialog vẽ ngay, không nháy chữ cái "?" trong lúc chờ /user-info.
    /// `source` = nơi thấy người này → nguồn lời mời nếu kết bạn từ hồ sơ.
    OpenProfile { uid: String, name: String, avatar: String, source: FriendSource },
    /// Bay tới một tin: {convId, type:"user"|"group", name, msgId, cliMsgId}.
    JumpToMessage(Value),
    /// Tải lại danh sách hội thoại (vd sau khi đồng bộ xong).
    RefreshConversations,
    /// Phát video ngay trong app (VideoViewer: mpv nhúng).
    PlayVideo { url: String, poster: String, title: String },
    /// Mở lightbox ảnh (ImageViewer).
    ViewImages { full: Vec<String>, thumb: Vec<String>, index: usize },
    /// Mở popup xem file (FileViewer).
    ViewFile { url: String, name: String, ext: String, size: i64 },
    /// Nút 📌 header → ghim/bỏ ghim hội thoại.
    TogglePin { thread_id: String, ty: ThreadType },
    /// Nút "Thành viên" header → đóng/mở sidebar phải.
    ToggleInfoPanel,
    /// Vừa kết bạn / huỷ kết bạn với `uid` (từ hồ sơ, hộp thư đến) → cập nhật nhãn "Người lạ" ở danh
    /// sách hội thoại, header khung chat và sidebar phải ngay.
    FriendshipChanged { uid: String, is_friend: bool },
    /// Mở Ví QR (chọn sẵn tài khoản `id` nếu có).
    OpenWallet(Option<i64>),
    /// Ví QR vừa thêm/xoá tài khoản → sidebar phải nạp lại mục "Tài khoản ngân hàng".
    WalletChanged,
    /// Mở Cài đặt → "Tra cứu tài khoản" (nhập key VietQR để tra tên chủ tài khoản).
    OpenBankLookupSettings,
    /// Mở hộp đăng nhập của một kênh, đè lên hộp thoại đang mở (Cài đặt → Sao lưu lên Telegram).
    Login(crate::bridge::AccountKind),
    /// Vừa đổi key tra cứu → tra lại tên chủ TK cho các thẻ ngân hàng đang hiện.
    BankLookupKeysChanged,
    /// Vừa cất một thứ vào một nút trên thanh tiêu đề (đánh dấu tin → Hộp thư đến, lưu mã QR → Ví QR,
    /// tạo lịch hẹn → Lịch) → hiệu ứng biểu tượng thu nhỏ rồi bay từ chỗ vừa bấm chuột vào nút đó.
    FlyTo(FlyTarget),
    /// Sự kiện thuộc một tài khoản cụ thể (từ Hộp thư đến / Lịch / Ví QR gộp mọi kênh chat): MainWindow chuyển
    /// sang tài khoản đó rồi mới xử lý `event` (mở hội thoại, hồ sơ… đúng tài khoản).
    InAccount { kind: crate::bridge::AccountKind, event: Box<AppEvent> },
}

impl AppEvent {
    /// Gắn sự kiện vào tài khoản `kind` (xem [`AppEvent::InAccount`]).
    pub fn in_account(kind: crate::bridge::AccountKind, event: AppEvent) -> AppEvent {
        AppEvent::InAccount { kind, event: Box::new(event) }
    }
}

/// Một kênh chat đang đăng nhập — Hộp thư đến / Lịch / Ví QR gom dữ liệu từ mọi kênh.
#[derive(Clone)]
pub struct AccountRef {
    pub kind: crate::bridge::AccountKind,
    pub client: crate::bridge::ZcaClient,
    pub conv_list: gpui::Entity<conversation_list::ConversationList>,
}

/// Nhãn nhỏ cho biết mục thuộc kênh nào (Zalo xanh / Lotus tím / Telegram xanh nhạt) — chỉ hiện khi gộp từ
/// 2 kênh trở lên.
pub fn account_tag(kind: crate::bridge::AccountKind) -> Div {
    badge(kind.short_name(), kind.accent(), theme::WHITE)
}

/// Đích của hiệu ứng [`AppEvent::FlyTo`] — một nút trên thanh tiêu đề.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlyTarget {
    /// Đánh dấu tin → Hộp thư đến › Đánh dấu.
    Inbox,
    /// Lên lịch tin nhắn → Hộp thư đến › Đã lên lịch (cùng nút Hộp thư đến, biểu tượng ⏰).
    Scheduled,
    Wallet,
    Calendar,
}

impl FlyTarget {
    /// Biểu tượng bay (Twemoji).
    pub fn emoji(self) -> &'static str {
        match self {
            FlyTarget::Inbox => "✉️",
            FlyTarget::Scheduled => "⏰",
            FlyTarget::Wallet => "💳",
            FlyTarget::Calendar => "📅",
        }
    }
}

/// Global trỏ về MainWindow để `open_modal` gọi được từ bất kỳ đâu.
pub struct ModalHost(pub WeakEntity<main_window::MainWindow>);

impl Global for ModalHost {}

/// Mở `view` như một dialog modal phủ lên cửa sổ chính (xếp chồng được). Dialog đóng khi phát
/// `AppEvent::CloseModal`, khi bấm ra ngoài, hoặc Esc. Các `AppEvent` khác do MainWindow xử lý.
/// Người gọi muốn nhận kết quả riêng của dialog thì tự `cx.subscribe(&view, ...)` sự kiện riêng.
pub fn open_modal<V>(view: Entity<V>, cx: &mut App)
where
    V: Render + Focusable + EventEmitter<AppEvent>,
{
    cx.defer(move |cx| {
        let Some(host) = cx.try_global::<ModalHost>().and_then(|h| h.0.upgrade()) else {
            return;
        };
        host.update(cx, |main, cx| main.push_modal(view, cx));
    });
}

/// Chạy `work` (lời gọi mạng blocking) trên background executor, xong gọi `done(view, kết quả, cx)`
/// trên luồng UI. Nếu view đã bị huỷ thì bỏ qua callback.
pub fn api<V, T>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) where
    V: 'static,
    T: Send + 'static,
{
    let task = cx.background_spawn(async move { work() });
    cx.spawn(async move |this, cx| {
        let result = task.await;
        this.update(cx, |this, cx| done(this, result, cx)).ok();
    })
    .detach();
}

/// Chạy `work` ở nền, không quan tâm kết quả (vd markRead, sendReaction).
pub fn api_detached<T: Send + 'static>(cx: &App, work: impl FnOnce() -> T + Send + 'static) {
    cx.background_spawn(async move {
        work();
    })
    .detach();
}

/// Hẹn giờ một lần: sau `delay` gọi `f(view, cx)` (bỏ qua nếu view đã huỷ).
pub fn after<V: 'static>(cx: &mut Context<V>, delay: Duration, f: impl FnOnce(&mut V, &mut Context<V>) + 'static) {
    let timer = cx.background_executor().timer(delay);
    cx.spawn(async move |this, cx| {
        timer.await;
        this.update(cx, |this, cx| f(this, cx)).ok();
    })
    .detach();
}

// ---- tooltip ---------------------------------------------------------------------------

struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .bg(rgb(theme::BG_MENU))
            .font_family(theme::FONT_UI)
            .text_color(rgb(theme::TEXT_BRIGHT))
            .text_size(px(13.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(4.))
            .shadow_md()
            .child(self.0.clone())
    }
}

/// Builder tooltip chữ: `.tooltip(ui::tip("Ghim hội thoại"))`.
pub fn tip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tooltip(text.clone())).into()
}

// ---- nút -------------------------------------------------------------------------------

fn base_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .px(px(16.))
        .py(px(8.))
        .rounded(px(4.))
        .text_size(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .child(label.into())
}

/// Nút chính (blurple). Gắn hành động bằng `.on_click(cx.listener(...))`.
pub fn primary_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base_button(id, label)
        .bg(rgb(theme::BLURPLE))
        .text_color(rgb(theme::WHITE))
        .hover(|s| s.bg(rgb(theme::BLURPLE_DARK)))
}

/// Nút xác nhận hành động phá huỷ (nền đỏ đặc) — vd "Xoá Bạn", "Chặn".
pub fn danger_solid_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base_button(id, label)
        .bg(rgb(theme::RED))
        .text_color(rgb(theme::WHITE))
        .hover(|s| s.bg(rgb(0xda373c)))
}

/// Nút chính ở trạng thái VÔ HIỆU (đang chạy…): nền blurple nhạt, không hover, không con trỏ tay.
/// Lưu ý: GPUI chỉ cho gọi `.hover()` MỘT lần/element → đừng đè hover lên `primary_button`.
pub fn disabled_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base_button(id, label).bg(rgb(theme::BLURPLE_DISABLED)).text_color(rgb(0xc0c3d8)).cursor_default()
}

/// Nút phụ (xám).
pub fn secondary_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base_button(id, label)
        .bg(rgb(theme::GREY_BTN))
        .text_color(rgb(theme::WHITE))
        .hover(|s| s.bg(rgb(theme::GREY_BTN_HOVER)))
}

/// Nút nguy hiểm (viền đỏ, hover nền đỏ).
#[allow(dead_code)]
pub fn danger_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base_button(id, label)
        .border_1()
        .border_color(rgb(theme::RED))
        .text_color(rgb(theme::RED))
        .hover(|s| s.bg(rgb(theme::RED)).text_color(rgb(theme::WHITE)))
}

/// Nút chữ trần (không nền) — vd "Huỷ".
pub fn ghost_button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    base_button(id, label).text_color(rgb(theme::TEXT_MUTED)).hover(|s| s.text_color(rgb(theme::WHITE)))
}

/// Nút icon vuông 32px (toolbar header, user panel…): xám, sáng + nền khi hover.
pub fn icon_button(id: impl Into<gpui::ElementId>, icon_name: &str, tooltip: impl Into<SharedString>) -> Stateful<Div> {
    icon_button_colored(id, icon_name, theme::TEXT_MUTED, tooltip)
}

pub fn icon_button_colored(
    id: impl Into<gpui::ElementId>,
    icon_name: &str,
    color: u32,
    tooltip: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(32.))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
        .child(icons::icon(icon_name, 20.0, color))
        .tooltip(tip(tooltip))
}

/// Nút chữ/emoji vuông nhỏ (vd "✕", "⚙").
#[allow(dead_code)]
pub fn glyph_button(id: impl Into<gpui::ElementId>, glyph: impl Into<SharedString>, tooltip: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(32.))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .text_size(px(15.))
        .text_color(rgb(theme::TEXT_MUTED))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)).text_color(rgb(theme::TEXT)))
        .child(glyph.into())
        .tooltip(tip(tooltip))
}

// ---- khung dialog ----------------------------------------------------------------------

/// Thẻ nền của một dialog modal: nền tối bo góc, bóng đổ, chặn click xuyên xuống dưới.
/// `width` px cố định; chiều cao theo nội dung (tự giới hạn bằng `.max_h(...)` nếu cần cuộn).
pub fn dialog_card(width: f32) -> Div {
    div()
        .w(px(width))
        .max_w(gpui::relative(0.96))
        .max_h(gpui::relative(0.92))
        .flex()
        .flex_col()
        .bg(rgb(theme::BG_CHAT))
        .rounded(px(8.))
        .shadow_lg()
        .overflow_hidden()
        .text_color(rgb(theme::TEXT))
        .text_size(px(14.))
        .occlude()
}

/// Thanh tiêu đề dialog: tiêu đề đậm + nút ✕ (`on_close`).
pub fn dialog_header(
    title: impl Into<SharedString>,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .px(px(16.))
        .h(px(48.))
        .border_b_1()
        .border_color(rgb(theme::BORDER))
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::TEXT_BRIGHT))
                .child(title.into()),
        )
        .child(
            div()
                .id("dialog-close")
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                .child(icons::icon("close", 18.0, theme::TEXT_MUTED))
                .on_click(on_close),
        )
}

/// Bọc một TextInput trong khung nền tối bo góc (QLineEdit của dialog).
pub fn input_box(input: &Entity<TextInput>) -> Div {
    div()
        .flex()
        .items_center()
        .bg(rgb(theme::BG_RAIL))
        .rounded(px(4.))
        .px(px(10.))
        .py(px(7.))
        .min_h(px(36.))
        .child(input.clone())
}

/// Nhãn nhỏ in hoa mờ (tiêu đề trường / category).
pub fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::TEXT_DIM))
        .child(SharedString::from(text.into().to_uppercase()))
}

/// Nhãn nhỏ kiểu badge (OA / Người lạ).
pub fn badge(text: impl Into<SharedString>, bg: u32, fg: u32) -> Div {
    div()
        .flex_none()
        .px(px(5.))
        .h(px(16.))
        // Chiều cao dòng = chiều cao nhãn → chữ nằm chính giữa (mặc định dòng cao hơn nhãn nên chữ bị lệch).
        .line_height(px(16.))
        // Chữ in hoa nằm hơi cao trong dòng → đệm trên 2px để chữ hạ 1px, vào đúng giữa nhãn.
        .pt(px(2.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .text_size(px(10.))
        .font_weight(FontWeight::BOLD)
        .child(text.into())
}

pub fn oa_badge() -> Div {
    badge("OA", theme::BLURPLE, theme::WHITE)
}

pub fn stranger_badge() -> Div {
    badge("Người lạ", theme::GREY_BTN, theme::TEXT)
}

/// Lotus: hội thoại ở tab "Mặc kệ" (Không làm phiền).
pub fn ignored_badge() -> Div {
    badge("Mặc kệ", theme::GREY_BTN, theme::TEXT)
}

/// Dung lượng dễ đọc: "1.2 MB" (rỗng nếu <= 0).
pub fn human_size(bytes: i64) -> String {
    if bytes <= 0 {
        return String::new();
    }
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut s = bytes as f64;
    let mut i = 0;
    while s >= 1024.0 && i < 3 {
        s /= 1024.0;
        i += 1;
    }
    if s < 10.0 && i > 0 { format!("{s:.1} {}", UNITS[i]) } else { format!("{s:.0} {}", UNITS[i]) }
}

/// Cắt chuỗi còn tối đa `max` ký tự, thêm "…" nếu bị cắt.
pub fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Ghi ảnh dán từ clipboard ra `~/.cache/zacord/paste/anh-<giờ>.<đuôi>` để gửi như file đính kèm.
pub fn save_pasted_image(format: gpui::ImageFormat, bytes: &[u8]) -> Option<std::path::PathBuf> {
    let ext = match format {
        gpui::ImageFormat::Png => "png",
        gpui::ImageFormat::Jpeg => "jpg",
        gpui::ImageFormat::Webp => "webp",
        gpui::ImageFormat::Gif => "gif",
        _ => return None,
    };
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = cache.join("zacord").join("paste");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("anh-{}.{ext}", chrono::Local::now().format("%Y%m%d-%H%M%S%3f")));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

impl AppEvent {
    /// `OpenProfile` khi chỉ biết uid (link "profile:<uid>", mention…).
    pub fn profile(uid: impl Into<String>) -> Self {
        AppEvent::OpenProfile { uid: uid.into(), name: String::new(), avatar: String::new(), source: FriendSource::Chat }
    }
}

/// Cache /user-info theo uid, dùng chung cho sidebar phải + hồ sơ: mở lại → có ngay tên/avatar nét/SĐT.
#[derive(Default)]
struct UserInfoCache(std::collections::HashMap<String, UserInfo>);

impl Global for UserInfoCache {}

/// /user-info đã có của `uid` (từ lần gọi trước trong phiên).
pub fn cached_user_info(uid: &str, cx: &App) -> Option<UserInfo> {
    cx.try_global::<UserInfoCache>()?.0.get(uid).cloned()
}

/// Ghi nhớ kết quả /user-info của `uid`.
pub fn remember_user_info(uid: &str, info: &UserInfo, cx: &mut App) {
    cx.default_global::<UserInfoCache>().0.insert(uid.to_string(), info.clone());
}

/// Chuỗi để tìm kiếm KHÔNG phân biệt hoa/thường và dấu tiếng Việt: "Mẹ Cún" → "me cun", "Đức" → "duc".
pub fn fold_vn(s: &str) -> String {
    const GROUPS: [(&str, char); 7] = [
        ("àáảãạăằắẳẵặâầấẩẫậ", 'a'),
        ("èéẻẽẹêềếểễệ", 'e'),
        ("ìíỉĩị", 'i'),
        ("òóỏõọôồốổỗộơờớởỡợ", 'o'),
        ("ùúủũụưừứửữự", 'u'),
        ("ỳýỷỹỵ", 'y'),
        ("đ", 'd'),
    ];
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| GROUPS.iter().find(|(set, _)| set.contains(c)).map_or(c, |(_, base)| *base))
        .collect()
}

#[cfg(test)]
mod fold_tests {
    #[test]
    fn fold_vietnamese() {
        assert_eq!(super::fold_vn("Mẹ Cún & Kem"), "me cun & kem");
        assert_eq!(super::fold_vn("ĐỨC Mic"), "duc mic");
        assert_eq!(super::fold_vn("Nhóm tổ 1 nghịch ngợm"), "nhom to 1 nghich ngom");
        assert!(super::fold_vn("LỚP 6A2 (2026-2027)").contains("lop 6a2"));
    }
}
