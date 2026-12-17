// SPDX-License-Identifier: GPL-3.0-or-later
//
// Clipboard Manager — hộp thoại mở bằng phím tắt clipboard (mặc định Ctrl+Shift+V): xem / tìm / ghim / xoá nội dung đã copy và DÁN lại vào
// ô nhập tin. Phần "Cài đặt" (bánh răng): bật/tắt ghi, ghi cả ứng dụng khác, bỏ qua nội dung nhạy cảm,
// từ khoá loại trừ, thời gian tự xoá. Dữ liệu: crate::clip_history.
//
// Phím: gõ để tìm · ↑/↓ chọn · Enter dán · Esc đóng.

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, ScrollHandle, SharedString, Stateful,
    Window, div, prelude::*, px, rgb,
};

use crate::clip_history::{self, ClipHistory, Config, Entry, RETENTIONS};
use crate::theme;
use crate::ui::text_input::{InputEvent, NavKey, TextInput};
use crate::ui::{self, AppEvent, icons};

/// Người dùng chọn một mục để dán.
#[derive(Clone, Debug)]
pub struct ClipPaste(pub String);

pub struct ClipboardManager {
    hub: Option<Entity<ClipHistory>>,
    focus_handle: FocusHandle,
    search: Entity<TextInput>,
    words: Entity<TextInput>,
    pinned_only: bool,
    selected: usize,
    show_settings: bool,
    scroll: ScrollHandle,
}

impl EventEmitter<AppEvent> for ClipboardManager {}
impl EventEmitter<ClipPaste> for ClipboardManager {}

impl Focusable for ClipboardManager {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.read(cx).focus_handle(cx)
    }
}

impl ClipboardManager {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let hub = clip_history::hub(cx);
        if let Some(hub) = &hub {
            cx.observe(hub, |_, _, cx| cx.notify()).detach();
        }
        let search = cx.new(|cx| {
            let mut input = TextInput::new("Tìm trong nội dung đã copy…", cx);
            input.set_intercept_nav(true);
            input
        });
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => {
                this.selected = 0;
                this.scroll.scroll_to_item(0);
                cx.notify();
            }
            InputEvent::Nav(NavKey::Up) => this.move_selection(-1, cx),
            InputEvent::Nav(NavKey::Down) => this.move_selection(1, cx),
            // Ô tìm kiếm chặn điều hướng → Enter đến dưới dạng Nav(Tab).
            InputEvent::Nav(NavKey::Tab) | InputEvent::Submit => this.paste_selected(cx),
            InputEvent::Nav(NavKey::Escape) => cx.emit(AppEvent::CloseModal),
            _ => {}
        })
        .detach();
        let words_text = hub.as_ref().map(|h| h.read(cx).config().exclude_words.join(", ")).unwrap_or_default();
        let words = cx.new(|cx| TextInput::new("vd: mật khẩu, CMND, số tài khoản", cx).with_text(words_text));
        cx.subscribe(&words, |this, input, event: &InputEvent, cx| {
            if *event == InputEvent::Changed {
                let list: Vec<String> =
                    input.read(cx).text().split(',').map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect();
                this.update_config(cx, |c| c.exclude_words = list);
            }
        })
        .detach();
        ClipboardManager {
            hub,
            focus_handle: cx.focus_handle(),
            search,
            words,
            pinned_only: false,
            selected: 0,
            show_settings: false,
            scroll: ScrollHandle::new(),
        }
    }

    pub fn show_settings(&mut self, cx: &mut Context<Self>) {
        self.show_settings = true;
        cx.notify();
    }

    /// Mục đang hiện: ghim lên đầu, còn lại mới nhất trước; lọc theo từ khoá (không phân biệt dấu).
    fn visible(&self, cx: &App) -> Vec<Entry> {
        let Some(hub) = &self.hub else { return Vec::new() };
        let query = ui::fold_vn(self.search.read(cx).text().trim());
        let mut items: Vec<Entry> = hub
            .read(cx)
            .entries()
            .iter()
            .filter(|e| !self.pinned_only || e.pinned)
            .filter(|e| query.is_empty() || ui::fold_vn(&e.text).contains(&query))
            .cloned()
            .collect();
        items.sort_by_key(|e| (!e.pinned, std::cmp::Reverse(e.ts)));
        items
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.visible(cx).len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    fn paste_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.visible(cx).get(self.selected) {
            self.paste(entry.text.clone(), cx);
        }
    }

    fn paste(&mut self, text: String, cx: &mut Context<Self>) {
        // Phát kết quả TRƯỚC rồi mới đóng (đóng trước thì dialog bị huỷ, mất sự kiện).
        cx.emit(ClipPaste(text));
        cx.emit(AppEvent::CloseModal);
    }

    fn update_config(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Config)) {
        let Some(hub) = self.hub.clone() else { return };
        hub.update(cx, |h, cx| {
            let mut cfg = h.config().clone();
            f(&mut cfg);
            h.set_config(cfg, cx);
        });
    }

    fn render_row(&self, ix: usize, entry: &Entry, cx: &mut Context<Self>) -> Stateful<gpui::Div> {
        let (id, text) = (entry.id, entry.text.clone());
        let lines: Vec<&str> = entry.text.trim().lines().collect();
        let mut preview = lines.iter().take(3).map(|l| ui::ellipsize(l.trim_end(), 160)).collect::<Vec<_>>().join("\n");
        if lines.len() > 3 {
            preview.push_str("\n…");
        }
        let chars = entry.text.chars().count();
        let meta = format!(
            "{} · {} · {} ký tự",
            time_ago(entry.ts),
            if entry.external { "Ứng dụng khác" } else { "Zacord" },
            chars
        );
        let selected = ix == self.selected;
        let hub = self.hub.clone();
        let hub2 = self.hub.clone();
        div()
            .id(("clip-row", id as usize))
            .group("clip-row")
            .flex()
            .flex_none()
            .items_start()
            .gap(px(10.))
            .px(px(12.))
            .py(px(9.))
            .rounded(px(6.))
            .cursor_pointer()
            .bg(rgb(if selected { theme::BG_HOVER } else { theme::BG_SIDEBAR }))
            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .whitespace_normal()
                            .child(SharedString::from(preview)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(11.5))
                            .text_color(rgb(theme::TEXT_DIM))
                            .when(entry.pinned, |d| d.child(icons::icon("pin", 12.0, theme::YELLOW)))
                            .child(SharedString::from(meta)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap(px(2.))
                    .child(
                        ui::icon_button_colored(
                            ("clip-pin", id as usize),
                            "pin",
                            if entry.pinned { theme::YELLOW } else { theme::TEXT_MUTED },
                            if entry.pinned { "Bỏ ghim" } else { "Ghim — giữ lâu dài, không bị tự xoá" },
                        )
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            if let Some(h) = &hub {
                                h.update(cx, |h, cx| h.toggle_pin(id, cx));
                            }
                        }),
                    )
                    .child(ui::icon_button(("clip-del", id as usize), "trash", "Xoá khỏi lịch sử").on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if let Some(h) = &hub2 {
                            h.update(cx, |h, cx| h.remove(id, cx));
                        }
                    })),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.paste(text.clone(), cx)))
    }

    fn render_settings(&self, cfg: &Config, cx: &mut Context<Self>) -> gpui::Div {
        let mut retention = div().flex().flex_wrap().gap(px(6.));
        for &(hours, label) in RETENTIONS {
            let active = cfg.retention_hours == hours;
            retention = retention.child(
                div()
                    .id(("clip-ret", hours as usize))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(12.))
                    .text_size(px(12.))
                    .cursor_pointer()
                    .bg(rgb(if active { theme::BLURPLE } else { theme::BG_RAIL }))
                    .text_color(rgb(if active { theme::WHITE } else { theme::TEXT_MUTED }))
                    .hover(|s| s.text_color(rgb(theme::WHITE)))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.update_config(cx, |c| c.retention_hours = hours))),
            );
        }
        let title = |t: &'static str| div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_MUTED)).child(t);
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .px(px(16.))
            .py(px(12.))
            .border_t_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::BG_SIDEBAR))
            .child(
                checkbox("clip-enabled", "Ghi lịch sử clipboard", None, cfg.enabled)
                    .on_click(cx.listener(|this, _, _, cx| this.update_config(cx, |c| c.enabled = !c.enabled))),
            )
            .child(
                checkbox(
                    "clip-external",
                    "Ghi cả nội dung copy từ ứng dụng khác",
                    Some("Trình duyệt, trình soạn thảo, terminal… (X11)"),
                    cfg.external,
                )
                .on_click(cx.listener(|this, _, _, cx| this.update_config(cx, |c| c.external = !c.external))),
            )
            .child(
                checkbox(
                    "clip-sensitive",
                    "Bỏ qua nội dung nhạy cảm",
                    Some("Mã OTP, mật khẩu, số thẻ, token / API key, khoá bí mật, mục từ trình quản lý mật khẩu"),
                    cfg.skip_sensitive,
                )
                .on_click(cx.listener(|this, _, _, cx| this.update_config(cx, |c| c.skip_sensitive = !c.skip_sensitive))),
            )
            .child(
                checkbox(
                    "clip-hotkey",
                    format!("{} ở ứng dụng khác mở popup clipboard tại con trỏ chuột", crate::clip_hotkey::label(&cfg.hotkey)),
                    Some("Gõ để tìm, chọn bằng ↑/↓ + Enter (hoặc phím 1–9) → dán vào ứng dụng đang dùng. Đổi phím tắt \
                          trong Cài đặt → Tiện ích."),
                    cfg.global_hotkey,
                )
                .on_click(cx.listener(|this, _, _, cx| this.update_config(cx, |c| c.global_hotkey = !c.global_hotkey))),
            )
            .child(title("Bỏ qua nếu chứa từ khoá (phân tách bằng dấu phẩy)"))
            .child(ui::input_box(&self.words))
            .child(title("Tự động xoá sau (mục đã ghim được giữ lâu dài)"))
            .child(retention)
            .child(
                div().flex().child(
                    ui::danger_button("clip-clear", "Xoá lịch sử (giữ mục đã ghim)").on_click(cx.listener(|this, _, _, cx| {
                        if let Some(h) = this.hub.clone() {
                            h.update(cx, |h, cx| h.clear_unpinned(cx));
                        }
                    })),
                ),
            )
    }
}

impl Render for ClipboardManager {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.visible(cx);
        if self.selected >= items.len() {
            self.selected = items.len().saturating_sub(1);
        }
        let (total, pinned, cfg, skipped) = match &self.hub {
            Some(h) => {
                let h = h.read(cx);
                (h.entries().len(), h.entries().iter().filter(|e| e.pinned).count(), h.config().clone(), h.last_skipped.clone())
            }
            None => (0, 0, Config::default(), None),
        };

        let tab = |id: &'static str, label: String, active: bool| {
            div()
                .id(id)
                .px(px(10.))
                .py(px(4.))
                .rounded(px(4.))
                .text_size(px(13.))
                .cursor_pointer()
                .bg(rgb(if active { theme::BG_HOVER } else { theme::BG_CHAT }))
                .text_color(rgb(if active { theme::WHITE } else { theme::TEXT_MUTED }))
                .hover(|s| s.text_color(rgb(theme::WHITE)))
                .child(label)
        };
        let tabs = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .px(px(12.))
            .pt(px(8.))
            .child(tab("clip-all", format!("Tất cả ({total})"), !self.pinned_only).on_click(cx.listener(|this, _, _, cx| {
                this.pinned_only = false;
                this.selected = 0;
                cx.notify();
            })))
            .child(tab("clip-pinned", format!("Đã ghim ({pinned})"), self.pinned_only).on_click(cx.listener(|this, _, _, cx| {
                this.pinned_only = true;
                this.selected = 0;
                cx.notify();
            })))
            .child(div().flex_1())
            .when(!cfg.enabled, |d| d.child(ui::badge("Đang tắt ghi", theme::BG_RAIL, theme::YELLOW)));

        let mut list = div()
            .id("clip-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .gap(px(4.))
            .p(px(10.));
        if items.is_empty() {
            let loading = self.hub.as_ref().is_some_and(|h| !h.read(cx).is_loaded());
            let empty = if loading {
                "Đang tải lịch sử…"
            } else if total == 0 {
                "Chưa có nội dung nào. Bôi đen chữ trong tin nhắn rồi nhấn Ctrl+Shift+C, hoặc copy ở bất kỳ ứng dụng nào."
            } else {
                "Không có mục phù hợp."
            };
            list = list.child(div().p(px(16.)).text_color(rgb(theme::TEXT_DIM)).whitespace_normal().child(empty));
        }
        for (ix, entry) in items.iter().enumerate() {
            list = list.child(self.render_row(ix, entry, cx));
        }

        let footer = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .py(px(10.))
            .border_t_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(rgb(theme::TEXT_DIM))
                    .child(SharedString::from(match &skipped {
                        Some(reason) => format!("Lần gần nhất đã bỏ qua: {reason}"),
                        None => "↑↓ chọn · Enter dán vào ô nhập · Esc đóng".to_string(),
                    })),
            )
            .child(
                ui::icon_button_colored(
                    "clip-settings",
                    "gear",
                    if self.show_settings { theme::WHITE } else { theme::TEXT_MUTED },
                    "Cài đặt Clipboard",
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_settings = !this.show_settings;
                    cx.notify();
                })),
            )
            .child(if items.is_empty() {
                ui::disabled_button("clip-paste", "Dán")
            } else {
                ui::primary_button("clip-paste", "Dán").on_click(cx.listener(|this, _, _, cx| this.paste_selected(cx)))
            });

        ui::dialog_card(560.)
            .h(px(620.))
            .bg(rgb(theme::BG_CHAT))
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header("Clipboard", cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(div().flex_none().px(px(12.)).pt(px(10.)).child(ui::input_box(&self.search)))
            .child(tabs)
            .child(list)
            .when(self.show_settings, |d| d.child(self.render_settings(&cfg, cx)))
            .child(footer)
    }
}

pub(crate) fn checkbox(
    id: &'static str,
    label: impl Into<SharedString>,
    hint: Option<&'static str>,
    checked: bool,
) -> Stateful<gpui::Div> {
    let label: SharedString = label.into();
    div()
        .id(id)
        .flex()
        .items_start()
        .gap(px(10.))
        .cursor_pointer()
        .child(
            div()
                .mt(px(1.))
                .size(px(18.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .border_1()
                .map(|d| {
                    if checked {
                        d.bg(rgb(theme::BLURPLE)).border_color(rgb(theme::BLURPLE)).child(icons::icon("check", 14.0, theme::WHITE))
                    } else {
                        d.border_color(rgb(theme::TEXT_FAINT))
                    }
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_size(px(13.5)).text_color(rgb(theme::TEXT)).child(label))
                .when_some(hint, |d, h| d.child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(h))),
        )
}

fn time_ago(ts_ms: i64) -> String {
    let secs = (chrono::Utc::now().timestamp_millis() - ts_ms).max(0) / 1000;
    match secs {
        0..=59 => "vừa xong".into(),
        60..=3599 => format!("{} phút trước", secs / 60),
        3600..=86_399 => format!("{} giờ trước", secs / 3600),
        _ => {
            use chrono::TimeZone;
            chrono::Local
                .timestamp_millis_opt(ts_ms)
                .single()
                .map(|t| t.format("%d/%m/%Y %H:%M").to_string())
                .unwrap_or_default()
        }
    }
}
