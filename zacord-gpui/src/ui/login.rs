// SPDX-License-Identifier: GPL-3.0-or-later
//
// LoginDialog — đăng nhập bằng QR (SSE /session/register). Lần đầu trên máy này (chưa từng đồng
// bộ) thì chuyển ngay sang trạng thái "Đồng bộ tin nhắn cũ" (SSE /sync-messages) với spinner xoay
// kiểu Discord + nút bỏ qua. Xong → phát `LoggedIn(sessionId)` cho MainWindow.
//
// Telegram có thêm hai bước (cùng luồng SSE, server báo khi cần):
//   - `api_id` / `api_hash`: Telegram bắt mỗi ứng dụng dùng cặp khoá riêng, người dùng tự lấy ở
//     my.telegram.org (như telegram-tt đọc `TELEGRAM_API_ID` / `TELEGRAM_API_HASH`) → ô nhập, lưu ở server.
//   - Mật khẩu hai lớp (nếu tài khoản bật): ô nhập mật khẩu sau khi quét QR.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures::StreamExt;
use gpui::{
    Animation, AnimationExt, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Image, ObjectFit,
    SharedString, Transformation, Window, div, img, percentage, prelude::*, px, rgb,
};

use crate::bridge::{AccountKind, CancelFlag, LoginEvent, SyncEvent, ZcaClient};
use crate::settings;
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AppEvent, icons, images};

/// Bước đang hiện trong hộp đăng nhập.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// Mã QR (hoặc spinner đồng bộ lần đầu của Zalo).
    Qr,
    /// Telegram: nhập api_id / api_hash.
    Api,
    /// Telegram: nhập mật khẩu hai lớp.
    Password,
}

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
    stage: Stage,
    api_id: Entity<TextInput>,
    api_hash: Entity<TextInput>,
    password: Entity<TextInput>,
    /// Lỗi của bước nhập (api sai, mật khẩu sai…).
    form_error: Option<SharedString>,
    /// Đang gửi dữ liệu của bước nhập lên server.
    busy: bool,
    /// Ô cần nhận focus ở lần vẽ tới (khi chuyển bước).
    pending_focus: Option<FocusHandle>,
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
        let kind = client.kind();
        let api_id = cx.new(|cx| TextInput::new("api_id (dãy số)", cx));
        let api_hash = cx.new(|cx| TextInput::new("api_hash (32 ký tự)", cx));
        let password = cx.new(|cx| TextInput::new("Mật khẩu hai lớp", cx).masked());
        for input in [&api_id, &api_hash, &password] {
            cx.subscribe(input, |this, input, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.submit_form(cx),
                // Ô trống = vừa được xoá để nhập lại sau khi server báo lỗi → giữ câu báo lỗi trên màn hình.
                InputEvent::Changed if input.read(cx).is_empty() => cx.notify(),
                InputEvent::Changed => {
                    this.form_error = None;
                    cx.notify();
                }
                _ => {}
            })
            .detach();
        }
        let mut this = LoginDialog {
            client,
            focus_handle: cx.focus_handle(),
            title: match kind {
                AccountKind::Zalo => "Đăng nhập Zacord",
                AccountKind::Lotus => "Đăng nhập Lotus Chat",
                AccountKind::Telegram => "Đăng nhập Telegram",
            }
            .into(),
            hint: Self::qr_hint(kind).into(),
            stage: Stage::Qr,
            api_id,
            api_hash,
            password,
            form_error: None,
            busy: false,
            pending_focus: None,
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

    fn qr_hint(kind: AccountKind) -> &'static str {
        match kind {
            AccountKind::Zalo => "Mở Zalo trên điện thoại → Quét mã QR",
            AccountKind::Lotus => "Mở Lotus Chat trên điện thoại → Quét mã QR để đăng nhập",
            AccountKind::Telegram => "Mở Telegram trên điện thoại → Cài đặt → Thiết bị → Liên kết thiết bị",
        }
    }

    fn set_stage(&mut self, stage: Stage, cx: &mut Context<Self>) {
        self.stage = stage;
        self.busy = false;
        self.pending_focus = Some(match stage {
            Stage::Qr => self.focus_handle.clone(),
            Stage::Api => self.api_id.read(cx).focus_handle(cx),
            Stage::Password => self.password.read(cx).focus_handle(cx),
        });
    }

    /// Gửi dữ liệu của bước nhập (api_id / api_hash hoặc mật khẩu hai lớp). Kết quả của bước mật khẩu về qua
    /// luồng SSE đăng nhập (`success` hoặc `password` kèm lỗi).
    fn submit_form(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let client = self.client.clone();
        match self.stage {
            Stage::Qr => {}
            Stage::Api => {
                let (id, hash) = (self.api_id.read(cx).text().trim().to_string(), self.api_hash.read(cx).text().trim().to_string());
                if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) || hash.len() != 32 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    self.form_error = Some("api_id là dãy số, api_hash gồm đúng 32 ký tự (0-9, a-f).".into());
                    cx.notify();
                    return;
                }
                self.busy = true;
                ui::api(cx, move || client.telegram_set_api(&id, &hash), |this, result, cx| {
                    match result {
                        // Server nhận → tự đi tiếp tới bước tạo mã QR (sự kiện `qrcode`).
                        Ok(_) => {
                            this.set_stage(Stage::Qr, cx);
                            this.qr = None;
                            this.qr_text = None;
                            this.status = "Đang kết nối máy chủ Telegram…".into();
                        }
                        Err(e) => {
                            this.busy = false;
                            this.form_error = Some(e.message.into());
                        }
                    }
                    cx.notify();
                });
            }
            Stage::Password => {
                let password = self.password.read(cx).text();
                if password.is_empty() {
                    return;
                }
                self.busy = true;
                ui::api(cx, move || client.telegram_password(&password), |this, result, cx| {
                    if let Err(e) = result {
                        this.busy = false;
                        this.form_error = Some(e.message.into());
                        cx.notify();
                    }
                });
            }
        }
        cx.notify();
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
                self.status = match self.client.kind() {
                    AccountKind::Zalo => "Quét mã QR bằng Zalo",
                    AccountKind::Lotus => "Mở Lotus Chat trên điện thoại → biểu tượng QR trên thanh tìm kiếm → quét mã",
                    AccountKind::Telegram => "Quét mã QR bằng ứng dụng Telegram",
                }
                .into();
                if self.stage != Stage::Qr {
                    self.set_stage(Stage::Qr, cx);
                }
            }
            LoginEvent::Success(session_id) => {
                self.set_stage(Stage::Qr, cx);
                self.on_qr_success(session_id, cx)
            }
            LoginEvent::Error(message) => {
                self.set_stage(Stage::Qr, cx);
                self.qr = None;
                self.qr_text = None;
                self.show_qr = false;
                self.status = format!("❌ {message}").into();
            }
            LoginEvent::NeedApi(error) => {
                self.set_stage(Stage::Api, cx);
                self.form_error = (!error.is_empty()).then(|| error.into());
            }
            LoginEvent::Password { hint, error } => {
                self.set_stage(Stage::Password, cx);
                self.password.update(cx, |p, cx| {
                    p.clear(cx);
                    p.set_placeholder(if hint.is_empty() { "Mật khẩu hai lớp".to_string() } else { format!("Gợi ý: {hint}") }, cx);
                });
                self.form_error = (!error.is_empty()).then(|| error.into());
            }
        }
        cx.notify();
    }

    fn on_qr_success(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.session_id = session_id;
        self.status = "✅ Đăng nhập thành công".into();
        // Lần đầu trên máy này (chưa từng đồng bộ) → mở yêu cầu đồng bộ NGAY trong popup xác nhận.
        // Lotus Chat / Telegram lưu lịch sử trên máy chủ (MTProto) → không cần bước "đồng bộ từ điện thoại".
        if self.client.is_zalo() && !settings::get_bool("initialSynced", false) {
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

impl LoginDialog {
    /// Telegram: ô nhập api_id / api_hash kèm hướng dẫn lấy.
    fn render_api_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let step = |n: &'static str, text: &'static str| {
            div()
                .flex()
                .gap(px(8.))
                .text_size(px(13.))
                .text_color(rgb(theme::TEXT_MUTED))
                .child(div().flex_none().w(px(14.)).text_color(rgb(theme::TEXT_DIM)).child(n))
                .child(div().flex_1().min_w_0().child(text))
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(
                    "Telegram yêu cầu mỗi ứng dụng dùng một cặp api_id / api_hash riêng. Bạn lấy miễn phí bằng chính tài \
                     khoản Telegram của mình — chỉ cần làm một lần, khoá được lưu trên máy này.",
                ),
            )
            .child(step("1.", "Mở my.telegram.org, đăng nhập bằng số điện thoại Telegram."))
            .child(step("2.", "Vào “API development tools”, tạo ứng dụng (tên tuỳ ý, ví dụ Zacord)."))
            .child(step("3.", "Chép “App api_id” và “App api_hash” vào hai ô dưới đây."))
            .child(
                div()
                    .id("tg-open-site")
                    .text_size(px(13.))
                    .text_color(rgb(theme::LINK))
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .child("Mở my.telegram.org ↗")
                    .on_click(cx.listener(|_, _, _, cx| ui::focus::open_url("https://my.telegram.org", cx))),
            )
            .child(ui::input_box(&self.api_id))
            .child(ui::input_box(&self.api_hash))
            .when_some(self.form_error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e)))
            .child(
                div().flex().justify_end().child(
                    ui::primary_button("tg-api-ok", if self.busy { "Đang lưu…" } else { "Tiếp tục" })
                        .on_click(cx.listener(|this, _, _, cx| this.submit_form(cx))),
                ),
            )
    }

    /// Telegram: ô nhập mật khẩu hai lớp.
    fn render_password_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(
                "Tài khoản này bật xác minh hai bước. Nhập mật khẩu bạn đã đặt trong Telegram (Cài đặt → Quyền riêng tư và \
                 bảo mật → Xác minh hai bước). Mật khẩu chỉ dùng để chứng minh với Telegram, không được lưu lại.",
            ))
            .child(ui::input_box(&self.password))
            .when_some(self.form_error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e)))
            .child(
                div().flex().justify_end().child(
                    ui::primary_button("tg-pw-ok", if self.busy { "Đang kiểm tra…" } else { "Đăng nhập" })
                        .on_click(cx.listener(|this, _, _, cx| this.submit_form(cx))),
                ),
            )
    }
}

impl Render for LoginDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(focus) = self.pending_focus.take() {
            window.focus(&focus, cx);
        }
        let status_color = self.status_color.unwrap_or(theme::TEXT_MUTED);
        let emphasized = self.status_color.is_some();
        let stage = self.stage;
        let hint: SharedString = match stage {
            Stage::Qr => self.hint.clone(),
            Stage::Api => "Bước 1: khoá ứng dụng Telegram".into(),
            Stage::Password => "Bước cuối: mật khẩu hai lớp".into(),
        };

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
            .child(div().text_color(rgb(theme::TEXT_MUTED)).text_center().child(hint))
            .when(stage == Stage::Api, |d| d.child(self.render_api_form(cx)))
            .when(stage == Stage::Password, |d| d.child(self.render_password_form(cx)))
            .when(self.show_qr && stage == Stage::Qr, |d| {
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
            .when(stage == Stage::Qr, |d| {
                d.child(
                    div()
                        .text_center()
                        .text_color(rgb(status_color))
                        .when(emphasized, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child(self.status.clone()),
                )
            })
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
