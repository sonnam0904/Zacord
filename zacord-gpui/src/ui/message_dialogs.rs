// SPDX-License-Identifier: GPL-3.0-or-later
//
// Các dialog nhỏ của khu chat (bản Qt dựng inline trong MessageView.cpp):
//   - MessageDetailsDialog: popup "Chi tiết tin nhắn" kiểu Discord (nhãn mờ in hoa + giá trị).
//   - PickListDialog: danh sách đa chọn (checkbox) nạp bất đồng bộ — dùng cho "Chuyển tiếp tin nhắn"
//     (chọn hội thoại) và "Thêm thành viên nhóm" (chọn bạn bè).
//   - PromptDialog: hỏi một dòng chữ (biệt danh, ghi chú…) → phát `PromptResult`.
//   - ConfirmDialog: hỏi xác nhận một hành động (xoá bạn, chặn…) → phát `Confirmed`.

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window, div,
    prelude::*, px, rgb,
};

use crate::bridge::ThreadType;
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AppEvent, icons, images};

// ---- Chi tiết tin nhắn -----------------------------------------------------------------

/// Một trường: (nhãn, giá trị, dùng font mono?). Trường có giá trị rỗng bị bỏ qua.
pub type DetailField = (String, String, bool);

pub struct MessageDetailsDialog {
    focus_handle: FocusHandle,
    fields: Vec<DetailField>,
    copied: bool,
}

impl EventEmitter<AppEvent> for MessageDetailsDialog {}

impl Focusable for MessageDetailsDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MessageDetailsDialog {
    pub fn new(fields: Vec<DetailField>, cx: &mut Context<Self>) -> Self {
        MessageDetailsDialog {
            focus_handle: cx.focus_handle(),
            fields: fields.into_iter().filter(|(_, value, _)| !value.is_empty()).collect(),
            copied: false,
        }
    }

    /// Nguyên văn mọi dòng "Nhãn: giá trị" (cho nút Sao chép).
    fn plain(&self) -> String {
        self.fields.iter().map(|(k, v, _)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n")
    }
}

impl Render for MessageDetailsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = div().flex().flex_col().gap(px(14.)).px(px(22.)).pt(px(20.)).pb(px(18.)).child(
            div()
                .text_size(px(17.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::TEXT_BRIGHT))
                .child("Chi tiết tin nhắn"),
        );
        for (ix, (key, value, mono)) in self.fields.iter().enumerate() {
            let value_el = if *mono {
                // Giá trị ID: font mono trên nền tối; bấm để sao chép riêng giá trị đó.
                let copy_value = value.clone();
                div()
                    .id(("detail-val", ix))
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .bg(rgb(theme::BG_RAIL))
                    .hover(|s| s.bg(rgb(theme::BG_PANEL)))
                    .cursor_pointer()
                    .font_family(theme::FONT_MONO)
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(SharedString::from(value.clone()))
                    .tooltip(ui::tip("Bấm để sao chép"))
                    .on_click(move |_, _, cx| { crate::clip_history::copy_text(copy_value.clone(), cx); })
                    .into_any_element()
            } else {
                div().text_color(rgb(theme::TEXT_BRIGHT)).child(SharedString::from(value.clone())).into_any_element()
            };
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_DIM))
                            .child(SharedString::from(key.to_uppercase())),
                    )
                    .child(value_el),
            );
        }
        // Hàng nút cuối: [Sao chép] [Đóng].
        body = body.child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(
                    ui::secondary_button("detail-copy", if self.copied { "Đã sao chép" } else { "Sao chép" }).on_click(
                        cx.listener(|this, _, _, cx| {
                            crate::clip_history::copy_text(this.plain(), cx);
                            this.copied = true;
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    ui::primary_button("detail-close", "Đóng")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                ),
        );
        ui::dialog_card(420.).bg(rgb(theme::BG_SIDEBAR)).track_focus(&self.focus_handle).child(body)
    }
}

// ---- Danh sách đa chọn -----------------------------------------------------------------

/// Một mục chọn được: id + nhãn + loại thread (cho forward).
#[derive(Clone, Debug)]
pub struct PickItem {
    pub id: String,
    pub label: String,
    pub avatar: String, // URL avatar ("" → chữ cái đầu trên nền màu)
    pub ty: ThreadType,
    pub checked: bool,
}

/// Kết quả khi bấm nút xác nhận: các mục đã tick (dialog tự phát thêm `AppEvent::CloseModal`).
#[derive(Clone, Debug)]
pub struct PickResult(pub Vec<PickItem>);

pub struct PickListDialog {
    focus_handle: FocusHandle,
    title: SharedString,
    hint: SharedString,
    confirm_label: SharedString,
    items: Vec<PickItem>,
    status: Option<SharedString>, // "Đang tải…" / lỗi / danh sách rỗng
    search: Entity<TextInput>,    // lọc theo tên (không phân biệt dấu)
}

impl EventEmitter<AppEvent> for PickListDialog {}
impl EventEmitter<PickResult> for PickListDialog {}

impl Focusable for PickListDialog {
    // Mở dialog là gõ tìm được ngay.
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.search.read(cx).focus_handle(cx)
    }
}

impl PickListDialog {
    /// `loader` chạy ở nền, trả danh sách mục hoặc thông báo lỗi; rỗng → hiện `empty_text`.
    pub fn new(
        title: impl Into<SharedString>,
        hint: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
        empty_text: impl Into<SharedString>,
        loader: impl FnOnce() -> Result<Vec<PickItem>, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        let empty_text: SharedString = empty_text.into();
        ui::api(cx, loader, move |this: &mut Self, result, cx| {
            match result {
                Ok(items) if items.is_empty() => this.status = Some(empty_text),
                Ok(items) => {
                    this.items = items;
                    this.status = None;
                }
                Err(err) => this.status = Some(err.into()),
            }
            cx.notify();
        });
        let search = cx.new(|cx| TextInput::new("Tìm theo tên…", cx));
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => cx.notify(),
            // Enter: đúng MỘT kết quả → tick/bỏ tick nó cho nhanh.
            InputEvent::Submit => {
                let query = ui::fold_vn(this.search.read(cx).text().trim());
                let hits: Vec<usize> = this
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, i)| ui::fold_vn(&i.label).contains(&query))
                    .map(|(ix, _)| ix)
                    .collect();
                if let [ix] = hits[..] {
                    this.items[ix].checked = !this.items[ix].checked;
                    cx.notify();
                }
            }
            _ => {}
        })
        .detach();
        PickListDialog {
            focus_handle: cx.focus_handle(),
            title: title.into(),
            hint: hint.into(),
            confirm_label: confirm_label.into(),
            items: Vec::new(),
            status: Some("Đang tải…".into()),
            search,
        }
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let picked: Vec<PickItem> = self.items.iter().filter(|i| i.checked).cloned().collect();
        // Phát kết quả TRƯỚC rồi mới đóng: đóng trước thì dialog bị huỷ và kết quả mất.
        if !picked.is_empty() {
            cx.emit(PickResult(picked));
        }
        cx.emit(AppEvent::CloseModal);
    }
}

impl Render for PickListDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let checked_count = self.items.iter().filter(|i| i.checked).count();
        let query = ui::fold_vn(self.search.read(cx).text().trim());
        let mut list = div().id("pick-list").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(1.)).p(px(6.));
        if let Some(status) = &self.status {
            list = list.child(div().p(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(status.clone()));
        }
        let mut shown = 0;
        for (ix, item) in self.items.iter().enumerate() {
            // Đã tick thì luôn hiện (để thấy/bỏ được lựa chọn dù đang lọc theo từ khoá khác).
            if !query.is_empty() && !item.checked && !ui::fold_vn(&item.label).contains(&query) {
                continue;
            }
            shown += 1;
            let checked = item.checked;
            list = list.child(
                div()
                    .id(("pick-item", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(7.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(
                        div()
                            .size(px(18.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .border_1()
                            .map(|d| {
                                if checked {
                                    d.bg(rgb(theme::BLURPLE))
                                        .border_color(rgb(theme::BLURPLE))
                                        .child(icons::icon("check", 14.0, theme::WHITE))
                                } else {
                                    d.border_color(rgb(theme::TEXT_FAINT))
                                }
                            }),
                    )
                    .child(images::avatar(&item.avatar, &item.label, 32.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(if checked { theme::WHITE } else { theme::TEXT }))
                            .child(SharedString::from(item.label.clone())),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(item) = this.items.get_mut(ix) {
                            item.checked = !item.checked;
                            cx.notify();
                        }
                    })),
            );
        }

        if self.status.is_none() && shown == 0 {
            list = list.child(div().p(px(12.)).text_color(rgb(theme::TEXT_DIM)).child("Không tìm thấy hội thoại phù hợp"));
        }

        ui::dialog_card(400.)
            .h(px(560.))
            .bg(rgb(theme::BG_SIDEBAR))
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header(self.title.clone(), cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(div().flex_none().px(px(14.)).pt(px(10.)).text_color(rgb(theme::TEXT_MUTED)).child(self.hint.clone()))
            .child(div().flex_none().px(px(12.)).pt(px(8.)).child(ui::input_box(&self.search)))
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap(px(8.))
                    .p(px(12.))
                    .border_t_1()
                    .border_color(rgb(theme::BORDER))
                    .child(
                        ui::ghost_button("pick-cancel", "Huỷ")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                    )
                    .child(
                        ui::primary_button(
                            "pick-ok",
                            if checked_count > 0 {
                                SharedString::from(format!("{} ({checked_count})", self.confirm_label))
                            } else {
                                self.confirm_label.clone()
                            },
                        )
                            .when(checked_count == 0, |b| b.opacity(0.5))
                            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                    ),
            )
    }
}

// ---- Hỏi một dòng chữ ------------------------------------------------------------------

/// Chuỗi người dùng nhập khi bấm xác nhận (đã trim; có thể rỗng = xoá).
#[derive(Clone, Debug)]
pub struct PromptResult(pub String);

pub struct PromptDialog {
    title: SharedString,
    hint: SharedString,
    confirm_label: SharedString,
    input: Entity<TextInput>,
}

impl EventEmitter<AppEvent> for PromptDialog {}
impl EventEmitter<PromptResult> for PromptDialog {}

impl Focusable for PromptDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl PromptDialog {
    pub fn new(
        title: impl Into<SharedString>,
        hint: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        initial: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (placeholder, initial) = (placeholder.into(), initial.into());
        let input = cx.new(|cx| TextInput::new(placeholder, cx).with_text(initial));
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Submit) {
                this.confirm(cx);
            }
        })
        .detach();
        PromptDialog { title: title.into(), hint: hint.into(), confirm_label: confirm_label.into(), input }
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().trim().to_string();
        // Phát kết quả TRƯỚC rồi mới đóng (đóng là huỷ entity).
        cx.emit(PromptResult(text));
        cx.emit(AppEvent::CloseModal);
    }
}

impl Render for PromptDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui::dialog_card(440.)
            .child(ui::dialog_header(self.title.clone(), cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(16.))
                    .when(!self.hint.is_empty(), |d| d.child(div().text_color(rgb(theme::TEXT_MUTED)).child(self.hint.clone())))
                    .child(ui::input_box(&self.input)),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap(px(8.))
                    .p(px(12.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .child(ui::ghost_button("prompt-cancel", "Huỷ").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
                    .child(
                        ui::primary_button("prompt-ok", self.confirm_label.clone())
                            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                    ),
            )
    }
}

// ---- Xác nhận --------------------------------------------------------------------------

/// Người dùng đã bấm nút xác nhận.
#[derive(Clone, Debug)]
pub struct Confirmed;

pub struct ConfirmDialog {
    focus_handle: FocusHandle,
    title: SharedString,
    body: SharedString,
    confirm_label: SharedString,
    danger: bool,
}

impl EventEmitter<AppEvent> for ConfirmDialog {}
impl EventEmitter<Confirmed> for ConfirmDialog {}

impl Focusable for ConfirmDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ConfirmDialog {
    /// `danger` → nút xác nhận màu đỏ (hành động phá huỷ).
    pub fn new(
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
        danger: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        ConfirmDialog {
            focus_handle: cx.focus_handle(),
            title: title.into(),
            body: body.into(),
            confirm_label: confirm_label.into(),
            danger,
        }
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // GPUI chỉ cho đặt `.hover()` MỘT lần/element → chọn hẳn loại nút, không đè style lên nút có sẵn.
        let ok = if self.danger {
            ui::danger_solid_button("confirm-ok", self.confirm_label.clone())
        } else {
            ui::primary_button("confirm-ok", self.confirm_label.clone())
        };
        ui::dialog_card(440.)
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header(self.title.clone(), cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(div().p(px(16.)).text_color(rgb(theme::TEXT)).child(self.body.clone()))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap(px(8.))
                    .p(px(12.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .child(ui::ghost_button("confirm-cancel", "Huỷ").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
                    .child(ok.on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(Confirmed);
                        cx.emit(AppEvent::CloseModal);
                    }))),
            )
    }
}
