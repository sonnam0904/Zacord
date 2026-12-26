// SPDX-License-Identifier: GPL-3.0-or-later
//
// ConversationInfoPanel — sidebar phải (kiểu Discord):
//  - Chat 1-1: thông tin user + ảnh/video, file, link đã chia sẻ + NHÓM CHUNG.
//  - Nhóm: thông tin nhóm + DANH SÁCH THÀNH VIÊN.
// KHÔNG phải modal: MainWindow đặt nó vào cột phải (panel tự `size_full` + tự cuộn dọc).

use std::time::Duration;

use gpui::{
    AnyElement, Context, Div, Edges, EventEmitter, FontWeight, MouseButton, MouseDownEvent, PathBuilder, Pixels, Point,
    ScrollHandle, SharedString, Window, anchored, canvas, deferred, div, point, prelude::*, px, rgb,
};
use serde_json::Value;

use crate::bridge::{FriendSource, Kind, Message, ThreadType, ZcaClient, jarr, jstr, parse_content};
use crate::theme;
use crate::ui::conversation_list::ConversationList;
use crate::ui::message_dialogs::{PickItem, PickListDialog, PickResult};
use crate::ui::{self, AppEvent, conversation_list, icons, images};

const BANNER_H: f32 = 92.0; // chiều cao ảnh bìa
const MEDIA_COLS: usize = 3; // lưới 3 cột ô vuông
const MEDIA_GAP: f32 = 4.0; // khe 4px
const MEDIA_PREVIEW: usize = 9; // số ô hiện khi thu gọn (cũng là số tải lần đầu)
const MEDIA_PAGE: usize = 50; // mỗi lần "Xem tất cả" / "Tải thêm"
const SECTION_PAD: f32 = 16.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    None,
    User,
    Group,
}

/// Ô ảnh/video trong lưới "Ảnh / Video".
struct MediaTile {
    poster: String, // ảnh hiển thị trong ô (video: thumb, vì url là file video không decode được)
    video: bool,
    open_url: String, // video: mở bằng trình phát ngoài
    index: usize,     // ảnh: vị trí trong media_full/media_thumb (mở lightbox tại ảnh này)
    // Cho menu chuột phải (mở bằng app / đi tới tin / gửi tới): URL gốc (ảnh đã đổi .jxl→.jpg), tên +
    // đuôi file đặt khi tải/gửi lại, tin chứa ảnh.
    url: String,
    name: String,
    ext: String,
    msg_id: String,
    cli_msg_id: String,
    /// Bản đã tải về thư viện trên máy (zca-server media_library) — có thì hiện dấu "đã lưu".
    local: Option<std::path::PathBuf>,
}

/// Mục được bấm chuột phải / chọn: thẻ file hoặc ô ảnh/video (chỉ số trong `files` / `media`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Target {
    File(usize),
    Media(usize),
    Link(usize),
}

/// Thông tin chung của một mục (file hoặc ảnh/video) cho menu.
/// Số file / link liệt kê tối đa ở sidebar phải (Zalo: lọc trong 200 tin gần nhất).
const LIST_MAX: usize = 30;
/// Lotus: số file / link tải lần đầu, và mỗi lần "Xem thêm".
const LIST_FIRST: usize = 10;
const LIST_PAGE: usize = 10;
/// Lotus: số ảnh / video mỗi lần "Xem thêm" (lần đầu = MEDIA_PREVIEW).
const LOTUS_MEDIA_PAGE: usize = 30;

struct ItemInfo {
    /// Liên kết (mở bằng trình duyệt, gửi tới = tin nhắn chữ) thay vì file/ảnh (tải về, gửi lại đính kèm).
    link: bool,
    key: String,
    url: String,
    name: String,
    ext: String,
    msg_id: String,
    cli_msg_id: String,
    local: Option<std::path::PathBuf>,
}

/// Đuôi file từ URL (bỏ query), rỗng nếu không có / quá dài.
fn url_ext(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((_, e)) if !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()) => e.to_lowercase(),
        _ => String::new(),
    }
}

struct FileItem {
    name: String,
    ext: String,
    size: i64,
    url: String,
    sub: String, // "PDF · 1.2 MB · 20/11/2026"
    // Tin chứa file — để "Đi tới tin nhắn" + làm khoá chọn nhiều (ổn định qua các lần tải lại).
    msg_id: String,
    cli_msg_id: String,
    local: Option<std::path::PathBuf>,
}

impl FileItem {
    fn key(&self) -> &str {
        if self.msg_id.is_empty() { &self.url } else { &self.msg_id }
    }
}

/// Ngày gửi "dd/mm/yyyy" (giờ máy) của tin `ts` (epoch ms); "" nếu không có.
fn sent_date(ts: i64) -> String {
    use chrono::TimeZone;
    if ts <= 0 {
        return String::new();
    }
    chrono::Local.timestamp_millis_opt(ts).single().map(|d| d.format("%d/%m/%Y").to_string()).unwrap_or_default()
}

struct LinkItem {
    primary: String,
    secondary: String,
    url: String,
    thumb: String,
    msg_id: String,
    cli_msg_id: String,
}

/// Một dòng [avatar][tên] clickable (dùng cho nhóm chung + thành viên).
struct RowItem {
    id: String,
    name: String, // tên hiển thị (fallback id)
    avatar: String,
}

/// Dung lượng dễ đọc (cùng cách làm tròn với bản Qt của sidebar).
fn human_size(b: i64) -> String {
    if b <= 0 {
        return String::new();
    }
    let kb = b as f64 / 1024.0;
    let mb = kb / 1024.0;
    let gb = mb / 1024.0;
    if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else if kb >= 1.0 {
        format!("{kb:.0} KB")
    } else {
        format!("{b} B")
    }
}

/// Host của một URL có scheme ("" nếu không có) — tương đương QUrl::host().
fn url_host(url: &str) -> String {
    let Some((_, rest)) = url.split_once("://") else {
        return String::new();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|h| h.trim_start_matches('[')).unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    host.to_lowercase()
}

/// Màu huy hiệu theo đuôi file (PDF đỏ, Word xanh dương, Excel xanh lá…).
fn ext_color(ext: &str) -> u32 {
    match ext {
        "pdf" => 0xed4245,
        "doc" | "docx" => 0x3b82f6,
        "xls" | "xlsx" | "csv" => 0x23a55a,
        "ppt" | "pptx" => 0xf07b3f,
        "zip" | "rar" | "7z" => 0xf0b232,
        "mp4" | "mov" => 0x9b59b6,
        "mp3" | "m4a" => 0xeb459e,
        _ => 0x5865f2,
    }
}

/// Huy hiệu hình trang giấy gập góc + chữ đuôi file (thay emoji 📎).
fn file_badge(ext: &str) -> AnyElement {
    let label: String = if ext.is_empty() { "FILE".into() } else { ext.chars().take(4).collect::<String>().to_uppercase() };
    let color = ext_color(&ext.to_lowercase());
    let font_px = if label.chars().count() > 3 { 8.0 } else { 9.0 };
    div()
        .w(px(30.))
        .h(px(38.))
        .flex_none()
        .relative()
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let (x, y) = (bounds.origin.x, bounds.origin.y);
                    let (w, h, f) = (bounds.size.width, bounds.size.height, px(9.)); // f = cạnh góc gập
                    let r = px(3.);
                    let at = |dx, dy| point(x + dx, y + dy);
                    let zero = px(0.);
                    let mut page = PathBuilder::fill();
                    page.move_to(at(r, zero));
                    page.line_to(at(w - f, zero));
                    page.line_to(at(w, f));
                    page.line_to(at(w, h - r));
                    page.curve_to(at(w - r, h), at(w, h));
                    page.line_to(at(r, h));
                    page.curve_to(at(zero, h - r), at(zero, h));
                    page.line_to(at(zero, r));
                    page.curve_to(at(r, zero), at(zero, zero));
                    page.close();
                    if let Ok(path) = page.build() {
                        window.paint_path(path, rgb(color));
                    }
                    let mut fold = PathBuilder::fill();
                    fold.move_to(at(w - f, zero));
                    fold.line_to(at(w - f, f));
                    fold.line_to(at(w, f));
                    fold.close();
                    if let Ok(path) = fold.build() {
                        window.paint_path(path, theme::alpha(0xffffff, 0.35));
                    }
                },
            )
            .absolute()
            .size_full(),
        )
        .child(
            div()
                .absolute()
                .top(px(9.))
                .bottom_0()
                .left_0()
                .right_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(font_px))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::WHITE))
                .child(SharedString::from(label)),
        )
        .into_any_element()
}

/// Dòng chữ mờ cho section trống.
fn empty_note(text: impl Into<SharedString>) -> Div {
    div().text_size(px(12.)).text_color(rgb(theme::TEXT_FAINT)).child(text.into())
}

/// Thẻ [icon][dòng chính xanh link / dòng phụ mờ], chữ tự cắt "…" theo bề rộng sidebar. Thẻ bo
/// góc nền tối, sáng lên khi hover — kiểu attachment Discord.
/// Dấu "đã lưu về máy" (đám mây ✓) ở góc trên phải một ô ảnh/video hoặc thẻ file.
fn synced_badge(id: (&'static str, usize)) -> impl IntoElement {
    div()
        .id(id)
        .absolute()
        .top(px(4.))
        .right(px(4.))
        .size(px(20.))
        .rounded_full()
        .bg(theme::alpha(0x000000, 0.55))
        .flex()
        .items_center()
        .justify_center()
        .tooltip(ui::tip("Đã lưu về máy"))
        .child(icons::icon("cloud-done", 14.0, theme::WHITE))
}

fn attachment_card(icon: AnyElement, primary: &str, secondary: &str) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(10.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(8.))
        .border_1()
        .border_color(rgb(theme::BG_RAIL))
        .bg(rgb(theme::BG_PANEL))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::BG_HOVER)))
        .child(icon)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::LINK))
                        .child(SharedString::from(primary.to_string())),
                )
                .when(!secondary.is_empty(), |col| {
                    col.child(
                        div()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(rgb(theme::TEXT_DIM))
                            .child(SharedString::from(secondary.to_string())),
                    )
                }),
        )
}

pub struct ConversationInfoPanel {
    client: ZcaClient,
    /// Nút "Sao chép link mời": None = nhãn mặc định, Some = trạng thái (đang lấy / đã sao chép / lỗi).
    invite_status: Option<String>,
    scroll: ScrollHandle,
    mode: Mode,
    id: String,
    name: String,
    meta: SharedString,
    avatar_url: String,      // URL tốt nhất (bản nét từ /user-info nếu có)
    avatar_fallback: String, // URL từ danh sách hội thoại — vẽ tạm trong lúc `avatar_url` đang tải
    avatar_seed: String,
    is_oa: bool,       // nhãn OA cạnh tên
    is_stranger: bool, // nhãn "Người lạ"

    // Ảnh đã chia sẻ → lightbox khi click ô lưới.
    media_full: Vec<String>,
    media_thumb: Vec<String>,
    media: Vec<MediaTile>,
    media_total: usize,      // tổng số ảnh/video của hội thoại (server đếm)
    media_oldest_ts: i64,    // ts tin cũ nhất đã tải (trang tiếp theo: beforeTs)
    media_expanded: bool,    // đã bấm "Xem tất cả" → hiện mọi ô đã tải + "Tải thêm"
    media_loading: bool,
    files: Vec<FileItem>,
    links: Vec<LinkItem>,
    /// Tài khoản ngân hàng đã lưu vào Ví QR từ hội thoại này.
    bank_accounts: Vec<crate::bridge::bankcard::SavedAccount>,
    /// Lotus: tổng số file / link của cả hội thoại (máy chủ đếm) — hiện "x / tổng" khi chỉ liệt kê một phần.
    files_total: i64,
    links_total: i64,
    /// Mốc tin cũ nhất đã tải của File / Link (phân trang "Xem thêm") + đang tải thêm.
    files_oldest_ts: i64,
    links_oldest_ts: i64,
    shared_more_loading: bool,
    /// Lotus: còn trang sau không (không đếm tổng — `count` của Lotus không tin được).
    media_has_more: bool,
    files_has_more: bool,
    links_has_more: bool,
    shared_loaded: bool,            // đã có kết quả File / Link (để hiện ghi chú "Chưa có …")
    media_loaded: bool,             // đã có kết quả lưới Ảnh / Video (vẽ ngay, không chờ File / Link)
    shared_refresh_gen: usize,      // gom nhiều tin media liên tiếp (gửi nhiều file) thành 1 lần tải lại
    file_menu: Option<(Target, Point<Pixels>)>, // menu chuột phải của thẻ file / ô ảnh-video: (mục, toạ độ)
    selected_files: Vec<String>,                // khoá (`ItemInfo::key`) các mục đang chọn (file + ảnh/video)
    forward_status: Option<(String, bool)>,    // dòng trạng thái "Gửi tới" (nội dung, là lỗi?)
    mutual: Option<Vec<RowItem>>,   // nhóm chung (None = chưa tải xong)
    members: Option<Vec<RowItem>>,  // thành viên nhóm (None = chưa tải xong)
}

impl EventEmitter<AppEvent> for ConversationInfoPanel {}

impl ConversationInfoPanel {
    pub fn new(client: ZcaClient, _cx: &mut Context<Self>) -> Self {
        ConversationInfoPanel {
            client,
            invite_status: None,
            scroll: ScrollHandle::new(),
            mode: Mode::None,
            id: String::new(),
            name: String::new(),
            meta: SharedString::default(),
            avatar_url: String::new(),
            avatar_fallback: String::new(),
            avatar_seed: String::new(),
            is_oa: false,
            is_stranger: false,
            media_full: Vec::new(),
            media_thumb: Vec::new(),
            media: Vec::new(),
            media_total: 0,
            media_oldest_ts: 0,
            media_expanded: false,
            media_loading: false,
            files: Vec::new(),
            links: Vec::new(),
            files_total: 0,
            links_total: 0,
            files_oldest_ts: 0,
            links_oldest_ts: 0,
            shared_more_loading: false,
            media_has_more: false,
            files_has_more: false,
            links_has_more: false,
            bank_accounts: Vec::new(),
            shared_loaded: false,
            media_loaded: false,
            shared_refresh_gen: 0,
            file_menu: None,
            selected_files: Vec::new(),
            forward_status: None,
            mutual: None,
            members: None,
        }
    }

    fn clear_all(&mut self) {
        self.media_full.clear();
        self.media_thumb.clear();
        self.media.clear();
        self.media_total = 0;
        self.media_oldest_ts = 0;
        self.media_expanded = false;
        self.media_loading = false;
        self.files.clear();
        self.links.clear();
        self.shared_loaded = false;
        self.media_loaded = false;
        self.mutual = None;
        self.members = None;
        self.file_menu = None;
        self.selected_files.clear();
        self.forward_status = None;
    }

    /// Đổi tên hiển thị (vd vừa đặt biệt danh) nếu đang hiển thị đúng hội thoại `id`.
    pub fn set_name(&mut self, id: &str, name: String, cx: &mut Context<Self>) {
        if self.id == id && !name.is_empty() {
            self.name = name;
            cx.notify();
        }
    }

    /// Đổi nhãn "Người lạ" của người đang hiển thị (vừa kết bạn / huỷ kết bạn).
    pub fn set_stranger(&mut self, user_id: &str, is_stranger: bool, cx: &mut Context<Self>) {
        if self.id == user_id && self.is_stranger != is_stranger {
            self.is_stranger = is_stranger;
            cx.notify();
        }
    }

    pub fn show_user(
        &mut self,
        user_id: String,
        name: String,
        avatar_url: String,
        is_oa: bool,
        is_stranger: bool,
        cx: &mut Context<Self>,
    ) {
        self.mode = Mode::User;
        self.id = user_id.clone();
        self.is_oa = is_oa;
        self.is_stranger = is_stranger;
        self.name = if name.is_empty() { user_id.clone() } else { name };
        self.meta = "Zalo".into();
        self.avatar_fallback = avatar_url.clone();
        self.avatar_url = avatar_url;
        self.avatar_seed = self.name.clone();
        self.scroll.set_offset(point(px(0.), px(0.)));

        // Đã có /user-info từ lần mở trước → dùng ngay (avatar nét + SĐT), không chờ API.
        if let Some(info) = ui::cached_user_info(&user_id, cx) {
            if !info.avatar_url.is_empty() {
                self.avatar_url = info.avatar_url;
            }
            if !info.phone.is_empty() {
                self.meta = info.phone.into();
            }
        }

        // Lấy SĐT/username thật cho dòng meta + avatar nét hơn.
        let client = self.client.clone();
        let uid = user_id.clone();
        ui::api(
            cx,
            move || client.user_info(&uid).map(|info| (uid, info)),
            |this, result, cx| {
                let Ok((uid, info)) = result else {
                    return;
                };
                ui::remember_user_info(&uid, &info, cx);
                if this.mode != Mode::User || this.id != uid {
                    return; // đã chuyển hội thoại khác trong lúc chờ
                }
                let mut changed = false;
                if !info.phone.is_empty() && this.meta.as_ref() != info.phone {
                    this.meta = info.phone.into();
                    changed = true;
                }
                // Chỉ đổi URL (ảnh cũ vẫn được vẽ tới khi ảnh mới sẵn sàng — xem `avatar_any`).
                // Giữ nguyên `avatar_seed` để màu/chữ fallback không đổi giữa chừng.
                if !info.avatar_url.is_empty() && this.avatar_url != info.avatar_url {
                    this.avatar_url = info.avatar_url;
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            },
        );

        // DM: hiện media/file/link/nhóm-chung; ẩn thành viên.
        self.clear_all();
        self.load_shared(user_id.clone(), cx); // thread id == user id
        self.load_mutual_groups(user_id, cx);
        cx.notify();
    }

    /// Người / nhóm đang xem vừa đổi ảnh đại diện hoặc tên: id → (tên, ảnh).
    pub fn apply_identity(&mut self, changed: &std::collections::HashMap<String, (String, String)>, cx: &mut Context<Self>) {
        let Some((name, avatar)) = changed.get(&self.id) else { return };
        // Đã đặt biệt danh → giữ biệt danh.
        if !name.is_empty() && super::conversation_list::conv_alias(self.client.kind(), &self.id).is_empty() {
            self.name = name.clone();
        }
        if !avatar.is_empty() && self.avatar_url != *avatar {
            // Ảnh cũ vẫn được vẽ tới khi ảnh mới tải xong.
            self.avatar_fallback = std::mem::replace(&mut self.avatar_url, avatar.clone());
        }
        cx.notify();
    }

    pub fn show_group(&mut self, group_id: String, name: String, avatar_url: String, cx: &mut Context<Self>) {
        self.mode = Mode::Group;
        self.id = group_id.clone();
        self.is_oa = false; // nhóm không có nhãn OA
        self.is_stranger = false;
        self.name = if name.is_empty() { group_id.clone() } else { name };
        self.meta = "Nhóm".into();
        self.avatar_fallback = avatar_url.clone();
        self.avatar_url = avatar_url;
        self.avatar_seed = self.name.clone();
        self.scroll.set_offset(point(px(0.), px(0.)));

        // Nhóm: media/file/link (như DM) + danh sách thành viên.
        self.clear_all();
        self.load_shared(group_id.clone(), cx); // thread id == group id
        self.load_members(group_id, cx);
        cx.notify();
    }

    /// Có tin mới trong hội thoại ĐANG mở (main_window gọi): nếu là ảnh/video/file/link → tải lại các
    /// block Ảnh / File / Link để thấy ngay (kể cả file mình vừa gửi). Đợi một nhịp ngắn để gom các tin
    /// về dồn dập (gửi nhiều file một lượt) thành MỘT lần gọi /messages.
    pub fn on_new_message(&mut self, m: &Message, cx: &mut Context<Self>) {
        if self.mode == Mode::None || self.id.is_empty() {
            return;
        }
        if !matches!(parse_content(m).kind, Kind::Photo | Kind::Video | Kind::File | Kind::Link) {
            return;
        }
        self.shared_refresh_gen += 1;
        let generation = self.shared_refresh_gen;
        ui::after(cx, Duration::from_millis(700), move |this, cx| {
            if this.shared_refresh_gen == generation && this.mode != Mode::None && !this.id.is_empty() {
                let id = this.id.clone();
                this.load_shared(id, cx);
            }
        });
    }

    /// Cập nhật bản lưu trên máy của các ô ảnh/video + thẻ file (sau sự kiện `media_saved`) — không
    /// nạp lại danh sách, chỉ tra lại `local_media`.
    pub fn refresh_local(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        for tile in self.media.iter_mut().filter(|t| t.local.is_none()) {
            tile.local = [&tile.url, &tile.open_url, &tile.poster]
                .into_iter()
                .filter(|u| !u.is_empty())
                .find_map(|u| crate::bridge::local_media::path_for(u));
            changed |= tile.local.is_some();
        }
        for file in self.files.iter_mut().filter(|f| f.local.is_none()) {
            file.local = crate::bridge::local_media::path_for(&file.url);
            changed |= file.local.is_some();
        }
        if changed {
            cx.notify();
        }
    }

    /// Nạp lại mục "Tài khoản ngân hàng" (Ví QR) của hội thoại đang hiển thị.
    pub fn reload_bank(&mut self, cx: &mut Context<Self>) {
        if self.id.is_empty() {
            return;
        }
        let (kind, id) = (self.client.kind(), self.id.clone());
        ui::api(cx, move || ZcaClient::wallet().wallet_accounts(Some((kind, &id))).map(|l| (id, l)), |this, result, cx| {
            if let Ok((id, list)) = result {
                if this.id == id {
                    this.bank_accounts = list;
                    cx.notify();
                }
            }
        });
    }

    /// Mục "Tài khoản ngân hàng": mỗi dòng ngân hàng · STK · chủ TK; bấm → mở Ví QR tại tài khoản đó.
    fn render_bank_accounts(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div().flex().flex_col().gap(px(4.));
        for a in &self.bank_accounts {
            let id = a.id;
            body = body.child(
                div()
                    .id(("info-bank", id as usize))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_RAIL))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(ui::bank_logo::bank_logo(&a.bin, &a.logo, &a.bank_label(), 28.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(SharedString::from(format!("{} · {}", a.bank_label(), a.account))),
                            )
                            .when(!a.holder.is_empty(), |d| {
                                d.child(div().truncate().text_size(px(12.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(a.holder.clone())))
                            }),
                    )
                    .tooltip(ui::tip("Mở trong Ví QR"))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(AppEvent::OpenWallet(Some(id))))),
            );
        }
        body.into_any_element()
    }

    /// Thêm một ô ảnh/video (tin `m`) vào lưới "Ảnh / Video".
    fn push_media_tile(&mut self, m: &Message, pc: crate::bridge::ParsedContent) {
            let video = matches!(pc.kind, Kind::Video);
            let full = if pc.url.is_empty() { pc.thumb_url.clone() } else { pc.url.clone() };
            let thumb = if pc.thumb_url.is_empty() { pc.url.clone() } else { pc.thumb_url.clone() };
            // Tên/đuôi khi tải về / gửi lại: video giữ tên gốc nếu có; ảnh Zalo không có
            // tên → "zalo-anh-<msgId>.jpg" (URL .jxl đổi sang .jpg để app nào cũng mở được).
            let id_part = if m.msg_id.is_empty() { m.ts.to_string() } else { m.msg_id.clone() };
            let (url, name, ext) = if video {
                let name = if !pc.file_name.is_empty() { pc.file_name.clone() } else { format!("zalo-video-{id_part}.mp4") };
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_else(|| "mp4".into());
                (full.clone(), name, ext)
            } else {
                let url = images::jxl_to_jpg(&full);
                let ext = match url_ext(&url) {
                    e if matches!(e.as_str(), "jpg" | "jpeg" | "png" | "gif" | "webp") => e,
                    _ => "jpg".into(),
                };
                (url, format!("zalo-anh-{id_part}.{ext}"), ext)
            };
            let (msg_id, cli_msg_id) = (m.msg_id.clone(), m.cli_msg_id.clone());
            let local = [&url, &full, &thumb].into_iter().find_map(|u| crate::bridge::local_media::path_for(u));
            if video {
                // Video: poster là thumb (url là file video, không decode được thành ảnh).
                self.media.push(MediaTile {
                    poster: pc.thumb_url,
                    video,
                    open_url: full,
                    index: 0,
                    url,
                    name,
                    ext,
                    msg_id,
                    cli_msg_id,
                    local,
                });
            } else {
                self.media.push(MediaTile {
                    poster: thumb.clone(),
                    video,
                    open_url: String::new(),
                    index: self.media_full.len(),
                    url,
                    name,
                    ext,
                    msg_id,
                    cli_msg_id,
                    local,
                });
                self.media_full.push(full);
                self.media_thumb.push(thumb);
            }
    }

    /// Tải lưới "Ảnh / Video" theo trang (chỉ tin ảnh + video, GIF/sticker không tính). `more` = trang
    /// tiếp theo (cũ hơn); không thì nạp lại từ đầu, giữ số ô đang hiện nếu đã bấm "Xem tất cả".
    fn load_media(&mut self, thread_id: String, more: bool, cx: &mut Context<Self>) {
        if self.media_loading {
            return;
        }
        self.media_loading = true;
        let before = if more { self.media_oldest_ts } else { 0 };
        let page = if self.client.is_mtproto() { LOTUS_MEDIA_PAGE } else { MEDIA_PAGE };
        let limit = if more { page } else if self.media_expanded { self.media.len().clamp(MEDIA_PREVIEW, 100) } else { MEDIA_PREVIEW };
        let client = self.client.clone();
        ui::api(
            cx,
            move || client.media_messages(&thread_id, limit, before).map(|r| (thread_id, r)),
            move |this, result, cx| {
                this.media_loading = false;
                let Ok((thread_id, (msgs, total, has_more))) = result else {
                    cx.notify();
                    return;
                };
                if this.mode == Mode::None || this.id != thread_id {
                    return;
                }
                this.media_has_more = has_more;
                this.media_loaded = true;
                if !more {
                    this.media_full.clear();
                    this.media_thumb.clear();
                    this.media.clear();
                }
                for m in &msgs {
                    let pc = parse_content(m);
                    if matches!(pc.kind, Kind::Photo | Kind::Video) {
                        this.push_media_tile(m, pc);
                    }
                }
                if let Some(last) = msgs.last() {
                    this.media_oldest_ts = last.ts;
                }
                // Hết kết quả → coi như đã tải đủ dù tổng đếm lệch (tin không hiển thị được). Không dựa vào
                // "ít hơn limit": Lotus thường trả hụt vài tin mỗi trang (gộp album) dù còn nhiều trang.
                let exhausted = msgs.is_empty() || (!this.client.is_mtproto() && msgs.len() < limit);
                // Trang sau ("Tải thêm"): giữ tổng của trang đầu (Lotus chỉ đếm chính xác ở trang đầu).
                let total = if more && this.media_total > 0 { this.media_total } else { total as usize };
                this.media_total = if exhausted { this.media.len() } else { total.max(this.media.len()) };
                cx.notify();
            },
        );
    }

    fn load_shared(&mut self, thread_id: String, cx: &mut Context<Self>) {
        self.bank_accounts.clear();
        self.reload_bank(cx);
        self.load_media(thread_id.clone(), false, cx);
        let client = self.client.clone();
        // Lotus: file / link lọc bằng messages.search trên máy chủ (đủ lịch sử + tổng số như app Lotus).
        // Zalo: lọc trong 200 tin gần nhất.
        let lotus = client.is_mtproto();
        ui::api(
            cx,
            move || {
                if lotus {
                    // File + link song song (mỗi lượt là một messages.search trên máy chủ Lotus).
                    let (files, links) = std::thread::scope(|sc| {
                        let f = sc.spawn(|| client.typed_messages(&thread_id, "file", LIST_FIRST, 0));
                        let l = client.typed_messages(&thread_id, "link", LIST_FIRST, 0);
                        (f.join().unwrap_or_else(|_| Err(crate::bridge::client::ApiError { message: "lỗi luồng tải file".into(), status: 0 })), l)
                    });
                    let ((files, nf, mf), (links, nl, ml)) = (files?, links?);
                    Ok((thread_id, files, links, nf, nl, mf, ml))
                } else {
                    client.messages(&thread_id, 200, 0).map(|msgs| (thread_id, msgs, Vec::new(), 0, 0, false, false))
                }
            },
            move |this, result, cx| {
                let Ok((thread_id, file_msgs, link_msgs, nf, nl, mf, ml)) = result else {
                    return;
                };
                if this.mode == Mode::None || this.id != thread_id {
                    return; // đã chuyển hội thoại khác trong lúc chờ
                }
                this.files.clear();
                this.links.clear();
                this.files_total = nf;
                this.links_total = nl;
                this.files_has_more = mf;
                this.links_has_more = ml;
                this.files_oldest_ts = file_msgs.last().map_or(0, |m| m.ts);
                this.links_oldest_ts = link_msgs.last().map_or(0, |m| m.ts);
                for m in file_msgs.iter().chain(&link_msgs) {
                    this.add_shared(m, lotus, LIST_MAX);
                }
                this.shared_loaded = true;
                // Tải lại (có file mới…) → giữ lựa chọn của những file còn trong danh sách.
                let mut keys: Vec<String> = this.files.iter().map(|f| f.key().to_string()).collect();
                keys.extend((0..this.media.len()).filter_map(|ix| this.info(Target::Media(ix)).map(|i| i.key)));
                keys.extend((0..this.links.len()).filter_map(|ix| this.info(Target::Link(ix)).map(|i| i.key)));
                this.selected_files.retain(|k| keys.contains(k));
                this.file_menu = None;
                cx.notify();
            },
        );
    }

    /// Một tin của kết quả File / Link → mục ở danh sách tương ứng (tối đa `cap` mục mỗi danh sách).
    fn add_shared(&mut self, m: &Message, lotus: bool, cap: usize) {
        // Tin đã thu hồi vẫn còn content cũ trong DB → không liệt kê (khung chat cũng ẩn nội dung).
        if m.r#type == "recalled" {
            return;
        }
        let this = self;
                    let mut pc = parse_content(m);
                    // Lotus: tin chữ có link (kết quả lọc "link") → mục link với URL đầu tiên trong tin.
                    if lotus && pc.kind == Kind::Text {
                        if let Some(url) = pc.text.split_whitespace().find(|w| w.starts_with("http://") || w.starts_with("https://")) {
                            pc.url = url.to_string();
                            pc.title = String::new();
                            pc.kind = Kind::Link;
                        }
                    }
                    // Lotus: ảnh gửi dạng tệp (kết quả lọc "tài liệu") → liệt kê ở File như app Lotus.
                    if lotus && pc.kind == Kind::Photo && m.r#type == "photo" && !pc.file_name.is_empty() {
                        pc.kind = Kind::File;
                    }
                    match pc.kind {
                        Kind::File if this.files.len() < cap => {
                            let mut name = if pc.file_name.is_empty() { pc.title.clone() } else { pc.file_name.clone() };
                            if name.is_empty() {
                                name = "Tệp".into();
                            }
                            let mut ext = pc.file_ext.clone();
                            if ext.is_empty() {
                                if let Some((_, tail)) = name.rsplit_once('.') {
                                    ext = tail.to_string();
                                }
                            }
                            ext = ext.replace('.', "");
                            if ext.chars().count() > 5 {
                                ext.clear();
                            }
                            let mut sub = Vec::new();
                            if !ext.is_empty() {
                                sub.push(ext.to_uppercase());
                            }
                            if pc.file_size > 0 {
                                sub.push(human_size(pc.file_size));
                            }
                            let date = sent_date(m.ts);
                            if !date.is_empty() {
                                sub.push(date);
                            }
                            this.files.push(FileItem {
                                name,
                                ext,
                                size: pc.file_size,
                                local: crate::bridge::local_media::path_for(&pc.url),
                                url: pc.url,
                                sub: sub.join(" · "),
                                msg_id: m.msg_id.clone(),
                                cli_msg_id: m.cli_msg_id.clone(),
                            });
                        }
                        Kind::Link if this.links.len() < cap => {
                            let host = url_host(&pc.url);
                            let (primary, secondary) = if pc.title.is_empty() {
                                (pc.url.clone(), host)
                            } else {
                                (pc.title.clone(), if host.is_empty() { pc.url.clone() } else { host })
                            };
                            this.links.push(LinkItem {
                                primary,
                                secondary,
                                url: pc.url,
                                thumb: pc.thumb_url,
                                msg_id: m.msg_id.clone(),
                                cli_msg_id: m.cli_msg_id.clone(),
                            });
                        }
                        _ => {}
                    }
    }

    /// "Xem thêm" ở File / Link (Lotus): tải trang tiếp theo (cũ hơn) và nối vào danh sách.
    fn load_more_shared(&mut self, link: bool, cx: &mut Context<Self>) {
        if self.shared_more_loading || self.id.is_empty() {
            return;
        }
        self.shared_more_loading = true;
        let before = if link { self.links_oldest_ts } else { self.files_oldest_ts };
        let (client, thread_id) = (self.client.clone(), self.id.clone());
        let lotus = client.is_mtproto();
        cx.notify();
        ui::api(
            cx,
            move || {
                client
                    .typed_messages(&thread_id, if link { "link" } else { "file" }, LIST_PAGE, before)
                    .map(|r| (thread_id, r))
            },
            move |this, result, cx| {
                this.shared_more_loading = false;
                let Ok((thread_id, (msgs, _, has_more))) = result else {
                    cx.notify();
                    return;
                };
                if this.mode == Mode::None || this.id != thread_id {
                    return;
                }
                if link {
                    this.links_has_more = has_more;
                } else {
                    this.files_has_more = has_more;
                }
                let before_len = if link { this.links.len() } else { this.files.len() };
                for m in &msgs {
                    this.add_shared(m, lotus, usize::MAX);
                }
                let now_len = if link { this.links.len() } else { this.files.len() };
                // Hết kết quả → chốt tổng = số đã có (ẩn nút "Xem thêm").
                if msgs.is_empty() || now_len == before_len && msgs.len() < 3 {
                    if link {
                        this.links_total = this.links.len() as i64;
                    } else {
                        this.files_total = this.files.len() as i64;
                    }
                }
                if let Some(last) = msgs.last() {
                    if link {
                        this.links_oldest_ts = last.ts;
                    } else {
                        this.files_oldest_ts = last.ts;
                    }
                }
                cx.notify();
            },
        );
    }

    fn load_mutual_groups(&mut self, user_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(
            cx,
            move || client.mutual_groups(&user_id).map(|o| (user_id, o)),
            |this, result, cx| {
                let Ok((user_id, o)) = result else {
                    return;
                };
                if this.mode != Mode::User || this.id != user_id {
                    return; // đã chuyển hội thoại khác trong lúc chờ
                }
                this.mutual = Some(
                    jarr(&o, "groups")
                        .iter()
                        .map(|g| {
                            let gid = jstr(g, "groupId");
                            let name = jstr(g, "name");
                            RowItem { name: if name.is_empty() { gid.clone() } else { name }, id: gid, avatar: jstr(g, "avatar") }
                        })
                        .collect(),
                );
                cx.notify();
            },
        );
    }

    fn load_members(&mut self, group_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(
            cx,
            move || client.group_member_list(&group_id).map(|o| (group_id, o)),
            |this, result, cx| {
                let Ok((group_id, o)) = result else {
                    return;
                };
                if this.mode != Mode::Group || this.id != group_id {
                    return; // đã chuyển hội thoại khác trong lúc chờ
                }
                // Lotus: loại nhóm riêng tư / công khai cạnh chữ "Nhóm".
                match jstr(&o, "groupPrivacy").as_str() {
                    "private" => this.meta = "Nhóm · Private".into(),
                    "public" => this.meta = "Nhóm · Public".into(),
                    _ => {}
                }
                // Biết đủ thành viên → phân màu tên cả nhóm một lượt (khung chat dùng cùng bảng màu).
                let ids: Vec<String> = jarr(&o, "members").iter().map(|m| jstr(m, "userId")).collect();
                theme::register_names(&group_id, &ids);
                this.members = Some(
                    jarr(&o, "members")
                        .iter()
                        .map(|m| {
                            let uid = jstr(m, "userId");
                            let name = jstr(m, "displayName");
                            RowItem { name: if name.is_empty() { uid.clone() } else { name }, id: uid, avatar: jstr(m, "avatar") }
                        })
                        .collect(),
                );
                cx.notify();
            },
        );
    }

    // ---- click -------------------------------------------------------------------------

    fn open_media(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(tile) = self.media.get(ix) else {
            return;
        };
        if tile.video {
            if !tile.open_url.is_empty() {
                // Phát ngay trong app (lightbox video).
                cx.emit(AppEvent::PlayVideo { url: tile.open_url.clone(), poster: tile.poster.clone(), title: tile.name.clone() });
            }
        } else {
            // ô ảnh → lightbox lướt qua các ảnh đã chia sẻ
            cx.emit(AppEvent::ViewImages {
                full: self.media_full.clone(),
                thumb: self.media_thumb.clone(),
                index: tile.index,
            });
        }
    }

    /// Thông tin chung của một mục (thẻ file hoặc ô ảnh/video).
    fn info(&self, t: Target) -> Option<ItemInfo> {
        match t {
            Target::File(ix) => self.files.get(ix).map(|f| ItemInfo {
                link: false,
                key: f.key().to_string(),
                url: f.url.clone(),
                name: f.name.clone(),
                ext: f.ext.clone(),
                msg_id: f.msg_id.clone(),
                cli_msg_id: f.cli_msg_id.clone(),
                local: f.local.clone(),
            }),
            Target::Media(ix) => self.media.get(ix).map(|m| ItemInfo {
                link: false,
                key: format!("m:{}", if m.url.is_empty() { &m.poster } else { &m.url }),
                url: m.url.clone(),
                name: m.name.clone(),
                ext: m.ext.clone(),
                msg_id: m.msg_id.clone(),
                cli_msg_id: m.cli_msg_id.clone(),
                local: m.local.clone(),
            }),
            Target::Link(ix) => self.links.get(ix).map(|l| ItemInfo {
                link: true,
                key: format!("l:{}:{}", l.msg_id, l.url),
                url: l.url.clone(),
                name: l.primary.clone(),
                ext: super::open_with::LINK_KEY.to_string(),
                msg_id: l.msg_id.clone(),
                cli_msg_id: l.cli_msg_id.clone(),
                local: None,
            }),
        }
    }

    fn is_selected(&self, t: Target) -> bool {
        self.info(t).is_some_and(|i| self.selected_files.contains(&i.key))
    }

    /// Mọi mục đang chọn (ảnh/video trước, rồi file — theo thứ tự hiển thị).
    fn selected_items(&self) -> Vec<ItemInfo> {
        (0..self.media.len())
            .map(Target::Media)
            .chain((0..self.files.len()).map(Target::File))
            .chain((0..self.links.len()).map(Target::Link))
            .filter_map(|t| self.info(t))
            .filter(|i| self.selected_files.contains(&i.key))
            .collect()
    }

    fn toggle_select(&mut self, t: Target, cx: &mut Context<Self>) {
        let Some(key) = self.info(t).map(|i| i.key) else { return };
        match self.selected_files.iter().position(|k| *k == key) {
            Some(pos) => {
                self.selected_files.remove(pos);
            }
            None => self.selected_files.push(key),
        }
        self.file_menu = None;
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_files.clear();
        cx.notify();
    }

    /// "Đi tới tin nhắn": cuộn khung chat tới tin chứa mục `t` (MainWindow tự nạp thêm tin cũ nếu cần).
    fn jump_to(&mut self, t: Target, cx: &mut Context<Self>) {
        self.file_menu = None;
        let Some(item) = self.info(t) else { return };
        if item.msg_id.is_empty() && item.cli_msg_id.is_empty() {
            return;
        }
        cx.emit(AppEvent::JumpToMessage(serde_json::json!({
            "convId": self.id,
            "type": if self.mode == Mode::Group { "group" } else { "user" },
            "name": self.name,
            "msgId": item.msg_id,
            "cliMsgId": item.cli_msg_id,
        })));
        cx.notify();
    }

    /// "Gửi tới…": các mục đang chọn (nếu `t` nằm trong lựa chọn hoặc `t` = None) hoặc chỉ mục `t` →
    /// chọn hội thoại đích (đa chọn) → gửi lại SONG SONG tới từng hội thoại, giữ nguyên tên file.
    fn forward_files(&mut self, t: Option<Target>, cx: &mut Context<Self>) {
        self.file_menu = None;
        let use_selection = match t {
            None => true,
            Some(t) => self.is_selected(t),
        };
        let items: Vec<ItemInfo> =
            if use_selection { self.selected_items() } else { t.and_then(|t| self.info(t)).into_iter().collect() };
        let items: Vec<ItemInfo> = items.into_iter().filter(|i| i.url.starts_with("http")).collect();
        // File/ảnh → gửi lại đính kèm (giữ tên); liên kết → một tin nhắn chữ (mỗi link một dòng).
        let files: Vec<(String, String)> = items.iter().filter(|i| !i.link).map(|i| (i.url.clone(), i.name.clone())).collect();
        let links: Vec<String> = items.iter().filter(|i| i.link).map(|i| i.url.clone()).collect();
        if files.is_empty() && links.is_empty() {
            return;
        }
        let n_files = files.len() + links.len();
        let loader_client = self.client.clone();
        let dialog = cx.new(|cx| {
            PickListDialog::new(
                if n_files == 1 { "Gửi tới".to_string() } else { format!("Gửi {n_files} mục tới") },
                "Chọn hội thoại nhận:",
                "Gửi",
                "(Chưa có hội thoại nào)",
                move || {
                    let convs = loader_client.conversations().map_err(|e| format!("Lỗi tải hội thoại: {e}"))?;
                    Ok(convs
                        .into_iter()
                        .filter(|c| !c.latest.conv_id.is_empty())
                        .map(|c| PickItem {
                            label: match conversation_list::conv_alias(loader_client.kind(), &c.latest.conv_id) {
                                alias if !alias.is_empty() => alias,
                                _ if c.name.is_empty() => c.latest.conv_id.clone(),
                                _ => c.name,
                            },
                            avatar: c.avatar,
                            id: c.latest.conv_id,
                            ty: c.latest.thread_type,
                            checked: false,
                        })
                        .collect())
                },
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, result: &PickResult, cx| {
            let targets: Vec<(String, ThreadType)> = result.0.iter().map(|i| (i.id.clone(), i.ty)).collect();
            if targets.is_empty() {
                return;
            }
            let n_targets = targets.len();
            if use_selection {
                this.selected_files.clear();
            }
            this.forward_status = Some((format!("Đang gửi {n_files} mục tới {n_targets} hội thoại…"), false));
            cx.notify();
            let (client, files, links) = (this.client.clone(), files.clone(), links.clone());
            ui::api(
                cx,
                move || {
                    // Mỗi hội thoại đích một luồng (song song); trong mỗi lượt server cũng gửi file song song.
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = targets
                            .iter()
                            .map(|(id, ty)| {
                                let (client, files, links) = (&client, &files, &links);
                                scope.spawn(move || {
                                    let mut last = Ok(Value::Null);
                                    if !links.is_empty() {
                                        last = client.send_text(id, *ty, &links.join("\n"), &Value::Null, &[]);
                                    }
                                    if !files.is_empty() {
                                        last = last.and_then(|_| client.send_named_attachments(id, *ty, files));
                                    }
                                    last
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| h.join().map_err(|_| "lỗi luồng gửi".to_string()).and_then(|r| r.map_err(|e| e.to_string())))
                            .collect::<Vec<Result<Value, String>>>()
                    })
                },
                move |this, results, cx| {
                    let errors: Vec<String> = results.into_iter().filter_map(Result::err).collect();
                    this.forward_status = Some(if errors.is_empty() {
                        (format!("Đã gửi {n_files} mục tới {n_targets} hội thoại."), false)
                    } else {
                        (
                            format!(
                                "Gửi lỗi tới {}/{} hội thoại: {} (file có thể đã hết hạn trên Zalo)",
                                errors.len(),
                                n_targets,
                                errors[0]
                            ),
                            true,
                        )
                    });
                    cx.notify();
                    // Tự ẩn thông báo thành công sau vài giây.
                    if errors.is_empty() {
                        ui::after(cx, Duration::from_secs(5), |this, cx| {
                            if this.forward_status.as_ref().is_some_and(|(_, err)| !err) {
                                this.forward_status = None;
                                cx.notify();
                            }
                        });
                    }
                },
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
        cx.notify();
    }

    /// Menu chuột phải của thẻ file / ô ảnh-video: Xem trước · Mở bằng <app> · Mở bằng… · Đi tới tin
    /// nhắn · Chọn/Bỏ chọn · Gửi tới…
    fn render_file_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (t, pos) = self.file_menu?;
        let item_info = self.info(t)?;
        let selected = self.is_selected(t);
        let can_jump = !item_info.msg_id.is_empty() || !item_info.cli_msg_id.is_empty();
        let can_open = item_info.url.starts_with("http");
        let n_sel = self.selected_files.len();
        let forward_label = if selected && n_sel > 1 { format!("Gửi {n_sel} mục đã chọn tới…") } else { "Gửi tới…".to_string() };
        let item = |id: &'static str, label: String, enabled: bool| ConversationList::menu_item(id, label, enabled, false);
        let panel = ConversationList::menu_panel()
            .id("file-menu")
            .w(px(220.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.file_menu = None;
                cx.notify();
            }))
            // File/ảnh: xem trong app. Liên kết: không có "xem trước" (mục "Mở liên kết" bên dưới).
            .when(!item_info.link, |menu| {
                menu.child(item("fm-preview", "Xem trước".into(), true).on_click(cx.listener(move |this, _, _, cx| {
                    this.file_menu = None;
                    match t {
                        Target::File(ix) => this.open_file(ix, cx),
                        Target::Media(ix) => this.open_media(ix, cx),
                        Target::Link(ix) => this.open_link(ix, cx),
                    }
                    cx.notify();
                })))
            })
            // Mở bằng ứng dụng của máy: đã lưu "luôn mở bằng" cho loại này → mở thẳng; chưa → hộp chọn
            // (liên kết chưa lưu → trình duyệt mặc định, như bấm thường).
            .child(
                item(
                    "fm-open",
                    match super::open_with::saved_app(&item_info.ext) {
                        Some(app) => format!("Mở bằng {}", app.name),
                        None if item_info.link => "Mở liên kết".into(),
                        None => "Mở file".into(),
                    },
                    can_open,
                )
                .when(can_open, |d| d.on_click(cx.listener(move |this, _, _, cx| this.open_with(t, false, cx)))),
            )
            .child(
                item("fm-open-with", "Mở bằng…".into(), can_open)
                    .when(can_open, |d| d.on_click(cx.listener(move |this, _, _, cx| this.open_with(t, true, cx)))),
            )
            // Mở trình quản lý file, chọn sẵn file: đã có bản lưu trên máy → mở luôn; chưa có (vd Lotus —
            // server không tự tải media về) → tải về bản tạm ở nền rồi mở (như nút ở trình xem ảnh / file).
            .when(!item_info.link, |menu| {
                let local = item_info.local.clone();
                let enabled = local.is_some() || can_open;
                let (url, name, ext) = (item_info.url.clone(), item_info.name.clone(), item_info.ext.clone());
                menu.child(item("fm-reveal", "Mở thư mục chứa file".into(), enabled).when(enabled, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        this.file_menu = None;
                        match &local {
                            Some(path) => super::focus::reveal_in_folder(path.clone()),
                            None => super::focus::reveal_media(url.clone(), name.clone(), ext.clone()),
                        }
                        cx.notify();
                    }))
                }))
            })
            .when(item_info.link, |menu| {
                let url = item_info.url.clone();
                menu.child(item("fm-copy", "Sao chép liên kết".into(), true).on_click(cx.listener(move |this, _, _, cx| {
                    crate::clip_history::copy_text(url.clone(), cx);
                    this.file_menu = None;
                    cx.notify();
                })))
            })
            .child(
                item("fm-jump", "Đi tới tin nhắn".into(), can_jump)
                    .when(can_jump, |d| d.on_click(cx.listener(move |this, _, _, cx| this.jump_to(t, cx)))),
            )
            .child(ConversationList::menu_separator())
            .child(
                item("fm-select", if selected { "Bỏ chọn".into() } else { "Chọn".into() }, true)
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_select(t, cx))),
            )
            .child(
                item("fm-forward", forward_label, can_open || (selected && n_sel > 1))
                    .on_click(cx.listener(move |this, _, _, cx| this.forward_files(Some(t), cx))),
            );
        Some(
            deferred(anchored().position(pos).snap_to_window_with_margin(Edges::all(px(8.))).child(panel))
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// Mở mục bằng ứng dụng của máy (`force_chooser` = luôn hiện hộp chọn ứng dụng).
    fn open_with(&mut self, t: Target, force_chooser: bool, cx: &mut Context<Self>) {
        self.file_menu = None;
        if let Some(item) = self.info(t) {
            if item.link && !force_chooser && super::open_with::saved_app(&item.ext).is_none() {
                super::focus::open_url(&item.url, cx); // chưa chọn app riêng → trình duyệt mặc định
            } else if item.link {
                super::open_with::open_link(item.url, item.name, force_chooser, cx);
            } else {
                super::open_with::open_file(item.url, item.name, item.ext, force_chooser, cx);
            }
        }
        cx.notify();
    }

    fn open_file(&mut self, ix: usize, cx: &mut Context<Self>) {
        // Click → popup xem file trong app (FileViewer) thay vì mở trình duyệt.
        if let Some(file) = self.files.get(ix) {
            cx.emit(AppEvent::ViewFile {
                url: file.url.clone(),
                name: file.name.clone(),
                ext: file.ext.clone(),
                size: file.size,
            });
        }
    }

    /// Thanh "Đã chọn N mục" [Gửi tới] [Bỏ chọn] — hiện ở mục đầu tiên có phần tử đang chọn.
    fn render_selection_bar(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT))
                    .child(SharedString::from(format!("Đã chọn {} mục", self.selected_files.len()))),
            )
            .child(ui::primary_button("files-forward", "Gửi tới").on_click(cx.listener(|this, _, _, cx| this.forward_files(None, cx))))
            .child(ui::ghost_button("files-clear", "Bỏ chọn").on_click(cx.listener(|this, _, _, cx| this.clear_selection(cx))))
    }

    fn open_link(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.links.get(ix).is_some_and(|l| !l.url.is_empty()) {
            // Đã chọn "luôn mở liên kết bằng …" → ứng dụng đó; chưa → trình duyệt mặc định.
            self.open_with(Target::Link(ix), false, cx);
        }
    }

    // ---- render ------------------------------------------------------------------------

    /// Nút "Sao chép link mời" (nhóm Lotus): lấy link từ server → clipboard, đổi chữ báo kết quả vài giây.
    fn render_invite_link(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = self.invite_status.clone().unwrap_or_else(|| "Sao chép link mời".into());
        div()
            .id("copy-invite")
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(6.))
            .cursor_pointer()
            .text_size(px(14.))
            .text_color(rgb(theme::LINK))
            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
            .child(icons::icon("link", 18.0, theme::LINK))
            .child(SharedString::from(label))
            .on_click(cx.listener(|this, _, _, cx| {
                let (client, gid) = (this.client.clone(), this.id.clone());
                this.invite_status = Some("Đang lấy link…".into());
                cx.notify();
                ui::api(cx, move || client.group_invite_link(&gid), |this, result, cx| {
                    this.invite_status = Some(match result {
                        Ok(link) if !link.is_empty() => {
                            crate::clip_history::copy_text(link, cx);
                            "Đã sao chép link mời".into()
                        }
                        Ok(_) => "Nhóm chưa có link mời".into(),
                        Err(e) => format!("Lỗi: {e}"),
                    });
                    cx.notify();
                    ui::after(cx, Duration::from_secs(3), |this, cx| {
                        this.invite_status = None;
                        cx.notify();
                    });
                });
            }))
    }

    fn section(title: &'static str) -> Div {
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(8.))
            .px(px(SECTION_PAD))
            .pt(px(10.))
            .pb(px(6.))
            .child(ui::caption(title))
    }

    fn body() -> Div {
        div().flex().flex_col().gap(px(4.))
    }

    /// Bề rộng ô lưới theo bề rộng sidebar hiện tại (co giãn khi kéo splitter).
    fn media_cell(&self) -> f32 {
        let width = f32::from(self.scroll.bounds().size.width);
        let width = if width > 0.0 { width } else { 300.0 };
        let inner = width - SECTION_PAD * 2.0;
        ((inner - MEDIA_GAP * (MEDIA_COLS as f32 - 1.0)) / MEDIA_COLS as f32).floor().max(24.0)
    }

    // Ô ảnh/video vuông kiểu Discord: ảnh LẤP ĐẦY ô (cover + crop giữa), bo góc, sáng nhẹ khi
    // hover, video có nút ▶.
    fn render_media(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.media_loaded && self.media.is_empty() {
            return Self::body().into_any_element();
        }
        // Trạng thái "Gửi tới" (đang gửi / xong / lỗi) — mục đầu tiên của sidebar nên luôn thấy được.
        let mut body = Self::body();
        if let Some((text, is_error)) = &self.forward_status {
            body = body.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(if *is_error { theme::RED } else { theme::TEXT_MUTED }))
                    .child(SharedString::from(text.clone())),
            );
        }
        if self.media.is_empty() {
            return body.child(empty_note("Chưa có ảnh hoặc video")).into_any_element();
        }
        if self.selected_files.iter().any(|k| k.starts_with("m:")) {
            body = body.child(self.render_selection_bar(cx));
        }
        let cell = self.media_cell();
        let menu_target = self.file_menu.map(|(t, _)| t);
        let mut grid = div().flex().flex_wrap().gap(px(MEDIA_GAP));
        let shown = if self.media_expanded { self.media.len() } else { self.media.len().min(MEDIA_PREVIEW) };
        for (ix, tile) in self.media.iter().enumerate().take(shown) {
            let selected = self.is_selected(Target::Media(ix));
            let highlighted = selected || menu_target == Some(Target::Media(ix));
            grid = grid.child(
                div()
                    .id(("media", ix))
                    .size(px(cell))
                    .flex_none()
                    .relative()
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_RAIL))
                    .cursor_pointer()
                    .child(images::cover(&tile.poster, cell, cell, 6.0, cx))
                    .when(tile.video, |d| {
                        d.child(
                            div().absolute().inset_0().flex().items_center().justify_center().child(
                                div()
                                    .size(px(28.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(theme::alpha(0x000000, 0.59))
                                    .child(icons::icon("play", 14.0, theme::WHITE)),
                            ),
                        )
                    })
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(px(6.))
                            .when(highlighted, |d| d.border_2().border_color(rgb(theme::BLURPLE)))
                            .hover(|s| s.bg(theme::alpha(0xffffff, 0.11))),
                    )
                    // Đã lưu về máy → dấu đám mây ✓ góc trên phải (đang chọn thì dấu chọn thay chỗ).
                    .when(!selected && tile.local.is_some(), |d| d.child(synced_badge(("media-synced", ix))))
                    // Đang chọn → dấu ✓ góc trên phải.
                    .when(selected, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(4.))
                                .right(px(4.))
                                .size(px(20.))
                                .rounded_full()
                                .bg(rgb(theme::BLURPLE))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icons::icon("check", 14.0, theme::WHITE)),
                        )
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.file_menu = Some((Target::Media(ix), e.position));
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.selected_files.is_empty() {
                            this.open_media(ix, cx)
                        } else {
                            this.toggle_select(Target::Media(ix), cx)
                        }
                    })),
            );
        }
        body.child(grid).child(self.render_media_footer(shown, cx)).into_any_element()
    }

    /// Nút "Xem thêm" dưới danh sách File / Link (Lotus) → tải thêm LIST_PAGE mục.
    fn more_button(&self, id: &'static str, link: bool, cx: &mut Context<Self>) -> AnyElement {
        let label = if self.shared_more_loading { "Đang tải…" } else { "Xem thêm" };
        div()
            .id(id)
            .py(px(6.))
            .rounded(px(4.))
            .bg(rgb(theme::BG_INPUT))
            .text_center()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme::TEXT))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
            .child(SharedString::from(label))
            .on_click(cx.listener(move |this, _, _, cx| this.load_more_shared(link, cx)))
            .into_any_element()
    }

    /// Lotus: không đếm tổng — [Xem thêm] (tải thêm 30 ô, hoặc mở lại các ô đã tải sau khi thu gọn) +
    /// [Thu gọn] khi đang hiện quá 9 ô.
    fn render_lotus_media_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let hidden_loaded = !self.media_expanded && self.media.len() > MEDIA_PREVIEW;
        let can_more = self.media_has_more || hidden_loaded;
        let can_less = self.media_expanded && self.media.len() > MEDIA_PREVIEW;
        if !can_more && !can_less {
            return div().into_any_element();
        }
        let btn = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(6.))
                .rounded(px(4.))
                .bg(rgb(theme::BG_INPUT))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                .child(label)
        };
        let mut row = div().flex().items_center().gap(px(6.)).pt(px(6.));
        if can_more {
            let label = if self.media_loading { "Đang tải…" } else { "Xem thêm" };
            row = row.child(btn("media-more", label).flex_1().text_center().on_click(cx.listener(|this, _, _, cx| {
                if !this.media_expanded && this.media.len() > MEDIA_PREVIEW {
                    this.media_expanded = true; // đã tải sẵn → chỉ mở ra
                } else {
                    this.media_expanded = true;
                    let id = this.id.clone();
                    this.load_media(id, true, cx);
                }
                cx.notify();
            })));
        }
        if can_less {
            row = row.child(btn("media-less", "Thu gọn").on_click(cx.listener(|this, _, _, cx| {
                this.media_expanded = false;
                cx.notify();
            })));
        }
        row.into_any_element()
    }

    /// Dưới lưới ảnh: "Xem tất cả (N)" / "Tải thêm" / "Thu gọn".
    fn render_media_footer(&self, shown: usize, cx: &mut Context<Self>) -> AnyElement {
        if self.client.is_mtproto() {
            return self.render_lotus_media_footer(cx);
        }
        let total = self.media_total.max(self.media.len());
        if total <= MEDIA_PREVIEW {
            return div().into_any_element();
        }
        let link = |id: &'static str, label: String| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(6.))
                .rounded(px(4.))
                .bg(rgb(theme::BG_INPUT))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                .child(SharedString::from(label))
        };
        let mut row = div().flex().items_center().gap(px(6.)).pt(px(6.));
        if !self.media_expanded {
            row = row.child(
                link("media-all", format!("Xem tất cả ({total})")).flex_1().text_center().on_click(cx.listener(|this, _, _, cx| {
                    this.media_expanded = true;
                    if this.media.len() <= MEDIA_PREVIEW && this.media_total > this.media.len() {
                        let id = this.id.clone();
                        this.load_media(id, true, cx);
                    }
                    cx.notify();
                })),
            );
        } else {
            if self.media.len() < total {
                let label = if self.media_loading {
                    "Đang tải…".to_string()
                } else {
                    format!("Tải thêm ({}/{total})", shown)
                };
                row = row.child(link("media-more", label).flex_1().text_center().on_click(cx.listener(|this, _, _, cx| {
                    let id = this.id.clone();
                    this.load_media(id, true, cx);
                })));
            } else {
                row = row.child(
                    div().flex_1().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(format!("{total} ảnh / video"))),
                );
            }
            row = row.child(link("media-less", "Thu gọn".into()).on_click(cx.listener(|this, _, _, cx| {
                this.media_expanded = false;
                cx.notify();
            })));
        }
        row.into_any_element()
    }

    fn render_files(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = Self::body();
        if self.shared_loaded && self.files.is_empty() {
            body = body.child(empty_note("Chưa có file"));
        }
        // Thanh chọn hiện ở đây khi các mục đang chọn KHÔNG có ảnh/video (có thì thanh nằm ở mục Ảnh / Video).
        if self.selected_files.iter().any(|k| !k.starts_with("m:") && !k.starts_with("l:"))
            && !self.selected_files.iter().any(|k| k.starts_with("m:"))
        {
            body = body.child(self.render_selection_bar(cx));
        }
        let menu_target = self.file_menu.map(|(t, _)| t);
        for (ix, file) in self.files.iter().enumerate() {
            let selected = self.is_selected(Target::File(ix));
            let badge: AnyElement = if selected {
                div()
                    .size(px(28.))
                    .flex_none()
                    .rounded(px(4.))
                    .bg(rgb(theme::BLURPLE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icons::icon("check", 18.0, theme::WHITE))
                    .into_any_element()
            } else {
                file_badge(&file.ext)
            };
            body = body.child(
                attachment_card(badge, &file.name, &file.sub)
                    .relative()
                    .when(file.local.is_some(), |d| d.child(synced_badge(("file-synced", ix))))
                    .when(selected || menu_target == Some(Target::File(ix)), |d| d.border_color(rgb(theme::BLURPLE)))
                    .id(("file", ix))
                    .tooltip(ui::tip(file.name.clone()))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.file_menu = Some((Target::File(ix), e.position));
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.selected_files.is_empty() {
                            this.open_file(ix, cx)
                        } else {
                            this.toggle_select(Target::File(ix), cx)
                        }
                    })),
            );
        }
        if self.client.is_mtproto() && self.files_has_more && !self.files.is_empty() {
            body = body.child(self.more_button("files-more", false, cx));
        }
        body.into_any_element()
    }

    fn render_links(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = Self::body();
        if self.shared_loaded && self.links.is_empty() {
            body = body.child(empty_note("Chưa có link"));
        }
        // Chỉ chọn liên kết → thanh chọn nằm ở đây.
        if !self.selected_files.is_empty() && self.selected_files.iter().all(|k| k.starts_with("l:")) {
            body = body.child(self.render_selection_bar(cx));
        }
        let menu_target = self.file_menu.map(|(t, _)| t);
        for (ix, link) in self.links.iter().enumerate() {
            let selected = self.is_selected(Target::Link(ix));
            let icon = if selected {
                div()
                    .size(px(40.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .bg(rgb(theme::BLURPLE))
                    .child(icons::icon("check", 20.0, theme::WHITE))
                    .into_any_element()
            } else if link.thumb.is_empty() {
                div()
                    .size(px(40.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_RAIL))
                    .child(icons::icon("link", 18.0, theme::TEXT_MUTED))
                    .into_any_element()
            } else {
                images::cover(&link.thumb, 40.0, 40.0, 6.0, cx)
            };
            body = body.child(
                attachment_card(icon, &link.primary, &link.secondary)
                    .when(selected || menu_target == Some(Target::Link(ix)), |d| d.border_color(rgb(theme::BLURPLE)))
                    .id(("link", ix))
                    .tooltip(ui::tip(link.url.clone()))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.file_menu = Some((Target::Link(ix), e.position));
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.selected_files.is_empty() {
                            this.open_link(ix, cx)
                        } else {
                            this.toggle_select(Target::Link(ix), cx)
                        }
                    })),
            );
        }
        if self.client.is_mtproto() && self.links_has_more && !self.links.is_empty() {
            body = body.child(self.more_button("links-more", true, cx));
        }
        body.into_any_element()
    }

    /// Danh sách dòng [avatar][tên] (nhóm chung / thành viên). `on_pick(id, name, avatar)` → sự kiện phát đi.
    fn render_rows(
        &self,
        kind: &'static str,
        rows: &Option<Vec<RowItem>>,
        avatar_size: f32,
        // (id, tên, avatar, id của panel — vd nhóm đang xem) → sự kiện khi bấm một dòng.
        on_pick: fn(String, String, String, String) -> AppEvent,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut body = Self::body();
        match rows {
            None => {}
            Some(rows) if rows.is_empty() => body = body.child(div().child("—")),
            Some(rows) => {
                for (ix, row) in rows.iter().enumerate() {
                    let (id, name, avatar) = (row.id.clone(), row.name.clone(), row.avatar.clone());
                    let panel_id = self.id.clone();
                    body = body.child(
                        div()
                            .id((kind, ix))
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(8.))
                            .py(px(2.))
                            .cursor_pointer()
                            .child(images::avatar(&row.avatar, &row.name, avatar_size, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::MEDIUM)
                                    // Thành viên nhóm: cùng màu tên với tin của họ trong khung chat.
                                    .text_color(if kind == "group-member" { theme::name_color_in(&self.id, &row.id) } else { rgb(theme::TEXT) })
                                    .child(SharedString::from(row.name.clone())),
                            )
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if !id.is_empty() {
                                    cx.emit(on_pick(id.clone(), name.clone(), avatar.clone(), panel_id.clone()));
                                }
                            })),
                    );
                }
            }
        }
        body.into_any_element()
    }
}

impl Render for ConversationInfoPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.mode;

        let content = div()
            .id("info-panel-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .pb(px(16.))
            // Ảnh bìa (Bing, mỗi người/nhóm một ảnh) — nhóm: thêm hàng avatar thành viên + số thành viên.
            .child({
                let panel_w = f32::from(self.scroll.bounds().size.width);
                let panel_w = if panel_w > 0.0 { panel_w } else { 300.0 };
                let banner = super::banner::banner(&self.id, panel_w, BANNER_H, cx);
                match (&self.members, mode) {
                    (Some(members), Mode::Group) if !members.is_empty() => {
                        // Ưu tiên người có ảnh đại diện thật (không phải ảnh mặc định của Zalo).
                        let mut list: Vec<(String, String)> =
                            members.iter().map(|m| (m.avatar.clone(), m.name.clone())).collect();
                        list.sort_by_key(|(a, _)| a.is_empty() || a.ends_with("/default"));
                        let stack = super::banner::member_stack(&list, members.len(), 5, 24.0, cx);
                        banner.child(div().absolute().right(px(10.)).bottom(px(8.)).child(stack))
                    }
                    _ => banner,
                }
            })
            // Avatar đè nửa lên banner, viền 5px cùng màu nền sidebar.
            .child(
                div().flex().flex_none().ml(px(16.)).mt(px(-36.)).child(
                    div()
                        .size(px(72.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(rgb(theme::BG_SIDEBAR))
                        .id("panel-avatar")
                        // Bấm avatar → xem phóng to trong lightbox.
                        .when(!self.avatar_url.is_empty(), |d| {
                            let url = self.avatar_url.clone();
                            d.cursor_pointer().tooltip(ui::tip("Xem ảnh đại diện")).on_click(cx.listener(
                                move |_, _, _, cx| {
                                    cx.emit(AppEvent::ViewImages {
                                        full: vec![url.clone()],
                                        thumb: vec![url.clone()],
                                        index: 0,
                                    })
                                },
                            ))
                        })
                        .child(images::avatar_any(
                            &[&self.avatar_url, &self.avatar_fallback],
                            &self.avatar_seed,
                            62.0,
                            cx,
                        )),
                ),
            )
            // Hàng tên: [tên] [nhãn OA] [nhãn Người lạ]
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .px(px(16.))
                    .pt(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(22.))
                            .font_weight(FontWeight::BOLD)
                            // Chat 1-1: tên cùng màu với tên người đó trong khung chat (theme::name_color).
                            .text_color(if mode == Mode::User { theme::name_color_in(&self.id, &self.id) } else { rgb(theme::TEXT_BRIGHT) })
                            .child(SharedString::from(self.name.clone())),
                    )
                    .when(self.is_oa, |row| {
                        row.child(ui::oa_badge().id("info-oa-badge").tooltip(ui::tip("Official Account (Zalo OA)")))
                    })
                    .when(self.is_stranger, |row| {
                        row.child(
                            ui::stranger_badge()
                                .id("info-stranger-badge")
                                .tooltip(ui::tip("Người này chưa kết bạn với bạn")),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .px(px(16.))
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(self.meta.clone()),
            );

        // Ghi chú riêng (đặt từ menu chuột phải sidebar) — chỉ hiển thị cho bạn.
        let note = if mode == Mode::None { String::new() } else { conversation_list::conv_note(self.client.kind(), &self.id) };
        let content = content.when(!note.is_empty(), |c| {
            c.child(
                Self::section("Ghi chú").child(
                    div().text_size(px(13.)).text_color(rgb(theme::TEXT)).child(SharedString::from(note)),
                ),
            )
        });

        let content = match mode {
            Mode::None => content,
            // DM: hiện media/file/link/nhóm-chung; ẩn thành viên.
            Mode::User => content
                .child(
                    div().flex().flex_col().flex_none().px(px(16.)).py(px(10.)).child(
                        ui::primary_button("view-profile", "Xem hồ sơ đầy đủ").on_click(cx.listener(|this, _, _, cx| {
                            if !this.id.is_empty() {
                                cx.emit(AppEvent::OpenProfile {
                                    uid: this.id.clone(),
                                    name: this.name.clone(),
                                    avatar: this.avatar_url.clone(),
                                    source: FriendSource::Chat,
                                });
                            }
                        })),
                    ),
                )
                .child(Self::section("Ảnh / Video").child(self.render_media(cx)))
                .child(Self::section("File").child(self.render_files(cx)))
                .child(Self::section("Link").child(self.render_links(cx)))
                .when(!self.bank_accounts.is_empty(), |d| {
                    d.child(Self::section("Tài khoản ngân hàng").child(self.render_bank_accounts(cx)))
                })
                .child(Self::section("Nhóm chung").child(self.render_rows(
                    "mutual-group",
                    &self.mutual,
                    28.0,
                    |gid, name, _, _| AppEvent::OpenGroup { gid, name },
                    cx,
                ))),
            // Nhóm: media/file/link giống DM, rồi tới danh sách thành viên.
            Mode::Group => content
                .child(div().h(px(10.)).flex_none())
                .child(Self::section("Ảnh / Video").child(self.render_media(cx)))
                .child(Self::section("File").child(self.render_files(cx)))
                .child(Self::section("Link").child(self.render_links(cx)))
                .when(!self.bank_accounts.is_empty(), |d| {
                    d.child(Self::section("Tài khoản ngân hàng").child(self.render_bank_accounts(cx)))
                })
                .child(
                    Self::section("Thành viên")
                        .when(self.client.is_mtproto(), |d| d.child(self.render_invite_link(cx)))
                        .child(self.render_rows(
                            "group-member",
                            &self.members,
                            32.0,
                            |uid, name, avatar, gid| AppEvent::OpenProfile { uid, name, avatar, source: FriendSource::Group(gid) },
                            cx,
                        )),
                ),
        };

        div()
            .size_full()
            .bg(rgb(theme::BG_SIDEBAR))
            .child(content)
            .children(self.render_file_menu(cx))
    }
}
