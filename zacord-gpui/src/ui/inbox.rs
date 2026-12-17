// SPDX-License-Identifier: GPL-3.0-or-later
//
// Hộp thư đến (kiểu Discord), mở từ nút cạnh ô tìm kiếm trên thanh tiêu đề. 5 tab:
//   - Chưa đọc: hội thoại có tin chưa đọc (bỏ hội thoại tắt thông báo) + các tin chưa đọc; ✓ đánh dấu
//     đã đọc từng hội thoại hoặc tất cả.
//   - Đề cập: tin trong nhóm nhắc tới mình (@tên / @All) — server `GET /mentions`; ✓ ẩn khỏi danh sách.
//   - Đánh dấu: tin đã "Đánh Dấu Tin Nhắn" (chuột phải vào tin) — lưu cục bộ (ui::bookmarks).
//   - Thông báo nhắc nhở: nhắc hẹn mọi hội thoại (ui::reminders::RemindersPane).
//   - Đã lên lịch: tin hẹn giờ (nút + ở ô nhập → "Lên Lịch Tin Nhắn") — server gửi khi đến hạn.
// Nút góc phải: lời mời kết bạn đã nhận (kèm số) → chấp nhận / từ chối.
//
// ScheduleDialog: chọn thời điểm gửi cho tin đang soạn.

use std::collections::HashSet;

use chrono::{Duration, Local, NaiveDate, NaiveTime, TimeZone, Timelike};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString, Window, div,
    prelude::*, px, rgb,
};
use serde_json::{Value, json};

use crate::bridge::{AccountKind, FriendSource, Message, ThreadType, ZcaClient, jarr, parse_content};
use crate::settings;
use crate::theme;
use crate::ui::inbox_notifier::{InboxNotifier, ToastTarget};
use crate::ui::reminders::RemindersPane;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AccountRef, AppEvent, bookmarks, emoji, icons, images};

/// Mention đã bấm ✓ (ẩn khỏi tab Đề cập) — lưu cục bộ (chung với InboxNotifier).
use crate::ui::inbox_notifier::KEY_MENTIONS_SEEN;
/// Số tin chưa đọc tối đa hiện cho mỗi hội thoại.
const UNREAD_PREVIEW: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Unread,
    Mentions,
    Bookmarks,
    Reminders,
    Scheduled,
}

const TABS: [(Tab, &str); 5] = [
    (Tab::Unread, "Chưa đọc"),
    (Tab::Mentions, "Đề cập"),
    (Tab::Bookmarks, "Đánh dấu"),
    (Tab::Reminders, "Nhắc nhở"),
    (Tab::Scheduled, "Đã lên lịch"),
];

struct UnreadConv {
    kind: AccountKind,
    conv_id: String,
    ty: ThreadType,
    title: String,
    avatar: String,
    unread: i64,
    msgs: Vec<Message>,
}

/// Một tin hiển thị trong thẻ (Đề cập / Đánh dấu).
#[derive(Clone)]
struct MsgCard {
    kind: AccountKind,
    key: String,
    conv_id: String,
    ty: ThreadType,
    msg_id: String,
    cli_msg_id: String,
    ts: i64,
    sender: String,
    sender_id: String,
    avatar: String,
    text: String,
}

impl MsgCard {
    fn from_mention(kind: AccountKind, v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let conv_id = s("convId");
        let cli = s("cliMsgId");
        MsgCard {
            kind,
            key: format!("{conv_id}:{cli}"),
            conv_id,
            ty: ThreadType::Group,
            msg_id: s("msgId"),
            cli_msg_id: cli,
            ts: v.get("ts").and_then(Value::as_i64).unwrap_or(0),
            sender: s("name"),
            sender_id: s("colorId"),
            avatar: s("avatar"),
            text: s("text"),
        }
    }

    fn from_bookmark(b: &bookmarks::Bookmark) -> Self {
        MsgCard {
            kind: if b.lotus { AccountKind::Lotus } else { AccountKind::Zalo },
            key: b.key(),
            conv_id: b.conv_id.clone(),
            ty: b.ty,
            msg_id: b.msg_id.clone(),
            cli_msg_id: b.cli_msg_id.clone(),
            ts: b.ts,
            sender: b.sender.clone(),
            sender_id: b.sender_id.clone(),
            avatar: b.avatar.clone(),
            text: b.text.clone(),
        }
    }

    fn jump_event(&self, title: &str) -> AppEvent {
        AppEvent::JumpToMessage(json!({
            // Kênh chat của tin → MainWindow chuyển sang đúng tài khoản trước khi mở.
            "account": if self.kind == AccountKind::Lotus { "lotus" } else { "zalo" },
            "convId": self.conv_id,
            "type": if self.ty == ThreadType::Group { "group" } else { "user" },
            "name": title,
            "msgId": self.msg_id,
            "cliMsgId": self.cli_msg_id,
            "ts": self.ts,
        }))
    }
}

struct Scheduled {
    kind: AccountKind,
    id: i64,
    conv_id: String,
    preview: String,
    send_at: i64,
    status: String,
    error: String,
}

struct FriendRequest {
    kind: AccountKind,
    user_id: String,
    name: String,
    avatar: String,
    message: String,
    time: i64,
}

pub struct InboxDialog {
    focus_handle: FocusHandle,
    /// Mọi kênh chat đang đăng nhập (tài khoản đang xem trước) — hộp thư gộp dữ liệu của tất cả.
    accounts: Vec<AccountRef>,
    /// Bộ đếm / thông báo của từng kênh (nạp lại số đếm sau khi đánh dấu đã đọc / đã xem).
    notifiers: Vec<Entity<InboxNotifier>>,
    tab: Tab,
    unread: Vec<UnreadConv>,
    unread_loading: bool,
    mentions: Vec<MsgCard>,
    mentions_status: Option<SharedString>,
    mentions_seen: HashSet<String>,
    reminders: Entity<RemindersPane>,
    scheduled: Vec<Scheduled>,
    scheduled_status: Option<SharedString>,
    friend_requests: Vec<FriendRequest>,
    /// Đang xem danh sách lời mời kết bạn (thay nội dung tab).
    show_requests: bool,
    requests_status: Option<SharedString>,
}

impl EventEmitter<AppEvent> for InboxDialog {}
impl Focusable for InboxDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn time_label(ts: i64) -> String {
    let Some(dt) = Local.timestamp_millis_opt(ts).single() else { return String::new() };
    let today = Local::now().date_naive();
    if dt.date_naive() == today {
        format!("Hôm nay lúc {}", dt.format("%H:%M"))
    } else if dt.date_naive() == today - Duration::days(1) {
        format!("Hôm qua lúc {}", dt.format("%H:%M"))
    } else if dt.date_naive() == today + Duration::days(1) {
        format!("Ngày mai lúc {}", dt.format("%H:%M"))
    } else {
        dt.format("%H:%M %d/%m/%y").to_string()
    }
}

impl InboxDialog {
    pub fn new(accounts: Vec<AccountRef>, notifiers: Vec<Entity<InboxNotifier>>, cx: &mut Context<Self>) -> Self {
        let clients: Vec<ZcaClient> = accounts.iter().map(|a| a.client.clone()).collect();
        let reminders = cx.new(|cx| RemindersPane::new(clients, cx));
        // Danh sách nhắc hẹn nạp xong → vẽ lại số trên tab.
        cx.observe(&reminders, |_, _, cx| cx.notify()).detach();
        // Chuyển tiếp sự kiện của khung nhắc hẹn (nhảy tới tin gốc → đóng hộp thư).
        cx.subscribe(&reminders, |_, _, event: &AppEvent, cx| cx.emit(event.clone())).detach();
        let mentions_seen = settings::get_string_list(KEY_MENTIONS_SEEN).into_iter().collect();
        let mut this = InboxDialog {
            focus_handle: cx.focus_handle(),
            accounts,
            notifiers,
            tab: Tab::Unread,
            unread: Vec::new(),
            unread_loading: false,
            mentions: Vec::new(),
            mentions_status: None,
            mentions_seen,
            reminders,
            scheduled: Vec::new(),
            scheduled_status: None,
            friend_requests: Vec::new(),
            show_requests: false,
            requests_status: None,
        };
        // Nạp sẵn mọi tab để hiện số đếm ngay trên thanh tab.
        this.load_unread(cx);
        this.load_mentions(cx);
        this.load_scheduled(cx);
        this.load_friend_requests(cx);
        this
    }

    /// Mở thẳng tab ứng với bong bóng thông báo vừa bấm.
    pub fn open_target(&mut self, target: ToastTarget, cx: &mut Context<Self>) {
        match target {
            ToastTarget::Unread => self.tab = Tab::Unread,
            ToastTarget::Mentions => self.tab = Tab::Mentions,
            ToastTarget::Requests => self.show_requests = true,
        }
        cx.notify();
    }

    fn tab_count(&self, tab: Tab, cx: &App) -> usize {
        match tab {
            Tab::Unread => self.unread.len(),
            // Số trên tab = số đề cập chưa bấm ✓ (khớp danh sách bên dưới).
            Tab::Mentions => self.mentions.len(),
            Tab::Bookmarks => self.bookmark_cards().len(),
            Tab::Reminders => self.reminders.read(cx).count(),
            Tab::Scheduled => self.scheduled.len(),
        }
    }

    /// Dev hook (ZACORD_OPEN_DIALOG=inbox:<tab>).
    pub fn debug_select(&mut self, name: &str, cx: &mut Context<Self>) {
        let tab = match name {
            "mentions" => Tab::Mentions,
            "bookmarks" => Tab::Bookmarks,
            "reminders" => Tab::Reminders,
            "scheduled" => Tab::Scheduled,
            "requests" => {
                self.show_requests = true;
                cx.notify();
                return;
            }
            _ => Tab::Unread,
        };
        self.select_tab(tab, cx);
    }

    fn select_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.show_requests = false;
        self.reload_tab(cx);
    }

    fn reload_tab(&mut self, cx: &mut Context<Self>) {
        match self.tab {
            Tab::Unread => self.load_unread(cx),
            Tab::Mentions => self.load_mentions(cx),
            Tab::Bookmarks => cx.notify(),
            Tab::Reminders => self.reminders.update(cx, |pane, cx| pane.reload(cx)),
            Tab::Scheduled => self.load_scheduled(cx),
        }
    }

    // ---- Chưa đọc ----------------------------------------------------------------------------

    fn load_unread(&mut self, cx: &mut Context<Self>) {
        // Hội thoại chưa đọc của mọi kênh, mới nhất trước.
        let mut convs: Vec<(AccountKind, (String, ThreadType, String, String, i64, i64))> = Vec::new();
        for a in &self.accounts {
            convs.extend(a.conv_list.read(cx).unread_convs().into_iter().map(|c| (a.kind, c)));
        }
        convs.sort_by_key(|(_, c)| std::cmp::Reverse(c.5));
        self.unread = convs
            .into_iter()
            .map(|(kind, (conv_id, ty, title, avatar, unread, _))| UnreadConv { kind, conv_id, ty, title, avatar, unread, msgs: Vec::new() })
            .collect();
        self.unread_loading = !self.unread.is_empty();
        let targets: Vec<(ZcaClient, String, usize)> = self
            .unread
            .iter()
            .filter_map(|u| Some((self.client_for(u.kind)?, u.conv_id.clone(), (u.unread as usize).clamp(1, UNREAD_PREVIEW))))
            .collect();
        ui::api(
            cx,
            move || {
                targets
                    .into_iter()
                    .map(|(client, id, n)| {
                        let mut msgs = client.messages(&id, n, 0).unwrap_or_default();
                        msgs.reverse(); // cũ → mới
                        (client.kind(), id, msgs)
                    })
                    .collect::<Vec<_>>()
            },
            |this, results, cx| {
                for (kind, id, msgs) in results {
                    if let Some(u) = this.unread.iter_mut().find(|u| u.kind == kind && u.conv_id == id) {
                        u.msgs = msgs;
                    }
                }
                this.unread_loading = false;
                cx.notify();
            },
        );
        cx.notify();
    }

    fn client_for(&self, kind: AccountKind) -> Option<ZcaClient> {
        self.accounts.iter().find(|a| a.kind == kind).map(|a| a.client.clone())
    }

    /// Có từ 2 kênh trở lên → hiện nhãn kênh ở đầu thẻ.
    fn multi(&self) -> bool {
        self.accounts.len() > 1
    }

    fn notify_counters(&self, cx: &mut Context<Self>) {
        for n in &self.notifiers {
            n.update(cx, |_, cx| cx.notify());
        }
    }

    fn mark_read(&mut self, kind: AccountKind, conv_id: &str, cx: &mut Context<Self>) {
        let id = conv_id.to_string();
        if let Some(a) = self.accounts.iter().find(|a| a.kind == kind) {
            a.conv_list.update(cx, |list, cx| list.mark_read_public(&id, cx));
        }
        self.unread.retain(|u| !(u.kind == kind && u.conv_id == conv_id));
        self.notify_counters(cx);
        cx.notify();
    }

    fn mark_all_read(&mut self, cx: &mut Context<Self>) {
        let items: Vec<(AccountKind, String)> = self.unread.iter().map(|u| (u.kind, u.conv_id.clone())).collect();
        for a in &self.accounts {
            a.conv_list.update(cx, |list, cx| {
                for (_, id) in items.iter().filter(|(k, _)| *k == a.kind) {
                    list.mark_read_public(id, cx);
                }
            });
        }
        self.unread.clear();
        self.notify_counters(cx);
        cx.notify();
    }

    /// Tin đã đánh dấu của mọi kênh đang đăng nhập (mới nhất trước).
    fn bookmark_cards(&self) -> Vec<MsgCard> {
        let mut cards: Vec<MsgCard> = self
            .accounts
            .iter()
            .flat_map(|a| bookmarks::list(a.kind == AccountKind::Lotus))
            .map(|b| MsgCard::from_bookmark(&b))
            .collect();
        cards.sort_by_key(|c| std::cmp::Reverse(c.ts));
        cards
    }

    // ---- Đề cập ------------------------------------------------------------------------------

    fn load_mentions(&mut self, cx: &mut Context<Self>) {
        self.mentions_status = Some("Đang tải…".into());
        let clients: Vec<ZcaClient> = self.accounts.iter().map(|a| a.client.clone()).collect();
        ui::api(
            cx,
            move || {
                let (mut cards, mut errors) = (Vec::new(), Vec::new());
                for c in &clients {
                    match c.mentions(60, 0) {
                        Ok(v) => cards.extend(jarr(&v, "messages").iter().map(|m| MsgCard::from_mention(c.kind(), m))),
                        Err(e) => errors.push(format!("{}: {}", c.kind().service_name(), e.message)),
                    }
                }
                cards.sort_by_key(|c| std::cmp::Reverse(c.ts));
                (cards, errors)
            },
            |this, (cards, errors), cx| {
                this.mentions = cards.into_iter().filter(|m| !this.mentions_seen.contains(&m.key)).collect();
                this.mentions_status = (!errors.is_empty()).then(|| format!("Lỗi tải: {}", errors.join("; ")).into());
                cx.notify();
            },
        );
        cx.notify();
    }

    fn dismiss_mention(&mut self, key: &str, cx: &mut Context<Self>) {
        self.dismiss_mentions(vec![key.to_string()], cx);
    }

    /// "Đánh dấu tất cả đề cập là đã xem".
    fn dismiss_all_mentions(&mut self, cx: &mut Context<Self>) {
        let keys: Vec<String> = self.mentions.iter().map(|m| m.key.clone()).collect();
        self.dismiss_mentions(keys, cx);
    }

    fn dismiss_mentions(&mut self, keys: Vec<String>, cx: &mut Context<Self>) {
        if keys.is_empty() {
            return;
        }
        self.mentions_seen.extend(keys.iter().cloned());
        self.mentions.retain(|m| !keys.contains(&m.key));
        // Giữ tối đa 1000 khoá gần nhất.
        let mut list: Vec<String> = settings::get_string_list(KEY_MENTIONS_SEEN);
        list.extend(keys);
        let skip = list.len().saturating_sub(1000);
        settings::set_string_list(KEY_MENTIONS_SEEN, list.into_iter().skip(skip));
        for n in &self.notifiers {
            n.update(cx, |n, cx| n.refresh_mentions(false, cx));
        }
        cx.notify();
    }

    // ---- Đã lên lịch -------------------------------------------------------------------------

    fn load_scheduled(&mut self, cx: &mut Context<Self>) {
        self.scheduled_status = Some("Đang tải…".into());
        let clients: Vec<ZcaClient> = self.accounts.iter().map(|a| a.client.clone()).collect();
        ui::api(
            cx,
            move || {
                // Kênh chưa hỗ trợ hẹn giờ (máy chủ trả rỗng) không tính là lỗi.
                let mut all = Vec::new();
                for c in &clients {
                    match c.scheduled_messages() {
                        Ok(v) => all.extend(jarr(&v, "scheduled").iter().cloned().map(|s| (c.kind(), s))),
                        Err(e) => return Err(e),
                    }
                }
                Ok(all)
            },
            |this, result, cx| {
                match result {
                    Ok(v) => {
                        this.scheduled = v
                            .iter()
                            .map(|(kind, s)| {
                                let st = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                                Scheduled {
                                    kind: *kind,
                                    id: s.get("id").and_then(Value::as_i64).unwrap_or(0),
                                    conv_id: st("convId"),
                                    preview: st("preview"),
                                    send_at: s.get("sendAt").and_then(Value::as_i64).unwrap_or(0),
                                    status: st("status"),
                                    error: st("error"),
                                }
                            })
                            .collect();
                        this.scheduled_status = None;
                    }
                    Err(e) => this.scheduled_status = Some(format!("Lỗi tải: {}", e.message).into()),
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn scheduled_action(&mut self, kind: AccountKind, id: i64, send_now: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client_for(kind) else { return };
        ui::api(
            cx,
            move || if send_now { client.reschedule(id, 0) } else { client.delete_scheduled(id) },
            |this, _, cx| {
                // "Gửi ngay": server gửi trong ≤10 giây → tải lại sau một chút.
                this.load_scheduled(cx);
                ui::after(cx, std::time::Duration::from_secs(12), |this, cx| {
                    if this.tab == Tab::Scheduled {
                        this.load_scheduled(cx);
                    }
                });
            },
        );
    }

    // ---- Lời mời kết bạn ---------------------------------------------------------------------

    fn load_friend_requests(&mut self, cx: &mut Context<Self>) {
        let clients: Vec<ZcaClient> = self.accounts.iter().map(|a| a.client.clone()).collect();
        ui::api(
            cx,
            move || {
                let mut all = Vec::new();
                for c in &clients {
                    match c.friend_requests() {
                        Ok(v) => all.extend(jarr(&v, "requests").iter().cloned().map(|r| (c.kind(), r))),
                        Err(e) => return Err(e),
                    }
                }
                Ok(all)
            },
            |this, result, cx| {
                match result {
                    Ok(v) => {
                        this.friend_requests = v
                            .iter()
                            .map(|(kind, r)| {
                                let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                                FriendRequest {
                                    kind: *kind,
                                    user_id: s("userId"),
                                    name: s("name"),
                                    avatar: s("avatar"),
                                    message: s("message"),
                                    time: r.get("time").and_then(Value::as_i64).unwrap_or(0),
                                }
                            })
                            .collect();
                        this.requests_status = None;
                    }
                    Err(e) => this.requests_status = Some(format!("Lỗi tải lời mời: {}", e.message).into()),
                }
                cx.notify();
            },
        );
    }

    fn answer_request(&mut self, kind: AccountKind, user_id: String, accept: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client_for(kind) else { return };
        let id = user_id.clone();
        let (name, avatar) = self
            .friend_requests
            .iter()
            .find(|r| r.user_id == user_id)
            .map(|r| (r.name.clone(), r.avatar.clone()))
            .unwrap_or_default();
        self.requests_status = Some(if accept { "Đang chấp nhận…" } else { "Đang từ chối…" }.into());
        cx.notify();
        ui::api(
            cx,
            move || client.answer_friend_request(&id, accept, &name, &avatar),
            move |this, result, cx| {
                match result {
                    Ok(_) => {
                        this.friend_requests.retain(|r| r.user_id != user_id);
                        this.requests_status =
                            Some(if accept { "Đã chấp nhận lời mời kết bạn." } else { "Đã từ chối lời mời." }.into());
                        if accept {
                            cx.emit(AppEvent::in_account(kind, AppEvent::FriendshipChanged { uid: user_id.clone(), is_friend: true }));
                        }
                    }
                    Err(e) => this.requests_status = Some(format!("Lỗi: {}", e.message).into()),
                }
                cx.notify();
            },
        );
    }

    // ---- render ------------------------------------------------------------------------------

    fn conv_title(&self, kind: AccountKind, conv_id: &str, cx: &App) -> (String, String, Option<ThreadType>) {
        let info = self.accounts.iter().find(|a| a.kind == kind).and_then(|a| a.conv_list.read(cx).conv_info(conv_id));
        match info {
            Some((title, avatar, ty)) => (title, avatar, Some(ty)),
            None => (conv_id.to_string(), String::new(), None),
        }
    }

    fn small_button(id: impl Into<gpui::ElementId>, icon: &'static str, tip: &'static str) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .size(px(30.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .bg(rgb(theme::BG_RAIL))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
            .child(icons::icon(icon, 16.0, theme::TEXT))
            .tooltip(ui::tip(tip))
    }

    fn empty_state(title: &str, body: &str) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .px(px(40.))
            .py(px(48.))
            .child(div().text_size(px(40.)).child(emoji::emoji("📭", 56.0)))
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(SharedString::from(title.to_string())),
            )
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .text_center()
                    .child(SharedString::from(body.to_string())),
            )
            .into_any_element()
    }

    /// Đầu thẻ hội thoại: [avatar] [#/@ tên] [badge] … [nút].
    fn card_head(
        &self,
        kind: AccountKind,
        conv_id: &str,
        ty: ThreadType,
        title: &str,
        avatar: &str,
        badge: Option<i64>,
        buttons: Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sigil = if ty == ThreadType::Group { "#" } else { "@" };
        let (gid, name) = (conv_id.to_string(), title.to_string());
        div()
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(12.))
            .py(px(10.))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .child(images::avatar(avatar, title, 26.0, cx))
            .child(
                div()
                    .id(SharedString::from(format!("inbox-conv-{kind:?}-{conv_id}")))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .child(div().text_color(rgb(theme::TEXT_DIM)).font_weight(FontWeight::BOLD).child(sigil))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .hover(|s| s.underline())
                            .child(SharedString::from(title.to_string())),
                    )
                    .children(self.multi().then(|| ui::account_tag(kind)))
                    .when_some(badge, |d, n| {
                        d.child(
                            div()
                                .flex_none()
                                .px(px(6.))
                                .rounded_full()
                                .bg(rgb(theme::RED))
                                .text_size(px(11.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::WHITE))
                                .child(SharedString::from(n.to_string())),
                        )
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(AppEvent::in_account(
                            kind,
                            if ty == ThreadType::Group {
                                AppEvent::OpenGroup { gid: gid.clone(), name: name.clone() }
                            } else {
                                AppEvent::OpenDm { uid: gid.clone(), name: name.clone() }
                            },
                        ));
                        cx.emit(AppEvent::CloseModal);
                    })),
            )
            .child(div().flex().flex_none().gap(px(6.)).children(buttons))
            .into_any_element()
    }

    /// Một tin trong thẻ: avatar + tên (màu theo hội thoại) + giờ + nội dung. Bấm → nhảy tới tin.
    fn message_line(
        &self,
        id: SharedString,
        conv_id: &str,
        sender: &str,
        sender_id: &str,
        avatar: &str,
        ts: i64,
        text: &str,
        jump: AppEvent,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sender = if sender.is_empty() { "Người dùng Zalo" } else { sender };
        div()
            .id(id)
            .flex()
            .items_start()
            .gap(px(10.))
            .px(px(12.))
            .py(px(8.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::BG_HOVER)))
            .child(div().flex_none().pt(px(2.)).child(images::avatar(avatar, sender, 32.0, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme::name_color_in(conv_id, sender_id))
                                    .child(SharedString::from(sender.to_string())),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_DIM))
                                    .child(SharedString::from(time_label(ts))),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(14.))
                            .line_height(px(20.))
                            .text_color(rgb(theme::TEXT))
                            .child(emoji::rich_text(ui::ellipsize(text, 400), 14.0)),
                    ),
            )
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(jump.clone());
                cx.emit(AppEvent::CloseModal);
            }))
            .into_any_element()
    }

    fn card(content: Vec<AnyElement>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .flex_none()
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::BG_SIDEBAR))
            .overflow_hidden()
            .children(content)
            .into_any_element()
    }

    fn render_unread(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.unread.is_empty() {
            return vec![Self::empty_state(
                "Bạn đã xem hết rồi!",
                "Tin nhắn chưa đọc từ các hội thoại không bị tắt thông báo sẽ hiển thị tại đây.",
            )];
        }
        let mut out = Vec::new();
        let items: Vec<(AccountKind, String, ThreadType, String, String, i64, Vec<Message>)> = self
            .unread
            .iter()
            .map(|u| (u.kind, u.conv_id.clone(), u.ty, u.title.clone(), u.avatar.clone(), u.unread, u.msgs.clone()))
            .collect();
        for (ix, (kind, conv_id, ty, title, avatar, unread, msgs)) in items.into_iter().enumerate() {
            let id = conv_id.clone();
            let check = Self::small_button(("inbox-read", ix), "check", "Đánh dấu đã đọc")
                .on_click(cx.listener(move |this, _, _, cx| this.mark_read(kind, &id, cx)))
                .into_any_element();
            let mut content = vec![self.card_head(kind, &conv_id, ty, &title, &avatar, Some(unread), vec![check], cx)];
            if msgs.is_empty() && self.unread_loading {
                content.push(
                    div().px(px(12.)).py(px(8.)).text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child("Đang tải…").into_any_element(),
                );
            }
            if unread as usize > msgs.len() && !msgs.is_empty() {
                content.push(
                    div()
                        .px(px(12.))
                        .pt(px(6.))
                        .text_size(px(12.))
                        .text_color(rgb(theme::TEXT_DIM))
                        .child(SharedString::from(format!("… và {} tin cũ hơn", unread as usize - msgs.len())))
                        .into_any_element(),
                );
            }
            for (mi, m) in msgs.iter().enumerate() {
                let card = MsgCard {
                    kind,
                    key: String::new(),
                    conv_id: conv_id.clone(),
                    ty,
                    msg_id: m.msg_id.clone(),
                    cli_msg_id: m.cli_msg_id.clone(),
                    ts: m.ts,
                    sender: m.sender_name.clone(),
                    sender_id: m.color_id.clone(),
                    avatar: m.sender_avatar.clone(),
                    text: parse_content(m).summary(),
                };
                let jump = card.jump_event(&title);
                out_line(&mut content, self.message_line(
                    SharedString::from(format!("inbox-unread-{ix}-{mi}")),
                    &conv_id,
                    &card.sender,
                    &card.sender_id,
                    &card.avatar,
                    card.ts,
                    &card.text,
                    jump,
                    cx,
                ));
            }
            out.push(Self::card(content));
        }
        out
    }

    fn render_msg_cards(&mut self, cards: Vec<MsgCard>, bookmark_mode: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::new();
        for (ix, card) in cards.into_iter().enumerate() {
            let (title, avatar, ty) = self.conv_title(card.kind, &card.conv_id, cx);
            let ty = ty.unwrap_or(card.ty);
            let jump = card.jump_event(&title);
            let key = card.key.clone();
            let goto = Self::small_button(("inbox-goto", ix), "forward", "Đi tới tin nhắn")
                .on_click(cx.listener({
                    let jump = jump.clone();
                    move |_, _, _, cx| {
                        cx.emit(jump.clone());
                        cx.emit(AppEvent::CloseModal);
                    }
                }))
                .into_any_element();
            let second = if bookmark_mode {
                Self::small_button(("inbox-unmark", ix), "close", "Bỏ đánh dấu")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        bookmarks::remove(&key);
                        cx.notify();
                    }))
                    .into_any_element()
            } else {
                Self::small_button(("inbox-seen", ix), "check", "Đã xem — ẩn khỏi danh sách")
                    .on_click(cx.listener(move |this, _, _, cx| this.dismiss_mention(&key, cx)))
                    .into_any_element()
            };
            let head = self.card_head(card.kind, &card.conv_id, ty, &title, &avatar, None, vec![goto, second], cx);
            let line = self.message_line(
                SharedString::from(format!("inbox-card-{ix}")),
                &card.conv_id,
                &card.sender,
                &card.sender_id,
                &card.avatar,
                card.ts,
                &card.text,
                jump,
                cx,
            );
            out.push(Self::card(vec![head, line]));
        }
        out
    }

    fn render_scheduled(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.scheduled.is_empty() {
            return vec![Self::empty_state(
                "Gửi nó vào đúng thời điểm hoàn hảo",
                "Soạn tin nhắn rồi nhấp vào nút + ở ô nhập và chọn Lên Lịch Tin Nhắn để chọn thời điểm gửi. \
                 Zacord sẽ lo phần còn lại (server cần đang chạy lúc đến giờ).",
            )];
        }
        let rows: Vec<(AccountKind, i64, String, String, i64, String, String)> = self
            .scheduled
            .iter()
            .map(|s| (s.kind, s.id, s.conv_id.clone(), s.preview.clone(), s.send_at, s.status.clone(), s.error.clone()))
            .collect();
        let mut out = Vec::new();
        for (ix, (kind, id, conv_id, preview, send_at, status, error)) in rows.into_iter().enumerate() {
            let (title, avatar, ty) = self.conv_title(kind, &conv_id, cx);
            let failed = status == "failed";
            let sending = status == "sending";
            let mut buttons = Vec::new();
            if !sending {
                buttons.push(
                    Self::small_button(("sched-now", ix), if failed { "refresh" } else { "forward" }, if failed {
                        "Thử gửi lại ngay"
                    } else {
                        "Gửi ngay"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.scheduled_action(kind, id, true, cx)))
                    .into_any_element(),
                );
                buttons.push(
                    Self::small_button(("sched-del", ix), "close", "Huỷ tin hẹn giờ")
                        .on_click(cx.listener(move |this, _, _, cx| this.scheduled_action(kind, id, false, cx)))
                        .into_any_element(),
                );
            }
            let head = self.card_head(kind, &conv_id, ty.unwrap_or(ThreadType::User), &title, &avatar, None, buttons, cx);
            let (status_text, status_color) = if failed {
                (format!("Gửi lỗi: {error}"), theme::RED)
            } else if sending {
                ("Đang gửi…".to_string(), theme::TEXT_MUTED)
            } else {
                (format!("Sẽ gửi {}", time_label(send_at).to_lowercase()), theme::YELLOW)
            };
            let body = div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .px(px(12.))
                .py(px(10.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(12.))
                        .text_color(rgb(status_color))
                        .child(icons::icon("clock", 13.0, status_color))
                        .child(SharedString::from(status_text)),
                )
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(rgb(theme::TEXT))
                        .child(emoji::rich_text(ui::ellipsize(&preview, 400), 14.0)),
                )
                .into_any_element();
            out.push(Self::card(vec![head, body]));
        }
        out
    }

    fn render_requests(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::new();
        out.push(
            div()
                .id("inbox-req-back")
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(13.))
                .text_color(rgb(theme::LINK))
                .cursor_pointer()
                .child("‹ Quay lại hộp thư")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_requests = false;
                    cx.notify();
                }))
                .into_any_element(),
        );
        if let Some(status) = self.requests_status.clone() {
            out.push(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(status).into_any_element());
        }
        if self.friend_requests.is_empty() {
            out.push(Self::empty_state("Không có lời mời kết bạn nào", "Lời mời kết bạn bạn nhận được sẽ hiển thị tại đây."));
            return out;
        }
        let rows: Vec<(AccountKind, String, String, String, String, i64)> = self
            .friend_requests
            .iter()
            .map(|r| (r.kind, r.user_id.clone(), r.name.clone(), r.avatar.clone(), r.message.clone(), r.time))
            .collect();
        let multi = self.multi();
        for (ix, (kind, uid, name, avatar, message, time)) in rows.into_iter().enumerate() {
            let (accept_id, reject_id, profile_id) = (uid.clone(), uid.clone(), uid.clone());
            let (pname, pavatar) = (name.clone(), avatar.clone());
            out.push(Self::card(vec![div()
                .flex()
                .items_center()
                .gap(px(12.))
                .px(px(12.))
                .py(px(10.))
                .child(
                    div()
                        .id(("req-avatar", ix))
                        .cursor_pointer()
                        .child(images::avatar(&avatar, &name, 40.0, cx))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(AppEvent::in_account(kind, AppEvent::OpenProfile { uid: profile_id.clone(), name: pname.clone(), avatar: pavatar.clone(), source: FriendSource::Chat }))
                        })),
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
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme::TEXT_BRIGHT))
                                        .child(SharedString::from(name.clone())),
                                )
                                .children(multi.then(|| ui::account_tag(kind))),
                        )
                        .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(time_label(time))))
                        .when(!message.is_empty(), |d| {
                            d.child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(message.clone())))
                        }),
                )
                .child(
                    ui::primary_button(("req-accept", ix), "Chấp nhận")
                        .on_click(cx.listener(move |this, _, _, cx| this.answer_request(kind, accept_id.clone(), true, cx))),
                )
                .child(
                    ui::secondary_button(("req-reject", ix), "Từ chối")
                        .on_click(cx.listener(move |this, _, _, cx| this.answer_request(kind, reject_id.clone(), false, cx))),
                )
                .into_any_element()]));
        }
        out
    }
}

/// Thêm một dòng tin vào nội dung thẻ.
fn out_line(content: &mut Vec<AnyElement>, line: AnyElement) {
    content.push(line);
}

impl Render for InboxDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let req_count = self.friend_requests.len();
        let mut head_buttons = div().flex().flex_none().items_center().gap(px(6.));
        if self.tab == Tab::Unread && !self.show_requests && !self.unread.is_empty() {
            head_buttons = head_buttons.child(
                Self::small_button("inbox-read-all", "check-all", "Đánh dấu tất cả là đã đọc")
                    .on_click(cx.listener(|this, _, _, cx| this.mark_all_read(cx))),
            );
        }
        if self.tab == Tab::Mentions && !self.show_requests && !self.mentions.is_empty() {
            head_buttons = head_buttons.child(
                Self::small_button("inbox-seen-all", "check-all", "Đánh dấu tất cả đề cập là đã xem")
                    .on_click(cx.listener(|this, _, _, cx| this.dismiss_all_mentions(cx))),
            );
        }
        head_buttons = head_buttons
            .child(
                div()
                    .id("inbox-requests")
                    .h(px(30.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .rounded(px(6.))
                    .bg(rgb(if self.show_requests { theme::BG_SELECTED } else { theme::BG_RAIL }))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
                    .child(icons::icon("person-wave", 16.0, theme::TEXT))
                    .when(req_count > 0, |d| {
                        d.child(
                            div()
                                .px(px(6.))
                                .rounded_full()
                                .bg(rgb(theme::BG_SELECTED))
                                .text_size(px(11.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::TEXT_BRIGHT))
                                .child(SharedString::from(req_count.to_string())),
                        )
                    })
                    .tooltip(ui::tip("Xem lời mời kết bạn"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_requests = !this.show_requests;
                        if this.show_requests {
                            this.load_friend_requests(cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Self::small_button("inbox-reload", "refresh", "Tải lại").on_click(cx.listener(|this, _, _, cx| {
                    if this.show_requests {
                        this.load_friend_requests(cx);
                    } else {
                        this.reload_tab(cx);
                    }
                })),
            )
            .child(
                Self::small_button("inbox-close", "close", "Đóng")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
            );

        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(16.))
            .pt(px(14.))
            .pb(px(10.))
            .child(icons::icon("inbox", 22.0, theme::TEXT_BRIGHT))
            .child(
                div()
                    .flex_1()
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Hộp thư đến"),
            )
            .child(head_buttons);

        let counts: Vec<usize> = TABS.iter().map(|&(tab, _)| self.tab_count(tab, cx)).collect();
        let tabs = div().flex().flex_none().border_b_1().border_color(rgb(theme::BORDER)).children(TABS.iter().enumerate().map(
            |(ix, &(tab, label))| {
                let active = self.tab == tab && !self.show_requests;
                let count = counts[ix];
                // Chưa đọc / Đề cập = cần xem → nền đỏ; các tab còn lại → nền xám.
                let urgent = matches!(tab, Tab::Unread | Tab::Mentions);
                div()
                    .id(("inbox-tab", ix))
                    .flex_1()
                    .flex()
                    .justify_center()
                    .pt(px(8.))
                    .pb(px(10.))
                    .border_b_2()
                    .border_color(if active { rgb(theme::BLURPLE) } else { gpui::transparent_black().into() })
                    .text_size(px(13.))
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .text_color(rgb(if active { theme::TEXT_BRIGHT } else { theme::TEXT_MUTED }))
                    .cursor_pointer()
                    .hover(|s| s.text_color(rgb(theme::TEXT)))
                    .items_center()
                    .gap(px(6.))
                    .child(label)
                    .when(count > 0, |d| {
                        d.child(
                            div()
                                .min_w(px(18.))
                                .h(px(16.))
                                .px(px(5.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(rgb(if urgent { theme::RED } else { theme::BG_SELECTED }))
                                .text_size(px(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::WHITE))
                                .child(SharedString::from(if count > 99 { "99+".to_string() } else { count.to_string() })),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select_tab(tab, cx)))
            },
        ));

        let body: AnyElement = if self.show_requests {
            let items = self.render_requests(cx);
            scroll_list("inbox-body-req", items)
        } else {
            match self.tab {
                Tab::Unread => {
                    let items = self.render_unread(cx);
                    scroll_list("inbox-body-unread", items)
                }
                Tab::Mentions => {
                    let mut items = Vec::new();
                    if let Some(status) = self.mentions_status.clone() {
                        items.push(div().text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child(status).into_any_element());
                    } else if self.mentions.is_empty() {
                        items.push(Self::empty_state(
                            "Không có đề cập mới",
                            "Tin nhắn trong nhóm nhắc tới bạn (@tên của bạn hoặc @All) sẽ hiển thị tại đây.",
                        ));
                    }
                    let cards = self.mentions.clone();
                    items.extend(self.render_msg_cards(cards, false, cx));
                    scroll_list("inbox-body-mentions", items)
                }
                Tab::Bookmarks => {
                    let cards: Vec<MsgCard> = self.bookmark_cards();
                    let mut items = Vec::new();
                    if cards.is_empty() {
                        items.push(Self::empty_state(
                            "Thu thập những tin nhắn ưa thích của bạn",
                            "Chuột phải vào tin nhắn bất kỳ rồi chọn Đánh Dấu Tin Nhắn. Tìm nó ở đây, chỉ mình bạn xem được.",
                        ));
                    }
                    items.extend(self.render_msg_cards(cards, true, cx));
                    scroll_list("inbox-body-bookmarks", items)
                }
                Tab::Reminders => div().flex_1().min_h_0().p(px(8.)).child(self.reminders.clone()).into_any_element(),
                Tab::Scheduled => {
                    let mut items = Vec::new();
                    if let Some(status) = self.scheduled_status.clone() {
                        items.push(div().text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child(status).into_any_element());
                    } else {
                        items.extend(self.render_scheduled(cx));
                    }
                    scroll_list("inbox-body-scheduled", items)
                }
            }
        };

        ui::dialog_card(620.)
            .h(px(680.))
            .track_focus(&self.focus_handle)
            .child(head)
            .child(tabs)
            .child(body)
    }
}

fn scroll_list(id: &'static str, items: Vec<AnyElement>) -> AnyElement {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(12.))
        .p(px(14.))
        .children(items)
        .into_any_element()
}

// ---------------------------------------------------------------------------- Lên lịch tin nhắn

/// Kết quả của ScheduleDialog: nội dung + thời điểm gửi (ms).
#[derive(Clone, Debug)]
pub struct ScheduleResult {
    pub text: String,
    pub send_at: i64,
}

pub struct ScheduleDialog {
    focus_handle: FocusHandle,
    text: Entity<TextInput>,
    date: Entity<TextInput>,
    time: Entity<TextInput>,
    attachments: usize,
    error: Option<SharedString>,
}
impl EventEmitter<AppEvent> for ScheduleDialog {}
impl EventEmitter<ScheduleResult> for ScheduleDialog {}
impl Focusable for ScheduleDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.time.read(cx).focus_handle(cx)
    }
}

impl ScheduleDialog {
    pub fn new(text: String, attachments: usize, cx: &mut Context<Self>) -> Self {
        // Mặc định: tròn lên mốc 30 phút kế tiếp, cách ít nhất 15 phút.
        let now = Local::now() + Duration::minutes(15);
        let add = (30 - now.minute() % 30) % 30;
        let start = (now + Duration::minutes(add as i64)).with_second(0).unwrap_or(now);
        let text = cx.new(|cx| TextInput::new("Nội dung tin nhắn", cx).with_text(text));
        let date = cx.new(|cx| TextInput::new("dd/MM/yyyy", cx).with_text(start.format("%d/%m/%Y").to_string()));
        let time = cx.new(|cx| TextInput::new("HH:mm", cx).with_text(start.format("%H:%M").to_string()));
        for input in [&text, &date, &time] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.save(cx),
                InputEvent::Changed => {
                    if this.error.take().is_some() {
                        cx.notify();
                    }
                }
                _ => {}
            })
            .detach();
        }
        ScheduleDialog { focus_handle: cx.focus_handle(), text, date, time, attachments, error: None }
    }

    fn set_time(&mut self, at: chrono::DateTime<Local>, cx: &mut Context<Self>) {
        let (d, t) = (at.format("%d/%m/%Y").to_string(), at.format("%H:%M").to_string());
        self.date.update(cx, |i, cx| i.set_text(d, cx));
        self.time.update(cx, |i, cx| i.set_text(t, cx));
        self.error = None;
        cx.notify();
    }

    fn send_at(&self, cx: &App) -> Result<i64, &'static str> {
        let date = NaiveDate::parse_from_str(self.date.read(cx).text().trim(), "%d/%m/%Y")
            .map_err(|_| "Ngày không hợp lệ — nhập theo dạng dd/MM/yyyy.")?;
        let time = NaiveTime::parse_from_str(self.time.read(cx).text().trim(), "%H:%M")
            .map_err(|_| "Giờ không hợp lệ — nhập theo dạng HH:mm.")?;
        let ms = Local
            .from_local_datetime(&date.and_time(time))
            .earliest()
            .map(|dt| dt.timestamp_millis())
            .ok_or("Thời điểm không hợp lệ.")?;
        if ms <= Local::now().timestamp_millis() + 30_000 {
            return Err("Thời điểm gửi phải ở tương lai.");
        }
        Ok(ms)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let text = self.text.read(cx).text().trim().to_string();
        if text.is_empty() && self.attachments == 0 {
            self.error = Some("Nhập nội dung tin nhắn.".into());
            cx.notify();
            return;
        }
        match self.send_at(cx) {
            Ok(send_at) => {
                cx.emit(ScheduleResult { text, send_at });
                cx.emit(AppEvent::CloseModal);
            }
            Err(e) => {
                self.error = Some(e.into());
                cx.notify();
            }
        }
    }
}

impl Render for ScheduleDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Local::now();
        let at = |d: i64, h: u32, m: u32| {
            (now.date_naive() + Duration::days(d))
                .and_hms_opt(h, m, 0)
                .and_then(|n| Local.from_local_datetime(&n).earliest())
                .unwrap_or(now)
        };
        let mut quick: Vec<(&str, chrono::DateTime<Local>)> =
            vec![("Sau 30 phút", now + Duration::minutes(30)), ("Sau 1 giờ", now + Duration::hours(1))];
        if now.hour() < 20 {
            quick.push(("Tối nay 20:00", at(0, 20, 0)));
        }
        quick.push(("Sáng mai 8:00", at(1, 8, 0)));
        quick.push(("Trưa mai 12:00", at(1, 12, 0)));
        let chips = div().flex().flex_wrap().gap(px(6.)).children(quick.into_iter().enumerate().map(|(ix, (label, when))| {
            div()
                .id(("sched-quick", ix))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(4.))
                .text_size(px(13.))
                .bg(rgb(theme::BG_RAIL))
                .text_color(rgb(theme::TEXT))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_time(when, cx)))
        }));
        let row = |label: &'static str, field: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(div().flex_none().w(px(80.)).text_color(rgb(theme::TEXT)).child(label))
                .child(div().flex_1().min_w_0().child(field))
        };
        ui::dialog_card(460.)
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header("Lên lịch tin nhắn", cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .pt(px(18.))
                    .pb(px(16.))
                    .px(px(20.))
                    .child(row("Nội dung:", ui::input_box(&self.text).into_any_element()))
                    .when(self.attachments > 0, |d| {
                        d.child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(SharedString::from(format!(
                                    "Kèm {} file đính kèm (giữ nguyên file trên máy tới lúc gửi).",
                                    self.attachments
                                ))),
                        )
                    })
                    .child(row(
                        "Gửi lúc:",
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(ui::input_box(&self.date).flex_1().min_w_0())
                            .child(ui::input_box(&self.time).flex_none().w(px(92.)))
                            .into_any_element(),
                    ))
                    .child(row("Nhanh:", chips.into_any_element()))
                    .when_some(self.error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(
                                ui::secondary_button("sched-cancel", "Huỷ")
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                            )
                            .child(
                                ui::primary_button("sched-ok", "Lên lịch").on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                            ),
                    ),
            )
    }
}
