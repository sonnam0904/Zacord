// SPDX-License-Identifier: GPL-3.0-or-later
//
// "Ai đã đọc": danh sách người đã đọc một tin (mở từ dòng "Đã đọc" dưới tin hoặc menu chuột phải).

use gpui::{Context, EventEmitter, FocusHandle, Focusable, App, FontWeight, SharedString, Window, div, prelude::*, px, rgb};

use crate::bridge::{Message, Reader, ThreadType, ZcaClient};
use crate::theme;
use crate::ui::{self, AppEvent, images};

pub struct ReadersDialog {
    focus_handle: FocusHandle,
    readers: Vec<Reader>,
    /// "Đang tải…" / lỗi / lời giải thích của máy chủ.
    status: Option<SharedString>,
}

impl EventEmitter<AppEvent> for ReadersDialog {}
impl Focusable for ReadersDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// "14:05 28/12/2026" ("" = không rõ).
fn read_time(at: i64) -> String {
    use super::message_view::{day_key, time_text};
    if at > 0 { format!("{} {}", time_text(at), day_key(at)) } else { String::new() }
}

impl ReadersDialog {
    pub fn new(client: ZcaClient, thread_id: String, ty: ThreadType, msg: Message, cx: &mut Context<Self>) -> Self {
        ui::api(cx, move || client.readers(&thread_id, ty, &msg), |this: &mut Self, result, cx| {
            match result {
                Ok((readers, note)) => {
                    this.status = match (note.is_empty(), readers.is_empty()) {
                        (false, _) => Some(note.into()),
                        (true, true) => Some("Chưa ai đọc tin này.".into()),
                        (true, false) => None,
                    };
                    this.readers = readers;
                }
                Err(e) => this.status = Some(format!("Không lấy được danh sách: {}", e.message).into()),
            }
            cx.notify();
        });
        ReadersDialog { focus_handle: cx.focus_handle(), readers: Vec::new(), status: Some("Đang tải…".into()) }
    }
}

impl Render for ReadersDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = if self.readers.is_empty() { "Ai đã đọc".to_string() } else { format!("Đã đọc ({})", self.readers.len()) };
        let mut list = div().id("readers-list").flex().flex_col().gap(px(2.)).max_h(px(420.)).overflow_y_scroll();
        for r in &self.readers {
            let name = if r.name.is_empty() { r.id.clone() } else { r.name.clone() };
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(6.))
                    .py(px(5.))
                    .child(images::avatar(&r.avatar, &name, 32.0, cx))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(14.)).text_color(rgb(theme::TEXT_BRIGHT)).child(SharedString::from(name)))
                    .child(div().flex_none().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(read_time(r.at)))),
            );
        }
        ui::dialog_card(380.).bg(rgb(theme::BG_SIDEBAR)).track_focus(&self.focus_handle).child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .p(px(20.))
                .child(div().text_size(px(17.)).font_weight(FontWeight::BOLD).text_color(rgb(theme::TEXT_BRIGHT)).child(SharedString::from(title)))
                .when(!self.readers.is_empty(), |d| d.child(list))
                .when_some(self.status.clone(), |d, s| d.child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(s)))
                .child(div().flex().justify_end().child(
                    ui::primary_button("readers-close", "Đóng").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                )),
        )
    }
}
