// SPDX-License-Identifier: GPL-3.0-or-later
//
// TextInput — ô nhập MỘT DÒNG dùng chung (thay QLineEdit / MessageInput của bản Qt).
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
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine, SharedString,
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
    ]
);

const CONTEXT: &str = "TextInput";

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
    Nav(NavKey),
    /// Dán (Ctrl+V) file hoặc ảnh từ clipboard — ảnh được ghi ra file tạm. View cha quyết định đính kèm.
    PastedFiles(Vec<std::path::PathBuf>),
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    scroll_x: Pixels,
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
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            scroll_x: px(0.),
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

    /// Cho phép Shift+Enter chèn xuống dòng (ô chat). Hiển thị vẫn một dòng.
    /// Ô mật khẩu: hiện "*" thay cho chữ và chặn copy / cắt (mật khẩu không lọt vào Clipboard Manager).
    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }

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
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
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

    fn nav_up(&mut self, _: &NavUp, _: &mut Window, cx: &mut Context<Self>) {
        self.nav(NavKey::Up, cx);
    }

    fn nav_down(&mut self, _: &NavDown, _: &mut Window, cx: &mut Context<Self>) {
        self.nav(NavKey::Down, cx);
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
        if changed {
            cx.emit(InputEvent::CursorMoved);
        }
        cx.notify()
    }

    /// Vị trí con trỏ chữ trong cửa sổ (đáy dòng) + chiều cao ô — popup Clipboard mở ngay dưới chỗ đang gõ.
    pub fn caret_point(&self) -> Option<(Point<Pixels>, Pixels)> {
        let (bounds, line) = (self.last_bounds.as_ref()?, self.last_layout.as_ref()?);
        let x = bounds.left() + line.x_for_index(self.cursor_offset()) - self.scroll_x;
        Some((point(x.min(bounds.right()), bounds.bottom()), bounds.size.height))
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed { self.selected_range.start } else { self.selected_range.end }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref()) else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        // Ô mật khẩu hiện một "*" mỗi byte → vị trí có thể rơi giữa một ký tự nhiều byte.
        self.clamp_boundary(line.closest_index_for_x(position.x - bounds.left() + self.scroll_x))
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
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
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(bounds.left() + last_layout.x_for_index(range.start) - self.scroll_x, bounds.top()),
            point(bounds.left() + last_layout.x_for_index(range.end) - self.scroll_x, bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(line_point.x + self.scroll_x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
    chips: Vec<PaintQuad>,
    scroll_x: Pixels,
    /// Emoji vẽ bằng ảnh Twemoji đè lên glyph font (đã làm trong suốt): (x0, x1, ảnh) theo toạ độ dòng.
    emojis: Vec<(Pixels, Pixels, std::sync::Arc<gpui::Image>)>,
    font_size: Pixels,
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
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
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
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();
        let chip_ranges = input.chip_ranges();
        let mut scroll_x = input.scroll_x;

        let is_placeholder = content.is_empty();
        // Xuống dòng (Shift+Enter) hiển thị thành dấu cách — cùng độ dài byte nên offset không lệch.
        let display_text: SharedString = if is_placeholder {
            input.placeholder.clone()
        } else if input.masked {
            // Mỗi byte một "*" → offset byte của nội dung khớp vị trí hiển thị (con trỏ / vùng chọn đúng chỗ).
            "*".repeat(content.len()).into()
        } else if content.contains('\n') {
            content.replace('\n', " ").into()
        } else {
            content
        };
        let text_color: Hsla = if is_placeholder { rgb(theme::TEXT_DIM).into() } else { style.color };
        let emoji_list = if is_placeholder || input.masked { Vec::new() } else { super::emoji::emoji_ranges(&display_text) };

        let base = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        // Cắt run theo các mốc: vùng pre-edit (gạch chân) + chip (đổi màu chữ).
        let mut runs: Vec<TextRun> = Vec::new();
        if is_placeholder {
            runs.push(base);
        } else {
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
                if end <= start {
                    continue;
                }
                let in_marked = marked.as_ref().is_some_and(|m| m.start <= start && end <= m.end);
                let in_chip = chip_ranges.iter().any(|r| r.start <= start && end <= r.end);
                let in_emoji = emoji_list.iter().any(|(r, _)| r.start <= start && end <= r.end);
                runs.push(TextRun {
                    len: end - start,
                    color: if in_emoji {
                        gpui::transparent_black()
                    } else if in_chip {
                        rgb(theme::MENTION_FG).into()
                    } else {
                        base.color
                    },
                    underline: in_marked.then(|| UnderlineStyle {
                        color: Some(base.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..base.clone()
                });
            }
            if runs.is_empty() {
                runs.push(base);
            }
        }

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(display_text, font_size, &runs, None);

        // Trượt ngang để con trỏ luôn trong khung nhìn.
        let cursor_pos = if is_placeholder { px(0.) } else { line.x_for_index(cursor) };
        let width = bounds.size.width;
        if is_placeholder {
            scroll_x = px(0.);
        } else {
            if cursor_pos - scroll_x > width - px(2.) {
                scroll_x = cursor_pos - width + px(2.);
            }
            if cursor_pos - scroll_x < px(0.) {
                scroll_x = cursor_pos;
            }
            let max_scroll = (line.width - width + px(2.)).max(px(0.));
            scroll_x = scroll_x.min(max_scroll).max(px(0.));
        }
        let left = bounds.left() - scroll_x;

        let chips = if is_placeholder {
            Vec::new()
        } else {
            chip_ranges
                .iter()
                .map(|r| {
                    fill(
                        Bounds::from_corners(
                            point(left + line.x_for_index(r.start), bounds.top() + px(1.)),
                            point(left + line.x_for_index(r.end), bounds.bottom() - px(1.)),
                        ),
                        rgb(theme::MENTION_BG),
                    )
                    .corner_radii(px(3.))
                })
                .collect()
        };

        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(point(left + cursor_pos, bounds.top()), size(px(1.5), bounds.bottom() - bounds.top())),
                    rgb(theme::TEXT),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(left + line.x_for_index(selected_range.start), bounds.top()),
                        point(left + line.x_for_index(selected_range.end), bounds.bottom()),
                    ),
                    theme::alpha(theme::BLURPLE, 0.55),
                )),
                None,
            )
        };
        let emojis = emoji_list
            .into_iter()
            .map(|(r, image)| (line.x_for_index(r.start), line.x_for_index(r.end), image))
            .collect();
        PrepaintState { line: Some(line), cursor, selection, chips, scroll_x, emojis, font_size }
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
        let line = prepaint.line.take().unwrap();
        let scroll_x = prepaint.scroll_x;
        let focused = focus_handle.is_focused(window);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for chip in prepaint.chips.drain(..) {
                window.paint_quad(chip);
            }
            if let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection)
            }
            line.paint(
                point(bounds.origin.x - scroll_x, bounds.origin.y),
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
            let origin_x = bounds.origin.x - scroll_x;
            let line_h = window.line_height();
            for (x0, x1, image) in std::mem::take(&mut prepaint.emojis) {
                super::emoji::paint_over(window, cx, &image, origin_x + x0, origin_x + x1, bounds.origin.y, line_h, prepaint.font_size);
            }
            if focused && !disabled {
                if let Some(cursor) = prepaint.cursor.take() {
                    window.paint_quad(cursor);
                }
            }
        });

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
            input.scroll_x = scroll_x;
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
            .on_action(cx.listener(Self::nav_tab))
            .on_action(cx.listener(Self::nav_escape))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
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
