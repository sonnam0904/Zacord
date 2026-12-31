// SPDX-License-Identifier: GPL-3.0-or-later
//
// Phần DỰNG ELEMENT của MessageView (header, danh sách tin, nội dung theo loại, menu ngữ cảnh,
// thanh action nổi, ô nhập + popup gợi ý). Trạng thái/logic nằm ở `message_view.rs`.

use std::ops::Range;

use std::time::Duration;

use chrono::{Local, TimeZone};
use gpui::{
    Animation, AnimationExt, AnyElement, App, Context, Div, Edges, ElementId, FontWeight, HighlightStyle, InteractiveText, List, MouseButton,
    MouseDownEvent, SharedString, Size, Stateful, StyledText, Window, anchored, deferred, div, prelude::*, px, rgb,
};

use crate::bridge::{FriendSource, Kind, Reader, StickerInfo, ThreadType};
use crate::theme;
use crate::ui::{audio_player, sticker_anim};
use crate::ui::images::{self, jxl_to_jpg};
use crate::ui::media_picker::PickerTab;
use crate::ui::message_view::{
    EMOJI_LIST, Item, MenuKind, MessageView, MsgRow, QUICK_REACTIONS, Submenu, time_text,
};
use crate::ui::reminders::reminder_when_text;
use crate::ui::emoji::emoji;
use crate::ui::{self, AppEvent, icons};

const INPUT_H: f32 = 44.0;
/// Thời lượng nền nhấn khi nhảy tới một tin: giữ sáng ~35% đầu rồi mờ dần về trong suốt.
pub(super) const FLASH_MS: u64 = 2200;
/// Thời lượng hiệu ứng "vừa nhận cảm xúc": chip nảy lên + emoji bay lên mờ dần.
pub(super) const REACTION_FX_MS: u64 = 900;

/// Thẻ nền kiểu embed (file/call/contact): nền sidebar, viền mảnh, bo 8, sáng khi hover.
fn card(id: impl Into<gpui::ElementId>, max_w: f32) -> Stateful<Div> {
    div()
        .id(id)
        .max_w(px(max_w))
        .flex()
        .items_center()
        .bg(rgb(theme::BG_SIDEBAR))
        .border_1()
        .border_color(rgb(theme::BG_PANEL))
        .rounded(px(8.))
        .hover(|s| s.bg(rgb(theme::BG_CHAT)))
}

fn card_title(text: impl Into<SharedString>) -> Div {
    div().truncate().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::LINK)).child(text.into())
}

fn card_meta(text: impl Into<SharedString>) -> Div {
    div().truncate().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(text.into())
}

/// Bỏ tiền tố "Đặt lịch hẹn cho tin " + cặp nháy kép khỏi tiêu đề nhắc hẹn → nội dung tin gốc.
fn reminder_body(full_title: &str) -> String {
    const MARKER: &str = "Đặt lịch hẹn cho tin ";
    let mut body = full_title.to_string();
    if let Some(rest) = full_title.strip_prefix(MARKER) {
        let rest = rest.trim();
        let rest = rest.strip_suffix('"').unwrap_or(rest);
        body = rest.strip_prefix('"').unwrap_or(rest).to_string();
    }
    if body.is_empty() { "(không tiêu đề)".to_string() } else { body }
}


/// Chiều cao dòng tên + giờ ở đầu nhóm tin.
const HEADER_LINE: f32 = 20.0;
/// Đẩy chữ giờ (nhỏ hơn) xuống chút để chân chữ ngang chân chữ tên.
const HEADER_TIME_NUDGE: f32 = 2.0;
/// Danh sách tin hẹp hơn mức này → thanh action gọn (❤️ 👍 ↩ ⋯).
pub(super) const COMPACT_BAR_W: f32 = 560.;

impl MessageView {
    // ---- header ----------------------------------------------------------------------------

    /// Thanh header của hội thoại (# tên + toolbar icon + ô tìm kiếm). MainWindow đặt nó thành thanh
    /// trải hết bề ngang (chat + sidebar phải).
    pub fn render_header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let has_thread = !self.thread_id.is_empty();
        let title: SharedString =
            if has_thread { self.title.clone().into() } else { "Chọn một cuộc trò chuyện".into() };

        div()
            .h(px(48.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(16.))
            .pr(px(12.))
            .bg(rgb(theme::BG_CHAT))
            .border_b_1()
            .border_color(rgb(theme::BORDER_CHAT))
            .child(
                // Nhóm: "#" (kênh); chat 1-1: "@" (như tin nhắn trực tiếp của Discord).
                div()
                    .text_size(px(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_FAINT))
                    .child(if self.ty == ThreadType::Group { "#" } else { "@" }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(16.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(title),
            )
            .when(self.is_oa, |d| d.child(ui::oa_badge()))
            .when(self.is_stranger, |d| d.child(ui::stranger_badge()))
            .child(div().flex_1())
            // Bộ icon toolbar. Gọi/Video là CHỖ ĐẶT SẴN (chưa nối hành động).
            .child(ui::icon_button("hdr-phone", "phone", "Gọi thoại"))
            .child(ui::icon_button("hdr-video", "video", "Gọi video"))
            // OA: Chặn / Bỏ chặn (đỏ khi đang chặn). Trạng thái chưa nạp xong → vẫn hiện, bấm = chặn.
            .when(self.is_oa && has_thread, |d| {
                let blocked = self.oa_blocked == Some(true);
                d.child(
                    ui::icon_button_colored(
                        "hdr-block-oa",
                        "block",
                        if blocked { theme::RED } else { theme::TEXT_MUTED },
                        if blocked { "Bỏ chặn Official Account" } else { "Chặn Official Account" },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_block_oa(cx))),
                )
            })
            // Ghim hội thoại: bấm → MainWindow ghim/bỏ ghim ở ConversationList + đồng bộ server.
            .child(
                ui::icon_button_colored(
                    "hdr-pin",
                    "pin",
                    if self.pin_active { theme::BLURPLE } else { theme::TEXT_MUTED },
                    if self.pin_active { "Bỏ ghim hội thoại" } else { "Ghim hội thoại" },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.thread_id.is_empty() {
                        cx.emit(AppEvent::TogglePin { thread_id: this.thread_id.clone(), ty: this.ty });
                    }
                })),
            )
            // Chat 1-1 → "Thêm vào nhóm": chọn nhóm để thêm người đang chat.
            .when(has_thread && self.ty == ThreadType::User && !self.is_oa && !self.my_ids.contains(&self.thread_id), |d| {
                d.child(
                    ui::icon_button("hdr-add-to-group", "addgroup", "Thêm vào nhóm")
                        .on_click(cx.listener(|this, _, _, cx| this.add_to_group_flow(cx))),
                )
            })
            // Nhóm → "Thêm thành viên" (dialog chọn bạn bè). Chat 1-1 → nút KẾT BẠN: đã là bạn thì tô
            // xanh (cùng màu nút ghim đang bật); bấm → mở hồ sơ (gửi/huỷ lời mời kết bạn ở đó). OA, chat với chính mình → ẩn.
            .map(|d| match self.ty {
                ThreadType::Group => d.child(
                    ui::icon_button("hdr-add", "addmember", "Thêm thành viên")
                        .on_click(cx.listener(|this, _, _, cx| this.add_member_flow(cx))),
                ),
                ThreadType::User if !self.is_oa && !self.my_ids.contains(&self.thread_id) => {
                    let is_friend = !self.is_stranger;
                    d.child(
                        ui::icon_button_colored(
                            "hdr-friend",
                            "addmember",
                            if is_friend { theme::BLURPLE } else { theme::TEXT_MUTED },
                            if is_friend { "Đã là bạn bè" } else { "Kết bạn" },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.thread_id.is_empty() {
                                cx.emit(AppEvent::OpenProfile {
                                    uid: this.thread_id.clone(),
                                    name: this.title.clone(),
                                    avatar: String::new(),
                                    source: FriendSource::Chat,
                                });
                            }
                        })),
                    )
                }
                ThreadType::User => d,
            })
            // Bấm → đóng/mở sidebar phải.
            .child(ui::icon_button("hdr-members", "members", "Thành viên").on_click(cx.listener(|this, _, _, cx| {
                if !this.thread_id.is_empty() {
                    cx.emit(AppEvent::ToggleInfoPanel);
                }
            })))
            // Hộp thư đến: chuyển lên thanh tiêu đề, cạnh ô tìm kiếm (MainWindow::render_titlebar).
            .into_any_element()
    }

    // ---- khung chat --------------------------------------------------------------------------

    pub(super) fn render_chat(&mut self, messages: List, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        let completer = self.completer.is_visible().then(|| {
            let (hover, choose) = (weak.clone(), weak.clone());
            self.completer.render(
                move |ix, _, cx| {
                    hover
                        .update(cx, |this, cx| {
                            if this.completer.selected() != ix {
                                this.completer.set_selected(ix);
                                cx.notify();
                            }
                        })
                        .ok();
                },
                move |payload, _, cx| {
                    choose.update(cx, |this, cx| this.apply_completion(payload, cx)).ok();
                },
                cx,
            )
        });
        let menu = self.render_menu(cx);

        let tray = self.render_attachment_tray(cx);
        let status = self.render_send_status(cx);
        let overlay_open = self.picker_open || self.plus_menu_open;
        let select_bar = self.render_select_bar(cx);

        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_CHAT))
            .when(select_bar.is_some(), |d| d.track_focus(&self.select_focus))
            // Esc: thôi chọn tin / thôi sửa tin.
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" || (this.selected.is_none() && this.editing.is_none()) {
                    return;
                }
                cx.stop_propagation();
                this.cancel_select(cx);
                this.cancel_edit(cx);
                let focus = this.input_focus_handle(cx);
                window.focus(&focus, cx);
            }))
            // Kéo-thả file từ trình quản lý file vào khu chat → khay chờ gửi.
            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                this.add_attachments(paths.paths().to_vec(), cx)
            }))
            // Tin đã ghim.
            .children(self.render_pin_bar(cx))
            // Danh sách tin (cuộn).
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .pt(px(8.))
                    .child(messages)
                    .child(super::chat_scrollbar::render(cx.entity(), self.list_state.clone()))
                    // Đang xem tin cũ (không bám đáy) → nút mũi tên nhảy nhanh xuống tin mới nhất.
                    .when(self.is_scrolled_up(), |d| {
                        d.child(
                            div()
                                .id("jump-latest")
                                .absolute()
                                .right(px(24.))
                                .bottom(px(14.))
                                .size(px(38.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(rgb(theme::BG_SIDEBAR))
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .shadow_lg()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BLURPLE)))
                                .occlude()
                                .child(icons::icon("arrow-down", 20.0, theme::TEXT_BRIGHT))
                                .tooltip(ui::tip("Xuống tin nhắn mới nhất"))
                                .on_click(cx.listener(|this, _, _, cx| this.jump_to_latest(cx))),
                        )
                    })
                    .children(self.render_pin_list(cx)),
            )
            // Thanh gợi ý sticker (hiện khi gõ text).
            .when(!self.suggest.is_empty(), |d| {
                let mut bar = div()
                    .flex_none()
                    .flex()
                    .gap(px(6.))
                    .px(px(16.))
                    .py(px(6.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .border_t_1()
                    .border_color(rgb(theme::BORDER))
                    .overflow_hidden();
                for (ix, sticker) in self.suggest.clone().iter().enumerate() {
                    bar = bar.child(
                        div()
                            .id(("suggest", ix))
                            .flex_none()
                            .rounded(px(8.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                            .child(images::contain(&sticker.url, 48.0, 48.0, cx))
                            .tooltip(ui::tip("Gửi sticker"))
                            .on_click(cx.listener(move |this, _, _, cx| this.send_suggested_sticker(ix, cx))),
                    );
                }
                d.child(bar)
            })
            // Banner "đang sửa" / "đang trả lời".
            .when_some(self.edit_hint().or_else(|| self.reply.as_ref().map(|(label, _)| label.clone())), |d, label| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .pl(px(16.))
                        .pr(px(12.))
                        .py(px(6.))
                        .bg(rgb(theme::BG_SIDEBAR))
                        .border_t_1()
                        .border_color(rgb(theme::BORDER))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(SharedString::from(label)),
                        )
                        .child(
                            div()
                                .id("reply-cancel")
                                .size(px(22.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                                .child(icons::icon("close", 14.0, theme::TEXT_DIM))
                                .tooltip(ui::tip(if self.editing.is_some() { "Huỷ sửa" } else { "Huỷ trả lời" }))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_edit(cx);
                                    this.cancel_reply(cx);
                                })),
                        ),
                )
            })
            .children(status)
            .children(tray)
            // Bảng chọn / menu [+] đang mở: lớp trong suốt phủ khu chat, bấm ra ngoài → đóng. Ô nhập vẽ
            // SAU lớp này nên vẫn gõ được trong lúc chọn emoji.
            .when(overlay_open, |d| {
                d.child(div().id("picker-backdrop").absolute().inset_0().occlude().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_picker(window, cx);
                    }),
                ))
            })
            // Input bar: [+]  input  [sticker][GIF][emoji] — popup gợi ý nổi ngay phía trên. Đang chọn tin → thanh chọn.
            .map(|d| match select_bar {
                Some(bar) => d.child(bar),
                None => d.child(
                div()
                    .flex_none()
                    .relative()
                    .px(px(16.))
                    .pb(px(24.))
                    .when(self.picker_open, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right(px(16.))
                                .bottom(gpui::relative(1.)).mb(px(8.))
                                .child(self.picker.clone()),
                        )
                    })
                    .when(self.plus_menu_open, |d| {
                        d.child(
                            div()
                                .absolute()
                                .left(px(16.))
                                .bottom(gpui::relative(1.)).mb(px(8.))
                                .w(px(220.))
                                .p(px(8.))
                                .bg(rgb(theme::BG_MENU))
                                .border_1()
                                .border_color(rgb(theme::BORDER))
                                .rounded(px(8.))
                                .shadow_lg()
                                .occlude()
                                .child(
                                    Self::menu_item("plus-upload", "upload", "Tải Lên Tệp", true)
                                        .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                                )
                                .child(
                                    Self::menu_item("plus-schedule", "calendar-send", "Lên Lịch Tin Nhắn", true)
                                        .on_click(cx.listener(|this, _, _, cx| this.open_schedule(cx))),
                                ),
                        )
                    })
                    .children(completer.map(|popup| {
                        div().absolute().left(px(16.)).right(px(16.)).bottom(gpui::relative(1.)).mb(px(8.)).child(popup)
                    }))
                    .child(
                        div()
                            // Cao dần theo số dòng đang soạn; các nút ở lại hàng cuối.
                            .min_h(px(INPUT_H))
                            .flex()
                            .items_end()
                            .pr(px(8.))
                            .rounded(px(8.))
                            .bg(rgb(theme::BG_INPUT))
                            .child(
                                div()
                                    .id("input-plus")
                                    .size(px(24.))
                                    .ml(px(10.))
                                    .mr(px(10.))
                                    .mb(px((INPUT_H - 24.) / 2.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(rgb(theme::TEXT_MUTED))
                                    .hover(|s| s.bg(rgb(theme::TEXT)))
                                    .cursor_pointer()
                                    .child(icons::icon("plus", 16.0, theme::BG_SIDEBAR))
                                    .tooltip(ui::tip("Đính kèm tệp / ảnh"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if !this.thread_id.is_empty() {
                                            this.plus_menu_open = !this.plus_menu_open;
                                            this.picker_open = false;
                                            cx.notify();
                                        }
                                    })),
                            )
                            // Chữ 15px → dòng 22px: đệm để một dòng nằm giữa ô.
                            .child(div().flex().flex_1().min_w_0().py(px((INPUT_H - 22.) / 2.)).child(self.input.clone()))
                            .child(
                                Self::input_icon("input-sticker", "sticker", "Sticker").on_click(cx.listener(
                                    |this, _, window, cx| this.toggle_picker(PickerTab::Sticker, window, cx),
                                )),
                            )
                            .child(Self::input_glyph("input-gif", "GIF", "Ảnh động").on_click(cx.listener(
                                |this, _, window, cx| this.toggle_picker(PickerTab::Gif, window, cx),
                            )))
                            .child(Self::input_icon("input-emoji", "smiley", "Emoji").on_click(cx.listener(
                                |this, _, window, cx| this.toggle_picker(PickerTab::Emoji, window, cx),
                            ))),
                    ),
            ),
            })
            .children(menu)
    }

    /// Khay file chờ gửi (phía trên ô nhập): mỗi file một thẻ — ảnh thì có thumbnail — kèm nút ✕.
    /// Dòng tóm tắt một tin ghim: ảnh / video có chú thích thì hiện chú thích; gộp về một dòng.
    fn pin_text(m: &crate::bridge::Message) -> (SharedString, String) {
        let pc = crate::bridge::parse_content(m);
        let caption = match pc.kind {
            Kind::Photo => pc.title.trim(),
            Kind::Video => pc.text.trim(),
            _ => "",
        };
        let text = if caption.is_empty() { pc.summary() } else { format!("{} {caption}", if pc.kind == Kind::Photo { "🖼" } else { "🎬" }) };
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let thumb = if matches!(pc.kind, Kind::Photo | Kind::Video | Kind::Gif) { jxl_to_jpg(&pc.thumb_url) } else { String::new() };
        (if text.is_empty() { "Tin nhắn".into() } else { text.into() }, thumb)
    }

    /// Thanh "Tin đã ghim" ở đầu khung chat (kiểu Telegram): bấm → cuộn tới tin đang hiện, rồi chuyển sang tin ghim
    /// kế; từ 2 tin ghim có nút xổ danh sách.
    fn render_pin_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let total = self.pins.len();
        let ix = self.pin_ix.min(total.checked_sub(1)?);
        let (text, thumb) = Self::pin_text(&self.pins[ix]);
        let mut title = if total > 1 { format!("Tin đã ghim {}/{total}", ix + 1) } else { "Tin đã ghim".to_string() };
        if self.pins[ix].pin_only_me {
            title.push_str(" · riêng tôi");
        }
        // Vạch trái chia đoạn theo số tin ghim (tối đa 4 đoạn), đoạn sáng = vị trí tin đang hiện.
        let segments = total.min(4);
        let lit = ix * segments / total;
        let marks = div().w(px(2.)).h(px(34.)).flex_none().flex().flex_col().gap(px(2.)).children((0..segments).map(|i| {
            div().flex_1().rounded(px(1.)).bg(if i == lit { rgb(theme::BLURPLE).into() } else { theme::alpha(theme::BLURPLE, 0.35) })
        }));
        let open = self.pins_open;
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .pl(px(14.))
                .pr(px(12.))
                .h(px(48.))
                .bg(rgb(theme::BG_SIDEBAR))
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .child(
                    div()
                        .id("pin-bar")
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .child(marks)
                        .when(!thumb.is_empty(), |d| d.child(images::cover(&thumb, 34.0, 34.0, 4.0, cx)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::BLURPLE))
                                        .child(SharedString::from(title)),
                                )
                                .child(div().truncate().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(text)),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.jump_to_shown_pin(cx))),
                )
                .child(
                    div()
                        .id("pin-unpin")
                        .size(px(30.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                        .child(icons::icon("pin", 16.0, theme::TEXT_MUTED))
                        .tooltip(ui::tip("Bỏ ghim tin này"))
                        .on_click(cx.listener(move |this, _, _, cx| this.unpin_at(ix, cx))),
                )
                .when(total > 1, |d| {
                    d.child(
                        div()
                            .id("pin-list-toggle")
                            .size(px(30.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon(if open { "close" } else { "chevron-down" }, 18.0, theme::TEXT_MUTED))
                            .tooltip(ui::tip(if open { "Đóng danh sách" } else { "Xem mọi tin đã ghim" }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pins_open = !this.pins_open;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    /// Danh sách mọi tin ghim, xổ xuống dưới thanh ghim. Bấm một tin → cuộn tới tin đó.
    fn render_pin_list(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.pins_open || self.pins.len() < 2 {
            return None;
        }
        let mut list = div()
            .id("pin-list")
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .max_h(px(320.))
            .overflow_y_scroll()
            .occlude()
            .bg(rgb(theme::BG_SIDEBAR))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .shadow_lg()
            .py(px(4.));
        for (ix, m) in self.pins.iter().enumerate() {
            let (text, thumb) = Self::pin_text(m);
            let who = if self.is_mine(m) { "Bạn".to_string() } else { m.sender_name.clone() };
            let when = if m.ts > 0 { format!("{} {}", super::message_view::time_text(m.ts), super::message_view::day_key(m.ts)) } else { String::new() };
            list = list.child(
                div()
                    .id(("pin-item", ix))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .py(px(6.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(icons::icon("pin", 14.0, theme::TEXT_MUTED))
                    .when(!thumb.is_empty(), |d| d.child(images::cover(&thumb, 34.0, 34.0, 4.0, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .text_size(px(12.))
                                    .child(div().min_w_0().truncate().text_color(rgb(theme::TEXT_BRIGHT)).child(SharedString::from(who)))
                                    .child(div().flex_none().text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(when)))
                                    .when(m.pin_only_me, |d| d.child(div().flex_none().text_color(rgb(theme::BLURPLE)).child("riêng tôi"))),
                            )
                            .child(div().truncate().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(text)),
                    )
                    .child(
                        div()
                            .id(("pin-item-unpin", ix))
                            .size(px(26.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon("close", 14.0, theme::TEXT_MUTED))
                            .tooltip(ui::tip("Bỏ ghim tin này"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.unpin_at(ix, cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.jump_to_pin(ix, cx))),
            );
        }
        Some(list.into_any_element())
    }

    fn render_attachment_tray(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let cards = self.attachments.iter().enumerate().map(|(ix, path)| {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            let size = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
            let is_image = matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp");
            let preview = if is_image {
                div()
                    .size(px(120.))
                    .flex_none()
                    .rounded(px(4.))
                    .overflow_hidden()
                    .bg(rgb(theme::BG_CHAT))
                    .child(gpui::img(path.clone()).size_full().object_fit(gpui::ObjectFit::Contain))
                    .into_any_element()
            } else {
                div()
                    .size(px(120.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .rounded(px(4.))
                    .bg(rgb(theme::BG_CHAT))
                    .child(icons::icon("file", 44.0, theme::TEXT_MUTED))
                    .child(card_meta(ext.to_uppercase()))
                    .into_any_element()
            };
            div()
                .id(("attachment", ix))
                .relative()
                .w(px(136.))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(8.))
                .rounded(px(6.))
                .bg(rgb(theme::BG_PANEL))
                .child(preview)
                .child(div().truncate().text_size(px(12.)).text_color(rgb(theme::TEXT)).child(name))
                .child(card_meta(ui::human_size(size)))
                .child(
                    div()
                        .id(("attachment-remove", ix))
                        .absolute()
                        .top(px(2.))
                        .right(px(2.))
                        .size(px(24.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .bg(rgb(theme::BG_SIDEBAR))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::RED)))
                        .child(icons::icon("trash", 14.0, theme::TEXT))
                        .tooltip(ui::tip("Bỏ tệp này"))
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_attachment(ix, cx))),
                )
        });
        Some(
            div()
                .id("attachment-tray")
                .flex_none()
                .flex()
                .items_start()
                .gap(px(10.))
                .mx(px(16.))
                .p(px(10.))
                .rounded_t(px(8.))
                .bg(rgb(theme::BG_INPUT))
                .border_b_1()
                .border_color(rgb(theme::SEP))
                .overflow_x_scroll()
                .children(cards)
                .into_any_element(),
        )
    }

    /// Dòng trạng thái gửi (đang gửi tệp… / lỗi gửi) phía trên ô nhập.
    fn render_send_status(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (text, color): (String, u32) = match (&self.send_error, self.uploads) {
            (Some(error), _) => (error.clone(), theme::RED),
            (None, n) if n > 0 => {
                let text = match self.upload_totals() {
                    // Đã tải đủ lên Zalo — còn chờ Zalo xử lý (video/file) rồi tin mới hiện.
                    Some((sent, total)) if sent >= total => {
                        format!("Đã tải lên {} — Zalo đang xử lý tệp…", ui::human_size(total as i64))
                    }
                    Some((sent, total)) => format!(
                        "Đang gửi… {}% ({} / {})",
                        sent * 100 / total,
                        ui::human_size(sent as i64),
                        ui::human_size(total as i64)
                    ),
                    None => "Đang gửi…".to_string(),
                };
                (text, theme::TEXT_MUTED)
            }
            _ if self.forwarding > 0 => ("Đang chuyển tiếp…".into(), theme::TEXT_MUTED),
            _ => match &self.send_notice {
                Some(notice) => (notice.clone(), theme::GREEN),
                None => return None,
            },
        };
        let is_error = self.send_error.is_some();
        let progress = if !is_error && self.uploads > 0 {
            self.upload_totals().map(|(sent, total)| (sent as f32 / total as f32).clamp(0.0, 1.0))
        } else {
            None
        };
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(16.))
                .py(px(6.))
                .text_size(px(13.))
                .text_color(rgb(color))
                .child(div().flex_1().min_w_0().truncate().child(text))
                // Thanh tiến độ mảnh bên phải khi đang tải tệp lên.
                .when_some(progress, |d, frac| {
                    d.child(
                        div()
                            .flex_none()
                            .w(px(160.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(rgb(theme::BG_INPUT))
                            .child(div().h_full().rounded_full().bg(rgb(theme::BLURPLE)).w(gpui::relative(frac))),
                    )
                })
                .when(is_error, |d| {
                    d.child(
                        div()
                            .id("send-error-dismiss")
                            .size(px(22.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon("close", 14.0, theme::TEXT_DIM))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.send_error = None;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn input_icon(id: &'static str, icon: &'static str, tooltip: &'static str) -> Stateful<Div> {
        div()
            .id(id)
            .group(id)
            .w(px(40.))
            .h(px(INPUT_H))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .child(icons::icon(icon, 22.0, theme::TEXT_MUTED).group_hover(id, |s| s.text_color(rgb(theme::TEXT))))
            .tooltip(ui::tip(tooltip))
    }

    fn input_glyph(id: &'static str, glyph: &'static str, tooltip: &'static str) -> Stateful<Div> {
        div()
            .id(id)
            .w(px(40.))
            .h(px(INPUT_H))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(if glyph == "GIF" { 13. } else { 18. }))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(theme::TEXT_MUTED))
            .cursor_pointer()
            .hover(|s| s.text_color(rgb(theme::TEXT)))
            .child(glyph)
            .tooltip(ui::tip(tooltip))
    }

    // ---- các dòng của danh sách ----------------------------------------------------------------

    pub(super) fn render_item(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let this = &*self;
        match this.items.get(ix) {
            None => div().into_any_element(),
            // Divider ngày.
            Some(Item::DateDivider(day)) => div()
                .w_full()
                .px(px(16.))
                .py(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().h(px(1.)).bg(rgb(theme::LINE)))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_DIM))
                        .child(SharedString::from(day.clone())),
                )
                .child(div().flex_1().h(px(1.)).bg(rgb(theme::LINE)))
                .into_any_element(),
            // Vạch đỏ "N tin nhắn mới".
            Some(Item::Unread(count)) => div()
                .w_full()
                .px(px(16.))
                .py(px(6.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().h(px(1.)).bg(rgb(theme::RED)))
                .child(
                    div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(theme::RED)).child(
                        SharedString::from(if *count > 0 {
                            format!("{count} tin nhắn mới")
                        } else {
                            "Tin nhắn mới".to_string()
                        }),
                    ),
                )
                .into_any_element(),
            Some(Item::Message(row)) => {
                if !row.recalled && row.pc.kind == Kind::System {
                    this.render_system_row(row, cx)
                } else if !row.recalled && row.pc.kind == Kind::FriendCard {
                    this.render_friend_card(row, cx)
                } else {
                    this.render_message_row(row, cx)
                }
            }
        }
    }

    /// Thiệp "Bạn vừa kết bạn với X": banner chào mừng canh giữa (ảnh thiệp + avatar người bạn mới +
    /// lời chào) + sticker chào gợi ý và nút gửi — thay cho thẻ "Tệp" khó hiểu.
    fn render_friend_card(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        const W: f32 = 420.0;
        const BANNER_H: f32 = 150.0;
        let pc = &row.pc;
        let uid = row.uid;
        let key = row.uid as usize;
        let name = row.who.clone();
        let when = Local
            .timestamp_millis_opt(row.msg.ts)
            .single()
            .map(|d| d.format("%H:%M %d/%m/%Y").to_string())
            .unwrap_or_default();
        let sticker = (!pc.card_sticker_id.is_empty()).then(|| match self.sticker_urls.get(&pc.card_sticker_id) {
            Some(info) => sticker_anim::sticker(("card-sticker", key), info, 64.0, cx),
            None => div().size(px(64.)).flex().items_center().justify_center().child(emoji("👋", 40.0)).into_any_element(),
        });
        let banner = div()
            .relative()
            .w(px(W))
            .h(px(BANNER_H + 36.))
            .flex_none()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(W))
                    .h(px(BANNER_H))
                    .rounded_t(px(12.))
                    .overflow_hidden()
                    .bg(rgb(theme::BLURPLE))
                    // GPUI không cắt ảnh theo góc bo của khung cha → ảnh tự bo 2 góc trên.
                    .when(!pc.card_banner.is_empty(), |d| d.child(images::cover_top(&pc.card_banner, W, BANNER_H, 12.0, cx))),
            )
            // Avatar người bạn mới, nhô xuống dưới mép banner.
            .child(
                div()
                    .absolute()
                    .left(px(W / 2. - 36.))
                    .top(px(BANNER_H - 36.))
                    .rounded_full()
                    .border_4()
                    .border_color(rgb(theme::BG_SIDEBAR))
                    .child(images::avatar(&pc.card_avatar, &name, 64.0, cx)),
            );
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(16.))
            .py(px(10.))
            .child(
                div()
                    .w(px(W))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .rounded(px(12.))
                    .overflow_hidden()
                    .bg(rgb(theme::BG_SIDEBAR))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .child(banner)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.))
                            .px(px(20.))
                            .pt(px(8.))
                            .pb(px(16.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(emoji("🤝", 20.0))
                                    .child(
                                        div()
                                            .text_size(px(16.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(theme::TEXT_BRIGHT))
                                            .child(SharedString::from(pc.card_text.clone())),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .text_center()
                                    .child("Gửi lời chào để bắt đầu trò chuyện nhé!"),
                            )
                            .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(when)))
                            .when_some(sticker, |d, sticker| {
                                d.child(
                                    div()
                                        .id(("card-greet", key))
                                        .mt(px(6.))
                                        .flex()
                                        .items_center()
                                        .gap(px(10.))
                                        .pl(px(6.))
                                        .pr(px(16.))
                                        .py(px(4.))
                                        .rounded(px(10.))
                                        .bg(rgb(theme::BLURPLE))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(theme::BLURPLE_DARK)))
                                        .child(sticker)
                                        .child(
                                            div()
                                                .text_size(px(14.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(theme::WHITE))
                                                .child(SharedString::from(pc.card_button.clone())),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| this.send_card_sticker(uid, cx))),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    /// Dòng thông báo hệ thống kiểu Discord: canh giữa, chữ mờ nhỏ, không avatar/tên.
    fn render_system_row(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let text = if row.text.is_empty() { "Thông báo".to_string() } else { row.text.clone() };
        let pc = &row.pc;
        let key = row.uid as usize;
        let line = |t: String| div().text_center().text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(t));
        let mut col = div().w_full().px(px(40.)).py(px(6.)).flex().flex_col().items_center().gap(px(6.));
        if pc.convo_card {
            // Mở đầu Convo (như Lotus): "Chủ đề thảo luận" → thẻ "X đã tạo convo mới" + 4 nút.
            let pill = |id: &'static str, label: &'static str| {
                div()
                    .id((id, key))
                    .w(px(150.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .text_center()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::LINK))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(label)
            };
            let link = pc.url.clone();
            let buttons = div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(pill("convo-add", "Thêm người").on_click(cx.listener(|this, _, _, cx| this.add_member_flow(cx))))
                        .child(pill("convo-link", "Sao chép link mời").on_click(
                            cx.listener(move |this, _, _, cx| this.copy_invite_link(link.clone(), cx)),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(pill("convo-name", "Đặt tên Convo").on_click(cx.listener(|this, _, _, cx| this.rename_group_flow(cx))))
                        .child(pill("convo-photo", "Đặt ảnh Convo").on_click(cx.listener(|this, _, _, cx| {
                            this.flash_notice("Zacord chưa hỗ trợ đặt ảnh Convo — hãy đặt từ app Lotus Chat", cx)
                        }))),
                );
            col = col.child(line("Chủ đề thảo luận".into())).child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.))
                    .p(px(6.))
                    .rounded(px(8.))
                    .bg(rgb(theme::BG_PANEL))
                    .child(div().py(px(2.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT)).child(SharedString::from(text)))
                    .child(buttons),
            );
            return col.into_any_element();
        }
        if pc.group_card {
            // Nhóm vừa tạo (như Lotus): lời mời + [Thêm người] [Sao chép link mời].
            let link = pc.url.clone();
            let btn = |id: &'static str, label: &'static str| {
                div()
                    .id((id, key))
                    .w(px(150.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .text_center()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::LINK))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(label)
            };
            return col
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .p(px(8.))
                        .max_w(px(340.))
                        .rounded(px(8.))
                        .bg(rgb(theme::BG_PANEL))
                        .child(div().text_center().text_color(rgb(theme::TEXT)).child(SharedString::from(text)))
                        .child(
                            div()
                                .flex()
                                .gap(px(4.))
                                .child(btn("grp-add", "Thêm người").on_click(cx.listener(|this, _, _, cx| this.add_member_flow(cx))))
                                .child(btn("grp-link", "Sao chép link mời").on_click(
                                    cx.listener(move |this, _, _, cx| this.copy_invite_link(link.clone(), cx)),
                                )),
                        ),
                )
                .into_any_element();
        }
        col = col.child(line(text));
        if !pc.thumb_url.is_empty() {
            // Đổi ảnh nhóm → ảnh mới dạng tròn (bấm xem lớn).
            let url = pc.thumb_url.clone();
            col = col.child(
                div()
                    .id(("sys-photo", key))
                    .cursor_pointer()
                    .child(images::avatar(&url, &url, 72.0, cx))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(AppEvent::ViewImages { full: vec![url.clone()], thumb: vec![url.clone()], index: 0 })
                    })),
            );
        }
        col.into_any_element()
    }

    /// Một tin thường. `grouped` = tin tiếp theo của CÙNG người gửi liền trước: ẩn avatar + tên/giờ,
    /// gutter trái chứa GIỜ gửi (hiện khi hover), canh lề trùng cột nội dung tin đầu.
    /// Dòng nhỏ dưới tin tôi gửi: "Đã đọc" (nhóm: kèm ảnh những người đã đọc, bấm để xem danh sách) ở tin mới nhất đã có
    /// người đọc, "Đã gửi" ở tin mới nhất chưa ai đọc.
    fn render_read_mark(&self, row: &MsgRow, cx: &mut Context<Self>) -> Option<AnyElement> {
        const FACES: usize = 6;
        let (uid, read) = (row.uid, self.read_mark == Some(row.uid));
        if !read && self.sent_mark != Some(uid) {
            return None;
        }
        let color = if read { theme::BLURPLE } else { theme::TEXT_DIM };
        let line = div()
            .id(("read-mark", uid as usize))
            .h(px(20.))
            .flex()
            .items_center()
            .gap(px(5.))
            .text_size(px(12.))
            .text_color(rgb(theme::TEXT_DIM))
            .child(icons::icon(if read { "check-all" } else { "check" }, 14.0, color))
            .child(if read { "Đã đọc" } else { "Đã gửi" });
        if !read {
            return Some(line.into_any_element());
        }
        let readers: &[Reader] =
            if self.ty == ThreadType::Group && self.mark_readers.0 == row.msg.msg_id { &self.mark_readers.1 } else { &[] };
        let more = readers.len().saturating_sub(FACES);
        let names = readers.iter().take(20).map(|r| if r.name.is_empty() { r.id.as_str() } else { r.name.as_str() }).collect::<Vec<_>>().join(", ");
        let tip = if names.is_empty() { "Xem ai đã đọc".to_string() } else { format!("{names}{}", if readers.len() > 20 { "…" } else { "" }) };
        Some(
            line.cursor_pointer()
                .hover(|s| s.text_color(rgb(theme::TEXT_BRIGHT)))
                .children(readers.iter().take(FACES).map(|r| images::avatar(&r.avatar, if r.name.is_empty() { &r.id } else { &r.name }, 16.0, cx)))
                .when(more > 0, |d| d.child(SharedString::from(format!("+{more}"))))
                .tooltip(ui::tip(tip))
                .on_click(cx.listener(move |this, _, _, cx| this.show_readers(uid, cx)))
                .into_any_element(),
        )
    }

    fn render_message_row(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let uid = row.uid;
        let key = uid as usize;
        let grouped = row.grouped;
        let flashing = self.flash_uid == Some(uid);
        let from_id = row.msg.from_id.clone();
        let selectable = self.selected.is_some() && self.can_forward(row);
        let picked = selectable && self.is_selected(row);
        let faded = row.undone || (row.recalled && row.pc.kind != Kind::Empty);

        // Gutter trái: avatar (tin đầu) hoặc giờ gửi (tin gộp, chỉ hiện khi hover vào row).
        let gutter: AnyElement = if grouped {
            div()
                .w(px(40.))
                .flex_none()
                .pt(px(4.))
                .text_size(px(10.))
                .text_color(rgb(0x72767d))
                .flex()
                .justify_end()
                .invisible()
                .group_hover("msg-row", |s| s.visible())
                .child(SharedString::from(time_text(row.msg.ts)))
                .into_any_element()
        } else {
            let (profile_id, profile_name, profile_avatar) = (from_id.clone(), row.who.clone(), row.avatar.clone());
            let profile_source = self.friend_source();
            div()
                .id(("msg-avatar", key))
                .flex_none()
                .cursor_pointer()
                .child(images::avatar(&row.avatar, &row.who, 40.0, cx))
                // Click avatar → mở hồ sơ người gửi.
                .on_click(cx.listener(move |_, _, _, cx| {
                    if !profile_id.is_empty() {
                        cx.emit(AppEvent::OpenProfile {
                            uid: profile_id.clone(),
                            name: profile_name.clone(),
                            avatar: profile_avatar.clone(),
                            source: profile_source.clone(),
                        });
                    }
                }))
                .into_any_element()
        };

        // KHÔNG kẹp max-width ở cột: taffy đo chiều cao text theo bề rộng TRƯỚC khi kẹp (ít dòng hơn thực
        // vẽ) → dòng tin thiếu chiều cao, tin sau đè lên tin dài. Lề phải 48px thay cho giới hạn cứng.
        let mut col = div().flex_1().min_w_0().pr(px(48.)).flex().flex_col().items_start().gap(px(2.));

        // Header (tên + giờ) chỉ cho tin ĐẦU của nhóm.
        if !grouped {
            col = col.child(
                // Tên (15px) + giờ (12px) chung MỘT chiều cao dòng rồi canh giữa: `items_baseline` của
                // GPUI không khớp chân chữ khi hai cỡ chữ khác nhau (giờ bị thấp hơn tên ~2px).
                div()
                    .flex()
                    .items_center()
                    .h(px(HEADER_LINE))
                    .gap(px(8.))
                    .child(
                        div()
                            .line_height(px(HEADER_LINE))
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::name_color_in(&self.thread_id, &row.msg.color_id))
                            .child(SharedString::from(row.who.clone())),
                    )
                    .child(
                        div()
                            .line_height(px(HEADER_LINE))
                            .pt(px(HEADER_TIME_NUDGE))
                            .text_size(px(12.))
                            .text_color(rgb(theme::TEXT_DIM))
                            .child(SharedString::from(time_text(row.msg.ts))),
                    ),
            );
        }

        // Tin chuyển tiếp (Lotus): dòng nhỏ "↪ Chuyển tiếp từ …" phía trên nội dung.
        if !row.msg.forward_from.is_empty() {
            col = col.child(
                div()
                    .text_size(px(12.))
                    .italic()
                    .text_color(rgb(theme::TEXT_DIM))
                    .child(SharedString::from(format!("↪ Chuyển tiếp từ {}", row.msg.forward_from))),
            );
        }

        // Preview TRÍCH DẪN (reply): thanh accent trái + trích đoạn tin được trả lời, phía TRÊN nội dung.
        if !row.recalled && row.msg.has_quote() {
            col = col.child(self.render_quote(row, cx));
        }

        // Nội dung (làm mờ nếu đã thu hồi nhưng vẫn giữ nội dung gốc).
        let content = if row.recalled && row.pc.kind == Kind::Empty {
            // Không còn nội dung gốc → chỉ placeholder.
            div()
                .italic()
                .text_color(rgb(theme::TEXT_DIM))
                .flex().items_center().gap(px(6.)).child(emoji("🚫", 15.0)).child("Tin nhắn đã được thu hồi")
                .into_any_element()
        } else if row.msg.lotus && matches!(row.pc.kind, Kind::Video | Kind::File) && !row.pc.text.trim().is_empty() {
            // Lotus: chữ gõ kèm video / tệp → hiện dưới thẻ (như chú thích ảnh).
            let caption = row.pc.text.trim().to_string();
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(self.render_content(row, cx))
                .child(self.render_text(row, &caption, cx))
                .into_any_element()
        } else {
            self.render_content(row, cx)
        };
        // Mờ vừa phải: vẫn đọc được nội dung gốc nhưng phân biệt rõ với tin thường.
        col = col.child(div().max_w_full().when(faded, |d| d.opacity(0.72)).child(content));
        if faded {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .italic()
                    .text_size(px(12.))
                    .text_color(rgb(0xf0868a))
                    .child(emoji("🚫", 12.0))
                    .child("Đã thu hồi"),
            );
        }

        if row.msg.edited && !faded {
            col = col.child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child("(đã chỉnh sửa)"));
        }

        // Chip cảm xúc dưới nội dung (kiểu Discord): [emoji số người]. Chip có cảm xúc của MÌNH → viền +
        // nền xanh; bấm chip = bày tỏ cảm xúc đó / gỡ nếu đang là của mình.
        if !row.reactions.is_empty() {
            let mut chips = div().flex().flex_wrap().gap(px(4.)).pt(px(2.));
            let fx = self.reaction_fx.get(&uid);
            for (ix, r) in row.reactions.iter().enumerate() {
                let fx_gen = fx.filter(|(_, icons)| icons.contains(&r.icon)).map(|(g, _)| *g);
                let icon = r.icon.clone();
                let mine = r.mine;
                let tip_names = self.reaction_names(r);
                let tip_count = r.count;
                let tip_emoji = super::message_view::reaction_emoji(&r.icon).map(str::to_string).unwrap_or_else(|| r.icon.clone());
                let glyph = match super::message_view::reaction_emoji(&r.icon) {
                    Some(e) => self::emoji(e, 15.0).into_any_element(),
                    None if r.icon.chars().any(|c| !c.is_ascii()) => self::emoji(&r.icon, 15.0).into_any_element(),
                    None => div().child(SharedString::from(r.icon.clone())).into_any_element(),
                };
                let (base_bg, base_border) =
                    if mine { (theme::MENTION_BG, theme::BLURPLE) } else { (theme::BG_SIDEBAR, theme::BG_SIDEBAR) };
                let fx_emoji = tip_emoji.clone();
                let chip = div()
                        .id(("reaction", key * 32 + ix))
                        .px(px(8.))
                        .py(px(1.))
                        .rounded(px(10.))
                        .border_1()
                        .map(|d| {
                            if mine {
                                d.bg(rgb(theme::MENTION_BG)).border_color(rgb(theme::BLURPLE)).text_color(rgb(theme::MENTION_FG))
                            } else {
                                d.bg(rgb(theme::BG_SIDEBAR)).border_color(rgb(theme::BG_SIDEBAR)).text_color(rgb(theme::TEXT_MUTED))
                            }
                        })
                        .text_size(px(13.))
                        .cursor_pointer()
                        .hover(|s| s.border_color(rgb(theme::TEXT_FAINT)))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(glyph)
                        .child(SharedString::from(r.count.to_string()))
                        .tooltip(move |_, cx| {
                            let (emoji, names) = (tip_emoji.clone(), tip_names.clone());
                            cx.new(|_| ReactionTooltip { emoji, names, count: tip_count, mine }).into()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_reaction(uid, &icon, cx)));
                let Some(generation) = fx_gen else {
                    chips = chips.child(chip);
                    continue;
                };
                // Hiệu ứng vừa nhận cảm xúc: chip nảy lên (lệch `top`, không đổi layout) + viền/nền loé
                // vàng rồi trả về màu gốc; một emoji to bay lên khỏi chip và mờ dần.
                let id = SharedString::from(format!("reaction-fx-{uid}-{ix}-{generation}"));
                let chip = chip.with_animation(
                    ElementId::Name(id.clone()),
                    Animation::new(Duration::from_millis(REACTION_FX_MS)),
                    move |chip, delta| {
                        let t = (delta / 0.45).min(1.0);
                        let bounce = (t * std::f32::consts::PI).sin() * (1.0 - t * 0.5) * 6.0;
                        let glow = 1.0 - delta;
                        chip.relative()
                            .top(px(-bounce))
                            .bg(theme::mix(base_bg, theme::YELLOW, glow * 0.35))
                            .border_color(theme::mix(base_border, theme::YELLOW, glow))
                    },
                );
                let floater = div()
                    .absolute()
                    .left(px(4.))
                    .top(px(-6.))
                    .child(self::emoji(&fx_emoji, 22.0))
                    .with_animation(
                        ElementId::Name(SharedString::from(format!("{id}-fly"))),
                        Animation::new(Duration::from_millis(REACTION_FX_MS)),
                        |d, delta| d.top(px(-6.0 - 30.0 * delta)).opacity((1.0 - delta * delta).clamp(0.0, 1.0)),
                    );
                chips = chips.child(div().relative().child(chip).child(floater));
            }
            col = col.child(chips);
        }
        col = col.children(self.render_read_mark(row, cx));

        div()
            .w_full()
            .px(px(16.))
            .child(
                div()
                    .id(("msg", key))
                    .group("msg-row")
                    .relative()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px(12.))
                    .px(px(8.))
                    .pt(px(if grouped { 3. } else { 6. }))
                    .pb(px(if grouped { 3. } else { 2. }))
                    .rounded(px(4.))
                    .hover(|s| s.bg(rgb(theme::BG_ROW_HOVER)))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let next = if *hovered { Some(uid) } else if this.row_hover == Some(uid) { None } else { this.row_hover };
                        if next != this.row_hover {
                            this.row_hover = next;
                            cx.notify();
                        }
                    }))
                    // Nền nhấn (khi vừa nhảy tới tin này): lớp phủ blurple nhạt nằm DƯỚI nội dung, tự mờ dần.
                    .when(flashing, |d| {
                        d.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(px(4.))
                                .border_l(px(2.))
                                .border_color(rgb(theme::BLURPLE))
                                .bg(theme::alpha(theme::BLURPLE, 0.22))
                                .with_animation(
                                    ("msg-flash", self.flash_gen),
                                    Animation::new(Duration::from_millis(FLASH_MS)),
                                    |overlay, delta| overlay.opacity((1.0 - (delta - 0.35).max(0.0) / 0.65).clamp(0.0, 1.0)),
                                ),
                        )
                    })
                    // Menu chuột phải.
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.open_menu(uid, MenuKind::Context, event.position, cx)
                        }),
                    )
                    .when(self.selected.is_some(), |d| d.child(Self::select_box(selectable, picked)))
                    .child(gutter)
                    .child(col)
                    .map(|d| match self.selected {
                        None => d.child(self.render_action_bar(row, cx)),
                        // Đang chọn tin: lớp phủ nhận mọi cú bấm trên dòng (không mở ảnh / link bên dưới).
                        Some(_) => d.child(
                            div()
                                .id(("msg-pick", key))
                                .absolute()
                                .inset_0()
                                .rounded(px(4.))
                                // Chặn bấm nhưng để con lăn xuống tới danh sách: vẫn cuộn được khi đang chọn.
                                .block_mouse_except_scroll()
                                .when(picked, |d| d.bg(theme::alpha(theme::BLURPLE, 0.16)))
                                .when(selectable, |d| {
                                    d.cursor_pointer()
                                        .when(!picked, |d| d.hover(|s| s.bg(theme::alpha(theme::WHITE, 0.04))))
                                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_selected(uid, cx)))
                                }),
                        ),
                    }),
            )
            .into_any_element()
    }

    /// Ô đánh dấu ở đầu dòng khi đang chọn tin; tin không chuyển tiếp được thì để trống chỗ.
    fn select_box(selectable: bool, picked: bool) -> Div {
        div()
            .size(px(20.))
            .mt(px(2.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .when(selectable, |d| d.border_1().border_color(rgb(if picked { theme::BLURPLE } else { theme::TEXT_FAINT })))
            .when(picked, |d| d.bg(rgb(theme::BLURPLE)).child(icons::icon("check", 14.0, theme::WHITE)))
    }

    /// Thanh thay ô nhập khi đang chọn tin: [✕] Đã chọn N tin … [Chuyển tiếp].
    fn render_select_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let count = self.selected.as_ref()?.len();
        let label = if count == 0 { "Bấm vào tin nhắn để chọn".to_string() } else { format!("Đã chọn {count} tin nhắn") };
        Some(
            div()
                .flex_none()
                .px(px(16.))
                .pb(px(24.))
                .child(
                    div()
                        .min_h(px(INPUT_H))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(8.))
                        .rounded(px(8.))
                        .bg(rgb(theme::BG_INPUT))
                        .child(ui::icon_button("select-cancel", "close", "Thôi chọn (Esc)").on_click(cx.listener(|this, _, window, cx| {
                            this.cancel_select(cx);
                            let focus = this.input_focus_handle(cx);
                            window.focus(&focus, cx);
                        })))
                        .child(div().flex_1().min_w_0().truncate().text_color(rgb(theme::TEXT)).child(SharedString::from(label)))
                        .child(
                            ui::primary_button("select-forward", "Chuyển tiếp")
                                .when(count == 0, |b| b.opacity(0.5))
                                .on_click(cx.listener(|this, _, _, cx| this.forward_selected(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Thanh action nổi của một tin (hiện khi rê chuột): [❤️👍🤣😮😢😡][😀+ thêm][↩ trả lời][⋯].
    fn render_action_bar(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let uid = row.uid;
        let key = uid as usize;
        let shown = self.row_hover == Some(uid) || self.bar_hover == Some(uid);
        let button = |id: gpui::ElementId, tooltip: &'static str| {
            div()
                .id(id)
                .min_w(px(28.))
                .h(px(26.))
                .px(px(2.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .text_size(px(15.))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                .tooltip(ui::tip(tooltip))
        };
        let mut bar = div()
            .absolute()
            // Tin GỘP: bar cao ~32px, chữ bắt đầu ở +3px → đặt bar NẰM HẲN phía trên (đáy ở +2px) để không che chữ.
            .top(px(if row.grouped { -30. } else { 2. }))
            .right(px(12.))
            .flex()
            .gap(px(2.))
            .px(px(4.))
            .py(px(2.))
            .bg(rgb(theme::BG_CHAT))
            .border_1()
            .border_color(rgb(0x27292d))
            .rounded(px(8.))
            .shadow_sm()
            .id(("act-bar", key))
            // Hiện khi chuột ở trên tin HOẶC trên chính thanh (thanh của tin gộp nằm phía trên, ngoài vùng tin:
            // đi chuột từ tin lên thanh thì tin hết hover nhưng thanh đã nhận hover → vẫn hiện).
            .when(!shown, |d| d.invisible().group_hover("msg-row", |s| s.visible()))
            // Đang hiện → chặn chuột xuống tin phía dưới thanh (tin trước không bật thanh của nó).
            .when(shown, |d| d.occlude())
            // Chuột đã vào thanh (lúc thanh đang hiện) → giữ hiện tới khi rời thanh.
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                let next = if *hovered { Some(uid) } else if this.bar_hover == Some(uid) { None } else { this.bar_hover };
                if next != this.bar_hover {
                    this.bar_hover = next;
                    cx.notify();
                }
            }));
        // Khung chat hẹp (vd chia đôi màn hình): chỉ ❤️ 👍 + trả lời + ⋯ — các cảm xúc còn lại nằm trong menu ⋯.
        let compact = self.list_w > 0. && self.list_w < COMPACT_BAR_W;
        let quick = if compact { &QUICK_REACTIONS[..2] } else { &QUICK_REACTIONS[..] };
        // Reaction nhanh — bấm để gửi cảm xúc (6 cảm xúc chuẩn của Zalo).
        for (ix, emoji) in quick.iter().enumerate() {
            bar = bar.child(
                button(("act-react", key * 8 + ix).into(), "Bày tỏ cảm xúc")
                    .child(self::emoji(emoji, 20.0))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_reaction(uid, emoji, cx))),
            );
        }
        bar.when(!compact, |bar| bar.child(
            button(("act-more-emoji", key).into(), "Thêm biểu cảm")
                .child(icons::icon("smiley", 18.0, theme::TEXT_MUTED))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_menu(uid, MenuKind::Emoji, event.position, cx)
                    }),
                ),
        ))
        .child(
            button(("act-reply", key).into(), "Trả lời")
                .child(icons::icon("reply", 18.0, theme::TEXT_MUTED))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_reply(uid, cx);
                    let focus = this.input_focus_handle(cx);
                    window.focus(&focus, cx);
                })),
        )
        .child(
            button(("act-more", key).into(), "Thêm")
                .child(icons::icon("more", 18.0, theme::TEXT_MUTED))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_menu(uid, MenuKind::Context, event.position, cx)
                    }),
                ),
        )
        .into_any_element()
    }

    /// Tra tin GỐC được trả lời (theo globalMsgId/cliMsgId) trong các tin đang hiển thị; nếu là
    /// ảnh/gif/video thì trả (fullUrl, thumbUrl, nhãn "N hình ảnh" / "Video" / "GIF") để preview reply hiện ảnh.
    fn quoted_media(&self, row: &MsgRow) -> Option<(String, String, String)> {
        let quote = &row.msg.quote;
        let gmid = crate::bridge::jnum_str(quote, "globalMsgId");
        let cmid = crate::bridge::jnum_str(quote, "cliMsgId");
        if gmid.is_empty() && cmid.is_empty() {
            return None;
        }
        let original = self.items.iter().find_map(|item| match item {
            Item::Message(r)
                if (!gmid.is_empty() && r.msg.msg_id == gmid) || (!cmid.is_empty() && r.msg.cli_msg_id == cmid) =>
            {
                Some(r)
            }
            _ => None,
        })?;
        let pc = &original.pc;
        if !matches!(pc.kind, Kind::Photo | Kind::Gif | Kind::Video) {
            return None;
        }
        let full = jxl_to_jpg(if pc.url.is_empty() { &pc.thumb_url } else { &pc.url });
        let thumb = jxl_to_jpg(if pc.thumb_url.is_empty() { &pc.url } else { &pc.thumb_url });
        let label = match pc.kind {
            Kind::Video => "Video".to_string(),
            Kind::Gif => "GIF".to_string(),
            _ => {
                // Ảnh trong album: tổng số ảnh (server báo, không thì đếm các ảnh cùng album đang hiển thị).
                let in_album = || {
                    self.items
                        .iter()
                        .filter(|item| matches!(item, Item::Message(r) if r.pc.album_id == pc.album_id))
                        .count() as i32
                };
                let n = match (pc.album_id.is_empty(), pc.album_total) {
                    (true, _) => 1,
                    (false, t) if t > 0 => t,
                    (false, _) => in_album().max(1),
                };
                format!("{n} hình ảnh")
            }
        };
        Some((full, thumb, label))
    }

    /// Tên người gửi tin được trả lời: `fromD` trong quote → thành viên theo ownerId → tin đang hiển thị.
    fn quote_owner_name(&self, row: &MsgRow) -> String {
        let quote = &row.msg.quote;
        let name = crate::bridge::jstr(quote, "fromD");
        if !name.is_empty() {
            return name;
        }
        let owner = crate::bridge::jnum_str(quote, "ownerId");
        if owner.is_empty() || owner == "0" {
            return String::new();
        }
        if let Some(m) = self.members.iter().find(|m| m.uid == owner && !m.name.is_empty()) {
            return m.name.clone();
        }
        self.items
            .iter()
            .find_map(|item| match item {
                Item::Message(r) if r.msg.from_id == owner && !r.msg.sender_name.is_empty() => Some(r.msg.sender_name.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn render_quote(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let uid = row.uid;
        let owner = self.quote_owner_name(row);
        let owner_label = (!owner.is_empty()).then(|| {
            div()
                .flex_none()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT_MUTED))
                .child(SharedString::from(owner.clone()))
        });
        // Bấm khối trích dẫn → cuộn về tin gốc (kéo thêm tin cũ nếu chưa nạp) + nhấn nền tin đó.
        let base = div()
            .id(("quote", uid as usize))
            .border_l(px(3.))
            .border_color(rgb(theme::GREY_BTN))
            .px(px(8.))
            .py(px(1.))
            .mb(px(2.))
            .rounded_r(px(3.))
            .cursor_pointer()
            .hover(|s| s.border_color(rgb(theme::TEXT_MUTED)).bg(theme::alpha(0xffffff, 0.04)).text_color(rgb(theme::TEXT)))
            .on_click(cx.listener(move |this, _, _, cx| this.jump_to_quoted(uid, cx)));
        if let Some((full, thumb, label)) = self.quoted_media(row) {
            // Ảnh được trả lời: ảnh nhỏ (click → lightbox) | tên người gửi, dưới là "N hình ảnh" (như Lotus).
            return base
                .py(px(3.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(13.))
                .child(
                    div()
                        .id(("quote-thumb", row.uid as usize))
                        .cursor_pointer()
                        .child(images::cover(&thumb, 40.0, 40.0, 4.0, cx))
                        .tooltip(ui::tip("Xem ảnh"))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation(); // không kích hoạt "cuộn về tin gốc" của khối trích dẫn
                            cx.emit(AppEvent::ViewImages {
                                full: vec![full.clone()],
                                thumb: vec![thumb.clone()],
                                index: 0,
                            })
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .children(owner_label)
                        .child(div().text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(label))),
                )
                .into_any_element();
        }
        let mut qmsg = crate::bridge::jstr(&row.msg.quote, "msg");
        if qmsg.is_empty() {
            qmsg = "[đính kèm]".to_string();
        }
        base.max_w_full()
            .flex()
            .gap(px(5.))
            .overflow_hidden()
            .text_size(px(13.))
            .text_color(rgb(theme::TEXT_DIM))
            .child(div().flex_none().child("↩"))
            .children(owner_label)
            .child(div().min_w_0().truncate().child(SharedString::from(ui::ellipsize(&qmsg.replace('\n', " "), 90))))
            .into_any_element()
    }

    // ---- nội dung theo loại ----------------------------------------------------------------------

    /// Dò "@<tên thành viên>" trong text → (đoạn byte, uid). Tên dài được thử trước (tránh khớp nhầm
    /// tên ngắn là tiền tố của tên dài).
    /// Tin có sẵn danh sách tag từ server (Lotus) → dò lần lượt từng đoạn tên trong text.
    pub(super) fn mention_ranges(&self, msg: &crate::bridge::Message, text: &str) -> Vec<(Range<usize>, String)> {
        let mut out = Vec::new();
        if !msg.mentions.is_empty() {
            let mut i = 0;
            for (name, uid) in &msg.mentions {
                if let Some(pos) = text.get(i..).and_then(|rest| rest.find(name.as_str())) {
                    let start = i + pos;
                    out.push((start..start + name.len(), uid.clone()));
                    i = start + name.len();
                }
            }
            return out;
        }
        if self.members.is_empty() || !text.contains('@') {
            return out;
        }
        let mut sorted: Vec<_> = self.members.iter().filter(|m| !m.name.is_empty()).collect();
        sorted.sort_by(|a, b| b.name.len().cmp(&a.name.len()));
        let mut i = 0;
        while let Some(pos) = text[i..].find('@') {
            let at = i + pos;
            let rest = &text[at + 1..];
            match sorted.iter().find(|m| rest.starts_with(m.name.as_str())) {
                Some(member) => {
                    let end = at + 1 + member.name.len();
                    out.push((at..end, member.uid.clone()));
                    i = end;
                }
                None => i = at + 1,
            }
        }
        out
    }

    /// Text thường; "@Tên" tô thành chip xanh bấm được (→ mở hồ sơ).
    fn render_text(&self, row: &MsgRow, text: &str, cx: &mut Context<Self>) -> AnyElement {
        // Bỏ dòng trống ở đầu/cuối (Zalo hay gửi kèm "\n" cuối tin) — nếu không sẽ thành một dòng
        // trống đẩy chip cảm xúc ra xa nội dung. Mention tính trên chuỗi ĐÃ cắt nên range vẫn đúng.
        let text = text.trim_end().trim_start_matches(['\n', '\r']);
        // Tin chỉ có mã biểu cảm Zalo (vd nút Like gửi "/-strong") → emoji cỡ lớn như Zalo.
        if let Some(emojis) = crate::bridge::content::emoticon_only(text) {
            return div()
                .flex()
                .flex_wrap()
                .gap(px(4.))
                .py(px(2.))
                .children(emojis.iter().map(|e| emoji(e, 40.0)))
                .into_any_element();
        }
        // Tin chỉ có emoji → Twemoji cỡ lớn (font hệ thống vẽ emoji đen trắng, khác bảng chọn).
        if let Some(emojis) = super::emoji::emoji_only(text) {
            return div()
                .flex()
                .flex_wrap()
                .gap(px(4.))
                .py(px(2.))
                .children(emojis.iter().map(|e| emoji(e, 40.0)))
                .into_any_element();
        }
        let mentions = self.mention_ranges(&row.msg, text);
        // Link gắn vào chữ (Lotus): chữ hiển thị khác URL. Ưu tiên hơn URL tự dò trong chữ.
        let anchors: Vec<(Range<usize>, String)> = anchor_ranges(text, &row.msg.links)
            .into_iter()
            .filter(|(r, _)| !mentions.iter().any(|(m, _)| m.start < r.end && r.start < m.end))
            .collect();
        // Không có mention / link (range theo vị trí gốc) → thay mã biểu cảm đứng riêng bằng emoji.
        let replaced;
        let text = if mentions.is_empty() && anchors.is_empty() {
            replaced = crate::bridge::content::replace_emoticons(text);
            replaced.as_str()
        } else {
            text
        };
        let base = div().max_w_full().text_size(px(15.)).text_color(rgb(theme::TEXT));
        // Link http(s) trong chữ → tô màu link, bấm mở trình duyệt (và đưa cửa sổ trình duyệt lên trước).
        let mut links: Vec<(Range<usize>, String)> = url_ranges(text)
            .into_iter()
            .filter(|r| !mentions.iter().chain(&anchors).any(|(m, _)| m.start < r.end && r.start < m.end))
            .map(|r| (r.clone(), text[r].to_string()))
            .collect();
        links.extend(anchors);
        // Emoji trong câu: chữ ở đó trong suốt + vẽ ảnh Twemoji đè lên (bỏ emoji nằm trong mention/link).
        let emoji_list: Vec<(Range<usize>, std::sync::Arc<gpui::Image>)> = super::emoji::emoji_ranges(text)
            .into_iter()
            .filter(|(r, _)| {
                !mentions.iter().any(|(m, _)| m.start < r.end && r.start < m.end)
                    && !links.iter().any(|(l, _)| l.start < r.end && r.start < l.end)
            })
            .collect();
        let chip = HighlightStyle {
            color: Some(theme::hsla(theme::MENTION_FG)),
            background_color: Some(theme::hsla(theme::MENTION_BG)),
            ..Default::default()
        };
        let link_style = HighlightStyle {
            color: Some(theme::hsla(theme::LINK)),
            underline: Some(gpui::UnderlineStyle {
                thickness: px(1.),
                color: Some(theme::hsla(theme::LINK)),
                wavy: false,
            }),
            ..Default::default()
        };
        // Mục bấm được: mention (→ hồ sơ) hoặc link (→ trình duyệt), sắp theo vị trí cho highlight.
        enum Target {
            Profile(String),
            Url(String),
        }
        let mut targets: Vec<(Range<usize>, Target)> = mentions.into_iter().map(|(r, uid)| (r, Target::Profile(uid))).collect();
        targets.extend(links.into_iter().map(|(r, url)| (r, Target::Url(url))));
        targets.sort_by_key(|(r, _)| r.start);
        let mut highlights: Vec<_> = targets
            .iter()
            .map(|(r, t)| (r.clone(), if matches!(t, Target::Url(_)) { link_style } else { chip }))
            .collect();
        let hidden = HighlightStyle { color: Some(gpui::transparent_black()), ..Default::default() };
        highlights.extend(emoji_list.iter().map(|(r, _)| (r.clone(), hidden)));
        highlights.sort_by_key(|(r, _)| r.start);
        let ranges: Vec<_> = targets.iter().map(|(r, _)| r.clone()).collect();
        let actions: Vec<Target> = targets.into_iter().map(|(_, t)| t).collect();
        let weak = cx.weak_entity();
        let styled = StyledText::new(SharedString::from(text.to_string())).with_highlights(highlights);
        let layout = styled.layout().clone();
        let selection = self.text_sel_layer(row.uid, text, &layout, cx);
        let (sel_layout, sel_text, uid) = (layout.clone(), text.to_string(), row.uid);
        let overlay = (!emoji_list.is_empty()).then(|| {
            gpui::canvas(
                |_, _, _| {},
                move |_, _, window, cx| {
                    let line_h = layout.line_height();
                    for (r, image) in &emoji_list {
                        let Some(p0) = layout.position_for_index(r.start) else { continue };
                        // Cuối grapheme: cùng dòng → x thật; xuống dòng ngay sau emoji → ước lượng 1 em.
                        let x1 = match layout.position_for_index(r.end) {
                            Some(p1) if p1.y == p0.y => p1.x,
                            _ => p0.x + px(15. * 1.2),
                        };
                        super::emoji::paint_over(window, cx, image, p0.x, x1, p0.y, line_h, px(15.));
                    }
                },
            )
            .absolute()
            .inset_0()
        });
        // InteractiveText coi nút chuột nào cũng là "bấm" → ghi lại nút (pha capture, trước nó) để bỏ qua chuột phải.
        // Cờ nằm ở view: mở menu làm vẽ lại tin trước khi nhả chuột.
        let (press, right_press) = (self.text_right_press.clone(), self.text_right_press.clone());
        base.relative()
            .capture_any_mouse_down(move |e, _, _| press.set(e.button == MouseButton::Right))
            .cursor(gpui::CursorStyle::IBeam)
            // Kéo chuột để bôi đen một phần tin (nhấp đúp = một từ, nhấp ba = cả tin).
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    let ix = sel_layout.index_for_position(e.position).unwrap_or_else(|ix| ix);
                    this.begin_text_sel(uid, sel_text.clone(), ix, e.click_count, cx);
                }),
            )
            .child(InteractiveText::new(("msg-text", row.uid as usize), styled).on_click(
            ranges,
            move |ix, _window: &mut Window, cx: &mut App| match actions.get(ix).filter(|_| !right_press.get()) {
                Some(Target::Profile(uid)) => {
                    let uid = uid.clone();
                    weak.update(cx, |_, cx| cx.emit(AppEvent::profile(uid))).ok();
                }
                Some(Target::Url(url)) => super::focus::open_url(url, cx),
                None => {}
            },
        ))
        .children(overlay)
        .child(selection)
        .into_any_element()
    }

    /// Dev (`ZACORD_OPEN_DIALOG=textsel:<từ>:<đến>[:<bỏ qua n tin>]`): bôi đen sẵn một đoạn của tin text gần nhất để chụp ảnh UI.
    pub(super) fn debug_select_last_text(&mut self, from: usize, to: usize, skip: usize, cx: &mut Context<Self>) {
        let Some(row) = self
            .items
            .iter()
            .rev()
            .filter_map(|i| match i {
                Item::Message(r) if r.pc.kind == Kind::Text => Some(r.as_ref()),
                _ => None,
            })
            .nth(skip)
        else {
            return;
        };
        let text = row.pc.text.trim_end().trim_start_matches(['\n', '\r']).to_string();
        let text = if self.mention_ranges(&row.msg, &text).is_empty() { crate::bridge::content::replace_emoticons(&text) } else { text };
        let uid = row.uid;
        self.text_sel = Some(super::message_view::TextSel { uid, anchor: from.min(text.len()), head: to.min(text.len()), text, dragging: false });
        cx.notify();
    }

    /// Lớp vẽ vùng bôi đen + nghe chuột toàn cửa sổ (kéo ra ngoài tin vẫn chọn tiếp, nhấp chỗ khác → bỏ chọn).
    fn text_sel_layer(&self, uid: u64, text: &str, layout: &gpui::TextLayout, cx: &mut Context<Self>) -> AnyElement {
        let sel = self
            .text_sel
            .as_ref()
            .filter(|s| s.uid == uid && s.text == text)
            .map(|s| (s.range(), s.dragging));
        let Some((range, dragging)) = sel else {
            return div().into_any_element();
        };
        let (layout, weak) = (layout.clone(), cx.weak_entity());
        gpui::canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let color = theme::alpha(theme::BLURPLE, 0.45);
                let tb = layout.bounds();
                let lh = layout.line_height();
                if !range.is_empty() {
                    let p0 = layout.position_for_index(range.start).unwrap_or(tb.origin);
                    let p1 = layout
                        .position_for_index(range.end)
                        .unwrap_or_else(|| gpui::point(tb.right(), tb.bottom() - lh));
                    let quad = |x0: gpui::Pixels, y: gpui::Pixels, x1: gpui::Pixels| {
                        gpui::fill(gpui::Bounds::from_corners(gpui::point(x0, y), gpui::point(x1.max(x0 + px(3.)), y + lh)), color)
                    };
                    if p0.y == p1.y {
                        window.paint_quad(quad(p0.x, p0.y, p1.x));
                    } else {
                        window.paint_quad(quad(p0.x, p0.y, tb.right()));
                        let mut y = p0.y + lh;
                        while y < p1.y {
                            window.paint_quad(quad(tb.left(), y, tb.right()));
                            y += lh;
                        }
                        window.paint_quad(quad(tb.left(), p1.y, p1.x));
                    }
                }
                if dragging {
                    let (layout, w1, w2) = (layout.clone(), weak.clone(), weak.clone());
                    window.on_mouse_event(move |e: &gpui::MouseMoveEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Bubble && e.pressed_button == Some(MouseButton::Left) {
                            let ix = layout.index_for_position(e.position).unwrap_or_else(|ix| ix);
                            w1.update(cx, |this, cx| this.drag_text_sel(uid, ix, cx)).ok();
                        }
                    });
                    window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Bubble {
                            w2.update(cx, |this, cx| this.end_text_sel(cx)).ok();
                        }
                    });
                } else {
                    // Bubble (không phải Capture): nút "Thêm" / cảm xúc trên thanh hover chặn lan truyền →
                    // mở menu từ đó vẫn giữ được vùng chọn cho "Sao chép đoạn đã chọn".
                    let weak = weak.clone();
                    window.on_mouse_event(move |e: &MouseDownEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Bubble && e.button == MouseButton::Left && !bounds.contains(&e.position) {
                            weak.update(cx, |this, cx| this.clear_text_sel(uid, cx)).ok();
                        }
                    });
                }
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    /// Dựng nội dung theo loại (text/ảnh/file/video/sticker/link…).
    fn render_content(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let pc = &row.pc;
        let key = row.uid as usize;
        let uid = row.uid;
        match pc.kind {
            Kind::Text => self.render_text(row, &pc.text, cx),
            // Tin thu hồi còn giữ nội dung gốc cũng rơi vào đây → dùng màu sáng hơn (lớp mờ 0.72 của
            // tin thu hồi đã đủ phân biệt), tránh xám-trên-xám khó đọc.
            Kind::System => div()
                .italic()
                .text_color(rgb(if row.recalled { theme::TEXT } else { theme::TEXT_DIM }))
                .child(SharedString::from(if pc.text.is_empty() { pc.summary() } else { pc.text.clone() }))
                .into_any_element(),

            // Thẻ nhắc hẹn kiểu Discord: [⏰ đỏ + "Đặt lịch hẹn cho tin"] → nội dung tin (tối đa 2 dòng)
            // → thời điểm → nút "Xem chi tiết".
            Kind::Reminder => {
                let head = if pc.reminder_title.starts_with("Đặt lịch hẹn cho tin ") {
                    "Đặt lịch hẹn cho tin"
                } else {
                    "Nhắc hẹn"
                };
                // Tiêu đề đầy đủ (nếu đã cache) hoặc tạm dùng tiêu đề cắt ngắn của ecard.
                let full = self.reminder_titles.get(&pc.reminder_id).unwrap_or(&pc.reminder_title);
                let when = Local
                    .timestamp_millis_opt(pc.reminder_start)
                    .single()
                    .map(reminder_when_text)
                    .unwrap_or_default();
                div()
                    .w(px(360.))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.))
                    .px(px(18.))
                    .py(px(14.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .border_1()
                    .border_color(rgb(theme::BORDER))
                    .rounded(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(emoji("⏰", 22.0))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(head),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .line_clamp(2)
                            .text_size(px(15.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(SharedString::from(reminder_body(full))),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .flex().items_center().gap(px(6.)).child(icons::icon("clock", 14.0, theme::TEXT_MUTED)).child(SharedString::from(when)),
                    )
                    .child(
                        div()
                            .id(("reminder-detail", key))
                            .w_full()
                            .mt(px(2.))
                            .py(px(7.))
                            .flex()
                            .justify_center()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(theme::LINK))
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::LINK))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::alpha(theme::LINK, 0.12)))
                            .child("Xem chi tiết")
                            .on_click(cx.listener(move |this, _, _, cx| this.show_reminder_detail(uid, cx))),
                    )
                    .into_any_element()
            }

            // Thông báo OA nhiều phần (vd "Đăng nhập Zalo thành công"): card gồm khối chính (ảnh banner +
            // tiêu đề + mô tả nhiều dòng) và các hàng hành động con (icon + nhãn).
            Kind::ListAction => {
                const CARD_W: f32 = 432.0;
                const IMG_W: f32 = CARD_W - 4.0 - 24.0; // trừ thanh accent 4px + padding 2×12
                let mut card = div()
                    .w(px(CARD_W))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .bg(rgb(theme::BG_SIDEBAR))
                    .border_l(px(4.))
                    .border_color(rgb(theme::BLURPLE))
                    .rounded(px(4.))
                    .overflow_hidden();
                let mut header_done = false;
                for (ix, item) in pc.list_items.iter().enumerate() {
                    if !item.r#type.contains("child") {
                        let mut block =
                            div().flex().flex_col().gap(px(6.)).px(px(12.)).pt(px(if header_done { 8. } else { 12. })).pb(px(10.));
                        if !item.thumb.is_empty() {
                            // cover-crop + bo góc (kiểu ảnh embed Discord); cao theo tỉ lệ 16:9.
                            block = block.child(images::cover(&item.thumb, IMG_W, IMG_W * 9.0 / 16.0, 4.0, cx));
                        }
                        if !item.title.is_empty() {
                            block = block.child(
                                div()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(SharedString::from(item.title.clone())),
                            );
                        }
                        if !item.description.is_empty() {
                            block = block.child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .child(SharedString::from(item.description.trim().to_string())),
                            );
                        }
                        // Bấm khối chính → mở bài viết/trang của OA (bài không có hàng con thì đây là lối mở duy nhất).
                        let url = item.url.clone();
                        card = card.child(block.id(("oa-head", key * 16 + ix)).when(url.starts_with("http"), |d| {
                            d.cursor_pointer().on_click(move |_, _, cx| super::focus::open_url(&url, cx))
                        }));
                        header_done = true;
                    } else {
                        let url = item.url.clone();
                        card = card.child(div().h(px(1.)).bg(rgb(theme::SEP))).child(
                            div()
                                .id(("oa-child", key * 16 + ix))
                                .flex()
                                .items_start()
                                .gap(px(10.))
                                .px(px(12.))
                                .py(px(8.))
                                .hover(|s| s.bg(rgb(theme::BG_CHAT)))
                                .when(!item.thumb.is_empty(), |d| d.child(images::cover(&item.thumb, 36.0, 36.0, 4.0, cx)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme::LINK))
                                        .child(SharedString::from(if item.title.is_empty() {
                                            "Xem chi tiết".to_string()
                                        } else {
                                            item.title.clone()
                                        })),
                                )
                                .when(!url.is_empty(), |d| {
                                    d.cursor_pointer().on_click(move |_, _, cx| super::focus::open_url(&url, cx))
                                }),
                        );
                    }
                }
                card.into_any_element()
            }

            Kind::Photo | Kind::Gif => {
                let photo = self.render_photo_body(row, cx);
                // Chú thích ảnh (Zalo lưu ở `title` — chữ gõ kèm khi gửi ảnh) → dưới ảnh, như tin chữ thường
                // (link, @nhắc tên, mã biểu cảm). Trước đây bị bỏ qua nên "gửi ảnh kèm chữ" như mất chữ.
                let caption = pc.title.trim();
                if pc.kind == Kind::Photo && !caption.is_empty() {
                    let caption = caption.to_string();
                    div().flex().flex_col().gap(px(4.)).child(photo).child(self.render_text(row, &caption, cx)).into_any_element()
                } else {
                    photo
                }
            }

            Kind::Video => {
                let url = pc.url.clone();
                let poster = jxl_to_jpg(&pc.thumb_url);
                let title = if pc.file_name.is_empty() { format!("Video từ {}", row.who) } else { pc.file_name.clone() };
                div()
                    .id(("video", key))
                    .relative()
                    .w(px(280.))
                    .h(px(200.))
                    .rounded(px(8.))
                    .overflow_hidden()
                    .bg(rgb(0x202225))
                    .cursor_pointer()
                    .child(images::cover(&jxl_to_jpg(&pc.thumb_url), 280.0, 200.0, 8.0, cx))
                    .child(
                        div().absolute().inset_0().flex().items_center().justify_center().child(
                            div()
                                .size(px(52.))
                                .rounded_full()
                                .bg(theme::alpha(0x000000, 0.55))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icons::icon("play", 28.0, theme::WHITE)),
                        ),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if !url.is_empty() {
                            cx.emit(AppEvent::PlayVideo { url: url.clone(), poster: poster.clone(), title: title.clone() });
                        }
                    }))
                    .into_any_element()
            }

            Kind::Audio => self.render_audio_card(row, cx),

            // Danh thiếp (chia sẻ liên hệ): thẻ avatar + tên + SĐT; bấm → mở hồ sơ in-app.
            Kind::Contact => {
                let contact_uid = pc.contact_uid.clone();
                let (contact_name, contact_avatar) = (pc.title.clone(), pc.thumb_url.clone());
                let contact_source = FriendSource::ECard(self.thread_id.clone());
                card(("contact", key), 320.0)
                    .gap(px(12.))
                    .pl(px(12.))
                    .pr(px(16.))
                    .py(px(10.))
                    .cursor_pointer()
                    .child(images::avatar(&pc.thumb_url, &pc.title, 44.0, cx))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(card_title(if pc.title.is_empty() { "Danh thiếp".to_string() } else { pc.title.clone() }))
                            .child(card_meta(if pc.contact_phone.is_empty() {
                                "Nhấn để xem hồ sơ".to_string()
                            } else {
                                pc.contact_phone.clone()
                            })),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        if !contact_uid.is_empty() {
                            cx.emit(AppEvent::OpenProfile {
                                uid: contact_uid.clone(),
                                name: contact_name.clone(),
                                avatar: contact_avatar.clone(),
                                source: contact_source.clone(),
                            });
                        }
                    }))
                    .into_any_element()
            }

            // Bubble cuộc gọi: biểu tượng + "Cuộc gọi thoại/video đi/đến" + thời lượng hoặc "nhỡ".
            Kind::Call => {
                let kind_text = if pc.call_video { "Cuộc gọi video" } else { "Cuộc gọi thoại" };
                let dir = if pc.call_outgoing { "đi" } else { "đến" };
                let sub = if pc.call_missed {
                    (if pc.call_outgoing { "Không trả lời" } else { "Cuộc gọi nhỡ" }).to_string()
                } else {
                    let (m, s) = (pc.call_duration / 60, pc.call_duration % 60);
                    if m > 0 { format!("{m} phút {s} giây") } else { format!("{s} giây") }
                };
                card(("call", key), 320.0)
                    .gap(px(10.))
                    .pl(px(12.))
                    .pr(px(16.))
                    .py(px(8.))
                    .child(
                        div().size(px(36.)).flex_none().flex().items_center().justify_center().rounded_full().bg(rgb(theme::BG_SELECTED)).child(
                            icons::icon(if pc.call_video { "video" } else { "phone" }, 20.0, if pc.call_missed { theme::RED } else { theme::TEXT }),
                        ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(card_title(format!("{kind_text} {dir}")))
                            .child(card_meta(sub).when(pc.call_missed, |d| d.text_color(rgb(theme::RED)))),
                    )
                    .into_any_element()
            }

            // File âm thanh → thẻ có trình phát ngay trong khung chat (kiểu Discord).
            Kind::File if self.audio_track(row).is_some() => self.render_audio_card(row, cx),

            Kind::File => {
                let (url, name, ext, size) = (pc.url.clone(), pc.file_name.clone(), pc.file_ext.clone(), pc.file_size);
                let meta = format!(
                    "{}{}",
                    pc.file_ext.to_uppercase(),
                    if pc.file_size > 0 { format!(" · {}", ui::human_size(pc.file_size)) } else { String::new() }
                );
                card(("file", key), 420.0)
                    .gap(px(10.))
                    .pl(px(12.))
                    .pr(px(16.))
                    .py(px(10.))
                    .cursor_pointer()
                    .child(icons::icon("file", 30.0, theme::TEXT_MUTED))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(card_title(if pc.file_name.is_empty() { "Tệp".to_string() } else { pc.file_name.clone() }))
                            .child(card_meta(meta)),
                    )
                    // Click → popup xem file trong app (FileViewer).
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(AppEvent::ViewFile { url: url.clone(), name: name.clone(), ext: ext.clone(), size })
                    }))
                    .into_any_element()
            }

            Kind::Link => self.render_link(row, cx),

            // Lotus / Telegram: tin mang sẵn ảnh và tệp hoạt ảnh.
            Kind::Sticker if !pc.url.is_empty() || !pc.sticker_anim.is_empty() => {
                let info = StickerInfo { url: pc.url.clone(), anim_url: pc.sticker_anim.clone(), ..Default::default() };
                sticker_anim::sticker(("sticker-anim", key), &info, sticker_anim::SIDE as f32, cx)
            }
            Kind::Sticker => match self.sticker_urls.get(&pc.sticker_id) {
                Some(info) => sticker_anim::sticker(("sticker-anim", key), info, 110.0, cx),
                None => div()
                    .size(px(110.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(34.))
                    .child("🎟")
                    .into_any_element(),
            },

            Kind::BankCard => self.render_bank_card(row, cx),
            Kind::Empty => div().h(px(4.)).into_any_element(),
            // Thường vẽ bằng render_friend_card (cả dòng); đến đây (vd trích dẫn) thì hiện chữ.
            Kind::FriendCard => div().text_size(px(15.)).child(SharedString::from(pc.summary())).into_any_element(),
            Kind::Unknown => div().text_size(px(15.)).child(SharedString::from(pc.summary())).into_any_element(),
        }
    }

    /// Phần ẢNH của tin ảnh / GIF (album → lưới; ảnh đơn → thumbnail bấm mở lightbox).
    fn render_photo_body(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let pc = &row.pc;
        let key = row.uid as usize;
        if let Some((full, thumb)) = &row.album {
            return self.render_album_grid(row, full, thumb, cx);
        }

        let disp = jxl_to_jpg(if pc.thumb_url.is_empty() { &pc.url } else { &pc.thumb_url });
        let full = jxl_to_jpg(if pc.url.is_empty() { &pc.thumb_url } else { &pc.url });
        let thumb = jxl_to_jpg(&pc.thumb_url);
        // Ảnh đơn kiểu Discord: sát trái, chiều cao động theo tỉ lệ, bo góc 10px. Biết trước
        // kích thước (params) → giữ chỗ đúng cỡ để danh sách không nhảy khi ảnh tải xong.
        // Ảnh ĐỘNG: vẽ thẳng file .gif (GPUI tự chạy khung hình) — `cover`/thumbnail là ảnh tĩnh.
        // Trong lúc .gif còn tải thì hiện tạm thumbnail tĩnh.
        let animated = if pc.kind == Kind::Gif && !pc.url.is_empty() {
            images::remote_image_sized(&pc.url, cx)
        } else {
            None
        };
        let image = if let Some((gif, natural)) = animated {
            let size = if pc.width > 0 && pc.height > 0 {
                Size { width: pc.width as u32, height: pc.height as u32 }
            } else {
                natural
            };
            let (w, h) = images::fit_size(size, 400.0, 380.0);
            let id = images::frame_id(("gif-anim", key), gif.id());
            gpui::img(gif)
                // GPUI chỉ chạy khung hình cho img CÓ id (trạng thái frame gắn theo id).
                .id(id)
                .w(px(w))
                .h(px(h))
                .flex_none()
                .rounded(px(10.))
                .object_fit(gpui::ObjectFit::Cover)
                .into_any_element()
        } else if pc.width > 0 && pc.height > 0 {
            let (w, h) = images::fit_size(
                Size { width: pc.width as u32, height: pc.height as u32 },
                400.0,
                380.0,
            );
            images::cover(&disp, w, h, 10.0, cx)
        } else {
            images::photo(&disp, 400.0, 380.0, 10.0, cx)
        };
        div()
            .id(("photo", key))
            .cursor_pointer()
            .child(image)
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(AppEvent::ViewImages { full: vec![full.clone()], thumb: vec![thumb.clone()], index: 0 })
            }))
            .into_any_element()
    }

    /// (url, tên file, đuôi) của file / ảnh / video / âm thanh trong tin — `None` nếu tin không có tệp.
    fn media_target(pc: &crate::bridge::content::ParsedContent) -> Option<(String, String, String)> {
        let url = match pc.kind {
            Kind::Photo | Kind::Gif => jxl_to_jpg(if pc.url.is_empty() { &pc.thumb_url } else { &pc.url }),
            Kind::Video | Kind::File | Kind::Audio => pc.url.clone(),
            _ => return None,
        };
        if url.is_empty() {
            return None;
        }
        let fallback = match pc.kind {
            Kind::Photo => "jpg",
            Kind::Gif => "gif",
            Kind::Video => "mp4",
            Kind::Audio => "m4a",
            _ => "bin",
        };
        if !pc.file_name.is_empty() {
            let ext = if pc.file_ext.is_empty() { fallback.to_string() } else { pc.file_ext.to_lowercase() };
            return Some((url, pc.file_name.clone(), ext));
        }
        let (name, ext) = super::focus::media_name_from_url(&url, fallback);
        Some((url, name, ext))
    }

    /// Tin có link (kiểu Telegram): NỘI DUNG tin hiện như tin chữ thường (link bấm được, @nhắc tên), bên
    /// dưới là thẻ xem trước trang (vạch màu trái · tên miền · tiêu đề trang · mô tả · ảnh) — chỉ khi Zalo
    /// có thông tin trang. Trước đây cả nội dung tin bị nhét vào thẻ thành tiêu đề đậm.
    fn render_link(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        const W: f32 = 420.0;
        let pc = &row.pc;
        let key = row.uid;
        let url = pc.url.clone();
        // Nội dung tin: title (người gõ) → không có thì chính URL.
        let body = if pc.title.trim().is_empty() { pc.url.clone() } else { pc.title.clone() };
        let site = if !pc.link_site.is_empty() {
            pc.link_site.clone()
        } else {
            // Tên miền từ URL: bỏ scheme, cắt ở "/", "?", "#", ":" (cổng), bỏ "www.".
            let rest = pc.url.split_once("://").map(|(_, r)| r).unwrap_or(&pc.url);
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
            host.split(':').next().unwrap_or("").trim_start_matches("www.").to_string()
        };
        // Tiêu đề trang trùng nội dung tin / trùng URL → không lặp lại trong thẻ.
        let page_title = Some(pc.link_page_title.trim())
            .filter(|t| !t.is_empty() && *t != body.trim() && *t != pc.url.trim())
            .map(str::to_string);
        // Zalo hay để chính URL làm mô tả → bỏ (mô tả chỉ là một link, không có khoảng trắng).
        let desc = Some(pc.description.trim())
            .filter(|d| !d.is_empty() && !((d.starts_with("http://") || d.starts_with("https://")) && !d.contains(char::is_whitespace)))
            .map(str::to_string);
        let thumb = pc.thumb_url.clone();
        let has_preview = page_title.is_some() || desc.is_some() || !thumb.is_empty();

        let mut col = div().flex().flex_col().gap(px(6.)).child(self.render_text(row, &body, cx));
        if has_preview {
            let card = div()
                .id(("link-preview", key))
                .w(px(W))
                .max_w_full()
                .flex()
                .flex_col()
                .gap(px(4.))
                .pl(px(12.))
                .pr(px(10.))
                .py(px(8.))
                .bg(rgb(theme::BG_SIDEBAR))
                .border_l(px(4.))
                .border_color(rgb(theme::BLURPLE))
                .rounded(px(4.))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_ROW_HOVER)))
                .when(!site.is_empty(), |d| {
                    d.child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::BLURPLE))
                            .child(SharedString::from(site)),
                    )
                })
                .when_some(page_title, |d, t| {
                    d.child(
                        div()
                            .line_clamp(2)
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(SharedString::from(t)),
                    )
                })
                .when_some(desc, |d, t| {
                    d.child(
                        div().line_clamp(3).text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(t)),
                    )
                })
                .when(!thumb.is_empty(), |d| {
                    d.child(div().pt(px(4.)).child(super::images::photo(&thumb, W - 26.0, 240.0, 6.0, cx)))
                })
                .on_click(move |_, _, cx| super::focus::open_url(&url, cx));
            col = col.child(card);
        }
        col.into_any_element()
    }

    /// Thẻ "Tài khoản ngân hàng": dải ngân hàng (ảnh nền + logo + tên), số tài khoản (+ chủ TK tra từ ngân hàng), ảnh QR chuyển khoản (bấm → phóng to), nút sao chép.
    fn render_bank_card(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        const W: f32 = 320.0;
        let key = row.uid as usize;
        let uid = row.uid;
        let url = row.pc.bank_data_url.clone();
        let shell = || {
            div()
                .w(px(W))
                .max_w_full()
                .flex()
                .flex_col()
                .rounded(px(12.))
                .overflow_hidden()
                .bg(rgb(theme::BG_SIDEBAR))
                .border_1()
                .border_color(rgb(theme::BORDER))
        };
        let card = match crate::bridge::bankcard::cached(&url) {
            Some(Some(card)) => card,
            state => {
                let text = if state.is_none() { "Đang tải thẻ tài khoản ngân hàng…" } else { "Không tải được thẻ tài khoản ngân hàng." };
                return shell()
                    .p(px(14.))
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .child(emoji("🏦", 24.0))
                    .child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(text))
                    .into_any_element();
            }
        };
        let bank_name = if card.bank_name.is_empty() {
            crate::bridge::bankcard::short_name(&card.bin).to_string()
        } else {
            card.bank_name.clone()
        };
        let short = crate::bridge::bankcard::short_name(&card.bin);
        let holder = crate::bridge::bankcard::cached_holder(&card.bin, &card.account);
        // Chưa có key VietQR → dùng tên người gửi ghi kèm trong tin nhắn (như trước).
        let sender_holder = matches!(holder, Some(crate::bridge::bankcard::HolderLookup::NoKey))
            .then(|| self.bank_holder_from_messages(row))
            .flatten();
        let account = card.account.clone();
        // Hiển thị số TK theo nhóm 4 số cho dễ đọc.
        let pretty: String = account
            .chars()
            .collect::<Vec<_>>()
            .chunks(4)
            .map(|c| c.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        let qr = card.qr_image.clone();
        let (acc_copy, qr_view) = (account.clone(), qr.clone());
        let purpose = card.purpose.clone();
        let header = div()
            .relative()
            .h(px(64.))
            .w_full()
            .flex_none()
            // Khung ngoài bo 12 + viền 1px → đầu thẻ (nền + ảnh) tự bo 11 ở 2 góc trên.
            .rounded_t(px(11.))
            .bg(rgb(0x0b5e3a))
            .when(!card.background.is_empty(), |d| {
                d.child(div().absolute().inset_0().child(images::cover_top(&card.background, W - 2.0, 64.0, 11.0, cx)))
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .child(
                        div()
                            .size(px(40.))
                            .flex_none()
                            .rounded(px(8.))
                            .bg(rgb(theme::WHITE))
                            .p(px(3.))
                            .child(if card.logo.is_empty() {
                                emoji("🏦", 32.0)
                            } else {
                                images::cover(&card.logo, 34.0, 34.0, 4.0, cx)
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme::WHITE))
                                    .truncate()
                                    .child(SharedString::from(bank_name)),
                            )
                            .when(!short.is_empty() || !card.bin.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme::alpha(theme::WHITE, 0.85))
                                        .child(SharedString::from(format!("Tài khoản ngân hàng · BIN {}", card.bin))),
                                )
                            }),
                    ),
            );
        let info_row = |label: &'static str, value: String, big: bool| {
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(label))
                .child(
                    div()
                        .text_size(px(if big { 20. } else { 14. }))
                        .font_weight(if big { FontWeight::BOLD } else { FontWeight::SEMIBOLD })
                        .text_color(rgb(theme::TEXT_BRIGHT))
                        .child(SharedString::from(value)),
                )
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(14.))
            .pt(px(12.))
            .pb(px(14.))
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .gap(px(8.))
                    .child(info_row("Số tài khoản", pretty, true))
                    .child(
                        ui::icon_button(("bank-copy", key), "copy", "Sao chép số tài khoản").on_click(cx.listener(
                            move |this, _, _, cx| this.copy_bank_value(acc_copy.clone(), "số tài khoản", cx),
                        )),
                    ),
            )
            .child({
                use crate::bridge::bankcard::HolderLookup;
                let note = |t: String, color: u32| div().text_size(px(11.)).text_color(rgb(color)).child(SharedString::from(t));
                let link = |id: &'static str, t: &'static str| {
                    div()
                        .id((id, key))
                        .text_size(px(11.))
                        .text_color(rgb(theme::LINK))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .child(t)
                };
                let pending = |t: &'static str| {
                    div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_DIM)).child(t)
                };
                let wrap = div().flex().flex_col().gap(px(2.)).child(
                    div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child("Chủ tài khoản"),
                );
                match holder {
                    Some(HolderLookup::Found(name)) => wrap
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_BRIGHT))
                                .child(SharedString::from(name)),
                        )
                        .child(note("✓ Tra cứu từ ngân hàng (NAPAS)".into(), theme::GREEN)),
                    None => wrap.child(pending("Đang tra cứu…")),
                    Some(HolderLookup::NoKey) if sender_holder.is_some() => wrap
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_BRIGHT))
                                .child(SharedString::from(sender_holder.unwrap_or_default())),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(4.))
                                .child(note("Theo tin nhắn kèm của người gửi ·".into(), theme::TEXT_DIM))
                                .child(
                                    link("bank-holder-setup", "Tra từ ngân hàng")
                                        .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::OpenBankLookupSettings))),
                                ),
                        ),
                    Some(HolderLookup::NoKey) => wrap.child(pending("Chưa tra cứu")).child(
                        div().flex().gap(px(4.)).child(note("Cần key VietQR để tra tên từ ngân hàng —".into(), theme::TEXT_DIM)).child(
                            link("bank-holder-setup", "Cài đặt")
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::OpenBankLookupSettings))),
                        ),
                    ),
                    Some(HolderLookup::Failed(err)) => wrap.child(pending("Không tra cứu được")).child(
                        div().flex().flex_wrap().gap(px(4.)).child(note(err, theme::RED)).child(
                            link("bank-holder-retry", "Thử lại").on_click(cx.listener(|this, _, _, cx| this.retry_bank_holders(cx))),
                        ),
                    ),
                }
            })
            .when(!card.amount.is_empty(), |d| d.child(info_row("Số tiền", format!("{} ₫", card.amount), false)))
            .when(!purpose.is_empty(), |d| d.child(info_row("Nội dung chuyển khoản", purpose.clone(), false)))
            .when(!qr.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id(("bank-qr", key))
                                .p(px(8.))
                                .rounded(px(10.))
                                .bg(rgb(theme::WHITE))
                                .cursor_pointer()
                                .child(images::cover(&qr, 200.0, 200.0, 0.0, cx))
                                .tooltip(ui::tip("Bấm để phóng to mã QR"))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(AppEvent::ViewImages { full: vec![qr_view.clone()], thumb: vec![qr_view.clone()], index: 0 })
                                })),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Quét bằng app ngân hàng để chuyển khoản nhanh"),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        ui::primary_button(("bank-save", key), "Lưu vào Ví QR")
                            .flex_1()
                            .py(px(7.))
                            .on_click(cx.listener(move |this, _, _, cx| this.save_bank_card(uid, cx))),
                    )
                    .child(
                        ui::secondary_button(("bank-wallet", key), "Mở Ví")
                            .py(px(7.))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::OpenWallet(None)))),
                    ),
            );
        shell().child(header).child(body).into_any_element()
    }

    /// Thẻ âm thanh (tin thoại / file mp3, wav…): tên + dung lượng, bên dưới là hàng ▶ · thời gian ·
    /// thanh tua · loa. Phát qua trình phát toàn cục nên chuyển hội thoại nhạc vẫn chạy.
    fn render_audio_card(&self, row: &MsgRow, cx: &mut Context<Self>) -> AnyElement {
        let pc = &row.pc;
        let key = row.uid as usize;
        let uid = row.uid;
        let voice = pc.kind == Kind::Audio;
        let (title, meta) = if voice {
            ("Tin nhắn thoại".to_string(), "Âm thanh".to_string())
        } else {
            (
                if pc.file_name.is_empty() { "Tệp âm thanh".to_string() } else { pc.file_name.clone() },
                format!(
                    "{}{}",
                    pc.file_ext.to_uppercase(),
                    if pc.file_size > 0 { format!(" · {}", ui::human_size(pc.file_size)) } else { String::new() }
                ),
            )
        };
        let (url, name, ext, size) = (pc.url.clone(), pc.file_name.clone(), pc.file_ext.clone(), pc.file_size);
        let weak = cx.weak_entity();
        div()
            .id(("audio-card", key))
            // bề rộng CỐ ĐỊNH (không max_w) để thanh tua flex_1 được đo đúng — như thẻ link
            .w(px(420.))
            .max_w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .bg(rgb(theme::BG_SIDEBAR))
            .border_1()
            .border_color(rgb(theme::BG_PANEL))
            .rounded(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(icons::icon(if voice { "mic" } else { "music" }, 28.0, theme::TEXT_MUTED))
                    .child(
                        div()
                            .id(("audio-title", key))
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(card_title(title))
                            .child(card_meta(meta))
                            // Bấm tên file → popup FileViewer (tải về / mở bằng ứng dụng khác).
                            .when(!voice, |d| {
                                d.cursor_pointer().on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(AppEvent::ViewFile {
                                        url: url.clone(),
                                        name: name.clone(),
                                        ext: ext.clone(),
                                        size,
                                    })
                                }))
                            }),
                    ),
            )
            .child(audio_player::inline_controls(
                key,
                &pc.url,
                move |_, cx| {
                    weak.update(cx, |this, cx| this.play_audio(uid, cx)).ok();
                },
                cx,
            ))
            .into_any_element()
    }

    /// Lưới album kiểu Discord: ô ảnh lấp đầy (cover) + click mở lightbox; quá 6 ảnh → ô cuối phủ "+N".
    fn render_album_grid(&self, row: &MsgRow, full: &[String], thumb: &[String], cx: &mut Context<Self>) -> AnyElement {
        const W: f32 = 400.0;
        const G: f32 = 4.0;
        let n = full.len();
        let key = row.uid as usize;
        let half = (W - G) / 2.0;
        let third = (W - 2.0 * G) / 3.0;
        let (full_all, thumb_all) = (full.to_vec(), thumb.to_vec());

        let cell = |idx: usize, w: f32, h: f32, more: usize, cx: &mut Context<Self>| -> AnyElement {
            let (f, t) = (full_all.clone(), thumb_all.clone());
            div()
                .id(("album-cell", key * 16 + idx))
                .relative()
                .flex_none()
                .cursor_pointer()
                .child(images::cover(thumb.get(idx).map(String::as_str).unwrap_or(""), w, h, 4.0, cx))
                .when(more > 0, |d| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .bg(theme::alpha(0x000000, 0.55))
                            .text_size(px(24.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::WHITE))
                            .child(SharedString::from(format!("+{more}"))),
                    )
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(AppEvent::ViewImages { full: f.clone(), thumb: t.clone(), index: idx })
                }))
                .into_any_element()
        };
        let hrow = || div().flex().gap(px(G));
        let grid = div().flex().flex_col().gap(px(G));

        let grid = match n {
            0 => grid,
            1 => grid.child(cell(0, W, 300.0, 0, cx)),
            2 => grid.child(hrow().child(cell(0, half, half, 0, cx)).child(cell(1, half, half, 0, cx))),
            3 => {
                // Lớn trái + 2 nhỏ phải (xếp chồng) — như Discord.
                let big = (W - G) * 0.6;
                let side = W - G - big;
                let h = 272.0;
                grid.child(
                    hrow().child(cell(0, big, h, 0, cx)).child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(G))
                            .child(cell(1, side, (h - G) / 2.0, 0, cx))
                            .child(cell(2, side, (h - G) / 2.0, 0, cx)),
                    ),
                )
            }
            4 => grid
                .child(hrow().child(cell(0, half, half, 0, cx)).child(cell(1, half, half, 0, cx)))
                .child(hrow().child(cell(2, half, half, 0, cx)).child(cell(3, half, half, 0, cx))),
            _ => {
                // 5+: hàng trên 2 ô lớn, hàng dưới 3 ô nhỏ. Tối đa 5 ô; còn dư → ô cuối phủ "+N".
                let shown = n.min(5);
                let mut bottom = hrow();
                for i in 2..shown {
                    let more = if i == 4 && n > 5 { n - 5 + 1 } else { 0 };
                    bottom = bottom.child(cell(i, third, 120.0, more, cx));
                }
                grid.child(hrow().child(cell(0, half, 150.0, 0, cx)).child(cell(1, half, 150.0, 0, cx))).child(bottom)
            }
        };
        grid.into_any_element()
    }

    // ---- menu ngữ cảnh / popup biểu cảm ----------------------------------------------------------

    fn menu_item(id: impl Into<gpui::ElementId>, icon: &str, label: impl Into<SharedString>, enabled: bool) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(10.))
            .pl(px(8.))
            .pr(px(12.))
            .py(px(7.))
            .rounded(px(4.))
            .text_color(rgb(if enabled { theme::TEXT_MUTED } else { theme::TEXT_DISABLED }))
            .when(enabled, |d| {
                d.cursor_pointer().hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::WHITE)))
            })
            .when(!icon.is_empty(), |d| {
                d.child(icons::icon(icon, 18.0, if enabled { theme::TEXT_MUTED } else { theme::TEXT_DISABLED }))
            })
            .child(div().flex_1().child(label.into()))
    }

    fn menu_separator() -> Div {
        div().h(px(1.)).mx(px(6.)).my(px(5.)).bg(rgb(theme::BG_SIDEBAR))
    }

    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let row = self.row(menu.uid)?;
        let uid = menu.uid;
        let has_text = !row.text.is_empty();
        let has_ids = !row.msg.msg_id.is_empty() || !row.msg.cli_msg_id.is_empty();
        let has_msg_id = !row.msg.msg_id.is_empty();
        // Ghim: tin đã lên máy chủ (có id), không phải dòng hệ thống / tin đã thu hồi.
        let pinned = self.is_pinned(&row.msg);
        let can_pin = has_ids && !matches!(row.pc.kind, Kind::System | Kind::Empty);
        let can_forward = self.can_forward(row);
        let private_native = self.client.has_private_pins(self.ty);
        let can_see_readers = has_ids && self.read_state.supported && self.is_mine(&row.msg) && !matches!(row.pc.kind, Kind::System | Kind::Call);
        // Thu hồi: chỉ tin của mình; tin báo cuộc gọi không thu hồi được.
        let mine = self.is_mine(&row.msg) && row.pc.kind != Kind::Call;
        let from_id = row.msg.from_id.clone();
        // File / ảnh / video của tin → (url, tên, đuôi) để "Mở Thư Mục Chứa".
        let media = Self::media_target(&row.pc);
        let (from_name, from_avatar) = (row.who.clone(), row.avatar.clone());

        // Chạy một hành động rồi đóng menu.
        macro_rules! act {
            ($cx:expr, $body:expr) => {
                $cx.listener(move |this: &mut Self, _, _, cx| {
                    this.close_menu(cx);
                    #[allow(clippy::redundant_closure_call)]
                    ($body)(this, cx);
                })
            };
        }

        let panel = div()
            .flex()
            .flex_col()
            .p(px(6.))
            .bg(rgb(theme::BG_MENU))
            .border_1()
            .border_color(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .shadow_lg()
            .text_size(px(14.))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)));

        let emoji_rows = |cx: &mut Context<Self>| {
            let mut list = div().flex().flex_col();
            for (ix, (emoji, name)) in EMOJI_LIST.iter().enumerate() {
                list = list.child(
                    Self::menu_item(("menu-emoji", ix), "", *name, true)
                        .child(self::emoji(emoji, 18.0))
                        .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.toggle_reaction(uid, emoji, cx))),
                );
            }
            list
        };

        let panel = match menu.kind {
            // Popup chọn thêm biểu cảm (từ nút 😀+ của thanh action).
            MenuKind::Emoji => panel.w(px(200.)).child(emoji_rows(cx)),
            MenuKind::Context => {
                // ---- Hàng reaction nhanh ở ĐẦU menu (❤️👍🤣😮😢😡 + thêm) ----
                let mut head = div().flex().items_center().gap(px(2.)).px(px(4.)).py(px(2.));
                for (ix, emoji) in QUICK_REACTIONS.iter().enumerate() {
                    head = head.child(
                        div()
                            .id(("menu-quick", ix))
                            .min_w(px(34.))
                            .h(px(30.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(6.))
                            .text_size(px(18.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
                            .child(self::emoji(emoji, 20.0))
                            .tooltip(ui::tip("Bày tỏ cảm xúc"))
                            .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.toggle_reaction(uid, emoji, cx))),
                    );
                }
                let mut panel = panel.w(px(260.)).child(head).child(Self::menu_separator());

                // ---- "Thêm Biểu Cảm" (mở rộng tại chỗ: danh sách emoji + :tên:) ----
                panel = panel.child(
                    Self::menu_item("menu-more-emoji", "smiley", "Thêm Biểu Cảm", true)
                        .child(icons::icon(
                            if menu.sub == Submenu::Emoji { "chevron-down" } else { "chevron-right" },
                            14.0,
                            theme::TEXT_DIM,
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_submenu(Submenu::Emoji, cx))),
                );
                if menu.sub == Submenu::Emoji {
                    panel = panel.child(
                        div().id("menu-emoji-scroll").max_h(px(220.)).overflow_y_scroll().pl(px(12.)).child(emoji_rows(cx)),
                    );
                }

                // Đang bôi đen một phần tin này → "Sao chép" chỉ lấy phần đó.
                let copy_label = if self.text_sel.as_ref().is_some_and(|s| s.uid == uid && !s.range().is_empty()) {
                    "Sao Chép Đoạn Đã Chọn"
                } else {
                    "Sao Chép Văn Bản"
                };
                panel = panel
                    .child(Self::menu_item("menu-reply", "reply", "Trả lời", true).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.close_menu(cx);
                            this.start_reply(uid, cx);
                            let focus = this.input_focus_handle(cx);
                    window.focus(&focus, cx);
                        },
                    )))
                    .child(Self::menu_item("menu-forward", "forward", "Chuyển tiếp", can_forward).when(can_forward, |d| {
                        d.on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.forward_message_flow(uid, cx)))
                    }))
                    .child(Self::menu_item("menu-select", "select", "Chọn Nhiều Tin Nhắn", can_forward).when(can_forward, |d| {
                        d.on_click(cx.listener(move |this, _, window, cx| {
                            this.close_menu(cx);
                            this.start_select(uid, cx);
                            window.focus(&this.select_focus.clone(), cx);
                        }))
                    }))
                    .child(Self::menu_separator())
                    .child(Self::menu_item("menu-copy", "copy", copy_label, has_text).when(has_text, |d| {
                        d.on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.copy_text(uid, cx)))
                    }))
                    // Đang ghim → bỏ ghim ngay; chưa ghim → xổ hai lựa chọn "cho mọi người" / "cho riêng tôi".
                    .child(if pinned {
                        Self::menu_item("menu-pin", "pin", "Bỏ Ghim Tin Nhắn", true)
                            .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.unpin_message(uid, cx)))
                    } else {
                        Self::menu_item("menu-pin", "pin", "Ghim Tin Nhắn", can_pin).when(can_pin, |d| {
                            d.child(icons::icon(
                                if menu.sub == Submenu::Pin { "chevron-down" } else { "chevron-right" },
                                14.0,
                                theme::TEXT_DIM,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_submenu(Submenu::Pin, cx)))
                        })
                    })
                    .when(menu.sub == Submenu::Pin && !pinned && can_pin, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .pl(px(12.))
                                .child(
                                    Self::menu_item("menu-pin-all", "", "Ghim cho mọi người", true)
                                        .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.pin_message(uid, false, cx))),
                                )
                                .child(
                                    Self::menu_item("menu-pin-me", "", "Ghim cho riêng tôi", true)
                                        .tooltip(ui::tip(if private_native {
                                            "Chỉ bạn thấy tin ghim này"
                                        } else {
                                            "Chỉ bạn thấy — kênh này không có ghim riêng nên Zacord lưu trên máy này"
                                        }))
                                        .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.pin_message(uid, true, cx))),
                                ),
                        )
                    })
                    .when(can_see_readers, |d| {
                        d.child(
                            Self::menu_item("menu-readers", "check-all", "Ai Đã Đọc", true)
                                .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.show_readers(uid, cx))),
                        )
                    })
                    .child(
                        Self::menu_item(
                            "menu-bookmark",
                            "bookmark",
                            if self.is_bookmarked(uid) { "Bỏ Đánh Dấu Tin Nhắn" } else { "Đánh Dấu Tin Nhắn" },
                            true,
                        )
                        .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.toggle_bookmark(uid, cx))),
                    );

                // ---- "Tạo Nhắc Hẹn" với các mốc nhanh (kiểu Discord "Nhắc tôi sau …") ----
                panel = panel.child(
                    Self::menu_item("menu-remind", "clock", "Tạo Nhắc Hẹn", true)
                        .child(icons::icon(
                            if menu.sub == Submenu::Remind { "chevron-down" } else { "chevron-right" },
                            14.0,
                            theme::TEXT_DIM,
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_submenu(Submenu::Remind, cx))),
                );
                if menu.sub == Submenu::Remind {
                    let mut sub = div().flex().flex_col().pl(px(12.));
                    for (ix, (label, start_ms)) in Self::reminder_presets().into_iter().enumerate() {
                        sub = sub.child(Self::menu_item(("menu-remind-preset", ix), "", label, true).on_click(act!(cx, 
                            move |this: &mut Self, cx: &mut Context<Self>| this.create_reminder_at(uid, start_ms, cx)
                        )));
                    }
                    panel = panel.child(sub.child(Self::menu_separator()).child(
                        Self::menu_item("menu-remind-custom", "", "Tuỳ chỉnh…", true)
                            .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.create_reminder_flow(uid, cx))),
                    ));
                }

                // ---- File / ảnh / video: mở thư mục chứa (tải về bản tạm nếu chưa có trên máy) ----
                if let Some((url, name, ext)) = media {
                    panel = panel.child(Self::menu_separator()).child(
                        Self::menu_item("menu-reveal", "folder", "Mở Thư Mục Chứa", true).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.close_menu(cx);
                                super::focus::reveal_media(url.clone(), name.clone(), ext.clone());
                            },
                        )),
                    );
                }

                panel
                    .child(Self::menu_separator())
                    .child(
                        Self::menu_item("menu-copy-link", "link", "Sao Chép Đường Dẫn Tin Nhắn", has_msg_id).when(
                            has_msg_id,
                            |d| d.on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.copy_message_link(uid, cx))),
                        ),
                    )
                    .child(
                        Self::menu_item("menu-details", "info", "Xem Chi Tiết", true)
                            .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.show_message_details(uid, cx))),
                    )
                    .child(Self::menu_item("menu-profile", "person", "Xem Hồ Sơ", !from_id.is_empty()).when(
                        !from_id.is_empty(),
                        |d| {
                            d.on_click(cx.listener(move |this, _, _, cx| {
                                this.close_menu(cx);
                                cx.emit(AppEvent::OpenProfile {
                                    uid: from_id.clone(),
                                    name: from_name.clone(),
                                    avatar: from_avatar.clone(),
                                    source: this.friend_source(),
                                });
                            }))
                        },
                    ))
                    // ---- Hàng "Thu hồi" (phá huỷ) — chỉ với tin CỦA MÌNH; chữ đỏ, hover nền đỏ chữ trắng ----
                    .when(mine, |d| d.child(Self::menu_separator()))
                    .when(mine, |d| d.child(
                        div()
                            .id("menu-undo")
                            .group("menu-undo")
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .pl(px(8.))
                            .pr(px(12.))
                            .py(px(7.))
                            .rounded(px(4.))
                            .map(|d| {
                                if has_ids {
                                    d.text_color(rgb(theme::RED))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(theme::RED)).text_color(rgb(theme::WHITE)))
                                        .child(
                                            icons::icon("trash", 18.0, theme::RED)
                                                .group_hover("menu-undo", |s| s.text_color(rgb(theme::WHITE))),
                                        )
                                        .on_click(act!(cx, move |this: &mut Self, cx: &mut Context<Self>| this.undo_message(uid, cx)))
                                } else {
                                    d.text_color(rgb(theme::TEXT_DISABLED))
                                        .child(icons::icon("trash", 18.0, theme::TEXT_DISABLED))
                                }
                            })
                            .child("Thu Hồi"),
                    ))
            }
        };

        Some(
            deferred(anchored().position(menu.pos).snap_to_window_with_margin(Edges::all(px(8.))).child(panel))
                .with_priority(1)
                .into_any_element(),
        )
    }
}

/// Chữ tooltip của chip cảm xúc (kiểu Discord): "Bạn, A và B đã bày tỏ cảm xúc". Quá 3 người →
/// "A, B, C và N người khác". Kèm gợi ý bấm (gỡ / bày tỏ).
/// Số tên tối đa liệt kê trong tooltip chip cảm xúc; còn lại gộp "và N người khác".
const REACTION_TIP_MAX_NAMES: usize = 12;

/// Câu tóm tắt ngắn (≤ 3 người): "A", "A và B", "A, B và C"; đông hơn → "N người".
fn reaction_tip_summary(names: &[String], count: i64) -> String {
    let total = (count.max(0) as usize).max(names.len());
    match names.len() {
        _ if total > 3 || names.is_empty() => format!("{total} người"),
        1 => names[0].clone(),
        n => format!("{} và {}", names[..n - 1].join(", "), names[n - 1]),
    }
}

/// Tooltip chip cảm xúc: emoji lớn + câu tóm tắt (tự xuống dòng, không tràn khung); đông người →
/// thêm danh sách tên (mỗi người một dòng, cắt "…" nếu dài) tối đa `REACTION_TIP_MAX_NAMES` người.
struct ReactionTooltip {
    emoji: String,
    names: Vec<String>,
    count: i64,
    mine: bool,
}

impl Render for ReactionTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        const W: f32 = 280.0;
        let total = (self.count.max(0) as usize).max(self.names.len());
        let summary = format!("{} đã bày tỏ cảm xúc", reaction_tip_summary(&self.names, self.count));
        let hint = if self.mine { "Bấm để gỡ cảm xúc" } else { "Bấm để bày tỏ cảm xúc này" };
        let header = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(div().flex_none().child(self::emoji(&self.emoji, 30.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .w_full()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(SharedString::from(summary)),
                    )
                    .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(hint)),
            );
        let mut root = div()
            .w(px(W))
            .flex()
            .flex_col()
            .gap(px(8.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(6.))
            .bg(rgb(theme::BG_MENU))
            .shadow_md()
            .font_family(theme::FONT_UI)
            .child(header);
        if total > 3 && !self.names.is_empty() {
            let mut list = div().w_full().flex().flex_col().gap(px(3.)).pt(px(6.)).border_t_1().border_color(rgb(theme::SEP));
            for name in self.names.iter().take(REACTION_TIP_MAX_NAMES) {
                list = list.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().flex_none().size(px(4.)).rounded_full().bg(rgb(theme::TEXT_DIM)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT))
                                .child(SharedString::from(name.clone())),
                        ),
                );
            }
            let rest = total.saturating_sub(self.names.len().min(REACTION_TIP_MAX_NAMES));
            if rest > 0 {
                list = list.child(
                    div().text_size(px(12.)).italic().text_color(rgb(theme::TEXT_DIM)).child(format!("và {rest} người khác")),
                );
            }
            root = root.child(list);
        }
        root
    }
}

/// Vị trí các link gắn vào chữ: lần xuất hiện thứ `nth` của đoạn chữ trong tin. Bỏ link chồng lên link trước.
fn anchor_ranges(text: &str, links: &[(String, String, usize)]) -> Vec<(Range<usize>, String)> {
    let mut out: Vec<(Range<usize>, String)> = Vec::new();
    for (label, url, nth) in links {
        let Some((start, _)) = text.char_indices().filter(|(i, _)| text[*i..].starts_with(label.as_str())).nth(*nth) else { continue };
        let r = start..start + label.len();
        if !out.iter().any(|(o, _)| o.start < r.end && r.start < o.end) {
            out.push((r, url.clone()));
        }
    }
    out
}

/// Các đoạn `http://` / `https://` trong chữ (byte range), bỏ dấu câu dính cuối (".,;:!?)…").
fn url_ranges(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let Some(pos) = rest.find("http://").into_iter().chain(rest.find("https://")).min() else { break };
        let start = i + pos;
        let len = text[start..].find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"')).unwrap_or(text.len() - start);
        let mut end = start + len;
        while end > start {
            let Some(c) = text[..end].chars().next_back() else { break };
            if matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '…') {
                end -= c.len_utf8();
            } else {
                break;
            }
        }
        if end - start > "https://".len() {
            out.push(start..end);
        }
        i = (start + len).max(start + 1);
    }
    out
}

#[cfg(test)]
mod url_tests {
    #[test]
    fn finds_urls() {
        let t = "xem https://a.vn/x?y=1, và http://b.com.";
        let r = super::url_ranges(t);
        assert_eq!(r.iter().map(|r| &t[r.clone()]).collect::<Vec<_>>(), vec!["https://a.vn/x?y=1", "http://b.com"]);
        assert!(super::url_ranges("không có link").is_empty());
    }

    #[test]
    fn finds_anchored_links() {
        let t = "xem đây, rồi đây nhé";
        let l = |s: &str, u: &str, n| (s.to_string(), u.to_string(), n);
        let r = super::anchor_ranges(t, &[l("đây", "https://a.vn", 1), l("rồi đây", "https://b.vn", 0), l("đây", "https://c.vn", 5)]);
        assert_eq!(r.len(), 1);
        assert_eq!((&t[r[0].0.clone()], r[0].1.as_str()), ("đây", "https://a.vn"));
        assert_eq!(r[0].0.start, t.rfind("đây").unwrap());
    }
}
