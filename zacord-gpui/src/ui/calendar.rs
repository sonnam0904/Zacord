// SPDX-License-Identifier: GPL-3.0-or-later
//
// Lịch (nút "Lịch" trên thanh tiêu đề, sau "Ví QR"): lịch tháng hiển thị CẢ dương lịch và âm lịch
// (crate::lunar), ngày lễ, và các CUỘC HẸN (nhắc hẹn Zalo — GET /reminders/inbox, gom mọi hội thoại):
//   * Mỗi ô ngày: ngày dương, ngày âm (mùng 1 hiện "1/tháng"), số cuộc hẹn trong ngày.
//   * Nhắc hẹn lặp (hằng ngày / tuần / tháng) được trải ra đúng các ngày lặp trong tháng đang xem.
//   * Bảng bên phải: chi tiết ngày đang chọn (âm lịch, can chi, ngày lễ) + danh sách cuộc hẹn của ngày đó
//     — xem chi tiết (tới tin gốc), sửa, xoá, và TẠO cuộc hẹn mới cho ngày đó (nút "+ Tạo cuộc hẹn",
//     nhấp đúp ô ngày, hoặc Enter) — chọn hội thoại ngay trong dialog tạo.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window, div, prelude::*, px,
    rgb,
};

use crate::bridge::{AccountKind, ZcaClient, jstr};
use crate::lunar;
use crate::theme;
use crate::ui::reminders::{
    ConfirmDialog, Confirmed, ReminderDetailDialog, ReminderDetailEvent, ReminderEditDialog, ReminderEditResult,
    ReminderItem, display_title, local_from_ms, repeat_text,
};
use crate::ui::{self, AccountRef, AppEvent};

const WEEKDAYS: [&str; 7] = ["T2", "T3", "T4", "T5", "T6", "T7", "CN"];
const CELL_W: f32 = 74.;
const CELL_H: f32 = 64.;

pub struct CalendarDialog {
    focus_handle: FocusHandle,
    /// Mọi kênh chat đang đăng nhập: cuộc hẹn gộp từ tất cả; hội thoại của tất cả để chọn khi tạo mới.
    accounts: Vec<AccountRef>,
    /// Hội thoại đang mở lúc bật Lịch (chọn sẵn khi tạo cuộc hẹn).
    current_thread: String,
    /// Ngày 1 của tháng đang xem.
    month: NaiveDate,
    selected: NaiveDate,
    items: Vec<ReminderItem>,
    loading: bool,
    error: Option<SharedString>,
    generation: u64,
}

impl EventEmitter<AppEvent> for CalendarDialog {}
impl Focusable for CalendarDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn first_of_month(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap_or(d)
}

fn add_months(d: NaiveDate, n: i32) -> NaiveDate {
    let total = d.year() * 12 + d.month0() as i32 + n;
    NaiveDate::from_ymd_opt(total.div_euclid(12), total.rem_euclid(12) as u32 + 1, 1).unwrap_or(d)
}

/// Ô đầu tiên của lưới tháng (Thứ Hai trước / bằng ngày 1).
fn grid_start(month: NaiveDate) -> NaiveDate {
    month - Duration::days(month.weekday().num_days_from_monday() as i64)
}

fn weekday_long(d: NaiveDate) -> &'static str {
    ["Thứ Hai", "Thứ Ba", "Thứ Tư", "Thứ Năm", "Thứ Sáu", "Thứ Bảy", "Chủ Nhật"][d.weekday().num_days_from_monday() as usize]
}

/// Nhắc hẹn có diễn ra vào ngày `day` không (tính cả lặp lại).
fn occurs_on(item: &ReminderItem, day: NaiveDate) -> bool {
    let start = local_from_ms(item.start_time).date_naive();
    if day < start {
        return false;
    }
    match item.repeat {
        1 => true,
        2 => day.weekday() == start.weekday(),
        3 => day.day() == start.day(),
        _ => day == start,
    }
}

/// Thời điểm mặc định cho cuộc hẹn mới của ngày `day`: hôm nay → đầu giờ kế tiếp (nếu còn trong ngày,
/// không thì +1 giờ); ngày khác → 09:00.
fn default_start(day: NaiveDate, now: DateTime<Local>) -> DateTime<Local> {
    let naive = if day == now.date_naive() {
        match now.hour() {
            23 => return now + Duration::hours(1),
            h => day.and_hms_opt(h + 1, 0, 0),
        }
    } else {
        day.and_hms_opt(9, 0, 0)
    };
    naive.and_then(|n| Local.from_local_datetime(&n).earliest()).unwrap_or(now)
}

/// Giờ (phút trong ngày) của nhắc hẹn — để sắp xếp trong ngày.
fn minute_of_day(item: &ReminderItem) -> u32 {
    let t = local_from_ms(item.start_time);
    t.hour() * 60 + t.minute()
}

impl CalendarDialog {
    pub fn new(
        accounts: Vec<AccountRef>,
        current_thread: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let today = Local::now().date_naive();
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            accounts,
            current_thread,
            month: first_of_month(today),
            selected: today,
            items: Vec::new(),
            loading: true,
            error: None,
            generation: 0,
        };
        this.reload(cx);
        this
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.generation += 1;
        let generation = self.generation;
        let clients: Vec<ZcaClient> = self.accounts.iter().map(|a| a.client.clone()).collect();
        ui::api(
            cx,
            move || crate::ui::reminders::fetch_reminders(&clients),
            move |this, (items, errors), cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                this.items = items;
                this.error = (!errors.is_empty()).then(|| format!("Lỗi tải cuộc hẹn: {}", errors.join("; ")).into());
                cx.notify();
            },
        );
        cx.notify();
    }

    fn client_for(&self, kind: AccountKind) -> Option<ZcaClient> {
        self.accounts.iter().find(|a| a.kind == kind).map(|a| a.client.clone())
    }

    fn items_on(&self, day: NaiveDate) -> Vec<&ReminderItem> {
        let mut v: Vec<&ReminderItem> = self.items.iter().filter(|i| occurs_on(i, day)).collect();
        v.sort_by_key(|i| minute_of_day(i));
        v
    }

    fn go_month(&mut self, n: i32, cx: &mut Context<Self>) {
        self.month = add_months(self.month, n);
        // Giữ ngày đang chọn trong tháng mới (cùng số ngày nếu có).
        let day = self.selected.day().min(28);
        self.selected = self.month.with_day(day).unwrap_or(self.month);
        cx.notify();
    }

    fn go_today(&mut self, cx: &mut Context<Self>) {
        let today = Local::now().date_naive();
        self.month = first_of_month(today);
        self.selected = today;
        cx.notify();
    }

    fn select(&mut self, day: NaiveDate, cx: &mut Context<Self>) {
        self.selected = day;
        if first_of_month(day) != self.month {
            self.month = first_of_month(day);
        }
        cx.notify();
    }

    fn open_detail(&mut self, item: ReminderItem, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| ReminderDetailDialog::new(item.clone(), cx));
        cx.subscribe(&dialog, move |this, _, event: &ReminderDetailEvent, cx| match event {
            ReminderDetailEvent::Edit => this.edit_item(item.clone(), cx),
            ReminderDetailEvent::Delete => this.delete_item(item.clone(), cx),
        })
        .detach();
        // Tới tin gốc: MainWindow mở hội thoại; đóng Lịch để thấy tin.
        cx.subscribe(&dialog, |_, _, event: &AppEvent, cx| {
            if matches!(event, AppEvent::JumpToMessage(_)) {
                cx.emit(AppEvent::CloseModal);
            }
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Tạo cuộc hẹn mới cho ngày đang chọn: dialog nhắc hẹn kèm ô chọn hội thoại.
    fn new_item(&mut self, cx: &mut Context<Self>) {
        let threads: Vec<_> = self.accounts.iter().flat_map(|a| a.conv_list.read(cx).conv_catalog()).collect();
        if threads.is_empty() {
            self.error = Some("Chưa có hội thoại nào để đặt cuộc hẹn.".into());
            cx.notify();
            return;
        }
        let start = default_start(self.selected, Local::now());
        let current = self.current_thread.clone();
        let dialog = cx.new(|cx| {
            ReminderEditDialog::new(String::new(), start, 0, false, cx).with_threads(threads, Some(current.as_str()))
        });
        cx.subscribe(&dialog, |this, _, result: &ReminderEditResult, cx| {
            let Some(thread) = result.thread.clone() else { return };
            if result.title.is_empty() {
                return;
            }
            let Some(client) = this.client_for(thread.kind) else { return };
            let result = result.clone();
            // Lotus: lịch hẹn được tạo bằng cách nhắn Lota (trợ lý nhắc lịch) — chờ bot trả lời vài giây.
            if thread.kind == AccountKind::Lotus {
                this.error = Some("Đang nhờ Lota (trợ lý nhắc lịch của Lotus) tạo lịch hẹn…".into());
                cx.notify();
            }
            ui::api(
                cx,
                {
                    let (thread, result) = (thread.clone(), result.clone());
                    move || {
                        client.create_reminder(
                            &thread.id,
                            thread.ty,
                            &result.title,
                            "⏰",
                            result.start_time_ms,
                            result.repeat,
                        )
                    }
                },
                move |this, res, cx| match res {
                    Ok(res) => {
                        cx.emit(AppEvent::FlyTo(super::FlyTarget::Calendar));
                        // Hiện ngay (board của Zalo có thể trễ), rồi nạp lại để khớp server.
                        let rid = res.get("data").map(|d| jstr(d, "reminderId")).unwrap_or_default();
                        if !rid.is_empty() && !this.items.iter().any(|i| i.reminder_id == rid) {
                            this.items.push(ReminderItem {
                                reminder_id: rid,
                                thread_id: thread.id.clone(),
                                r#type: thread.ty.as_str().to_string(),
                                title: result.title.clone(),
                                emoji: "⏰".into(),
                                creator_id: String::new(),
                                thread_name: thread.title.clone(),
                                start_time: result.start_time_ms,
                                repeat: result.repeat,
                                kind: thread.kind,
                            });
                        }
                        this.error = None;
                        this.select(local_from_ms(result.start_time_ms).date_naive(), cx);
                        ui::after(cx, std::time::Duration::from_millis(1500), |this, cx| this.reload(cx));
                    }
                    Err(err) => {
                        this.error = Some(format!("Lỗi tạo cuộc hẹn: {}", err.message).into());
                        cx.notify();
                    }
                },
            );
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
        let text = format!("Xoá cuộc hẹn \"{}\"?", display_title(&item.title));
        let dialog = cx.new(|cx| ConfirmDialog::new("Xoá cuộc hẹn", text, cx));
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

    // ------------------------------------------------------------------ render

    fn render_cell(&self, day: NaiveDate, today: NaiveDate, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let in_month = day.month() == self.month.month() && day.year() == self.month.year();
        let selected = day == self.selected;
        let is_today = day == today;
        let sunday = day.weekday().num_days_from_monday() == 6;
        let lunar = lunar::solar_to_lunar(day.day(), day.month(), day.year());
        let festival = lunar::lunar_festival(lunar).or_else(|| lunar::solar_festival(day.day(), day.month()));
        let count = self.items_on(day).len();
        let lunar_text = if lunar.day == 1 {
            format!("1/{}{}", lunar.month, if lunar.leap { "N" } else { "" })
        } else {
            lunar.day.to_string()
        };
        let solar_color = match (in_month, sunday) {
            (false, _) => theme::TEXT_DISABLED,
            (true, true) => 0xf47c7c,
            (true, false) => theme::TEXT_BRIGHT,
        };
        let lunar_color = if !in_month {
            theme::TEXT_DISABLED
        } else if lunar.day == 1 || lunar.day == 15 {
            theme::YELLOW
        } else {
            theme::TEXT_DIM
        };
        let tip = {
            let mut t = format!(
                "{}, {} · Âm lịch {}/{}{} năm {}",
                weekday_long(day),
                day.format("%d/%m/%Y"),
                lunar.day,
                lunar.month,
                if lunar.leap { " (nhuận)" } else { "" },
                lunar::year_can_chi(lunar.year)
            );
            if let Some(f) = festival {
                t.push_str(&format!(" · {f}"));
            }
            if count > 0 {
                t.push_str(&format!(" · {count} cuộc hẹn"));
            }
            t.push_str(" · Nhấp đúp để tạo cuộc hẹn");
            t
        };
        div()
            .id(SharedString::from(format!("cal-{day}")))
            .w(px(CELL_W))
            .h(px(CELL_H))
            .flex_none()
            .flex()
            .flex_col()
            .justify_between()
            .p(px(6.))
            .rounded(px(8.))
            .cursor_pointer()
            .border_1()
            .border_color(rgb(if is_today { theme::BLURPLE } else { theme::BG_SIDEBAR }))
            .bg(rgb(if selected { theme::BG_SELECTED } else { theme::BG_SIDEBAR }))
            .when(!selected, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(17.))
                            .font_weight(if is_today { FontWeight::BOLD } else { FontWeight::SEMIBOLD })
                            .text_color(rgb(if is_today { theme::BLURPLE } else { solar_color }))
                            .child(day.day().to_string()),
                    )
                    .when(count > 0, |d| {
                        d.child(
                            div()
                                .min_w(px(18.))
                                .h(px(18.))
                                .px(px(5.))
                                .rounded(px(9.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(rgb(if in_month { theme::BLURPLE } else { theme::GREY_BTN }))
                                .text_size(px(11.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::WHITE))
                                .child(count.to_string()),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
                    .child(div().text_size(px(11.5)).text_color(rgb(lunar_color)).child(lunar_text))
                    .when(festival.is_some() && in_month, |d| {
                        d.child(div().size(px(6.)).rounded(px(3.)).bg(rgb(0xf47c7c)))
                    }),
            )
            .tooltip(ui::tip(tip))
            .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                this.select(day, cx);
                // Nhấp đúp ô ngày → tạo cuộc hẹn cho ngày đó.
                if ev.click_count() >= 2 {
                    this.new_item(cx);
                }
            }))
    }

    fn render_month(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let today = Local::now().date_naive();
        let start = grid_start(self.month);
        let mid = lunar::solar_to_lunar(15, self.month.month(), self.month.year());
        let first = lunar::solar_to_lunar(1, self.month.month(), self.month.year());
        let last_day = add_months(self.month, 1) - Duration::days(1);
        let last = lunar::solar_to_lunar(last_day.day(), last_day.month(), last_day.year());
        let lunar_label = if first.month == last.month {
            format!("Tháng {} âm lịch · Năm {}", lunar::month_name(first.month), lunar::year_can_chi(mid.year))
        } else {
            format!(
                "Tháng {}–{} âm lịch · Năm {}",
                lunar::month_name(first.month),
                lunar::month_name(last.month),
                lunar::year_can_chi(mid.year)
            )
        };
        let month_total = self
            .items
            .iter()
            .map(|i| {
                (0..last_day.day()).filter(|d| occurs_on(i, self.month + Duration::days(*d as i64))).count()
            })
            .sum::<usize>();

        let nav_btn = |id: &'static str, glyph: &'static str, tip: &'static str| {
            div()
                .id(id)
                .size(px(30.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .text_size(px(16.))
                .text_color(rgb(theme::TEXT_MUTED))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)).text_color(rgb(theme::WHITE)))
                .child(glyph)
                .tooltip(ui::tip(tip))
        };

        let mut grid = div().flex().flex_col().gap(px(4.));
        grid = grid.child(div().flex().gap(px(4.)).children(WEEKDAYS.iter().enumerate().map(|(i, w)| {
            div()
                .w(px(CELL_W))
                .flex_none()
                .text_center()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(if i == 6 { 0xf47c7c } else { theme::TEXT_DIM }))
                .child(*w)
        })));
        for week in 0..6 {
            let mut row = div().flex().gap(px(4.));
            for d in 0..7 {
                let day = start + Duration::days(week * 7 + d);
                row = row.child(self.render_cell(day, today, cx));
            }
            grid = grid.child(row);
        }

        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .p(px(16.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        nav_btn("cal-prev", "‹", "Tháng trước")
                            .on_click(cx.listener(|this, _, _, cx| this.go_month(-1, cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w(px(200.))
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(format!("Tháng {}, {}", self.month.month(), self.month.year())),
                            )
                            .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(lunar_label)),
                    )
                    .child(
                        nav_btn("cal-next", "›", "Tháng sau").on_click(cx.listener(|this, _, _, cx| this.go_month(1, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        ui::secondary_button("cal-today", "Hôm nay")
                            .on_click(cx.listener(|this, _, _, cx| this.go_today(cx))),
                    ),
            )
            .child(grid)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(rgb(theme::TEXT_DIM))
                    .child(div().size(px(10.)).rounded(px(5.)).bg(rgb(theme::BLURPLE)))
                    .child(if self.loading && self.items.is_empty() {
                        "Đang tải cuộc hẹn…".to_string()
                    } else {
                        format!("Tháng này có {month_total} cuộc hẹn")
                    })
                    .child(div().ml(px(10.)).size(px(6.)).rounded(px(3.)).bg(rgb(0xf47c7c)))
                    .child("Ngày lễ"),
            )
    }

    fn render_day_panel(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let day = self.selected;
        let lunar = lunar::solar_to_lunar(day.day(), day.month(), day.year());
        let festivals: Vec<&str> =
            [lunar::lunar_festival(lunar), lunar::solar_festival(day.day(), day.month())].into_iter().flatten().collect();
        let items: Vec<ReminderItem> = self.items_on(day).into_iter().cloned().collect();

        let mut list = div().id("cal-day-list").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(4.));
        if let Some(err) = &self.error {
            list = list.child(div().p(px(8.)).text_size(px(13.)).text_color(rgb(theme::RED)).child(err.clone()));
        } else if self.loading && self.items.is_empty() {
            list = list.child(div().p(px(8.)).text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child("Đang tải…"));
        } else if items.is_empty() {
            list = list.child(
                div()
                    .p(px(8.))
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_DIM))
                    .child("Không có cuộc hẹn nào trong ngày. Bấm “+ Tạo cuộc hẹn” để thêm."),
            );
        }
        for (ix, item) in items.into_iter().enumerate() {
            let time = local_from_ms(item.start_time).format("%H:%M").to_string();
            let mut meta = repeat_text(item.repeat);
            if !item.thread_name.is_empty() {
                meta = format!("{} · {meta}", item.thread_name);
            }
            // Gộp nhiều kênh chat → ghi kênh của cuộc hẹn.
            if self.accounts.len() > 1 {
                meta = format!("{} · {meta}", item.kind.service_name());
            }
            let title: SharedString = display_title(&item.title).into();
            let (view, edit, del) = (item.clone(), item.clone(), item.clone());
            let small_btn = |id: (&'static str, usize), glyph: &'static str, tip: &'static str| {
                div()
                    .id(id)
                    .flex_none()
                    .size(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)).text_color(rgb(theme::WHITE)))
                    .child(glyph)
                    .tooltip(ui::tip(tip))
            };
            list = list.child(
                div()
                    .id(("cal-item", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_detail(view.clone(), cx)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(46.))
                            .text_size(px(14.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::BLURPLE))
                            .child(time),
                    )
                    .child(div().flex_none().text_size(px(18.)).child(if item.emoji.is_empty() {
                        "⏰".to_string()
                    } else {
                        item.emoji.clone()
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(title),
                            )
                            .child(div().truncate().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(meta)),
                    )
                    .child(small_btn(("cal-edit", ix), "✏", "Chỉnh sửa").on_click(cx.listener(
                        move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.edit_item(edit.clone(), cx)
                        },
                    )))
                    .child(small_btn(("cal-del", ix), "✕", "Xoá").on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.delete_item(del.clone(), cx)
                    }))),
            );
        }
        let count = self.items_on(day).len();

        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(16.))
            .border_l_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .flex_none()
                            .w(px(64.))
                            .h(px(64.))
                            .rounded(px(10.))
                            .bg(rgb(theme::BLURPLE))
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_size(px(26.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme::WHITE))
                                    .child(day.day().to_string()),
                            )
                            .child(div().text_size(px(10.5)).text_color(rgb(0xe3e5ff)).child(format!("Tháng {}", day.month()))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(format!("{}, {}", weekday_long(day), day.format("%d/%m/%Y"))),
                            )
                            .child(div().text_size(px(12.5)).text_color(rgb(theme::TEXT_MUTED)).child(format!(
                                "Âm lịch: ngày {} tháng {}{} năm {}",
                                lunar.day,
                                lunar::month_name(lunar.month),
                                if lunar.leap { " (nhuận)" } else { "" },
                                lunar::year_can_chi(lunar.year)
                            )))
                            .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(format!(
                                "Ngày {}",
                                lunar::day_can_chi(day.day(), day.month(), day.year())
                            )))
                            .when(!festivals.is_empty(), |d| {
                                d.child(
                                    div().text_size(px(12.5)).text_color(rgb(0xf47c7c)).child(festivals.join(" · ")),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pt(px(4.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_DIM))
                            .child(format!("CUỘC HẸN TRONG NGÀY — {count}")),
                    )
                    .child(
                        div()
                            .id("cal-reload")
                            .text_size(px(12.))
                            .text_color(rgb(theme::LINK))
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .child(if self.loading { "Đang tải…" } else { "Tải lại" })
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            )
            .child(list)
            .child(
                div().flex_none().flex().child(
                    ui::primary_button("cal-new", "+ Tạo cuộc hẹn")
                        .flex_1()
                        .justify_center()
                        .tooltip(ui::tip("Tạo cuộc hẹn cho ngày đang chọn (Enter)"))
                        .on_click(cx.listener(|this, _, _, cx| this.new_item(cx))),
                ),
            )
    }
}

impl Render for CalendarDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let month = self.render_month(cx);
        let panel = self.render_day_panel(cx);
        ui::dialog_card(CELL_W * 7. + 4. * 6. + 32. + 380.)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                let step = match ev.keystroke.key.as_str() {
                    "left" => -1,
                    "right" => 1,
                    "up" => -7,
                    "down" => 7,
                    "pageup" => {
                        this.go_month(-1, cx);
                        return;
                    }
                    "pagedown" => {
                        this.go_month(1, cx);
                        return;
                    }
                    "enter" => {
                        this.new_item(cx);
                        return;
                    }
                    "escape" => {
                        cx.emit(AppEvent::CloseModal);
                        return;
                    }
                    _ => return,
                };
                let day = this.selected + Duration::days(step);
                this.select(day, cx);
            }))
            .child(ui::dialog_header("Lịch", cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(div().flex().h(px(560.)).child(month).child(panel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(start: NaiveDate, repeat: i32) -> ReminderItem {
        let ms = Local
            .from_local_datetime(&start.and_hms_opt(9, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        ReminderItem {
            reminder_id: "1".into(),
            thread_id: "t".into(),
            r#type: "user".into(),
            title: "x".into(),
            emoji: String::new(),
            creator_id: String::new(),
            thread_name: String::new(),
            kind: Default::default(),
            start_time: ms,
            repeat,
        }
    }
    use chrono::TimeZone;

    #[test]
    fn repeats() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        let start = d(2026, 11, 3); // Thứ Ba
        assert!(occurs_on(&item(start, 0), start));
        assert!(!occurs_on(&item(start, 0), d(2026, 11, 4)));
        assert!(occurs_on(&item(start, 1), d(2026, 12, 25)));
        assert!(!occurs_on(&item(start, 1), d(2026, 11, 2)));
        assert!(occurs_on(&item(start, 2), d(2026, 11, 10)));
        assert!(!occurs_on(&item(start, 2), d(2026, 11, 11)));
        assert!(occurs_on(&item(start, 3), d(2027, 1, 3)));
        assert!(!occurs_on(&item(start, 3), d(2027, 1, 4)));
    }

    #[test]
    fn default_start_time() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        let at = |day: NaiveDate, h, mi| Local.from_local_datetime(&day.and_hms_opt(h, mi, 0).unwrap()).single().unwrap();
        let today = d(2026, 12, 1);
        assert_eq!(default_start(today, at(today, 10, 20)), at(today, 11, 0));
        assert_eq!(default_start(today, at(today, 23, 30)), at(d(2026, 12, 2), 0, 30));
        assert_eq!(default_start(d(2026, 12, 7), at(today, 10, 20)), at(d(2026, 12, 7), 9, 0));
    }

    #[test]
    fn month_math() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        assert_eq!(add_months(d(2026, 12, 1), 1), d(2027, 1, 1));
        assert_eq!(add_months(d(2026, 1, 1), -1), d(2025, 12, 1));
        assert_eq!(grid_start(d(2026, 11, 1)), d(2026, 10, 26)); // 1/11/2026 là Chủ Nhật
    }
}
