// SPDX-License-Identifier: GPL-3.0-or-later
//
// AddFriendDialog — thêm bạn: nhập SĐT hoặc link zalo.me → tìm (find-user-by-link) → hiện kết quả (avatar/tên) → mở hồ sơ
// để kết bạn.

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window, div,
    prelude::*, px, rgb,
};
use serde_json::Value;

use crate::bridge::{FriendSource, UserInfo, ZcaClient, jstr};
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::user_profile::UserProfileDialog;
use crate::ui::{self, AppEvent, icons, images};

/// Rút profile từ response find-user (cấu trúc Zalo lồng nhiều tầng — dò defensively).
fn extract_profile(o: &Value) -> Value {
    let d = match o.get("data") {
        Some(data) if data.is_object() => data.clone(),
        Some(_) => Value::Null,
        None => o.clone(),
    };
    // find-user thường trả thẳng profile hoặc trong "uid"/"profile".
    match d.get("profile") {
        Some(profile) if profile.is_object() => profile.clone(),
        Some(_) => Value::Null,
        None => d,
    }
}

/// Chuỗi KHÔNG RỖNG đầu tiên trong các khoá `keys`.
fn pick(o: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

pub struct AddFriendDialog {
    client: ZcaClient,
    phone: Entity<TextInput>,
    status: SharedString,
    result_visible: bool,
    found_id: String,
    found_name: String,
    found_avatar: String,
    found_source: FriendSource,
}

impl EventEmitter<AppEvent> for AddFriendDialog {}

impl Focusable for AddFriendDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        // Trả focus của ô SĐT để gõ được ngay khi dialog mở.
        self.phone.read(cx).focus_handle(cx)
    }
}

impl AddFriendDialog {
    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        let phone = cx.new(|cx| TextInput::new("Nhập số điện thoại hoặc link zalo.me…", cx));
        cx.subscribe(&phone, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Submit) {
                this.search(cx);
            }
        })
        .detach();
        AddFriendDialog {
            client,
            phone,
            status: SharedString::default(),
            result_visible: false,
            found_id: String::new(),
            found_name: String::new(),
            found_avatar: String::new(),
            found_source: FriendSource::FindFriendForm,
        }
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        let phone = self.phone.read(cx).text().trim().to_string();
        if phone.is_empty() {
            return;
        }
        self.status = "Đang tìm…".into();
        self.result_visible = false;
        cx.notify();

        let client = self.client.clone();
        ui::api(
            cx,
            move || client.find_user_by_link(&phone),
            |this, result, cx| {
                match result {
                    Ok(o) => {
                        let p = extract_profile(&o);
                        this.found_id = pick(&p, &["userId", "uid", "globalId"]);
                        this.found_name = pick(&p, &["displayName", "display_name", "zaloName", "zalo_name", "username"]);
                        if this.found_id.is_empty() && this.found_name.is_empty() {
                            this.status = "Không tìm thấy.".into();
                        } else {
                            this.status = SharedString::default();
                            this.found_avatar = pick(&p, &["avatar"]);
                            this.found_source = FriendSource::from_lookup(&jstr(&p, "source"), true);
                            this.result_visible = true;
                        }
                    }
                    Err(err) if err.status == 404 => this.status = "Không tìm thấy.".into(),
                    Err(err) if err.status == 400 => this.status = "Số điện thoại hoặc link zalo.me không hợp lệ.".into(),
                    Err(err) => this.status = format!("❌ {}", err.message).into(),
                }
                cx.notify();
            },
        );
    }

    fn found_title(&self) -> String {
        if self.found_name.is_empty() { self.found_id.clone() } else { self.found_name.clone() }
    }

    fn view_profile(&mut self, cx: &mut Context<Self>) {
        if self.found_id.is_empty() {
            return;
        }
        let preset = UserInfo {
            user_id: self.found_id.clone(),
            display_name: self.found_name.clone(),
            ..Default::default()
        };
        let client = self.client.clone();
        let user_id = self.found_id.clone();
        // Hồ sơ phát OpenDm thẳng lên MainWindow (đóng mọi modal rồi mở chat).
        let source = self.found_source.clone();
        let dialog = cx.new(|cx| UserProfileDialog::new(client, user_id, cx).with_preset(preset).with_source(source));
        ui::open_modal(dialog, cx);
    }
}

impl Render for AddFriendDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self.found_title();

        ui::dialog_card(420.)
            .h(px(320.))
            .bg(rgb(theme::BG_SIDEBAR))
            .p(px(20.))
            .gap(px(12.))
            // Tiêu đề (+ nút đóng thay cho thanh tiêu đề cửa sổ).
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(22.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child("Thêm bạn qua SĐT / link"),
                    )
                    .child(
                        div()
                            .id("add-friend-close")
                            .size(px(28.))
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
            // Ô SĐT + nút Tìm.
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::input_box(&self.phone).flex_1().min_w_0())
                    .child(
                        ui::primary_button("find-user", "Tìm").on_click(cx.listener(|this, _, _, cx| this.search(cx))),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .min_h(px(20.))
                    .text_size(px(14.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(self.status.clone()),
            )
            // Kết quả.
            .when(self.result_visible, |card| {
                card.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(12.))
                        .pt(px(8.))
                        .child(images::avatar(&self.found_avatar, &title, 48.0, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT))
                                .child(SharedString::from(title.clone())),
                        )
                        .child(
                            ui::primary_button("view-profile", "Xem hồ sơ")
                                .on_click(cx.listener(|this, _, _, cx| this.view_profile(cx))),
                        ),
                )
            })
    }
}
