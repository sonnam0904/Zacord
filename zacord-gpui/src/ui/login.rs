// SPDX-License-Identifier: GPL-3.0-or-later
//
// LoginDialog — đăng nhập bằng QR (SSE /session/register). Lần đầu trên máy này (chưa từng đồng
// bộ) thì chuyển ngay sang trạng thái "Đồng bộ tin nhắn cũ" (SSE /sync-messages) với spinner xoay
// kiểu Discord + nút bỏ qua. Xong → phát `LoggedIn(sessionId)` cho MainWindow.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures::StreamExt;
use gpui::{
    Animation, AnimationExt, App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, Image, ObjectFit,
    SharedString, Transformation, Window, div, img, percentage, prelude::*, px, rgb,
};

use crate::bridge::{CancelFlag, LoginEvent, SyncEvent, ZcaClient};
use crate::settings;
use crate::theme;
use crate::ui::{AppEvent, icons, images};

/// Đăng nhập (và đồng bộ lần đầu, nếu có) đã xong.
#[derive(Clone, Debug)]
pub struct LoggedIn(pub String);

pub struct LoginDialog {
    client: ZcaClient,
    focus_handle: FocusHandle,
    title: SharedString,
    hint: SharedString,
    status: SharedString,
    status_color: Option<u32>, // None = màu hint mặc định
    qr: Option<Arc<Image>>,
    /// Nội dung QR dạng chữ (Lotus Chat: "kt://login?token=…") — vẽ tại chỗ bằng qr_view.
    qr_text: Option<String>,
    show_qr: bool,
    spinner: bool,
    skip_label: Option<SharedString>, // Some → hiện nút bỏ qua đồng bộ
    session_id: String,
    sync_cancel: Option<CancelFlag>,
}

impl EventEmitter<LoggedIn> for LoginDialog {}
impl EventEmitter<AppEvent> for LoginDialog {}

impl Focusable for LoginDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LoginDialog {
    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        let lotus = client.is_lotus();
        let mut this = LoginDialog {
            client,
            focus_handle: cx.focus_handle(),
            title: if lotus { "Đăng nhập Lotus Chat" } else { "Đăng nhập Zacord" }.into(),
            hint: if lotus {
                "Mở Lotus Chat trên điện thoại → Quét mã QR để đăng nhập"
            } else {
                "Mở Zalo trên điện thoại → Quét mã QR"
            }
            .into(),
            status: "Kết nối máy chủ...".into(),
            status_color: None,
            qr: None,
            qr_text: None,
            show_qr: true,
            spinner: false,
            skip_label: None,
            session_id: String::new(),
            sync_cancel: None,
        };
        this.start(cx);
        this
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let mut events = self.client.register_via_qr();
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.on_login_event(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_login_event(&mut self, event: LoginEvent, cx: &mut Context<Self>) {
        match event {
            // QR: ảnh (data:image/png;base64,… — Zalo) hoặc chuỗi cần mã hoá (Lotus: kt://login?token=…).
            LoginEvent::Qr(data) => {
                if data.starts_with("data:") {
                    let b64 = data.split_once(',').map(|(_, b)| b).unwrap_or(&data);
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                        if let Some(image) = images::image_from_bytes(bytes) {
                            self.qr = Some(image);
                            self.qr_text = None;
                        }
                    }
                } else {
                    self.qr = None;
                    self.qr_text = Some(data);
                }
                self.status = if self.client.is_lotus() {
                    "Mở Lotus Chat trên điện thoại → biểu tượng QR trên thanh tìm kiếm → quét mã"
                } else {
                    "Quét mã QR bằng Zalo"
                }
                .into();
            }
            LoginEvent::Success(session_id) => self.on_qr_success(session_id, cx),
            LoginEvent::Error(message) => {
                self.status = format!("❌ {message}").into();
            }
        }
        cx.notify();
    }

    fn on_qr_success(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.session_id = session_id;
        self.status = "✅ Đăng nhập thành công".into();
        // Lần đầu trên máy này (chưa từng đồng bộ) → mở yêu cầu đồng bộ NGAY trong popup xác nhận.
        // Lotus Chat lưu lịch sử trên máy chủ (MTProto) → không cần bước "đồng bộ từ điện thoại".
        if !self.client.is_lotus() && !settings::get_bool("initialSynced", false) {
            self.begin_first_login_sync(cx);
            return; // chưa đóng popup; finish_login() sẽ gọi sau khi đồng bộ xong / bỏ qua
        }
        self.finish_login(cx);
    }

    fn begin_first_login_sync(&mut self, cx: &mut Context<Self>) {
        // Chuyển popup sang trạng thái "đang đồng bộ": ẩn QR, hiện spinner xoay + hướng dẫn.
        self.show_qr = false;
        self.title = "Đồng bộ tin nhắn cũ".into();
        self.hint = "Mở Zalo trên điện thoại để xác nhận đồng bộ".into();
        self.spinner = true;
        self.status_color = Some(theme::TEXT_BRIGHT); // sáng hơn hint để nổi bước hiện tại
        self.status = "Đang gửi yêu cầu đồng bộ…".into();
        self.skip_label = Some("Vào ứng dụng ngay".into());

        let (mut events, cancel) = self.client.sync_messages(0);
        self.sync_cancel = Some(cancel);
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.on_sync_event(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_sync_event(&mut self, event: SyncEvent, cx: &mut Context<Self>) {
        if self.sync_cancel.as_ref().is_none_or(|c| c.is_cancelled()) {
            return; // đã bỏ qua
        }
        match event {
            // progress: hiện bước hiện tại.
            SyncEvent::Progress(message) => {
                if !message.is_empty() {
                    self.status = message.into();
                }
            }
            // done: đánh dấu đã-đồng-bộ-lần-đầu (không lặp lần sau) rồi vào app.
            SyncEvent::Done { conversations, messages } => {
                self.sync_cancel = None;
                settings::set("initialSynced", true.into());
                self.spinner = false;
                self.status_color = Some(theme::GREEN);
                self.status = format!("✅ Đã đồng bộ {conversations} hội thoại, {messages} tin").into();
                self.finish_login(cx);
            }
            // error: KHÔNG đánh dấu (lần đăng nhập sau sẽ thử lại) → cho người dùng vào app.
            SyncEvent::Error(err) => {
                self.sync_cancel = None;
                self.spinner = false;
                self.status_color = Some(theme::RED);
                self.status = format!("⚠ Đồng bộ thất bại: {err}").into();
                self.skip_label = Some("Tiếp tục".into());
            }
        }
        cx.notify();
    }

    fn skip_sync(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.sync_cancel.take() {
            cancel.cancel(); // dừng đồng bộ
        }
        // Vào app luôn (lần sau đăng nhập sẽ đồng bộ lại vì chưa đánh dấu xong).
        self.finish_login(cx);
    }

    fn finish_login(&mut self, cx: &mut Context<Self>) {
        cx.emit(LoggedIn(self.session_id.clone()));
    }
}

/// Spinner tròn kiểu Discord: vòng nền mờ + cung blurple xoay liên tục.
pub fn spinner(size: f32) -> impl IntoElement {
    div()
        .size(px(size))
        .flex_none()
        .relative()
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded_full()
                .border(px((size * 0.09).max(2.0)))
                .border_color(rgb(0x3a3d44)),
        )
        .child(
            icons::icon("spinner", size, theme::BLURPLE).absolute().top_0().left_0().with_animation(
                "spin",
                Animation::new(Duration::from_millis(900)).repeat(),
                |svg, delta| svg.with_transformation(Transformation::rotate(percentage(delta))),
            ),
        )
}

impl Render for LoginDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status_color = self.status_color.unwrap_or(theme::TEXT_MUTED);
        let emphasized = self.status_color.is_some();

        div()
            .track_focus(&self.focus_handle)
            .w(px(420.))
            .min_h(px(520.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(14.))
            .p(px(32.))
            .bg(rgb(theme::BG_CHAT))
            .rounded(px(8.))
            .shadow_lg()
            .occlude()
            .child(
                div()
                    .text_size(px(22.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(self.title.clone()),
            )
            .child(div().text_color(rgb(theme::TEXT_MUTED)).text_center().child(self.hint.clone()))
            .when(self.show_qr, |d| {
                d.child(
                    div()
                        .size(px(312.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgb(theme::WHITE))
                        .rounded(px(12.))
                        .map(|frame| match (&self.qr, &self.qr_text) {
                            (Some(image), _) => {
                                frame.child(img(image.clone()).size(px(280.)).object_fit(ObjectFit::Contain))
                            }
                            (None, Some(text)) => frame.child(super::qr_view::qr(text, 280.)),
                            (None, None) => frame.child(div().text_color(rgb(theme::BG_CHAT)).child("Đang tạo mã QR...")),
                        }),
                )
            })
            .child(div().flex_1())
            .when(self.spinner, |d| d.child(spinner(54.)))
            .child(
                div()
                    .text_center()
                    .text_color(rgb(status_color))
                    .when(emphasized, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(self.status.clone()),
            )
            .child(div().flex_1())
            .when_some(self.skip_label.clone(), |d, label| {
                d.child(
                    div()
                        .id("skip-sync")
                        .px(px(14.))
                        .py(px(8.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme::TEXT_MUTED))
                        .cursor_pointer()
                        .hover(|s| s.text_color(rgb(theme::WHITE)))
                        .child(label)
                        .on_click(cx.listener(|this, _, _, cx| this.skip_sync(cx))),
                )
            })
    }
}
