// SPDX-License-Identifier: GPL-3.0-or-later
//
// Diễn giải `type` + `content` của tin nhắn Lotus Chat (định dạng phẳng của locord-server) thành
// `ParsedContent` chung của Zacord. Các `type` của Lotus là từ đơn (không có dấu chấm) nên không trùng
// với kiểu của Zalo ("chat.photo", "webchat", "group.event"…) — `content::parse_content` gọi vào đây trước.
//
// `type` quyết định kiểu; `content` là chuỗi (tin chữ / tin hệ thống) hoặc object với các trường phẳng:
//   text      "chuỗi"                                              → Text
//   service   "chuỗi" (vào/rời nhóm, đổi tên, ghim…)               → System
//   photo     { url, thumb, width, height, album?: {id, index, total} }
//   gif       { url, thumb, width, height }
//   video     { url, thumb, width, height }
//   audio     { url }
//   file      { url, name, size, ext? }
//   sticker   { id, setId }
//   link      { url, title, description, thumb }
//   contact   { userId, name, avatar, phone }
//   call      { video, duration, outgoing, missed? }
//   reminder  { id, title, start(ms), repeat(0..3), emoji }

use serde_json::Value;

use super::content::{Kind, ParsedContent};
use super::types::{Message, jbool, jnum, jnum_str, jstr};

/// Các `type` tin nhắn mà locord-server phát.
pub const LOTUS_TYPES: [&str; 13] =
    ["text", "service", "photo", "gif", "video", "audio", "file", "sticker", "link", "contact", "call", "reminder", "poll"];

pub fn is_lotus_type(ty: &str) -> bool {
    LOTUS_TYPES.contains(&ty)
}

/// Tin hệ thống của Lotus (vào/rời nhóm…) — không tính là tin chưa đọc.
pub fn is_service(ty: &str) -> bool {
    ty == "service"
}

fn file_suffix(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_string(),
        _ => String::new(),
    }
}

/// Diễn giải tin của locord-server. `None` = `type` không phải kiểu phẳng của Lotus (để parser Zalo xử lý).
pub fn parse(m: &Message) -> Option<ParsedContent> {
    if !is_lotus_type(&m.r#type) {
        return None;
    }
    Some(parse_inner(m))
}

fn parse_inner(m: &Message) -> ParsedContent {
    let mut out = ParsedContent::default();
    let ty = m.r#type.as_str();

    // Chuỗi: tin chữ hoặc tin hệ thống.
    if let Some(s) = m.content.as_str() {
        if s.is_empty() {
            return out;
        }
        out.kind = match ty {
            "service" | "recalled" => Kind::System,
            "" | "text" => Kind::Text,
            _ => Kind::Unknown,
        };
        out.text = s.to_string();
        return out;
    }
    let c = &m.content;
    if !c.as_object().is_some_and(|o| !o.is_empty()) {
        return out;
    }
    // Chữ gõ kèm (chú thích ảnh / video / tệp): ảnh dùng `title` như Zalo, loại khác dùng `text`.
    let caption = jstr(c, "caption");

    out.url = jstr(c, "url");
    out.thumb_url = jstr(c, "thumb");
    out.title = jstr(c, "title");
    out.description = jstr(c, "description");
    out.width = jnum(c, "width") as i32;
    out.height = jnum(c, "height") as i32;
    out.kind = match ty {
        "photo" if jbool(c, "sticker") => {
            out.sticker_anim = jstr(c, "anim");
            Kind::Sticker
        }
        "photo" => {
            out.title = caption.clone();
            // Ảnh gửi dạng tệp (có tên gốc) — sidebar liệt kê ở mục File.
            out.file_name = jstr(c, "name");
            out.file_size = jnum(c, "size");
            out.file_ext = jstr(c, "ext");
            if let Some(album) = c.get("album").filter(|a| a.is_object()) {
                out.album_id = jnum_str(album, "id");
                out.album_index = jnum(album, "index") as i32;
                out.album_total = jnum(album, "total") as i32;
            }
            Kind::Photo
        }
        "gif" => Kind::Gif,
        "video" => {
            out.text = caption.clone();
            out.file_name = jstr(c, "name");
            Kind::Video
        }
        "audio" => Kind::Audio,
        "file" => {
            out.file_name = jstr(c, "name");
            out.title = out.file_name.clone();
            out.file_size = jnum(c, "size");
            out.file_ext = jstr(c, "ext");
            if out.file_ext.is_empty() {
                out.file_ext = file_suffix(&out.file_name);
            }
            out.text = caption.clone();
            Kind::File
        }
        "sticker" => {
            out.sticker_id = jnum_str(c, "id");
            out.sticker_cat_id = jnum_str(c, "setId");
            Kind::Sticker
        }
        // Xem trước link: `title` = chữ người gõ (như Zalo), tiêu đề trang ở `link_page_title`.
        "link" => {
            out.link_page_title = out.title.clone();
            out.link_site = jstr(c, "site");
            let typed = jstr(c, "text");
            out.title = if typed.is_empty() { out.url.clone() } else { typed.clone() };
            out.text = out.title.clone();
            Kind::Link
        }
        "contact" => {
            out.contact_uid = jnum_str(c, "userId");
            out.contact_phone = jstr(c, "phone");
            out.title = jstr(c, "name");
            out.thumb_url = jstr(c, "avatar");
            out.text = out.title.clone(); // tên để hiện ở preview danh sách hội thoại
            Kind::Contact
        }
        "call" => {
            out.call_video = jbool(c, "video");
            out.call_duration = jnum(c, "duration") as i32;
            out.call_outgoing = jbool(c, "outgoing");
            out.call_missed = jbool(c, "missed") || out.call_duration <= 0;
            Kind::Call
        }
        "reminder" => {
            out.reminder_id = jnum_str(c, "id");
            out.reminder_title = jstr(c, "title");
            out.reminder_start = jnum(c, "start");
            out.reminder_repeat = jnum(c, "repeat") as i32;
            out.reminder_emoji = jstr(c, "emoji");
            Kind::Reminder
        }
        "service" | "recalled" => {
            out.text = jstr(c, "text");
            out.thumb_url = jstr(c, "photo"); // đổi ảnh nhóm → ảnh mới
            out.convo_card = c.get("convoCard").and_then(Value::as_bool).unwrap_or(false);
            out.group_card = c.get("groupCard").and_then(Value::as_bool).unwrap_or(false);
            out.url = jstr(c, "inviteLink");
            Kind::System
        }
        _ => {
            out.text = out.title.clone();
            Kind::Unknown
        }
    };
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(ty: &str, content: Value) -> Message {
        Message { r#type: ty.into(), content, lotus: true, ..Default::default() }
    }

    #[test]
    fn text_and_system() {
        assert_eq!(parse_inner(&msg("text", json!("xin chào"))).kind, Kind::Text);
        assert_eq!(parse_inner(&msg("recalled", json!("x"))).kind, Kind::System);
        let card = parse_inner(&msg("service", json!({ "text": "A đã tạo convo mới", "convoCard": true, "inviteLink": "https://l/x" })));
        assert!(card.convo_card && card.kind == Kind::System && card.url == "https://l/x" && card.text == "A đã tạo convo mới");
        let grp = parse_inner(&msg("service", json!({ "text": "Bạn đã tạo nhóm.", "groupCard": true, "inviteLink": "https://g" })));
        assert!(grp.group_card && !grp.convo_card && grp.url == "https://g");
        let photo = parse_inner(&msg("service", json!({ "text": "A đã thay đổi ảnh nhóm", "photo": "https://p" })));
        assert_eq!((photo.thumb_url.as_str(), photo.convo_card), ("https://p", false));
        let ev = parse_inner(&msg("service", json!("Tinozimo đã tham gia nhóm")));
        assert_eq!(ev.kind, Kind::System);
        assert_eq!(ev.text, "Tinozimo đã tham gia nhóm");
        assert_eq!(parse_inner(&msg("text", json!(""))).kind, Kind::Empty);
        assert_eq!(parse_inner(&msg("photo", json!({}))).kind, Kind::Empty);
    }

    #[test]
    fn photo_album_and_file() {
        let p = parse_inner(&msg(
            "photo",
            json!({"url":"h","thumb":"t","width":10,"height":"20","album":{"id":"g1","index":2,"total":3}}),
        ));
        assert_eq!(p.kind, Kind::Photo);
        assert_eq!((p.album_id.as_str(), p.album_index, p.album_total, p.width, p.height), ("g1", 2, 3, 10, 20));
        assert_eq!((p.url.as_str(), p.thumb_url.as_str()), ("h", "t"));

        let f = parse_inner(&msg("file", json!({"name":"a.PDF","url":"u","size":2048})));
        assert_eq!((f.kind, f.file_ext.as_str(), f.file_size, f.file_name.as_str()), (Kind::File, "PDF", 2048, "a.PDF"));
    }

    #[test]
    fn sticker_contact_and_call() {
        let s = parse_inner(&msg("photo", json!({"url": "https://a/t.jpg", "thumb": "https://a/t.jpg", "anim": "https://a/s.tgs", "sticker": true})));
        assert_eq!((s.kind, s.url.as_str(), s.sticker_anim.as_str()), (Kind::Sticker, "https://a/t.jpg", "https://a/s.tgs"));
        let s = parse_inner(&msg("sticker", json!({"id": 5, "setId": 7})));
        assert_eq!((s.kind, s.sticker_id.as_str(), s.sticker_cat_id.as_str()), (Kind::Sticker, "5", "7"));

        let c = parse_inner(&msg("contact", json!({"userId": 9, "name":"An","avatar":"a","phone":"090"})));
        assert_eq!((c.kind, c.contact_uid.as_str(), c.title.as_str(), c.thumb_url.as_str()), (Kind::Contact, "9", "An", "a"));

        let c = parse_inner(&msg("call", json!({"video":true,"duration":65,"outgoing":true})));
        assert_eq!(c.kind, Kind::Call);
        assert!(c.call_video && c.call_outgoing && !c.call_missed);
        assert_eq!(c.call_duration, 65);
        assert!(parse_inner(&msg("call", json!({"video":false}))).call_missed);
    }

    #[test]
    fn captions_and_link_preview() {
        let p = parse_inner(&msg("photo", json!({"url":"u","caption":"chú thích"})));
        assert_eq!((p.kind, p.title.as_str()), (Kind::Photo, "chú thích"));
        let f = parse_inner(&msg("file", json!({"url":"u","name":"a.xlsx","size":1,"caption":"gửi c"})));
        assert_eq!((f.kind, f.text.as_str(), f.file_ext.as_str()), (Kind::File, "gửi c", "xlsx"));
        let v = parse_inner(&msg("video", json!({"url":"u","thumb":"t","caption":"xem nhé"})));
        assert_eq!((v.kind, v.text.as_str(), v.thumb_url.as_str()), (Kind::Video, "xem nhé", "t"));
        let l = parse_inner(&msg("link", json!({"url":"https://a.vn/x","title":"Trang A","description":"mô tả","thumb":"t","site":"a.vn","text":"xem https://a.vn/x"})));
        assert_eq!(l.kind, Kind::Link);
        assert_eq!((l.title.as_str(), l.link_page_title.as_str(), l.link_site.as_str()), ("xem https://a.vn/x", "Trang A", "a.vn"));
    }

    #[test]
    fn reminder_and_unknown() {
        let r = parse_inner(&msg("reminder", json!({"id":"r9","title":"Họp","start":1700000000000i64,"repeat":2,"emoji":"⏰"})));
        assert_eq!(r.kind, Kind::Reminder);
        assert_eq!((r.reminder_id.as_str(), r.reminder_title.as_str(), r.reminder_repeat), ("r9", "Họp", 2));
        assert_eq!(r.reminder_start, 1700000000000);
        assert_eq!(parse_inner(&msg("poll", json!({"title":"?"}))).kind, Kind::Unknown);
    }
}
