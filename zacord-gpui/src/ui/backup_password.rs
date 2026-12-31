// SPDX-License-Identifier: GPL-3.0-or-later
//
// Hộp thoại mật khẩu của bản sao lưu .7z (Cài đặt → Dữ liệu → Sao lưu / khôi phục).
//   Xuất: đặt mật khẩu (nhập 2 lần) → lịch sử clipboard đi kèm, mã hoá bằng khoá sinh từ mật khẩu
//         (PBKDF2-HMAC-SHA-512 → AES-256-GCM, phía server). Để trống = không kèm clipboard.
//   Nhập: mật khẩu đã đặt khi sao lưu → khôi phục cả clipboard. Để trống = khôi phục mọi thứ trừ clipboard.
// Ô nhập dạng mật khẩu (che "*", không copy được — mật khẩu không lọt vào Clipboard Manager).

use gpui::{App, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Window, div, prelude::*, px, rgb};

use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AppEvent};

const MIN_LEN: usize = 8;

/// Kết quả: `Some(mật khẩu)` hoặc `None` (để trống).
#[derive(Clone, Debug)]
pub struct BackupPassword(pub Option<String>);

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Export,
    Import,
}

pub struct BackupPasswordDialog {
    mode: Mode,
    /// Dòng nói rõ bản sao lưu nào / gửi đi đâu.
    note: Option<SharedString>,
    password: Entity<TextInput>,
    confirm: Entity<TextInput>,
    error: Option<SharedString>,
}

impl EventEmitter<AppEvent> for BackupPasswordDialog {}
impl EventEmitter<BackupPassword> for BackupPasswordDialog {}

impl Focusable for BackupPasswordDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.password.read(cx).focus_handle(cx)
    }
}

impl BackupPasswordDialog {
    pub fn new(mode: Mode, cx: &mut Context<Self>) -> Self {
        let password = cx.new(|cx| TextInput::new("Mật khẩu", cx).masked());
        let confirm = cx.new(|cx| TextInput::new("Nhập lại mật khẩu", cx).masked());
        for input in [&password, &confirm] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.submit(cx),
                InputEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            })
            .detach();
        }
        BackupPasswordDialog { mode, note: None, password, confirm, error: None }
    }

    pub fn with_note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let pw = self.password.read(cx).text();
        if self.mode == Mode::Export && !pw.is_empty() {
            if pw.chars().count() < MIN_LEN {
                self.error = Some(format!("Mật khẩu cần ít nhất {MIN_LEN} ký tự.").into());
                cx.notify();
                return;
            }
            if pw != self.confirm.read(cx).text() {
                self.error = Some("Hai lần nhập mật khẩu không khớp.".into());
                cx.notify();
                return;
            }
        }
        // Phát kết quả TRƯỚC rồi mới đóng (đóng là huỷ entity).
        cx.emit(BackupPassword((!pw.is_empty()).then_some(pw)));
        cx.emit(AppEvent::CloseModal);
    }
}

impl Render for BackupPasswordDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let export = self.mode == Mode::Export;
        let muted = |t: &'static str| div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(t);
        let empty = self.password.read(cx).is_empty();
        let ok_label = match (export, empty) {
            (true, true) => "Sao lưu không kèm clipboard",
            (true, false) => "Sao lưu",
            (false, true) => "Khôi phục không kèm clipboard",
            (false, false) => "Khôi phục",
        };
        ui::dialog_card(460.)
            .child(ui::dialog_header(
                if export { "Mật khẩu bảo vệ bản sao lưu" } else { "Mật khẩu bản sao lưu" },
                cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal)),
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .p(px(16.))
                    .when_some(self.note.clone(), |d, note| {
                        d.child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_BRIGHT)).child(note))
                    })
                    .child(if export {
                        muted(
                            "Lịch sử clipboard và Ví QR được mã hoá bằng mật khẩu này (PBKDF2-HMAC-SHA-512 → AES-256-GCM) để \
                             khôi phục được ở máy khác. Khi khôi phục phải nhập đúng mật khẩu — quên mật khẩu thì \
                             không lấy lại được hai phần đó (dữ liệu khác vẫn khôi phục bình thường).",
                        )
                    } else {
                        muted(
                            "Nhập mật khẩu đã đặt khi sao lưu để khôi phục cả lịch sử clipboard và Ví QR. Sai mật khẩu thì \
                             chưa có gì được khôi phục — bạn có thể thử lại.",
                        )
                    })
                    .child(ui::input_box(&self.password))
                    .when(export, |d| d.child(ui::input_box(&self.confirm)))
                    .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(if export {
                        "Để trống = không kèm lịch sử clipboard; Ví QR vẫn đi kèm nhưng KHÔNG được mã hoá, như tin nhắn."
                    } else {
                        "Để trống nếu bản sao lưu không đặt mật khẩu — mọi dữ liệu khác vẫn được khôi phục, chỉ bỏ qua phần có mật khẩu (lịch sử clipboard, Ví QR)."
                    }))
                    .when_some(self.error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e))),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap(px(8.))
                    .p(px(12.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .child(ui::ghost_button("bkpw-cancel", "Huỷ").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
                    .child(ui::primary_button("bkpw-ok", ok_label).on_click(cx.listener(|this, _, _, cx| this.submit(cx)))),
            )
    }
}
