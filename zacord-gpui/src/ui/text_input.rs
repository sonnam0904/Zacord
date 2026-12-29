// SPDX-License-Identifier: GPL-3.0-or-later
//
// TextInput — ô nhập dùng chung (thay QLineEdit / MessageInput của bản Qt). Mặc định MỘT DÒNG (text dài thì trượt ngang);
// `with_newline()` = ô soạn tin nhiều dòng: Shift+Enter xuống dòng, dòng dài tự gập, ô cao dần tới MAX_ROWS dòng rồi cuộn.
//
// Hỗ trợ IME (fcitx5/ibus: pre-edit gạch chân) qua `EntityInputHandler`, chọn bằng chuột/bàn phím,
// clipboard, trượt ngang khi text dài, placeholder, và tô "chip" cho các token (vd "@Tên" mention).
//
// Sự kiện (`cx.subscribe(&input, |this, input, ev: &InputEvent, cx| ...)`):
//   Changed      — nội dung đổi
//   CursorMoved  — con trỏ di chuyển (không đổi nội dung)
//   Submit       — Enter
//   Nav(NavKey)  — Up/Down/Tab/Escape, CHỈ phát khi `set_intercept_nav(true)` (popup gợi ý đang mở);
//                  nếu không thì phím được chuyển tiếp cho view cha (vd Esc đóng dialog).
//
// Phím tắt được đăng ký một lần ở `text_input::bind_keys(cx)` (gọi trong main).

use std::ops::Range;

use gpui::{
    App, Bounds, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hsla, KeyBinding, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollWheelEvent, ShapedLine, SharedString,
    Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, prelude::*, px, relative,
    rgb, size,
};
use unicode_segmentation::*;

use crate::theme;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        WordLeft,
        WordRight,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DeleteWordLeft,
        Paste,
        Cut,
        Copy,
        Enter,
        Newline,
        NavUp,
        NavDown,
        NavTab,
        NavEscape,
        SelectUp,
        SelectDown,
        DocStart,
        DocEnd,
    ]
);

const CONTEXT: &str = "TextInput";
/// Ô nhiều dòng cao tối đa chừng này dòng, dài hơn thì cuộn bên trong.
const MAX_ROWS: usize = 8;

/// Đăng ký phím tắt cho mọi TextInput (gọi một lần lúc khởi động app).
pub fn bind_keys(cx: &mut App) {
    let c = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, c),
        KeyBinding::new("delete", Delete, c),
        KeyBinding::new("left", Left, c),
        KeyBinding::new("right", Right, c),
        KeyBinding::new("ctrl-left", WordLeft, c),
        KeyBinding::new("ctrl-right", WordRight, c),
        KeyBinding::new("shift-left", SelectLeft, c),
        KeyBinding::new("shift-right", SelectRight, c),
        KeyBinding::new("ctrl-a", SelectAll, c),
        KeyBinding::new("home", Home, c),
        KeyBinding::new("end", End, c),
        KeyBinding::new("shift-home", SelectHome, c),
        KeyBinding::new("shift-end", SelectEnd, c),
        KeyBinding::new("ctrl-backspace", DeleteWordLeft, c),
        KeyBinding::new("ctrl-v", Paste, c),
        KeyBinding::new("ctrl-c", Copy, c),
        KeyBinding::new("ctrl-shift-c", Copy, c),
        KeyBinding::new("ctrl-x", Cut, c),
        KeyBinding::new("shift-insert", Paste, c),
        KeyBinding::new("enter", Enter, c),
        KeyBinding::new("shift-enter", Newline, c),
        KeyBinding::new("up", NavUp, c),
        KeyBinding::new("down", NavDown, c),
        KeyBinding::new("shift-up", SelectUp, c),
        KeyBinding::new("shift-down", SelectDown, c),
        KeyBinding::new("ctrl-home", DocStart, c),
        KeyBinding::new("ctrl-end", DocEnd, c),
        KeyBinding::new("tab", NavTab, c),
        KeyBinding::new("escape", NavEscape, c),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    Up,
    Down,
    Tab,
    Escape,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Changed,
    CursorMoved,
    Submit,
    /// Phím ↑ khi ô đang trống (popup gợi ý không mở) — khung chat: sửa tin vừa gửi.
    UpWhenEmpty,
    Nav(NavKey),
    /// Dán (Ctrl+V) file hoặc ảnh từ clipboard — ảnh được ghi ra file tạm. View cha quyết định đính kèm.
    PastedFiles(Vec<std::path::PathBuf>),
}

/// Một dòng đang hiển thị: đoạn byte của nội dung (không gồm ký tự xuống dòng) + chữ đã dựng.
struct Row {
    range: Range<usize>,
    line: ShapedLine,
}

impl Row {
    /// Hoành độ của vị trí `offset` (byte trong nội dung) trên dòng này.
    fn x(&self, offset: usize) -> Pixels {
        self.line.x_for_index(offset.clamp(self.range.start, self.range.end) - self.range.start)
    }
}

/// Dòng chứa `offset`. Đúng chỗ gập dòng thì thuộc dòng sau.
fn row_at(starts: impl Iterator<Item = usize>, offset: usize) -> usize {
    starts.take_while(|start| *start <= offset).count().saturating_sub(1)
}

/// Gập một dòng `text` theo bề ngang `width`: các vị trí byte bắt đầu dòng mới. Ưu tiên gập sau khoảng trắng; từ dài hơn cả
/// dòng (link…) thì cắt giữa từ. `x(i)` = hoành độ của byte `i`.
fn wrap_points(text: &str, width: f32, x: impl Fn(usize) -> f32) -> Vec<usize> {
    let mut out = Vec::new();
    let (mut start, mut last_space) = (0, None);
    for (ix, g) in text.grapheme_indices(true) {
        let end = ix + g.len();
        let blank = g.chars().all(char::is_whitespace);
        // Khoảng trắng ở cuối dòng được phép thò ra ngoài, không kéo theo việc gập.
        if !blank && ix > start && x(end) - x(start) > width {
            let at = last_space.filter(|s| *s > start).unwrap_or(ix);
            out.push(at);
            start = at;
            last_space = None;
        }
        if blank {
            last_space = Some(end);
        }
    }
    out
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    rows: Vec<Row>,
    row_h: Pixels,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    scroll_x: Pixels,
    /// Ô nhiều dòng: phần đã cuộn xuống; `follow_cursor` = kéo khung theo con trỏ (tắt khi người dùng lăn chuột).
    scroll_y: Pixels,
    follow_cursor: bool,
    /// Cột đang nhắm khi đi lên / xuống liên tiếp qua các dòng dài ngắn khác nhau.
    goal_x: Option<Pixels>,
    disabled: bool,
    intercept_nav: bool,
    allow_newline: bool,
    /// Token tô chip (nền xanh mờ) mỗi khi xuất hiện trong nội dung — vd "@Tên" đã chèn.
    chips: Vec<String>,
    text_px: f32,
    /// Ô mật khẩu: hiện "*" thay chữ, không cho copy / cắt.
    masked: bool,
}

impl EventEmitter<InputEvent> for TextInput {}

// API của widget dùng chung — không phải màn nào cũng dùng hết.
#[allow(dead_code)]
impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        TextInput {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            rows: Vec::new(),
            row_h: px(20.),
            last_bounds: None,
            is_selecting: false,
            scroll_x: px(0.),
            scroll_y: px(0.),
            follow_cursor: true,
            goal_x: None,
            disabled: false,
            intercept_nav: false,
            allow_newline: false,
            chips: Vec::new(),
            text_px: 14.0,
            masked: false,
        }
    }

    /// Cỡ chữ (px). Mặc định 14.
    pub fn with_text_size(mut self, text_px: f32) -> Self {
        self.text_px = text_px;
        self
    }

    /// Ô mật khẩu: hiện "*" thay cho chữ và chặn copy / cắt (mật khẩu không lọt vào Clipboard Manager).
    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }

    /// Ô soạn tin nhiều dòng: Shift+Enter xuống dòng, dòng dài tự gập.
    pub fn with_newline(mut self) -> Self {
        self.allow_newline = true;
        self
    }

    pub fn with_text(mut self, text: impl Into<SharedString>) -> Self {
        self.content = text.into();
        let end = self.content.len();
        self.selected_range = end..end;
        self
    }

    pub fn text(&self) -> String {
        self.content.to_string()
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// Vị trí con trỏ (byte offset UTF-8 trong `text()`).
    pub fn cursor(&self) -> usize {
        self.cursor_offset()
    }

    pub fn set_cursor(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.clamp_boundary(offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    /// Thay toàn bộ nội dung, con trỏ về cuối. Phát `Changed`.
    pub fn set_text(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.content = text.into();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.scroll_x = px(0.);
        self.goal_x = None;
        self.follow_cursor = true;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.set_text("", cx);
    }

    /// Thay đoạn `range` (byte offset) bằng `new_text`, con trỏ đặt sau đoạn mới. Phát `Changed`.
    pub fn replace_range(&mut self, range: Range<usize>, new_text: &str, cx: &mut Context<Self>) {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end).max(start);
        self.content = (self.content[..start].to_owned() + new_text + &self.content[end..]).into();
        let cursor = start + new_text.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.goal_x = None;
        self.follow_cursor = true;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    /// Chèn text tại con trỏ (thay vùng đang chọn) — vd dán từ Clipboard Manager.
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = if self.allow_newline { text.replace('\r', "") } else { text.replace(['\n', '\r'], " ") };
        self.replace_text_in_range(None, &text, window, cx);
    }

    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// true → Up/Down/Tab/Escape phát `InputEvent::Nav` thay vì chuyển cho view cha.
    pub fn set_intercept_nav(&mut self, intercept: bool) {
        self.intercept_nav = intercept;
    }

    /// Đặt danh sách token được tô chip (vd các "@Tên" đang chờ gửi).
    pub fn set_chips(&mut self, chips: Vec<String>, cx: &mut Context<Self>) {
        self.chips = chips;
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    fn clamp_boundary(&self, offset: usize) -> usize {
        let mut offset = offset.min(self.content.len());
        while offset > 0 && !self.content.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }

    // ---- actions ---------------------------------------------------------------------

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word(self.cursor_offset()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word(self.cursor_offset()), cx);
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        cx.notify();
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.row_edges().start, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.row_edges().end, cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.row_edges().start, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.row_edges().end, cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    // ---- nhiều dòng --------------------------------------------------------------------

    fn cursor_row(&self) -> usize {
        row_at(self.rows.iter().map(|r| r.range.start), self.cursor_offset())
    }

    /// Đầu / cuối của dòng đang có con trỏ (ô một dòng = cả nội dung).
    fn row_edges(&self) -> Range<usize> {
        let len = self.content.len();
        let ix = self.cursor_row();
        let Some(row) = self.rows.get(ix).filter(|r| self.allow_newline && r.range.end <= len) else { return 0..len };
        // Dòng tự gập: cuối dòng trùng đầu dòng sau → dừng trước ký tự cuối (khoảng trắng) để con trỏ ở lại dòng này.
        let folded = self.rows.get(ix + 1).is_some_and(|next| next.range.start == row.range.end);
        // `rows` là của khung hình trước → chữ vừa gõ có thể đã đổi: luôn đưa về ranh giới ký tự.
        let end = self.clamp_boundary(row.range.end);
        self.clamp_boundary(row.range.start)..if folded { self.previous_boundary(end) } else { end }
    }

    /// Vị trí khi đi lên / xuống một dòng. None = đang ở dòng đầu / cuối.
    fn vertical_target(&mut self, down: bool) -> Option<usize> {
        if !self.allow_newline {
            return None;
        }
        let (ix, cursor) = (self.cursor_row(), self.cursor_offset());
        let x = self.goal_x.unwrap_or_else(|| self.rows.get(ix).map_or(px(0.), |r| r.x(cursor)));
        let row = self.rows.get(if down { ix + 1 } else { ix.checked_sub(1)? })?;
        let folded = self.rows.iter().any(|next| next.range.start == row.range.end && next.range.start > row.range.start);
        let mut to = self.clamp_boundary(row.range.start + row.line.closest_index_for_x(x));
        if folded && to == row.range.end {
            to = self.previous_boundary(to);
        }
        self.goal_x = Some(x);
        Some(to)
    }

    fn select_vertical(&mut self, down: bool, cx: &mut Context<Self>) {
        let to = self.vertical_target(down);
        let goal = self.goal_x;
        self.select_to(to.unwrap_or(if down { self.content.len() } else { 0 }), cx);
        self.goal_x = goal.filter(|_| to.is_some());
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.select_vertical(false, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.select_vertical(true, cx);
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(bounds) = self.last_bounds else { return };
        let max = (self.row_h * self.rows.len() as f32 - bounds.size.height).max(px(0.));
        if !self.allow_newline || max <= px(0.) {
            return;
        }
        self.scroll_y = (self.scroll_y - event.delta.pixel_delta(self.row_h).y).clamp(px(0.), max);
        self.follow_cursor = false;
        cx.stop_propagation();
        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete_word_left(&mut self, _: &DeleteWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_word(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        // Clipboard chứa file (copy từ trình quản lý file) hoặc ảnh (chụp màn hình) → báo view cha.
        let mut files = Vec::new();
        for entry in item.entries() {
            match entry {
                gpui::ClipboardEntry::ExternalPaths(paths) => files.extend(paths.paths().iter().cloned()),
                gpui::ClipboardEntry::Image(image) if item.text().is_none() => {
                    files.extend(crate::ui::save_pasted_image(image.format, &image.bytes))
                }
                _ => {}
            }
        }
        if !files.is_empty() {
            cx.emit(InputEvent::PastedFiles(files));
            return;
        }
        if let Some(text) = item.text() {
            let text = if self.allow_newline { text.replace('\r', "") } else { text.replace(['\n', '\r'], " ") };
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }
        if self.selected_range.is_empty() {
            // Không bôi đen gì trong ô nhập → để phím tắt rơi xuống (copy đoạn chữ bôi đen trong tin nhắn).
            cx.propagate();
        } else {
            crate::clip_history::copy_text(self.content[self.selected_range.clone()].to_string(), cx);
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.selected_range.is_empty() {
            crate::clip_history::copy_text(self.content[self.selected_range.clone()].to_string(), cx);
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn enter(&mut self, _: &Enter, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_nav {
            // Popup gợi ý đang mở: Enter = chấp nhận dòng đang chọn (như Tab), không gửi.
            cx.emit(InputEvent::Nav(NavKey::Tab));
        } else {
            cx.emit(InputEvent::Submit);
        }
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.allow_newline {
            self.replace_text_in_range(None, "\n", window, cx);
        } else {
            cx.emit(InputEvent::Submit);
        }
    }

    fn nav(&mut self, key: NavKey, cx: &mut Context<Self>) {
        if self.intercept_nav {
            cx.emit(InputEvent::Nav(key));
        } else {
            cx.propagate();
        }
    }

    /// Ô nhiều dòng (popup gợi ý không mở): lên / xuống một dòng; ở dòng đầu / cuối thì như phím thường.
    fn nav_vertical(&mut self, down: bool, cx: &mut Context<Self>) {
        let to = if self.intercept_nav { None } else { self.vertical_target(down) };
        match to {
            Some(to) => {
                let goal = self.goal_x;
                self.move_to(to, cx);
                self.goal_x = goal;
            }
            None => self.nav(if down { NavKey::Down } else { NavKey::Up }, cx),
        }
    }

    fn nav_up(&mut self, _: &NavUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.content.is_empty() && !self.intercept_nav && !self.disabled {
            cx.emit(InputEvent::UpWhenEmpty);
        }
        self.nav_vertical(false, cx);
    }

    fn nav_down(&mut self, _: &NavDown, _: &mut Window, cx: &mut Context<Self>) {
        self.nav_vertical(true, cx);
    }

    fn nav_tab(&mut self, _: &NavTab, _: &mut Window, cx: &mut Context<Self>) {
        self.nav(NavKey::Tab, cx);
    }

    fn nav_escape(&mut self, _: &NavEscape, _: &mut Window, cx: &mut Context<Self>) {
        self.nav(NavKey::Escape, cx);
    }

    // ---- chuột -----------------------------------------------------------------------

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    // ---- con trỏ / vùng chọn ---------------------------------------------------------

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let changed = self.selected_range != (offset..offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.goal_x = None;
        self.follow_cursor = true;
        if changed {
            cx.emit(InputEvent::CursorMoved);
        }
        cx.notify()
    }

    /// Vị trí con trỏ chữ trong cửa sổ (đáy dòng) + chiều cao dòng — popup Clipboard mở ngay dưới chỗ đang gõ.
    pub fn caret_point(&self) -> Option<(Point<Pixels>, Pixels)> {
        let (bounds, ix) = (self.last_bounds.as_ref()?, self.cursor_row());
        let x = bounds.left() + self.rows.get(ix)?.x(self.cursor_offset()) - self.scroll_x;
        let bottom = bounds.top() + self.row_h * (ix + 1) as f32 - self.scroll_y;
        Some((point(x.min(bounds.right()), bottom.min(bounds.bottom())), self.row_h))
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed { self.selected_range.start } else { self.selected_range.end }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds.as_ref() else { return 0 };
        let y = position.y - bounds.top() + self.scroll_y;
        if y < px(0.) {
            return 0;
        }
        let Some(row) = self.rows.get((y / self.row_h) as usize) else { return self.content.len() };
        // Ô mật khẩu hiện một "*" mỗi byte → vị trí có thể rơi giữa một ký tự nhiều byte.
        self.clamp_boundary(row.range.start + row.line.closest_index_for_x(position.x - bounds.left() + self.scroll_x))
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.goal_x = None;
        self.follow_cursor = true;
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    fn previous_word(&self, offset: usize) -> usize {
        let head = &self.content[..offset];
        let trimmed = head.trim_end();
        trimmed.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0)
    }

    fn next_word(&self, offset: usize) -> usize {
        let tail = &self.content[offset..];
        let skipped = tail.len() - tail.trim_start().len();
        let rest = &tail[skipped..];
        offset + skipped + rest.find(char::is_whitespace).unwrap_or(rest.len())
    }

    /// Các đoạn byte trùng một chip token trong nội dung (không chồng nhau, theo thứ tự).
    fn chip_ranges(&self) -> Vec<Range<usize>> {
        let mut out: Vec<Range<usize>> = Vec::new();
        for token in &self.chips {
            if token.is_empty() {
                continue;
            }
            let mut from = 0;
            while let Some(pos) = self.content[from..].find(token.as_str()) {
                let start = from + pos;
                let end = start + token.len();
                if !out.iter().any(|r| r.start < end && start < r.end) {
                    out.push(start..end);
                }
                from = end;
            }
        }
        out.sort_by_key(|r| r.start);
        out
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: self.range_to_utf16(&self.selected_range), reversed: self.selection_reversed })
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content = (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.goal_x = None;
        self.follow_cursor = true;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content = (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .map(|new_range| new_range.start + range.start..new_range.end + range.end)
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        self.goal_x = None;
        self.follow_cursor = true;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let ix = row_at(self.rows.iter().map(|r| r.range.start), range.start);
        let row = self.rows.get(ix)?;
        let (left, top) = (bounds.left() - self.scroll_x, bounds.top() + self.row_h * ix as f32 - self.scroll_y);
        Some(Bounds::from_corners(point(left + row.x(range.start), top), point(left + row.x(range.end), top + self.row_h)))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let row = self.rows.get(((line_point.y + self.scroll_y) / self.row_h) as usize)?;
        let utf8_index = row.line.index_for_x(line_point.x + self.scroll_x)?;
        Some(self.offset_to_utf16(row.range.start + utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    rows: Vec<Row>,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
    chips: Vec<PaintQuad>,
    scroll: Point<Pixels>,
    /// Emoji vẽ bằng ảnh Twemoji đè lên glyph font (đã làm trong suốt): (x0, x1, y dòng, ảnh) theo toạ độ nội dung.
    emojis: Vec<(Pixels, Pixels, Pixels, std::sync::Arc<gpui::Image>)>,
    font_size: Pixels,
}

/// Dựng chữ của ô thành các dòng hiển thị. `wrap` = bề ngang để gập (None = một dòng duy nhất).
fn build_rows(input: &TextInput, wrap: Option<Pixels>, window: &Window) -> Vec<Row> {
    let content = input.content.clone();
    let style = window.text_style();
    let is_placeholder = content.is_empty();
    let display_text: SharedString = if is_placeholder {
        input.placeholder.clone()
    } else if input.masked {
        // Mỗi byte một "*" → offset byte của nội dung khớp vị trí hiển thị (con trỏ / vùng chọn đúng chỗ).
        "*".repeat(content.len()).into()
    } else if wrap.is_none() && content.contains('\n') {
        // Ô một dòng: cùng độ dài byte nên offset không lệch.
        content.replace('\n', " ").into()
    } else {
        content
    };
    let text_color: Hsla = if is_placeholder { rgb(theme::TEXT_DIM).into() } else { style.color };
    let base = TextRun {
        len: display_text.len(),
        font: style.font(),
        color: text_color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    // Cắt run theo các mốc: vùng pre-edit (gạch chân) + chip (đổi màu chữ) + emoji (trong suốt).
    let mut runs: Vec<(Range<usize>, TextRun)> = Vec::new();
    if is_placeholder {
        runs.push((0..display_text.len(), base));
    } else {
        let chip_ranges = input.chip_ranges();
        let emoji_list = if input.masked { Vec::new() } else { super::emoji::emoji_ranges(&display_text) };
        let marked = input.marked_range.clone();
        let mut cuts: Vec<usize> = vec![0, display_text.len()];
        for (r, _) in &emoji_list {
            cuts.extend([r.start, r.end]);
        }
        if let Some(m) = &marked {
            cuts.extend([m.start, m.end]);
        }
        for r in &chip_ranges {
            cuts.extend([r.start, r.end]);
        }
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            let in_marked = marked.as_ref().is_some_and(|m| m.start <= start && end <= m.end);
            let in_chip = chip_ranges.iter().any(|r| r.start <= start && end <= r.end);
            let in_emoji = emoji_list.iter().any(|(r, _)| r.start <= start && end <= r.end);
            let run = TextRun {
                color: if in_emoji {
                    gpui::transparent_black()
                } else if in_chip {
                    rgb(theme::MENTION_FG).into()
                } else {
                    base.color
                },
                underline: in_marked.then(|| UnderlineStyle { color: Some(base.color), thickness: px(1.0), wavy: false }),
                ..base.clone()
            };
            runs.push((start..end, run));
        }
    }

    let font_size = style.font_size.to_pixels(window.rem_size());
    let shape = |range: Range<usize>| {
        let part: Vec<TextRun> = runs
            .iter()
            .filter_map(|(r, run)| {
                let len = r.end.min(range.end).saturating_sub(r.start.max(range.start));
                (len > 0).then(|| TextRun { len, ..run.clone() })
            })
            .collect();
        window.text_system().shape_line(display_text[range].to_string().into(), font_size, &part, None)
    };
    let Some(width) = wrap.filter(|_| !is_placeholder) else {
        return vec![Row { range: 0..display_text.len(), line: shape(0..display_text.len()) }];
    };
    let mut rows = Vec::new();
    let mut from = 0;
    for text in display_text.split('\n') {
        let to = from + text.len();
        let whole = shape(from..to);
        // Chừa chỗ cho con trỏ ở cuối dòng.
        let limit = f32::from(width) - 2.0;
        let points = if f32::from(whole.width) <= limit { Vec::new() } else { wrap_points(text, limit, |i| f32::from(whole.x_for_index(i))) };
        if points.is_empty() {
            rows.push(Row { range: from..to, line: whole });
        } else {
            let mut start = from;
            for end in points.into_iter().map(|p| from + p).chain([to]) {
                rows.push(Row { range: start..end, line: shape(start..end) });
                start = end;
            }
        }
        from = to + 1;
    }
    rows
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let line_h = window.line_height();
        if !self.input.read(cx).allow_newline {
            style.size.height = line_h.into();
            return (window.request_layout(style, [], cx), ());
        }
        // Ô nhiều dòng: cao theo số dòng sau khi gập ở bề ngang được cấp. Cỡ chữ lấy lúc này vì lúc đo không còn ngữ cảnh.
        let (input, text_style) = (self.input.clone(), window.text_style());
        let layout = window.request_measured_layout(style, move |known, available, window, cx| {
            let width = known.width.unwrap_or(match available.width {
                gpui::AvailableSpace::Definite(w) => w,
                _ => px(0.),
            });
            let rows = if width <= px(0.) {
                1
            } else {
                let refinement = gpui::TextStyleRefinement {
                    font_family: Some(text_style.font_family.clone()),
                    font_size: Some(text_style.font_size),
                    font_weight: Some(text_style.font_weight),
                    ..Default::default()
                };
                window.with_text_style(Some(refinement), |window| build_rows(input.read(cx), Some(width), window).len())
            };
            size(width, line_h * rows.clamp(1, MAX_ROWS) as f32)
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let multi = input.allow_newline;
        let is_placeholder = input.content.is_empty();
        let rows = build_rows(input, multi.then_some(bounds.size.width), window);
        let selected_range = input.selected_range.clone();
        let cursor = if is_placeholder { 0 } else { input.cursor_offset() };
        let line_h = window.line_height();
        let mut scroll = point(input.scroll_x, input.scroll_y);

        let cursor_row = row_at(rows.iter().map(|r| r.range.start), cursor);
        let cursor_x = rows[cursor_row].x(cursor);
        if is_placeholder {
            scroll = point(px(0.), px(0.));
        } else if multi {
            // Cuộn dọc để dòng có con trỏ luôn trong khung (trừ khi người dùng vừa lăn chuột đi chỗ khác).
            scroll.x = px(0.);
            let (top, height) = (line_h * cursor_row as f32, bounds.size.height);
            if input.follow_cursor {
                scroll.y = scroll.y.max(top + line_h - height).min(top);
            }
            scroll.y = scroll.y.min((line_h * rows.len() as f32 - height).max(px(0.))).max(px(0.));
        } else {
            // Trượt ngang để con trỏ luôn trong khung nhìn.
            let width = bounds.size.width;
            scroll.x = scroll.x.max(cursor_x - width + px(2.)).min(cursor_x);
            scroll.x = scroll.x.min((rows[0].line.width - width + px(2.)).max(px(0.))).max(px(0.));
        }
        let origin = bounds.origin - scroll;
        // Phần của `range` nằm trên từng dòng → (x đầu, x cuối, y dòng, có gồm dấu xuống dòng ở cuối dòng không).
        let pieces = |range: &Range<usize>| -> Vec<(Pixels, Pixels, Pixels, bool)> {
            rows.iter()
                .enumerate()
                .filter(|(_, r)| range.start <= r.range.end && range.end > r.range.start)
                .map(|(ix, r)| {
                    let newline = range.end > r.range.end && rows.get(ix + 1).is_some_and(|next| next.range.start > r.range.end);
                    (r.x(range.start), r.x(range.end), line_h * ix as f32, newline)
                })
                .collect()
        };

        let mut chips = Vec::new();
        let mut emojis = Vec::new();
        if !is_placeholder {
            for r in input.chip_ranges() {
                for (x0, x1, y, _) in pieces(&r).into_iter().filter(|p| p.1 > p.0) {
                    let quad = Bounds::from_corners(origin + point(x0, y + px(1.)), origin + point(x1, y + line_h - px(1.)));
                    chips.push(fill(quad, rgb(theme::MENTION_BG)).corner_radii(px(3.)));
                }
            }
            if !input.masked {
                for (r, image) in super::emoji::emoji_ranges(&input.content) {
                    if let Some((x0, x1, y, _)) = pieces(&r).into_iter().find(|p| p.1 > p.0) {
                        emojis.push((x0, x1, y, image));
                    }
                }
            }
        }
        let (mut selection, mut caret) = (Vec::new(), None);
        if selected_range.is_empty() {
            let at = origin + point(cursor_x, line_h * cursor_row as f32);
            caret = Some(fill(Bounds::new(at, size(px(1.5), line_h)), rgb(theme::TEXT)));
        } else {
            for (x0, x1, y, more) in pieces(&selected_range) {
                // Chọn qua dấu xuống dòng → nhô thêm một chút để thấy cả dòng trống được chọn.
                let x1 = if more { x1 + px(5.) } else { x1 };
                selection.push(fill(
                    Bounds::from_corners(origin + point(x0, y), origin + point(x1, y + line_h)),
                    theme::alpha(theme::BLURPLE, 0.55),
                ));
            }
        }
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        PrepaintState { rows, cursor: caret, selection, chips, scroll, emojis, font_size }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus_handle, disabled) = {
            let input = self.input.read(cx);
            (input.focus_handle.clone(), input.disabled)
        };
        if !disabled {
            window.handle_input(&focus_handle, ElementInputHandler::new(bounds, self.input.clone()), cx);
        }
        let rows = std::mem::take(&mut prepaint.rows);
        let scroll = prepaint.scroll;
        let origin = bounds.origin - scroll;
        let line_h = window.line_height();
        let focused = focus_handle.is_focused(window);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in prepaint.chips.drain(..).chain(prepaint.selection.drain(..)) {
                window.paint_quad(quad);
            }
            for (ix, row) in rows.iter().enumerate() {
                let y = origin.y + line_h * ix as f32;
                if y + line_h < bounds.top() || y > bounds.bottom() {
                    continue;
                }
                row.line.paint(point(origin.x, y), line_h, gpui::TextAlign::Left, None, window, cx).ok();
            }
            for (x0, x1, y, image) in std::mem::take(&mut prepaint.emojis) {
                super::emoji::paint_over(window, cx, &image, origin.x + x0, origin.x + x1, origin.y + y, line_h, prepaint.font_size);
            }
            if focused && !disabled {
                if let Some(cursor) = prepaint.cursor.take() {
                    window.paint_quad(cursor);
                }
            }
        });

        self.input.update(cx, |input, _cx| {
            input.rows = rows;
            input.row_h = line_h;
            input.last_bounds = Some(bounds);
            input.scroll_x = scroll.x;
            input.scroll_y = scroll.y;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::nav_up))
            .on_action(cx.listener(Self::nav_down))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::nav_tab))
            .on_action(cx.listener(Self::nav_escape))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .text_size(px(self.text_px))
            .line_height(px((self.text_px * 1.45).round()))
            .when(self.disabled, |d| d.opacity(0.5))
            .child(TextElement { input: cx.entity() })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_fold_after_spaces() {
        // Mỗi byte rộng 1.
        let wrap = |t: &str, w: f32| wrap_points(t, w, |i| i as f32);
        assert!(wrap("ngan", 10.0).is_empty());
        assert_eq!(wrap("mot hai ba bon", 8.0), vec![8]); // "mot hai " | "ba bon"
        // Khoảng trắng cuối dòng không làm gập sớm.
        assert_eq!(wrap("abcdefgh ij", 8.0), vec![9]);
        // Từ dài hơn cả dòng → cắt giữa từ; vẫn gập được phần sau.
        assert_eq!(wrap("abcdefghijkl mn", 5.0), vec![5, 10]);
        // Không cắt giữa một ký tự nhiều byte.
        let vn = "ếếếếếế";
        assert!(wrap(vn, 7.0).iter().all(|i| vn.is_char_boundary(*i)));
        // Ô quá hẹp không lặp vô hạn, mỗi dòng ít nhất một ký tự.
        assert_eq!(wrap("abc", 0.0), vec![1, 2]);
    }

    #[test]
    fn offset_finds_its_row() {
        let starts = [0usize, 4, 5, 9]; // "abc\n" "\n" "xyz " (gập) "k"
        let row = |o| row_at(starts.iter().copied(), o);
        assert_eq!((row(0), row(3), row(4), row(5), row(8), row(9), row(50)), (0, 0, 1, 2, 2, 3, 3));
    }
}
