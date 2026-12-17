//! Models — ported from `src/models/*`.
//!
//! The JS model classes (UserMessage, GroupMessage, Reaction, Undo, Typing, …) mostly reshape a
//! raw server object into a small envelope that the app then serializes straight to Kafka/Mongo.
//! Rather than re-declare ~20 fully-typed structs, we preserve the *serialized shape* those
//! classes produce (`{ type, data, threadId, isSelf }` etc.), operating on `serde_json::Value`.
//! The enums that carry semantics are declared as real Rust enums.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// `ThreadType` — User = 0, Group = 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "u8", try_from = "u8")]
pub enum ThreadType {
    User = 0,
    Group = 1,
}

impl From<ThreadType> for u8 {
    fn from(t: ThreadType) -> u8 {
        t as u8
    }
}
impl TryFrom<u8> for ThreadType {
    type Error = String;
    fn try_from(v: u8) -> Result<Self, String> {
        match v {
            0 => Ok(ThreadType::User),
            1 => Ok(ThreadType::Group),
            n => Err(format!("invalid ThreadType {n}")),
        }
    }
}

/// `DestType` used by send endpoints.
#[derive(Debug, Clone, Copy)]
pub enum DestType {
    Group = 1,
    User = 3,
    Page = 5,
}

/// `Gender`.
#[derive(Debug, Clone, Copy)]
pub enum Gender {
    Male = 0,
    Female = 1,
}

/// `AvatarSize`.
#[derive(Debug, Clone, Copy)]
pub enum AvatarSize {
    Small = 120,
    Medium = 180,
    Large = 240,
    ExtraLarge = 360,
}

fn get_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

/// Port of `new UserMessage(uid, data)` → serialized envelope.
///
/// `threadId = uidFrom=="0" ? idTo : uidFrom`; `isSelf = uidFrom=="0"`; normalizes `idTo`/`uidFrom`
/// `"0"` → uid and stringifies `quote.ownerId`.
pub fn user_message(uid: &str, mut data: Value) -> Value {
    let uid_from = get_str(&data, "uidFrom").unwrap_or_default().to_string();
    let id_to = get_str(&data, "idTo").unwrap_or_default().to_string();
    let thread_id = if uid_from == "0" { id_to.clone() } else { uid_from.clone() };
    let is_self = uid_from == "0";

    if id_to == "0" {
        data["idTo"] = json!(uid);
    }
    if uid_from == "0" {
        data["uidFrom"] = json!(uid);
    }
    if let Some(owner) = data.get("quote").and_then(|q| q.get("ownerId")) {
        let s = value_to_string(owner);
        data["quote"]["ownerId"] = json!(s);
    }

    json!({ "type": 0, "data": data, "threadId": thread_id, "isSelf": is_self })
}

/// Port of `new GroupMessage(uid, data)` → serialized envelope.
pub fn group_message(uid: &str, mut data: Value) -> Value {
    let uid_from = get_str(&data, "uidFrom").unwrap_or_default().to_string();
    let thread_id = get_str(&data, "idTo").unwrap_or_default().to_string();
    let is_self = uid_from == "0";

    if uid_from == "0" {
        data["uidFrom"] = json!(uid);
    }
    if let Some(owner) = data.get("quote").and_then(|q| q.get("ownerId")) {
        let s = value_to_string(owner);
        data["quote"]["ownerId"] = json!(s);
    }

    json!({ "type": 1, "data": data, "threadId": thread_id, "isSelf": is_self })
}

/// Port of `new Undo(uid, data, isGroup)` → serialized envelope.
pub fn undo(uid: &str, data: Value, is_group: bool) -> Value {
    let ty = if is_group { 1 } else { 0 };
    let uid_from = get_str(&data, "uidFrom").unwrap_or_default().to_string();
    let thread_id = if is_group {
        get_str(&data, "idTo").unwrap_or_default().to_string()
    } else if uid_from == "0" {
        get_str(&data, "idTo").unwrap_or_default().to_string()
    } else {
        uid_from.clone()
    };
    let is_self = uid_from == "0";
    let mut data = data;
    if uid_from == "0" {
        data["uidFrom"] = json!(uid);
    }
    json!({ "type": ty, "data": data, "threadId": thread_id, "isSelf": is_self })
}

/// Port of `new Reaction(uid, data, isGroup)` → serialized envelope.
pub fn reaction(uid: &str, data: Value, is_group: bool) -> Value {
    let ty = if is_group { 1 } else { 0 };
    let uid_from = get_str(&data, "uidFrom").unwrap_or_default().to_string();
    let thread_id = if is_group {
        get_str(&data, "idTo").unwrap_or_default().to_string()
    } else if uid_from == "0" {
        get_str(&data, "idTo").unwrap_or_default().to_string()
    } else {
        uid_from.clone()
    };
    let is_self = uid_from == "0";
    let mut data = data;
    if uid_from == "0" {
        data["uidFrom"] = json!(uid);
    }
    json!({ "type": ty, "data": data, "threadId": thread_id, "isSelf": is_self })
}

/// Stringify a JSON scalar the way `String(x)` would in JS.
fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}
