// SPDX-License-Identifier: GPL-3.0-or-later
//
// UserProfileDialog — hồ sơ người dùng đầy đủ (style Discord): modal 2 cột — trái là banner +
// avatar + tên/username + nút kết bạn/nhắn tin + ngày tham gia; phải là tab Hoạt động / Nhóm chung
// / QR Code.

use chrono::{Local, TimeZone};
use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window, div,
    prelude::*, px, relative, rgb,
};
use serde_json::Value;

use crate::bridge::{FriendSource, UserInfo, ZcaClient, jarr, jbool, jnum, jstr};
use crate::theme;
use crate::ui::{self, AppEvent, icons, images};


/// Trạng thái kết bạn → quyết định nút hành động.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FriendState {
    Unknown,   // chưa có kết quả friend-request status (nút chưa làm gì)
    NotFriend, // → "Thêm bạn"
    Requested, // đã gửi lời mời → "Huỷ lời mời"
    Incoming,  // người này đã gửi lời mời cho mình → "Đồng ý kết bạn"
    Friend,    // đã là bạn → "Huỷ kết bạn" (có xác nhận)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Activity,
    Mutual,
    Qr,
}

/// Nội dung khung QR.
enum QrState {
    Loading,               // "Đang tải mã QR…"
    Image(String),         // URL ảnh QR (JPG nền trắng sẵn)
    Link(String),          // Lotus: link hồ sơ → tự vẽ QR
    Message(&'static str), // không có / lỗi
}

struct MutualGroup {
    gid: String,
    name: String, // tên hiển thị (fallback id)
    avatar: String,
}

pub struct UserProfileDialog {
    client: ZcaClient,
    focus_handle: FocusHandle,
    user_id: String,
    name: String,
    avatar_url: String,
    avatar_fallback: String, // avatar nơi bấm đã biết — vẽ tạm tới khi `avatar_url` tải xong (không nháy)
    avatar_large: String, // bản lớn (tải riêng) để xem phóng to
    meta: SharedString, // SĐT hoặc "Zalo"
    join: SharedString, // ngày gia nhập
    state: FriendState,
    action_text: SharedString, // Thêm bạn / Huỷ lời mời
    action_error: Option<SharedString>, // lỗi của nút kết bạn (hiện dưới hàng nút)
    source: FriendSource, // nguồn lời mời kết bạn (nơi mở hồ sơ)
    tab: Tab,
    mutual: Option<Vec<MutualGroup>>, // None = chưa tải xong
    qr: QrState,
    qr_loaded: bool,
}

impl EventEmitter<AppEvent> for UserProfileDialog {}

impl Focusable for UserProfileDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl UserProfileDialog {
    pub fn new(client: ZcaClient, user_id: String, cx: &mut Context<Self>) -> Self {
        let mut this = UserProfileDialog {
            client,
            focus_handle: cx.focus_handle(),
            user_id,
            name: String::new(),
            avatar_url: String::new(),
            avatar_fallback: String::new(),
            avatar_large: String::new(),
            meta: SharedString::default(),
            join: "—".into(),
            state: FriendState::Unknown,
            action_text: "Thêm bạn".into(),
            action_error: None,
            source: FriendSource::Chat,
            tab: Tab::Activity,
            mutual: None,
            qr: QrState::Loading,
            qr_loaded: false,
        };

        // Đã mở hồ sơ / sidebar của người này trong phiên → điền ngay, không chờ API.
        if let Some(info) = ui::cached_user_info(&this.user_id, cx) {
            this.apply_info(&info);
        }
        let client = this.client.clone();
        let uid = this.user_id.clone();
        ui::api(
            cx,
            move || client.user_info(&uid).map(|info| (uid, info)),
            |this, result, cx| {
                if let Ok((uid, info)) = result {
                    ui::remember_user_info(&uid, &info, cx);
                    this.apply_info(&info);
                    cx.notify();
                }
            },
        );
        // Avatar bản lớn để bấm xem phóng to (hồ sơ mặc định chỉ có bản 120px).
        let client = this.client.clone();
        let uid = this.user_id.clone();
        ui::api(cx, move || client.user_avatar_large(&uid), |this, result, _| {
            if let Ok(url) = result {
                this.avatar_large = url;
            }
        });
        this.refresh_status(cx);
        this.load_mutual_groups(cx);
        this
    }

    /// Bấm avatar → xem ảnh đại diện phóng to trong lightbox (như xem ảnh trong chat).
    fn view_avatar(&mut self, cx: &mut Context<Self>) {
        if self.avatar_url.is_empty() {
            return;
        }
        let full = if self.avatar_large.is_empty() { self.avatar_url.clone() } else { self.avatar_large.clone() };
        cx.emit(AppEvent::ViewImages { full: vec![full], thumb: vec![self.avatar_url.clone()], index: 0 });
    }

    /// Tên/avatar nơi bấm đã biết (dòng tin, thành viên nhóm…). Avatar luôn giữ làm ảnh tạm; tên chỉ
    /// điền khi chưa có (cache /user-info đã điền thì giữ).
    pub fn with_hint(mut self, name: String, avatar: String, cx: &mut Context<Self>) -> Self {
        if self.name.is_empty() && !name.is_empty() {
            self.name = name;
        }
        if self.avatar_url.is_empty() {
            self.avatar_url = avatar.clone();
        }
        self.avatar_fallback = avatar;
        cx.notify();
        self
    }

    /// Điền sẵn tên/avatar đã biết (vd từ kết quả tìm theo SĐT) trong lúc chờ /user-info.
    pub fn with_preset(mut self, preset: UserInfo) -> Self {
        if !preset.user_id.is_empty() || !preset.display_name.is_empty() {
            self.apply_info(&preset);
            self.avatar_fallback = preset.avatar_url;
        }
        self
    }

    fn apply_info(&mut self, u: &UserInfo) {
        self.name = if u.display_name.is_empty() { self.user_id.clone() } else { u.display_name.clone() };
        self.meta = if u.phone.is_empty() { self.client.kind().service_name().into() } else { u.phone.clone().into() };
        if !u.avatar_url.is_empty() {
            self.avatar_url = u.avatar_url.clone();
        }
        // Ngày tham gia (nếu raw có createdTs).
        let ts = jnum(&u.raw, "createdTs");
        if ts > 0 {
            let ms = if ts > 1_000_000_000_000 { ts } else { ts * 1000 };
            if let Some(dt) = Local.timestamp_millis_opt(ms).single() {
                self.join = dt.format("%d thg %m, %Y").to_string().into();
            }
        }
    }

    /// Nơi mở hồ sơ → nguồn lời mời (Zalo PC gửi đúng nguồn; người nhận có thể chỉ nhận từ vài nguồn).
    pub fn with_source(mut self, source: FriendSource) -> Self {
        self.source = source;
        self
    }

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let uid = self.user_id.clone();
        ui::api(
            cx,
            move || {
                // Hồ sơ của chính mình (Zalo: id dài hoặc ngắn; Lotus: có cả trong danh bạ) → không có nút kết bạn.
                let is_me = client.me().is_ok_and(|v| jarr(&v, "ids").iter().any(|id| id.as_str() == Some(uid.as_str())));
                if is_me { Ok(None) } else { client.friend_request_status(&uid).map(Some) }
            },
            |this, result, cx| {
                match result {
                    Ok(None) => this.set_action(FriendState::Unknown),
                    Ok(Some(o)) => {
                        let d = match o.get("data") {
                            Some(data) if data.is_object() => data,
                            _ => &o,
                        };
                        // Zalo trả snake_case: is_friend / is_requesting (MÌNH đã gửi lời mời) /
                        // is_requested (HỌ đã gửi lời mời cho mình). Giữ cả tên camelCase phòng khi đổi.
                        let flag = |a: &str, b: &str| jnum(d, a) == 1 || jbool(d, a) || jnum(d, b) == 1 || jbool(d, b);
                        let is_friend = flag("is_friend", "isFriend") || jnum(d, "isFr") == 1;
                        let requesting = flag("is_requesting", "isRequesting");
                        let incoming = flag("is_requested", "isRequested");
                        if is_friend {
                            this.set_action(FriendState::Friend);
                        } else if requesting {
                            this.set_action(FriendState::Requested);
                        } else if incoming {
                            this.set_action(FriendState::Incoming);
                        } else {
                            this.set_action(FriendState::NotFriend);
                        }
                    }
                    Err(_) => this.set_action(FriendState::NotFriend),
                }
                cx.notify();
            },
        );
    }

    fn set_action(&mut self, state: FriendState) {
        self.state = state;
        self.action_text = match state {
            FriendState::Requested => "Huỷ lời mời".into(),
            FriendState::Incoming => "Đồng ý kết bạn".into(),
            FriendState::Friend => "Huỷ kết bạn".into(),
            _ => "Thêm bạn".into(),
        };
    }

    /// Nút hành động: Thêm bạn ↔ Huỷ lời mời.
    fn on_action(&mut self, cx: &mut Context<Self>) {
        self.action_error = None;
        let client = self.client.clone();
        let uid = self.user_id.clone();
        match self.state {
            FriendState::NotFriend => ui::api(
                cx,
                {
                    let source = self.source.clone();
                    move || client.send_friend_request(&uid, "Kết bạn nhé", &source)
                },
                |this, result, cx| {
                    this.note_result(&result, "Gửi lời mời kết bạn", cx);
                    if result.is_ok() {
                        this.set_action(FriendState::Requested);
                        cx.notify();
                    }
                },
            ),
            FriendState::Requested => ui::api(
                cx,
                move || client.undo_friend_request(&uid),
                |this, result, cx| {
                    this.note_result(&result, "Huỷ lời mời", cx);
                    if result.is_ok() {
                        this.set_action(FriendState::NotFriend);
                        cx.notify();
                    }
                },
            ),
            FriendState::Incoming => {
                let (name, avatar) = (self.name.to_string(), self.avatar_url.to_string());
                ui::api(
                    cx,
                    move || client.answer_friend_request(&uid, true, &name, &avatar),
                    |this, result, cx| {
                    this.note_result(&result, "Đồng ý kết bạn", cx);
                        if result.is_ok() {
                            this.set_action(FriendState::Friend);
                            cx.emit(AppEvent::FriendshipChanged { uid: this.user_id.clone(), is_friend: true });
                            cx.notify();
                        }
                    },
                )
            }
            FriendState::Friend => {
                let name = self.name.to_string();
                let dialog = cx.new(|cx| {
                    super::message_dialogs::ConfirmDialog::new(
                        format!("Huỷ kết bạn với '{name}'"),
                        format!("Bạn có chắc muốn xoá {name} khỏi danh sách bạn bè không?"),
                        "Huỷ kết bạn",
                        true,
                        cx,
                    )
                });
                cx.subscribe(&dialog, move |this, _, _: &super::message_dialogs::Confirmed, cx| {
                    let (client, uid) = (this.client.clone(), this.user_id.clone());
                    ui::api(
                        cx,
                        move || client.remove_friend(&uid),
                        |this, result, cx| {
                    this.note_result(&result, "Huỷ kết bạn", cx);
                            if result.is_ok() {
                                this.set_action(FriendState::NotFriend);
                                cx.emit(AppEvent::FriendshipChanged { uid: this.user_id.clone(), is_friend: false });
                                cx.notify();
                            }
                        },
                    );
                })
                .detach();
                ui::open_modal(dialog, cx);
            }
            FriendState::Unknown => {}
        }
    }

    /// Lỗi của nút kết bạn → hiện dưới hàng nút (trước đây lỗi bị bỏ qua, bấm như "không hoạt động").
    fn note_result(&mut self, result: &crate::bridge::ApiResult<serde_json::Value>, what: &str, cx: &mut Context<Self>) {
        if let Err(e) = result {
            // 251: người nhận chặn lời mời từ nguồn này (cài đặt quyền riêng tư của họ) — không phải lỗi app.
            let reason = if e.message.contains("(251)") {
                format!(
                    "người này không nhận lời mời kết bạn {} (do cài đặt quyền riêng tư của họ).",
                    match self.source {
                        FriendSource::Group(_) => "qua nhóm chung",
                        FriendSource::ECard(_) => "qua danh thiếp",
                        FriendSource::FindFriendForm | FriendSource::GlobalPhone => "qua tìm số điện thoại",
                        FriendSource::ZaloMePhone | FriendSource::ZaloMeUsername => "qua link zalo.me",
                        FriendSource::Chat => "từ người lạ qua trò chuyện",
                    }
                )
            } else {
                e.message.clone()
            };
            self.action_error = Some(format!("{what} không thành công: {reason}").into());
            cx.notify();
        }
    }

    fn load_mutual_groups(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let uid = self.user_id.clone();
        ui::api(
            cx,
            move || client.mutual_groups(&uid),
            |this, result, cx| {
                let Ok(o) = result else {
                    return;
                };
                this.mutual = Some(
                    jarr(&o, "groups")
                        .iter()
                        .map(|g: &Value| {
                            let gid = jstr(g, "groupId");
                            let name = jstr(g, "name");
                            MutualGroup {
                                name: if name.is_empty() { gid.clone() } else { name },
                                gid,
                                avatar: jstr(g, "avatar"),
                            }
                        })
                        .collect(),
                );
                cx.notify();
            },
        );
    }

    fn load_qr(&mut self, cx: &mut Context<Self>) {
        if self.qr_loaded {
            return;
        }
        self.qr_loaded = true;
        self.qr = QrState::Loading;
        let client = self.client.clone();
        let uid = self.user_id.clone();
        ui::api(
            cx,
            move || client.user_qr(&uid),
            |this, result, cx| {
                match result {
                    Ok(url) if url.is_empty() => {
                        this.qr = QrState::Message(if this.client.is_lotus() {
                            "Người này chưa đặt tên người dùng Lotus nên chưa có mã QR"
                        } else if this.client.kind() == crate::bridge::AccountKind::Telegram {
                            "Người này chưa đặt tên người dùng Telegram (@username) nên chưa có mã QR"
                        } else {
                            "Không có mã QR"
                        })
                    }
                    Ok(url) => match url.strip_prefix("link:") {
                        Some(link) => this.qr = QrState::Link(link.to_string()),
                        None => this.qr = QrState::Image(url),
                    },
                    Err(_) => {
                        this.qr_loaded = false; // cho phép thử lại
                        this.qr = QrState::Message("Không tải được mã QR");
                    }
                }
                cx.notify();
            },
        );
    }

    fn select_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Qr {
            self.load_qr(cx);
        }
        cx.notify();
    }

    fn open_group(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(group) = self.mutual.as_ref().and_then(|groups| groups.get(ix)) else {
            return;
        };
        if group.gid.is_empty() {
            return;
        }
        cx.emit(AppEvent::OpenGroup { gid: group.gid.clone(), name: group.name.clone() });
        cx.emit(AppEvent::CloseModal);
    }

    fn meta_label(text: impl Into<SharedString>) -> gpui::Div {
        div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(text.into())
    }

    // ===== Cột trái: banner + avatar + info + nút =====
    fn render_left(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w(px(340.))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_PANEL))
            // Ảnh bìa (Bing) — cùng ảnh với sidebar phải của chat 1-1 với người này (chọn theo id).
            .child(super::banner::banner(&self.user_id, 340.0, 105.0, cx))
            // Avatar đè nửa lên banner, viền 6px cùng màu nền.
            .child(
                div().flex().flex_none().ml(px(20.)).mt(px(-46.)).child(
                    div()
                        .size(px(92.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(rgb(theme::BG_PANEL))
                        .id("profile-avatar")
                        .when(!self.avatar_url.is_empty(), |d| {
                            d.cursor_pointer()
                                .tooltip(ui::tip("Xem ảnh đại diện"))
                                .on_click(cx.listener(|this, _, _, cx| this.view_avatar(cx)))
                        })
                        .child(images::avatar_any(&[&self.avatar_url, &self.avatar_fallback], &self.name, 80.0, cx)),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .pt(px(10.))
                    .px(px(20.))
                    .pb(px(20.))
                    .child(
                        div()
                            .text_size(px(22.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .line_clamp(2)
                            .child(SharedString::from(self.name.clone())),
                    )
                    .child(Self::meta_label(self.meta.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .gap(px(8.))
                            .mt(px(6.))
                            .child(
                                ui::primary_button("profile-message", "Nhắn tin")
                                    .flex_1()
                                    .py(px(10.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.emit(AppEvent::OpenDm { uid: this.user_id.clone(), name: this.name.clone() });
                                        cx.emit(AppEvent::CloseModal);
                                    })),
                            )
                            .when(self.state != FriendState::Unknown, |row| {
                                let (bg, hover) = match self.state {
                                    FriendState::Friend => (theme::GREY_BTN, theme::RED),
                                    FriendState::Incoming => (theme::GREEN, theme::GREEN),
                                    _ => (theme::GREY_BTN, theme::GREY_BTN_HOVER),
                                };
                                row.child(
                                    div()
                                        .id("profile-action")
                                        .flex_1()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .px(px(14.))
                                        .py(px(10.))
                                        .rounded(px(8.))
                                        .bg(rgb(bg))
                                        .text_color(rgb(theme::WHITE))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(hover)))
                                        .child(self.action_text.clone())
                                        .on_click(cx.listener(|this, _, _, cx| this.on_action(cx))),
                                )
                            }),
                    )
                    .when_some(self.action_error.clone(), |d, err| {
                        d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(err))
                    })
                    // Thẻ "Gia nhập từ" + Ghi chú (nền tối như Discord).
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_none()
                            .gap(px(4.))
                            .mt(px(8.))
                            .p(px(12.))
                            .rounded(px(8.))
                            .bg(rgb(theme::BG_MENU))
                            .child(ui::caption(format!("Gia nhập {}", self.client.kind().service_name())))
                            .child(Self::meta_label(self.join.clone()))
                            .child(ui::caption("Ghi chú").mt(px(6.)))
                            .child(Self::meta_label("Nhấp để thêm ghi chú")),
                    ),
            )
            .into_any_element()
    }

    fn render_tab(&self, id: &'static str, label: SharedString, tab: Tab, cx: &mut Context<Self>) -> AnyElement {
        let checked = self.tab == tab;
        div()
            .id(id)
            .flex_none()
            .px(px(2.))
            .py(px(10.))
            .text_size(px(14.))
            .font_weight(FontWeight::SEMIBOLD)
            .border_b_2()
            .cursor_pointer()
            .map(|d| {
                if checked {
                    d.text_color(rgb(theme::WHITE)).border_color(rgb(theme::BLURPLE))
                } else {
                    d.text_color(rgb(theme::TEXT_MUTED))
                        .border_color(gpui::transparent_black())
                        .hover(|s| s.text_color(rgb(theme::TEXT)))
                }
            })
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| this.select_tab(tab, cx)))
            .into_any_element()
    }

    fn render_activity(&self) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(30.))
            .px(px(20.))
            .pb(px(20.))
            .child(div().flex_grow())
            .child(Self::meta_label("Không có hoạt động nào để chia sẻ ở đây").text_center())
            .child(div().flex_grow())
            .child(div().flex_grow())
            .into_any_element()
    }

    fn render_mutual(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div()
            .id("profile-mutual")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(2.))
            .px(px(8.))
            .py(px(10.));
        match &self.mutual {
            None => {}
            Some(groups) if groups.is_empty() => {
                list = list.child(Self::meta_label("Không có nhóm chung").p(px(8.)));
            }
            Some(groups) => {
                for (ix, group) in groups.iter().enumerate() {
                    list = list.child(
                        div()
                            .id(("mutual", ix))
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(10.))
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                            .child(images::avatar(&group.avatar, &group.name, 34.0, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT))
                                    .child(SharedString::from(group.name.clone())),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.open_group(ix, cx))),
                    );
                }
            }
        }
        list.into_any_element()
    }

    // Trang QR Code: ảnh QR danh thiếp (bấm QR trên Zalo để kết bạn/mở hồ sơ).
    fn render_qr(&self, cx: &mut Context<Self>) -> AnyElement {
        let frame = div()
            .size(px(240.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(12.))
            .bg(rgb(theme::WHITE))
            .text_size(px(13.))
            .text_color(rgb(theme::BG_CHAT))
            .map(|frame| match &self.qr {
                QrState::Loading => frame.child("Đang tải mã QR…"),
                QrState::Message(text) => frame.child(*text),
                QrState::Image(url) => frame.child(images::contain(url, 220.0, 220.0, cx)),
                QrState::Link(link) => frame.child(super::qr_view::qr(link, 216.0)),
            });
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(24.))
            .px(px(20.))
            .pb(px(20.))
            .child(div().flex_grow())
            .child(frame)
            .child(
                Self::meta_label(format!("Quét mã QR này bằng {} để kết bạn", self.client.kind().service_name()))
                    .text_center()
                    .mt(px(12.)),
            )
            .children(match &self.qr {
                QrState::Link(link) => Some(Self::meta_label(link.clone()).text_center().mt(px(4.))),
                _ => None,
            })
            .child(div().flex_grow())
            .child(div().flex_grow())
            .into_any_element()
    }

    // ===== Cột phải: tabs + nội dung =====
    fn render_right(&self, cx: &mut Context<Self>) -> AnyElement {
        let mutual_label: SharedString = match &self.mutual {
            Some(groups) => format!("{} Nhóm chung", groups.len()).into(),
            None => "Nhóm chung".into(),
        };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_SIDEBAR))
            .child(
                div()
                    .min_h(px(42.))
                    .flex()
                    .flex_none()
                    .items_end()
                    .gap(px(18.))
                    .pl(px(16.))
                    .pr(px(8.))
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .child(self.render_tab("tab-activity", "Hoạt động".into(), Tab::Activity, cx))
                    .child(self.render_tab("tab-mutual", mutual_label, Tab::Mutual, cx))
                    .child(self.render_tab("tab-qr", "QR Code".into(), Tab::Qr, cx))
                    .child(div().flex_1())
                    // Nút đóng: modal GPUI không có thanh tiêu đề cửa sổ như QDialog.
                    .child(
                        div()
                            .id("profile-close")
                            .size(px(28.))
                            .mb(px(7.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon("close", 18.0, theme::TEXT_MUTED))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                    ),
            )
            .child(div().flex_1().min_h_0().child(match self.tab {
                Tab::Activity => self.render_activity(),
                Tab::Mutual => self.render_mutual(cx),
                Tab::Qr => self.render_qr(cx),
            }))
            .into_any_element()
    }
}

impl Render for UserProfileDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .w(px(680.))
            .h(px(460.))
            .max_w(relative(0.96))
            .max_h(relative(0.92))
            .flex()
            .bg(rgb(theme::BG_PANEL))
            .rounded(px(8.))
            .shadow_lg()
            .overflow_hidden()
            .text_color(rgb(theme::TEXT))
            .text_size(px(14.))
            .occlude()
            .child(self.render_left(cx))
            .child(self.render_right(cx))
    }
}
