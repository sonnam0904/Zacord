// SPDX-License-Identifier: GPL-3.0-or-later
//
// "Ghim cho riêng tôi" ở những nơi máy chủ không có ghim riêng (Zalo; nhóm / kênh Telegram): lưu CỤC BỘ trong
// cấu hình app (khoá "localPins"), chỉ máy này thấy. Mỗi mục giữ đủ thông tin để hiện trên thanh ghim và nhảy
// tới tin. Lotus Chat và chat riêng Telegram có ghim riêng trên máy chủ → không qua đây.

use serde_json::{Value, json};

use crate::bridge::{AccountKind, Message, ThreadType, parse_content};
use crate::settings;

const KEY: &str = "localPins";

fn all() -> Vec<Value> {
    settings::get(KEY).and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn same_id(a: &str, b: &str) -> bool {
    !a.is_empty() && a != "0" && a == b
}

fn is(v: &Value, account: AccountKind, conv: &str) -> bool {
    text(v, "account") == account.slug() && text(v, "convId") == conv
}

fn matches(v: &Value, m: &Message) -> bool {
    is(v, m.account, &m.conv_id) && (same_id(&text(v, "msgId"), &m.msg_id) || same_id(&text(v, "cliMsgId"), &m.cli_msg_id))
}

/// Các tin tôi ghim riêng trong hội thoại (ghim sau đứng trước), dựng lại thành tin văn bản tóm tắt.
pub fn list(account: AccountKind, conv: &str) -> Vec<Message> {
    all()
        .iter()
        .filter(|v| is(v, account, conv))
        .map(|v| Message {
            conv_id: text(v, "convId"),
            thread_type: if text(v, "type") == "group" { ThreadType::Group } else { ThreadType::User },
            msg_id: text(v, "msgId"),
            cli_msg_id: text(v, "cliMsgId"),
            from_id: text(v, "fromId"),
            color_id: text(v, "fromId"),
            r#type: "webchat".into(),
            content: json!(text(v, "text")),
            ts: v.get("ts").and_then(Value::as_i64).unwrap_or(0),
            sender_name: text(v, "sender"),
            lotus: account.is_mtproto(),
            account,
            pin_only_me: true,
            ..Default::default()
        })
        .collect()
}

pub fn contains(m: &Message) -> bool {
    all().iter().any(|v| matches(v, m))
}

/// Ghim riêng một tin (đã ghim rồi thì đưa lên đầu).
pub fn add(m: &Message, ty: ThreadType) {
    let mut list = all();
    list.retain(|v| !matches(v, m));
    list.insert(
        0,
        json!({
            "account": m.account.slug(), "convId": m.conv_id,
            "type": if ty == ThreadType::Group { "group" } else { "user" },
            "msgId": m.msg_id, "cliMsgId": m.cli_msg_id, "fromId": m.from_id, "sender": m.sender_name,
            "text": parse_content(m).summary(), "ts": m.ts,
        }),
    );
    settings::set(KEY, Value::Array(list));
}

/// Bỏ ghim riêng. Trả true nếu tin đang được ghim riêng trên máy này.
pub fn remove(m: &Message) -> bool {
    let mut list = all();
    let before = list.len();
    list.retain(|v| !matches(v, m));
    let removed = list.len() != before;
    if removed {
        settings::set(KEY, Value::Array(list));
    }
    removed
}
