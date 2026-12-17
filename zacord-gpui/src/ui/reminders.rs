// SPDX-License-Identifier: GPL-3.0-or-later
// Bộ UI nhắc hẹn kiểu Discord: tạo/sửa, xem chi tiết, và hộp thư đến gom mọi nhắc hẹn.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveTime, TimeZone};
use gpui::{
    App, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window, div,
    prelude::*, px, rgb,
};
use serde_json::{Map, Value};

use crate::bridge::{AccountKind, ThreadType, ZcaClient, jarr, jnum, jstr};
use crate::settings;
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::chat_folders::CatalogItem;
use crate::ui::{self, AppEvent, icons, images};

// ---- Lưu "tin gốc" của nhắc hẹn (settings) ------------------------------------------------

const SOURCES_KEY: &str = "reminderSources";

/// Map reminderId → src đang lưu (chấp nhận cả dạng CHUỖI JSON như bản Qt từng ghi vào QSettings).
fn reminder_store() -> Map<String, Value> {
    match settings::get(SOURCES_KEY) {
        Some(Value::Object(map)) => map,
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        },
        _ => Map::new(),
    }
}

/// Lưu/đọc "tin gốc" mà một nhắc hẹn tạo cho (map cục bộ, vì Zalo không đính kèm msgId vào nhắc
/// hẹn). src = {convId, type, name, msgId, cliMsgId, snippet}.
pub fn save_reminder_source(reminder_id: &str, src: &Value) {
    if reminder_id.is_empty() {
        return;
    }
    let mut map = reminder_store();
    map.insert(reminder_id.to_string(), src.clone());
    settings::set(SOURCES_KEY, Value::Object(map));
}

pub fn load_reminder_source(reminder_id: &str) -> Option<Value> {
    if reminder_id.is_empty() {
        return None;
    }
    match reminder_store().remove(reminder_id) {
        Some(Value::Object(o)) if !o.is_empty() => Some(Value::Object(o)),
        _ => None,
    }
}

/// Nhắc hẹn của mọi kênh (gắn `kind`), sắp theo thời điểm; kèm lỗi của kênh tải hỏng (kênh khác vẫn hiện).
/// Kênh chưa có nhắc hẹn (máy chủ trả rỗng) không tính là lỗi.
pub fn fetch_reminders(clients: &[ZcaClient]) -> (Vec<ReminderItem>, Vec<String>) {
    let mut items = Vec::new();
    let mut errors = Vec::new();
    for client in clients {
        match client.reminders_inbox() {
            Ok(res) => items.extend(jarr(&res, "reminders").iter().map(|o| {
                let mut item = ReminderItem::from_json(o);
                item.kind = client.kind();
                item
            })),
            Err(e) => errors.push(format!("{}: {}", client.kind().service_name(), e.message)),
        }
    }
    items.sort_by_key(|i| i.start_time);
    (items, errors)
}

/// Một nhắc hẹn đã chuẩn hoá (khớp shape server trả: reminders/inbox + reminders).
#[derive(Clone, Debug, Default)]
pub struct ReminderItem {
    pub reminder_id: String,
    pub thread_id: String,
    pub r#type: String, // "user" | "group"
    pub title: String,
    pub emoji: String,
    #[allow(dead_code)] // giữ cho khớp shape server; UI chưa hiển thị người tạo (bản Qt cũng vậy)
    pub creator_id: String,
    pub thread_name: String,
    pub start_time: i64,
    pub repeat: i32, // 0 None, 1 Daily, 2 Weekly, 3 Monthly
    /// Kênh chat chứa nhắc hẹn (Hộp thư đến / Lịch gộp mọi kênh → sửa / xoá / tới tin đúng tài khoản).
    pub kind: AccountKind,
}

impl ReminderItem {
    pub fn thread_type(&self) -> ThreadType {
        ThreadType::from_str(&self.r#type)
    }

    pub fn from_json(o: &Value) -> Self {
        // toString(mặc định): chỉ lấy mặc định khi giá trị KHÔNG phải chuỗi (chuỗi rỗng giữ nguyên).
        let str_or = |key: &str, default: &str| {
            o.get(key).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| default.to_string())
        };
        ReminderItem {
            reminder_id: jstr(o, "reminderId"),
            thread_id: jstr(o, "threadId"),
            r#type: str_or("type", "user"),
            title: jstr(o, "title"),
            emoji: str_or("emoji", "⏰"),
            creator_id: jstr(o, "creatorId"),
            thread_name: jstr(o, "threadName"),
            start_time: jnum(o, "startTime"),
            repeat: jnum(o, "repeat") as i32,
            kind: AccountKind::Zalo,
        }
    }
}

fn weekday_vi(date: NaiveDate) -> &'static str {
    const K: [&str; 7] = ["Thứ Hai", "Thứ Ba", "Thứ Tư", "Thứ Năm", "Thứ Sáu", "Thứ Bảy", "Chủ Nhật"];
    K[date.weekday().num_days_from_monday() as usize % 7]
}

/// QDateTime::fromMSecsSinceEpoch theo giờ địa phương.
pub fn local_from_ms(ms: i64) -> DateTime<Local> {
    Local.timestamp_millis_opt(ms).single().unwrap_or_else(Local::now)
}

/// Văn bản thời điểm thân thiện: "Hôm nay lúc 16:49", "Ngày mai lúc 09:00", "13/11 lúc…".
pub fn reminder_when_text(dt: DateTime<Local>) -> String {
    let day = dt.date_naive();
    let today = Local::now().date_naive();
    let hhmm = dt.format("%H:%M");
    if day == today {
        return format!("Hôm nay lúc {hhmm}");
    }
    if day == today + Duration::days(1) {
        return format!("Ngày mai lúc {hhmm}");
    }
    if day == today - Duration::days(1) {
        return format!("Hôm qua lúc {hhmm}");
    }
    format!("{} lúc {hhmm}", dt.format("%d/%m/%Y"))
}

/// Tiêu đề gọn để hiển thị: bỏ tiền tố "Đặt lịch hẹn cho tin " + dấu nháy; rỗng → "(không tiêu đề)".
pub fn display_title(title: &str) -> String {
    const MARKER: &str = "Đặt lịch hẹn cho tin ";
    let mut t = title;
    if let Some(rest) = t.strip_prefix(MARKER) {
        t = rest.trim();
        t = t.strip_suffix('"').unwrap_or(t);
        t = t.strip_prefix('"').unwrap_or(t);
    }
    if t.trim().is_empty() { "(không tiêu đề)".to_string() } else { t.to_string() }
}

pub fn repeat_text(repeat: i32) -> String {
    match repeat {
        1 => "Lặp hằng ngày",
        2 => "Lặp hằng tuần",
        3 => "Lặp hằng tháng",
        _ => "Nhắc 1 lần",
    }
    .to_string()
}

// ---------------------------------------------------------------------------- Edit dialog

/// Kết quả của ReminderEditDialog khi người dùng bấm Lưu (dialog tự phát thêm AppEvent::CloseModal).
#[derive(Clone, Debug)]
pub struct ReminderEditResult {
    pub title: String,
    pub start_time_ms: i64,
    pub repeat: i32,
    /// Hội thoại được chọn — chỉ có khi dialog mở kèm ô chọn hội thoại (`with_threads`, tạo từ Lịch).
    pub thread: Option<CatalogItem>,
}

/// Các lựa chọn của ô "Lặp lại" (QComboBox bản Qt) — hiển thị thành hàng chip chọn một.
const REPEAT_OPTIONS: [(&str, i32); 4] = [("Không lặp", 0), ("Hằng ngày", 1), ("Hằng tuần", 2), ("Hằng tháng", 3)];

/// Dialog tạo/sửa nhắc hẹn: tiêu đề + thời điểm + lặp lại.
pub struct ReminderEditDialog {
    focus_handle: FocusHandle,
    editing: bool,
    title: Entity<TextInput>,
    // GPUI không có QDateTimeEdit: tách thành ô ngày (dd/MM/yyyy) + ô giờ (HH:mm), kiểm tra khi lưu.
    date: Entity<TextInput>,
    time: Entity<TextInput>,
    repeat: i32,
    error: Option<SharedString>,
    /// Ô chọn hội thoại (tạo cuộc hẹn từ Lịch): rỗng → không hiện dòng "Hội thoại".
    threads: Vec<CatalogItem>,
    thread: Option<usize>,
    thread_search: Entity<TextInput>,
}
impl EventEmitter<AppEvent> for ReminderEditDialog {}
impl EventEmitter<ReminderEditResult> for ReminderEditDialog {}
impl Focusable for ReminderEditDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        // Trả focus của ô nội dung để gõ được ngay (_title->setFocus()).
        self.title.read(cx).focus_handle(cx)
    }
}
impl ReminderEditDialog {
    pub fn new(title: String, start: DateTime<Local>, repeat: i32, editing: bool, cx: &mut Context<Self>) -> Self {
        let title = cx.new(|cx| TextInput::new("Nội dung nhắc hẹn", cx).with_text(title));
        let date = cx.new(|cx| TextInput::new("dd/MM/yyyy", cx).with_text(start.format("%d/%m/%Y").to_string()));
        let time = cx.new(|cx| TextInput::new("HH:mm", cx).with_text(start.format("%H:%M").to_string()));
        for input in [&title, &date, &time] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.save(cx),
                InputEvent::Changed => {
                    if this.error.take().is_some() {
                        cx.notify();
                    }
                }
                _ => {}
            })
            .detach();
        }
        let thread_search = cx.new(|cx| TextInput::new("Tìm hội thoại…", cx));
        cx.subscribe(&thread_search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => {
                this.error = None;
                cx.notify();
            }
            // Enter: chọn kết quả đầu tiên.
            InputEvent::Submit => {
                if let Some(&ix) = this.thread_hits(1, cx).first() {
                    this.pick_thread(Some(ix), cx);
                }
            }
            _ => {}
        })
        .detach();
        ReminderEditDialog {
            focus_handle: cx.focus_handle(),
            editing,
            title,
            date,
            time,
            repeat: if (0..=3).contains(&repeat) { repeat } else { 0 },
            error: None,
            threads: Vec::new(),
            thread: None,
            thread_search,
        }
    }

    /// Thêm dòng "Hội thoại" để người dùng chọn nơi đặt cuộc hẹn (Lịch không gắn với hội thoại nào).
    /// `selected_id`: hội thoại chọn sẵn (thường là hội thoại đang mở).
    pub fn with_threads(mut self, threads: Vec<CatalogItem>, selected_id: Option<&str>) -> Self {
        self.thread = selected_id.and_then(|id| threads.iter().position(|t| t.id == id));
        self.threads = threads;
        self
    }

    /// Chỉ số các hội thoại khớp ô tìm (không dấu), tối đa `limit`.
    fn thread_hits(&self, limit: usize, cx: &App) -> Vec<usize> {
        let query = ui::fold_vn(self.thread_search.read(cx).text().trim());
        self.threads
            .iter()
            .enumerate()
            .filter(|(_, t)| query.is_empty() || ui::fold_vn(&t.title).contains(&query))
            .map(|(ix, _)| ix)
            .take(limit)
            .collect()
    }

    fn pick_thread(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.thread = ix;
        self.error = None;
        self.thread_search.update(cx, |input, cx| input.clear(cx));
        cx.notify();
    }

    /// Dòng "Hội thoại": đã chọn → thẻ tên + nút đổi; chưa chọn → ô tìm + danh sách khớp.
    fn render_thread_row(&self, cx: &mut Context<Self>) -> Div {
        let label = div().flex_none().w(px(76.)).text_color(rgb(theme::TEXT)).child("Hội thoại:");
        if let Some(thread) = self.thread.and_then(|ix| self.threads.get(ix)) {
            let field = div()
                .flex()
                .items_center()
                .gap(px(8.))
                .bg(rgb(theme::BG_RAIL))
                .rounded(px(4.))
                .px(px(10.))
                .min_h(px(36.))
                .child(images::avatar(&thread.avatar, &thread.title, 22.0, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(rgb(theme::TEXT_BRIGHT))
                        .child(SharedString::from(thread.title.clone())),
                )
                .child(
                    div()
                        .id("reminder-thread-change")
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(rgb(theme::LINK))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .child("Đổi")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_thread(None, cx);
                            let focus = this.thread_search.read(cx).focus_handle(cx);
                            window.focus(&focus, cx);
                        })),
                );
            return div().flex().items_center().gap(px(12.)).child(label).child(div().flex_1().min_w_0().child(field));
        }
        let mut list =
            div().id("reminder-thread-list").max_h(px(168.)).overflow_y_scroll().flex().flex_col().gap(px(1.));
        let hits = self.thread_hits(40, cx);
        // Hội thoại từ nhiều kênh chat → nhãn Zalo / Lotus cạnh tên.
        let multi = self.threads.iter().any(|t| t.kind != self.threads[0].kind);
        if hits.is_empty() {
            list = list.child(
                div().p(px(8.)).text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child("Không tìm thấy hội thoại phù hợp"),
            );
        }
        for ix in hits {
            let thread = &self.threads[ix];
            list = list.child(
                div()
                    .id(("reminder-thread", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(images::avatar(&thread.avatar, &thread.title, 24.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(rgb(theme::TEXT))
                            .child(SharedString::from(thread.title.clone())),
                    )
                    .children(multi.then(|| ui::account_tag(thread.kind)))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_thread(Some(ix), cx))),
            );
        }
        div()
            .flex()
            .items_start()
            .gap(px(12.))
            .child(label.pt(px(8.)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(ui::input_box(&self.thread_search))
                    .child(list),
            )
    }

    /// Thời điểm đang nhập (ms epoch), hoặc thông báo lỗi nếu ngày/giờ không đọc được.
    fn start_time_ms(&self, cx: &App) -> Result<i64, &'static str> {
        let date = NaiveDate::parse_from_str(self.date.read(cx).text().trim(), "%d/%m/%Y")
            .map_err(|_| "Ngày không hợp lệ — nhập theo dạng dd/MM/yyyy.")?;
        let time = NaiveTime::parse_from_str(self.time.read(cx).text().trim(), "%H:%M")
            .map_err(|_| "Giờ không hợp lệ — nhập theo dạng HH:mm.")?;
        Local
            .from_local_datetime(&date.and_time(time))
            .earliest()
            .map(|dt| dt.timestamp_millis())
            .ok_or("Thời điểm không hợp lệ.")
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let title = self.title.read(cx).text().trim().to_string();
        // Tiêu đề rỗng: bản Qt vẫn đóng dialog nhưng người gọi bỏ qua → chỉ đóng, không phát kết quả.
        if title.is_empty() {
            cx.emit(AppEvent::CloseModal);
            return;
        }
        let thread = self.thread.and_then(|ix| self.threads.get(ix)).cloned();
        if !self.threads.is_empty() && thread.is_none() {
            self.error = Some("Chọn hội thoại để đặt cuộc hẹn.".into());
            cx.notify();
            return;
        }
        match self.start_time_ms(cx) {
            Ok(start_time_ms) => {
                cx.emit(ReminderEditResult { title, start_time_ms, repeat: self.repeat, thread });
                cx.emit(AppEvent::CloseModal);
            }
            Err(message) => {
                self.error = Some(message.into());
                cx.notify();
            }
        }
    }
}

/// Một dòng của form: nhãn bên trái + trường bên phải (QFormLayout).
fn form_row(label: &'static str, field: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(div().flex_none().w(px(76.)).text_color(rgb(theme::TEXT)).child(label))
        .child(div().flex_1().min_w_0().child(field))
}

impl Render for ReminderEditDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let heading = match (self.editing, self.threads.is_empty()) {
            (true, _) => "Chỉnh sửa nhắc hẹn",
            (false, true) => "Tạo nhắc hẹn",
            (false, false) => "Tạo cuộc hẹn",
        };
        let thread_row = (!self.threads.is_empty()).then(|| self.render_thread_row(cx));
        let selected = self.repeat;
        let chips = div().flex().flex_wrap().gap(px(6.)).children(REPEAT_OPTIONS.iter().enumerate().map(
            |(ix, &(label, value))| {
                let active = value == selected;
                div()
                    .id(("reminder-repeat", ix))
                    .flex_none()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .text_size(px(13.))
                    .cursor_pointer()
                    .map(|d| {
                        if active {
                            d.bg(rgb(theme::BLURPLE)).text_color(rgb(theme::WHITE))
                        } else {
                            d.bg(rgb(theme::BG_RAIL))
                                .text_color(rgb(theme::TEXT))
                                .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
                        }
                    })
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.repeat = value;
                        cx.notify();
                    }))
            },
        ));

        ui::dialog_card(420.)
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header(heading, cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .pt(px(18.))
                    .pb(px(16.))
                    .px(px(20.))
                    .child(form_row("Nội dung:", ui::input_box(&self.title)))
                    .child(form_row(
                        "Thời điểm:",
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(ui::input_box(&self.date).flex_1().min_w_0())
                            .child(ui::input_box(&self.time).flex_none().w(px(92.))),
                    ))
                    .child(form_row("Lặp lại:", chips))
                    .children(thread_row)
                    .when_some(self.error.clone(), |d, error| {
                        d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(error))
                    })
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(
                                ui::secondary_button("reminder-edit-cancel", "Huỷ")
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                            )
                            .child(
                                ui::primary_button("reminder-edit-ok", if self.editing { "Lưu" } else { "Tạo" })
                                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                            ),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------- Detail dialog

/// Yêu cầu từ dialog chi tiết (dialog tự phát thêm AppEvent::CloseModal trước khi phát).
#[derive(Clone, Debug)]
pub enum ReminderDetailEvent {
    Edit,
    Delete,
}

/// Dialog "Chi tiết nhắc hẹn": thẻ ngày + tiêu đề + người tạo + giờ + lặp; nút Sửa/Huỷ/Tới tin gốc
/// (tới tin gốc → phát AppEvent::JumpToMessage(src)).
pub struct ReminderDetailDialog {
    focus_handle: FocusHandle,
    item: ReminderItem,
    /// "Tin gốc" (nếu đã lưu và có msgId).
    source: Option<Value>,
    menu_open: bool,
}
impl EventEmitter<AppEvent> for ReminderDetailDialog {}
impl EventEmitter<ReminderDetailEvent> for ReminderDetailDialog {}
impl Focusable for ReminderDetailDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
impl ReminderDetailDialog {
    pub fn new(item: ReminderItem, cx: &mut Context<Self>) -> Self {
        // Zalo không đính msgId vào nhắc hẹn nên map cục bộ; chỉ có cho nhắc hẹn tạo trong Zacord.
        // Tin gốc + kênh của nhắc hẹn (MainWindow chuyển sang đúng tài khoản trước khi mở hội thoại).
        let source = load_reminder_source(&item.reminder_id).filter(|src| !jstr(src, "msgId").is_empty()).map(|mut src| {
            src["account"] = Value::from(if item.kind == AccountKind::Lotus { "lotus" } else { "zalo" });
            src
        });
        Self { focus_handle: cx.focus_handle(), item, source, menu_open: false }
    }

    fn request(&mut self, event: ReminderDetailEvent, cx: &mut Context<Self>) {
        self.menu_open = false;
        // Phát yêu cầu TRƯỚC rồi mới đóng: đóng trước thì dialog bị huỷ và sự kiện sau đó mất.
        cx.emit(event);
        cx.emit(AppEvent::CloseModal);
    }
}

/// Dòng meta của thẻ chi tiết: icon + chữ mờ 13px.
fn meta_row(icon: &str, text: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .text_size(px(13.))
        .text_color(rgb(theme::TEXT_MUTED))
        .child(icons::icon(icon, 15.0, theme::TEXT_MUTED))
        .child(text)
}

impl Render for ReminderDetailDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item = &self.item;
        let dt = local_from_ms(item.start_time);
        let date = dt.date_naive();

        // Thẻ nội dung: [thẻ ngày xanh] | [tiêu đề + người tạo + giờ + lặp]
        let small = |text: String| {
            div().text_size(px(11.)).font_weight(FontWeight::BOLD).text_color(rgb(0xe6e8ff)).child(text)
        };
        let date_card = div()
            .flex_none()
            .size(px(84.))
            .flex()
            .flex_col()
            .items_center()
            .justify_between()
            .py(px(8.))
            .px(px(4.))
            .rounded(px(10.))
            .bg(rgb(theme::BLURPLE))
            .child(small(weekday_vi(date).to_uppercase()))
            .child(
                div()
                    .text_size(px(30.))
                    .line_height(px(34.))
                    .font_weight(FontWeight::EXTRA_BOLD)
                    .text_color(rgb(theme::WHITE))
                    .child(dt.format("%d").to_string()),
            )
            .child(small(format!("THÁNG {}", date.month())));

        let title = if item.title.is_empty() { "(không tiêu đề)".to_string() } else { item.title.clone() };
        let info = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(title),
            )
            .when(!item.thread_name.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(13.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .truncate()
                        .child(format!("Ở hội thoại {}", item.thread_name)),
                )
            })
            .child(meta_row("clock", reminder_when_text(dt)))
            .child(meta_row("refresh", repeat_text(item.repeat)));

        let card = div()
            .flex()
            .gap(px(14.))
            .p(px(14.))
            .rounded(px(10.))
            .bg(rgb(theme::BG_SIDEBAR))
            .child(date_card)
            .child(info);

        // "Tin gốc" (nếu đã lưu): dòng trích đoạn + nút bay tới tin.
        let jump_row = self.source.clone().map(|src| {
            let snippet = ui::ellipsize(&jstr(&src, "snippet"), 54);
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(rgb(theme::BG_SIDEBAR))
                .child(icons::icon("bubble", 16.0, theme::TEXT_MUTED))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .text_color(rgb(theme::TEXT_MUTED))
                        .child(format!("Tin gốc: {snippet}")),
                )
                .child(
                    div()
                        .id("reminder-jump")
                        .flex_none()
                        .px(px(14.))
                        .py(px(7.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(theme::LINK))
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::LINK))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::alpha(theme::LINK, 0.12)))
                        .child("Đến tin nhắn")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            // MainWindow mở hội thoại + cuộn tới tin (và đóng mọi dialog để thấy tin).
                            cx.emit(AppEvent::JumpToMessage(src.clone()));
                            cx.emit(AppEvent::CloseModal);
                        })),
                )
        });

        // Nút: [⚙ tuỳ chọn] (trái) — Đóng / Chỉnh sửa (phải). Nút tuỳ chọn mở menu Chỉnh sửa/Huỷ.
        let buttons = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .id("reminder-opts")
                    .flex_none()
                    .w(px(40.))
                    .h(px(36.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::GREY_BTN)))
                    .child(icons::icon("gear", 18.0, theme::TEXT_MUTED))
                    .tooltip(ui::tip("Tuỳ chọn"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.menu_open = true;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                ui::secondary_button("reminder-detail-close", "Đóng")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
            )
            .child(
                ui::primary_button("reminder-detail-edit", "Chỉnh sửa")
                    .on_click(cx.listener(|this, _, _, cx| this.request(ReminderDetailEvent::Edit, cx))),
            );

        let menu_item = |id: &'static str, label: &'static str, color: u32| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(7.))
                .rounded(px(3.))
                .text_size(px(14.))
                .text_color(rgb(color))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BLURPLE)).text_color(rgb(theme::WHITE)))
                .child(label)
        };

        ui::dialog_card(440.)
            .relative()
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header("Chi tiết nhắc hẹn", cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(div().flex().flex_col().gap(px(14.)).p(px(16.)).child(card).children(jump_row).child(buttons))
            .when(self.menu_open, |d| {
                // Lớp phủ trong suốt: bấm ra ngoài menu → đóng menu (QMenu tự đóng khi mất focus).
                d.child(
                    div().id("reminder-menu-backdrop").absolute().inset_0().occlude().on_click(cx.listener(
                        |this, _, _, cx| {
                            this.menu_open = false;
                            cx.notify();
                        },
                    )),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(16.))
                        .bottom(px(56.))
                        .min_w(px(170.))
                        .flex()
                        .flex_col()
                        .p(px(6.))
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_MENU))
                        .shadow_lg()
                        .occlude()
                        .child(
                            menu_item("reminder-menu-edit", "Chỉnh sửa", theme::TEXT)
                                .on_click(cx.listener(|this, _, _, cx| this.request(ReminderDetailEvent::Edit, cx))),
                        )
                        .child(menu_item("reminder-menu-delete", "Huỷ nhắc hẹn", theme::RED).on_click(
                            cx.listener(|this, _, _, cx| this.request(ReminderDetailEvent::Delete, cx)),
                        )),
                )
            })
    }
}

// ---------------------------------------------------------------------------- Confirm dialog

/// Người dùng bấm "Có" trong hộp xác nhận.
#[derive(Clone, Debug)]
pub struct Confirmed;

/// Hộp hỏi Có/Không (QMessageBox::question) — dùng cho xoá nhắc hẹn.
pub struct ConfirmDialog {
    focus_handle: FocusHandle,
    title: SharedString,
    text: SharedString,
}
impl ConfirmDialog {
    pub fn new(title: impl Into<SharedString>, text: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self { focus_handle: cx.focus_handle(), title: title.into(), text: text.into() }
    }
}
impl EventEmitter<AppEvent> for ConfirmDialog {}
impl EventEmitter<Confirmed> for ConfirmDialog {}
impl Focusable for ConfirmDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
impl Render for ConfirmDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui::dialog_card(380.)
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header(self.title.clone(), cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .p(px(16.))
                    .child(div().text_color(rgb(theme::TEXT)).line_clamp(4).child(self.text.clone()))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                ui::secondary_button("confirm-no", "Không")
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                            )
                            .child(ui::primary_button("confirm-yes", "Có").on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(Confirmed);
                                cx.emit(AppEvent::CloseModal);
                            }))),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------- Inbox dialog

/// Tab "Thông báo nhắc nhở" của Hộp thư đến (ui::inbox): nhắc hẹn mọi hội thoại; mỗi dòng xem/sửa/xoá.
pub struct RemindersPane {
    focus_handle: FocusHandle,
    /// Mọi kênh chat đang đăng nhập — nhắc hẹn gộp từ tất cả.
    clients: Vec<ZcaClient>,
    items: Vec<ReminderItem>,
    /// Dòng trạng thái (đang tải / rỗng / lỗi); None = ẩn.
    status: Option<SharedString>,
    /// Số thứ tự lần tải — bỏ qua kết quả của lần tải cũ về muộn.
    generation: u64,
}
impl EventEmitter<AppEvent> for RemindersPane {}
impl Focusable for RemindersPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
impl RemindersPane {
    pub fn new(clients: Vec<ZcaClient>, cx: &mut Context<Self>) -> Self {
        let mut this =
            Self { focus_handle: cx.focus_handle(), clients, items: Vec::new(), status: None, generation: 0 };
        this.reload(cx);
        this
    }

    fn client_for(&self, kind: AccountKind) -> Option<ZcaClient> {
        self.clients.iter().find(|c| c.kind() == kind).cloned()
    }

    /// Số nhắc hẹn đang hiển thị (đếm cho tab).
    pub fn count(&self) -> usize {
        self.items.len()
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.items.clear();
        self.status = Some("Đang tải nhắc hẹn…".into());
        self.generation += 1;
        let generation = self.generation;
        let clients = self.clients.clone();
        ui::api(
            cx,
            move || fetch_reminders(&clients),
            move |this, (items, errors), cx| {
                if this.generation != generation {
                    return;
                }
                let now_ms = Local::now().timestamp_millis();
                // Ưu tiên nhắc hẹn SẮP/CHƯA tới (như Discord "đã lên lịch"); vẫn hiện quá hạn gần đây.
                this.items = items.into_iter().filter(|item| item.start_time >= now_ms - 24 * 3600 * 1000).collect();
                this.status = match (this.items.is_empty(), errors.is_empty()) {
                    (true, true) => Some("Không có nhắc hẹn nào sắp tới.".into()),
                    (true, false) => Some(format!("Lỗi tải nhắc hẹn: {}", errors.join("; ")).into()),
                    _ => None,
                };
                cx.notify();
            },
        );
        cx.notify();
    }

    fn open_detail(&mut self, item: ReminderItem, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| ReminderDetailDialog::new(item.clone(), cx));
        cx.subscribe(&dialog, move |this, _, event: &ReminderDetailEvent, cx| match event {
            ReminderDetailEvent::Edit => this.edit_item(item.clone(), cx),
            ReminderDetailEvent::Delete => this.delete_item(item.clone(), cx),
        })
        .detach();
        // Tới tin gốc: MainWindow nhận JumpToMessage trực tiếp từ dialog chi tiết (mở hội thoại + cuộn
        // tới tin); ở đây chỉ đóng hộp thư đến để thấy tin.
        cx.subscribe(&dialog, |_, _, event: &AppEvent, cx| {
            if matches!(event, AppEvent::JumpToMessage(_)) {
                cx.emit(AppEvent::CloseModal);
            }
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    fn edit_item(&mut self, item: ReminderItem, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| {
            ReminderEditDialog::new(item.title.clone(), local_from_ms(item.start_time), item.repeat, true, cx)
        });
        cx.subscribe(&dialog, move |this, _, result: &ReminderEditResult, cx| {
            if result.title.is_empty() {
                return;
            }
            let Some(client) = this.client_for(item.kind) else { return };
            let (item, result) = (item.clone(), result.clone());
            ui::api(
                cx,
                move || {
                    client.edit_reminder(
                        &item.thread_id,
                        item.thread_type(),
                        &item.reminder_id,
                        &result.title,
                        &item.emoji,
                        result.start_time_ms,
                        result.repeat,
                    )
                },
                |this, result, cx| {
                    if result.is_ok() {
                        this.reload(cx);
                    }
                },
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    fn delete_item(&mut self, item: ReminderItem, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| ConfirmDialog {
            focus_handle: cx.focus_handle(),
            title: "Xoá nhắc hẹn".into(),
            text: format!("Xoá nhắc hẹn \"{}\"?", item.title).into(),
        });
        cx.subscribe(&dialog, move |this, _, _: &Confirmed, cx| {
            let Some(client) = this.client_for(item.kind) else { return };
            let item = item.clone();
            ui::api(
                cx,
                move || client.remove_reminder(&item.thread_id, item.thread_type(), &item.reminder_id),
                |this, result, cx| {
                    if result.is_ok() {
                        this.reload(cx);
                    }
                },
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    fn render_row(&self, ix: usize, item: &ReminderItem, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // Tiêu đề: bỏ tiền tố "Đặt lịch hẹn cho tin " cho gọn, rồi CẮT 1 DÒNG để không vỡ layout.
        const MARKER: &str = "Đặt lịch hẹn cho tin ";
        let mut title = item.title.as_str();
        if let Some(rest) = title.strip_prefix(MARKER) {
            title = rest.trim();
            title = title.strip_suffix('"').unwrap_or(title);
            title = title.strip_prefix('"').unwrap_or(title);
        }
        let title: SharedString = if title.is_empty() { "(không tiêu đề)".into() } else { title.to_string().into() };

        let mut meta = reminder_when_text(local_from_ms(item.start_time));
        if !item.thread_name.is_empty() {
            meta = format!("{} · {meta}", item.thread_name);
        }

        let icon_btn = |id: (&'static str, usize), glyph: &'static str, tooltip: &'static str| {
            div()
                .id(id)
                .flex_none()
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .text_size(px(14.))
                .text_color(rgb(theme::TEXT_MUTED))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)).text_color(rgb(theme::WHITE)))
                .child(glyph)
                .tooltip(ui::tip(tooltip))
        };
        let (view_item, edit_item, delete_item) = (item.clone(), item.clone(), item.clone());

        div()
            .id(("inbox-row", ix))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .min_h(px(54.))
            .px(px(12.))
            .py(px(10.))
            .rounded(px(8.))
            .bg(rgb(theme::BG_SIDEBAR))
            .hover(|s| s.bg(rgb(0x292b2f)))
            .child(
                div()
                    .flex_none()
                    .map(|mut d| {
                        d.style().align_self = Some(gpui::AlignSelf::FlexStart); // Qt::AlignTop
                        d
                    })
                    .text_size(px(20.))
                    .line_height(px(24.))
                    .child(if item.emoji.is_empty() { "⏰".to_string() } else { item.emoji.clone() }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .id(("inbox-row-title", ix))
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(title.clone())
                            .tooltip(ui::tip(title)),
                    )
                    .child(div().truncate().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(meta)),
            )
            .child(
                div()
                    .id(("inbox-row-view", ix))
                    .flex_none()
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(4.))
                    .bg(rgb(theme::GREY_BTN))
                    .text_size(px(13.))
                    .text_color(rgb(theme::WHITE))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::GREY_BTN_HOVER)))
                    .child("Chi tiết")
                    .on_click(cx.listener(move |this, _, _, cx| this.open_detail(view_item.clone(), cx))),
            )
            .child(
                icon_btn(("inbox-row-edit", ix), "✏", "Chỉnh sửa")
                    .on_click(cx.listener(move |this, _, _, cx| this.edit_item(edit_item.clone(), cx))),
            )
            .child(
                icon_btn(("inbox-row-del", ix), "✕", "Xoá")
                    .on_click(cx.listener(move |this, _, _, cx| this.delete_item(delete_item.clone(), cx))),
            )
    }
}

impl Render for RemindersPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> =
            self.items.iter().enumerate().map(|(ix, item)| self.render_row(ix, item, cx).into_any_element()).collect();
        div()
            .size_full()
            .flex()
            .flex_col()
            .when_some(self.status.clone(), |d, status| {
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_center()
                        .px(px(16.))
                        .py(px(24.))
                        .text_size(px(13.))
                        .text_color(rgb(theme::TEXT_DIM))
                        .child(status),
                )
            })
            .child(
                div()
                    .id("inbox-list")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .overflow_y_scroll()
                    .children(rows),
            )
    }
}
