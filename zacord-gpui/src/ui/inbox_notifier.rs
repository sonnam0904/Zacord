// SPDX-License-Identifier: GPL-3.0-or-later
//
// Bộ đếm + thông báo nhỏ của Hộp thư đến (nút cạnh ô tìm kiếm trên thanh tiêu đề):
//   - Số trên icon = hội thoại có tin chưa đọc (không tắt thông báo) + đề cập chưa xem + lời mời kết bạn.
//   - Số từng tab (Hộp thư đến): `counts()`.
//   - Có thông báo mới → `toast` (bong bóng nhỏ gắn dưới icon, tự ẩn sau vài giây): tin nhắn mới, ai đó
//     nhắc đến bạn, lời mời kết bạn mới.
// Nguồn: danh sách hội thoại (chưa đọc, sống), server /mentions, /friend-requests, /reminders/inbox,
// /scheduled — nạp lại định kỳ + khi có tin mới trong nhóm (đề cập).

use std::collections::HashSet;
use std::time::Duration;

use chrono::Local;
use gpui::{Context, Entity, EventEmitter, SharedString};
use serde_json::Value;

use crate::bridge::{Message, ThreadType, ZcaClient, jarr, parse_content};
use crate::settings;
use crate::ui::conversation_list::ConversationList;
use crate::ui::{self, bookmarks};

/// Khoá cấu hình chung với ui::inbox (đề cập đã bấm ✓).
pub const KEY_MENTIONS_SEEN: &str = "inboxMentionsSeen";
/// Bong bóng tự ẩn sau ngần này.
const TOAST_MS: u64 = 6000;
/// Nạp lại lời mời kết bạn / nhắc hẹn / tin hẹn giờ định kỳ.
const POLL_SECS: u64 = 180;

/// Tab nên mở khi bấm vào bong bóng.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastTarget {
    Unread,
    Mentions,
    Requests,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub icon: &'static str,
    pub title: SharedString,
    pub body: SharedString,
    pub target: ToastTarget,
    generation: u64,
}

/// Số đếm từng tab.
#[derive(Clone, Copy, Default, Debug)]
pub struct InboxCounts {
    pub unread: usize,
    pub mentions: usize,
    pub bookmarks: usize,
    pub reminders: usize,
    pub scheduled: usize,
    pub requests: usize,
}

impl InboxCounts {
    /// Số trên icon hộp thư: những thứ CẦN xem — hội thoại chưa đọc + đề cập chưa đọc + lời mời kết bạn
    /// (= tổng số trên ba tab Chưa đọc / Đề cập / Lời mời, để icon khớp với những gì thấy khi mở hộp thư).
    pub fn badge(&self) -> usize {
        self.unread + self.mentions + self.requests
    }
}

pub struct InboxNotifier {
    client: ZcaClient,
    conv_list: Entity<ConversationList>,
    my_ids: HashSet<String>,
    mention_keys: HashSet<String>,
    /// Đề cập chưa bấm ✓: (convId, ts) — để đếm số CHƯA ĐỌC theo mốc đọc của hội thoại.
    mention_items: Vec<(String, i64)>,
    mentions_loaded: bool,
    request_ids: HashSet<String>,
    requests_loaded: bool,
    reminders: usize,
    scheduled: usize,
    pub toast: Option<Toast>,
    toast_gen: u64,
    mention_check_pending: bool,
}

pub enum NotifierEvent {}
impl EventEmitter<NotifierEvent> for InboxNotifier {}

impl InboxNotifier {
    pub fn new(client: ZcaClient, conv_list: Entity<ConversationList>, cx: &mut Context<Self>) -> Self {
        // Danh sách hội thoại đổi (badge chưa đọc) → vẽ lại số trên icon.
        cx.observe(&conv_list, |_, _, cx| cx.notify()).detach();
        let mut this = InboxNotifier {
            client,
            conv_list,
            my_ids: HashSet::new(),
            mention_keys: HashSet::new(),
            mention_items: Vec::new(),
            mentions_loaded: false,
            request_ids: HashSet::new(),
            requests_loaded: false,
            reminders: 0,
            scheduled: 0,
            toast: None,
            toast_gen: 0,
            mention_check_pending: false,
        };
        // Nạp lần đầu do MainWindow gọi `refresh_all` sau khi đăng nhập + nạp xong hội thoại.
        this.schedule_poll(cx);
        this
    }

    fn schedule_poll(&mut self, cx: &mut Context<Self>) {
        ui::after(cx, Duration::from_secs(POLL_SECS), |this, cx| {
            this.refresh_requests(cx);
            this.refresh_reminders(cx);
            this.refresh_scheduled(cx);
            this.schedule_poll(cx);
        });
    }

    fn load_me(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.me(), |this, result, _| {
            if let Ok(v) = result {
                this.my_ids = jarr(&v, "ids").iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
            }
        });
    }

    /// Nạp lại mọi nguồn (khi mở/đóng hộp thư đến, sau khi kết nối lại).
    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        if self.my_ids.is_empty() {
            self.load_me(cx);
        }
        self.refresh_mentions(false, cx);
        self.refresh_requests(cx);
        self.refresh_reminders(cx);
        self.refresh_scheduled(cx);
    }

    pub fn counts(&self, cx: &gpui::App) -> InboxCounts {
        let list = self.conv_list.read(cx);
        InboxCounts {
            unread: list.unread_convs().len(),
            // Đề cập chưa bấm ✓ — ĐÚNG con số trên tab "Đề cập" của hộp thư. (Trước đây chỉ đếm đề cập
            // gửi sau mốc đã đọc của hội thoại → đã mở hội thoại là icon về 0 dù tab vẫn còn 2.)
            mentions: self.mention_items.len(),
            bookmarks: bookmarks::list(self.client.kind()).len(),
            reminders: self.reminders,
            scheduled: self.scheduled,
            requests: self.request_ids.len(),
        }
    }

    fn show_toast(&mut self, icon: &'static str, title: String, body: String, target: ToastTarget, cx: &mut Context<Self>) {
        self.toast_gen += 1;
        let generation = self.toast_gen;
        // Âm báo + (khi Zacord không phải cửa sổ đang dùng) thông báo của hệ thống.
        let tag = match target {
            ToastTarget::Unread => "unread",
            ToastTarget::Mentions => "mentions",
            ToastTarget::Requests => "requests",
        };
        // Kênh khác Zalo: tiền tố tag ("lotus:" / "telegram:") → bấm thông báo thì MainWindow chuyển sang đúng
        // tài khoản.
        let kind = self.client.kind();
        if kind.is_mtproto() {
            crate::desktop_notify::notify(&format!("{} · {title}", kind.service_name()), &body, &format!("{}:{tag}", kind.slug()));
        } else {
            crate::desktop_notify::notify(&title, &body, tag);
        }
        self.toast = Some(Toast { icon, title: title.into(), body: body.into(), target, generation });
        cx.notify();
        ui::after(cx, Duration::from_millis(TOAST_MS), move |this, cx| {
            if this.toast.as_ref().is_some_and(|t| t.generation == generation) {
                this.toast = None;
                cx.notify();
            }
        });
    }

    /// Dev hook (ZACORD_OPEN_DIALOG=toast).
    pub fn demo_toast(&mut self, cx: &mut Context<Self>) {
        self.show_toast("📣", "Nhắc đến bạn · #LỚP 6A2".into(), "Ngô Thị Thanh Tâm: @All GVCN thông báo: các con sẽ tan học lúc 16h15…".into(), ToastTarget::Mentions, cx);
    }

    pub fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        if self.toast.take().is_some() {
            cx.notify();
        }
    }

    /// Tin realtime mới. `is_open` = hội thoại đang mở (đã thấy rồi → không báo).
    pub fn on_message(&mut self, m: &Message, is_open: bool, cx: &mut Context<Self>) {
        if self.my_ids.contains(&m.from_id) || m.r#type == "group.event" || m.r#type == "chat.undo" || (m.lotus && m.r#type == "service") {
            return;
        }
        let group = m.thread_type == ThreadType::Group;
        // Nhóm: có thể là đề cập → hỏi server (gộp các tin dồn dập trong 1,5 giây).
        if group && !self.mention_check_pending {
            self.mention_check_pending = true;
            ui::after(cx, Duration::from_millis(1500), |this, cx| {
                this.mention_check_pending = false;
                this.refresh_mentions(true, cx);
            });
        }
        let list = self.conv_list.read(cx);
        // Hội thoại đang mở nhưng người dùng đang ở app khác → vẫn báo (như Telegram).
        if (is_open && crate::desktop_notify::app_active()) || list.is_muted(&m.conv_id) {
            return;
        }
        let title = list.conv_info(&m.conv_id).map(|(t, _, _)| t).unwrap_or_default();
        let sender = if m.sender_name.is_empty() { "Người dùng Zalo".to_string() } else { m.sender_name.clone() };
        let preview = ui::ellipsize(&parse_content(m).summary().replace('\n', " "), 80);
        let (head, body) = if group {
            (format!("#{}", if title.is_empty() { "Nhóm" } else { &title }), format!("{sender}: {preview}"))
        } else {
            (if title.is_empty() { sender.clone() } else { title }, preview)
        };
        self.show_toast("💬", head, body, ToastTarget::Unread, cx);
    }

    /// Nạp lại đề cập chưa xem. `announce` = báo bong bóng nếu có đề cập MỚI.
    pub fn refresh_mentions(&mut self, announce: bool, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.mentions(60, 0), move |this, result, cx| {
            let Ok(v) = result else { return };
            let seen: HashSet<String> = settings::get_string_list(KEY_MENTIONS_SEEN).into_iter().collect();
            let items: Vec<&Value> = jarr(&v, "messages").iter().collect();
            let mut keys = HashSet::new();
            let mut found: Vec<(String, i64)> = Vec::new();
            let mut newest: Option<(String, String, String)> = None;
            for m in items {
                let s = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let key = format!("{}:{}", s("convId"), s("cliMsgId"));
                if seen.contains(&key) {
                    continue;
                }
                // Chỉ coi là "mới" tin gửi trong 10 phút gần đây (tránh báo lại đề cập cũ lần đầu nạp).
                let ts = m.get("ts").and_then(Value::as_i64).unwrap_or(0);
                if this.mentions_loaded
                    && !this.mention_keys.contains(&key)
                    && newest.is_none()
                    && Local::now().timestamp_millis() - ts < 600_000
                {
                    newest = Some((s("convId"), s("name"), s("text")));
                }
                keys.insert(key);
                found.push((s("convId"), ts));
            }
            this.mention_keys = keys;
            this.mention_items = found;
            this.mentions_loaded = true;
            if announce {
                if let Some((conv, name, text)) = newest {
                    let group = this.conv_list.read(cx).conv_info(&conv).map(|(t, _, _)| t).unwrap_or_default();
                    let who = if name.is_empty() { "Ai đó".to_string() } else { name };
                    this.show_toast(
                        "📣",
                        format!("Nhắc đến bạn · #{group}"),
                        format!("{who}: {}", ui::ellipsize(&text.replace('\n', " "), 80)),
                        ToastTarget::Mentions,
                        cx,
                    );
                }
            }
            cx.notify();
        });
    }

    pub fn refresh_requests(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.friend_requests(), |this, result, cx| {
            let Ok(v) = result else { return };
            let reqs: Vec<(String, String)> = jarr(&v, "requests")
                .iter()
                .map(|r| {
                    let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                    (s("userId"), s("name"))
                })
                .collect();
            let fresh: Vec<&(String, String)> = reqs.iter().filter(|(id, _)| !this.request_ids.contains(id)).collect();
            if this.requests_loaded {
                if let Some((_, name)) = fresh.first() {
                    let body = if fresh.len() > 1 { format!("và {} lời mời khác", fresh.len() - 1) } else { "Bấm để xem và trả lời".into() };
                    this.show_toast("👋", format!("Lời mời kết bạn mới từ {name}"), body, ToastTarget::Requests, cx);
                }
            }
            this.request_ids = reqs.into_iter().map(|(id, _)| id).collect();
            this.requests_loaded = true;
            cx.notify();
        });
    }

    fn refresh_reminders(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.reminders_inbox(), |this, result, cx| {
            let Ok(v) = result else { return };
            let now = Local::now().timestamp_millis();
            // Cùng tiêu chí với tab Nhắc nhở: sắp tới hoặc quá hạn trong 24 giờ.
            this.reminders = jarr(&v, "reminders")
                .iter()
                .filter(|r| r.get("startTime").and_then(Value::as_f64).unwrap_or(0.0) as i64 >= now - 24 * 3600 * 1000)
                .count();
            cx.notify();
        });
    }

    pub fn refresh_scheduled(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.scheduled_messages(), |this, result, cx| {
            let Ok(v) = result else { return };
            this.scheduled = jarr(&v, "scheduled").len();
            cx.notify();
        });
    }
}
