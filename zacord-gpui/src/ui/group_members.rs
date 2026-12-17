// SPDX-License-Identifier: GPL-3.0-or-later
//
// GroupMembersDialog — danh sách thành viên một nhóm (kiểu panel member của Discord). Mở từ nút
// "Thành viên" ở header chat khi đang xem nhóm.
//
// (Hiện chưa nơi nào mở dialog này — nút "Thành viên" đang bật/tắt sidebar phải — nên tắt cảnh báo
// dead_code cho tới khi được nối vào.)
#![allow(dead_code)]

use std::ops::Range;

use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString,
    UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list,
};
use serde_json::Value;

use crate::bridge::{FriendSource, ZcaClient};
use crate::theme;
use crate::ui::{self, AppEvent, images};

/// Chuỗi KHÔNG RỖNG đầu tiên trong các khoá `keys`.
fn pick(o: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// Dò danh sách profile thành viên trong response group-members (map uid→profile hoặc mảng).
fn extract_members(o: &Value) -> Vec<Value> {
    let root = o.get("data").unwrap_or(o);
    match root {
        Value::Array(items) => items.clone(),
        Value::Object(obj) => {
            // map uid → profile, hoặc có khoá "profiles"/"members".
            if let Some(Value::Array(members)) = obj.get("members") {
                return members.clone();
            }
            let inner = match obj.get("profiles") {
                Some(profiles) => profiles.as_object(),
                None => Some(obj),
            };
            inner.map(|map| map.values().filter(|v| v.is_object()).cloned().collect()).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

struct Member {
    uid: String,
    display: String, // tên hiển thị (fallback uid)
    avatar: String,
}

pub struct GroupMembersDialog {
    client: ZcaClient,
    focus_handle: FocusHandle,
    title: SharedString,
    group_id: String,
    members: Vec<Member>,
    note: Option<&'static str>, // dòng thông báo thay cho danh sách (lỗi / trống)
    scroll: UniformListScrollHandle,
}

impl EventEmitter<AppEvent> for GroupMembersDialog {}

impl Focusable for GroupMembersDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl GroupMembersDialog {
    pub fn new(client: ZcaClient, group_id: String, group_name: String, cx: &mut Context<Self>) -> Self {
        let this = GroupMembersDialog {
            client: client.clone(),
            focus_handle: cx.focus_handle(),
            title: if group_name.is_empty() { "Thành viên".into() } else { group_name.into() },
            group_id: group_id.clone(),
            members: Vec::new(),
            note: None,
            scroll: UniformListScrollHandle::new(),
        };
        // Lấy danh sách uid thành viên từ group info, rồi lấy profile.
        ui::api(
            cx,
            move || client.group_info(&group_id),
            |this, result, cx| {
                if let Ok(group) = result {
                    this.load_members(group.member_ids, cx);
                }
            },
        );
        this
    }

    fn load_members(&mut self, member_ids: Vec<String>, cx: &mut Context<Self>) {
        if member_ids.is_empty() {
            self.note = Some("(không lấy được danh sách thành viên)");
            cx.notify();
            return;
        }
        let client = self.client.clone();
        ui::api(
            cx,
            move || client.group_members(&member_ids),
            |this, result, cx| {
                let Ok(o) = result else {
                    return;
                };
                this.members = extract_members(&o)
                    .iter()
                    .map(|m| {
                        let uid = pick(m, &["userId", "uid", "id"]);
                        let name = pick(m, &["displayName", "zaloName", "username"]);
                        Member {
                            display: if name.is_empty() { uid.clone() } else { name },
                            uid,
                            avatar: pick(m, &["avatar"]),
                        }
                    })
                    .collect();
                this.note = if this.members.is_empty() { Some("(trống)") } else { None };
                cx.notify();
            },
        );
    }

    fn activate(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(member) = self.members.get(ix) else {
            return;
        };
        if member.uid.is_empty() {
            return;
        }
        cx.emit(AppEvent::OpenProfile {
            uid: member.uid.clone(),
            name: member.display.clone(),
            avatar: member.avatar.clone(),
            source: FriendSource::Group(self.group_id.clone()),
        });
        cx.emit(AppEvent::CloseModal);
    }

    fn render_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(member) = self.members.get(ix) else {
            return div().into_any_element();
        };
        div()
            .id(("member", ix))
            .h(px(48.))
            .w_full()
            .py(px(1.))
            .child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(images::avatar(&member.avatar, &member.display, 34.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(15.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT))
                            .child(SharedString::from(member.display.clone())),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.activate(ix, cx)))
            .into_any_element()
    }
}

impl Render for GroupMembersDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui::dialog_card(360.)
            .track_focus(&self.focus_handle)
            .h(px(560.))
            .bg(rgb(theme::BG_SIDEBAR))
            .child(ui::dialog_header(self.title.clone(), cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .map(|card| match self.note {
                Some(note) => card.child(
                    div().flex_1().px(px(16.)).py(px(10.)).text_color(rgb(theme::TEXT_FAINT)).child(note),
                ),
                None => card.child(
                    div().flex_1().min_h_0().px(px(8.)).py(px(2.)).flex().flex_col().child(
                        uniform_list(
                            "group-members",
                            self.members.len(),
                            cx.processor(|this, range: Range<usize>, _window, cx| {
                                range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .flex_1(),
                    ),
                ),
            })
    }
}
