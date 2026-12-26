// SPDX-License-Identifier: GPL-3.0-or-later
//
// "Đánh dấu tin nhắn" (Hộp thư đến → tab Đánh dấu): lưu CỤC BỘ trong cấu hình app (khoá "bookmarks"),
// chỉ mình xem được. Mỗi mục giữ đủ thông tin để hiển thị + nhảy tới tin mà không cần tải lại.

use serde_json::{Value, json};

use crate::bridge::{Message, ThreadType, parse_content};
use crate::settings;

const KEY: &str = "bookmarks";

#[derive(Clone, Debug)]
pub struct Bookmark {
    pub conv_id: String,
    pub ty: ThreadType,
    pub msg_id: String,
    pub cli_msg_id: String,
    pub ts: i64,
    pub sender: String,
    pub sender_id: String,
    pub avatar: String,
    pub text: String,
    pub saved_at: i64,
    /// Kênh chat của tin (mỗi tài khoản chỉ thấy đánh dấu của mình).
    pub account: crate::bridge::AccountKind,
}

impl Bookmark {
    /// Khoá duy nhất của tin (cliMsgId ổn định hơn msgId — tin cũ có thể msgId "0").
    pub fn key(&self) -> String {
        format!("{}:{}", self.conv_id, if self.cli_msg_id.is_empty() { &self.msg_id } else { &self.cli_msg_id })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let n = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
        let conv_id = s("convId");
        (!conv_id.is_empty()).then(|| Bookmark {
            conv_id,
            ty: if s("type") == "group" { ThreadType::Group } else { ThreadType::User },
            msg_id: s("msgId"),
            cli_msg_id: s("cliMsgId"),
            ts: n("ts"),
            sender: s("sender"),
            sender_id: s("senderId"),
            avatar: s("avatar"),
            text: s("text"),
            saved_at: n("savedAt"),
            // Bản lưu cũ chỉ có cờ `lotus` (true = Lotus Chat, false = Zalo).
            account: crate::bridge::AccountKind::from_slug(&s("account")).unwrap_or(
                if v.get("lotus").and_then(Value::as_bool).unwrap_or(false) {
                    crate::bridge::AccountKind::Lotus
                } else {
                    crate::bridge::AccountKind::Zalo
                },
            ),
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "convId": self.conv_id,
            "type": if self.ty == ThreadType::Group { "group" } else { "user" },
            "msgId": self.msg_id, "cliMsgId": self.cli_msg_id, "ts": self.ts,
            "sender": self.sender, "senderId": self.sender_id, "avatar": self.avatar,
            "text": self.text, "savedAt": self.saved_at, "account": self.account.slug(),
            // Giữ cờ cũ để bản Zacord trước vẫn đọc được đánh dấu của Zalo / Lotus Chat.
            "lotus": self.account == crate::bridge::AccountKind::Lotus,
        })
    }

    pub fn from_message(m: &Message, ty: ThreadType) -> Self {
        Bookmark {
            conv_id: m.conv_id.clone(),
            ty,
            msg_id: m.msg_id.clone(),
            cli_msg_id: m.cli_msg_id.clone(),
            ts: m.ts,
            sender: m.sender_name.clone(),
            sender_id: m.color_id.clone(),
            avatar: m.sender_avatar.clone(),
            text: parse_content(m).summary(),
            saved_at: chrono::Local::now().timestamp_millis(),
            account: m.account,
        }
    }
}

/// Danh sách đánh dấu của một tài khoản (kênh chat), mới đánh dấu trước.
pub fn list(account: crate::bridge::AccountKind) -> Vec<Bookmark> {
    all().into_iter().filter(|b| b.account == account).collect()
}

/// Mọi đánh dấu (mọi tài khoản), mới đánh dấu trước.
fn all() -> Vec<Bookmark> {
    let mut out: Vec<Bookmark> = settings::get(KEY)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Bookmark::from_json)
        .collect();
    out.sort_by(|a, b| b.saved_at.cmp(&a.saved_at));
    out
}

fn save(list: &[Bookmark]) {
    settings::set(KEY, Value::Array(list.iter().map(Bookmark::to_json).collect()));
}

pub fn contains(key: &str) -> bool {
    all().iter().any(|b| b.key() == key)
}

/// Đánh dấu / bỏ đánh dấu. Trả true nếu SAU khi gọi tin đang được đánh dấu.
pub fn toggle(b: Bookmark) -> bool {
    let mut all = all();
    let key = b.key();
    if let Some(ix) = all.iter().position(|x| x.key() == key) {
        all.remove(ix);
        save(&all);
        false
    } else {
        all.insert(0, b);
        save(&all);
        true
    }
}

pub fn remove(key: &str) {
    let mut all = all();
    all.retain(|b| b.key() != key);
    save(&all);
}
