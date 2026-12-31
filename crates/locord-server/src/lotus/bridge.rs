// SPDX-License-Identifier: GPL-3.0-or-later
//
// Cầu nối REST + SSE (bề mặt mà GUI Locord gọi) ↔ máy chủ Lotus Chat thật qua MTProto.
//
//   GET  /session/register        đăng nhập QR: auth.exportLoginToken → SSE `qrcode` (kt://login?token=…)
//                                  → (quét bằng app Lotus trên điện thoại) → `success`
//   GET  /conversations           messages.getDialogs
//   GET  /messages?threadId=…     messages.getHistory
//   POST /send {threadId,message} messages.sendMessage
//   POST /read {threadId}         messages.readHistory / channels.readHistory
//   GET  /events                  SSE: tin mới từ updates của máy chủ
//
// Mã hội thoại: user → "<id>", nhóm thường → "-<id>", channel/siêu nhóm → "-100<id>".
// Phiên (auth key) lưu ở ~/.config/Locord/lotus-session.json (quyền 600).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::mtproto::{Client, RpcError};
use super::tl::{Writer, VECTOR};
use super::upload::{self, Media, Outgoing};
use super::{API_HASH, API_ID, BUILT_IN_DCS, MAIN_DC};
use crate::{now_ms, respond, s, sse_head, Request};

const INPUT_PEER_EMPTY: u32 = 0x7f3b18ea;
const FILTER_PHOTO_VIDEO: u32 = 0x56e9f0e4;
const FILTER_PHOTOS: u32 = 0x9609a51c;
const FILTER_VIDEO: u32 = 0x9fc00e65;
const FILTER_DOCUMENT: u32 = 0x9eddf188;
const FILTER_URL: u32 = 0x7ef0dd87;
const FILTER_PINNED: u32 = 0x1bb00451;
/// Danh sách tin ghim đang nhớ được cập nhật theo sự kiện ghim / bỏ ghim / xoá tin của máy chủ; mốc này chỉ để
/// lần mở hội thoại sau đó hỏi lại máy chủ, phòng khi lỡ mất một sự kiện.
const PIN_LIST_TTL_MS: i64 = 60 * 1000;
const INPUT_PEER_SELF: u32 = 0x7da07ec9;
const INPUT_PEER_CHAT: u32 = 0x179be863;
const INPUT_PEER_USER: u32 = 0x7b8e7de6;
const INPUT_PEER_CHANNEL: u32 = 0x20adaef8;
const INPUT_CHANNEL: u32 = 0xafeb712e;
const INPUT_USER_SELF: u32 = 0xf7c1b13f;

#[derive(Clone)]
enum Peer {
    User { id: i64, hash: i64 },
    Chat { id: i64 },
    Channel { id: i64, hash: i64, ty: i32, board: String },
}

#[derive(Default)]
struct Cache {
    users: HashMap<i64, Value>,
    /// Id những người trong danh bạ (contacts.getContacts) — cùng cờ `contact` của user cho biết ai là người lạ.
    contacts: HashSet<i64>,
    chats: HashMap<i64, Value>, // chat + channel, theo id
    pinned: Vec<String>,
    /// Kết quả getPinnedDialogs / GET conversations gần nhất — dùng lại khi máy chủ báo FLOOD_WAIT.
    pinned_raw: Value,
    /// Danh sách tin ghim đã lấy của từng hội thoại (dạng GET /pinned-messages) — hỏi lại máy chủ tốn 2–3 RPC và
    /// hay dính FLOOD_WAIT, nên giữ tới khi có update ghim. `pin_hold`: mốc (ms) mà trước đó KHÔNG bỏ bản nhớ —
    /// đặt sau khi chính Locord ghim / bỏ ghim và đã tự cập nhật danh sách (update dội về là của lệnh đó).
    pin_lists: HashMap<String, Vec<Value>>,
    /// Lúc (ms) lấy / cập nhật `pin_lists` — quá `PIN_LIST_TTL_MS` thì hỏi lại máy chủ (phòng lỡ update).
    pin_lists_at: HashMap<String, i64>,
    pin_hold: HashMap<String, i64>,
    last_conversations: Option<Value>,
    /// Tóm tắt tin đã thấy theo "conv:id" → (nội dung ngắn, người gửi) — dựng khối trích dẫn khi trả lời.
    msg_summary: HashMap<String, (String, i64)>,
    /// Kho bảo mật thật của Lotus: hội thoại trong kho (ẩn khỏi danh sách chính), số lần nhập sai,
    /// khoá tạm sau khi sai nhiều, phiên đã mở khoá (token, hết hạn ms).
    vault_hidden: HashSet<String>,
    /// Nhóm máy chủ từ chối cho đọc tin (đã bị xoá khỏi nhóm…) dù đối tượng nhóm không mang cờ báo.
    no_access: HashSet<String>,
    /// Sticker đã gặp trong các bộ: id tệp → (ảnh tĩnh, tệp hoạt ảnh). Tin sticker máy chủ trả về KHÔNG kèm link CDN.
    sticker_links: HashMap<i64, (String, String)>,
    /// Bộ sticker đã hỏi máy chủ để tra link (kể cả lỗi) — không hỏi lại mãi.
    sticker_sets_seen: HashSet<i64>,
    /// Các nhóm bị ẩn vì tôi không ở trong, ở lượt lấy danh sách gần nhất (để log một lần).
    outside: Vec<String>,
    vault_fails: u32,
    vault_locked_until: i64,
    vault_tokens: Vec<(String, i64)>,
    /// (convId, ts ms) → id tin nhỏ nhất có mốc đó — đổi `beforeTs` của GUI ra offset_id khi phân trang.
    id_at_ts: HashMap<(String, i64), i64>,
    /// Kết quả messages.search gần đây: "conv:filter:limit:before" → (lúc lấy ms, JSON).
    search_cache: HashMap<String, (i64, Value)>,
    /// Danh sách hội thoại: lúc có kết quả gần nhất, lúc lấy ĐẦY ĐỦ gần nhất + bản đầy đủ đó (getDialogs đã
    /// ghép mọi trang) và kết quả Mặc kệ / Convo đi kèm — dùng để làm mới nhẹ (chỉ trang đầu).
    conv_at: i64,
    full_at: i64,
    main_full: Value,
    side_full: (Value, Value),
    /// Số chưa đọc theo hội thoại — LUÔN là số của máy chủ Lotus (dialog.unread_count / still_unread_count);
    /// tin vừa đến được cộng tạm rồi `spawn_unread_loop` hỏi lại máy chủ.
    unread: HashMap<String, Unread>,
    /// Hội thoại cần hỏi lại số chưa đọc ở lượt tới.
    unread_dirty: HashSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Unread {
    count: i64,
    read_max: i64, // id tin cuối đã đọc
    top: i64,      // id tin mới nhất đã biết (mốc gửi khi đánh dấu đã đọc)
    alias: bool,   // chat qua bí danh: getPeerDialogs không trả hội thoại này
    out_max: i64,  // id tin mới nhất của TÔI mà người khác đã đọc
}

impl Cache {
    /// Tôi không (còn) ở trong nhóm này. Máy chủ vẫn liệt kê nhóm kèm số chưa đọc, nhưng không đọc được tin.
    fn is_outside(&self, conv: &str) -> bool {
        let Some(ConvRef::Chat(id) | ConvRef::Channel(id)) = parse_conv(conv) else { return false };
        self.no_access.contains(conv) || self.chats.get(&id).is_some_and(not_member)
    }
}

fn not_member(chat: &Value) -> bool {
    matches!(chat["_"].as_str(), Some("chatForbidden" | "channelForbidden")) || chat["left"] == true || chat["kicked"] == true
}

/// Lỗi máy chủ trả khi đọc tin của nhóm mình không ở trong.
fn is_access_denied(e: &RpcError) -> bool {
    ["CHANNEL_PRIVATE", "CHAT_FORBIDDEN", "USER_NOT_PARTICIPANT", "USER_BANNED_IN_CHANNEL"].iter().any(|c| e.message.contains(c))
}

/// Tin hệ thống báo TÔI vừa vào (lại) nhóm.
fn adds_me(action: &Value, me: i64) -> bool {
    let kind = action["_"].as_str().unwrap_or("");
    (kind == "messageActionChatAddUser" && action["users"].as_array().into_iter().flatten().any(|u| i64v(u) == me))
        || (kind.starts_with("messageActionPrivateChatJoined") && i64v(&action["user_id"]) == me)
}

/// Ghi số chưa đọc từ `dialogs` máy chủ vừa trả → các hội thoại có số THAY ĐỔI.
fn note_unread(map: &mut HashMap<String, Unread>, dialogs: &Value) -> Vec<(String, i64)> {
    let mut changed = Vec::new();
    for d in dialogs.as_array().into_iter().flatten().filter(|d| d["_"] == "dialog") {
        let alias = d["peer"]["_"] == "peerUserAlias";
        let conv = if alias { Some(i64v(&d["peer"]["user_id"]).to_string()) } else { conv_of_peer(&d["peer"]) };
        let Some(conv) = conv else { continue };
        // "Đánh dấu chưa đọc" (không có tin mới) → tính là 1 để hội thoại vẫn hiện chưa xem.
        let count = i64v(&d["unread_count"]).max((d["unread_mark"] == true) as i64);
        let u = map.entry(conv.clone()).or_default();
        if u.count != count {
            changed.push((conv, count));
        }
        *u = Unread { count, read_max: i64v(&d["read_inbox_max_id"]), top: i64v(&d["top_message"]).max(u.top), alias, out_max: i64v(&d["read_outbox_max_id"]).max(u.out_max) };
    }
    changed
}

/// Ghi đè `unread` trong danh sách hội thoại (có thể là bản nhớ tạm) bằng số mới nhất đã biết.
fn patch_unread(map: &HashMap<String, Unread>, v: &mut Value) {
    for c in v["conversations"].as_array_mut().into_iter().flatten() {
        if let Some(u) = c["convId"].as_str().and_then(|id| map.get(id)) {
            c["unread"] = json!(u.count);
        }
    }
}

pub struct Lotus {
    this: Weak<Lotus>,
    client: Mutex<Option<Arc<Client>>>,
    dc: Mutex<i32>,
    me: Mutex<Option<Value>>,
    cache: Mutex<Cache>,
    subscribers: Mutex<Vec<Sender<String>>>,
    login_signal: Arc<(Mutex<u64>, Condvar)>,
    /// Đang trong luồng đăng nhập QR → ghi log tên các update máy chủ đẩy về (chẩn đoán).
    login_diag: AtomicBool,
    /// Đang khôi phục phiên đã lưu lúc khởi động (chưa biết còn đăng nhập hay không).
    restoring: AtomicBool,
    /// Chỉ một luồng nối lại mỗi lúc: hai luồng cùng nối thì ngắt mất kết nối của nhau.
    connect_flight: Mutex<()>,
    /// Mốc (ms) lượt messages.search gần nhất — giãn các lượt cho khỏi bị FLOOD_WAIT.
    search_gate: Mutex<i64>,
    /// Mỗi lúc chỉ một lượt hỏi máy chủ danh sách tin ghim — các yêu cầu dồn tới cùng lúc dùng chung kết quả.
    pin_fetch_gate: Mutex<()>,
    /// Mỗi lúc chỉ một lượt lấy danh sách hội thoại (lượt đến sau đợi rồi dùng kết quả vừa có).
    conv_flight: Mutex<()>,
    /// Đang chờ Lota (bot nhắc lịch) trả lời: (id bot, kênh nhận nội dung tin trả lời đầu tiên).
    lota_wait: Mutex<Option<(i64, Sender<String>)>>,
    /// Mỗi lúc chỉ một yêu cầu gửi Lota (tránh lẫn câu trả lời của hai yêu cầu).
    lota_flight: Mutex<()>,
    /// Cỡ một phần khi tải tệp lớn (help.getConfig → max_size_for_single_upload_other).
    part_size: AtomicU64,
}

/// Khoá con mã hoá tệp phiên.
const SESSION_PURPOSE: &str = "lotus-session";

fn session_path() -> std::path::PathBuf {
    // HOME không có (thường gặp trên Windows) → USERPROFILE; kết quả vd C:\Users\<tên>\.config\Locord.
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).or_else(|| std::env::var_os("USERPROFILE")).unwrap_or_default();
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(home).join(".config"));
    base.join("Locord").join("lotus-session.json")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// Base64 bảng URL (`-_`) CÓ dấu `=` đệm — đúng như Lotus.exe gọi QByteArray::toBase64(Base64UrlEncoding)
/// (cờ 1, không kèm OmitTrailingEquals) khi dựng QR `kt://login?token=`. App điện thoại báo lỗi nếu thiếu `=`.
fn b64url(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Tham số `data` của auth.chatIdCountLogin đúng như Lotus.exe dựng (0x1081a99..0x1081b50):
/// `QString(QChar(user.id)).toUtf8()` — id bị cắt còn 16 bit thấp rồi coi là MỘT ký tự UTF-16
/// (hàm 0x2ccf7c0 là QString::QString(QChar)). Nửa surrogate lẻ thì Qt 5 mã hoá thành '?'.
fn count_login_data(user_id: i64) -> Vec<u8> {
    match char::from_u32(user_id as u32 & 0xffff) {
        Some(c) => c.to_string().into_bytes(),
        None => b"?".to_vec(),
    }
}

#[cfg(test)]
mod tests {
    // Mẫu lấy từ dữ liệu thật của máy chủ Lotus (đã rút gọn).
    #[test]
    fn lota_reminder_sentence() {
        use chrono::TimeZone;
        let ms = chrono::Local.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).single().unwrap().timestamp_millis();
        assert_eq!(super::reminder_when(ms, 0), "nhắc hẹn lúc 12:00 ngày 17/12/2026, không lặp lại");
        assert_eq!(super::reminder_when(ms, 2), "nhắc hẹn lúc 12:00 ngày 17/12/2026, lặp lại hằng tuần");
        // Câu trả lời thật của Lota.
        let ok = "Đã lưu lịch hẹn “họp nhóm” vào lúc 12:00 ngày 17/12/2026 (Dương lịch), không lặp lại.";
        assert!(super::lota_confirmed(ok, &["đã lưu"]));
        assert!(!super::lota_confirmed("Bạn muốn nhắc việc gì vào ngày mai?", &["đã lưu", "đã tạo"]));
    }

    #[test]
    fn known_avatar_survives_records_without_photo() {
        use serde_json::json;
        let l = super::Lotus::for_test();
        let user = |photo: serde_json::Value| json!({ "_": "user", "id": 5, "access_hash": 1, "photo": photo });
        let cdn = |link: &str| user(json!({ "_": "userProfilePhotoCDN", "link_cdn": link }));
        l.ingest_users(&[cdn("https://a/1.jpg")]);
        l.ingest_users(&[json!({ "_": "user", "id": 5, "access_hash": 1 })]);
        l.ingest_users(&[user(json!({ "_": "userProfilePhoto", "photo_id": 9 }))]);
        assert_eq!(l.user_avatar(5), "https://a/1.jpg");
        l.ingest_users(&[cdn("https://a/2.jpg")]);
        assert_eq!(l.user_avatar(5), "https://a/2.jpg");
    }

    #[test]
    fn strangers_are_people_outside_contacts() {
        use super::is_stranger;
        use serde_json::json;
        let user = json!({ "_": "user", "id": 5 });
        assert!(is_stranger(&user, false));
        assert!(!is_stranger(&user, true), "có trong danh bạ");
        for flag in ["contact", "mutual_contact", "self", "bot", "deleted"] {
            let mut u = user.clone();
            u[flag] = json!(true);
            assert!(!is_stranger(&u, false), "{flag}");
        }
        assert!(!is_stranger(&json!({ "_": "user", "id": 777000 }), false));
    }

    #[test]
    fn mentions_and_reaction_codes() {
        use super::{mentions_json, reaction_code, reaction_id};
        use serde_json::json;
        // Mẫu theo dữ liệu thật (tên đã thay): 2 thực thể tag, offset UTF-16.
        let text = "Trần Văn Bình an do nhờ các anh check";
        let ents = json!([
            { "_": "messageEntityMentionName", "offset": 0, "length": 13, "user_id": 1000001 },
            { "_": "messageEntityMentionName", "offset": 14, "length": 5, "user_id": 1000002 },
            { "_": "messageEntityTextUrl", "offset": 0, "length": 3, "url": "x" },
        ]);
        let m = mentions_json(text, &ents);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0]["text"], "Trần Văn Bình");
        assert_eq!(m[0]["uid"], "1000001");
        assert_eq!(m[1]["text"], "an do");
        // Thực thể lệch độ dài → bỏ, không panic.
        assert!(mentions_json("ab", &json!([{ "_": "messageEntityMentionName", "offset": 1, "length": 9, "user_id": 1 }])).is_empty());
        assert_eq!(reaction_code("reactionLike"), "/-heart");
        assert_eq!(reaction_id("/-heart"), Some(0xc9aebdf8));
        assert_eq!(reaction_id(":>"), Some(0x1deeb527)); // 😆
        assert_eq!(reaction_id("/-strong"), Some(0xd00ff6f5)); // 👍
        assert_eq!(reaction_id("/-rose"), None);
    }

    #[test]
    fn media_content_maps_real_samples() {
        use super::media_content;
        use serde_json::json;
        let photo = json!({"_": "messageMediaPhoto", "photo": {"_": "photoCdn", "w": 1107, "h": 697, "link_cdn": "https://cdn/x.jpg"}});
        let (t, c) = media_content(&photo, "chú thích", 146577, &json!("2129782679506878464"));
        assert_eq!(t, "photo");
        assert_eq!((c["url"].as_str(), c["caption"].as_str(), c["width"].as_i64()), (Some("https://cdn/x.jpg"), Some("chú thích"), Some(1107)));
        assert_eq!(c["album"]["id"], "2129782679506878464");

        let doc = |attrs: serde_json::Value, mime: &str, thumb: &str| json!({"_": "messageMediaDocument", "document": {
            "_": "documentCDN", "attributes": attrs, "mime_type": mime, "size": 249318, "thumb_cdn": thumb, "link_cdn": "https://cdn/f"}});
        let (t, c) = media_content(&doc(json!([{"_": "documentAttributeFilename", "file_name": "Bang-gia.html"}]), "text/html", ""), "nhờ e", 1, &json!(null));
        assert_eq!((t.as_str(), c["name"].as_str(), c["ext"].as_str(), c["caption"].as_str()), ("file", Some("Bang-gia.html"), Some("html"), Some("nhờ e")));

        let video = doc(json!([{"_": "documentAttributeFilename", "file_name": "a.mp4"}, {"_": "documentAttributeVideo", "duration": 8, "w": 1920, "h": 1052}]), "video/mp4", "https://cdn/t.jpg");
        let (t, c) = media_content(&video, "", 1, &json!(null));
        assert_eq!((t.as_str(), c["thumb"].as_str(), c["duration"].as_i64()), ("video", Some("https://cdn/t.jpg"), Some(8)));

        let image_file = doc(json!([{"_": "documentAttributeFilename", "file_name": "a.png"}, {"_": "documentAttributeImageSize", "w": 263, "h": 184}]), "image/png", "https://cdn/t.jpg");
        assert_eq!(media_content(&image_file, "", 1, &json!(null)).0, "photo");

        let web = json!({"_": "messageMediaWebPage", "webpage": {"_": "webPage", "url": "https://bizfly.vn/a.html", "title": "Bizfly AI",
            "description": "mô tả", "photo": {"_": "photoCdn", "link_cdn": "https://cdn/p.jpg"}}});
        let (t, c) = media_content(&web, "xem https://bizfly.vn/a.html", 1, &json!(null));
        assert_eq!((t.as_str(), c["site"].as_str(), c["thumb"].as_str(), c["title"].as_str()), ("link", Some("bizfly.vn"), Some("https://cdn/p.jpg"), Some("Bizfly AI")));

        assert_eq!(media_content(&json!({"_": "messageMediaEmpty"}), "chào", 1, &json!(null)), ("text".to_string(), json!("chào")));
    }

    #[test]
    fn unread_follows_server() {
        use super::{note_unread, patch_unread, Unread};
        use serde_json::json;
        let mut map = std::collections::HashMap::new();
        let dialogs = |n: i64, mark: bool| json!([
            {"_": "dialog", "peer": {"_": "peerChat", "chat_id": 7}, "unread_count": n, "read_inbox_max_id": 10, "top_message": 15},
            {"_": "dialog", "peer": {"_": "peerUser", "user_id": 3}, "unread_count": 0, "unread_mark": mark, "top_message": 4},
            {"_": "dialogFolder"},
        ]);
        assert_eq!(note_unread(&mut map, &dialogs(5, false)), vec![("-7".to_string(), 5)]);
        assert_eq!(map["-7"], Unread { count: 5, read_max: 10, top: 15, alias: false, out_max: 0 });
        assert!(note_unread(&mut map, &dialogs(5, false)).is_empty()); // không đổi → không báo
        assert_eq!(note_unread(&mut map, &dialogs(0, true)), vec![("-7".to_string(), 0), ("3".to_string(), 1)]);
        // Danh sách nhớ tạm mang số cũ → được thay bằng số mới.
        let mut v = json!({"conversations": [{"convId": "-7", "unread": 5}, {"convId": "99", "unread": 2}]});
        patch_unread(&map, &mut v);
        assert_eq!((&v["conversations"][0]["unread"], &v["conversations"][1]["unread"]), (&json!(0), &json!(2)));
    }

    #[test]
    fn links_in_text() {
        use super::links_json;
        use serde_json::json;
        // "😀" = 2 đơn vị UTF-16; "đây" xuất hiện 2 lần, link gắn vào lần thứ hai.
        let text = "😀 đây rồi, xem đây nhé vnexpress.net";
        let at = |s: &str, n: usize| text.match_indices(s).nth(n).map(|(i, _)| text[..i].encode_utf16().count()).unwrap();
        let l = links_json(text, &json!([
            {"_": "messageEntityUrl", "offset": at("vnexpress", 0), "length": 13},
            {"_": "messageEntityTextUrl", "offset": at("đây", 1), "length": 3, "url": "https://bizfly.vn/a"},
            {"_": "messageEntityTextUrl", "offset": 0, "length": 2, "url": "file:///etc/passwd"},
            {"_": "messageEntityTextUrl", "offset": 30, "length": 99, "url": "https://x.vn"},
            {"_": "messageEntityBold", "offset": 0, "length": 2},
        ]));
        assert_eq!(json!(l), json!([
            {"text": "đây", "url": "https://bizfly.vn/a", "nth": 1},
            {"text": "vnexpress.net", "url": "https://vnexpress.net", "nth": 0},
        ]));
        assert_eq!(super::web_url("javascript:alert(1)"), None);
        assert_eq!(super::web_url("a.vn:8080/x").as_deref(), Some("https://a.vn:8080/x"));
    }

    /// Các tình huống realtime: tin mới, tin lặp, tin hệ thống, đọc ở máy khác.
    #[test]
    fn unread_realtime_events() {
        use super::{Lotus, Unread};
        use serde_json::{json, Value};
        let l = Lotus::for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        l.subscribers.lock().unwrap().push(tx);
        let last = || -> Option<Value> {
            let frames: Vec<String> = rx.try_iter().filter(|f: &String| f.starts_with("event: unread")).collect();
            frames.last().map(|f| serde_json::from_str::<Value>(f.split("data: ").nth(1).unwrap().trim()).unwrap()["items"][0].clone())
        };
        l.cache.lock().unwrap().unread.insert("-7".into(), Unread { count: 2, read_max: 10, top: 12, alias: false, out_max: 0 });
        let msg = |id: i64| json!({"_": "updateNewMessage", "message": {"_": "message", "id": id, "date": 1, "message": "hi", "from_id": 3,
                                    "to_id": {"_": "peerChat", "chat_id": 7}, "media": {"_": "messageMediaEmpty"}}});
        l.on_single_update(&msg(13));
        assert_eq!(last(), Some(json!({"convId": "-7", "unread": 3})));
        l.on_single_update(&msg(13)); // máy chủ đẩy lặp
        assert_eq!(last(), None);
        let mut out = msg(14);
        out["message"]["out"] = json!(true);
        l.on_single_update(&out);
        assert_eq!(last(), None);
        l.on_single_update(&json!({"_": "updateReadHistoryInbox", "peer": {"_": "peerChat", "chat_id": 7}, "max_id": 14, "still_unread_count": 0}));
        assert_eq!(last(), Some(json!({"convId": "-7", "unread": 0})));
        assert!(l.cache.lock().unwrap().unread_dirty.contains("-7"));
        l.on_single_update(&json!({"_": "updateReadChannelInbox", "channel_id": 5, "max_id": 9, "still_unread_count": 4}));
        assert_eq!(last(), Some(json!({"convId": "-1005", "unread": 4})));
    }

    /// InputMedia ghi ra phải đọc lại được bằng đúng schema trích từ client.
    #[test]
    fn input_media_round_trips_through_schema() {
        use super::super::{tl, upload::{Body, Media, Outgoing}};
        use serde_json::json;
        let token = json!({"bucket_name": "b", "auth_id": "77", "key": "k", "upload_id": "u"});
        let read = |o: &Outgoing, etags: &[(i32, String)]| {
            let mut w = tl::Writer::default();
            super::write_media(&mut w, o, 5, "a_b", &token, etags);
            let mut r = tl::Reader::new(&w.0);
            let v = tl::decode_boxed(&mut r, 0).unwrap();
            assert_eq!(r.i, w.0.len(), "thừa / thiếu byte");
            v
        };
        let mut o = Outgoing { body: Body::Bytes(b"abc".to_vec()), size: 3, name: "ả b.jpg".into(), mime: "image/jpeg", media: Media::Photo { w: 4, h: 3 } };
        let v = read(&o, &[]);
        assert_eq!((&v["_"], &v["w"], &v["h"], &v["auth_id"], &v["file_name"]), (&json!("inputMediaPhotoCdn"), &json!(4), &json!(3), &json!("77"), &json!("a_b")));
        assert_eq!((&v["id"]["id"], &v["id"]["file_reference"]), (&json!("5"), &json!("900150983cd24fb0d6963f7d28e17f72")));
        o.media = Media::Gif { w: 4, h: 3 };
        let v = read(&o, &[(1, "\"e1\"".into()), (2, "\"e2\"".into())]);
        assert_eq!((&v["_"], &v["key"], &v["upload_id"]), (&json!("inputMediaUploadDocumentCDN"), &json!("k"), &json!("u")));
        assert_eq!(v["completed_parts"][1], json!({"_": "completedPart", "part_number": 2, "etag": "\"e2\""}));
        assert_eq!((&v["attributes"][0]["file_name"], v["attributes"].as_array().unwrap().len()), (&json!("ả b.jpg"), 3));
        // Ảnh động MP4 (kho Telegram): tên + video + cờ ảnh động.
        o.media = Media::Animation { w: 4, h: 3 };
        let v = read(&o, &[]);
        assert_eq!((&v["attributes"][1]["_"], &v["attributes"][1]["w"]), (&json!("documentAttributeVideo"), &json!(4)));
        assert_eq!(v["attributes"][2]["_"], "documentAttributeAnimated");
    }

    /// Nạp tiếp tin mới hơn phải liền mạch, dù máy chủ có tính `add_offset` hay không và id thưa cỡ nào.
    #[test]
    fn newer_pages_have_no_holes() {
        use serde_json::{Value, json};
        for honors in [true, false] {
            for step in [1i64, 7, 900] {
                let ids: Vec<i64> = (1..=95).map(|i| i * step + if i > 40 { 5000 } else { 0 }).collect();
                let page = |offset: i64, add: i32, limit: i32| -> Vec<Value> {
                    let desc: Vec<i64> = ids.iter().rev().copied().collect();
                    let start = if offset == 0 { 0 } else { desc.iter().position(|id| *id < offset).unwrap_or(desc.len()) };
                    let start = if honors { (start as i32 + add).max(0) as usize } else { start };
                    desc.iter().skip(start).take(limit as usize).map(|id| json!({ "id": id })).collect()
                };
                let (mut after, mut got) = (ids[9], Vec::new());
                loop {
                    let (raw, more) = super::newer_page(after, 20, |o, a| Ok(page(o, a, 20))).unwrap();
                    let mut asc: Vec<i64> = raw.iter().map(|m| super::i64v(&m["id"])).collect();
                    asc.reverse();
                    after = asc.last().copied().unwrap_or(after);
                    got.extend(asc);
                    if !more {
                        break;
                    }
                }
                assert_eq!(got, ids[10..], "add_offset={honors} step={step}");
            }
        }
    }

    #[test]
    fn create_chat_layout() {
        let q = super::create_chat_query("abc", &[(7, 9)]);
        let words: [u32; 7] = [0x09cb126e, super::VECTOR, 1, 0xd8292816, 7, 9, 0];
        let mut want: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        want.extend([3, b'a', b'b', b'c']);
        assert_eq!(q, want);
    }

    #[test]
    fn stickers_use_lotus_sets() {
        use serde_json::json;
        let q = super::sticker_query(|w| { w.u32(1); }, super::INPUT_MEDIA_DOCUMENT, 5, 6, 7);
        let words = [0x3491eba9u32, 0, 1, 0x23ab23d2, 0, 0x1abfb575, 5, 0, 6, 0, 0, 0, 7, 0];
        assert_eq!(q, words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>());

        let doc = |id: &str, mime: &str, thumb: &str| json!({ "_": "documentCDN", "id": id, "access_hash": "77", "mime_type": mime, "thumb_cdn": thumb, "link_cdn": format!("https://c/{id}"),
            "attributes": [{ "_": "documentAttributeSticker", "alt": "😀", "stickerset": { "_": "inputStickerSetID", "id": "9", "access_hash": "3" } }] });
        let list = super::sticker_list(&json!([doc("1", "image/webp", ""), doc("2", "application/x-tgsticker", "https://c/t"), doc("3", "application/x-tgsticker", "")]));
        assert_eq!(list, vec![
            json!({ "id": "1", "cateId": "9:3", "type": "77", "stickerUrl": "https://c/1", "animUrl": "" }),
            json!({ "id": "2", "cateId": "9:3", "type": "77", "stickerUrl": "https://c/t", "animUrl": "https://c/2" }),
            json!({ "id": "3", "cateId": "9:3", "type": "77", "stickerUrl": "", "animUrl": "https://c/3" }),
        ]);
        let shown = |d| super::media_content(&json!({ "_": "messageMediaDocument", "document": d }), "", 1, &json!(null));
        let c = shown(doc("2", "application/x-tgsticker", "https://c/t")).1;
        assert_eq!((&c["url"], &c["anim"], &c["sticker"]), (&json!("https://c/t"), &json!("https://c/2"), &json!(true)));
        // Tin máy chủ trả về không kèm link: chưa biết bộ → chữ thay thế; biết rồi → hiện sticker.
        let mut bare = doc("2", "application/x-tgsticker", "");
        bare["link_cdn"] = json!("");
        assert_eq!(shown(bare.clone()).1, "[Sticker 😀]");
        let t = super::Lotus::for_test();
        t.sticker_list(&json!([doc("2", "application/x-tgsticker", "https://c/t")]));
        let m = json!({ "_": "message", "id": 4, "from_id": 9, "to_id": { "_": "peerChat", "chat_id": 8 }, "date": 100, "message": "",
            "media": { "_": "messageMediaDocument", "document": bare } });
        let j = t.message_json(&m).unwrap();
        assert_eq!((&j["type"], &j["content"]["anim"]), (&json!("photo"), &json!("https://c/2")));
    }

    /// Nhóm mình không ở trong: không tin mới, không số chưa đọc; được thêm lại thì nhận bình thường.
    #[test]
    fn groups_i_am_not_in_stay_silent() {
        use serde_json::json;
        let t = super::Lotus::for_test();
        *t.me.lock().unwrap() = Some(json!({ "_": "user", "id": 1 }));
        let (tx, rx) = std::sync::mpsc::channel();
        t.subscribers.lock().unwrap().push(tx);
        t.ingest_chats(&[
            json!({ "_": "chat", "id": 5, "title": "đã rời", "left": true }),
            json!({ "_": "channelForbidden", "id": 6, "title": "bị xoá" }),
            json!({ "_": "chat", "id": 7, "title": "đang ở" }),
            json!({ "_": "chat", "id": 8, "title": "bị từ chối" }),
        ]);
        t.cache.lock().unwrap().no_access.insert("-8".into());
        let out = |c: &str| t.cache.lock().unwrap().is_outside(c);
        assert_eq!(["-5", "-1006", "-7", "-8", "5"].map(out), [true, true, false, true, false]);

        t.broadcast_unread(&[("-5".into(), 3), ("-7".into(), 2)]);
        let frame = rx.try_recv().unwrap();
        let sent: serde_json::Value = serde_json::from_str(frame.split("data: ").nth(1).unwrap().trim()).unwrap();
        assert_eq!(sent["items"], json!([{ "convId": "-5", "unread": 0 }, { "convId": "-7", "unread": 2 }]));

        let text = |chat: i64, id: i64| json!({ "_": "message", "id": id, "from_id": 9, "to_id": { "_": "peerChat", "chat_id": chat }, "date": 100, "message": "x" });
        t.emit_message(&text(5, 1));
        t.emit_message(&text(8, 2));
        assert!(rx.try_recv().is_err());
        t.emit_message(&text(7, 3));
        assert!(rx.try_iter().any(|f| f.starts_with("event: message\n")));

        t.emit_message(&json!({ "_": "messageService", "id": 4, "from_id": 9, "to_id": { "_": "peerChat", "chat_id": 8 }, "date": 100,
            "action": { "_": "messageActionChatAddUser", "users": [1] } }));
        assert!(!t.cache.lock().unwrap().is_outside("-8"));
    }

    /// Tin trả lời vừa gửi (máy chủ xác nhận bằng gói rút gọn) vẫn có khối trích dẫn.
    #[test]
    fn sent_reply_keeps_quote() {
        use serde_json::json;
        let t = super::Lotus::for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        t.subscribers.lock().unwrap().push(tx);
        t.message_json(&json!({ "_": "message", "id": 20, "from_id": 7, "to_id": { "_": "peerUser", "user_id": 1 }, "date": 90, "message": "câu hỏi" }));
        t.emit_sent("7", "trả lời", &json!({ "_": "updateShortSentMessage", "id": 21, "date": 100 }), 20);
        let frame = rx.try_iter().find(|f| f.starts_with("event: message\n")).unwrap();
        let j: serde_json::Value = serde_json::from_str(frame.split("data: ").nth(1).unwrap().trim()).unwrap();
        assert_eq!((&j["quote"]["globalMsgId"], &j["quote"]["msg"]), (&json!("20"), &json!("câu hỏi")));
    }

    #[test]
    fn recall_layout_and_event() {
        use serde_json::json;
        let bytes = |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
        assert_eq!(super::delete_query(&super::Peer::Chat { id: 8 }, 5), bytes(&[0xe58e95d2, 1, super::VECTOR, 1, 5]));
        let channel = super::Peer::Channel { id: 9, hash: 6, ty: 2, board: String::new() };
        assert_eq!(super::delete_query(&channel, 5), bytes(&[0x84c1fd4e, super::INPUT_CHANNEL, 9, 6, 0, 2, 0, super::VECTOR, 1, 5]));

        let l = super::Lotus::for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        l.subscribers.lock().unwrap().push(tx);
        let undone = || -> Vec<serde_json::Value> {
            rx.try_iter()
                .filter(|f| f.starts_with("event: undo\n"))
                .map(|f| serde_json::from_str(f.split("data: ").nth(1).unwrap().trim()).unwrap())
                .collect()
        };
        // Cùng id 5 ở chat riêng và siêu nhóm: update không kèm hội thoại chỉ nói về chat riêng / nhóm thường.
        for to in [json!({ "_": "peerUser", "user_id": 1 }), json!({ "_": "peerChannel", "channel_id": 9 })] {
            l.message_json(&json!({ "_": "message", "id": 5, "from_id": 7, "to_id": to, "date": 90, "message": "a" }));
        }
        l.on_single_update(&json!({ "_": "updateDeleteMessages", "messages": [5] }));
        assert_eq!(undone(), vec![json!({ "convId": "7", "msgId": "5", "cliMsgId": "5" })]);
        l.on_single_update(&json!({ "_": "updateDeleteChannelMessages", "channel_id": 9, "messages": [5] }));
        assert_eq!(undone(), vec![json!({ "convId": "-1009", "msgId": "5", "cliMsgId": "5" })]);
    }

    #[test]
    fn edit_layout_and_event() {
        let q = super::edit_query(|w| { w.u32(1); }, 5, "abc");
        let mut want: Vec<u8> = [0x48f71778u32, 0x800, 1, 5].iter().flat_map(|w| w.to_le_bytes()).collect();
        want.extend([3, b'a', b'b', b'c']);
        assert_eq!(q, want);

        let t = super::Lotus::for_test();
        let (tx, rx) = std::sync::mpsc::channel();
        t.subscribers.lock().unwrap().push(tx);
        t.on_single_update(&serde_json::json!({ "_": "updateEditMessage", "message": {
            "_": "message", "id": 21, "from_id": 7, "to_id": { "_": "peerUser", "user_id": 1 }, "date": 100, "edit_date": 200, "message": "bản mới" } }));
        let frame = rx.try_recv().unwrap();
        assert!(frame.starts_with("event: edited\n") && frame.contains("bản mới") && frame.contains("\"edited\":true"), "{frame}");
    }

    #[test]
    fn forward_layout() {
        let q = super::forward_query(|w| { w.u32(1); }, &[5, 8], &[6, 9], |w| { w.u32(2); });
        let words = [0xd9fee60e, 0, 1, super::VECTOR, 2, 5, 8, super::VECTOR, 2, 6, 0, 9, 0, 2];
        assert_eq!(q, words.iter().flat_map(|w: &u32| w.to_le_bytes()).collect::<Vec<u8>>());
    }

    #[test]
    fn forward_falls_back_only_when_refused() {
        let ok = |code, m: &str| super::can_resend_as_text(&super::RpcError { code, message: m.into() });
        assert!(ok(501, "OTHER") && ok(400, "MESSAGE_ID_INVALID"));
        assert!(!ok(-1, "hết giờ") && !ok(400, "CHAT_FORWARDS_RESTRICTED") && !ok(420, "FLOOD_WAIT_5") && !ok(401, "AUTH_KEY_INVALID"));
    }

    #[test]
    fn read_participants_any_element_size() {
        let vector = |words: &[u32], n: u32| -> Vec<u8> {
            [super::VECTOR, n].iter().chain(words).flat_map(|w| w.to_le_bytes()).collect()
        };
        assert_eq!(super::read_participants(&vector(&[7, 9], 2)), Some(vec![(7, 0), (9, 0)]));
        assert_eq!(super::read_participants(&vector(&[7, 0, 9, 0], 2)), Some(vec![(7, 0), (9, 0)])); // long
        assert_eq!(super::read_participants(&vector(&[7, 1766000000], 1)), Some(vec![(7, 1766000000)]));
        assert_eq!(super::read_participants(&vector(&[0xabc, 7, 1766000000], 1)), Some(vec![(7, 1766000000)]));
        assert_eq!(super::read_participants(&vector(&[], 0)), Some(vec![]));
        assert_eq!(super::read_participants(&vector(&[1, 2, 3], 2)), None);
        assert_eq!(super::read_participants(&[1, 2, 3]), None);
    }

    #[test]
    fn read_receipts_reach_gui() {
        use serde_json::json;
        let l = super::Lotus::for_test();
        l.on_single_update(&json!({"_": "updateReadHistoryOutbox", "peer": {"_": "peerChat", "chat_id": 7}, "max_id": 14, "pts": 1, "pts_count": 1}));
        l.on_single_update(&json!({"_": "updateReadChannelOutbox", "channel_id": 8, "max_id": 3}));
        assert_eq!(l.read_state("-7").unwrap(), json!({ "supported": true, "maxId": 14 }));
        assert_eq!(l.read_state("-1008").unwrap()["maxId"], 3);
    }

    #[test]
    fn pinned_ids_from_full_info() {
        use serde_json::json;
        let pin = |id: i64| json!({ "_": "multiplePinnedMessage", "id": id, "date_pin": 1 });
        assert_eq!(super::pinned_ids(&json!({ "multiple_pinned_message": pin(5), "pinned_msg_id": 8 })), vec![8, 5]);
        assert_eq!(super::pinned_ids(&json!({ "multiple_pinned_message_list": [pin(3), pin(5)], "pinned_msg_id": 5 })), vec![5, 3]);
        assert!(super::pinned_ids(&json!({ "id": 1 })).is_empty());
        assert!(super::is_pin_action("messageActionPinMessageLayer139") && super::is_pin_action("messageActionUnpinnedMessage"));
        assert!(!super::is_pin_action("messageActionChatCreate"));
        assert_eq!((super::pin_type(0, true, false), super::pin_type(1, true, false), super::pin_type(2, true, false)), (3, 8, 15));
        assert_eq!((super::pin_type(0, false, false), super::pin_type(2, false, false), super::pin_type(1, false, true)), (4, 11, 12));
        let pin = |id: i64, ty: i64| json!({ "_": "multiplePinnedMessage", "id": id, "type": ty });
        let raw = json!([{ "id": 5, "extend": { "multiple_pinned_message": [pin(5, 8), pin(5, 17)] } }, { "id": 6, "extend": { "multiple_pinned_message": [pin(6, 3)] } }]);
        assert_eq!((super::pinned_only_me(&raw, 5), super::pinned_only_me(&raw, 6), super::pinned_only_me(&raw, 7)), (Some(true), Some(false), None));
    }

    #[test]
    fn gif_names_follow_source() {
        use serde_json::json;
        let name = |u: &str| super::gif_item(u, &json!(1), &json!(2))["name"].clone();
        assert_eq!(name("http://127.0.0.1:3004/media/doc/7/a.MP4"), "animation.mp4");
        assert_eq!(name("https://cdn.example/g/200.gif?x=.mp4"), "animation.gif");
        assert_eq!(name("https://cdn.example/abc"), "animation.gif");
    }

    #[test]
    fn count_login_data_is_one_utf16_unit() {
        assert_eq!(super::count_login_data(816_008), "\u{7388}".as_bytes()); // 0xC7388 → U+7388
        assert_eq!(super::count_login_data(0x41), b"A");
        assert_eq!(super::count_login_data(0x1_d800), b"?");
    }

    #[test]
    fn pin_events_update_the_remembered_list() {
        use serde_json::json;
        let l = super::Lotus::for_test();
        let ids = |conv: &str| -> Option<Vec<(i64, bool)>> {
            l.cache.lock().unwrap().pin_lists.get(conv).map(|v| v.iter().map(|j| (super::i64v(&j["msgId"]), j["pinOnlyMe"] == true)).collect())
        };
        let seed = |conv: &str| {
            let list = vec![json!({ "msgId": "9", "pinOnlyMe": true }), json!({ "msgId": "5", "pinOnlyMe": false })];
            l.cache.lock().unwrap().pin_lists.insert(conv.to_string(), list);
        };
        seed("7");
        // Gỡ ghim chung của tin đang ghim riêng → tin ở lại; gỡ đúng loại → tin rời danh sách.
        l.apply_pin_event("7", 9, false, 4);
        assert_eq!(ids("7"), Some(vec![(9, true), (5, false)]));
        l.apply_pin_event("7", 9, false, 2);
        l.on_single_update(&json!({ "_": "updatePinnedMessages", "pinned": false, "peer": { "_": "peerUser", "user_id": 7 },
            "multiple_pinned_message_list": [{ "_": "multiplePinnedMessage", "id": 5, "type": 3 }] }));
        assert_eq!(ids("7"), Some(vec![]));
        // Tin mới được ghim ở thiết bị khác chưa có trong danh sách → bỏ bản nhớ để hỏi lại máy chủ.
        l.apply_pin_event("7", 12, true, 3);
        assert_eq!(ids("7"), None);
        // Tin bị xoá: id của chat riêng / nhóm thường không đụng tới siêu nhóm.
        seed("7");
        seed("-1005");
        l.on_single_update(&json!({ "_": "updateDeleteMessages", "messages": [5] }));
        assert_eq!((ids("7"), ids("-1005")), (Some(vec![(9, true)]), Some(vec![(9, true), (5, false)])));
        l.on_single_update(&json!({ "_": "updateDeleteChannelMessages", "channel_id": 5, "messages": [9] }));
        assert_eq!(ids("-1005"), Some(vec![(5, false)]));
    }

    #[test]
    fn b64url_keeps_padding() {
        assert_eq!(super::b64url(b"a"), "YQ==");
        assert_eq!(super::b64url(b"ab"), "YWI=");
        assert_eq!(super::b64url(b"abc"), "YWJj");
        assert_eq!(super::b64url(&[0xfb, 0xff]), "-_8=");
    }
}

/// Bản rút gọn của một giá trị TL để ghi log: giữ tên constructor, tên trường và số; mọi chuỗi
/// (tên, số điện thoại, access_hash, token, session id…) chỉ còn độ dài.
fn redact(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(format!("<{} ký tự>", s.chars().count())),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), if k == "_" { x.clone() } else { redact(x) })).collect())
        }
        other => other.clone(),
    }
}

/// "updates[updateLoginToken, updateNewMessage]" — tên bản tin + các update bên trong.
fn update_names(v: &Value) -> String {
    let top = v["_"].as_str().unwrap_or("?");
    let inner: Vec<&str> = match (v["updates"].as_array(), v["update"]["_"].as_str()) {
        (Some(a), _) => a.iter().map(|u| u["_"].as_str().unwrap_or("?")).collect(),
        (None, Some(u)) => vec![u],
        _ => Vec::new(),
    };
    if inner.is_empty() { top.to_string() } else { format!("{top}[{}]", inner.join(", ")) }
}

fn i64v(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

/// URL avatar từ `user.photo` / `chat.photo`. Lotus đưa ảnh lên CDN riêng: userProfilePhotoCDN /
/// chatPhotoCdn mang sẵn `link_cdn` https. Kiểu cũ (userProfilePhoto/chatPhoto với FileLocation, phải
/// tải qua upload.getFile) chưa hỗ trợ → "" để GUI hiện chữ cái đầu.
fn photo_url(p: &Value) -> String {
    match p["_"].as_str() {
        Some("userProfilePhotoCDN" | "chatPhotoCdn") => {
            p["link_cdn"].as_str().filter(|l| l.starts_with("http")).unwrap_or("").to_string()
        }
        _ => String::new(),
    }
}

fn dc_addr(dc: i32) -> String {
    let (_, ip, port) = BUILT_IN_DCS.iter().find(|d| d.0 as i32 == dc).copied().unwrap_or(BUILT_IN_DCS[0]);
    format!("{ip}:{port}")
}

impl Lotus {
    /// Đối tượng rỗng: không đọc phiên đã lưu, không mạng, không luồng nền.
    #[cfg(test)]
    fn for_test() -> Arc<Lotus> {
        Self::empty()
    }

    fn empty() -> Arc<Lotus> {
        Arc::new_cyclic(|this| Lotus {
            this: this.clone(),
            client: Mutex::new(None),
            dc: Mutex::new(MAIN_DC),
            me: Mutex::new(None),
            cache: Mutex::new(Cache::default()),
            subscribers: Mutex::new(Vec::new()),
            login_signal: Arc::new((Mutex::new(0), Condvar::new())),
            login_diag: AtomicBool::new(false),
            restoring: AtomicBool::new(false),
            connect_flight: Mutex::new(()),
            search_gate: Mutex::new(0),
            pin_fetch_gate: Mutex::new(()),
            conv_flight: Mutex::new(()),
            lota_wait: Mutex::new(None),
            lota_flight: Mutex::new(()),
            part_size: AtomicU64::new(upload::SINGLE_MAX),
        })
    }

    pub fn new() -> Arc<Lotus> {
        let lotus = Self::empty();
        lotus.spawn_unread_loop();
        // Có phiên cũ → kiểm tra còn hiệu lực (ở nền, không chặn việc mở cổng HTTP).
        let l = lotus.clone();
        lotus.restoring.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            l.restore();
            l.restoring.store(false, Ordering::SeqCst);
        });
        lotus
    }

    // ---- phiên ----

    /// Đăng nhập lại bằng phiên đã lưu. Mạng / máy chủ chập chờn → thử tới khi được; chỉ 401 mới là phiên hỏng thật.
    fn restore(&self) {
        let Some((dc, key)) = self.load_session() else { return };
        *self.dc.lock().unwrap() = dc;
        let mut wait = 2;
        loop {
            // Đã có kết nối (kể cả rớt) → `client()` tự nối lại bằng đúng khoá đó.
            let ready = {
                let _one = self.connect_flight.lock().unwrap();
                let connected = self.client.lock().unwrap().is_some();
                if connected { Ok(()) } else { self.connect(dc, Some(key)).map(|_| ()) }
            };
            match ready.and_then(|()| self.fetch_me()) {
                Ok(_) => {
                    eprintln!("lotus: đã đăng nhập (phiên đã lưu)");
                    return self.start_updates();
                }
                Err(e) if e.code == 401 => {
                    // Khoá vĩnh viễn hỏng (vd đăng nhập dở) → bỏ, lần quét QR tới tạo khoá mới.
                    eprintln!("lotus: phiên đã lưu không dùng được ({e}) — cần quét QR lại");
                    if let Some(c) = self.client.lock().unwrap().take() {
                        c.close();
                    }
                    let _ = std::fs::remove_file(session_path());
                    return;
                }
                Err(e) => eprintln!("lotus: chưa đăng nhập lại được ({e}) → thử lại sau {wait}s"),
            }
            std::thread::sleep(Duration::from_secs(wait));
            wait = (wait * 2).min(30);
            if self.logged_in() {
                return; // người dùng vừa quét QR
            }
        }
    }

    fn load_session(&self) -> Option<(i32, [u8; 256])> {
        // Tệp phiên được mã hoá bằng khoá trong kho khoá của hệ điều hành; tệp chưa mã hoá của bản cũ → mã hoá lại ngay.
        let (txt, plain) = match zacord_keystore::read_sealed_file(&session_path(), SESSION_PURPOSE) {
            Ok(found) => found?,
            Err(e) => {
                eprintln!("lotus: không đọc được phiên đã lưu ({e}) — cần quét QR lại");
                return None;
            }
        };
        let v: Value = serde_json::from_str(&txt).ok()?;
        if plain {
            match zacord_keystore::write_sealed_file(&session_path(), SESSION_PURPOSE, &txt) {
                Ok(()) => eprintln!("lotus: đã mã hoá tệp phiên"),
                Err(e) => eprintln!("lotus: chưa mã hoá được tệp phiên: {e}"),
            }
        }
        let key = unhex(v["authKey"].as_str()?)?;
        let dc = v["dc"].as_i64().unwrap_or(MAIN_DC as i64) as i32;
        Some((dc, key.get(..256)?.try_into().ok()?))
    }

    fn save_session(&self, client: &Client) {
        let path = session_path();
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let body = json!({ "dc": client.dc, "authKey": hex(&client.perm_key) }).to_string();
        if let Err(e) = zacord_keystore::write_sealed_file(&path, SESSION_PURPOSE, &body) {
            eprintln!("lotus: không lưu được phiên: {e}");
        }
    }

    fn connect(&self, dc: i32, key: Option<[u8; 256]>) -> Result<Arc<Client>, RpcError> {
        let (client, updates) = Client::connect(dc, &dc_addr(dc), key)?;
        // Như Lotus.exe (tdesktop): RPC đầu tiên của kết nối là help.getConfig — chính nó mang
        // invokeWithLayer(initConnection…) để máy chủ ghi thông tin thiết bị TRƯỚC khi có
        // auth.exportLoginToken. (Thử 2026-12-02: bọc initConnection quanh exportLoginToken thì quét QR
        // xong phiên bị 401 AUTH_KEY_INVALID.)
        match client.invoke_raw(&Writer::new(0xc4f9186b).finish()) {
            Ok(r) => match super::tl::decode(&r) {
                Ok(c) => {
                    let dcs: Vec<String> = c["dc_options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|d| format!("{}={}:{}", d["id"], d["ip_address"].as_str().unwrap_or("?"), d["port"]))
                        .collect();
                    let part = i64v(&c["max_size_for_single_upload_other"]);
                    if part > 0 {
                        self.part_size.store(part as u64, Ordering::Relaxed);
                    }
                    eprintln!(
                        "lotus: help.getConfig OK — this_dc={} pfs_enabled={} cỡ phần tải lên={part} (di động {}, ảnh ≤ {}, tệp ≤ {}) dc: {}",
                        c["this_dc"], c["pfs_enabled"] == true, c["max_size_for_single_upload_mobile"], c["max_size_image"], c["max_size_file"], dcs.join(" ")
                    );
                }
                Err(e) => eprintln!("lotus: help.getConfig OK ({} byte, không giải mã được: {e})", r.len()),
            },
            Err(e) => eprintln!("lotus: help.getConfig lỗi: {e}"),
        }
        if let Some(old) = self.client.lock().unwrap().replace(client.clone()) {
            old.close();
        }
        *self.dc.lock().unwrap() = dc;
        self.save_session(&client);
        self.spawn_update_loop(updates);
        Ok(client)
    }

    /// Client đang dùng; rớt kết nối thì nối lại bằng auth key cũ; chưa có thì tạo mới.
    fn client(&self) -> Result<Arc<Client>, RpcError> {
        let one = self.connect_flight.lock().unwrap();
        let current = self.client.lock().unwrap().clone();
        match current {
            Some(c) if c.is_alive() => Ok(c),
            Some(c) => {
                let dc = c.dc;
                let c = self.connect(dc, Some(c.perm_key))?;
                drop(one); // `call` bên dưới lại vào hàm này
                if self.me.lock().unwrap().is_some() {
                    let _ = self.call(&Writer::new(0xedd4882a).finish()); // updates.getState → máy chủ đẩy update lại
                }
                Ok(c)
            }
            // Phiên đã lưu còn đang được nối lại: tạo khoá mới lúc này sẽ ghi đè mất phiên đó.
            None if self.restoring.load(Ordering::SeqCst) => {
                Err(RpcError { code: -1, message: "đang kết nối tới Lotus Chat, thử lại sau ít giây".into() })
            }
            None => {
                let dc = *self.dc.lock().unwrap(); // nhả khoá trước khi connect() khoá lại
                self.connect(dc, None)
            }
        }
    }

    fn call(&self, q: &[u8]) -> Result<Value, RpcError> {
        self.client()?.invoke(q)
    }

    /// Đăng xuất: báo máy chủ huỷ khoá phiên (auth.logOut, cố gắng), đóng kết nối, xoá phiên đã lưu và
    /// cắt mọi luồng SSE đang mở. Lần đăng nhập sau phải quét QR lại.
    pub fn logout(&self) {
        if self.logged_in() {
            if let Err(e) = self.call(&Writer::new(0x5717da40).finish()) {
                eprintln!("lotus: auth.logOut lỗi (bỏ qua, vẫn xoá phiên ở máy): {e}");
            }
        }
        *self.me.lock().unwrap() = None;
        *self.cache.lock().unwrap() = Cache::default();
        if let Some(c) = self.client.lock().unwrap().take() {
            c.close();
        }
        let _ = std::fs::remove_file(session_path());
        self.subscribers.lock().unwrap().clear();
        eprintln!("lotus: đã đăng xuất");
    }

    pub fn logged_in(&self) -> bool {
        self.me.lock().unwrap().is_some()
    }

    fn my_id(&self) -> i64 {
        self.me.lock().unwrap().as_ref().map(|u| i64v(&u["id"])).unwrap_or(0)
    }

    fn fetch_me(&self) -> Result<Value, RpcError> {
        let mut w = Writer::new(0x0d91a548); // users.getUsers(Vector<InputUser>)
        w.u32(super::tl::VECTOR).i32(1).u32(INPUT_USER_SELF);
        let v = self.call(&w.0)?;
        let me = v.as_array().and_then(|a| a.first()).cloned().filter(|u| u["_"] == "user");
        let me = me.ok_or_else(|| RpcError { code: 401, message: "chưa đăng nhập".into() })?;
        self.ingest_users(std::slice::from_ref(&me));
        *self.me.lock().unwrap() = Some(me.clone());
        Ok(me)
    }

    fn start_updates(&self) {
        if let Err(e) = self.call(&Writer::new(0xedd4882a).finish()) {
            eprintln!("lotus: updates.getState lỗi: {e}");
        }
    }

    // ---- bộ nhớ đệm user / chat ----

    fn ingest_users(&self, users: &[Value]) {
        let mut c = self.cache.lock().unwrap();
        for u in users {
            let id = i64v(&u["id"]);
            // bản "min" thiếu access_hash → giữ access_hash cũ
            let mut u = u.clone();
            // Bản rút gọn không mang cờ danh bạ → giữ cờ đã biết, không thì bạn bè thành "Người lạ".
            if u["min"] == true {
                for k in ["contact", "mutual_contact"] {
                    if let Some(v) = c.users.get(&id).and_then(|o| o.get(k)).cloned() {
                        u[k] = v;
                    }
                }
            }
            if u.get("access_hash").is_none() {
                if let Some(old) = c.users.get(&id).and_then(|o| o.get("access_hash")).cloned() {
                    u["access_hash"] = old;
                }
            }
            // Không phải lệnh nào cũng trả kèm ảnh (vd danh bạ) → đã biết ảnh thì giữ, chỉ thay khi có ảnh mới. Đổi lại,
            // ai gỡ hẳn ảnh đại diện thì ảnh cũ còn hiện tới lần chạy sau.
            if photo_url(&u["photo"]).is_empty() {
                if let Some(old) = c.users.get(&id).map(|o| &o["photo"]).filter(|p| !photo_url(p).is_empty()).cloned() {
                    u["photo"] = old;
                }
            }
            c.users.insert(id, u);
        }
    }

    fn ingest_chats(&self, chats: &[Value]) {
        let mut c = self.cache.lock().unwrap();
        for ch in chats {
            // Bản rút gọn (min) thiếu cờ thành viên và access_hash → không đè bản đầy đủ.
            if ch["min"] == true && c.chats.contains_key(&i64v(&ch["id"])) {
                continue;
            }
            c.chats.insert(i64v(&ch["id"]), ch.clone());
        }
    }

    fn ingest(&self, v: &Value) {
        if let Some(u) = v["users"].as_array() {
            self.ingest_users(u);
        }
        if let Some(c) = v["chats"].as_array() {
            self.ingest_chats(c);
        }
    }

    fn user_name(&self, id: i64) -> String {
        let c = self.cache.lock().unwrap();
        let Some(u) = c.users.get(&id) else { return format!("Người dùng {id}") };
        if u["deleted"] == true || u["_"] == "userEmpty" {
            return "Tài khoản đã xóa".into();
        }
        let full = [u["first_name"].as_str(), u["last_name"].as_str()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !full.is_empty() {
            return full;
        }
        u["raw_full_name"].as_str().or(u["username"].as_str()).map(str::to_string).unwrap_or_else(|| format!("Người dùng {id}"))
    }

    fn conv_name(&self, conv: &str) -> String {
        match parse_conv(conv) {
            Some(ConvRef::User(id)) => self.user_name(id),
            Some(ConvRef::Chat(id)) | Some(ConvRef::Channel(id)) => self
                .cache
                .lock()
                .unwrap()
                .chats
                .get(&id)
                .and_then(|c| c["title"].as_str())
                .unwrap_or(conv)
                .to_string(),
            None => conv.to_string(),
        }
    }

    fn user_avatar(&self, id: i64) -> String {
        self.cache.lock().unwrap().users.get(&id).map(|u| photo_url(&u["photo"])).unwrap_or_default()
    }

    fn conv_avatar(&self, conv: &str) -> String {
        match parse_conv(conv) {
            Some(ConvRef::User(id)) => self.user_avatar(id),
            Some(ConvRef::Chat(id)) | Some(ConvRef::Channel(id)) => {
                self.cache.lock().unwrap().chats.get(&id).map(|c| photo_url(&c["photo"])).unwrap_or_default()
            }
            None => String::new(),
        }
    }

    fn peer(&self, conv: &str) -> Option<Peer> {
        let c = self.cache.lock().unwrap();
        Some(match parse_conv(conv)? {
            ConvRef::User(id) => Peer::User { id, hash: c.users.get(&id).map(|u| i64v(&u["access_hash"])).unwrap_or(0) },
            ConvRef::Chat(id) => Peer::Chat { id },
            ConvRef::Channel(id) => {
                let ch = c.chats.get(&id)?;
                Peer::Channel {
                    id,
                    hash: i64v(&ch["access_hash"]),
                    ty: ch["type"].as_i64().unwrap_or(0) as i32,
                    board: String::new(),
                }
            }
        })
    }

    fn write_input_peer(&self, w: &mut Writer, p: &Peer) {
        match p {
            Peer::User { id, .. } if *id == self.my_id() => {
                w.u32(INPUT_PEER_SELF);
            }
            Peer::User { id, hash } => {
                w.u32(INPUT_PEER_USER).i32(*id as i32).i64(*hash);
            }
            Peer::Chat { id } => {
                w.u32(INPUT_PEER_CHAT).i32(*id as i32);
            }
            Peer::Channel { id, hash, ty, board } => {
                // Lotus thêm type:int board:string tab:int vào inputPeerChannel
                w.u32(INPUT_PEER_CHANNEL).i32(*id as i32).i64(*hash).i32(*ty).string(board).i32(0);
            }
        }
    }

    // ---- tin nhắn → JSON của GUI ----

    fn conv_of_message(&self, m: &Value) -> Option<(String, bool)> {
        let to = &m["to_id"];
        let out = m["out"].as_bool().unwrap_or(false);
        Some(match to["_"].as_str()? {
            "peerUser" => {
                let other = if out { i64v(&to["user_id"]) } else { m.get("from_id").map(i64v).unwrap_or(i64v(&to["user_id"])) };
                (other.to_string(), false)
            }
            "peerChat" => (format!("-{}", i64v(&to["chat_id"])), true),
            "peerChannel" => (format!("-100{}", i64v(&to["channel_id"])), true),
            _ => return None,
        })
    }

    fn message_json(&self, m: &Value) -> Option<Value> {
        let (conv, group) = self.conv_of_message(m)?;
        let out = m["out"].as_bool().unwrap_or(false);
        let from = if out {
            self.my_id()
        } else {
            m.get("from_id").map(i64v).filter(|&x| x != 0).unwrap_or_else(|| conv.parse().unwrap_or(0))
        };
        let (ty, content) = match m["_"].as_str()? {
            // Sticker: link nằm ở bộ sticker, không nằm trong tin.
            "message" => match self.cache.lock().unwrap().sticker_links.get(&i64v(&m["media"]["document"]["id"])) {
                Some(links) => sticker_content(links),
                None => media_content(&m["media"], m["message"].as_str().unwrap_or(""), i64v(&m["id"]), &m["grouped_id"]),
            },
            "messageService" => self.service_content(&m["action"], from, &conv),
            _ => return None,
        };
        let id = i64v(&m["id"]);
        let ids = id.to_string();
        // Nhớ tóm tắt để tin trả lời sau này dựng được khối trích dẫn.
        self.cache.lock().unwrap().msg_summary.insert(format!("{conv}:{id}"), (summary_of(&ty, &content), from));
        let mut o = json!({
            "convId": conv, "threadType": if group { 1 } else { 0 },
            "msgId": ids, "cliMsgId": ids, "fromId": from.to_string(),
            "type": ty, "content": content, "ts": i64v(&m["date"]) * 1000,
            "name": self.user_name(from), "avatar": self.user_avatar(from),
            "reactions": self.reactions_json(&m["extend"]["reactions"]),
        });
        let mentions = mentions_json(m["message"].as_str().unwrap_or(""), &m["entities"]);
        if !mentions.is_empty() {
            o["mentions"] = json!(mentions);
        }
        let links = links_json(m["message"].as_str().unwrap_or(""), &m["entities"]);
        if !links.is_empty() {
            o["links"] = json!(links);
        }
        // Trả lời tin khác → khối trích dẫn theo định dạng GUI (globalMsgId/cliMsgId/msg/ownerId).
        let reply = i64v(&m["reply_to_msg_id"]);
        if reply > 0 {
            let (msg, owner) = self
                .cache
                .lock()
                .unwrap()
                .msg_summary
                .get(&format!("{conv}:{reply}"))
                .cloned()
                .unwrap_or_else(|| ("Tin nhắn".into(), 0));
            o["quote"] = json!({
                "globalMsgId": reply.to_string(), "cliMsgId": reply.to_string(), "msg": msg,
                "ownerId": owner.to_string(), "fromD": if owner != 0 { self.user_name(owner) } else { String::new() },
            });
        }
        // Tin chuyển tiếp → ghi nguồn (GUI hiện như dòng phụ dưới tên người gửi nếu hỗ trợ).
        if m["fwd_from"].is_object() {
            let fwd = &m["fwd_from"];
            let name = fwd["from_name"]
                .as_str()
                .map(str::to_string)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| self.user_name(i64v(&fwd["from_id"])));
            o["forwardFrom"] = json!(name);
        }
        if i64v(&m["edit_date"]) > 0 {
            o["edited"] = json!(true);
        }
        Some(o)
    }

    /// `messageReactions` → danh sách cảm xúc theo định dạng GUI ({icon, count, mine, users, names}).
    /// `icon` dùng mã cảm xúc Zalo khi có tương đương (GUI vẽ + bật/tắt theo mã), không thì emoji.
    fn reactions_json(&self, r: &Value) -> Value {
        let my = self.my_id();
        let recent = r["recent_reactions"].as_array().map(Vec::as_slice).unwrap_or_default();
        let out: Vec<Value> = r["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|rc| {
                let kind = rc["reaction"]["_"].as_str()?;
                let icon = reaction_code(kind);
                let mut users: Vec<i64> = recent
                    .iter()
                    .filter(|p| p["reaction"]["_"].as_str() == Some(kind))
                    .map(|p| i64v(&p["peer_id"]["user_id"]))
                    .filter(|&u| u != 0)
                    .collect();
                let mine = rc["chosen"].as_bool().unwrap_or(false) || users.contains(&my);
                users.retain(|&u| u != my);
                if mine {
                    users.insert(0, my);
                }
                let names: Vec<String> =
                    users.iter().map(|&u| if u == my { "Bạn".to_string() } else { self.user_name(u) }).collect();
                Some(json!({
                    "icon": icon, "count": rc["count"].as_i64().unwrap_or(1).max(1), "mine": mine,
                    "users": users.iter().map(|u| u.to_string()).collect::<Vec<_>>(), "names": names,
                }))
            })
            .collect();
        json!(out)
    }

    /// Danh bạ (contacts.getContacts) → [{userId, displayName, avatar, phone}].
    /// `wait`: máy chủ báo FLOOD_WAIT thì chờ rồi thử lại; không thì trả lỗi ngay.
    fn contacts(&self, wait: bool) -> Result<Value, RpcError> {
        // Danh bạ dài: máy chủ trả từng trang (contacts.contactsSlice) → lấy tiếp tới khi hết người mới.
        let (mut ids, mut seen) = (Vec::new(), HashSet::new());
        let mut offset = 0;
        let mut complete = true;
        for _ in 0..20 {
            let mut w = Writer::new(0xa630f6fb);
            w.i32(0).i32(0).i32(offset).i32(1000);
            let res = match if wait { self.call_retry(&w.0) } else { self.call(&w.0) } {
                Ok(v) => v,
                Err(e) if ids.is_empty() => return Err(e),
                Err(e) => {
                    eprintln!("lotus: danh bạ trang sau lỗi: {e}");
                    complete = false;
                    break;
                }
            };
            self.ingest(&res);
            let page: Vec<i64> = res["contacts"].as_array().into_iter().flatten().map(|c| i64v(&c["user_id"])).collect();
            offset += page.len() as i32;
            let before = ids.len();
            ids.extend(page.into_iter().filter(|&id| seen.insert(id)));
            if res["_"] != "contacts.contactsSlice" || ids.len() == before {
                break;
            }
        }
        {
            let mut c = self.cache.lock().unwrap();
            // Lấy thiếu trang → chỉ thêm, không coi người vắng mặt là đã rời danh bạ.
            if complete {
                c.contacts.clear();
            }
            c.contacts.extend(&ids);
        }
        let list: Vec<Value> = ids
            .into_iter()
            .filter(|&id| id != 0 && id != self.my_id())
            .map(|id| {
                let p = self.profile(id);
                json!({ "userId": p["userId"], "displayName": p["displayName"], "avatar": p["avatar"], "phone": p["phoneNumber"] })
            })
            .collect();
        Ok(json!({ "contacts": list }))
    }

    fn chat_id_of(conv: &str) -> Result<i32, RpcError> {
        match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => Ok(id as i32),
            _ => Err(RpcError { code: 400, message: "chỉ hỗ trợ nhóm thường / convo".into() }),
        }
    }

    /// Thêm thành viên (messages.addChatUser, từng người).
    fn add_chat_users(&self, conv: &str, users: &[i64]) -> Result<Value, RpcError> {
        let chat = Self::chat_id_of(conv)?;
        let mut errors = Vec::new();
        for &uid in users {
            let hash = self.cache.lock().unwrap().users.get(&uid).map(|u| i64v(&u["access_hash"])).unwrap_or(0);
            let mut w = Writer::new(0xf9a0aa09);
            w.i32(chat).u32(0xd8292816).i32(uid as i32).i64(hash).i32(100);
            match self.call(&w.0) {
                Ok(res) => self.on_update(&res),
                Err(e) => errors.push(format!("{}: {}", self.user_name(uid), e.message)),
            }
        }
        if errors.len() == users.len() && !users.is_empty() {
            return Err(RpcError { code: 400, message: errors.join("; ") });
        }
        Ok(json!({ "ok": true, "errors": errors }))
    }

    /// Tạo nhóm thường (messages.createChat). Cùng khuôn trả về với zca-server.
    fn create_group(&self, title: &str, users: &[i64]) -> Result<Value, RpcError> {
        let title = title.trim();
        if title.is_empty() || users.is_empty() {
            return Err(RpcError { code: 400, message: "Cần tên nhóm và ít nhất một thành viên.".into() });
        }
        let people: Vec<(i64, i64)> = {
            let c = self.cache.lock().unwrap();
            users.iter().map(|&u| (u, c.users.get(&u).map(|x| i64v(&x["access_hash"])).unwrap_or(0))).collect()
        };
        let res = self.call(&create_chat_query(title, &people))?;
        // Bản mới bọc trong messages.invitedUsers { updates, … }, bản thường trả thẳng Updates.
        let updates = if res["updates"].is_object() { &res["updates"] } else { &res };
        let conv = updates["chats"].as_array().into_iter().flatten().find_map(|c| match c["_"].as_str()? {
            "chat" => Some(format!("-{}", i64v(&c["id"]))),
            "channel" => Some(format!("-100{}", i64v(&c["id"]))),
            _ => None,
        });
        {
            // Danh sách hội thoại đã đổi → lượt sau lấy lại từ đầu.
            let mut c = self.cache.lock().unwrap();
            c.conv_at = 0;
            c.full_at = 0;
        }
        self.on_update(updates);
        let conv = conv.ok_or_else(|| RpcError { code: 500, message: "máy chủ không trả nhóm vừa tạo".into() })?;
        Ok(json!({ "success": true, "data": { "groupId": conv, "errorMembers": [] } }))
    }

    /// Rời nhóm / convo (messages.deleteChatUser với chính mình; siêu nhóm: channels.leaveChannel).
    /// Lotus KHÔNG có kiểu rời im lặng: RPC không có cờ nào, máy chủ tự đăng "… đã rời nhóm".
    fn leave_group(&self, conv: &str) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        // App Lotus bắt trưởng nhóm chuyển quyền trước khi rời; tránh để nhóm / siêu nhóm mất chủ.
        if let Peer::Chat { id } | Peer::Channel { id, .. } = &peer {
            let owner = self.cache.lock().unwrap().chats.get(id).is_some_and(|c| c["creator"] == true);
            if owner && !self.is_convo(conv) {
                let message = "bạn đang là trưởng nhóm — hãy chuyển quyền cho người khác trong app Lotus trước khi rời".into();
                return Err(RpcError { code: 400, message });
            }
        }
        let w = match &peer {
            Peer::Chat { id } => {
                let mut w = Writer::new(0xe0611f16);
                w.i32(*id as i32).u32(INPUT_USER_SELF);
                w
            }
            Peer::Channel { id, hash, ty, board } => {
                // channels.leaveChannel channel:InputChannel — không có trường nào sau inputChannel.
                let mut w = Writer::new(0xf836aa95);
                w.u32(INPUT_CHANNEL).i32(*id as i32).i64(*hash).i32(*ty).string(board);
                w
            }
            Peer::User { .. } => return Err(RpcError { code: 400, message: "không phải là nhóm".into() }),
        };
        let res = self.call(&w.0)?;
        {
            // Danh sách hội thoại đã đổi → lượt sau lấy lại từ đầu, bỏ số chưa đọc của nhóm này.
            let mut c = self.cache.lock().unwrap();
            c.conv_at = 0;
            c.full_at = 0;
            c.unread.remove(conv);
            c.unread_dirty.remove(conv);
        }
        self.on_update(&res);
        Ok(json!({ "ok": true }))
    }

    /// Đổi tên nhóm / convo (messages.editChatTitle).
    fn edit_chat_title(&self, conv: &str, title: &str) -> Result<Value, RpcError> {
        let chat = Self::chat_id_of(conv)?;
        let mut w = Writer::new(0xdc452855);
        w.i32(chat).string(title);
        let res = self.call(&w.0)?;
        if let Some(ch) = self.cache.lock().unwrap().chats.get_mut(&(chat as i64)) {
            ch["title"] = json!(title);
        }
        self.on_update(&res);
        Ok(json!({ "ok": true }))
    }

    /// Ghim / bỏ ghim hội thoại trên Lotus (messages.toggleDialogPin) — đồng bộ với app Lotus.
    fn toggle_pin(&self, conv: &str, pin: bool) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let mut w = Writer::new(0xa731e257);
        w.i32(if pin { 1 } else { 0 }).u32(0xfcaafeb7);
        self.write_input_peer(&mut w, &peer);
        self.call(&w.0)?;
        let mut c = self.cache.lock().unwrap();
        c.pinned.retain(|x| x != conv);
        if pin {
            c.pinned.insert(0, conv.to_string());
        }
        c.conv_at = 0;
        Ok(json!({ "ok": true }))
    }

    /// Ghim / bỏ ghim một TIN trong hội thoại — messages.multiplePinnedMessageLayer139, đúng như app Lotus gọi
    /// (`ApiWrap::updatePinnedMessage`): flags 0 = pin, 1 = id, 2 = pin_type; `pin_type` BẮT BUỘC, xem `pin_type`.
    /// Ghim: cho mọi người hoặc riêng cho tôi (`only_me`). Bỏ ghim: theo loại ghim đang có trên tin (tin tôi tự ghim
    /// riêng thì gỡ ghim riêng đó).
    fn pin_message(&self, conv: &str, msg_id: i64, pin: bool, only_me: bool) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        if msg_id <= 0 {
            return Err(RpcError { code: 400, message: "Thiếu msgId của tin cần ghim.".into() });
        }
        let kind = match &peer {
            Peer::User { .. } => 0,
            Peer::Chat { .. } => 1,
            Peer::Channel { .. } => 2,
        };
        let send = |ty: i32| {
            let mut w = Writer::new(0x0b8d2b46);
            w.i32(if pin { 0b111 } else { 0b110 });
            self.write_input_peer(&mut w, &peer);
            w.i32(msg_id as i32).i32(ty);
            self.call_retry(&w.0)
        };
        let res = if pin {
            send(pin_type(kind, true, only_me))?
        } else {
            // Loại ghim đang có trên tin; không đọc được → coi là ghim chung, máy chủ từ chối thì thử gỡ ghim riêng.
            // Danh sách tin ghim đang nhớ đã ghi loại ghim của tin → khỏi hỏi máy chủ.
            let cached = {
                let c = self.cache.lock().unwrap();
                c.pin_lists.get(conv).and_then(|l| l.iter().find(|j| i64v(&j["msgId"]) == msg_id)).map(|j| j["pinOnlyMe"] == true)
            };
            let only_me = match cached {
                Some(only_me) => Ok(Some(only_me)),
                None => self.messages_by_id(conv, &[msg_id]).map(|raw| pinned_only_me(&json!(raw), msg_id)),
            };
            match only_me {
                Ok(Some(only_me)) => send(pin_type(kind, false, only_me))?,
                _ => match send(pin_type(kind, false, false)) {
                    Ok(res) => res,
                    Err(e) => {
                        eprintln!("lotus: bỏ ghim chung lỗi: {e} → thử bỏ ghim riêng");
                        send(pin_type(kind, false, true))?
                    }
                },
            }
        };
        dump_raw("pin", &res);
        // Tự cập nhật danh sách tin ghim đang nhớ để GUI thấy ngay, khỏi hỏi lại máy chủ (chậm, hay FLOOD_WAIT).
        let known = self.cache.lock().unwrap().pin_lists.get(conv).cloned();
        let updated = known.and_then(|mut list| {
            list.retain(|j| i64v(&j["msgId"]) != msg_id);
            if pin {
                let raw = self.messages_by_id(conv, &[msg_id]).ok()?;
                let mut j = raw.iter().find(|m| i64v(&m["id"]) == msg_id).and_then(|m| self.message_json(m))?;
                j["pinOnlyMe"] = json!(only_me);
                list.push(j);
                list.sort_by_key(|j| std::cmp::Reverse(i64v(&j["msgId"])));
            }
            Some(list)
        });
        {
            let mut c = self.cache.lock().unwrap();
            match updated {
                Some(list) => {
                    c.pin_lists.insert(conv.to_string(), list);
                    c.pin_lists_at.insert(conv.to_string(), now_ms());
                    c.pin_hold.insert(conv.to_string(), now_ms() + 10_000);
                }
                None => {
                    c.pin_lists.remove(conv);
                    c.pin_hold.remove(conv);
                }
            }
        }
        self.on_update(&res);
        self.broadcast("pinned_messages", &json!({ "convId": conv }));
        Ok(json!({ "ok": true, "pinned": pin }))
    }

    // ---- Kho bảo mật (messages.*SecureFolderPassword / *AchivedSecureDialog) ----
    //
    // Máy chủ Lotus trả NGUYÊN mã khóa 6 số (secureFolderPassword.password) cho máy khách tự so — app
    // Lotus làm vậy, Locord cũng thế. Danh sách hội thoại trong kho: getAchivedSecureDialogsWithOffset.

    /// Mã khóa hiện tại (None = chưa đặt).
    fn vault_password(&self) -> Result<Option<String>, RpcError> {
        let res = self.call_retry(&Writer::new(0xd05df620).0)?;
        Ok(res["password"].as_str().filter(|p| !p.is_empty() && res["_"] == "secureFolderPassword").map(str::to_string))
    }

    /// Hội thoại trong kho (messages.peerDialogs) — cập nhật tập ẩn.
    fn vault_dialogs(&self) -> Result<Value, RpcError> {
        let mut w = Writer::new(0xf2d055a7);
        w.i32(0).i32(0).i32(100);
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        let ids: HashSet<String> =
            res["dialogs"].as_array().into_iter().flatten().filter_map(|d| conv_of_peer(&d["peer"])).collect();
        self.cache.lock().unwrap().vault_hidden = ids;
        self.fill_missing_senders(&res);
        Ok(res)
    }

    /// So mã nhập với mã của Lotus; 5 lần sai → khoá 5 phút (giới hạn của Locord, giống thông báo Lotus).
    fn vault_check(&self, pin: &str) -> Result<(), (&'static str, Value)> {
        let now = now_ms();
        {
            let c = self.cache.lock().unwrap();
            if c.vault_locked_until > now {
                return Err(("429 Too Many Requests", json!({ "error": "Bạn đã nhập sai quá nhiều. Vui lòng thử lại sau", "lockedUntil": c.vault_locked_until })));
            }
        }
        let real = self.vault_password().map_err(|e| ("502 Bad Gateway", json!({ "error": e.message })))?;
        let Some(real) = real else {
            return Err(("409 Conflict", json!({ "error": "Chưa đặt mã khóa kho bảo mật." })));
        };
        let mut c = self.cache.lock().unwrap();
        if pin == real {
            c.vault_fails = 0;
            return Ok(());
        }
        c.vault_fails += 1;
        if c.vault_fails >= 5 {
            c.vault_fails = 0;
            c.vault_locked_until = now + 5 * 60_000;
            return Err(("429 Too Many Requests", json!({ "error": "Bạn đã nhập sai quá nhiều. Vui lòng thử lại sau", "lockedUntil": c.vault_locked_until })));
        }
        Err(("403 Forbidden", json!({ "error": format!("Sai mã bảo vệ (còn {} lần thử).", 5 - c.vault_fails) })))
    }

    fn secure_folder(&self, method: &str, rest: &[&str], req: &Request) -> (&'static str, Value) {
        let b = &req.body;
        let pin_ok = |p: &str| p.len() == 6 && p.chars().all(|c| c.is_ascii_digit());
        let bad_pin = ("400 Bad Request", json!({ "error": "Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt." }));
        let rpc_err = |e: RpcError| ("502 Bad Gateway", json!({ "error": e.message }));
        let changed = || self.broadcast("secure_folder_changed", &json!({}));
        match (method, rest) {
            ("GET", ["secure-folder"]) => {
                let has = match self.vault_password() {
                    Ok(p) => p.is_some(),
                    Err(e) => return rpc_err(e),
                };
                if let Err(e) = self.vault_dialogs() {
                    eprintln!("lotus: getAchivedSecureDialogs lỗi: {e}");
                }
                let c = self.cache.lock().unwrap();
                ("200 OK", json!({
                    "hasPassword": has, "hiddenIds": c.vault_hidden.iter().collect::<Vec<_>>(),
                    "lockedUntil": c.vault_locked_until.max(0), "pinLength": 6,
                }))
            }
            ("POST", ["secure-folder", "unlock"]) => {
                if let Err(e) = self.vault_check(s(b, "password")) {
                    return e;
                }
                let res = match self.vault_dialogs() {
                    Ok(v) => v,
                    Err(e) => return rpc_err(e),
                };

                let msgs = res["messages"].as_array().map(Vec::as_slice).unwrap_or_default();
                let mut list: Vec<Value> = res["dialogs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| conv_of_peer(&d["peer"]).map(|conv| self.dialog_json(&conv, d, msgs)))
                    .collect();
                list.sort_by_key(|c| -c["ts"].as_i64().unwrap_or(0));
                let now = now_ms();
                let token: String = super::crypto::random_bytes(24).iter().map(|x| format!("{x:02x}")).collect();
                let mut c = self.cache.lock().unwrap();
                c.vault_tokens.retain(|t| t.1 > now);
                c.vault_tokens.push((token.clone(), now + 15 * 60_000));
                ("200 OK", json!({ "token": token, "expiresAt": now + 15 * 60_000, "conversations": list }))
            }
            ("POST", ["secure-folder", "lock"]) => {
                let token = req.vault_token.clone();
                self.cache.lock().unwrap().vault_tokens.retain(|t| t.0 != token);
                ("200 OK", json!({ "ok": true }))
            }
            ("POST", ["secure-folder", "hide"]) => {
                let conv = s(b, "threadId");
                let hide = b["hide"].as_bool().unwrap_or(true);
                if !hide {
                    let now = now_ms();
                    let open = self.cache.lock().unwrap().vault_tokens.iter().any(|t| t.0 == req.vault_token && t.1 > now);
                    if !open {
                        return ("403 Forbidden", json!({ "error": "Cần mở khóa kho bảo mật trước." }));
                    }
                }
                let Some(peer) = self.peer(conv) else { return ("404 Not Found", json!({ "error": "Không tìm thấy hội thoại." })) };
                let mut w = Writer::new(0x51809a1e);
                w.i32(if hide { 1 } else { 0 });
                self.write_input_peer(&mut w, &peer);
                match self.call(&w.0) {
                    Ok(res) => {
                        self.on_update(&res);
                        let mut c = self.cache.lock().unwrap();
                        if hide {
                            c.vault_hidden.insert(conv.to_string());
                        } else {
                            c.vault_hidden.remove(conv);
                        }
                        drop(c);
                        changed();
                        ("200 OK", json!({ "ok": true }))
                    }
                    Err(e) => rpc_err(e),
                }
            }
            ("POST", ["secure-folder", "password"]) => {
                let pin = s(b, "password");
                if !pin_ok(pin) {
                    return bad_pin;
                }
                let mut w = Writer::new(0xe2bac7e6);
                w.string(pin);
                match self.call(&w.0) {
                    Ok(_) => {
                        changed();
                        ("200 OK", json!({ "ok": true }))
                    }
                    Err(e) => rpc_err(e),
                }
            }
            ("POST", ["secure-folder", "password", "change"]) => {
                let pin = s(b, "password");
                if !pin_ok(pin) {
                    return bad_pin;
                }
                if let Err(e) = self.vault_check(s(b, "current")) {
                    return e;
                }
                let mut w = Writer::new(0x11c9c680);
                w.string(pin);
                match self.call(&w.0) {
                    Ok(_) => {
                        self.cache.lock().unwrap().vault_tokens.clear();
                        changed();
                        ("200 OK", json!({ "ok": true }))
                    }
                    Err(e) => rpc_err(e),
                }
            }
            ("POST", ["secure-folder", "password", "delete"]) => {
                if let Err(e) = self.vault_check(s(b, "current")) {
                    return e;
                }
                match self.call(&Writer::new(0x6bbfbacf).0) {
                    Ok(_) => {
                        self.cache.lock().unwrap().vault_tokens.clear();
                        changed();
                        ("200 OK", json!({ "ok": true }))
                    }
                    Err(e) => rpc_err(e),
                }
            }
            // Đặt lại mã qua OTP: Lotus xác minh bằng mã SMS của luồng đăng nhập số điện thoại — Locord
            // đăng nhập bằng QR nên chưa làm luồng này.
            ("POST", ["secure-folder", "otp"]) | ("POST", ["secure-folder", "password", "reset"]) => (
                "501 Not Implemented",
                json!({ "error": "Đặt lại mã khóa qua OTP hãy làm trên app Lotus Chat (Quên mật khẩu)." }),
            ),
            _ => ("404 Not Found", json!({ "error": "Không có endpoint này." })),
        }
    }

    // ---- Nhắc hẹn qua Lota (trợ lý nhắc lịch của Lotus) ----
    //
    // Lotus không có API nhắc hẹn như Zalo: người dùng nhắn bot "Lota - Trợ lý nhắc lịch" bằng câu thường
    // ("tạo lịch hẹn mới, nội dung là "…", nhắc hẹn lúc 12:00 ngày 17/12/2026, không lặp lại") và bot trả lời
    // xác nhận ("Đã lưu lịch hẹn …"). Locord gửi đúng câu đó, chờ câu trả lời, rồi lưu bản sao vào
    // ~/.config/Locord/lotus-reminders.json để Lịch / Hộp thư đến hiển thị.

    /// Id bot Lota: tìm trong danh bạ / hội thoại đã nạp theo tên, không thấy → id đã biết.
    fn lota_id(&self) -> i64 {
        const LOTA_KNOWN_ID: i64 = 4974451;
        let c = self.cache.lock().unwrap();
        c.users
            .iter()
            .find(|(_, u)| u["bot"] == true && u["first_name"].as_str().is_some_and(|n| n.starts_with("Lota")))
            .or_else(|| c.users.iter().find(|(_, u)| u["first_name"].as_str().is_some_and(|n| n.starts_with("Lota - "))))
            .map(|(id, _)| *id)
            .unwrap_or(LOTA_KNOWN_ID)
    }

    /// Gửi `text` cho Lota, chờ tin trả lời đầu tiên của bot (tối đa 30 giây).
    fn ask_lota(&self, text: &str) -> Result<String, RpcError> {
        let _one = self.lota_flight.lock().unwrap();
        let lota = self.lota_id();
        let (tx, rx) = std::sync::mpsc::channel();
        *self.lota_wait.lock().unwrap() = Some((lota, tx));
        if let Err(e) = self.send_text(&lota.to_string(), text, 0) {
            *self.lota_wait.lock().unwrap() = None;
            return Err(e);
        }
        let reply = rx.recv_timeout(Duration::from_secs(30));
        *self.lota_wait.lock().unwrap() = None;
        reply.map_err(|_| RpcError { code: 504, message: "Lota (trợ lý nhắc lịch) chưa trả lời — thử lại sau".into() })
    }

    fn reminder_action(&self, method: &str, b: &Value) -> (&'static str, Value) {
        // Mỗi lúc một yêu cầu: Lota trả lời lâu, hai yêu cầu chồng nhau sẽ ghi đè danh sách của nhau.
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let title = s(b, "title").trim().to_string();
        let start = b["startTime"].as_i64().unwrap_or(0);
        let repeat = b["repeat"].as_i64().unwrap_or(0);
        let mut list = load_reminders();
        // Lịch hẹn đã nhắc xong (không lặp, qua giờ): Lota không còn gì để sửa / huỷ.
        let done = |r: &Value| r["repeat"].as_i64().unwrap_or(0) == 0 && r["startTime"].as_i64().unwrap_or(0) < now_ms();
        let err = |status: &'static str, msg: String| (status, json!({ "error": msg }));
        match method {
            "POST" => {
                if title.is_empty() || start <= 0 {
                    return err("400 Bad Request", "Cần nội dung và thời điểm nhắc hẹn.".into());
                }
                let text = format!("tạo lịch hẹn mới, nội dung là \"{title}\", {}", reminder_when(start, repeat));
                let reply = match self.ask_lota(&text) {
                    Ok(r) => r,
                    Err(e) => return err("504 Gateway Timeout", e.message),
                };
                if !lota_confirmed(&reply, &["đã lưu", "đã tạo", "đã đặt"]) {
                    return err("400 Bad Request", format!("Lota: {reply}"));
                }
                let lota = self.lota_id();
                // `mirrorId` ("tg-…"): lịch hẹn của Telegram nhờ Lota nhắc giúp. Vẫn lưu để sửa / huỷ được về sau,
                // nhưng không trả trong danh sách nhắc hẹn (xem `is_mirror`) kẻo Lịch hiện hai lần.
                let id = match s(b, "mirrorId") {
                    "" => now_ms().to_string(),
                    m => m.to_string(),
                };
                list.retain(|r| r["reminderId"] != id.as_str());
                list.push(json!({
                    "reminderId": id, "threadId": lota.to_string(), "type": "user", "title": title,
                    "emoji": b["emoji"].as_str().unwrap_or("⏰"), "creatorId": self.my_id().to_string(),
                    "threadName": self.user_name(lota), "startTime": start, "repeat": repeat,
                }));
                save_reminders(&list);
                ("200 OK", json!({ "ok": true, "data": { "reminderId": id }, "lotaReply": reply }))
            }
            "PUT" => {
                let id = s(b, "topicId");
                let Some(ix) = list.iter().position(|r| r["reminderId"] == id) else {
                    return err("404 Not Found", "Không tìm thấy nhắc hẹn.".into());
                };
                let old = list[ix].clone();
                let old_title = old["title"].as_str().unwrap_or("");
                let text = if is_mirror(&old) && done(&old) {
                    format!("tạo lịch hẹn mới, nội dung là \"{title}\", {}", reminder_when(start, repeat))
                } else { format!(
                    "sửa lịch hẹn \"{old_title}\" ({}) thành: nội dung là \"{title}\", {}",
                    reminder_when(old["startTime"].as_i64().unwrap_or(0), old["repeat"].as_i64().unwrap_or(0)),
                    reminder_when(start, repeat)
                ) };
                let reply = match self.ask_lota(&text) {
                    Ok(r) => r,
                    Err(e) => return err("504 Gateway Timeout", e.message),
                };
                if !lota_confirmed(&reply, &["đã lưu", "đã tạo", "đã đặt", "đã cập nhật", "đã sửa", "đã đổi", "đã thay đổi"]) {
                    return err("400 Bad Request", format!("Lota: {reply}"));
                }
                list[ix]["title"] = json!(title);
                list[ix]["startTime"] = json!(start);
                list[ix]["repeat"] = json!(repeat);
                save_reminders(&list);
                ("200 OK", json!({ "ok": true, "lotaReply": reply }))
            }
            _ => {
                let id = s(b, "reminderId");
                let Some(ix) = list.iter().position(|r| r["reminderId"] == id) else {
                    return err("404 Not Found", "Không tìm thấy nhắc hẹn.".into());
                };
                let r = list[ix].clone();
                if is_mirror(&r) && done(&r) {
                    list.remove(ix);
                    save_reminders(&list);
                    return ("200 OK", json!({ "ok": true }));
                }
                let text = format!(
                    "huỷ lịch hẹn \"{}\" ({})",
                    r["title"].as_str().unwrap_or(""),
                    reminder_when(r["startTime"].as_i64().unwrap_or(0), r["repeat"].as_i64().unwrap_or(0))
                );
                let reply = match self.ask_lota(&text) {
                    Ok(r) => r,
                    Err(e) => return err("504 Gateway Timeout", e.message),
                };
                if !lota_confirmed(&reply, &["đã huỷ", "đã hủy", "đã xoá", "đã xóa"]) {
                    return err("400 Bad Request", format!("Lota: {reply}"));
                }
                list.remove(ix);
                save_reminders(&list);
                ("200 OK", json!({ "ok": true, "lotaReply": reply }))
            }
        }
    }

    /// Bày tỏ / gỡ cảm xúc (messages.sendReaction). `code` = mã cảm xúc GUI gửi lên (mã Zalo).
    fn send_reaction(&self, conv: &str, msg_id: i64, code: Option<&str>) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let reaction = match code {
            Some(c) => Some(reaction_id(c).ok_or_else(|| RpcError {
                code: 400,
                message: "Lotus Chat không có cảm xúc này (chỉ ❤️ 👍 😆 😮 😢 😡)".into(),
            })?),
            None => None,
        };
        let mut w = Writer::new(0xf378d7f3);
        w.i32(if reaction.is_some() { 1 << 1 } else { 0 });
        self.write_input_peer(&mut w, &peer);
        w.i32(msg_id as i32);
        if let Some(id) = reaction {
            w.u32(id);
        }
        let res = self.call(&w.0)?;
        self.on_update(&res);
        Ok(json!({ "ok": true }))
    }

    /// Tin hệ thống (vào/rời nhóm, đổi tên, cuộc gọi…) → ("service", chuỗi có tên người) hoặc ("call", {...}).
    fn service_content(&self, a: &Value, from: i64, conv: &str) -> (String, Value) {
        let my = self.my_id();
        let who = |id: i64| if id == my { "Bạn".to_string() } else { self.user_name(id) };
        let actor = who(from);
        let place = if self.is_convo(conv) { "convo" } else { "nhóm" };
        let text = match a["_"].as_str().unwrap_or("") {
            "messageActionPhoneCall" => {
                let duration = a["duration"].as_i64().unwrap_or(0);
                return (
                    "call".into(),
                    json!({
                        "video": a["video"].as_bool().unwrap_or(false),
                        "duration": duration,
                        "outgoing": from == self.my_id(),
                        "missed": duration <= 0,
                    }),
                );
            }
            "messageActionChatCreate" => format!("{actor} đã tạo nhóm “{}”", a["title"].as_str().unwrap_or("")),
            "messageActionChatEditTitle" => format!("{actor} đã đổi tên nhóm thành “{}”", a["title"].as_str().unwrap_or("")),
            "messageActionChatEditPhoto" => {
                let p = &a["photo"];
                let photo = p["link_cdn"].as_str().or(p["thumb_cdn"].as_str()).map(str::to_string).unwrap_or_else(|| photo_url(p));
                let text = format!("{actor} đã thay đổi ảnh nhóm «{}»", self.conv_name(conv));
                return ("service".into(), json!({ "text": text, "photo": photo }));
            }
            // Mở đầu một Convo: thẻ "Chủ đề thảo luận" + các nút (thêm người / link mời / đặt tên / ảnh).
            "messageActionConvoTitle" => {
                // Lotus ghi tên thật ở thẻ này (kể cả khi chính mình tạo), không dùng "Bạn".
                let creator = self.user_name(match i64v(&a["creator_user_id"]) {
                    0 => from,
                    id => id,
                });
                return (
                    "service".into(),
                    json!({ "text": format!("{creator} đã tạo convo mới"), "convoCard": true,
                            "inviteLink": a["invite_link"].as_str().unwrap_or("") }),
                );
            }
            // Nhóm tạo nhanh: thẻ "Bạn đã tạo nhóm…" + nút Thêm người / Sao chép link mời (như Lotus).
            "messageActionQuickChatCreate" => {
                return (
                    "service".into(),
                    json!({ "text": format!("{actor} đã tạo nhóm. Mời các liên hệ trên Lotus Chat hoặc chia sẻ liên kết"),
                            "groupCard": true, "inviteLink": a["link"].as_str().unwrap_or("") }),
                );
            }
            "messageActionConvoCreate" => format!("{actor} đã tạo convo mới"),
            "messageActionConvoJoined" => format!("{actor} tham gia nhóm thông qua liên kết mời"),
            "messageActionConvoEditTitle" => format!("{actor} đã đổi tên convo thành “{}”", a["title"].as_str().unwrap_or("")),
            "messageActionChatDeletePhoto" => format!("{actor} đã xoá ảnh nhóm"),
            "messageActionChatAddUser" => {
                let users: Vec<i64> = a["users"].as_array().map(|v| v.iter().map(i64v).collect()).unwrap_or_default();
                if users == [from] {
                    format!("{actor} đã tham gia nhóm")
                } else {
                    let names: Vec<String> = users.iter().map(|&u| who(u)).collect();
                    format!("{actor} đã thêm {} vào {place}", names.join(", "))
                }
            }
            "messageActionChatDeleteUser" => {
                let uid = i64v(&a["user_id"]);
                if uid == from { format!("{actor} đã rời nhóm") } else { format!("{actor} đã xoá {} khỏi nhóm", who(uid)) }
            }
            "messageActionChatJoinedByLink" => format!("{actor} tham gia nhóm thông qua liên kết mời"),
            "messageActionPrivateChatJoinedV2" | "messageActionPrivateChatJoined" => {
                let uid = i64v(&a["user_id"]);
                let inviter = i64v(&a["inviter_id"]);
                match (uid, inviter) {
                    (u, i) if u != 0 && i != 0 && u != i => format!("{} đã thêm {} vào nhóm", who(i), who(u)),
                    (u, _) if u != 0 => format!("{} đã tham gia nhóm", who(u)),
                    _ => format!("{actor} đã tham gia nhóm"),
                }
            }
            "messageActionContactSignUp" => format!("{actor} vừa tham gia Lotus Chat"),
            kind if is_pin_action(kind) => {
                let actor = match i64v(&a["pinner_id"]) {
                    0 => actor,
                    id => who(id),
                };
                match kind {
                    "messageActionUnpinnedMessage" | "messageActionUnpinnedMessageLayer139" => format!("{actor} đã bỏ ghim một tin nhắn"),
                    "messageActionUnpinAllMessageLayer139" => format!("{actor} đã bỏ ghim mọi tin nhắn"),
                    "messageActionUpdateSettingPinMessageLayer139" => format!("{actor} đã đổi cài đặt tin ghim"),
                    _ => format!("{actor} đã ghim một tin nhắn"),
                }
            }
            "messageActionHistoryClear" => "Lịch sử trò chuyện đã được xoá".into(),
            "messageActionChatMigrateTo" | "messageActionChannelMigrateFrom" => "Nhóm đã được nâng cấp".into(),
            "messageActionScreenshotTaken" => format!("{actor} đã chụp màn hình"),
            other => format!("{actor}: {}", other.trim_start_matches("messageAction")),
        };
        ("service".into(), json!(text))
    }

    fn broadcast(&self, event: &str, data: &Value) {
        let frame = format!("event: {event}\ndata: {data}\n\n");
        self.subscribers.lock().unwrap().retain(|tx| tx.send(frame.clone()).is_ok());
    }

    // ---- updates từ máy chủ ----

    fn spawn_update_loop(&self, rx: Receiver<Value>) {
        let this = self.this.clone();
        std::thread::spawn(move || {
            for v in rx {
                let Some(lotus) = this.upgrade() else { return };
                lotus.on_update(&v);
            }
        });
    }

    fn on_update(&self, v: &Value) {
        if self.login_diag.load(Ordering::Relaxed) {
            eprintln!("lotus: [đăng nhập] máy chủ đẩy: {}", update_names(v));
        }
        let my = self.my_id();
        match v["_"].as_str().unwrap_or("") {
            "updates" | "updatesCombined" => {
                self.ingest(v);
                for u in v["updates"].as_array().into_iter().flatten() {
                    self.on_single_update(u);
                }
            }
            "updateShort" => self.on_single_update(&v["update"]),
            "updateShortMessage" => {
                let out = v["out"].as_bool().unwrap_or(false);
                let uid = i64v(&v["user_id"]);
                let m = json!({
                    "_": "message", "out": out, "id": v["id"], "date": v["date"], "message": v["message"],
                    "from_id": if out { my } else { uid },
                    "to_id": { "_": "peerUser", "user_id": if out { uid } else { my } },
                    "reply_to_msg_id": v["reply_to_msg_id"], "fwd_from": v["fwd_from"], "entities": v["entities"],
                });
                self.emit_message(&m);
            }
            "updateShortChatMessage" => {
                let m = json!({
                    "_": "message", "out": v["out"], "id": v["id"], "date": v["date"], "message": v["message"],
                    "from_id": v["from_id"], "to_id": { "_": "peerChat", "chat_id": v["chat_id"] },
                    "reply_to_msg_id": v["reply_to_msg_id"], "fwd_from": v["fwd_from"], "entities": v["entities"],
                });
                self.emit_message(&m);
            }
            _ => self.on_single_update(v),
        }
    }

    fn on_single_update(&self, u: &Value) {
        match u["_"].as_str().unwrap_or("") {
            "updateNewMessage" | "updateNewChannelMessage" => self.emit_message(&u["message"]),
            // Tin vừa được sửa → GUI vẽ lại tại chỗ.
            "updateEditMessage" | "updateEditChannelMessage" => {
                if let Some(j) = self.message_json(&u["message"]) {
                    self.cache.lock().unwrap().conv_at = 0; // có thể là tin cuối ở danh sách hội thoại
                    self.broadcast("edited", &j);
                }
            }
            // Ghim / bỏ ghim / đổi thứ tự từ thiết bị khác → cập nhật tập ghim + báo GUI tải lại.
            "updateDialogPinned" => {
                let Some(conv) = conv_of_peer(&u["peer"]["peer"]).or_else(|| conv_of_peer(&u["peer"])) else { return };
                {
                    let mut c = self.cache.lock().unwrap();
                    c.pinned.retain(|x| x != &conv);
                    if u["pinned"] == true {
                        c.pinned.insert(0, conv);
                    }
                }
                self.broadcast("pin_changed", &json!({}));
            }
            "updatePinnedDialogs" => {
                if let Some(order) = u["order"].as_array() {
                    let list: Vec<String> =
                        order.iter().filter_map(|p| conv_of_peer(&p["peer"]).or_else(|| conv_of_peer(p))).collect();
                    self.cache.lock().unwrap().pinned = list;
                }
                self.broadcast("pin_changed", &json!({}));
            }
            // Ghim / bỏ ghim TIN trong hội thoại → GUI hỏi lại danh sách tin ghim.
            "updatePinnedMessages"
            | "updatePinnedChannelMessagesLayer129"
            | "updateChannelPinnedMessage"
            | "updateUserPinnedMessage"
            | "updateChatPinnedMessage" => {
                let id = |k: &str| Some(i64v(&u[k])).filter(|id| *id > 0);
                let conv = conv_of_peer(&u["peer"])
                    .or_else(|| id("channel_id").map(|c| format!("-100{c}")))
                    .or_else(|| id("chat_id").map(|c| format!("-{c}")))
                    .or_else(|| id("user_id").map(|c| c.to_string()));
                pin_log("update", u);
                if let Some(conv) = conv {
                    // Update đời mới mang danh sách ghim vừa đổi → áp thẳng; đời cũ chỉ có một id → hỏi lại máy chủ.
                    let changes = match &u["multiple_pinned_message_list"] {
                        Value::Array(a) => a.clone(),
                        one if one.is_object() => vec![one.clone()],
                        _ => Vec::new(),
                    };
                    if changes.is_empty() {
                        self.forget_pins(&conv);
                    }
                    for p in &changes {
                        self.apply_pin_event(&conv, i64v(&p["id"]), u["pinned"] == true, i64v(&p["type"]).max(i64v(&p["pin_type"])));
                    }
                    self.broadcast("pinned_messages", &json!({ "convId": conv }));
                }
            }
            // Tin bị thu hồi / xoá (từ người khác hoặc thiết bị khác).
            "updateDeleteMessages" | "updateDeleteChannelMessages" => {
                let ids: Vec<i64> = u["messages"].as_array().into_iter().flatten().map(i64v).collect();
                let conv = Some(i64v(&u["channel_id"])).filter(|id| *id > 0).map(|id| format!("-100{id}"));
                self.messages_deleted(conv.as_deref(), &ids);
            }
            "updateSecureFolderPassword"
            | "updateChangeSecureFolderPassword"
            | "updateDeleteSecureFolderPassword"
            | "updateResetSecureFolderPassword"
            | "updateSecretArchive" => self.broadcast("secure_folder_changed", &json!({})),
            "updateAchivedSecureDialog" => {
                if let Some(conv) = conv_of_peer(&u["peer"]) {
                    let mut c = self.cache.lock().unwrap();
                    if u["achive_secure_dialog"] == true {
                        c.vault_hidden.insert(conv);
                    } else {
                        c.vault_hidden.remove(&conv);
                    }
                }
                self.broadcast("secure_folder_changed", &json!({}));
            }
            // Người khác vừa đọc tin của tôi.
            "updateReadHistoryOutbox" | "updateReadHistoryOutboxAlias" | "updateReadChannelOutbox" => {
                let conv = match u["_"].as_str() {
                    Some("updateReadChannelOutbox") => Some(format!("-100{}", i64v(&u["channel_id"]))),
                    _ => conv_of_peer(&u["peer"]),
                };
                let Some(conv) = conv else { return };
                {
                    let mut c = self.cache.lock().unwrap();
                    let e = c.unread.entry(conv.clone()).or_default();
                    e.out_max = e.out_max.max(i64v(&u["max_id"]));
                }
                self.broadcast("seen", &json!({ "convId": conv }));
            }
            // Đã đọc ở thiết bị khác (hoặc ở đây): máy chủ báo luôn số còn chưa đọc.
            "updateReadHistoryInbox" | "updateReadHistoryInboxAlias" | "updateReadHistoryInboxWaitingGroup" | "updateReadChannelInbox" => {
                let conv = match u["_"].as_str() {
                    Some("updateReadChannelInbox") => Some(format!("-100{}", i64v(&u["channel_id"]))),
                    _ => conv_of_peer(&u["peer"]),
                };
                let Some(conv) = conv else { return };
                let (left, max) = (i64v(&u["still_unread_count"]).max(0), i64v(&u["max_id"]));
                {
                    let mut c = self.cache.lock().unwrap();
                    let e = c.unread.entry(conv.clone()).or_default();
                    e.count = left;
                    e.read_max = e.read_max.max(max);
                    c.unread_dirty.insert(conv.clone());
                }
                self.broadcast_unread(&[(conv, left)]);
            }
            "updateDialogUnreadMark" => {
                if let Some(conv) = conv_of_peer(&u["peer"]["peer"]).or_else(|| conv_of_peer(&u["peer"])) {
                    self.cache.lock().unwrap().unread_dirty.insert(conv);
                }
            }
            "updateMessageReactions" => {
                let Some(conv) = conv_of_peer(&u["peer"]) else { return };
                let id = i64v(&u["msg_id"]).to_string();
                let reactions = self.reactions_json(&u["reactions"]);
                self.broadcast("reaction", &json!({ "convId": conv, "msgId": id, "cliMsgId": id, "reactions": reactions }));
            }
            "updateLoginToken" => {
                let (lock, cv) = &*self.login_signal;
                *lock.lock().unwrap() += 1;
                cv.notify_all();
            }
            _ => {}
        }
    }

    fn emit_message(&self, m: &Value) {
        self.learn_stickers([m]);
        if let Some(j) = self.message_json(m) {
            if let Some(conv) = j["convId"].as_str() {
                let mut c = self.cache.lock().unwrap();
                if adds_me(&m["action"], self.my_id()) {
                    c.no_access.remove(conv);
                }
                // Nhóm mình không ở trong: bỏ qua (dòng hệ thống như "đã xoá bạn khỏi nhóm" vẫn cho qua).
                if j["type"] != "service" && c.is_outside(conv) {
                    return;
                }
            }
            // Đang chờ Lota trả lời yêu cầu nhắc lịch → chuyển tin đầu tiên của bot cho bên chờ.
            {
                let mut w = self.lota_wait.lock().unwrap();
                if let Some((lota, tx)) = w.as_ref() {
                    if j["fromId"].as_str() == Some(lota.to_string().as_str()) {
                        let text = j["content"].as_str().map(str::to_string).unwrap_or_default();
                        let _ = tx.send(text);
                        *w = None;
                    }
                }
            }
            // Tin mới → kết quả lọc ảnh / file / link đã nhớ của hội thoại này không còn đúng.
            if let Some(conv) = j["convId"].as_str() {
                let prefix = format!("{conv}:");
                let mut c = self.cache.lock().unwrap();
                c.search_cache.retain(|k, _| !k.starts_with(&prefix));
                c.conv_at = 0; // danh sách hội thoại đổi (tin mới / hội thoại mới) → lượt sau lấy lại
            }
            self.broadcast("message", &j);
            if let Some(kind) = m["action"]["_"].as_str().filter(|k| is_pin_action(k)) {
                // Tin hệ thống "X đã ghim / bỏ ghim": tin được ghim nằm ở reply_to_msg_id.
                pin_log("tin hệ thống", m);
                let conv = j["convId"].as_str().unwrap_or_default();
                let ty = i64v(&m["action"]["pin_type"]);
                match kind {
                    "messageActionUnpinAllMessageLayer139" | "messageActionUpdateSettingPinMessageLayer139" => self.forget_pins(conv),
                    k => self.apply_pin_event(conv, i64v(&m["reply_to_msg_id"]), !k.starts_with("messageActionUnpin"), ty),
                }
                self.broadcast("pinned_messages", &json!({ "convId": j["convId"] }));
            }
            self.count_new_message(m, &j);
        }
    }

    // ---- số chưa đọc ----

    fn broadcast_unread(&self, items: &[(String, i64)]) {
        if !items.is_empty() {
            let cache = self.cache.lock().unwrap();
            let items: Vec<Value> =
                items.iter().map(|(c, n)| json!({ "convId": c, "unread": if cache.is_outside(c) { 0 } else { *n } })).collect();
            drop(cache);
            self.broadcast("unread", &json!({ "items": items }));
        }
    }

    /// Tin vừa đến: cộng tạm để badge hiện ngay, rồi hẹn hỏi lại số thật. GUI không tự cộng.
    fn count_new_message(&self, m: &Value, j: &Value) {
        let Some(conv) = j["convId"].as_str() else { return };
        let id = i64v(&m["id"]);
        let mut c = self.cache.lock().unwrap();
        c.unread_dirty.insert(conv.to_string());
        let u = c.unread.entry(conv.to_string()).or_default();
        // Tin đã tính rồi (máy chủ đẩy lặp / số đã gồm tin này) → không cộng nữa.
        let fresh = id > u.top && id > u.read_max;
        u.top = u.top.max(id);
        if fresh && m["out"] != true && j["type"] != "service" {
            u.count += 1;
            let item = [(conv.to_string(), u.count)];
            drop(c);
            self.broadcast_unread(&item);
        }
    }

    /// Nền: gom các hội thoại vừa đổi rồi hỏi lại số chưa đọc (≤ 1 lượt / 1,5 giây); mỗi phút đối chiếu lại
    /// cả danh sách mới hoạt động, hội thoại ghim và hội thoại đang có tin chưa đọc (bù thông báo bị lỡ).
    fn spawn_unread_loop(&self) {
        let this = self.this.clone();
        std::thread::spawn(move || {
            let mut full_at = now_ms();
            loop {
                std::thread::sleep(Duration::from_millis(1500));
                let Some(l) = this.upgrade() else { return };
                if !l.logged_in() || l.subscribers.lock().unwrap().is_empty() {
                    continue;
                }
                let full = now_ms() - full_at > 60_000;
                if full {
                    full_at = now_ms();
                }
                if let Err(e) = l.sync_unread(full) {
                    eprintln!("lotus: đồng bộ số chưa đọc lỗi: {e}");
                    drop(l);
                    std::thread::sleep(Duration::from_secs(15));
                }
            }
        });
    }

    fn sync_unread(&self, full: bool) -> Result<(), RpcError> {
        let convs: Vec<String> = {
            let mut guard = self.cache.lock().unwrap();
            let c = &mut *guard;
            let mut set = std::mem::take(&mut c.unread_dirty);
            if full {
                set.extend(c.pinned.iter().cloned());
                set.extend(c.unread.iter().filter(|(_, u)| u.count > 0).map(|(k, _)| k.clone()));
            }
            // Nhóm mình không ở trong: hỏi cũng chỉ nhận lỗi, làm hỏng luôn cả lô.
            set.retain(|k| !c.unread.get(k).is_some_and(|u| u.alias) && !c.is_outside(k));
            set.into_iter().collect()
        };
        let apply = |res: &Value| {
            let changed = note_unread(&mut self.cache.lock().unwrap().unread, &res["dialogs"]);
            self.broadcast_unread(&changed);
        };
        if full {
            // Trang đầu getDialogs = hội thoại mới hoạt động nhất.
            let mut w = Writer::new(0xa0ee3b73);
            w.i32(0).i32(0).i32(0).u32(INPUT_PEER_EMPTY).i32(100).i32(0);
            let res = self.call(&w.0)?;
            self.ingest(&res);
            apply(&res);
        }
        for (ix, chunk) in convs.chunks(50).enumerate() {
            let peers: Vec<Peer> = chunk.iter().filter_map(|c| self.peer(c)).collect();
            if peers.is_empty() {
                continue;
            }
            let mut w = Writer::new(0xe470bcfd); // messages.getPeerDialogs
            w.u32(VECTOR).i32(peers.len() as i32);
            for p in &peers {
                w.u32(0xfcaafeb7); // inputDialogPeer
                self.write_input_peer(&mut w, p);
            }
            match self.call(&w.0) {
                Ok(res) => apply(&res),
                Err(e) => {
                    // Bị giới hạn tần suất → để lại cho lượt sau. Lỗi khác: lượt đối chiếu mỗi phút sẽ bù.
                    if e.message.starts_with("FLOOD_WAIT_") {
                        self.cache.lock().unwrap().unread_dirty.extend(convs[ix * 50..].iter().cloned());
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    // ---- đăng nhập QR ----

    fn qr_login(&self, stream: &TcpStream) {
        let send = |event: &str, data: Value| (&*stream).write_all(format!("event: {event}\ndata: {data}\n\n").as_bytes()).is_ok();
        if self.logged_in() {
            send("success", json!({ "sessionId": "lotus" }));
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut last_url = String::new();
        self.login_diag.store(true, Ordering::Relaxed);
        let mut last_kind = String::new();
        while Instant::now() < deadline {
            let mut w = Writer::new(0xb1b41517);
            w.i32(API_ID).string(API_HASH).vec_i32(&[]); // except_ids: Vector<int>
            let res = match self.call(&w.0) {
                Ok(v) => v,
                Err(e) if e.message == "SESSION_PASSWORD_NEEDED" => {
                    send("error", json!({ "message": "Tài khoản bật mật khẩu hai lớp — Locord chưa hỗ trợ bước này." }));
                    return;
                }
                Err(e) => {
                    eprintln!("lotus: [đăng nhập] auth.exportLoginToken lỗi: {e}");
                    send("error", json!({ "message": format!("Lotus: {e}") }));
                    return;
                }
            };
            let kind = res["_"].as_str().unwrap_or("").to_string();
            if kind != last_kind {
                eprintln!("lotus: [đăng nhập] auth.exportLoginToken → {kind}");
                last_kind = kind;
            }
            match res["_"].as_str().unwrap_or("") {
                "auth.loginToken" => {
                    let token = res["token"].as_str().unwrap_or("").as_bytes().to_vec();
                    let url = format!("kt://login?token={}", b64url(&token));
                    if url != last_url {
                        if !send("qrcode", json!({ "qrCode": url })) {
                            return; // GUI đã đóng màn đăng nhập
                        }
                        last_url = url;
                    }
                    // Chờ updateLoginToken (đã quét) hoặc token hết hạn (tối đa 25 giây/lượt).
                    let (lock, cv) = &*self.login_signal;
                    let seen = *lock.lock().unwrap();
                    let _ = cv.wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(25), |n| *n == seen);
                    if (&*stream).write_all(b": ping\n\n").is_err() {
                        return;
                    }
                }
                "auth.loginTokenMigrateTo" => {
                    let dc = res["dc_id"].as_i64().unwrap_or(MAIN_DC as i64) as i32;
                    let token = res["token"].as_str().unwrap_or("").to_string();
                    eprintln!("lotus: tài khoản ở DC {dc} → chuyển DC");
                    if let Err(e) = self.connect(dc, None) {
                        send("error", json!({ "message": format!("Không chuyển được sang DC {dc}: {e}") }));
                        return;
                    }
                    let mut w = Writer::new(0x95ac5ce4);
                    w.string(&token);
                    match self.call(&w.0) {
                        Ok(v) if v["_"] == "auth.loginTokenSuccess" => return self.finish_login(&v, &send),
                        Ok(v) => eprintln!("lotus: importLoginToken trả {}", v["_"]),
                        Err(e) => {
                            send("error", json!({ "message": format!("Lotus: {e}") }));
                            return;
                        }
                    }
                }
                "auth.loginTokenSuccess" => return self.finish_login(&res, &send),
                other => {
                    send("error", json!({ "message": format!("Lotus trả kiểu lạ: {other}") }));
                    return;
                }
            }
        }
        send("error", json!({ "message": "Hết thời gian chờ quét mã QR." }));
    }

    fn finish_login(&self, res: &Value, send: &dyn Fn(&str, Value) -> bool) {
        eprintln!("lotus: [đăng nhập] máy chủ trả: {}", redact(res));
        let user = &res["authorization"]["user"];
        if user["_"] == "user" {
            self.ingest_users(std::slice::from_ref(user));
            *self.me.lock().unwrap() = Some(user.clone());
        }
        // Lotus.exe: MỌI luồng đăng nhập (QR tại 0x1081b50, và 7 chỗ khác) gửi auth.chatIdCountLogin ngay
        // sau khi nhận auth.authorization, TRƯỚC mọi RPC khác. Locord trước đây bỏ qua bước này.
        let mut w = Writer::new(0x42f8b8c5);
        w.bytes(&count_login_data(i64v(&user["id"])));
        match self.call(&w.0) {
            Ok(v) => eprintln!("lotus: [đăng nhập] auth.chatIdCountLogin → {}", redact(&v)),
            Err(e) => eprintln!("lotus: [đăng nhập] auth.chatIdCountLogin lỗi: {e}"),
        }
        // Máy chủ báo thành công chưa chắc phiên đã dùng được (2026-12-02: RPC ngay sau đó bị
        // 401 AUTH_KEY_INVALID) → gọi thử, hỏng thì báo lỗi thật cho GUI thay vì "thành công".
        if let Err(e) = self.verify_session() {
            eprintln!("lotus: [đăng nhập] THẤT BẠI — máy chủ nhận quét QR nhưng phiên không dùng được: {e}");
            self.login_diag.store(false, Ordering::Relaxed);
            *self.me.lock().unwrap() = None;
            // Bỏ khoá hỏng để lần quét sau tạo khoá mới (khỏi phải khởi động lại server).
            if let Some(c) = self.client.lock().unwrap().take() {
                c.close();
            }
            let _ = std::fs::remove_file(session_path());
            send(
                "error",
                json!({ "message": format!("Máy chủ Lotus nhận quét QR nhưng từ chối phiên ngay sau đó ({e}). Chi tiết: /tmp/locord-server.log") }),
            );
            return;
        }
        if let Ok(c) = self.client() {
            self.save_session(&c);
        }
        self.start_updates();
        self.login_diag.store(false, Ordering::Relaxed);
        eprintln!("lotus: đăng nhập thành công — {}", self.user_name(self.my_id()));
        send("success", json!({ "sessionId": "lotus" }));
    }

    /// Sau `auth.loginTokenSuccess`: gọi thử users.getUsers(self). Hỏng thì thử lần lượt, ghi log từng bước:
    ///   1. gửi lại, bọc invokeWithLayer(initConnection) trên cùng kết nối;
    ///   2. nối lại: khoá tạm MỚI, bind vào cùng khoá vĩnh viễn.
    fn verify_session(&self) -> Result<(), RpcError> {
        let first = match self.fetch_me() {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        eprintln!("lotus: [đăng nhập] users.getUsers ngay sau khi quét: {first}");
        let Some(old) = self.client.lock().unwrap().clone() else { return Err(first) };
        old.reinit();
        match self.fetch_me() {
            Ok(_) => {
                eprintln!("lotus: [đăng nhập] → dùng được sau khi gửi lại initConnection");
                return Ok(());
            }
            Err(e) => eprintln!("lotus: [đăng nhập] gửi lại kèm initConnection: {e}"),
        }
        if let Err(e) = self.connect(old.dc, Some(old.perm_key)) {
            eprintln!("lotus: [đăng nhập] nối lại (khoá tạm mới): {e}");
            return Err(first);
        }
        match self.fetch_me() {
            Ok(_) => {
                eprintln!("lotus: [đăng nhập] → dùng được sau khi nối lại bằng khoá tạm mới");
                Ok(())
            }
            Err(e) => {
                eprintln!("lotus: [đăng nhập] sau khi nối lại bằng khoá tạm mới: {e}");
                Err(first)
            }
        }
    }

    // ---- REST ----

    /// Danh sách hội thoại. GUI hay gọi dồn (2 lượt cùng lúc khi đăng nhập, mỗi tin ở hội thoại lạ một lượt) mà
    /// mỗi lượt đầy đủ tốn ~10 RPC (ghim + 7 trang getDialogs + Mặc kệ + Convo) → máy chủ Lotus FLOOD_WAIT, kéo
    /// chậm mọi RPC khác (lọc ảnh / file / link của sidebar…). Nên: một lượt chạy tại một thời điểm (lượt đến
    /// sau đợi rồi dùng kết quả vừa có), kết quả dùng lại trong 10 giây, và trong 5 phút sau lượt đầy đủ chỉ lấy
    /// lại trang đầu getDialogs (hội thoại mới hoạt động) ghép với phần còn lại đã có.
    fn conversations(&self) -> Result<Value, RpcError> {
        let _flight = self.conv_flight.lock().unwrap();
        {
            let c = self.cache.lock().unwrap();
            if now_ms() - c.conv_at < 10_000 {
                if let Some(v) = &c.last_conversations {
                    let mut v = v.clone();
                    patch_unread(&c.unread, &mut v);
                    return Ok(v);
                }
            }
        }
        let mut v = self.conversations_fetch()?;
        let mut c = self.cache.lock().unwrap();
        c.conv_at = now_ms();
        patch_unread(&c.unread, &mut v);
        Ok(v)
    }

    fn conversations_fetch(&self) -> Result<Value, RpcError> {
        // Máy chủ Lotus KHÔNG trả hội thoại ghim trong messages.getDialogs (kể cả khi không đặt
        // exclude_pinned) → phải gọi riêng messages.getPinnedDialogs(folder_id=0) như tdesktop.
        let mut w = Writer::new(0xd6b94df2);
        w.i32(0);
        let pinned_res = match self.call(&w.0) {
            Ok(v) => {
                let mut c = self.cache.lock().unwrap();
                c.pinned_raw = v.clone();
                note_unread(&mut c.unread, &v["dialogs"]);
                v
            }
            Err(e) if e.code == 401 => return Err(e),
            Err(e) => {
                eprintln!("lotus: messages.getPinnedDialogs lỗi: {e} → dùng kết quả trước");
                self.cache.lock().unwrap().pinned_raw.clone()
            }
        };
        self.ingest(&pinned_res);
        let mut w = Writer::new(0xa0ee3b73);
        w.i32(0).i32(0).i32(0).u32(INPUT_PEER_EMPTY).i32(100).i32(0);
        let mut res = match self.call(&w.0) {
            Ok(v) => v,
            Err(e) if e.code == 401 => return Err(e),
            Err(e) => match self.cache.lock().unwrap().last_conversations.clone() {
                Some(v) => {
                    eprintln!("lotus: messages.getDialogs lỗi: {e} → dùng kết quả trước");
                    return Ok(v);
                }
                None => return Err(e),
            },
        };
        self.ingest(&res);
        let (full_at, main_full, side_cache) = {
            let mut c = self.cache.lock().unwrap();
            // Chỉ ghi số từ dữ liệu VỪA lấy; phần ghép từ lượt cũ bên dưới dùng số trong `unread`.
            note_unread(&mut c.unread, &res["dialogs"]);
            (c.full_at, c.main_full.clone(), c.side_full.clone())
        };
        let incremental = now_ms() - full_at < 300_000 && main_full.is_object();
        if incremental {
            // Trang đầu (mới hoạt động) + phần còn lại của lượt đầy đủ gần nhất.
            let have: HashSet<String> =
                res["dialogs"].as_array().into_iter().flatten().filter_map(|d| conv_of_peer(&d["peer"])).collect();
            for key in ["dialogs", "messages", "chats", "users"] {
                let old: Vec<Value> = main_full[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|d| key != "dialogs" || conv_of_peer(&d["peer"]).is_none_or(|c| !have.contains(&c)))
                    .cloned()
                    .collect();
                if let Some(dst) = res[key].as_array_mut() {
                    dst.extend(old);
                }
            }
        } else {
            self.dialogs_rest(&mut res);
        }
        // Tab "Mặc kệ" của Lotus = hội thoại bật Không làm phiền (messages.getDoNotDisturbDialogsWithOffset),
        // tab "Convo" = messages.getConvoDialogsWithOffset(from_common). Cả hai KHÔNG có trong getDialogs.
        // Nhánh phụ: lỗi thì bỏ qua, không chặn danh sách chính.
        let side = |what: &str, w: Writer| {
            self.call_retry(&w.0).unwrap_or_else(|e| {
                eprintln!("lotus: {what} lỗi: {e}");
                Value::Null
            })
        };
        let (ignored_res, convo_res) = if incremental {
            side_cache
        } else {
            let mut w = Writer::new(0xe254d65c);
            w.i32(0).i32(0).i32(100);
            let ignored_res = side("getDoNotDisturbDialogsWithOffset", w);
            self.ingest(&ignored_res);
            let mut w = Writer::new(0x7fc45f02);
            w.i32(1 << 1).i32(0).i32(100).u32(super::tl::BOOL_TRUE);
            let convo_res = side("getConvoDialogsWithOffset", w);
            self.ingest(&convo_res);
            // Danh bạ mới nhất để biết ai là người lạ; lỗi thì dùng bản đã có + cờ `contact` của user.
            if let Err(e) = self.contacts(false) {
                eprintln!("lotus: lấy danh bạ lỗi: {e}");
            }
            let mut c = self.cache.lock().unwrap();
            note_unread(&mut c.unread, &ignored_res["dialogs"]);
            note_unread(&mut c.unread, &convo_res["dialogs"]);
            c.full_at = now_ms();
            c.main_full = res.clone();
            c.side_full = (ignored_res.clone(), convo_res.clone());
            (ignored_res, convo_res)
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let (mut pinned, mut outside) = (Vec::new(), Vec::new());
        for (r, is_pinned, dnd_list) in [(&pinned_res, true, false), (&res, false, false), (&ignored_res, false, true), (&convo_res, false, false)] {
            let msgs = r["messages"].as_array().map(Vec::as_slice).unwrap_or_default();
            for d in r["dialogs"].as_array().into_iter().flatten() {
                if d["_"] != "dialog" {
                    continue;
                }
                let conv = match d["peer"]["_"].as_str() {
                    // peerUserAlias: chat 1-1 qua bí danh — vẫn là người dùng đó.
                    Some("peerUser" | "peerUserAlias") => i64v(&d["peer"]["user_id"]).to_string(),
                    Some("peerChat") => format!("-{}", i64v(&d["peer"]["chat_id"])),
                    Some("peerChannel") => format!("-100{}", i64v(&d["peer"]["channel_id"])),
                    _ => continue,
                };
                if !seen.insert(conv.clone()) {
                    continue;
                }
                // Hội thoại trong kho bảo mật: không hiện ở danh sách chính (chỉ khi mở khóa kho).
                if d["achive_secure_dialog"] == true || self.cache.lock().unwrap().vault_hidden.contains(&conv) {
                    continue;
                }
                if self.cache.lock().unwrap().is_outside(&conv) {
                    outside.push(conv);
                    continue;
                }
                if is_pinned || d["pinned"] == true {
                    pinned.push(conv.clone());
                }
                let mut o = self.dialog_json(&conv, d, msgs);
                o["isIgnored"] = json!(dnd_list || d["do_not_disturb"] == true);
                o["isConvo"] = json!(self.is_convo(&conv));
                out.push(o);
            }
        }
        let v = json!({ "conversations": out });
        let mut c = self.cache.lock().unwrap();
        if outside != c.outside {
            eprintln!("lotus: ẩn {} nhóm bạn không ở trong: {}", outside.len(), outside.join(" "));
            c.outside = outside;
        }
        c.pinned = pinned;
        c.last_conversations = Some(v.clone());
        Ok(v)
    }

    /// Máy chủ trả getDialogs theo trang (≈50 hội thoại, `messages.dialogsSlice` kèm `count`) → lấy tiếp các
    /// trang sau (offset = tin cuối của trang trước) và gộp vào `res`. Tối đa 20 trang; lỗi → giữ phần đã có.
    fn dialogs_rest(&self, res: &mut Value) {
        // `count` của Lotus = số hội thoại TRONG TRANG (không phải tổng) → cứ lấy tiếp tới khi trang rỗng
        // hoặc toàn hội thoại đã có.
        let mut seen: HashSet<String> =
            res["dialogs"].as_array().into_iter().flatten().filter_map(|d| conv_of_peer(&d["peer"])).collect();
        for _ in 0..20 {
            if res["_"] != "messages.dialogsSlice" || seen.is_empty() {
                return;
            }
            let Some(last) = res["dialogs"].as_array().and_then(|d| d.last()).cloned() else { return };
            let top = i64v(&last["top_message"]);
            let conv = conv_of_peer(&last["peer"]).unwrap_or_default();
            let date = res["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| i64v(&m["id"]) == top && self.conv_of_message(m).map(|c| c.0) == Some(conv.clone()))
                .map(|m| i64v(&m["date"]))
                .unwrap_or(0);
            let Some(peer) = self.peer(&conv) else { return };
            let mut w = Writer::new(0xa0ee3b73);
            w.i32(0).i32(date as i32).i32(top as i32);
            self.write_input_peer(&mut w, &peer);
            w.i32(100).i32(0);
            let page = match self.call_retry(&w.0) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("lotus: getDialogs trang sau lỗi: {e}");
                    return;
                }
            };
            self.ingest(&page);
            note_unread(&mut self.cache.lock().unwrap().unread, &page["dialogs"]);
            let fresh = page["dialogs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| conv_of_peer(&d["peer"]))
                .filter(|c| seen.insert(c.clone()))
                .count();
            eprintln!("lotus: getDialogs trang sau: {fresh} hội thoại mới");
            if fresh == 0 {
                return;
            }
            for key in ["dialogs", "messages", "chats", "users"] {
                if let (Some(dst), Some(src)) = (res[key].as_array_mut(), page[key].as_array()) {
                    dst.extend(src.iter().cloned());
                }
            }
        }
    }

    /// Gọi RPC; gặp FLOOD_WAIT_n (máy chủ giới hạn tần suất) → chờ n giây rồi thử lại một lần.
    fn call_retry(&self, q: &[u8]) -> Result<Value, RpcError> {
        match self.call(q) {
            Err(e) if e.message.starts_with("FLOOD_WAIT_") => {
                let secs: u64 = e.message["FLOOD_WAIT_".len()..].split(|c: char| !c.is_ascii_digit()).next().and_then(|n| n.parse().ok()).unwrap_or(5);
                eprintln!("lotus: máy chủ báo {} → chờ {}s rồi thử lại", e.message, secs.min(30) + 1);
                std::thread::sleep(Duration::from_secs(secs.min(30) + 1));
                self.call(q)
            }
            r => r,
        }
    }

    /// Danh sách hội thoại mà máy chủ không kèm hồ sơ người gửi tin cuối (vd kho bảo mật chỉ trả user của
    /// chính mình) → đọc 1 tin cuối của hội thoại đó (messages.getHistory trả kèm `users`) để có tên.
    /// Tối đa 10 hội thoại mỗi lượt cho đỡ bị FLOOD_WAIT.
    fn fill_missing_senders(&self, res: &Value) {
        let missing: Vec<String> = res["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| {
                let from = i64v(&m["from_id"]);
                from != 0 && !self.cache.lock().unwrap().users.contains_key(&from)
            })
            .filter_map(|m| self.conv_of_message(m).map(|c| c.0))
            .take(10)
            .collect();
        for conv in missing {
            let Some(peer) = self.peer(&conv) else { continue };
            let mut w = Writer::new(0xdcbb8260);
            self.write_input_peer(&mut w, &peer);
            w.i32(0).i32(0).i32(0).i32(1).i32(0).i32(0).i32(0);
            match self.call_retry(&w.0) {
                Ok(h) => self.ingest(&h),
                Err(e) => eprintln!("lotus: lấy người gửi tin cuối của {conv} lỗi: {e}"),
            }
        }
    }

    /// Hội thoại dạng Convo (chat `convo` của Lotus — thảo luận tách từ nhóm / cuộc gọi).
    fn is_convo(&self, conv: &str) -> bool {
        match parse_conv(conv) {
            Some(ConvRef::Chat(id)) => self.cache.lock().unwrap().chats.get(&id).is_some_and(|c| c["_"] == "convo"),
            _ => false,
        }
    }

    fn dialog_json(&self, conv: &str, d: &Value, msgs: &[Value]) -> Value {
        let group = conv.starts_with('-');
        let top = i64v(&d["top_message"]);
        let last = msgs
            .iter()
            .find(|m| i64v(&m["id"]) == top && self.conv_of_message(m).map(|c| c.0).as_deref() == Some(conv))
            .and_then(|m| self.message_json(m));
        let mut o = last.unwrap_or_else(|| {
            json!({ "convId": conv, "threadType": if group { 1 } else { 0 }, "ts": 0, "content": "", "type": "text" })
        });
        // Nhóm: tên người gửi tin cuối (GUI hiện "Tên: nội dung"); `name` bên dưới thành tên hội thoại.
        if group {
            if o["fromId"].as_str() == Some(self.my_id().to_string().as_str()) {
                o["senderIsMe"] = json!(true);
            } else if let Some(n) = o["name"].as_str().filter(|n| !n.is_empty()) {
                o["senderName"] = json!(n);
            }
        }
        o["name"] = json!(self.conv_name(conv));
        o["avatar"] = json!(self.conv_avatar(conv));
        // Nhóm riêng tư / công khai (cờ private_chat của chat / channel Lotus; Convo không có cờ này).
        if let Some(ConvRef::Chat(id) | ConvRef::Channel(id)) = parse_conv(conv) {
            let c = self.cache.lock().unwrap();
            if let Some(ch) = c.chats.get(&id).filter(|ch| ch["_"] == "chat" || ch["_"] == "channel") {
                o["groupPrivacy"] = json!(if ch["private_chat"] == true { "private" } else { "public" });
            }
        }
        o["unread"] = json!(d["unread_count"].as_i64().unwrap_or(0));
        o["lastReadTs"] = json!(0);
        o["isOa"] = json!(false);
        o["isStranger"] = json!(match parse_conv(conv) {
            Some(ConvRef::User(id)) => {
                let c = self.cache.lock().unwrap();
                c.users.get(&id).is_some_and(|u| is_stranger(u, c.contacts.contains(&id)))
            }
            _ => false,
        });
        o["messageCount"] = json!(1);
        o
    }

    /// Lịch sử tin trước mốc `before_ts` (ms; 0 = mới nhất). Máy chủ Lotus BỎ QUA `offset_date` (trả lại
    /// đúng trang mới nhất) → đổi mốc thời gian ra `offset_id` = id nhỏ nhất của tin có đúng mốc đó (đã ghi
    /// lại khi trả các trang trước). Không tra được mới đành dùng offset_date.
    fn history(&self, conv: &str, limit: i32, before_ts: i64) -> Result<Value, RpcError> {
        let offset_id = if before_ts > 0 {
            self.cache.lock().unwrap().id_at_ts.get(&(conv.to_string(), before_ts)).copied().unwrap_or(0)
        } else {
            0
        };
        let date = if offset_id > 0 { 0 } else { before_ts / 1000 };
        self.history_page(conv, limit, offset_id, date)
    }

    /// Một trang getHistory theo `offset_id` (tin có id < offset_id; 0 = mới nhất) / `offset_date` (giây).
    fn history_page(&self, conv: &str, limit: i32, offset_id: i64, offset_date: i64) -> Result<Value, RpcError> {
        let raw = self.history_raw(conv, limit.clamp(1, 100), offset_id, offset_date, 0)?;
        let min_id = raw.iter().map(|m| i64v(&m["id"])).filter(|&id| id > 0).min().unwrap_or(0);
        let msgs = self.convert_page(conv, &raw);
        Ok(json!({ "total": msgs.len(), "messages": msgs, "minId": min_id }))
    }

    /// Một lượt messages.getHistory (tin mới → cũ) + ghi (mốc thời gian → id) để phân trang. `add_offset` âm = lùi về
    /// phía tin mới hơn `offset_id` chừng ấy tin.
    fn history_raw(&self, conv: &str, limit: i32, offset_id: i64, offset_date: i64, add_offset: i32) -> Result<Vec<Value>, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let mut w = Writer::new(0xdcbb8260);
        self.write_input_peer(&mut w, &peer);
        w.i32(offset_id as i32).i32(offset_date as i32).i32(add_offset).i32(limit).i32(0).i32(0).i32(0);
        let res = match self.call_retry(&w.0) {
            Ok(res) => res,
            Err(e) => {
                if conv.starts_with('-') && is_access_denied(&e) {
                    eprintln!("lotus: không đọc được tin của nhóm {conv} ({e}) → coi như không ở trong nhóm");
                    let mut c = self.cache.lock().unwrap();
                    c.no_access.insert(conv.to_string());
                    c.conv_at = 0;
                    drop(c);
                    self.broadcast_unread(&[(conv.to_string(), 0)]);
                }
                return Err(e);
            }
        };
        self.cache.lock().unwrap().no_access.remove(conv);
        self.ingest(&res);
        dump_raw("history", &res["messages"]);
        let raw: Vec<Value> = res["messages"].as_array().cloned().unwrap_or_default();
        let mut c = self.cache.lock().unwrap();
        for m in &raw {
            let (ts, id) = (i64v(&m["date"]) * 1000, i64v(&m["id"]));
            if ts > 0 && id > 0 {
                let e = c.id_at_ts.entry((conv.to_string(), ts)).or_insert(id);
                *e = (*e).min(id);
            }
        }
        Ok(raw)
    }

    /// Đoạn lịch sử quanh tin `id` (nửa mới hơn, nửa cũ hơn) — nhảy thẳng tới tin cũ.
    fn history_around(&self, conv: &str, id: i64, limit: i32) -> Result<Value, RpcError> {
        let half = (limit / 2).clamp(5, 50);
        let raw = self.history_raw(conv, half * 2, id, 0, -half)?;
        // `offset_id` không gồm chính tin đó, nên thấy nó trong trang = máy chủ có tính `add_offset`.
        if has_id(&raw, id) {
            let newer = raw.iter().filter(|m| i64v(&m["id"]) > id).count() as i32;
            return Ok(json!({ "messages": self.convert_page(conv, &raw), "hasNewer": newer >= half - 1 }));
        }
        let older = self.history_raw(conv, half, id + 1, 0, 0)?;
        if !has_id(&older, id) {
            return Ok(json!({ "messages": [], "hasNewer": false })); // tin đã bị xoá
        }
        let (mut all, has_newer) = newer_page(id, half, |offset, add| self.history_raw(conv, half, offset, 0, add))?;
        all.extend(older);
        Ok(json!({ "messages": self.convert_page(conv, &all), "hasNewer": has_newer }))
    }

    /// Trang tin ngay SAU tin `id` (mới hơn), mới → cũ.
    fn history_after(&self, conv: &str, id: i64, limit: i32) -> Result<Value, RpcError> {
        let limit = limit.clamp(1, 100);
        let (raw, has_newer) = newer_page(id, limit, |offset, add| self.history_raw(conv, limit, offset, 0, add))?;
        Ok(json!({ "messages": self.convert_page(conv, &raw), "hasNewer": has_newer }))
    }

    /// Chuyển một trang tin (máy chủ trả mới → cũ): ghi tóm tắt CẢ trang trước (tin được trả lời thường
    /// cũ hơn tin trả lời), tin được trả lời nằm ngoài trang → xin riêng một lượt messages.getMessages.
    fn convert_page(&self, conv: &str, raw: &[Value]) -> Vec<Value> {
        self.learn_stickers(raw);
        for m in raw.iter().rev() {
            let _ = self.message_json(m);
        }
        let missing: Vec<i32> = {
            let c = self.cache.lock().unwrap();
            let mut ids: Vec<i32> = raw
                .iter()
                .map(|m| i64v(&m["reply_to_msg_id"]))
                .filter(|&r| r > 0 && !c.msg_summary.contains_key(&format!("{conv}:{r}")))
                .map(|r| r as i32)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        // messages.getMessages chỉ dùng cho DM / nhóm thường (channel cần channels.getMessages).
        if !missing.is_empty() && !conv.starts_with("-100") {
            let mut w = Writer::new(0x63c66506);
            w.u32(super::tl::VECTOR).i32(missing.len() as i32);
            for id in &missing {
                w.u32(0xa676a322).i32(*id); // inputMessageID
            }
            match self.call(&w.0) {
                Ok(res) => {
                    self.ingest(&res);
                    for m in res["messages"].as_array().into_iter().flatten() {
                        let _ = self.message_json(m);
                    }
                }
                Err(e) => eprintln!("lotus: messages.getMessages (tin được trả lời) lỗi: {e}"),
            }
        }
        raw.iter().filter_map(|m| self.message_json(m)).collect()
    }

    /// messages.search theo bộ lọc (ảnh+video / tài liệu / link) → {messages, hasMore} như GET /messages.
    ///
    /// Đặc điểm máy chủ Lotus (đo trên dữ liệu thật): chỉ trả tin khi offset_id ≠ 0 (0 = rỗng) → trang đầu
    /// dùng i32::MAX, trang sau đổi `before_ts` ra id; `count` không tin được (dao động theo cỡ trang) → không
    /// trả tổng, chỉ báo còn nữa không: `messages.messages` = đã hết, `messagesSlice` = có thể còn.
    /// Gọi dồn dập → FLOOD_WAIT nên kết quả được nhớ 60 giây.
    fn search_filter(&self, conv: &str, filter: u32, limit: i32, before_ts: i64) -> Result<Value, RpcError> {
        let key = format!("{conv}:{filter:x}:{limit}:{before_ts}");
        let now = now_ms();
        if let Some((at, v)) = self.cache.lock().unwrap().search_cache.get(&key) {
            if now - at < 60_000 {
                return Ok(v.clone());
            }
        }
        let offset_id = if before_ts > 0 {
            match self.cache.lock().unwrap().id_at_ts.get(&(conv.to_string(), before_ts)).copied() {
                Some(id) => id,
                None => return Ok(json!({ "messages": [], "hasMore": false })),
            }
        } else {
            i32::MAX as i64
        };
        let limit = limit.clamp(1, 100);
        let mut res = self.search_raw(conv, filter, limit, offset_id)?;
        // Trang đầu đôi khi rỗng nhất thời (vừa bị FLOOD_WAIT) dù hội thoại có tin → thử lại một lần.
        if before_ts == 0 && res["messages"].as_array().is_none_or(|a| a.is_empty()) {
            std::thread::sleep(Duration::from_secs(1));
            res = self.search_raw(conv, filter, limit, offset_id)?;
        }
        let raw = res["messages"].as_array().cloned().unwrap_or_default();
        // `messagesSlice` = có thể còn; trang hụt quá nửa (hội thoại ít tin) coi như hết.
        let has_more = res["_"] != "messages.messages" && raw.len() * 2 >= limit as usize;
        let msgs = self.convert_page(conv, &raw);
        let v = json!({ "messages": msgs, "hasMore": has_more });
        if raw.is_empty() {
            return Ok(v); // không nhớ kết quả rỗng
        }
        let mut c = self.cache.lock().unwrap();
        c.search_cache.retain(|_, (at, _)| now - *at < 60_000);
        c.search_cache.insert(key, (now, v.clone()));
        Ok(v)
    }

    /// Tin của tôi đã được đọc tới đâu: `{supported, maxId}`.
    fn read_state(&self, conv: &str) -> Result<Value, RpcError> {
        if conv == self.my_id().to_string() {
            return Ok(json!({ "supported": false })); // chỉ có mình tôi
        }
        let known = self.cache.lock().unwrap().unread.get(conv).map_or(0, |u| u.out_max);
        if known > 0 {
            return Ok(json!({ "supported": true, "maxId": known }));
        }
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let mut w = Writer::new(0xe470bcfd); // messages.getPeerDialogs
        w.u32(VECTOR).i32(1).u32(0xfcaafeb7); // inputDialogPeer
        self.write_input_peer(&mut w, &peer);
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        let max = res["dialogs"].as_array().into_iter().flatten().map(|d| i64v(&d["read_outbox_max_id"])).max().unwrap_or(0);
        if let Some(u) = self.cache.lock().unwrap().unread.get_mut(conv) {
            u.out_max = u.out_max.max(max);
        }
        Ok(json!({ "supported": true, "maxId": max }))
    }

    /// Ai đã đọc tin `id` của tôi: `{readers: [{userId, name, avatar, at}], note?}` (`at` ms, 0 = không rõ).
    fn readers(&self, conv: &str, id: i64) -> Result<Value, RpcError> {
        let reader = |uid: i64, at: i64| json!({ "userId": uid.to_string(), "name": self.user_name(uid), "avatar": self.user_avatar(uid), "at": at * 1000 });
        if let Some(ConvRef::User(uid)) = parse_conv(conv) {
            // Chat riêng: máy chủ chỉ cho biết đã đọc tới tin nào, không kèm giờ.
            let read = i64v(&self.read_state(conv)?["maxId"]) >= id;
            return Ok(json!({ "readers": if read { vec![reader(uid, 0)] } else { vec![] } }));
        }
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let mut w = Writer::new(0xe8db36e3); // messages.getMessageReadParticipants
        self.write_input_peer(&mut w, &peer);
        w.i32(id as i32);
        let raw = match self.client()?.invoke_raw(&w.0) {
            Ok(raw) => raw,
            Err(e) => return read_note(&e.message).map(|note| json!({ "readers": [], "note": note })).ok_or(e),
        };
        let mut list = read_participants(&raw).ok_or_else(|| RpcError { code: -1, message: "không đọc được danh sách người đã xem".into() })?;
        list.retain(|r| r.0 != self.my_id());
        list.sort_by_key(|r| std::cmp::Reverse(r.1));
        // Máy chủ chỉ trả id → người chưa gặp thì đọc danh sách thành viên để có tên.
        let stranger = { let c = self.cache.lock().unwrap(); list.iter().any(|r| !c.users.contains_key(&r.0)) };
        if stranger {
            let _ = self.group_full(conv);
        }
        Ok(json!({ "readers": list.into_iter().map(|(uid, at)| reader(uid, at)).collect::<Vec<_>>() }))
    }

    /// Các tin đang ghim trong hội thoại (tin mới trước), cùng dạng với GET /messages. App Lotus lấy danh sách này bằng
    /// messages.search với bộ lọc ghim; thông tin đầy đủ của người / nhóm chỉ mang MỘT tin ghim gần nhất → dùng để
    /// bù khi kết quả tìm thiếu.
    fn pinned_messages(&self, conv: &str) -> Result<Value, RpcError> {
        let known = || {
            let c = self.cache.lock().unwrap();
            let fresh = c.pin_lists_at.get(conv).is_some_and(|at| now_ms() - at < PIN_LIST_TTL_MS);
            c.pin_lists.get(conv).filter(|_| fresh).map(|msgs| json!({ "messages": msgs }))
        };
        if let Some(v) = known() {
            return Ok(v);
        }
        let _one = self.pin_fetch_gate.lock().unwrap();
        if let Some(v) = known() {
            return Ok(v); // lượt đang chờ trước mình vừa lấy xong
        }
        let msgs = self.fetch_pinned_messages(conv)?;
        let mut c = self.cache.lock().unwrap();
        c.pin_lists.insert(conv.to_string(), msgs.clone());
        c.pin_lists_at.insert(conv.to_string(), now_ms());
        drop(c);
        Ok(json!({ "messages": msgs }))
    }

    /// Có update ghim của hội thoại → bỏ bản nhớ danh sách tin ghim (trừ khi Locord vừa tự cập nhật nó).
    fn forget_pins(&self, conv: &str) {
        let mut c = self.cache.lock().unwrap();
        if c.pin_hold.get(conv).is_some_and(|until| *until > now_ms()) {
            return;
        }
        c.pin_hold.remove(conv);
        c.pin_lists.remove(conv);
    }

    /// Áp một sự kiện ghim / bỏ ghim tin `id` (loại ghim `ty`, 0 = không rõ) vào danh sách đang nhớ để GUI thấy
    /// ngay, không phải hỏi lại máy chủ. Tin mới được ghim mà chưa có trong danh sách → bỏ bản nhớ (lượt GUI hỏi
    /// kế tiếp sẽ lấy từ máy chủ; ở đây là luồng nhận update, không gọi RPC được).
    fn apply_pin_event(&self, conv: &str, id: i64, pinned: bool, ty: i64) {
        if id <= 0 {
            return self.forget_pins(conv);
        }
        // Loại ghim riêng (1 / 17) hoặc lệnh gỡ ghim riêng (2 / 12) — sự kiện có thể mang một trong hai.
        let only_me = matches!(ty, 1 | 17 | 2 | 12);
        let missing = {
            let mut c = self.cache.lock().unwrap();
            let Some(list) = c.pin_lists.get_mut(conv) else { return };
            let at = list.iter().position(|j| i64v(&j["msgId"]) == id);
            match (at, pinned) {
                (Some(ix), true) => {
                    // Thêm một ghim chung lên tin đang ghim riêng → tin thành ghim chung.
                    if ty != 0 && !only_me {
                        list[ix]["pinOnlyMe"] = json!(false);
                    }
                    false
                }
                (Some(ix), false) => {
                    // Gỡ ghim riêng của một tin còn đang ghim chung (hoặc ngược lại) thì tin vẫn ở lại.
                    if ty == 0 || (list[ix]["pinOnlyMe"] == true) == only_me {
                        list.remove(ix);
                    }
                    false
                }
                (None, pinned) => pinned,
            }
        };
        if missing {
            self.forget_pins(conv);
        }
    }

    /// Tin bị xoá → rút khỏi các danh sách tin ghim đang nhớ. `conv` = None: id của chat riêng / nhóm thường (dùng
    /// chung một dãy id) → mọi hội thoại không phải siêu nhóm. Trả các hội thoại có thay đổi.
    fn drop_deleted_pins(&self, conv: Option<&str>, ids: &[i64]) -> Vec<String> {
        let mut c = self.cache.lock().unwrap();
        let mut changed = Vec::new();
        for (k, list) in c.pin_lists.iter_mut() {
            if conv.map_or(k.starts_with("-100"), |conv| conv != k) {
                continue;
            }
            let before = list.len();
            list.retain(|j| !ids.contains(&i64v(&j["msgId"])));
            if list.len() != before {
                changed.push(k.clone());
            }
        }
        changed
    }

    fn fetch_pinned_messages(&self, conv: &str) -> Result<Vec<Value>, RpcError> {
        let search = || self.search_raw(conv, FILTER_PINNED, 100, i32::MAX as i64).map(|r| r["messages"].as_array().cloned().unwrap_or_default());
        let mut found = search();
        let latest = self.latest_pins(conv);
        // Kết quả tìm đôi khi rỗng nhất thời (vừa bị FLOOD_WAIT) dù rõ ràng có tin ghim → thử lại một lần.
        if found.as_ref().map_or(true, Vec::is_empty) && latest.as_ref().is_ok_and(|ids| !ids.is_empty()) {
            found = search();
        }
        let (mut raw, ids) = match (found, latest) {
            (Ok(raw), Ok(ids)) => (raw, ids),
            (Ok(raw), Err(e)) => {
                eprintln!("lotus: đọc tin ghim gần nhất lỗi: {e}");
                (raw, Vec::new())
            }
            (Err(e), Ok(ids)) if !ids.is_empty() => {
                eprintln!("lotus: tìm tin ghim lỗi, chỉ có tin gần nhất: {e}");
                (Vec::new(), ids)
            }
            (Err(e), _) => return Err(e),
        };
        let missing: Vec<i64> = ids.into_iter().filter(|id| !has_id(&raw, *id)).collect();
        if !missing.is_empty() {
            match self.messages_by_id(conv, &missing) {
                Ok(more) => raw.extend(more),
                Err(e) if raw.is_empty() => return Err(e),
                Err(e) => eprintln!("lotus: đọc tin ghim lỗi: {e}"),
            }
        }
        raw.sort_by_key(|m| std::cmp::Reverse(i64v(&m["id"])));
        // `pinOnlyMe`: tin tôi ghim riêng cho mình (GUI gắn nhãn "riêng tôi").
        let msgs: Vec<Value> = raw
            .iter()
            .filter_map(|m| {
                let mut j = self.message_json(m)?;
                j["pinOnlyMe"] = json!(pinned_only_me(m, i64v(&m["id"])).unwrap_or(false));
                Some(j)
            })
            .filter(|j| j["convId"] == conv)
            .collect();
        Ok(msgs)
    }

    /// Đọc một số tin theo id.
    fn messages_by_id(&self, conv: &str, ids: &[i64]) -> Result<Vec<Value>, RpcError> {
        let mut w = match self.peer(conv) {
            Some(Peer::Channel { id, hash, ty, board }) => {
                let mut w = Writer::new(0xad8c9a23); // channels.getMessages
                w.u32(INPUT_CHANNEL).i32(id as i32).i64(hash).i32(ty).string(&board);
                w
            }
            _ => Writer::new(0x63c66506), // messages.getMessages
        };
        w.u32(super::tl::VECTOR).i32(ids.len() as i32);
        for id in ids {
            w.u32(0xa676a322).i32(*id as i32); // inputMessageID
        }
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        Ok(res["messages"].as_array().cloned().unwrap_or_default())
    }

    /// Id (các) tin ghim gần nhất ghi trong userFull / chatFull / channelFull.
    fn latest_pins(&self, conv: &str) -> Result<Vec<i64>, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let w = match &peer {
            Peer::User { id, hash } => {
                let mut w = Writer::new(0xca30a5b1); // users.getFullUser
                if *id == self.my_id() {
                    w.u32(INPUT_USER_SELF);
                } else {
                    w.u32(0xd8292816).i32(*id as i32).i64(*hash); // inputUser
                }
                w
            }
            Peer::Chat { id } => {
                let mut w = Writer::new(0x3b831c66); // messages.getFullChat
                w.i32(*id as i32);
                w
            }
            Peer::Channel { id, hash, ty, board } => {
                let mut w = Writer::new(0x08736a09); // channels.getFullChannel
                w.u32(INPUT_CHANNEL).i32(*id as i32).i64(*hash).i32(*ty).string(board);
                w
            }
        };
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        dump_raw("full", &res);
        Ok(pinned_ids(if res["full_chat"].is_object() { &res["full_chat"] } else { &res }))
    }

    /// Tìm tin theo nội dung (ô tìm kiếm trên thanh tiêu đề): trong một hội thoại → messages.search (bộ lọc
    /// rỗng); mọi hội thoại → messages.searchGlobal. Trả {messages:[{convId, threadType, msgId, cliMsgId, name,
    /// fromId, colorId, avatar, text, ts}]} như zca-server.
    fn search_text(&self, query: &str, thread: &str, limit: i32) -> Result<Value, RpcError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(json!({ "messages": [] }));
        }
        // Lotus không nhận từ khoá trong messages.search của một hội thoại (lỗi OTHER) → luôn tìm toàn bộ
        // bằng messages.searchGlobal; tìm trong một hội thoại = lọc kết quả theo hội thoại đó.
        let mut w = Writer::new(0xbf7225a4);
        let fetch = if thread.is_empty() { limit.clamp(1, 100) } else { 100 };
        w.i32(0).string(query).i32(0).u32(INPUT_PEER_EMPTY).i32(0).i32(fetch);
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        let hits: Vec<Value> = res["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| self.message_json(m))
            .filter(|j| thread.is_empty() || j["convId"] == thread)
            .take(limit.max(1) as usize)
            .map(|j| {
                let ty = j["type"].as_str().unwrap_or("text");
                let text = j["content"].as_str().map(str::to_string).unwrap_or_else(|| summary_of(ty, &j["content"]));
                json!({
                    "convId": j["convId"], "threadType": j["threadType"], "msgId": j["msgId"], "cliMsgId": j["cliMsgId"],
                    "name": j["name"], "fromId": j["fromId"], "colorId": j["fromId"], "avatar": j["avatar"],
                    "text": text, "ts": j["ts"],
                })
            })
            .collect();
        Ok(json!({ "messages": hits }))
    }

    /// Một lượt messages.search (tin có id < offset_id) — trả JSON thô của máy chủ. Giãn các lượt cách nhau
    /// ≥ 1 giây; ghi (mốc thời gian → id) để trang sau phân trang theo id.
    fn search_raw(&self, conv: &str, filter: u32, limit: i32, offset_id: i64) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        {
            let mut last = self.search_gate.lock().unwrap();
            let wait = 1000 - (now_ms() - *last);
            if wait > 0 {
                std::thread::sleep(Duration::from_millis(wait as u64));
            }
            *last = now_ms();
        }
        let mut w = Writer::new(0x8614ef68);
        w.i32(0);
        self.write_input_peer(&mut w, &peer);
        w.string("").u32(filter).i32(0).i32(0).i32(offset_id as i32).i32(0).i32(limit).i32(0).i32(0).i32(0);
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        if std::env::var_os("LOTUS_SEARCH_LOG").is_some() {
            eprintln!(
                "lotus: search {conv} filter={filter:x} limit={limit} offset={offset_id} → {} count={} n={}",
                res["_"], res["count"], res["messages"].as_array().map_or(0, Vec::len)
            );
        }
        let mut c = self.cache.lock().unwrap();
        for m in res["messages"].as_array().into_iter().flatten() {
            let (ts, id) = (i64v(&m["date"]) * 1000, i64v(&m["id"]));
            if ts > 0 && id > 0 {
                let e = c.id_at_ts.entry((conv.to_string(), ts)).or_insert(id);
                *e = (*e).min(id);
            }
        }
        Ok(res)
    }

    /// Link mời vào nhóm: link đang có (chatFull.exported_invite) → không có thì tạo (messages.exportChatInvite).
    fn invite_link(&self, conv: &str) -> Result<String, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        if let Some(ConvRef::Chat(id)) = parse_conv(conv) {
            let mut w = Writer::new(0x3b831c66);
            w.i32(id as i32);
            let res = self.call(&w.0)?;
            self.ingest(&res);
            if let Some(link) = res["full_chat"]["exported_invite"]["link"].as_str().filter(|l| !l.is_empty()) {
                return Ok(link.to_string());
            }
        }
        let mut w = Writer::new(0x14b9bcd7);
        w.i32(0);
        self.write_input_peer(&mut w, &peer);
        let res = self.call(&w.0)?;
        res["link"]
            .as_str()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .ok_or_else(|| RpcError { code: 400, message: "máy chủ không trả link mời".into() })
    }

    /// Nhóm thường: messages.getFullChat → (thông tin nhóm, danh sách thành viên kèm tên/avatar).
    fn group_full(&self, conv: &str) -> Result<(Value, Vec<Value>), RpcError> {
        let Some(ConvRef::Chat(id)) = parse_conv(conv) else {
            // Channel / siêu nhóm: chưa nối channels.getParticipants → chỉ trả tên + avatar.
            let info = json!({ "groupId": conv, "name": self.conv_name(conv), "avt": self.conv_avatar(conv), "memberIds": [] });
            return Ok((info, Vec::new()));
        };
        let mut w = Writer::new(0x3b831c66);
        w.i32(id as i32);
        let res = self.call(&w.0)?;
        self.ingest(&res);
        let full = &res["full_chat"];
        let parts = full["participants"]["participants"].as_array().cloned().unwrap_or_default();
        let mut admins = Vec::new();
        let mut creator = String::new();
        let members: Vec<Value> = parts
            .iter()
            .map(|p| {
                let uid = i64v(&p["user_id"]);
                match p["_"].as_str().unwrap_or("") {
                    "chatParticipantCreator" => creator = uid.to_string(),
                    "chatParticipantAdmin" => admins.push(uid.to_string()),
                    _ => {}
                }
                self.profile(uid)
            })
            .collect();
        let ids: Vec<String> = members.iter().filter_map(|m| m["userId"].as_str().map(str::to_string)).collect();
        let info = json!({
            "groupId": conv, "name": self.conv_name(conv), "avt": self.conv_avatar(conv),
            "desc": full["about"].as_str().unwrap_or(""), "memberIds": ids, "totalMember": ids.len(),
            "creatorId": creator, "adminIds": admins,
            "groupPrivacy": match self.cache.lock().unwrap().chats.get(&id) {
                Some(ch) if ch["_"] == "chat" => json!(if ch["private_chat"] == true { "private" } else { "public" }),
                _ => Value::Null,
            },
        });
        Ok((info, members))
    }

    fn send_text(&self, conv: &str, text: &str, reply_to: i64) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let random_id = i64::from_le_bytes(super::crypto::random_bytes(8).try_into().unwrap());
        let mut w = Writer::new(0x520c3870);
        w.i32(if reply_to > 0 { 1 } else { 0 });
        self.write_input_peer(&mut w, &peer);
        if reply_to > 0 {
            w.i32(reply_to as i32);
        }
        w.string(text).i64(random_id);
        let res = self.call(&w.0)?;
        Ok(self.emit_sent(conv, text, &res, reply_to))
    }

    /// Sửa chữ của tin mình đã gửi (messages.editMessage).
    fn edit_message(&self, conv: &str, id: i64, text: &str) -> Result<Value, RpcError> {
        if id <= 0 || text.trim().is_empty() {
            return Err(RpcError { code: 400, message: "thiếu tin cần sửa hoặc nội dung mới".into() });
        }
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        match self.call_retry(&edit_query(|w| self.write_input_peer(w, &peer), id as i32, text)) {
            Ok(res) => self.on_update(&res),
            Err(e) if e.message.contains("MESSAGE_NOT_MODIFIED") => {}
            Err(e) => {
                eprintln!("lotus: editMessage lỗi: {e}");
                return Err(e);
            }
        }
        Ok(json!({ "ok": true }))
    }

    /// Thu hồi tin (xoá với mọi người): siêu nhóm dùng channels.deleteMessages, còn lại messages.deleteMessages.
    fn delete_message(&self, conv: &str, id: i64) -> Result<Value, RpcError> {
        if id <= 0 {
            return Err(RpcError { code: 400, message: "tin này chưa có trên máy chủ".into() });
        }
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let res = self.call_retry(&delete_query(&peer, id as i32)).inspect_err(|e| eprintln!("lotus: deleteMessages lỗi: {e}"))?;
        // Máy chủ báo không xoá tin nào → hỏi lại xem tin còn đó không, đừng báo thu hồi khi người khác vẫn thấy.
        if i64v(&res["pts_count"]) == 0 {
            let left = self.messages_by_id(conv, &[id])?;
            if left.iter().any(|m| i64v(&m["id"]) == id && m["_"] != "messageEmpty") {
                let message = "Lotus không cho thu hồi tin này (quá hạn hoặc không phải tin của bạn)".into();
                return Err(RpcError { code: 400, message });
            }
        }
        self.messages_deleted(Some(conv), &[id]);
        Ok(json!({ "ok": true }))
    }

    /// Tin đã bị xoá trên máy chủ → dọn bản nhớ và báo GUI. `conv` = None: update của chat riêng / nhóm thường chỉ
    /// có id (dùng chung một dãy id) → tra hội thoại theo các tin đã thấy.
    fn messages_deleted(&self, conv: Option<&str>, ids: &[i64]) {
        let gone: Vec<(String, i64)> = {
            let mut c = self.cache.lock().unwrap();
            let gone: Vec<(String, i64)> = match conv {
                Some(conv) => ids.iter().map(|id| (conv.to_string(), *id)).collect(),
                None => c
                    .msg_summary
                    .keys()
                    .filter_map(|k| k.rsplit_once(':'))
                    .filter(|(conv, _)| !conv.starts_with("-100"))
                    .filter_map(|(conv, id)| Some((conv.to_string(), id.parse().ok()?)))
                    .filter(|(_, id)| ids.contains(id))
                    .collect(),
            };
            for (conv, id) in &gone {
                c.msg_summary.remove(&format!("{conv}:{id}"));
                c.unread_dirty.insert(conv.clone());
                let prefix = format!("{conv}:");
                c.search_cache.retain(|k, _| !k.starts_with(&prefix));
            }
            c.conv_at = 0; // có thể là tin cuối ở danh sách hội thoại
            gone
        };
        for (conv, id) in gone {
            let id = id.to_string();
            self.broadcast("undo", &json!({ "convId": conv, "msgId": id, "cliMsgId": id }));
        }
        // Id chat riêng / nhóm thường không trùng nhau, nhưng siêu nhóm phải đúng hội thoại.
        for conv in self.drop_deleted_pins(conv.filter(|c| c.starts_with("-100")), ids) {
            self.broadcast("pinned_messages", &json!({ "convId": conv }));
        }
    }

    /// Chuyển tiếp các tin `(id, chữ)` (messages.forwardMessages): máy chủ chép nguyên tin, kể cả ảnh / tệp, và ghi
    /// nguồn. Máy chủ từ chối cả loạt → thử từng tin; vẫn từ chối mà tin có chữ → gửi lại phần chữ như tin mới,
    /// trừ khi nơi gốc cấm chuyển tiếp.
    fn forward_messages(&self, from: &str, messages: &[(i64, String)], to: &str) -> Result<(), RpcError> {
        let ids: Vec<i32> = messages.iter().map(|m| m.0 as i32).collect();
        if ids.is_empty() || ids.iter().any(|id| *id <= 0) {
            return Err(RpcError { code: 400, message: "tin này chưa có trên máy chủ".into() });
        }
        let refused = match self.forward_ids(from, &ids, to) {
            Ok(()) => return Ok(()),
            Err(e) if can_resend_as_text(&e) => e,
            Err(e) => return Err(e),
        };
        let mut lost = Vec::new();
        for (id, text) in messages {
            let mut res = if ids.len() > 1 { self.forward_ids(from, &[*id as i32], to) } else { Err(refused.clone()) };
            if res.as_ref().is_err_and(can_resend_as_text) && !text.trim().is_empty() {
                res = self.send_text(to, text, 0).map(|_| ());
            }
            if let Err(e) = res {
                lost.push(e.message);
            }
        }
        match lost.first() {
            None => Ok(()),
            Some(e) if messages.len() > 1 => {
                Err(RpcError { code: 400, message: format!("{}/{} tin không chuyển được: {e}", lost.len(), messages.len()) })
            }
            Some(e) => Err(RpcError { code: 400, message: e.clone() }),
        }
    }

    fn forward_ids(&self, from: &str, ids: &[i32], to: &str) -> Result<(), RpcError> {
        let unknown = || RpcError { code: 404, message: "không rõ hội thoại".into() };
        let (source, target) = (self.peer(from).ok_or_else(unknown)?, self.peer(to).ok_or_else(unknown)?);
        let random: Vec<i64> = ids.iter().map(|_| i64::from_le_bytes(super::crypto::random_bytes(8).try_into().unwrap())).collect();
        let q = forward_query(|w| self.write_input_peer(w, &source), ids, &random, |w| self.write_input_peer(w, &target));
        let res = self.call_retry(&q).inspect_err(|e| eprintln!("lotus: forwardMessages ({} tin) lỗi: {e}", ids.len()))?;
        self.on_update(&res);
        Ok(())
    }

    /// Kết quả gửi tin: máy chủ trả updateShortSentMessage (DM) hoặc updates (nhóm) → hiện tin của mình ngay.
    fn emit_sent(&self, conv: &str, text: &str, res: &Value, reply_to: i64) -> Value {
        let msg_id = match res["_"].as_str().unwrap_or("") {
            "updateShortSentMessage" => {
                let to = match self.peer(conv) {
                    Some(Peer::User { id, .. }) => json!({ "_": "peerUser", "user_id": id }),
                    Some(Peer::Chat { id }) => json!({ "_": "peerChat", "chat_id": id }),
                    Some(Peer::Channel { id, .. }) => json!({ "_": "peerChannel", "channel_id": id }),
                    None => Value::Null,
                };
                let m = json!({ "_": "message", "out": true, "id": res["id"], "date": res["date"], "message": text,
                                "from_id": self.my_id(), "to_id": to, "media": res["media"], "entities": res["entities"],
                                // Gói xác nhận rút gọn không nhắc lại tin được trả lời.
                                "reply_to_msg_id": reply_to });
                self.emit_message(&m);
                res["id"].clone()
            }
            _ => {
                self.on_update(res);
                Value::Null
            }
        };
        json!({ "ok": true, "msgId": msg_id, "cliMsgId": msg_id })
    }

    // ---- gửi ảnh / tệp ----

    /// Gửi lần lượt từng tệp (giữ đúng thứ tự); chú thích đi kèm tệp đầu tiên gửi được. Tệp lỗi không chặn
    /// tệp sau: liệt kê ở `failed` như zca-server. Lỗi hết → Err.
    fn send_attachments(&self, conv: &str, text: &str, items: &[Value], upload_id: &str) -> Result<Value, RpcError> {
        let bad = |message: String| RpcError { code: 400, message };
        if self.peer(conv).is_none() {
            return Err(RpcError { code: 404, message: "không rõ hội thoại".into() });
        }
        let mut failed: Vec<String> = Vec::new();
        let mut ready: Vec<Outgoing> = Vec::new();
        for item in items {
            let Some((src, name)) = upload::source(item) else { continue };
            match upload::prepare(&src, &name) {
                Ok(mut o) => {
                    if item["animation"] == true {
                        match o.mime {
                            "video/mp4" => o.media = Media::Animation { w: i64v(&item["width"]) as i32, h: i64v(&item["height"]) as i32 },
                            _ if !matches!(o.media, Media::Gif { .. }) => {
                                failed.push("nguồn không trả về ảnh động".into());
                                continue;
                            }
                            _ => {}
                        }
                    }
                    ready.push(o)
                }
                Err(e) => failed.push(format!("{name}: {e}")),
            }
        }
        let total: u64 = ready.iter().map(|o| o.size).sum();
        let (mut sent, mut percent) = (0u64, 0u64);
        let mut progress = |n: u64| {
            sent += n;
            // Chỉ báo khi % đổi để không dội SSE.
            let now = sent.min(total) * 100 / total.max(1);
            if !upload_id.is_empty() && now != percent {
                percent = now;
                let data = json!({ "uploadId": upload_id, "threadId": conv, "sent": sent.min(total), "total": total });
                self.broadcast("upload_progress", &data);
            }
        };
        if ready.is_empty() {
            return Err(bad(if failed.is_empty() { "không có tệp nào để gửi".into() } else { failed.join("; ") }));
        }
        let mut up = self.upload_client()?;
        let mut caption = text;
        let mut last = None;
        for o in &ready {
            if !up.is_alive() {
                up = self.upload_client()?; // tệp trước tải lâu, phiên phụ rớt
            }
            match self.send_media(&up, conv, caption, o, &mut progress) {
                Ok(v) => {
                    caption = "";
                    last = Some(v);
                }
                Err(e) => {
                    eprintln!("lotus: gửi tệp lỗi ({:?}, {} byte): {e}", o.media, o.size);
                    failed.push(format!("{}: {e}", o.name));
                }
            }
        }
        up.close();
        match last {
            Some(mut v) => {
                v["failed"] = json!(failed);
                Ok(v)
            }
            None => Err(bad(failed.join("; "))),
        }
    }

    /// Gửi ảnh động chọn từ kho của Zalo / Telegram: tải về rồi gửi như tệp GIF (hoặc MP4 không tiếng).
    fn send_gif(&self, conv: &str, b: &Value) -> Result<Value, RpcError> {
        let href = s(b, "href");
        if !href.starts_with("http://") && !href.starts_with("https://") {
            return Err(RpcError { code: 400, message: "thiếu link ảnh động".into() });
        }
        self.send_attachments(conv, "", &[gif_item(href, &b["width"], &b["height"])], "")
    }

    // ---- sticker (bộ sticker của chính tài khoản Lotus) ----

    /// Các bộ đã cài; chưa cài bộ nào → các bộ Lotus đang giới thiệu.
    fn sticker_sets(&self) -> Result<Vec<Value>, RpcError> {
        let usable = |s: &&Value| i64v(&s["id"]) != 0 && s["masks"] != true && s["archived"] != true;
        let mut w = Writer::new(0x1c9618b1); // messages.getAllStickers
        w.i32(0);
        let all = self.call_retry(&w.0)?;
        let mut sets: Vec<Value> = all["sets"].as_array().into_iter().flatten().filter(usable).cloned().collect();
        if sets.is_empty() {
            let mut w = Writer::new(0x2dacca4f); // messages.getFeaturedStickers
            w.i32(0);
            let featured = self.call_retry(&w.0)?;
            sets = featured["sets"].as_array().into_iter().flatten().map(|c| &c["set"]).filter(usable).cloned().collect();
        }
        eprintln!("lotus: {} bộ sticker", sets.len());
        Ok(sets)
    }

    fn sticker_packs(&self) -> Result<Value, RpcError> {
        let packs: Vec<Value> = self
            .sticker_sets()?
            .iter()
            .map(|s| json!({ "id": format!("{}:{}", i64v(&s["id"]), i64v(&s["access_hash"])), "name": s["title"], "iconUrl": s["thumb_cdn"].as_str().unwrap_or("") }))
            .collect();
        Ok(json!({ "data": packs }))
    }

    fn sticker_set(&self, set: &str) -> Result<Vec<Value>, RpcError> {
        let ids = set.split_once(':').and_then(|(id, hash)| Some((id.parse::<i64>().ok()?, hash.parse::<i64>().ok()?)));
        let (id, hash) = ids.ok_or_else(|| RpcError { code: 400, message: "bộ sticker không hợp lệ".into() })?;
        let mut w = Writer::new(0x2619a90e); // messages.getStickerSet
        w.u32(0x9de7a269).i64(id).i64(hash); // inputStickerSetID
        self.cache.lock().unwrap().sticker_sets_seen.insert(id);
        let res = self.call_retry(&w.0)?;
        Ok(self.sticker_list(&res["documents"]))
    }

    /// Như [`sticker_list`], nhớ thêm link để hiện sticker trong tin.
    fn sticker_list(&self, docs: &Value) -> Vec<Value> {
        let mut c = self.cache.lock().unwrap();
        for d in docs.as_array().into_iter().flatten() {
            if let Some(links) = sticker_links(d) {
                c.sticker_links.insert(i64v(&d["id"]), links);
            }
        }
        drop(c);
        sticker_list(docs)
    }

    /// Tin có sticker chưa biết link → lấy bộ chứa nó (mỗi bộ hỏi một lần). Gọi trước `message_json`, ngoài mọi khoá.
    fn learn_stickers<'a>(&self, messages: impl IntoIterator<Item = &'a Value>) {
        for m in messages {
            let d = &m["media"]["document"];
            let Some((set, hash)) = sticker_set_of(d).filter(|_| sticker_links(d).is_none()) else { continue };
            let known = {
                let c = self.cache.lock().unwrap();
                c.sticker_links.contains_key(&i64v(&d["id"])) || c.sticker_sets_seen.contains(&set)
            };
            if !known {
                if let Err(e) = self.sticker_set(&format!("{set}:{hash}")) {
                    eprintln!("lotus: tra bộ sticker {set} lỗi: {e}");
                }
            }
        }
    }

    /// Sticker vừa dùng + yêu thích, đồng bộ với các máy khác của tài khoản.
    fn recent_stickers(&self) -> Result<Value, RpcError> {
        let mut w = Writer::new(0x5ea192c9); // messages.getRecentStickers
        w.i32(0).i32(0);
        let mut list = self.sticker_list(&self.call_retry(&w.0)?["stickers"]);
        let mut w = Writer::new(0x21ce0b0e); // messages.getFavedStickers
        w.i32(0);
        if let Ok(res) = self.call(&w.0) {
            list.extend(self.sticker_list(&res["stickers"]));
        }
        Ok(json!({ "data": unique_by_id(list, 40) }))
    }

    /// Emoji → sticker gắn emoji đó; chữ → bộ đã cài có tên chứa từ khoá, rồi tới các bộ tìm được trên Lotus.
    fn search_stickers(&self, keyword: &str) -> Result<Value, RpcError> {
        if keyword.is_empty() {
            return Ok(json!({ "data": [] }));
        }
        if !keyword.chars().any(char::is_alphanumeric) {
            let mut w = Writer::new(0x043d4f2c); // messages.getStickers
            w.string(keyword).i32(0);
            return Ok(json!({ "data": unique_by_id(self.sticker_list(&self.call_retry(&w.0)?["stickers"]), 60) }));
        }
        let needle = keyword.to_lowercase();
        let mut sets: Vec<Value> = self
            .sticker_sets()
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s["title"].as_str().unwrap_or("").to_lowercase().contains(&needle))
            .take(3)
            .collect();
        let mut w = Writer::new(0xc2b7d08b); // messages.searchStickerSets
        w.i32(0).string(keyword).i32(0);
        match self.call_retry(&w.0) {
            Ok(res) => sets.extend(res["sets"].as_array().into_iter().flatten().map(|c| c["set"].clone()).filter(|s| i64v(&s["id"]) != 0).take(3)),
            Err(e) if sets.is_empty() => return Err(e),
            Err(_) => {}
        }
        let mut out = Vec::new();
        for s in &sets {
            out.extend(self.sticker_set(&format!("{}:{}", i64v(&s["id"]), i64v(&s["access_hash"]))).unwrap_or_default());
        }
        Ok(json!({ "data": unique_by_id(out, 60) }))
    }

    /// Gửi sticker có sẵn trên Lotus (chỉ gửi mã). Máy chủ không nhận kiểu tệp thường → thử kiểu sticker riêng của Lotus.
    fn send_sticker(&self, conv: &str, id: i64, hash: i64) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        if id == 0 || hash == 0 {
            return Err(RpcError { code: 400, message: "sticker này không thuộc Lotus Chat, hãy chọn lại trong bảng sticker".into() });
        }
        let send = |media: u32| {
            let random = i64::from_le_bytes(super::crypto::random_bytes(8).try_into().unwrap());
            self.call_retry(&sticker_query(|w| self.write_input_peer(w, &peer), media, id, hash, random))
        };
        let res = match send(INPUT_MEDIA_DOCUMENT) {
            Err(e) if e.message.contains("USER_IS_BLOCKED") => {
                return Err(RpcError { code: 403, message: "không gửi được vì bạn và người này đang chặn nhau".into() });
            }
            Err(e) if can_resend_as_text(&e) => {
                eprintln!("lotus: gửi sticker (inputMediaDocument) lỗi: {e} → thử inputMediaDocumentStickerVoice");
                send(INPUT_MEDIA_STICKER).inspect_err(|e| eprintln!("lotus: gửi sticker lỗi: {e}"))?
            }
            r => r?,
        };
        // Tin trả về có thể mang id tệp khác, không kèm link → hiện bằng link của sticker vừa chọn.
        let sent = res["updates"].as_array().into_iter().flatten().map(|u| &u["message"]["media"]["document"]).chain([&res["media"]["document"]]);
        for d in sent.filter(|d| d.is_object() && sticker_links(d).is_none()) {
            let mut c = self.cache.lock().unwrap();
            match c.sticker_links.get(&id).cloned() {
                Some(links) => {
                    c.sticker_links.insert(i64v(&d["id"]), links);
                }
                None => eprintln!("lotus: tin sticker không có link: {}", redact(d)),
            }
        }
        Ok(self.emit_sent(conv, "", &res, 0))
    }

    /// Phiên MTProto RIÊNG cho `upload.*`, cùng auth key. Máy chủ Lotus gắn mỗi phiên với loại dịch vụ của
    /// lệnh đầu tiên: gọi `upload.*` trên phiên chính luôn bị "501 OTHER" (thử 2026-12-23).
    fn upload_client(&self) -> Result<Arc<Client>, RpcError> {
        let main = self.client()?;
        let (c, _updates) = Client::connect(main.dc, &dc_addr(main.dc), Some(main.perm_key))?;
        Ok(c)
    }

    /// Tải một tệp lên CDN rồi gửi thành tin (messages.sendMedia). Trình tự: xem upload.rs.
    fn send_media(&self, up: &Client, conv: &str, text: &str, o: &Outgoing, progress: &mut dyn FnMut(u64)) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let fail = |message: String| RpcError { code: 400, message };
        let random = || i64::from_le_bytes(super::crypto::random_bytes(8).try_into().unwrap());
        let file_id = random();
        let name = o.cdn_name();
        let multi = o.size > upload::SINGLE_MAX;

        let mut w = Writer::new(if multi { 0x12728882 } else { 0xb304a510 });
        w.i64(file_id).string(&name).i32(o.size as i32).string(o.mime);
        // Lỗi máy chủ thường chỉ là "501 OTHER" → ghi rõ hỏng ở bước nào.
        let at = |step: &'static str| move |e: RpcError| RpcError { message: format!("{} ({step})", e.message), ..e };
        let token = up.invoke(&w.0).map_err(at("xin URL tải lên"))?;
        let mut etags: Vec<(i32, String)> = Vec::new();
        if multi {
            let tokens = token["tokens"].as_array().filter(|t| !t.is_empty()).ok_or_else(|| fail("máy chủ không cấp URL tải lên".into()))?;
            let parts = upload::split_parts(o.size, self.part_size.load(Ordering::Relaxed), tokens.len() as u64);
            let mut tokens: Vec<(i64, &str)> =
                tokens.iter().map(|t| (i64v(&t["part_number"]), t["presign_url"].as_str().unwrap_or(""))).collect();
            tokens.sort_by_key(|t| t.0);
            if parts.len() != tokens.len() {
                return Err(fail(format!("số phần tải lên không khớp ({} / {})", parts.len(), tokens.len())));
            }
            for ((number, url), (offset, len)) in tokens.into_iter().zip(parts) {
                let etag = upload::put(url, &o.body, offset, len, o.mime, progress).map_err(fail)?;
                if etag.is_empty() {
                    return Err(fail(format!("CDN không trả ETag cho phần {number}")));
                }
                etags.push((number as i32, etag));
            }
        } else {
            let url = token["presign_url"].as_str().filter(|u| !u.is_empty()).ok_or_else(|| fail("máy chủ không cấp URL tải lên".into()))?;
            upload::put(url, &o.body, 0, o.size, o.mime, progress).map_err(fail)?;
        }

        let mut w = Writer::new(0x3491eba9); // messages.sendMedia
        w.i32(0);
        self.write_input_peer(&mut w, &peer);
        write_media(&mut w, o, file_id, &name, &token, &etags);
        w.string(text).i64(random());
        let res = self.call_retry(&w.0).map_err(at("gửi tin kèm tệp"))?;
        Ok(self.emit_sent(conv, text, &res, 0))
    }

    /// Đánh dấu đã đọc trên máy chủ tới tin mới nhất đã biết (app Lotus ở máy khác cũng về 0).
    fn read(&self, conv: &str) -> Result<Value, RpcError> {
        let peer = self.peer(conv).ok_or_else(|| RpcError { code: 404, message: "không rõ hội thoại".into() })?;
        let top = self.cache.lock().unwrap().unread.get(conv).map(|u| u.top).unwrap_or(0);
        let mut w;
        if let Peer::Channel { id, hash, ty, board } = &peer {
            w = Writer::new(0xcc104937);
            w.u32(INPUT_CHANNEL).i32(*id as i32).i64(*hash).i32(*ty).string(board).i32(top as i32);
        } else {
            w = Writer::new(0x0e306d3a);
            self.write_input_peer(&mut w, &peer);
            w.i32(top as i32);
        }
        let res = self.call(&w.0);
        // Thành công hay không cũng hỏi lại: badge theo số thật của máy chủ.
        let mut c = self.cache.lock().unwrap();
        c.unread_dirty.insert(conv.to_string());
        res?;
        if let Some(u) = c.unread.get_mut(conv).filter(|u| u.top == top) {
            u.count = 0;
            u.read_max = top;
        }
        // Có tin mới tới trong lúc gửi yêu cầu → vẫn còn chưa đọc, không báo 0.
        let left = c.unread.get(conv).map(|u| u.count).unwrap_or(0);
        drop(c);
        self.broadcast_unread(&[(conv.to_string(), left)]);
        Ok(json!({ "ok": true }))
    }

    fn profile(&self, uid: i64) -> Value {
        let c = self.cache.lock().unwrap();
        let u = c.users.get(&uid).cloned().unwrap_or(Value::Null);
        drop(c);
        let phone = u["phone"].as_str().unwrap_or("").to_string();
        let name = self.user_name(uid);
        json!({
            "userId": uid.to_string(), "displayName": name, "avatar": self.user_avatar(uid), "phoneNumber": phone,
            // Tên người dùng Lotus (link lotuschat.vn/w/<username>) + ngày tham gia (giây).
            "username": u["username"].as_str().unwrap_or(""), "createdTs": u["time_join"].as_i64().unwrap_or(0),
        })
    }

    /// Nhóm chung với một người (messages.getCommonChats) → [{groupId, name, avatar}].
    fn common_chats(&self, uid: i64) -> Result<Value, RpcError> {
        let hash = self.cache.lock().unwrap().users.get(&uid).map(|u| i64v(&u["access_hash"])).unwrap_or(0);
        let mut w = Writer::new(0x0d0a48c4);
        w.u32(0xd8292816).i32(uid as i32).i64(hash).i32(0).i32(100);
        let res = self.call_retry(&w.0)?;
        self.ingest(&res);
        let groups: Vec<Value> = res["chats"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let id = i64v(&c["id"]);
                let conv = match c["_"].as_str()? {
                    "channel" => format!("-100{id}"),
                    "chatForbidden" | "channelForbidden" => return None,
                    _ => format!("-{id}"),
                };
                let avatar = Some(photo_url(&c["photo"])).filter(|a| !a.is_empty()).unwrap_or_else(|| self.conv_avatar(&conv));
                Some(json!({ "groupId": conv, "name": c["title"].as_str().unwrap_or(""), "avatar": avatar }))
            })
            .collect();
        Ok(json!({ "groups": groups }))
    }

    pub fn handle(self: &Arc<Self>, stream: TcpStream, req: Request) {
        let segs: Vec<String> = req.path.trim_matches('/').split('/').map(str::to_string).collect();
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        let q = |k: &str| req.query.iter().find(|p| p.0 == k).map(|p| p.1.clone()).unwrap_or_default();
        let fail = |e: RpcError| {
            let status = if e.code == 401 { "401 Unauthorized" } else { "502 Bad Gateway" };
            respond(&stream, status, &json!({ "error": format!("Lotus: {e}") }))
        };
        match (req.method.as_str(), segs.as_slice()) {
            ("GET", ["healthz"]) => respond(&stream, "200 OK", &json!({ "ok": true, "mode": "lotus", "loggedIn": self.logged_in() })),
            ("GET", ["session", "register"]) => {
                if sse_head(&stream) {
                    self.qr_login(&stream);
                    self.login_diag.store(false, Ordering::Relaxed);
                }
            }
            ("GET", ["session", _]) => respond(&stream, "200 OK", &json!({ "isLoggedIn": self.logged_in() })),
            // GUI hỏi lúc mở app: đang khôi phục phiên thì chờ, chưa xong thì trả 503 để GUI hỏi lại (401 = phải quét QR).
            ("POST", ["session", _, "reconnect"]) => {
                let started = now_ms();
                while self.restoring.load(Ordering::SeqCst) && now_ms() - started < 40_000 {
                    std::thread::sleep(Duration::from_millis(200));
                }
                if self.logged_in() {
                    respond(&stream, "200 OK", &json!({ "ok": true }))
                } else if self.restoring.load(Ordering::SeqCst) {
                    respond(&stream, "503 Service Unavailable", &json!({ "error": "Đang kết nối tới Lotus Chat…" }))
                } else {
                    respond(&stream, "401 Unauthorized", &json!({ "error": "Chưa đăng nhập Lotus Chat." }))
                }
            }
            ("DELETE", ["session", _]) => {
                self.logout();
                respond(&stream, "200 OK", &json!({ "message": "Đã đăng xuất" }))
            }
            ("GET", ["session", _, "events"]) => {
                let (tx, rx) = std::sync::mpsc::channel::<String>();
                self.subscribers.lock().unwrap().push(tx);
                if !sse_head(&stream) {
                    return;
                }
                let mut w = &stream;
                loop {
                    let frame = match rx.recv_timeout(Duration::from_secs(15)) {
                        Ok(f) => f,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => ": ping\n\n".to_string(),
                        Err(_) => return,
                    };
                    if w.write_all(frame.as_bytes()).is_err() || w.flush().is_err() {
                        return;
                    }
                }
            }
            ("GET", ["session", _, "conversations"]) => match self.conversations() {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("GET", ["session", _, "messages"]) => {
                // types=chat.photo,chat.video.msg (lưới Ảnh / Video ở sidebar phải) → lọc trên máy chủ.
                if !q("types").is_empty() {
                    let limit = q("limit").parse().unwrap_or(30);
                    let types = q("types");
                    // Lọc theo loại bằng messages.search của Lotus (đủ toàn bộ lịch sử, kèm tổng số như app
                    // Lotus); lỗi → quét lịch sử gần đây (chỉ ảnh / video).
                    let filter = if types.contains("file") || types.contains("doc") {
                        FILTER_DOCUMENT
                    } else if types.contains("link") || types.contains("url") {
                        FILTER_URL
                    } else if !types.contains("video") {
                        FILTER_PHOTOS
                    } else if !types.contains("photo") {
                        FILTER_VIDEO
                    } else {
                        FILTER_PHOTO_VIDEO
                    };
                    let (conv, before) = (q("threadId"), q("beforeTs").parse().unwrap_or(0));
                    return match self.search_filter(&conv, filter, limit, before) {
                        Ok(v) => respond(&stream, "200 OK", &v),
                        Err(e) => fail(e),
                    };
                }
                let limit = q("limit").parse().unwrap_or(50);
                if !q("aroundId").is_empty() || !q("afterId").is_empty() {
                    let id = |k: &str| q(k).parse::<i64>().ok().filter(|id| *id > 0);
                    let res = match (id("aroundId"), id("afterId")) {
                        (Some(id), _) => self.history_around(&q("threadId"), id, limit),
                        (_, Some(id)) => self.history_after(&q("threadId"), id, limit),
                        _ => return respond(&stream, "400 Bad Request", &json!({ "error": "Id tin nhắn không hợp lệ." })),
                    };
                    return match res {
                        Ok(v) => respond(&stream, "200 OK", &v),
                        Err(e) => fail(e),
                    };
                }
                match self.history(&q("threadId"), limit, q("beforeTs").parse().unwrap_or(0)) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("GET", ["session", _, "read-state"]) => match self.read_state(&q("threadId")) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("GET", ["session", _, "readers"]) => match self.readers(&q("threadId"), q("msgId").parse().unwrap_or(0)) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("GET", ["session", _, "pinned-messages"]) => match self.pinned_messages(&q("threadId")) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("POST", ["session", _, "send"]) => {
                let text = s(&req.body, "message");
                if let Some(items) = req.body["attachments"].as_array().filter(|a| !a.is_empty()) {
                    return match self.send_attachments(s(&req.body, "threadId"), text.trim(), items, s(&req.body, "uploadId")) {
                        Ok(v) => respond(&stream, "200 OK", &v),
                        Err(e) => fail(e),
                    };
                }
                if text.trim().is_empty() {
                    return respond(&stream, "400 Bad Request", &json!({ "error": "Tin nhắn rỗng." }));
                }
                let reply = i64v(&req.body["quote"]["msgId"]);
                match self.send_text(s(&req.body, "threadId"), text, reply) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "edit-message"]) => {
                match self.edit_message(s(&req.body, "threadId"), i64v(&req.body["msgId"]), s(&req.body, "message")) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "undo-message"]) => {
                match self.delete_message(s(&req.body, "threadId"), i64v(&req.body["msgId"])) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "forward-message"]) => {
                let b = &req.body;
                let from = s(b, "fromThreadId");
                let messages: Vec<(i64, String)> =
                    b["messages"].as_array().into_iter().flatten().map(|m| (i64v(&m["msgId"]), s(m, "text").to_string())).collect();
                let (mut sent, mut errors) = (0, Vec::new());
                for to in b["threadIds"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    match self.forward_messages(from, &messages, to) {
                        Ok(_) => sent += 1,
                        Err(e) => errors.push(format!("{}: {}", self.conv_name(to), e.message)),
                    }
                }
                if sent == 0 {
                    let message = if errors.is_empty() { "chưa chọn hội thoại nào".into() } else { errors.join("; ") };
                    return fail(RpcError { code: 400, message });
                }
                respond(&stream, "200 OK", &json!({ "ok": true, "errors": errors }))
            }
            ("POST", ["session", _, "media"]) if s(&req.body, "kind").starts_with("sticker") => {
                let res = match s(&req.body, "kind") {
                    "stickerCategories" => self.sticker_packs(),
                    "stickerCategory" => self.sticker_set(s(&req.body, "id")).map(|list| json!({ "data": list })),
                    "stickerRecent" => self.recent_stickers(),
                    _ => self.search_stickers(s(&req.body, "keyword").trim()),
                };
                match res {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "send-sticker"]) => {
                let b = &req.body;
                match self.send_sticker(s(b, "threadId"), i64v(&b["stickerId"]), i64v(&b["stickerType"])) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "send-gif"]) => match self.send_gif(s(&req.body, "threadId"), &req.body) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("POST", ["session", _, "pin-conversation"]) => {
                let pin = req.body["pin"].as_bool().unwrap_or(true);
                match self.toggle_pin(s(&req.body, "threadId"), pin) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "pin-message"]) => {
                let pin = req.body["pin"].as_bool().unwrap_or(true);
                let only_me = req.body["onlyMe"].as_bool().unwrap_or(false);
                match self.pin_message(s(&req.body, "threadId"), i64v(&req.body["msgId"]), pin, only_me) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "send-reaction"]) => {
                let remove = req.body["remove"].as_bool().unwrap_or(false);
                let code = s(&req.body, "icon");
                match self.send_reaction(s(&req.body, "threadId"), i64v(&req.body["msgId"]), (!remove).then_some(code)) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("GET", ["session", _, "search-messages"]) => {
                let limit = q("limit").parse().unwrap_or(40);
                match self.search_text(&q("q"), &q("threadId"), limit) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("GET", ["session", _, "contacts"]) => match self.contacts(true) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("POST", ["session", _, "group-member", "add"]) => {
                let ids: Vec<i64> = req.body["memberIds"].as_array().into_iter().flatten().map(i64v).collect();
                match self.add_chat_users(s(&req.body, "groupId"), &ids) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "group", "create"]) => {
                let ids: Vec<i64> = req.body["members"].as_array().into_iter().flatten().map(i64v).filter(|id| *id != 0).collect();
                match self.create_group(s(&req.body, "name"), &ids) {
                    Ok(v) => respond(&stream, "200 OK", &v),
                    Err(e) => fail(e),
                }
            }
            ("POST", ["session", _, "group", "leave"]) => match self.leave_group(s(&req.body, "groupId")) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("POST", ["session", _, "group", "name"]) => match self.edit_chat_title(s(&req.body, "groupId"), s(&req.body, "name")) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            // Nhắc hẹn Lotus: tạo / sửa / huỷ bằng cách nhắn Lota (bot nhắc lịch), lưu bản sao trên máy.
            ("POST" | "PUT" | "DELETE", ["session", _, "reminder"]) => {
                let (status, body) = self.reminder_action(&req.method, &req.body);
                respond(&stream, status, &body)
            }
            ("GET", ["session", _, "reminders", "inbox"]) => {
                respond(&stream, "200 OK", &json!({ "reminders": load_reminders().into_iter().filter(|r| !is_mirror(r)).collect::<Vec<_>>() }))
            }
            ("GET", ["session", _, "reminders"]) => {
                let tid = q("threadId");
                let list: Vec<Value> = load_reminders().into_iter().filter(|r| !is_mirror(r)).filter(|r| tid.is_empty() || r["threadId"] == tid.as_str()).collect();
                respond(&stream, "200 OK", &json!({ "reminders": list }))
            }
            ("POST", ["session", _, "read"]) => match self.read(s(&req.body, "threadId")) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            ("GET", ["session", _, "info"]) => {
                let p = self.profile(self.my_id());
                respond(&stream, "200 OK", &json!({ "data": { "profile": p } }))
            }
            ("GET", ["session", _, "me"]) => {
                let id = self.my_id().to_string();
                respond(&stream, "200 OK", &json!({ "ids": [id], "userId": id, "displayName": self.user_name(self.my_id()) }))
            }
            ("GET", ["session", _, "groups", gid]) => match self.group_full(gid) {
                Ok((info, _)) => respond(&stream, "200 OK", &info),
                Err(e) => fail(e),
            },
            ("GET", ["session", _, "group", gid, "invite-link"]) => match self.invite_link(gid) {
                Ok(link) => respond(&stream, "200 OK", &json!({ "link": link })),
                Err(e) => fail(e),
            },
            ("GET", ["session", _, "group", gid, "members"]) => match self.group_full(gid) {
                Ok((info, members)) => {
                    respond(&stream, "200 OK", &json!({ "members": members, "groupPrivacy": info["groupPrivacy"] }))
                }
                Err(e) => fail(e),
            },
            // Hồ sơ nhiều người (hộp thoại "Thành viên"): lấy từ bộ nhớ đệm users.
            ("POST", ["session", _, "group-members"]) => {
                let members: Vec<Value> =
                    req.body["memberIds"].as_array().into_iter().flatten().map(|id| self.profile(i64v(id))).collect();
                respond(&stream, "200 OK", &json!({ "members": members }))
            }
            ("GET", ["session", _, "pinned-conversations"]) => {
                let pinned = self.cache.lock().unwrap().pinned.clone();
                respond(&stream, "200 OK", &json!({ "pinned": pinned }))
            }
            // Trạng thái kết bạn: Lotus đánh dấu người trong danh bạ bằng cờ `contact` của user.
            ("GET", ["session", _, "friend-request", uid]) => {
                let id: i64 = uid.parse().unwrap_or(0);
                let contact = {
                    let c = self.cache.lock().unwrap();
                    c.contacts.contains(&id) || c.users.get(&id).is_some_and(in_contacts)
                };
                respond(&stream, "200 OK", &json!({ "data": { "is_friend": i32::from(contact), "is_requesting": 0, "is_requested": 0 } }))
            }
            ("GET", ["session", _, "mutual-groups", uid]) => match self.common_chats(uid.parse().unwrap_or(0)) {
                Ok(v) => respond(&stream, "200 OK", &v),
                Err(e) => fail(e),
            },
            // QR kết bạn: Lotus không có ảnh QR danh thiếp như Zalo — mã hoá link hồ sơ chat
            // https://lotuschat.vn/w/<username> (cùng dạng link mời nhóm). Chưa đặt username → không có QR.
            ("GET", ["session", _, "user-qr", uid]) => {
                let p = self.profile(uid.parse().unwrap_or(0));
                let username = p["username"].as_str().unwrap_or("");
                let link = if username.is_empty() { String::new() } else { format!("https://lotuschat.vn/w/{username}") };
                respond(&stream, "200 OK", &json!({ "data": { "qr": "", "link": link } }))
            }
            ("POST", ["session", _, "user-info"]) => {
                let p = self.profile(i64v(&req.body["userId"]));
                respond(&stream, "200 OK", &p)
            }
            (method, ["session", _, rest @ ..]) if rest.first() == Some(&"secure-folder") => {
                let (status, body) = self.secure_folder(method, rest, &req);
                respond(&stream, status, &body)
            }
            (_, ["session", _, "typing"]) | (_, ["session", _, "backfill"]) | (_, ["session", _, "read-all"]) => {
                respond(&stream, "200 OK", &json!({ "ok": true }))
            }
            ("GET", _) => respond(&stream, "200 OK", &json!({})),
            _ => respond(&stream, "501 Not Implemented", &json!({ "error": "Tính năng này Locord chưa nối với Lotus Chat." })),
        }
    }
}

/// Lotus đánh dấu người trong danh bạ bằng cờ `contact` / `mutual_contact` của user.
fn in_contacts(u: &Value) -> bool {
    u["contact"] == true || u["mutual_contact"] == true
}

/// Người chưa kết bạn. Bot, chính mình, tài khoản đã xoá và tài khoản thông báo của hệ thống thì không tính.
fn is_stranger(u: &Value, listed: bool) -> bool {
    let special = u["self"] == true || u["bot"] == true || u["deleted"] == true || u["_"] != "user" || i64v(&u["id"]) == SERVICE_USER;
    !special && !listed && !in_contacts(u)
}

/// Tài khoản gửi thông báo của hệ thống (mã đăng nhập…), giống Telegram.
const SERVICE_USER: i64 = 777000;

enum ConvRef {
    User(i64),
    Chat(i64),
    Channel(i64),
}

/// "nhắc hẹn lúc 12:00 ngày 17/12/2026, không lặp lại" — giờ địa phương của máy.
fn reminder_when(start_ms: i64, repeat: i64) -> String {
    use chrono::TimeZone;
    let when = chrono::Local
        .timestamp_millis_opt(start_ms)
        .single()
        .map(|t| t.format("%H:%M ngày %d/%m/%Y").to_string())
        .unwrap_or_default();
    let rep = match repeat {
        1 => "lặp lại hằng ngày",
        2 => "lặp lại hằng tuần",
        3 => "lặp lại hằng tháng",
        _ => "không lặp lại",
    };
    format!("nhắc hẹn lúc {when}, {rep}")
}

/// Câu trả lời của Lota có xác nhận đã làm (vd "Đã lưu lịch hẹn …") hay đang hỏi lại / báo lỗi.
fn lota_confirmed(reply: &str, marks: &[&str]) -> bool {
    let r = reply.to_lowercase();
    marks.iter().any(|m| r.contains(m))
}

fn reminders_path() -> std::path::PathBuf {
    session_path().with_file_name("lotus-reminders.json")
}

/// Bản nhờ Lota nhắc giúp một lịch hẹn của kênh khác (Telegram) — bản chính nằm ở kênh gốc.
fn is_mirror(r: &Value) -> bool {
    r["reminderId"].as_str().is_some_and(|id| id.starts_with("tg-"))
}

fn load_reminders() -> Vec<Value> {
    std::fs::read_to_string(reminders_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
        .unwrap_or_default()
}

fn save_reminders(list: &[Value]) {
    let path = reminders_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, serde_json::to_string_pretty(list).unwrap_or_default());
}

/// Cảm xúc Lotus (reactionXxx) ↔ mã cảm xúc Zalo mà GUI dùng. Đối chiếu đúng icon trong tài nguyên Lotus.exe
/// (`:/gui/.../reaction_<tên>.png`): like ❤️, resonable 😆, wonderful 😮, userful 😢, merciful 😡, conscious 👍.
/// funny / original / emotion là icon riêng của Lotus (không có trong bảng chọn) → emoji gần giống.
const REACTIONS: [(&str, u32, &str); 9] = [
    ("reactionLike", 0xc9aebdf8, "/-heart"),
    ("reactionReasonable", 0x1deeb527, ":))"),
    ("reactionWonderful", 0xb8527075, ":o"),
    ("reactionUseful", 0xb428ad51, ":-(("),
    ("reactionMerciful", 0xb68bea84, ":-h"),
    ("reactionConscious", 0xd00ff6f5, "/-strong"),
    ("reactionFunny", 0xac31e0b9, "😎"),
    ("reactionOriginal", 0x35d25b00, "🪷"),
    ("reactionEmotion", 0xd1b355ef, "😟"),
];

fn reaction_code(kind: &str) -> String {
    REACTIONS.iter().find(|r| r.0 == kind).map(|r| r.2.to_string()).unwrap_or_else(|| "❤️".into())
}

fn reaction_id(code: &str) -> Option<u32> {
    let code = match code {
        ":>" | ":')" => ":))", // các kiểu cười của bảng chọn → 😆 của Lotus
        c => c,
    };
    REACTIONS.iter().find(|r| r.2 == code).map(|r| r.1)
}

/// peerUser/peerChat/peerChannel → convId của GUI.
fn conv_of_peer(p: &Value) -> Option<String> {
    Some(match p["_"].as_str()? {
        "peerUser" => i64v(&p["user_id"]).to_string(),
        "peerChat" => format!("-{}", i64v(&p["chat_id"])),
        "peerChannel" => format!("-100{}", i64v(&p["channel_id"])),
        _ => return None,
    })
}

/// Thực thể tag người (messageEntityMentionName) → [{uid, pos, len, text}]; pos/len theo UTF-16 như
/// máy chủ, `text` = đoạn tên trong tin để GUI dò lại vị trí.
fn mentions_json(text: &str, entities: &Value) -> Vec<Value> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entities.as_array().into_iter().flatten() {
        let uid = match e["_"].as_str() {
            Some("messageEntityMentionName") => i64v(&e["user_id"]),
            Some("inputMessageEntityMentionName") => i64v(&e["user_id"]["user_id"]),
            _ => continue,
        };
        let (pos, len) = (e["offset"].as_i64().unwrap_or(-1), e["length"].as_i64().unwrap_or(0));
        if uid == 0 || pos < 0 || len <= 0 || pos as usize + len as usize > units.len() || !seen.insert(pos) {
            continue;
        }
        let part = String::from_utf16_lossy(&units[pos as usize..(pos + len) as usize]);
        out.push(json!({ "uid": uid.to_string(), "pos": pos, "len": len, "text": part.trim() }));
    }
    out.sort_by_key(|m| m["pos"].as_i64());
    out
}

/// Link gắn vào chữ (messageEntityTextUrl) và tên miền không có http:// (messageEntityUrl) →
/// [{text, url, nth}] theo thứ tự trong tin. GUI tìm lại vị trí bằng "lần xuất hiện thứ `nth` (từ 0) của
/// `text`" nên không lệ thuộc việc nó cắt khoảng trắng đầu / cuối tin.
fn links_json(text: &str, entities: &Value) -> Vec<Value> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut out: Vec<(usize, Value)> = Vec::new();
    for e in entities.as_array().into_iter().flatten() {
        let kind = e["_"].as_str().unwrap_or("");
        if kind != "messageEntityTextUrl" && kind != "messageEntityUrl" {
            continue;
        }
        let (Some(pos), Some(len)) = (e["offset"].as_u64(), e["length"].as_u64()) else { continue };
        let (pos, end) = (pos as usize, pos as usize + len as usize);
        if end > units.len() {
            continue;
        }
        let part = String::from_utf16_lossy(&units[pos..end]);
        let label = part.trim();
        let raw = if kind == "messageEntityTextUrl" { e["url"].as_str().unwrap_or("").trim() } else { label };
        let Some(url) = web_url(raw).filter(|_| !label.is_empty()) else { continue };
        let before = String::from_utf16_lossy(&units[..pos]);
        let start = before.len() + (part.len() - part.trim_start().len());
        // Đếm cả các lần chồng nhau, đúng cách GUI dò (tiến từng ký tự).
        let nth = text.char_indices().take_while(|(i, _)| *i < start).filter(|(i, _)| text[*i..].starts_with(label)).count();
        out.push((start, json!({ "text": label, "url": url, "nth": nth })));
    }
    out.sort_by_key(|l| l.0);
    out.into_iter().map(|l| l.1).collect()
}

/// Chỉ nhận link web / mail (link do người khác gửi: không để mở file:// hay scheme lạ). Thiếu scheme → https.
fn web_url(raw: &str) -> Option<String> {
    let low = raw.to_lowercase();
    if ["http://", "https://", "mailto:"].iter().any(|p| low.starts_with(p)) {
        return Some(raw.to_string());
    }
    let host = raw.split(['/', '?', '#']).next().unwrap_or("");
    let port_ok = host.split_once(':').is_none_or(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    (host.contains('.') && port_ok && !raw.contains(char::is_whitespace)).then(|| format!("https://{raw}"))
}

/// Ghi InputMedia của tệp đã tải lên. Trường nào điền gì: theo ApiWrap::sendUploadedPhoto /
/// sendUploadedDocument của client chính thức (access_hash = 1, caption để rỗng — chữ nằm ở `message`).
fn write_media(w: &mut Writer, o: &Outgoing, file_id: i64, name: &str, token: &Value, etags: &[(i32, String)]) {
    let bucket = token["bucket_name"].as_str().unwrap_or("");
    let auth_id = i64v(&token["auth_id"]);
    if let (Media::Photo { w: pw, h: ph }, upload::Body::Bytes(bytes)) = (&o.media, &o.body) {
        use md5::Digest;
        let md5 = hex(&md5::Md5::digest(bytes));
        w.u32(0xdb555d99).i32(0); // inputMediaPhotoCdn
        w.u32(0x3bb3b94a).i64(file_id).i64(1).string(&md5); // inputPhoto
        w.string("").string(bucket).string(name).i64(auth_id).i32(*pw).i32(*ph);
        return;
    }
    w.u32(0x55d37f6c).i32(0); // inputMediaUploadDocumentCDN, không kèm ảnh thu nhỏ
    w.u32(0x1abfb575).i64(file_id).i64(1).string(""); // inputDocument
    w.string("").string(bucket).string(name).i64(auth_id);
    w.string(token["key"].as_str().unwrap_or("")).string(token["upload_id"].as_str().unwrap_or(""));
    w.u32(VECTOR).i32(etags.len() as i32);
    for (number, etag) in etags {
        w.u32(0x8201a0d3).i32(*number).string(etag); // completedPart
    }
    let size = match o.media {
        Media::Gif { w, h } | Media::ImageFile { w, h } | Media::Photo { w, h } | Media::Animation { w, h } => Some((w, h)),
        Media::File => None,
    };
    let video = matches!(o.media, Media::Animation { .. });
    let gif = video || matches!(o.media, Media::Gif { .. });
    w.u32(VECTOR).i32(1 + size.is_some() as i32 + gif as i32);
    w.u32(0x15590068).string(&o.name); // documentAttributeFilename (tên gốc, có dấu)
    if let Some((iw, ih)) = size {
        if video {
            w.u32(0x0ef02ce6).i32(0).i32(0).i32(iw).i32(ih); // documentAttributeVideo: flags duration w h
        } else {
            w.u32(0x6c37c15c).i32(iw).i32(ih); // documentAttributeImageSize
        }
    }
    if gif {
        w.u32(0x11b58939); // documentAttributeAnimated
    }
}

/// Chẩn đoán: `LOTUS_DUMP_RAW=<file>` → ghi thêm (append) JSON thô máy chủ trả về để đối chiếu định dạng.
fn dump_raw(tag: &str, v: &Value) {
    let Some(path) = std::env::var_os("LOTUS_DUMP_RAW") else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        use std::io::Write as _;
        let _ = writeln!(f, "== {tag}\n{}", serde_json::to_string_pretty(v).unwrap_or_default());
    }
}

/// Chẩn đoán: `LOTUS_PIN_LOG=1` → in JSON thô của mọi sự kiện ghim / bỏ ghim máy chủ đẩy về.
fn pin_log(tag: &str, v: &Value) {
    if std::env::var_os("LOTUS_PIN_LOG").is_some() {
        eprintln!("lotus: [ghim] {tag}: {v}");
    }
}

/// Lỗi "ai đã đọc" của máy chủ → câu giải thích (None = lỗi khác).
fn read_note(error: &str) -> Option<&'static str> {
    Some(match error {
        "CHAT_TOO_BIG" => "Nhóm quá đông — Lotus không cho biết ai đã đọc.",
        "MSG_TOO_OLD" | "MESSAGE_TOO_OLD" => "Tin đã quá cũ — Lotus không còn giữ danh sách người đọc.",
        "MESSAGE_NOT_READ_YET" => "Chưa ai đọc tin này.",
        _ => return None,
    })
}

/// Kết quả messages.getMessageReadParticipants → [(id người đọc, lúc đọc (giây), 0 = không rõ)]. Client không để lộ kiểu
/// trả về nên nhận theo cỡ phần tử: int id · long id / (int id, int giờ) · (mã kiểu, int id, int giờ).
fn read_participants(raw: &[u8]) -> Option<Vec<(i64, i64)>> {
    let word = |b: &[u8], i: usize| b.get(i * 4..i * 4 + 4).map(|w| u32::from_le_bytes(w.try_into().unwrap()));
    if word(raw, 0)? == super::tl::GZIP_PACKED {
        let mut plain = Vec::new();
        let packed = super::tl::Reader::new(&raw[4..]).bytes().ok()?;
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(packed), &mut plain).ok()?;
        return read_participants(&plain);
    }
    if word(raw, 0)? != VECTOR {
        return None;
    }
    let n = word(raw, 1)? as usize;
    let body = &raw[8..];
    if n == 0 {
        return Some(Vec::new());
    }
    if body.len() % (n * 4) != 0 {
        return None;
    }
    let words = body.len() / (n * 4);
    (0..n)
        .map(|ix| {
            let at = |k: usize| word(body, ix * words + k).map(i64::from);
            match words {
                1 => Some((at(0)?, 0)),
                2 => Some((at(0)?, at(1)?)),
                3 => Some((at(1)?, at(2)?)),
                _ => None,
            }
        })
        .collect()
}

fn has_id(raw: &[Value], id: i64) -> bool {
    raw.iter().any(|m| i64v(&m["id"]) == id)
}

/// Các tin liền sau tin `after` (mới → cũ, tối đa `limit`) + còn tin mới hơn nữa không. `page(offset_id, add_offset)`
/// = một lượt getHistory `limit` tin. Chưa chắc máy chủ Lotus tính `add_offset` (nó đã bỏ qua `offset_date`) → không
/// ra tin mới nào thì dò `offset_id` (chắc chắn dùng được) tới khi trang chạm đúng tin `after`, không để hụt tin.
fn newer_page(after: i64, limit: i32, mut page: impl FnMut(i64, i32) -> Result<Vec<Value>, RpcError>) -> Result<(Vec<Value>, bool), RpcError> {
    // Bỏ tin ≤ after; true = trang có chạm tới `after` (không hụt tin nào ở giữa).
    let split = |mut raw: Vec<Value>| {
        let n = raw.len();
        raw.retain(|m| i64v(&m["id"]) > after);
        let touches = raw.len() < n || (n as i32) < limit;
        (raw, touches)
    };
    let (newer, _) = split(page(after + 1, -limit)?);
    if !newer.is_empty() {
        let more = newer.len() as i32 >= limit;
        return Ok((newer, more));
    }
    let (latest, touches) = split(page(0, 0)?);
    if touches {
        return Ok((latest, false));
    }
    let (mut lo, mut hi) = (after + 1, latest.iter().map(|m| i64v(&m["id"])).min().unwrap_or(i64::MAX));
    let mut at = after + 1 + limit as i64;
    let mut bounded = false; // đã có cận trên thật → chia đôi thay vì nhân bước
    for _ in 0..32 {
        at = at.clamp(lo + 1, hi.max(lo + 1));
        let (newer, touches) = split(page(at, 0)?);
        if newer.is_empty() {
            if at >= hi {
                return Ok((latest, false)); // không có gì giữa `after` và trang mới nhất
            }
            lo = at;
            at = if bounded { lo + (hi - lo) / 2 } else { after + (at - after) * 4 };
        } else if touches {
            return Ok((newer, true));
        } else {
            hi = at;
            bounded = true;
            at = lo + (hi - lo) / 2;
        }
    }
    Err(RpcError { code: 400, message: "không nạp được đoạn tin kế tiếp".into() })
}

/// `pin_type` của messages.multiplePinnedMessageLayer139 (đọc từ app Lotus, `PinMessageBox` + menu bỏ ghim).
/// `kind`: 0 = chat riêng, 1 = nhóm thường, 2 = siêu nhóm / kênh.
///   ghim cho mọi người: 3 / 8 / 15 → bỏ ghim: 4 / 11 / 11
///   ghim riêng cho tôi:  1 / 17 / 17 → bỏ ghim: 2 / 12 / 12
fn pin_type(kind: u8, pin: bool, only_me: bool) -> i32 {
    match (pin, only_me, kind) {
        (true, false, 0) => 3,
        (true, false, 1) => 8,
        (true, false, _) => 15,
        (true, true, 0) => 1,
        (true, true, _) => 17,
        (false, false, 0) => 4,
        (false, false, _) => 11,
        (false, true, 0) => 2,
        (false, true, _) => 12,
    }
}

/// Tin `msg_id` đang được ghim riêng cho tôi (loại 1 / 17) hay ghim chung? Dò mọi `multiplePinnedMessage` của tin
/// trong JSON thô (nằm ở phần mở rộng của tin). None = không thấy thông tin ghim.
fn pinned_only_me(raw: &Value, msg_id: i64) -> Option<bool> {
    fn walk(v: &Value, msg_id: i64, types: &mut Vec<i64>) {
        match v {
            Value::Object(o) => {
                if o.get("_").and_then(Value::as_str) == Some("multiplePinnedMessage") && i64v(&v["id"]) == msg_id {
                    types.push(i64v(&v["type"]));
                }
                o.values().for_each(|c| walk(c, msg_id, types));
            }
            Value::Array(a) => a.iter().for_each(|c| walk(c, msg_id, types)),
            _ => {}
        }
    }
    let mut types = Vec::new();
    walk(raw, msg_id, &mut types);
    (!types.is_empty()).then(|| types.iter().any(|t| t & !0x10 == 1))
}

/// Tin hệ thống báo ghim / bỏ ghim tin nhắn (nhiều đời schema).
fn is_pin_action(kind: &str) -> bool {
    kind.starts_with("messageActionPinMessage")
        || kind.starts_with("messageActionUnpin")
        || kind == "messageActionUpdateSettingPinMessageLayer139"
}

/// Id các tin ghim trong userFull / chatFull / channelFull: `multiple_pinned_message` (một mục; siêu nhóm có thể là
/// danh sách `multiple_pinned_message_list`) và / hoặc `pinned_msg_id`.
fn pinned_ids(full: &Value) -> Vec<i64> {
    let mut ids = vec![i64v(&full["pinned_msg_id"])];
    for list in [&full["multiple_pinned_message"], &full["multiple_pinned_message_list"]] {
        match list {
            Value::Array(a) => ids.extend(a.iter().map(|p| i64v(&p["id"]))),
            one => ids.push(i64v(&one["id"])),
        }
    }
    ids.retain(|id| *id > 0);
    ids.sort_unstable_by_key(|id| std::cmp::Reverse(*id));
    ids.dedup();
    ids.truncate(100);
    ids
}

/// Phần tử `attachments` cho một ảnh động. Link kho Zalo thường không có đuôi tệp → đặt tên theo loại.
fn gif_item(href: &str, w: &Value, h: &Value) -> Value {
    let path = href.split(['?', '#']).next().unwrap_or(href).to_ascii_lowercase();
    let name = if path.ends_with(".mp4") { "animation.mp4" } else { "animation.gif" };
    json!({ "url": href, "name": name, "animation": true, "width": w, "height": h })
}

/// messages.createChat#09cb126e users:Vector<InputUser> title:string — `people` = (id, access_hash).
fn create_chat_query(title: &str, people: &[(i64, i64)]) -> Vec<u8> {
    let mut w = Writer::new(0x09cb126e);
    w.u32(VECTOR).i32(people.len() as i32);
    for (id, hash) in people {
        w.u32(0xd8292816).i32(*id as i32).i64(*hash);
    }
    w.string(title);
    w.finish()
}

/// inputMediaDocument flags:int id:InputDocument
const INPUT_MEDIA_DOCUMENT: u32 = 0x23ab23d2;
/// inputMediaDocumentStickerVoice flags:int sticker:InputDocument (không kèm giọng nói)
const INPUT_MEDIA_STICKER: u32 = 0x48c931c6;

/// messages.sendMedia với một tệp đã có trên Lotus.
fn sticker_query(peer: impl FnOnce(&mut Writer), media: u32, id: i64, hash: i64, random: i64) -> Vec<u8> {
    let mut w = Writer::new(0x3491eba9);
    w.i32(0);
    peer(&mut w);
    w.u32(media).i32(0);
    w.u32(0x1abfb575).i64(id).i64(hash).string(""); // inputDocument
    w.string("").i64(random);
    w.finish()
}

/// Link của một sticker: (ảnh tĩnh, tệp hoạt ảnh). Tệp gốc là ảnh → chính nó; không phải ảnh (Lottie, video) → tệp hoạt ảnh,
/// ảnh tĩnh là ảnh thu nhỏ. None = tệp không kèm link nào.
fn sticker_links(d: &Value) -> Option<(String, String)> {
    let get = |k: &str| d[k].as_str().unwrap_or("").to_string();
    let (link, thumb) = (get("link_cdn"), get("thumb_cdn"));
    match (link.is_empty(), get("mime_type").starts_with("image/")) {
        (false, true) => Some((link, String::new())),
        (false, false) => Some((thumb, link)),
        (true, _) => (!thumb.is_empty()).then_some((thumb, String::new())),
    }
}

/// Bộ chứa sticker: (id, access_hash).
fn sticker_set_of(d: &Value) -> Option<(i64, i64)> {
    let set = &attr(d, "documentAttributeSticker")?["stickerset"];
    Some((i64v(&set["id"]), i64v(&set["access_hash"]))).filter(|s| s.0 != 0)
}

fn sticker_content(links: &(String, String)) -> (String, Value) {
    ("photo".into(), json!({ "url": links.0, "thumb": links.0, "width": 160, "height": 160, "caption": "", "sticker": true, "anim": links.1 }))
}

/// Tệp sticker → mục trong bảng chọn của GUI: {id, cateId: "<id bộ>:<access_hash>", type: access_hash của tệp, stickerUrl, animUrl}.
fn sticker_list(docs: &Value) -> Vec<Value> {
    let all = docs.as_array().map(Vec::as_slice).unwrap_or_default();
    let out: Vec<Value> = all
        .iter()
        .filter_map(|d| {
            let set = sticker_set_of(d).unwrap_or_default();
            let (image, anim) = sticker_links(d)?;
            Some(json!({
                "id": i64v(&d["id"]).to_string(), "cateId": format!("{}:{}", set.0, set.1),
                "type": i64v(&d["access_hash"]).to_string(), "stickerUrl": image, "animUrl": anim,
            }))
        })
        .collect();
    if out.len() < all.len() {
        eprintln!("lotus: {} / {} sticker không có ảnh hiện được (kiểu {})", all.len() - out.len(), all.len(), all[0]["mime_type"]);
    }
    out
}

fn unique_by_id(list: Vec<Value>, max: usize) -> Vec<Value> {
    let mut seen = HashSet::new();
    list.into_iter().filter(|v| seen.insert(v["id"].to_string())).take(max).collect()
}

/// messages.deleteMessages (revoke) hoặc channels.deleteMessages cho siêu nhóm.
fn delete_query(peer: &Peer, id: i32) -> Vec<u8> {
    let mut w = match peer {
        Peer::Channel { id, hash, ty, board } => {
            let mut w = Writer::new(0x84c1fd4e); // channels.deleteMessages
            w.u32(INPUT_CHANNEL).i32(*id as i32).i64(*hash).i32(*ty).string(board);
            w
        }
        _ => {
            let mut w = Writer::new(0xe58e95d2); // messages.deleteMessages
            w.i32(1); // flags.0 = revoke: xoá với mọi người
            w
        }
    };
    w.u32(VECTOR).i32(1).i32(id);
    w.0
}

/// messages.editMessage#48f71778 flags:int peer:InputPeer id:int message:flags.11?string
fn edit_query(peer: impl FnOnce(&mut Writer), id: i32, text: &str) -> Vec<u8> {
    let mut w = Writer::new(0x48f71778);
    w.i32(1 << 11);
    peer(&mut w);
    w.i32(id).string(text);
    w.finish()
}

/// messages.forwardMessages#d9fee60e flags:int from_peer:InputPeer id:Vector<int> random_id:Vector<long> to_peer:InputPeer
fn forward_query(from: impl FnOnce(&mut Writer), ids: &[i32], random: &[i64], to: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new(0xd9fee60e);
    w.i32(0);
    from(&mut w);
    w.vec_i32(ids).vec_i64(random);
    to(&mut w);
    w.finish()
}

/// Máy chủ đã TỪ CHỐI lệnh chuyển tiếp (không phải rớt mạng: lúc đó tin có thể đã đi, gửi lại sẽ thành hai tin)
/// và không phải vì bị cấm chuyển tiếp hay đang giới hạn tần suất.
fn can_resend_as_text(e: &RpcError) -> bool {
    e.code > 0 && e.code != 401 && !["FORWARD", "FLOOD", "FORBIDDEN"].iter().any(|w| e.message.to_uppercase().contains(w))
}

fn parse_conv(conv: &str) -> Option<ConvRef> {
    if let Some(rest) = conv.strip_prefix("-100") {
        return rest.parse().ok().map(ConvRef::Channel);
    }
    if let Some(rest) = conv.strip_prefix('-') {
        return rest.parse().ok().map(ConvRef::Chat);
    }
    conv.parse().ok().map(ConvRef::User)
}

fn attr<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    doc["attributes"].as_array()?.iter().find(|x| x["_"] == name)
}

fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 5 => ext.to_string(),
        _ => String::new(),
    }
}

/// Nội dung tin thường theo media → (type, content) theo định dạng phẳng mà GUI hiểu
/// (zacord-gpui/src/bridge/lotus_content.rs). `text` = chữ kèm theo (chú thích ảnh / tệp…).
fn media_content(media: &Value, text: &str, id: i64, grouped_id: &Value) -> (String, Value) {
    let plain = |label: &str| {
        let t = if text.is_empty() { label.to_string() } else if label.is_empty() { text.to_string() } else { format!("{label} {text}") };
        ("text".to_string(), json!(t))
    };
    match media["_"].as_str().unwrap_or("messageMediaEmpty") {
        "messageMediaEmpty" => plain(""),
        "messageMediaPhoto" => {
            let p = &media["photo"];
            let url = p["link_cdn"].as_str().unwrap_or("");
            if url.is_empty() {
                return plain("[Ảnh]");
            }
            let mut c = json!({ "url": url, "thumb": url, "width": p["w"], "height": p["h"], "caption": text });
            // Album (nhiều ảnh gửi cùng lúc): cùng grouped_id; thứ tự theo id tin.
            if let Some(g) = grouped_id.as_str().filter(|g| !g.is_empty() && *g != "0") {
                c["album"] = json!({ "id": g, "index": id, "total": 0 });
            }
            ("photo".into(), c)
        }
        "messageMediaDocument" | "messageMediaDocumentStickervoice" => {
            let d = &media["document"];
            if let Some(st) = attr(d, "documentAttributeSticker") {
                return match sticker_links(d) {
                    Some(links) => sticker_content(&links),
                    None => plain(&format!("[Sticker {}]", st["alt"].as_str().unwrap_or(""))),
                };
            }
            let url = d["link_cdn"].as_str().unwrap_or("").to_string();
            if url.is_empty() {
                return plain("[Tệp]");
            }
            let thumb = d["thumb_cdn"].as_str().unwrap_or("").to_string();
            let mime = d["mime_type"].as_str().unwrap_or("");
            let name = attr(d, "documentAttributeFilename").and_then(|a| a["file_name"].as_str()).unwrap_or("").to_string();
            if let Some(v) = attr(d, "documentAttributeVideo") {
                return (
                    "video".into(),
                    json!({ "url": url, "thumb": thumb, "width": v["w"], "height": v["h"], "duration": v["duration"], "caption": text, "name": name }),
                );
            }
            if let Some(a) = attr(d, "documentAttributeAudio") {
                if a["voice"].as_bool().unwrap_or(false) || mime.starts_with("audio/ogg") {
                    return ("audio".into(), json!({ "url": url, "duration": a["duration"] }));
                }
            }
            let is_gif = mime == "image/gif" || attr(d, "documentAttributeAnimated").is_some();
            let size = attr(d, "documentAttributeImageSize");
            if is_gif {
                let (w, h) = size.map(|s| (s["w"].clone(), s["h"].clone())).unwrap_or((json!(0), json!(0)));
                return ("gif".into(), json!({ "url": url, "thumb": if thumb.is_empty() { &url } else { &thumb }, "width": w, "height": h }));
            }
            // Ảnh gửi dạng tệp (có kích thước ảnh) → hiện như ảnh.
            if mime.starts_with("image/") && size.is_some() {
                let s = size.unwrap();
                // Ảnh gửi dạng tệp: giữ tên / dung lượng (danh sách File ở sidebar liệt kê như app Lotus).
                return ("photo".into(), json!({ "url": url, "thumb": if thumb.is_empty() { &url } else { &thumb }, "width": s["w"], "height": s["h"], "caption": text,
                                                "name": name, "size": d["size"], "ext": ext_of(&name) }));
            }
            let name = if name.is_empty() { "Tệp".to_string() } else { name };
            ("file".into(), json!({ "url": url, "name": name, "size": d["size"], "ext": ext_of(&name), "caption": text }))
        }
        "messageMediaWebPage" => {
            let wp = &media["webpage"];
            let url = wp["url"].as_str().unwrap_or("");
            if wp["_"] != "webPage" || url.is_empty() {
                return plain("");
            }
            let host = url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("").trim_start_matches("www.");
            let site = wp["site_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(host);
            (
                "link".into(),
                json!({
                    "url": url, "title": wp["title"].as_str().unwrap_or(""), "description": wp["description"].as_str().unwrap_or(""),
                    "thumb": wp["photo"]["link_cdn"].as_str().unwrap_or(""), "site": site, "text": text,
                }),
            )
        }
        "messageMediaContact" => {
            let name = format!("{} {}", media["first_name"].as_str().unwrap_or(""), media["last_name"].as_str().unwrap_or(""));
            ("contact".into(), json!({ "userId": i64v(&media["user_id"]).to_string(), "name": name.trim(), "phone": media["phone_number"], "avatar": "" }))
        }
        "messageMediaGeo" | "messageMediaGeoLive" | "messageMediaVenue" => {
            let g = &media["geo"];
            let (lat, long) = (g["lat"].as_f64().unwrap_or(0.0), g["long"].as_f64().unwrap_or(0.0));
            let title = media["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Vị trí");
            (
                "link".into(),
                json!({
                    "url": format!("https://maps.google.com/?q={lat},{long}"), "title": format!("📍 {title}"),
                    "description": media["address"].as_str().unwrap_or(""), "thumb": "", "site": "Google Maps", "text": text,
                }),
            )
        }
        "messageMediaPoll" => {
            let q = &media["poll"]["question"];
            let question = q.as_str().or_else(|| q["text"].as_str()).unwrap_or("");
            plain(&format!("📊 Bình chọn: {question}"))
        }
        "messageMediaProduct" | "messageMediaOrderProduct" => plain("🛍 [Sản phẩm]"),
        "messageMediaDice" => plain(media["emoticon"].as_str().unwrap_or("🎲")),
        _ => plain("[Đính kèm]"),
    }
}

/// Tóm tắt một tin (cho khối trích dẫn khi trả lời).
fn summary_of(ty: &str, c: &Value) -> String {
    let caption = c["caption"].as_str().filter(|t| !t.is_empty());
    match ty {
        "text" => c.as_str().unwrap_or("").to_string(),
        "service" => c.as_str().or(c["text"].as_str()).unwrap_or("").to_string(),
        "photo" if c["sticker"] == true => "🎟 Sticker".into(),
        "photo" => caption.map(|t| format!("🖼 {t}")).unwrap_or_else(|| "🖼 Hình ảnh".into()),
        "gif" => "🖼 GIF".into(),
        "video" => "🎬 Video".into(),
        "audio" => "🎤 Tin nhắn thoại".into(),
        "file" => format!("📎 {}", c["name"].as_str().unwrap_or("Tệp")),
        "link" => c["text"].as_str().filter(|t| !t.is_empty()).or(c["url"].as_str()).unwrap_or("").to_string(),
        "contact" => format!("👤 {}", c["name"].as_str().unwrap_or("Danh thiếp")),
        "call" => "📞 Cuộc gọi".into(),
        _ => String::new(),
    }
}

trait Mode600 {
    fn mode_600(&mut self) -> &mut Self;
}

impl Mode600 for std::fs::OpenOptions {
    #[cfg(unix)]
    fn mode_600(&mut self) -> &mut Self {
        use std::os::unix::fs::OpenOptionsExt;
        self.mode(0o600)
    }
    #[cfg(not(unix))]
    fn mode_600(&mut self) -> &mut Self {
        self
    }
}
