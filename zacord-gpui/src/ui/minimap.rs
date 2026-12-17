// SPDX-License-Identifier: GPL-3.0-or-later
//
// Minimap kiểu Zed cho popup xem file: cột hẹp bên phải thu nhỏ TOÀN BỘ nội dung (văn bản/JSON: mỗi
// dòng một vạch theo thụt lề + độ dài + màu token; trang PDF/HTML/Markdown: ảnh trang thu nhỏ), khung
// sáng = vùng đang xem. Bấm/kéo trên minimap để cuộn khung chính (qua ScrollHandle dùng chung).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, Image, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, Pixels, ScrollHandle, Window,
    canvas, div, fill, img, point, prelude::*, px, rgb, size,
};

use crate::theme;

pub const MAP_W: f32 = 96.0;
const PAD: f32 = 6.0;
const MAX_LINE_PX: f32 = 3.0; // chiều cao tối đa mỗi dòng trên minimap
const MAP_COLS: f32 = 110.0; // số cột ký tự tương ứng bề rộng minimap

/// Trạng thái minimap giữ qua các khung hình (bounds đo được lúc vẽ, đang kéo, chiều cao phần có nội dung).
#[derive(Clone, Default)]
pub struct MinimapState {
    bounds: Rc<Cell<Bounds<Pixels>>>,
    used_h: Rc<Cell<f32>>,
    dragging: Rc<Cell<bool>>,
}

/// Một dòng trên minimap: các đoạn (cột bắt đầu, số ký tự, màu 0xRRGGBB).
pub type MapLine = Vec<(usize, usize, u32)>;

/// Vạch cho dòng văn bản thường: phần thụt lề bỏ trống, phần chữ một màu.
pub fn plain_line(text: &str, color: u32) -> MapLine {
    let indent = text.chars().take_while(|c| c.is_whitespace()).count();
    let len = text.trim_end().chars().count().saturating_sub(indent);
    if len == 0 { Vec::new() } else { vec![(indent, len, color)] }
}

fn content_metrics(scroll: &ScrollHandle) -> Option<(f32, f32, f32)> {
    let viewport = f32::from(scroll.bounds().size.height);
    if viewport <= 0.0 {
        return None;
    }
    let max = f32::from(scroll.max_offset().height).max(0.0);
    let offset = (-f32::from(scroll.offset().y)).clamp(0.0, max);
    Some((viewport, max, offset))
}

/// Cuộn khung chính sao cho điểm `y` (toạ độ cửa sổ) trên minimap nằm giữa vùng xem.
fn scroll_to(state: &MinimapState, scroll: &ScrollHandle, y: Pixels, window: &mut Window) {
    let Some((viewport, max, _)) = content_metrics(scroll) else { return };
    let used = state.used_h.get();
    if used <= 0.0 {
        return;
    }
    let rel = (f32::from(y - state.bounds.get().origin.y) - PAD).clamp(0.0, used);
    let content = viewport + max;
    let target = (rel / used * content - viewport / 2.0).clamp(0.0, max);
    let current = scroll.offset();
    scroll.set_offset(point(current.x, px(-target)));
    window.refresh();
}

/// Khung minimap: nền + nội dung (`inner`) + lớp khung vùng đang xem + xử lý bấm/kéo.
fn frame(id: &'static str, state: &MinimapState, scroll: &ScrollHandle, inner: AnyElement) -> AnyElement {
    let (s_down, sc_down) = (state.clone(), scroll.clone());
    let (s_move, sc_move) = (state.clone(), scroll.clone());
    let (s_up, s_up_out) = (state.clone(), state.clone());
    let (s_overlay, sc_overlay) = (state.clone(), scroll.clone());
    let s_bounds = state.clone();
    div()
        .id(id)
        .relative()
        .w(px(MAP_W))
        .h_full()
        .flex_none()
        .overflow_hidden()
        .bg(rgb(theme::BG_DARKEST))
        .border_l_1()
        .border_color(rgb(theme::BORDER))
        .cursor_pointer()
        .child(inner)
        // Khung vùng đang xem (đọc ScrollHandle lúc VẼ → luôn khớp vị trí cuộn hiện tại).
        .child(
            canvas(
                move |bounds, _, _| s_bounds.bounds.set(bounds),
                move |bounds, _, window, _| {
                    let Some((viewport, max, offset)) = content_metrics(&sc_overlay) else { return };
                    let used = s_overlay.used_h.get();
                    if used <= 0.0 || max <= 0.5 {
                        return; // nội dung vừa một màn hình → không cần khung
                    }
                    let content = viewport + max;
                    let top = offset / content * used;
                    let h = (viewport / content * used).max(14.0);
                    let rect = Bounds::new(
                        point(bounds.origin.x, bounds.origin.y + px(PAD + top)),
                        size(bounds.size.width, px(h)),
                    );
                    let dragging = s_overlay.dragging.get();
                    window.paint_quad(fill(rect, theme::alpha(theme::WHITE, if dragging { 0.16 } else { 0.10 })));
                    window.paint_quad(gpui::outline(rect, theme::alpha(theme::WHITE, 0.22), gpui::BorderStyle::Solid));
                },
            )
            .absolute()
            .inset_0(),
        )
        .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, window, cx| {
            s_down.dragging.set(true);
            scroll_to(&s_down, &sc_down, e.position.y, window);
            cx.stop_propagation();
        })
        .on_mouse_move(move |e: &MouseMoveEvent, window, _| {
            if s_move.dragging.get() {
                if e.pressed_button == Some(MouseButton::Left) {
                    scroll_to(&s_move, &sc_move, e.position.y, window);
                } else {
                    s_move.dragging.set(false);
                }
            }
        })
        .on_mouse_up(MouseButton::Left, move |_, window, _| {
            s_up.dragging.set(false);
            window.refresh();
        })
        .on_mouse_up_out(MouseButton::Left, move |_, window, _| {
            if s_up_out.dragging.replace(false) {
                window.refresh();
            }
        })
        .into_any_element()
}

/// Minimap cho văn bản / JSON: mỗi dòng một vạch (nhiều dòng thì vạch mảnh lại cho vừa chiều cao).
pub fn lines(state: &MinimapState, scroll: &ScrollHandle, lines: Vec<MapLine>) -> AnyElement {
    let used = state.used_h.clone();
    let n = lines.len().max(1) as f32;
    let painter = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let avail = f32::from(bounds.size.height) - PAD * 2.0;
            let lh = (avail / n).min(MAX_LINE_PX).max(0.05);
            used.set(lh * n);
            let col_w = (f32::from(bounds.size.width) - PAD * 2.0) / MAP_COLS;
            let bar_h = (lh * 0.72).max(0.6);
            for (i, segs) in lines.iter().enumerate() {
                let y = bounds.origin.y + px(PAD + i as f32 * lh);
                for &(start, len, color) in segs {
                    if start as f32 >= MAP_COLS {
                        continue;
                    }
                    let w = (len as f32).min(MAP_COLS - start as f32) * col_w;
                    let rect = Bounds::new(
                        point(bounds.origin.x + px(PAD + start as f32 * col_w), y),
                        size(px(w.max(0.8)), px(bar_h)),
                    );
                    window.paint_quad(fill(rect, theme::alpha(color, 0.75)));
                }
            }
        },
    )
    .absolute()
    .inset_0();
    frame("fv-minimap-lines", state, scroll, painter.into_any_element())
}

/// Minimap cho các trang ảnh (PDF / HTML / Markdown đã dựng): trang thu nhỏ xếp dọc, co lại cho vừa.
/// `pages`: (ảnh, tỉ lệ cao/rộng). `avail_h` = chiều cao khả dụng ước lượng (khung lần vẽ trước).
pub fn pages(state: &MinimapState, scroll: &ScrollHandle, pages: Vec<(Arc<Image>, f32)>, fallback_h: f32) -> AnyElement {
    let measured = f32::from(state.bounds.get().size.height);
    let avail = (if measured > 0.0 { measured } else { fallback_h }) - PAD * 2.0;
    let full_w = MAP_W - PAD * 2.0;
    let gap = 3.0;
    let natural: f32 = pages.iter().map(|(_, aspect)| aspect * full_w).sum::<f32>() + gap * pages.len().saturating_sub(1) as f32;
    let scale = if natural > avail && natural > 0.0 { avail / natural } else { 1.0 };
    state.used_h.set(natural * scale);
    let w = full_w * scale;
    let column = div()
        .absolute()
        .top(px(PAD))
        .left_0()
        .right_0()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(gap * scale))
        .children(pages.into_iter().map(move |(image, aspect)| {
            img(image).w(px(w)).h(px((aspect * w).max(1.0))).flex_none().object_fit(ObjectFit::Fill)
        }));
    frame("fv-minimap-pages", state, scroll, column.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_line_bars() {
        assert_eq!(plain_line("    abc  ", 1), vec![(4, 3, 1)]);
        assert!(plain_line("   ", 1).is_empty());
    }
}
