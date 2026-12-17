// SPDX-License-Identifier: GPL-3.0-or-later
//
// Popup Clipboard tại con trỏ chuột — mở bằng phím tắt clipboard ở ỨNG DỤNG KHÁC (crate::clip_hotkey).
// Cửa sổ nổi (override-redirect) NHẬN FOCUS khi mở → ô tìm kiếm là TextInput thật, gõ được tiếng Việt
// qua bộ gõ (IBus / Fcitx…). ↑/↓/PgUp/PgDn · Enter · Esc · 1–9 chọn nhanh (khi chưa gõ từ khoá;
// Ctrl+1–9 lúc nào cũng chọn). Chọn một mục → ghi clipboard, trả focus cho ứng dụng cũ rồi dán vào đó.
// Tự đóng khi: click ra ngoài, chuyển sang cửa sổ khác (mất focus), Esc, hoặc để quá lâu.
//
// Cũng dùng khi đang ở CHÍNH Zacord (`open_in_app`): popup mở dưới con trỏ chữ của ô đang gõ; chọn mục →
// đóng popup, trả focus cho cửa sổ Zacord rồi dán vào ô đang focus (action Paste của TextInput).

use std::time::Duration;

use gpui::{
    App, AppContext, Bounds, Context, Entity, Focusable, KeyDownEvent, ScrollHandle, SharedString, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div, point, prelude::*, px,
    rgb, size,
};

use crate::clip_history::{self, Entry};
use crate::clip_hotkey::{self, Nav};
use crate::theme;
use crate::ui::text_input::{InputEvent, NavKey, TextInput};
use crate::ui::{self, icons};

const W: f32 = 420.;
const ROW_H: f32 = 54.;
const MAX_ROWS: usize = 8;
const HEADER_H: f32 = 38.;
const SEARCH_H: f32 = 40.;
/// Popup mở quá lâu → tự đóng.
const AUTO_CLOSE: Duration = Duration::from_secs(60);

struct PopupWindow(Option<WindowHandle<ClipPopup>>);
impl gpui::Global for PopupWindow {}

/// Popup đang mở cho chính Zacord: cửa sổ Zacord cần trả focus + dán vào (None = mở cho ứng dụng khác).
struct InAppTarget(Option<gpui::AnyWindowHandle>);
impl gpui::Global for InAppTarget {}

fn take_in_app(cx: &mut App) -> Option<gpui::AnyWindowHandle> {
    let t = cx.try_global::<InAppTarget>().and_then(|t| t.0);
    cx.set_global(InAppTarget(None));
    t
}

/// Mở popup cho chính Zacord tại toạ độ màn hình (x, y) — dưới con trỏ chữ; `top` = mép trên dòng đang gõ
/// (không đủ chỗ phía dưới → mở lên trên). Chọn mục → dán vào ô đang focus của cửa sổ `target`.
pub fn open_in_app(x: i32, y: i32, top: i32, target: gpui::AnyWindowHandle, cx: &mut App) {
    open_at(x, y, top, Some(target), cx);
}

pub struct ClipPopup {
    /// Toàn bộ lịch sử lúc mở popup (ghim trước, mới nhất trước).
    all: Vec<Entry>,
    /// Bản đã bỏ dấu của `all[i].text` — để lọc nhanh mỗi lần gõ.
    folded: Vec<String>,
    /// Các mục khớp từ khoá (đang hiển thị).
    items: Vec<Entry>,
    input: Entity<TextInput>,
    query: String,
    selected: usize,
    scroll: ScrollHandle,
    /// Cửa sổ đã từng có focus — chỉ đóng khi MẤT focus sau đó.
    was_active: bool,
}

impl ClipPopup {
    fn new(all: Vec<Entry>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let folded = all.iter().map(|e| ui::fold_vn(&e.text)).collect();
        let input = cx.new(|cx| {
            let mut i = TextInput::new("Gõ để tìm…", cx).with_text_size(13.);
            i.set_intercept_nav(true);
            i
        });
        cx.subscribe(&input, |p: &mut ClipPopup, input, ev: &InputEvent, cx| match ev {
            InputEvent::Changed => {
                let q = input.read(cx).text();
                // Chưa gõ gì mà bấm 1–9 → chọn nhanh mục tương ứng (không tính là từ khoá).
                if p.query.is_empty() && q.chars().count() == 1 && matches!(q.chars().next(), Some('1'..='9')) {
                    let i = q.chars().next().unwrap() as usize - '1' as usize;
                    if let Some(e) = p.items.get(i) {
                        let text = e.text.clone();
                        cx.defer(move |cx| pick(text, cx));
                        return;
                    }
                }
                p.query = q;
                p.refilter();
                cx.notify();
            }
            InputEvent::Submit | InputEvent::Nav(NavKey::Tab) => p.nav(Nav::Enter, cx),
            InputEvent::Nav(NavKey::Up) => p.nav(Nav::Up, cx),
            InputEvent::Nav(NavKey::Down) => p.nav(Nav::Down, cx),
            InputEvent::Nav(NavKey::Escape) => p.nav(Nav::Escape, cx),
            _ => {}
        })
        .detach();
        // Mất focus (Alt+Tab, click sang cửa sổ khác…) → đóng.
        cx.observe_window_activation(window, |p: &mut ClipPopup, window, cx| {
            if window.is_window_active() {
                p.was_active = true;
            } else if p.was_active {
                cx.defer(|cx| dismiss(false, cx));
            }
        })
        .detach();
        ClipPopup {
            items: all.clone(),
            all,
            folded,
            input,
            query: String::new(),
            selected: 0,
            scroll: ScrollHandle::new(),
            was_active: false,
        }
    }

    fn refilter(&mut self) {
        let q = ui::fold_vn(self.query.trim());
        self.items = self
            .all
            .iter()
            .zip(&self.folded)
            .filter(|(_, f)| q.is_empty() || f.contains(&q))
            .map(|(e, _)| e.clone())
            .collect();
        self.selected = 0;
        self.scroll.scroll_to_item(0);
    }

    fn nav(&mut self, nav: Nav, cx: &mut Context<Self>) {
        let n = self.items.len();
        let step = |p: &mut ClipPopup, d: isize| {
            if n > 0 {
                p.selected = (p.selected as isize + d).clamp(0, n as isize - 1) as usize;
                p.scroll.scroll_to_item(p.selected);
            }
        };
        let mut chosen: Option<Option<String>> = None; // Some(Some(text)) = dán; Some(None) = đóng
        match nav {
            Nav::Up => step(self, -1),
            Nav::Down => step(self, 1),
            Nav::PageUp => step(self, -(MAX_ROWS as isize)),
            Nav::PageDown => step(self, MAX_ROWS as isize),
            // Không có mục khớp → Enter không làm gì (Esc để đóng).
            Nav::Enter => chosen = self.items.get(self.selected).map(|e| Some(e.text.clone())),
            // Số thứ tự không khớp mục nào → bỏ qua (không đóng popup).
            Nav::Pick(i) => chosen = self.items.get(i).map(|e| Some(e.text.clone())),
            // Esc: đang có từ khoá → xoá từ khoá; không thì đóng.
            Nav::Escape => {
                if self.query.is_empty() {
                    chosen = Some(None);
                } else {
                    self.input.update(cx, |i, cx| i.clear(cx));
                    self.query.clear();
                    self.refilter();
                }
            }
        }
        cx.notify();
        match chosen {
            Some(Some(text)) => cx.defer(move |cx| pick(text, cx)),
            Some(None) => cx.defer(|cx| dismiss(true, cx)),
            None => {}
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let m = &k.modifiers;
        let nav = match k.key.as_str() {
            "pageup" => Nav::PageUp,
            "pagedown" => Nav::PageDown,
            d if m.control && !m.alt && d.len() == 1 && matches!(d.as_bytes()[0], b'1'..=b'9') => {
                Nav::Pick((d.as_bytes()[0] - b'1') as usize)
            }
            _ => return,
        };
        cx.stop_propagation();
        self.nav(nav, cx);
    }
}

fn current_items(cx: &App) -> Vec<Entry> {
    let Some(hub) = clip_history::hub(cx) else { return Vec::new() };
    let mut items: Vec<Entry> = hub.read(cx).entries().to_vec();
    items.sort_by_key(|e| (!e.pinned, std::cmp::Reverse(e.ts)));
    items
}

/// Mở popup tại toạ độ màn hình (x, y) — dưới caret / tại chuột. Không đủ chỗ phía dưới → đặt đáy popup
/// ở `top` (mở lên trên, không che dòng đang gõ).
pub fn open(x: i32, y: i32, top: i32, cx: &mut App) {
    open_at(x, y, top, None, cx);
}

fn open_at(x: i32, y: i32, top: i32, in_app: Option<gpui::AnyWindowHandle>, cx: &mut App) {
    close_window(cx);
    cx.set_global(InAppTarget(in_app));
    let items = current_items(cx);
    let rows = items.len().clamp(1, MAX_ROWS) as f32;
    let h = HEADER_H + SEARCH_H + rows * ROW_H + 8.;
    // Giữ popup trong màn hình chứa con trỏ.
    let (mut px_, mut py_) = (x as f32, y as f32);
    if let Some(d) = cx.displays().into_iter().find(|d| d.bounds().contains(&point(px(px_), px(py_)))).or_else(|| cx.primary_display()) {
        let b = d.bounds();
        let (l, t) = (f32::from(b.origin.x), f32::from(b.origin.y));
        let (r, bt) = (l + f32::from(b.size.width), t + f32::from(b.size.height));
        if px_ + W > r {
            px_ = (r - W - 4.).max(l);
        }
        if py_ + h > bt {
            py_ = (top as f32 - h).max(t); // không đủ chỗ phía dưới → mở lên trên
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(point(px(px_), px(py_)), size(px(W), px(h))))),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("zacord".into()),
        ..Default::default()
    };
    match cx.open_window(options, |window, cx| cx.new(|cx| ClipPopup::new(items, window, cx))) {
        Ok(handle) => {
            cx.set_global(PopupWindow(Some(handle)));
            if in_app.is_none() {
                if let Some(hk) = clip_hotkey::get() {
                    hk.set_popup_rect(px_ as i32, py_ as i32, W as i32, h as i32);
                }
            }
            // Lấy focus bàn phím để ô tìm kiếm nhận chữ (kể cả từ bộ gõ tiếng Việt).
            let _ = handle.update(cx, |p, window, cx| {
                window.activate_window();
                let fh = p.input.read(cx).focus_handle(cx);
                window.focus(&fh, cx);
            });
            // Tự đóng sau một lúc (cùng cửa sổ đó — mở lại thì handle khác).
            let id = handle.window_id();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(AUTO_CLOSE).await;
                cx.update(|cx| {
                    if cx.try_global::<PopupWindow>().and_then(|p| p.0).is_some_and(|h| h.window_id() == id) {
                        dismiss(true, cx);
                    }
                });
            })
            .detach();
        }
        Err(e) => {
            log::warn!("Không mở được popup clipboard: {e}");
            if take_in_app(cx).is_none() {
                if let Some(hk) = clip_hotkey::get() {
                    hk.close_popup(true);
                }
            }
        }
    }
}

fn handle(cx: &App) -> Option<WindowHandle<ClipPopup>> {
    cx.try_global::<PopupWindow>().and_then(|p| p.0)
}

fn close_window(cx: &mut App) {
    if let Some(h) = handle(cx) {
        cx.set_global(PopupWindow(None));
        let _ = h.update(cx, |_, window, _| window.remove_window());
    }
}

/// Đóng popup, không dán. `restore_focus`: trả focus về ứng dụng đang dùng (Esc); không trả khi người
/// dùng đã click / chuyển sang chỗ khác.
pub fn dismiss(restore_focus: bool, cx: &mut App) {
    close_window(cx);
    if let Some(target) = take_in_app(cx) {
        // Mở từ chính Zacord: Esc → trả focus cho cửa sổ Zacord (mất focus / click chỗ khác → thôi).
        if restore_focus {
            let _ = target.update(cx, |_, window, _| window.activate_window());
        }
        return;
    }
    if let Some(hk) = clip_hotkey::get() {
        hk.close_popup(restore_focus);
    }
}

/// Chọn mục: ghi clipboard (+ đưa lên đầu lịch sử) → đóng popup → dán vào ứng dụng đang dùng.
fn pick(text: String, cx: &mut App) {
    clip_history::copy_text(text, cx);
    close_window(cx);
    if let Some(target) = take_in_app(cx) {
        // Chính Zacord: trả focus cho cửa sổ rồi dán vào ô đang focus (vừa ghi clipboard ở trên).
        let _ = target.update(cx, |_, window, cx| {
            window.activate_window();
            window.dispatch_action(Box::new(crate::ui::text_input::Paste), cx);
        });
        return;
    }
    if let Some(hk) = clip_hotkey::get() {
        hk.paste();
    }
}

/// Phím từ luồng hotkey (nhấn lại phím tắt khi popup đang mở).
pub fn key(nav: Nav, cx: &mut App) {
    let Some(h) = handle(cx) else {
        if let Some(hk) = clip_hotkey::get() {
            hk.close_popup(false);
        }
        return;
    };
    let _ = h.update(cx, |p, _, cx| p.nav(nav, cx));
}

impl Render for ClipPopup {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(HEADER_H))
            .px(px(12.))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .child(icons::icon("clipboard", 16.0, theme::BLURPLE))
            .child(div().text_size(px(13.)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_BRIGHT)).child("Clipboard"))
            .child(div().flex_1())
            .child(div().text_size(px(11.5)).text_color(rgb(theme::TEXT_DIM)).child(if self.query.is_empty() {
                "↑↓ chọn · Enter / 1–9 dán · Esc đóng"
            } else {
                "↑↓ chọn · Enter dán · Ctrl+1–9 chọn nhanh · Esc xoá tìm"
            }));
        let searching = !self.query.is_empty();
        let search = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(SEARCH_H))
            .px(px(12.))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::BG_CHAT))
            .child(icons::icon("search", 14.0, if searching { theme::BLURPLE } else { theme::TEXT_DIM }))
            .child(div().flex_1().min_w_0().child(self.input.clone()))
            .when(searching, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(rgb(theme::TEXT_DIM))
                        .child(SharedString::from(format!("{}/{}", self.items.len(), self.all.len()))),
                )
            });
        let mut list = div()
            .id("clip-popup-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .p(px(4.));
        if self.items.is_empty() {
            list = list.child(
                div()
                    .p(px(12.))
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_DIM))
                    .child(if self.all.is_empty() { "Chưa có nội dung nào được copy." } else { "Không có mục phù hợp." }),
            );
        }
        for (ix, e) in self.items.iter().enumerate() {
            let selected = ix == self.selected;
            let first_line = e.text.trim().lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            let more_lines = e.text.trim().lines().count() > 1;
            let text = e.text.clone();
            list = list.child(
                div()
                    .id(("clip-popup-row", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(10.))
                    .h(px(ROW_H - 4.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .bg(rgb(if selected { theme::BLURPLE } else { theme::BG_CHAT }))
                    .when(!selected, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .child(
                        div()
                            .w(px(16.))
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(rgb(if selected { theme::WHITE } else { theme::TEXT_DIM }))
                            .child(SharedString::from(if ix < 9 { (ix + 1).to_string() } else { String::new() })),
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
                                    .truncate()
                                    .text_size(px(13.5))
                                    .text_color(rgb(if selected { theme::WHITE } else { theme::TEXT_BRIGHT }))
                                    .child(SharedString::from(ui::ellipsize(&first_line, 200))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(11.))
                                    .text_color(rgb(if selected { 0xe3e5ff } else { theme::TEXT_DIM }))
                                    .when(e.pinned, |d| d.child(icons::icon("pin", 11.0, if selected { theme::WHITE } else { theme::YELLOW })))
                                    .child(SharedString::from(format!(
                                        "{} ký tự{}",
                                        e.text.chars().count(),
                                        if more_lines { " · nhiều dòng" } else { "" }
                                    ))),
                            ),
                    )
                    .on_mouse_move(cx.listener(move |p, _, _, cx| {
                        if p.selected != ix {
                            p.selected = ix;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        let text = text.clone();
                        cx.defer(move |cx| pick(text, cx));
                    })),
            );
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(Self::on_key))
            .bg(rgb(theme::BG_SIDEBAR))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .font_family(theme::FONT_UI)
            .text_color(rgb(theme::TEXT))
            .child(header)
            .child(search)
            .child(list)
    }
}
