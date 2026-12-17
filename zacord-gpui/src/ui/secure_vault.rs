// SPDX-License-Identifier: GPL-3.0-or-later
//
// Kho bảo mật — hộp thoại mã khóa 6 số (tương đương `ArchivedPasscodeBox` + `PasswordChats::
// ChatPassSubmit` của Lotus Chat 4.0.0). Câu chữ lấy nguyên từ bảng chuỗi tiếng Việt trong Lotus.exe.
//
//   Setup   "Bật mã bảo vệ"                 mã mới ×2             → secure-folder/password
//   Unlock  "Mã khóa kho bảo mật"           mã                     → secure-folder/unlock (+ "Quên mã khóa?")
//   Change  "Đổi mã bảo vệ"                 mã cũ + mã mới ×2      → …/password/change
//   Remove  "Xóa mã bảo vệ"                 mã cũ                  → …/password/delete
//   Reset   "Đặt lại mã khóa kho bảo mật"   OTP + mã mới ×2        → …/otp, …/password/reset
//
// Lỗi từ server (sai mã, khoá tạm do sai nhiều lần, OTP sai) hiện ngay trong hộp thoại — hộp chỉ
// đóng khi thành công, sau khi phát `VaultOutcome`.

use gpui::{App, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Window, div, prelude::*, px, rgb};

use crate::bridge::{Conversation, ZcaClient};
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AppEvent};

pub const PIN_LEN: usize = 6;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum VaultMode {
    Setup,
    Unlock,
    Change,
    Remove,
    Reset,
}

/// Kết quả thành công của hộp thoại.
#[derive(Clone, Debug)]
pub enum VaultOutcome {
    PinSet,
    Unlocked(Vec<Conversation>),
    PinChanged,
    PinRemoved,
    PinReset,
}

pub struct VaultDialog {
    client: ZcaClient,
    mode: VaultMode,
    current: Entity<TextInput>,
    pin: Entity<TextInput>,
    confirm: Entity<TextInput>,
    otp: Entity<TextInput>,
    error: Option<SharedString>,
    info: Option<SharedString>,
    busy: bool,
}

impl EventEmitter<AppEvent> for VaultDialog {}
impl EventEmitter<VaultOutcome> for VaultDialog {}

impl Focusable for VaultDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.first_input().read(cx).focus_handle(cx)
    }
}

pub fn valid_pin(pin: &str) -> bool {
    pin.len() == PIN_LEN && pin.bytes().all(|b| b.is_ascii_digit())
}

impl VaultDialog {
    pub fn new(client: ZcaClient, mode: VaultMode, cx: &mut Context<Self>) -> Self {
        let masked = |cx: &mut Context<Self>, ph: &'static str| cx.new(|cx| TextInput::new(ph, cx).masked());
        let current = masked(cx, "Nhập mã khóa hiện tại");
        let pin = masked(cx, if mode == VaultMode::Unlock { "Nhập mã khóa kho bảo mật" } else { "Nhập mã khóa mới" });
        let confirm = masked(cx, "Nhập lại mã khóa");
        let otp = cx.new(|cx| TextInput::new("Nhập mã OTP", cx));
        for input in [&current, &pin, &confirm, &otp] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.submit(cx),
                InputEvent::Changed => {
                    if this.error.take().is_some() {
                        cx.notify();
                    }
                }
                _ => {}
            })
            .detach();
        }
        let mut this = VaultDialog { client, mode, current, pin, confirm, otp, error: None, info: None, busy: false };
        if mode == VaultMode::Reset {
            this.request_otp(cx);
        }
        this
    }

    fn first_input(&self) -> &Entity<TextInput> {
        match self.mode {
            VaultMode::Change | VaultMode::Remove => &self.current,
            VaultMode::Reset => &self.otp,
            VaultMode::Setup | VaultMode::Unlock => &self.pin,
        }
    }

    fn fail(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(msg.into());
        self.busy = false;
        cx.notify();
    }

    /// "Quên mã khóa?" → chuyển sang đặt lại bằng OTP.
    fn switch_to_reset(&mut self, cx: &mut Context<Self>) {
        self.mode = VaultMode::Reset;
        self.error = None;
        self.request_otp(cx);
        cx.notify();
    }

    fn request_otp(&mut self, cx: &mut Context<Self>) {
        self.info = Some("Đang gửi mã OTP…".into());
        let client = self.client.clone();
        ui::api(cx, move || client.secure_folder_request_otp(), |this, res, cx| {
            match res {
                Ok(_) => {
                    this.info =
                        Some("Một dãy số xác thực đã được gửi qua số điện thoại đăng kí tài khoản của bạn.".into())
                }
                Err(e) => {
                    this.info = None;
                    this.error = Some(e.message.into());
                }
            }
            cx.notify();
        });
    }

    /// Mã mới + nhập lại: hợp lệ và khớp nhau?
    fn new_pin(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let (pin, again) = (self.pin.read(cx).text(), self.confirm.read(cx).text());
        if pin.is_empty() {
            self.fail("Mật khẩu không được để trống", cx);
            return None;
        }
        if !valid_pin(&pin) {
            self.fail("Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt.", cx);
            return None;
        }
        if pin != again {
            self.fail(if self.mode == VaultMode::Reset { "Mã xác nhận không trùng khớp" } else { "Mã bảo vệ không trùng khớp" }, cx);
            return None;
        }
        Some(pin)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let client = self.client.clone();
        let current = self.current.read(cx).text();
        let job: Box<dyn FnOnce() -> crate::bridge::ApiResult<VaultOutcome> + Send> = match self.mode {
            VaultMode::Setup => {
                let Some(pin) = self.new_pin(cx) else { return };
                Box::new(move || client.secure_folder_set(&pin).map(|_| VaultOutcome::PinSet))
            }
            VaultMode::Unlock => {
                let pin = self.pin.read(cx).text();
                if !valid_pin(&pin) {
                    return self.fail("Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt.", cx);
                }
                Box::new(move || client.secure_folder_unlock(&pin).map(VaultOutcome::Unlocked))
            }
            VaultMode::Change => {
                if current.is_empty() {
                    return self.fail("Mật khẩu không được để trống", cx);
                }
                let Some(pin) = self.new_pin(cx) else { return };
                if pin == current {
                    return self.fail("Mã bảo vệ không được thay đổi", cx);
                }
                Box::new(move || client.secure_folder_change(&current, &pin).map(|_| VaultOutcome::PinChanged))
            }
            VaultMode::Remove => {
                if current.is_empty() {
                    return self.fail("Mật khẩu không được để trống", cx);
                }
                Box::new(move || client.secure_folder_delete(&current).map(|_| VaultOutcome::PinRemoved))
            }
            VaultMode::Reset => {
                let otp = self.otp.read(cx).text().trim().to_string();
                if otp.is_empty() {
                    return self.fail("Vui lòng nhập mã OTP", cx);
                }
                let Some(pin) = self.new_pin(cx) else { return };
                Box::new(move || client.secure_folder_reset(&otp, &pin).map(|_| VaultOutcome::PinReset))
            }
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        ui::api(cx, job, |this, res, cx| match res {
            Ok(outcome) => {
                // Phát kết quả TRƯỚC rồi mới đóng (đóng là huỷ entity).
                cx.emit(outcome);
                cx.emit(AppEvent::CloseModal);
            }
            Err(e) => {
                // Sai mã → xoá ô vừa nhập để gõ lại cho nhanh.
                let wrong = match this.mode {
                    VaultMode::Unlock => &this.pin,
                    VaultMode::Change | VaultMode::Remove => &this.current,
                    VaultMode::Reset => &this.otp,
                    VaultMode::Setup => &this.confirm,
                };
                wrong.update(cx, |i, cx| i.clear(cx));
                this.fail(e.message, cx);
            }
        });
    }
}

impl Render for VaultDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.mode;
        let (title, ok_label, danger) = match mode {
            VaultMode::Setup => ("Bật mã bảo vệ", "Bật mã bảo vệ", false),
            VaultMode::Unlock => ("Mã khóa kho bảo mật", "Xác nhận", false),
            VaultMode::Change => ("Đổi mã bảo vệ", "Đổi mã bảo vệ", false),
            VaultMode::Remove => ("Xóa mã bảo vệ", "Xóa", true),
            VaultMode::Reset => ("Đặt lại mã khóa kho bảo mật", "Xác nhận", false),
        };
        let muted = |t: SharedString| div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(t);
        let field = |label: &'static str, input: &Entity<TextInput>| {
            div().flex().flex_col().gap(px(6.)).child(ui::caption(label)).child(ui::input_box(input))
        };
        let intro: SharedString = match mode {
            VaultMode::Setup => "Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt. Sau khi mã khóa được kích hoạt, \
                                 đoạn chat bảo mật sẽ được khóa lại.\n\nLưu ý: nếu như quên mật khẩu bạn cần gửi lại yêu cầu \
                                 lên hệ thống, sẽ có OTP kích hoạt được gửi về số điện thoại bạn đăng kí tài khoản."
                .into(),
            VaultMode::Unlock => "Các đoạn chat trong kho bảo mật chỉ mở được bằng mã khóa của bạn.".into(),
            VaultMode::Change => "Đổi mã sẽ khoá lại kho bảo mật trên mọi thiết bị đang mở.".into(),
            VaultMode::Remove => "Bỏ mã bảo vệ thì mọi đoạn chat trong kho sẽ trở lại danh sách hội thoại thường.".into(),
            VaultMode::Reset => "Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt.".into(),
        };
        let ok = if self.busy {
            ui::disabled_button("vault-ok", "Đang xử lý…")
        } else if danger {
            ui::danger_solid_button("vault-ok", ok_label).on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
        } else {
            ui::primary_button("vault-ok", ok_label).on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
        };

        let mut body = div().flex().flex_col().gap(px(12.)).p(px(16.)).child(muted(intro));
        body = match mode {
            VaultMode::Setup => body.child(field("Mã khóa", &self.pin)).child(field("Nhập lại mã khóa", &self.confirm)),
            VaultMode::Unlock => body.child(ui::input_box(&self.pin)),
            VaultMode::Change => body
                .child(field("Mã khóa hiện tại", &self.current))
                .child(field("Mã khóa mới", &self.pin))
                .child(field("Nhập lại mã khóa", &self.confirm)),
            VaultMode::Remove => body.child(field("Mã khóa hiện tại", &self.current)),
            VaultMode::Reset => body
                .children(self.info.clone().map(|i| div().text_size(px(13.)).text_color(rgb(theme::GREEN)).child(i)))
                .child(field("Mã OTP", &self.otp))
                .child(field("Mã khóa mới", &self.pin))
                .child(field("Xác nhận lại mã khóa", &self.confirm)),
        };
        body = body.when_some(self.error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e)));

        // Chân hộp: link phụ bên trái ("Quên mã khóa?" / "Gửi lại mã"), nút bên phải.
        let link = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .text_size(px(13.))
                .text_color(rgb(theme::LINK))
                .cursor_pointer()
                .hover(|s| s.underline())
                .child(label)
        };
        let left = match mode {
            VaultMode::Unlock | VaultMode::Change | VaultMode::Remove => Some(
                link("vault-forgot", "Quên mã khóa?").on_click(cx.listener(|this, _, _, cx| this.switch_to_reset(cx))),
            ),
            VaultMode::Reset => {
                Some(link("vault-resend", "Gửi lại mã").on_click(cx.listener(|this, _, _, cx| this.request_otp(cx))))
            }
            VaultMode::Setup => None,
        };

        ui::dialog_card(440.)
            .child(ui::dialog_header(title, cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(body)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .p(px(12.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .child(div().flex_1().children(left))
                    .child(ui::ghost_button("vault-cancel", "Huỷ").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
                    .child(ok),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::valid_pin;

    #[test]
    fn pin_rules() {
        assert!(valid_pin("012345"));
        assert!(!valid_pin("12345"));
        assert!(!valid_pin("1234567"));
        assert!(!valid_pin("12a456"));
        assert!(!valid_pin("１２３４５６")); // chữ số full-width không tính
    }
}
