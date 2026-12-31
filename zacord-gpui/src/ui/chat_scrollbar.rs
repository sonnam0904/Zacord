// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thanh cuộn của khung chat: kéo con trượt hoặc bấm vào rãnh để đi nhanh trong lịch sử, không cần con lăn chuột.
//
// `ListState` chỉ biết chiều cao của những tin ĐÃ VẼ (tin chưa vẽ tính là 0px) nên thanh cuộn theo pixel kéo không tới
// được tin cũ. Ở đây vị trí tính theo SỐ TIN: `top` = chỉ số (lẻ) của tin ở mép trên, `visible` = số tin vừa khung.
// Kéo tới gần đỉnh thì nạp thêm tin cũ như khi lăn chuột; tin mới nạp chen vào → tính lại mốc kéo để nội dung không nhảy.

use gpui::{
    Bounds, Context, CursorStyle, Entity, HitboxBehavior, IntoElement, ListOffset, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Styled, canvas, fill, point, px, size,
};

use super::message_view::MessageView;
use super::theme;

/// Bề rộng vùng bắt chuột; con trượt vẽ mảnh hơn, dày lên khi rê vào.
const BAR_W: f32 = 12.0;
const MIN_THUMB: f32 = 32.0;

#[derive(Default)]
pub struct ChatScrollbar {
    hovered: bool,
    drag: Option<Drag>,
}

#[derive(Clone, Copy)]
struct Drag {
    /// Toạ độ chuột và vị trí (0..=1) lúc bắt đầu kéo.
    from_y: f32,
    from: f32,
    now: f32,
    /// Giữ nguyên suốt lượt kéo để con trượt không co giãn dưới tay.
    visible: f32,
    count: usize,
}

/// Vị trí cuộn tính theo số tin.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Position {
    top: f32,
    visible: f32,
    count: usize,
}

impl Position {
    /// 0 = tin cũ nhất đã nạp, 1 = đáy.
    fn fraction(&self) -> f32 {
        let below = (self.count as f32 - self.top - self.visible).max(0.0);
        if self.top + below <= 0.0 { 1.0 } else { self.top / (self.top + below) }
    }

    /// Đọc từ danh sách; None = mọi tin vừa một khung (không cần thanh cuộn) hoặc chưa vẽ lần nào.
    fn read(list: &ListState) -> Option<Self> {
        let (count, height) = (list.item_count(), f32::from(list.viewport_bounds().size.height));
        let max = f32::from(list.max_offset_for_scrollbar().height);
        if count == 0 || height <= 0.0 || max <= 1.0 {
            return None;
        }
        // Bám đáy: danh sách không cho biết tin ở mép trên → nhích lên 1px để hỏi rồi trả về đáy.
        let at_end = list.logical_scroll_top().item_ix >= count;
        if at_end {
            list.set_offset_from_scrollbar(point(px(0.), px(1.0 - max)));
        }
        let start = list.logical_scroll_top();
        let item_h = |ix: usize| list.bounds_for_item(ix).map(|b| f32::from(b.size.height));
        let mut top = start.item_ix as f32;
        let mut bottom = top;
        let mut left = height;
        for ix in start.item_ix..count {
            let Some(h) = item_h(ix) else { break };
            let hidden = if ix == start.item_ix { f32::from(start.offset_in_item).clamp(0.0, h) } else { 0.0 };
            if ix == start.item_ix && h > 0.0 {
                top += hidden / h;
            }
            if h - hidden > left {
                bottom = ix as f32 + (hidden + left) / h;
                break;
            }
            left -= h - hidden;
            bottom = ix as f32 + 1.0;
        }
        if at_end {
            list.set_offset_from_scrollbar(point(px(0.), px(-max - 1.0)));
            bottom = count as f32;
        }
        Some(Self { top, visible: (bottom - top).max(0.0), count })
    }
}

/// Cuộn danh sách tới vị trí `at` (0..=1) → chỉ số tin ở mép trên.
fn scroll_to(list: &ListState, at: f32, visible: f32) -> usize {
    let count = list.item_count();
    if at >= 0.999 {
        list.scroll_to(ListOffset { item_ix: count, offset_in_item: px(0.) });
        return count;
    }
    let top = at * (count as f32 - visible).max(0.0);
    let ix = top as usize;
    // Đặt tin lên mép trên trước: chỉ hỏi được chiều cao của tin từ mép trên trở xuống.
    list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
    if let Some(bounds) = list.bounds_for_item(ix) {
        list.scroll_to(ListOffset { item_ix: ix, offset_in_item: bounds.size.height * top.fract() });
    }
    ix
}

/// (đỉnh, chiều cao) của con trượt trong rãnh cao `track`.
fn thumb(track: f32, at: f32, visible: f32, count: usize) -> (f32, f32) {
    let h = (track * visible / count.max(1) as f32).max(MIN_THUMB).min(track);
    ((track - h) * at, h)
}

impl MessageView {
    fn drag_scrollbar(&mut self, y: f32, track: f32, cx: &mut Context<Self>) {
        let Some(mut drag) = self.scrollbar.drag else { return };
        // Vừa nạp thêm tin trong lúc kéo → lấy chỗ đang xem làm mốc mới.
        if drag.count != self.list_state.item_count() {
            let Some(p) = Position::read(&self.list_state) else { return };
            drag = Drag { from_y: y, from: p.fraction(), now: p.fraction(), visible: p.visible, count: p.count };
        }
        let room = (track - thumb(track, 0.0, drag.visible, drag.count).1).max(1.0);
        drag.now = (drag.from + (y - drag.from_y) / room).clamp(0.0, 1.0);
        self.scrollbar.drag = Some(drag);
        let ix = scroll_to(&self.list_state, drag.now, drag.visible);
        self.preload_near(ix, ix + drag.visible as usize, cx);
        cx.notify();
    }
}

/// Phủ mép phải của vùng danh sách tin (khung cha phải `relative`), đặt SAU danh sách để đọc được bố cục vừa tính.
pub fn render(view: Entity<MessageView>, list: ListState) -> impl IntoElement {
    let measure = view.clone();
    canvas(
        move |bounds, window, cx| {
            let position = Position::read(&list)?;
            let bar = &measure.read(cx).scrollbar;
            let (at, visible, count) = match bar.drag {
                Some(d) => (d.now, d.visible, d.count),
                None => (position.fraction(), position.visible, position.count),
            };
            // Con lăn chuột vẫn cuộn được khi con trỏ nằm trên thanh.
            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::BlockMouseExceptScroll);
            let active = bar.hovered || bar.drag.is_some();
            Some((position, thumb(f32::from(bounds.size.height), at, visible, count), hitbox, active))
        },
        move |bounds: Bounds<Pixels>, state, window, _| {
            let Some((position, (thumb_y, thumb_h), hitbox, active)) = state else { return };
            let (track_y, track) = (f32::from(bounds.origin.y), f32::from(bounds.size.height));
            let w = if active { 8.0 } else { 5.0 };
            let rect = Bounds::new(
                point(bounds.origin.x + bounds.size.width - px(w + 2.0), px(track_y + thumb_y)),
                size(px(w), px(thumb_h)),
            );
            window.paint_quad(fill(rect, theme::alpha(theme::WHITE, if active { 0.38 } else { 0.2 })).corner_radii(px(w / 2.0)));
            window.set_cursor_style(CursorStyle::Arrow, &hitbox);

            let (on_down, on_move, on_up) = (view.clone(), view.clone(), view.clone());
            let over = hitbox.clone();
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() || e.button != MouseButton::Left || !over.is_hovered(window) {
                    return;
                }
                cx.stop_propagation();
                let y = f32::from(e.position.y);
                let on_thumb = (track_y + thumb_y..=track_y + thumb_y + thumb_h).contains(&y);
                // Bấm vào rãnh → con trượt nhảy tới giữa con trỏ rồi kéo tiếp từ đó.
                let from = if on_thumb {
                    position.fraction()
                } else {
                    ((y - track_y - thumb_h / 2.0) / (track - thumb_h).max(1.0)).clamp(0.0, 1.0)
                };
                on_down.update(cx, |this, cx| {
                    this.scrollbar.drag = Some(Drag { from_y: y, from, now: from, visible: position.visible, count: position.count });
                    if !on_thumb {
                        this.drag_scrollbar(y, track, cx);
                    }
                    cx.notify();
                });
            });
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                if !phase.capture() {
                    return;
                }
                let hovered = hitbox.is_hovered(window);
                let dragging = on_move.read(cx).scrollbar.drag.is_some();
                if dragging {
                    // Đang kéo thì các phần khác (bôi chọn chữ…) không nhận cú di chuột này.
                    cx.stop_propagation();
                }
                if !dragging && on_move.read(cx).scrollbar.hovered == hovered {
                    return;
                }
                on_move.update(cx, |this, cx| {
                    this.scrollbar.hovered = hovered;
                    if dragging && e.pressed_button == Some(MouseButton::Left) {
                        this.drag_scrollbar(f32::from(e.position.y), track, cx);
                    } else {
                        this.scrollbar.drag = None; // nhả chuột ngoài cửa sổ
                    }
                    cx.notify();
                });
            });
            window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                if phase.capture() && e.button == MouseButton::Left && on_up.read(cx).scrollbar.drag.is_some() {
                    cx.stop_propagation();
                    on_up.update(cx, |this, cx| {
                        this.scrollbar.drag = None;
                        cx.notify();
                    });
                }
            });
        },
    )
    .absolute()
    .top_0()
    .right_0()
    .bottom_0()
    .w(px(BAR_W))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_reaches_both_ends() {
        let at = |top: f32| Position { top, visible: 10.0, count: 100 }.fraction();
        assert_eq!((at(0.0), at(45.0), at(90.0)), (0.0, 0.5, 1.0));
        assert_eq!(thumb(500.0, at(0.0), 10.0, 100), (0.0, 50.0));
        assert_eq!(thumb(500.0, at(90.0), 10.0, 100), (450.0, 50.0));
        // Hội thoại rất dài: con trượt vẫn đủ to để nắm.
        assert_eq!(thumb(500.0, 1.0, 10.0, 10_000), (500.0 - MIN_THUMB, MIN_THUMB));
    }
}
