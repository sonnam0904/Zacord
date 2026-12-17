// SPDX-License-Identifier: GPL-3.0-or-later
//
// ContactsDialog — màn danh bạ: liệt kê bạn bè (từ GET /contacts), chọn một người để bắt đầu
// nhắn tin. Nút "＋ Thêm bạn" mở AddFriendDialog (tìm theo SĐT).

use std::ops::Range;

use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString,
    UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list,
};

use crate::bridge::{Contact, ZcaClient};
use crate::theme;
use crate::ui::add_friend::AddFriendDialog;
use crate::ui::{self, AppEvent, icons, images};

pub struct ContactsDialog {
    client: ZcaClient,
    focus_handle: FocusHandle,
    contacts: Vec<Contact>,
    loaded: bool, // đã có kết quả /contacts (để phân biệt "đang tải" với "chưa có bạn bè")
    scroll: UniformListScrollHandle,
}

impl EventEmitter<AppEvent> for ContactsDialog {}

impl Focusable for ContactsDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ContactsDialog {
    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        let mut this = ContactsDialog {
            client,
            focus_handle: cx.focus_handle(),
            contacts: Vec::new(),
            loaded: false,
            scroll: UniformListScrollHandle::new(),
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(
            cx,
            move || client.contacts(),
            |this, result, cx| {
                // Lỗi → giữ danh sách trống (bản Qt cũng bỏ qua lỗi).
                if let Ok(contacts) = result {
                    this.contacts = contacts;
                    this.loaded = true;
                    cx.notify();
                }
            },
        );
    }

    fn title_of(contact: &Contact) -> String {
        if contact.display_name.is_empty() { contact.user_id.clone() } else { contact.display_name.clone() }
    }

    /// Người dùng chọn một liên hệ để mở DM.
    fn activate(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(contact) = self.contacts.get(ix) else {
            return;
        };
        if contact.user_id.is_empty() {
            return;
        }
        cx.emit(AppEvent::OpenDm { uid: contact.user_id.clone(), name: Self::title_of(contact) });
        cx.emit(AppEvent::CloseModal);
    }

    fn open_add_friend(&mut self, cx: &mut Context<Self>) {
        // AddFriendDialog phát OpenDm thẳng lên MainWindow (đóng mọi modal rồi mở chat).
        let client = self.client.clone();
        let dialog = cx.new(|cx| AddFriendDialog::new(client, cx));
        ui::open_modal(dialog, cx);
    }

    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(contact) = self.contacts.get(ix) else {
            return div().into_any_element();
        };
        let title = Self::title_of(contact);
        div()
            .id(("contact", ix))
            .h(px(52.))
            .w_full()
            .py(px(1.))
            .child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(images::avatar(&contact.avatar, &title, 36.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(15.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT))
                            .child(SharedString::from(title)),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.activate(ix, cx)))
            .into_any_element()
    }
}

impl Render for ContactsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.loaded && self.contacts.is_empty();

        ui::dialog_card(420.)
            .track_focus(&self.focus_handle)
            .h(px(560.))
            .bg(rgb(theme::BG_SIDEBAR))
            // Header: tiêu đề + nút "＋ Thêm bạn" (+ nút đóng thay cho thanh tiêu đề cửa sổ).
            .child(
                div()
                    .h(px(48.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .pl(px(16.))
                    .pr(px(10.))
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child("Danh bạ bạn bè"),
                    )
                    .child(
                        ui::primary_button("add-friend", "＋ Thêm bạn")
                            .on_click(cx.listener(|this, _, _, cx| this.open_add_friend(cx))),
                    )
                    .child(
                        div()
                            .id("contacts-close")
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
            .map(|card| {
                if empty {
                    card.child(
                        div()
                            .flex_1()
                            .px(px(16.))
                            .py(px(10.))
                            .text_color(rgb(theme::TEXT_FAINT))
                            .child("Chưa có bạn bè được lưu."),
                    )
                } else {
                    card.child(
                        div().flex_1().min_h_0().px(px(8.)).py(px(2.)).flex().flex_col().child(
                            uniform_list(
                                "contacts",
                                self.contacts.len(),
                                cx.processor(|this, range: Range<usize>, _window, cx| {
                                    range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()
                                }),
                            )
                            .track_scroll(&self.scroll)
                            .flex_1(),
                        ),
                    )
                }
            })
    }
}
