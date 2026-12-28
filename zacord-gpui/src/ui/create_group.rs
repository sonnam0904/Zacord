// SPDX-License-Identifier: GPL-3.0-or-later
//
// CreateGroupDialog — tạo nhóm mới (nút "Tạo nhóm" cạnh "Bạn bè", dùng chung cho Zalo / Lotus Chat / Telegram):
// đặt tên, chọn thành viên từ danh bạ, tạo xong mở luôn nhóm đó. Lỗi hiện ngay trong hộp để sửa rồi thử lại.

use std::ops::Range;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString, UniformListScrollHandle, Window,
    div, prelude::*, px, rgb, uniform_list,
};

use crate::bridge::{Contact, ZcaClient};
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AppEvent, icons, images};

const MAX_NAME: usize = 100;

struct Person {
    id: String,
    name: String,
    avatar: String,
    checked: bool,
}

/// Nhóm đã tạo nhưng còn người chưa vào được → giữ hộp lại để báo tên.
struct Created {
    gid: String,
    name: String,
    missing: Vec<String>,
}

pub struct CreateGroupDialog {
    client: ZcaClient,
    name: Entity<TextInput>,
    search: Entity<TextInput>,
    people: Vec<Person>,
    status: Option<SharedString>, // "Đang tải…" / lỗi tải / danh bạ trống
    error: Option<SharedString>,
    busy: bool,
    created: Option<Created>,
    scroll: UniformListScrollHandle,
}

impl EventEmitter<AppEvent> for CreateGroupDialog {}

impl Focusable for CreateGroupDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.read(cx).focus_handle(cx)
    }
}

/// Tên nhóm khi người dùng để trống: ghép tên thành viên, dài quá thì thêm "…".
fn default_name(names: &[&str]) -> String {
    ui::ellipsize(&names.join(", "), MAX_NAME - 1)
}

impl CreateGroupDialog {
    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        let loader = client.clone();
        ui::api(cx, move || loader.contacts(), |this: &mut Self, result, cx| {
            match result {
                Ok(list) => {
                    this.people = list.into_iter().filter(|c| !c.user_id.is_empty()).map(Self::person).collect();
                    this.status = this.people.is_empty().then(|| "Danh bạ chưa có ai để thêm vào nhóm.".into());
                }
                Err(e) => this.status = Some(format!("Không tải được danh bạ: {e}").into()),
            }
            cx.notify();
        });
        let name = cx.new(|cx| TextInput::new("Tên nhóm (để trống: lấy tên thành viên)", cx));
        let search = cx.new(|cx| TextInput::new("Tìm theo tên…", cx));
        cx.subscribe(&name, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.create(cx),
            InputEvent::Changed => cx.notify(),
            _ => {}
        })
        .detach();
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => cx.notify(),
            // Enter: đúng MỘT người khớp → chọn / bỏ chọn, xoá chữ tìm để gõ tên người kế tiếp.
            InputEvent::Submit => {
                let query = this.query(cx);
                let hits: Vec<usize> = (0..this.people.len()).filter(|&ix| this.hit(ix, &query)).collect();
                if let ([ix], false) = (&hits[..], query.is_empty()) {
                    this.toggle(*ix, cx);
                    this.search.update(cx, |s, cx| s.clear(cx));
                }
            }
            _ => {}
        })
        .detach();
        CreateGroupDialog {
            client,
            name,
            search,
            people: Vec::new(),
            status: Some("Đang tải danh bạ…".into()),
            error: None,
            busy: false,
            created: None,
            scroll: UniformListScrollHandle::new(),
        }
    }

    fn person(c: Contact) -> Person {
        Person {
            name: if c.display_name.is_empty() { c.user_id.clone() } else { c.display_name },
            id: c.user_id,
            avatar: c.avatar,
            checked: false,
        }
    }

    fn query(&self, cx: &App) -> String {
        ui::fold_vn(self.search.read(cx).text().trim())
    }

    fn hit(&self, ix: usize, query: &str) -> bool {
        ui::fold_vn(&self.people[ix].name).contains(query)
    }

    fn toggle(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if let Some(p) = self.people.get_mut(ix) {
            p.checked = !p.checked;
            self.error = None;
            cx.notify();
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.created.is_some() {
            return;
        }
        let picked: Vec<&Person> = self.people.iter().filter(|p| p.checked).collect();
        if picked.is_empty() {
            self.error = Some("Hãy chọn ít nhất một người.".into());
            return cx.notify();
        }
        let typed: String = self.name.read(cx).text().trim().chars().take(MAX_NAME).collect();
        let name = if typed.is_empty() {
            default_name(&picked.iter().map(|p| p.name.as_str()).collect::<Vec<_>>())
        } else {
            typed
        };
        let ids: Vec<String> = picked.iter().map(|p| p.id.clone()).collect();
        self.busy = true;
        self.error = None;
        cx.notify();
        let (client, title) = (self.client.clone(), name.clone());
        ui::api(cx, move || client.create_group(&title, &ids), move |this, result, cx| {
            this.busy = false;
            match result {
                Ok((gid, missing)) => {
                    this.emit(AppEvent::RefreshConversations, cx);
                    if missing.is_empty() {
                        return this.open(gid, name, cx);
                    }
                    let missing = missing
                        .into_iter()
                        .map(|id| this.people.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or(id))
                        .collect();
                    this.created = Some(Created { gid, name, missing });
                }
                Err(e) => this.error = Some(format!("Không tạo được nhóm: {e}").into()),
            }
            cx.notify();
        });
    }

    /// Gắn kèm kênh của hộp này: đang chia đôi màn hình thì ô kia không nhận nhầm.
    fn emit(&self, event: AppEvent, cx: &mut Context<Self>) {
        cx.emit(AppEvent::in_account(self.client.kind(), event));
    }

    fn open(&mut self, gid: String, name: String, cx: &mut Context<Self>) {
        self.emit(AppEvent::OpenGroup { gid, name }, cx);
    }

    fn render_row(&self, row: usize, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = &self.people[ix];
        let checked = p.checked;
        div()
            .id(("group-person", row))
            .h(px(46.))
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(8.))
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
            .child(
                div().size(px(18.)).flex_none().flex().items_center().justify_center().rounded(px(4.)).border_1().map(|d| {
                    if checked {
                        d.bg(rgb(theme::BLURPLE)).border_color(rgb(theme::BLURPLE)).child(icons::icon("check", 14.0, theme::WHITE))
                    } else {
                        d.border_color(rgb(theme::TEXT_FAINT))
                    }
                }),
            )
            .child(images::avatar(&p.avatar, &p.name, 32.0, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(if checked { theme::WHITE } else { theme::TEXT }))
                    .child(SharedString::from(p.name.clone())),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(ix, cx)))
            .into_any_element()
    }

    /// Đã tạo nhóm nhưng thiếu người.
    fn render_created(&self, c: &Created, cx: &mut Context<Self>) -> AnyElement {
        let (gid, name) = (c.gid.clone(), c.name.clone());
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(16.))
            .child(SharedString::from(format!("Đã tạo nhóm “{}”.", c.name)))
            .child(
                div()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(SharedString::from(format!("Chưa thêm được: {}. Có thể họ không cho phép người khác thêm vào nhóm.", c.missing.join(", ")))),
            )
            .child(div().flex().justify_end().pt(px(6.)).child(
                ui::primary_button("group-open", "Mở nhóm")
                    .on_click(cx.listener(move |this, _, _, cx| this.open(gid.clone(), name.clone(), cx))),
            ))
            .into_any_element()
    }
}

impl Render for CreateGroupDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let card = ui::dialog_card(420.).bg(rgb(theme::BG_SIDEBAR)).child(ui::dialog_header(
            format!("Tạo nhóm {}", self.client.kind().service_name()),
            cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal)),
        ));
        if let Some(c) = &self.created {
            return card.child(self.render_created(c, cx));
        }
        let query = self.query(cx);
        // Người đã chọn luôn hiện, để thấy và bỏ chọn được dù đang tìm tên khác.
        let shown: Vec<usize> = (0..self.people.len()).filter(|&ix| self.people[ix].checked || self.hit(ix, &query)).collect();
        let picked = self.people.iter().filter(|p| p.checked).count();
        let note = self.status.clone().or_else(|| shown.is_empty().then(|| "Không tìm thấy ai.".into()));
        let label = match (self.busy, picked) {
            (true, _) => "Đang tạo…".to_string(),
            (_, 0) => "Tạo nhóm".to_string(),
            (_, n) => format!("Tạo nhóm ({n})"),
        };
        card.h(px(580.))
            .child(div().flex_none().px(px(12.)).pt(px(12.)).child(ui::input_box(&self.name)))
            .child(div().flex_none().px(px(12.)).pt(px(8.)).child(ui::input_box(&self.search)))
            .child(match note {
                Some(note) => div().flex_1().p(px(16.)).text_color(rgb(theme::TEXT_DIM)).child(note).into_any_element(),
                None => div()
                    .flex_1()
                    .min_h_0()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .child(
                        uniform_list(
                            "group-people",
                            shown.len(),
                            cx.processor(move |this, range: Range<usize>, _window, cx| {
                                range.filter_map(|row| shown.get(row).map(|&ix| this.render_row(row, ix, cx))).collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .flex_1(),
                    )
                    .into_any_element(),
            })
            .when_some(self.error.clone(), |d, e| {
                d.child(div().flex_none().px(px(14.)).py(px(8.)).text_color(rgb(theme::RED)).child(e))
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap(px(8.))
                    .p(px(12.))
                    .border_t_1()
                    .border_color(rgb(theme::BORDER))
                    .child(ui::ghost_button("group-cancel", "Huỷ").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
                    .child(
                        ui::primary_button("group-ok", label)
                            .when(picked == 0 || self.busy, |b| b.opacity(0.5))
                            .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
                    ),
            )
    }
}

impl CreateGroupDialog {
    /// Dev (`ZACORD_OPEN_DIALOG=newgroup:<n>`): chọn sẵn `n` người đầu danh bạ rồi bấm tạo (n = 0: chỉ mở hộp).
    pub fn debug_create(&mut self, n: usize, cx: &mut Context<Self>) {
        self.people.iter_mut().take(n).for_each(|p| p.checked = true);
        self.create(cx);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_name_joins_and_shortens() {
        assert_eq!(super::default_name(&["An", "Bình"]), "An, Bình");
        let long = super::default_name(&["Nguyễn Thị Phương Thảo"; 20]);
        assert!(long.chars().count() <= super::MAX_NAME && long.ends_with('…'));
    }
}
