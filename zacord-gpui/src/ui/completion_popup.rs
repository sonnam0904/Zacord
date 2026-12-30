// SPDX-License-Identifier: GPL-3.0-or-later
//
// CompletionPopup — popup gợi ý nổi trên ô nhập (kiểu Discord) cho @mention và /lệnh.
// Đây là trạng thái + hàm dựng element thuần (không phải entity): MessageView giữ một
// `CompletionPopup`, điều hướng bằng bàn phím qua `move_selection`, và nhúng `render(...)`.

use gpui::{AnyElement, App, Div, FontWeight, SharedString, Window, div, prelude::*, px, rgb};

use crate::theme;
use crate::ui::images;

/// Một dòng gợi ý.
#[derive(Clone, Debug, Default)]
pub struct CompletionItem {
    pub title: String,       // "@Tên" hoặc "/lệnh"
    pub subtitle: String,    // mô tả mờ bên phải
    pub avatar_url: String,  // avatar (mention)
    pub avatar_seed: String, // seed fallback chữ cái
    pub icon: String,        // glyph trong ô vuông (lệnh) khi không có avatar
    pub payload: String,     // uid / tên lệnh — trả về khi chọn
    pub section: String,     // khác rỗng: dòng này mở đầu một khối, tiêu đề khối nằm ngay trên nó
}

#[derive(Default)]
pub struct CompletionPopup {
    header: String,
    items: Vec<CompletionItem>,
    selected: usize,
    visible: bool,
}

pub const ROW_H: f32 = 36.0;
pub const HEADER_H: f32 = 28.0;

#[allow(dead_code)]
impl CompletionPopup {
    pub fn set_header(&mut self, header: impl Into<String>) {
        self.header = header.into();
    }

    /// Đặt danh sách mới (chọn lại dòng đầu) và hiện popup.
    pub fn set_items(&mut self, items: Vec<CompletionItem>) {
        self.items = items;
        self.selected = 0;
        self.visible = !self.items.is_empty();
    }

    pub fn hide(&mut self) {
        self.visible = false;
    }

    pub fn is_visible(&self) -> bool {
        self.visible && !self.items.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Di chuyển vùng chọn (cuộn vòng).
    pub fn move_selection(&mut self, delta: i32) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as i32;
        self.selected = ((self.selected as i32 + delta) % n + n) as usize % self.items.len();
    }

    pub fn set_selected(&mut self, ix: usize) {
        if ix < self.items.len() {
            self.selected = ix;
        }
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn current_item(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }

    /// Chiều cao tính tay theo số dòng (để neo popup ngay trên ô nhập).
    pub fn preferred_height(&self) -> f32 {
        let mut h = 16.0;
        if !self.header.is_empty() {
            h += HEADER_H + 1.0;
        }
        if !self.items.is_empty() {
            h += self.items.len() as f32 * (ROW_H + 1.0) - 1.0;
            h += self.items.iter().filter(|i| !i.section.is_empty()).count() as f32 * (HEADER_H + 1.0);
        }
        h
    }

    /// Dựng popup. `on_hover(ix)` khi rê chuột vào dòng, `on_choose(payload)` khi click.
    pub fn render(
        &self,
        on_hover: impl Fn(usize, &mut Window, &mut App) + Clone + 'static,
        on_choose: impl Fn(String, &mut Window, &mut App) + Clone + 'static,
        cx: &mut App,
    ) -> Div {
        let mut popup = div()
            .flex()
            .flex_col()
            .gap(px(1.))
            .p(px(8.))
            .bg(rgb(theme::BG_SIDEBAR))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .rounded(px(8.))
            .shadow_lg()
            .occlude();
        let header = |text: &str| {
            div()
                .h(px(HEADER_H))
                .flex_none()
                .px(px(8.))
                .flex()
                .items_center()
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(theme::TEXT_MUTED))
                .child(SharedString::from(text.to_uppercase()))
        };
        if !self.header.is_empty() {
            popup = popup.child(header(&self.header));
        }
        for (ix, item) in self.items.iter().enumerate() {
            if !item.section.is_empty() {
                // Từ khối thứ hai: vạch ngăn với khối trên.
                popup = popup.child(header(&item.section).when(ix > 0, |d| d.border_t_1().border_color(rgb(theme::BORDER))));
            }
            let active = ix == self.selected;
            let lead: Option<AnyElement> = if !item.avatar_url.is_empty() || !item.avatar_seed.is_empty() {
                Some(images::avatar(&item.avatar_url, &item.avatar_seed, 24.0, cx))
            } else if !item.icon.is_empty() {
                Some(
                    div()
                        .size(px(24.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_RAIL))
                        .text_size(px(15.))
                        .font_weight(FontWeight::BOLD)
                        .child(SharedString::from(item.icon.clone()))
                        .into_any_element(),
                )
            } else {
                None
            };
            let payload = item.payload.clone();
            let hover = on_hover.clone();
            let choose = on_choose.clone();
            popup = popup.child(
                div()
                    .id(("comp-row", ix))
                    .h(px(ROW_H))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .pl(px(8.))
                    .pr(px(12.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(active, |d| d.bg(rgb(theme::BG_SELECTED)))
                    .when(!active, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .on_hover(move |hovered, window, cx| {
                        if *hovered {
                            hover(ix, window, cx)
                        }
                    })
                    // mouse_down (không phải click) để ô nhập không kịp mất focus trước khi chọn.
                    .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        window.prevent_default();
                        choose(payload.clone(), window, cx)
                    })
                    .children(lead)
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(15.))
                            .text_color(rgb(if active { theme::WHITE } else { 0xdcdee1 }))
                            .child(SharedString::from(item.title.clone())),
                    )
                    .child(div().flex_1())
                    .when(!item.subtitle.is_empty(), |d| {
                        d.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_DIM))
                                .child(SharedString::from(item.subtitle.clone())),
                        )
                    }),
            );
        }
        popup
    }
}
