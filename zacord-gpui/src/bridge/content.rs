// SPDX-License-Identifier: GPL-3.0-or-later
//
// zca-bridge — diễn giải `content` + `type` của một Zalo message thành kiểu có nhãn để UI render.
//
// Phân loại theo trường `type` (quan sát dữ liệu THẬT):
//   webchat                       → Text (content là chuỗi)
//   chat.photo                    → Photo   { thumb, href, params(width/height) }
//   chat.gif                      → Gif     { thumb, href }
//   chat.video.msg                → Video   { thumb(poster), href, params(video_width/height) }
//   share.file                    → File    { title(tên), href(tải), params(fileSize/fileExt) }
//   chat.sticker                  → Sticker { id, catId, type } (không có URL → resolve qua /stickers)
//   chat.recommended(recommened.link) → Link { title, href, description }
//   chat.voice / *audio*          → Audio   { href }
//   chat.list.action/delete/undo/group.poll → System (text hệ thống)
//   group.event (server tự dựng từ sự kiện vào/rời nhóm) → System
//   còn lại                       → Text/Unknown

use serde_json::Value;

use super::types::{Message, as_obj, jarr, jbool, jnum_str, jstr, num_str, to_i64};

/// Một mục trong thông báo OA kiểu "list.action" (attach_data.attachs[]). Item đầu thường là
/// header (ảnh banner + tiêu đề + mô tả nhiều dòng); các item sau là hàng hành động (icon + nhãn).
#[derive(Clone, Debug, Default)]
pub struct ListActionItem {
    pub title: String,
    pub description: String, // mô tả nhiều dòng (giữ \n)
    pub thumb: String,       // URL ảnh/icon
    pub r#type: String,      // l.a.header.only / l.a.child.full …
    pub action: String,      // action.open.* (hiện chưa xử lý, chỉ hiển thị)
    pub url: String,         // href nếu có
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Empty,
    Text,
    System,     // tin hệ thống (đăng nhập, đã xóa, chốt bình chọn…)
    ListAction, // thông báo OA nhiều phần (ảnh + tiêu đề + mô tả + hành động), dữ liệu ở attach_data hoặc content
    Link,
    Photo,
    Gif,
    Video,
    Audio,
    File,
    Sticker,
    Call,     // tin thông báo cuộc gọi thoại/video (đi/đến, đã nghe/nhỡ)
    Reminder, // tin nhắc hẹn (chat.todo) — render thẻ + nút "Xem chi tiết"
    Contact,  // danh thiếp (chia sẻ liên hệ) — recommened.user: title=tên, thumb=avatar, params=uid
    BankCard,   // thẻ "Tài khoản ngân hàng" (zinstant.bankcard): QR chuyển khoản + ngân hàng — xem bridge::bankcard
    FriendCard, // thiệp "Bạn vừa kết bạn với X" (chat.ecard show.profile) — banner chào mừng + nút gửi sticker chào
    Unknown,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedContent {
    pub kind: Kind,

    // Thông báo OA list.action (Kind::ListAction).
    pub list_items: Vec<ListActionItem>,

    pub text: String,  // text / caption / tiêu đề
    pub url: String,   // href (link / tải file / media)
    pub title: String, // tiêu đề link hoặc tên file
    pub description: String,
    pub thumb_url: String, // ảnh thu nhỏ / poster

    // File metadata.
    pub file_name: String,
    pub file_ext: String,
    pub file_size: i64,

    // Kích thước media (ảnh/video) nếu có.
    pub width: i32,
    pub height: i32,

    // Sticker.
    pub sticker_id: String,
    pub sticker_cat_id: String,
    pub sticker_type: String,
    pub sticker_anim: String, // Lotus / Telegram: tệp hoạt ảnh (.tgs / .webm); ảnh tĩnh nằm ở `url`

    // Album ảnh (nhiều ảnh gửi cùng lúc chia sẻ group_layout_id).
    pub album_id: String, // group_layout_id ("" nếu ảnh đơn)
    pub album_index: i32, // id_in_group
    pub album_total: i32, // total_item_in_group
    /// Lotus: tin hệ thống mở đầu Convo → thẻ "Chủ đề thảo luận" + nút (link mời ở `url`).
    pub convo_card: bool,
    /// Lotus: tin "đã tạo nhóm" → thẻ có nút Thêm người / Sao chép link mời (link ở `url`).
    pub group_card: bool,

    // Cuộc gọi (Kind::Call).
    pub call_video: bool,    // true = video, false = thoại
    pub call_missed: bool,   // true = nhỡ/hủy (duration 0), false = đã nghe
    pub call_outgoing: bool, // true = gọi đi, false = gọi đến
    pub call_duration: i32,  // thời lượng (giây), 0 nếu nhỡ

    // Danh thiếp (Kind::Contact) — từ content recommened.user. (tên = title, avatar = thumb_url)
    pub contact_uid: String,   // id người được chia sẻ (field `params`)
    pub contact_phone: String, // số điện thoại (trong `description` JSON), nếu có
    pub contact_qr: String,    // URL ảnh QR danh thiếp (trong `description` JSON), nếu có

    // Nhắc hẹn (Kind::Reminder) — bóc từ content chat.todo.
    pub reminder_id: String,
    pub reminder_title: String,
    pub reminder_start: i64, // epoch ms
    pub reminder_repeat: i32, // 0 None, 1 Daily, 2 Weekly, 3 Monthly
    pub reminder_emoji: String,

    // Xem trước link (Kind::Link) — `title` của Zalo là NỘI DUNG tin người gõ (hoặc chính URL), còn thông
    // tin trang nằm ở params: mediaTitle (tiêu đề trang) + src (tên miền); mô tả = description, ảnh = thumb.
    pub link_site: String,
    pub link_page_title: String,

    // Thẻ tài khoản ngân hàng (Kind::BankCard): URL trang dữ liệu (pcItem.data_url).
    pub bank_data_url: String,

    // Thiệp kết bạn (Kind::FriendCard).
    pub card_text: String,        // "Bạn vừa kết bạn với X"
    pub card_banner: String,      // ảnh nền thiệp
    pub card_avatar: String,      // avatar người bạn mới
    pub card_button: String,      // nhãn nút ("Gửi Sticker xin chào")
    pub card_sticker_id: String,  // sticker chào gợi ý
    pub card_sticker_cat: String,
}

impl ParsedContent {
    pub fn summary(&self) -> String {
        match self.kind {
            Kind::Empty => String::new(),
            Kind::Text => replace_emoticons(&self.text),
            Kind::System => self.text.clone(),
            Kind::ListAction => {
                if self.text.is_empty() { "📋 Thông báo".into() } else { self.text.clone() }
            }
            Kind::Link => format!("🔗 {}", if self.title.is_empty() { &self.url } else { &self.title }),
            Kind::Photo => "🖼 Hình ảnh".into(),
            Kind::Gif => "🖼 GIF".into(),
            Kind::Video => "🎬 Video".into(),
            Kind::Audio => "🎤 Tin nhắn thoại".into(),
            Kind::File => {
                format!("📎 {}", if self.file_name.is_empty() { "Tệp" } else { &self.file_name })
            }
            Kind::Sticker => "🎟 Sticker".into(),
            Kind::FriendCard => format!("🤝 {}", self.card_text),
            Kind::BankCard => "🏦 Tài khoản ngân hàng (mã QR chuyển khoản)".into(),
            Kind::Reminder => format!(
                "⏰ {}",
                if self.reminder_title.is_empty() { "Nhắc hẹn" } else { &self.reminder_title }
            ),
            Kind::Contact => {
                format!("👤 {}", if self.title.is_empty() { "Danh thiếp" } else { &self.title })
            }
            Kind::Call => format!(
                "{}{}",
                if self.call_video { "📹 " } else { "📞 " },
                if self.call_missed { "Cuộc gọi nhỡ" } else { "Cuộc gọi" }
            ),
            Kind::Unknown => {
                if self.text.is_empty() { "[tin nhắn]".into() } else { self.text.clone() }
            }
        }
    }
}

/// `params` trong content là một CHUỖI JSON lồng (vd "{\"fileSize\":\"621330\",\"fileExt\":\"mp4\"}").
fn parse_params(content: &Value) -> Value {
    content.get("params").map(as_obj).unwrap_or(Value::Null)
}

fn is_video_ext(e: &str) -> bool {
    matches!(e.to_lowercase().as_str(), "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v")
}

fn file_suffix(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_string(),
        _ => String::new(),
    }
}

fn is_null(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// Tin zinstant (chat.webcontent). Payload là `content` (realtime) hoặc attach_data.attachs[0] (đồng bộ từ
/// backup); title/description của nó thường RỖNG, nội dung nằm trong `params`:
///   - item.bundle_data (chuỗi JSON) .post {title, description, thumbnail, url} + .items[] → bài viết OA;
///   - customMsg.msg {vi, en} → bản chữ của tin.
/// None = để parse_content xử lý tiếp (thẻ ngân hàng, tin đã có chữ sẵn, không có gì để hiện).
fn parse_webcontent(m: &Message) -> Option<ParsedContent> {
    let obj = if m.content.is_object() { &m.content } else { jarr(&m.attach_data, "attachs").first()? };
    if jstr(obj, "action") == "zinstant.bankcard" {
        return None;
    }
    let params = parse_params(obj);
    let bundle = ["item", "pcItem"]
        .iter()
        .filter_map(|k| params.get(k)?.get("bundle_data").map(as_obj))
        .find(|b| b.get("post").is_some_and(Value::is_object));
    if let Some(bundle) = bundle {
        let item = |o: &Value, ty: &str| ListActionItem {
            title: jstr(o, "title"),
            description: jstr(o, "description"),
            thumb: jstr(o, "thumbnail"),
            r#type: ty.into(),
            action: jstr(o, "action_type"),
            url: jstr(o, "url"),
        };
        let head = item(&bundle["post"], "l.a.header.only");
        if !head.title.is_empty() || !head.description.is_empty() {
            let text = if head.title.is_empty() { head.description.clone() } else { head.title.clone() };
            let mut list_items = vec![head];
            list_items.extend(jarr(&bundle, "items").iter().map(|o| item(o, "l.a.child.full")));
            return Some(ParsedContent { kind: Kind::ListAction, text, list_items, ..Default::default() });
        }
    }
    // Đã có chữ (tin backup: content là chuỗi; hoặc object có title/description) → giữ cách hiện cũ.
    if m.content.as_str().is_some_and(|s| !s.is_empty())
        || !jstr(obj, "title").is_empty()
        || !jstr(obj, "description").is_empty()
    {
        return None;
    }
    let msg = params.get("customMsg").map(as_obj)?.get("msg").map(as_obj)?;
    let text = ["vi", "en"].iter().map(|k| jstr(&msg, k)).find(|t| !t.trim().is_empty())?;
    Some(ParsedContent { kind: Kind::Text, text, ..Default::default() })
}

pub fn parse_content(m: &Message) -> ParsedContent {
    // Tin Lotus Chat: định dạng phẳng riêng (xem bridge::lotus_content).
    if m.lotus {
        if let Some(parsed) = super::lotus_content::parse(m) {
            return parsed;
        }
    }
    let mut out = ParsedContent::default();
    let mut ty = m.r#type.clone();
    // Nếu `type` không phải nhãn chuỗi đã biết, suy ra từ msgType (số) — giúp tin realtime /
    // sync (type có thể là số) vẫn nhận đúng ảnh/file/video/sticker thay vì ra text "Hình ảnh".
    if !ty.starts_with("chat.") && !ty.starts_with("share.") && ty != "webchat" && ty != "recalled" {
        match m.msg_type {
            3 | 4 => ty = "chat.photo".into(),
            23 => ty = "chat.gif".into(),
            19 => ty = "chat.video.msg".into(),
            22 => ty = "share.file".into(),
            10 => ty = "chat.sticker".into(),
            12 => ty = "chat.recommended".into(),
            _ => {}
        }
    }

    // 0) Thông báo OA kiểu "list.action" (vd "Đăng nhập Zalo trên máy tính thành công"). Mảng item (ảnh
    // banner + mô tả nhiều dòng + hàng hành động) nằm ở attach_data.attachs[] với tin đồng bộ từ backup
    // (content chỉ là tiêu đề ngắn), còn tin REALTIME thì chính `content` là mảng đó.
    // Có item → dựng Kind::ListAction để render card đầy đủ; không có thì rơi xuống System (text thuần).
    if ty == "chat.list.action" || ty.ends_with(".list.action") {
        let mut items = jarr(&m.attach_data, "attachs");
        if items.is_empty() {
            items = m.content.as_array().map(Vec::as_slice).unwrap_or(&[]);
        }
        if !items.is_empty() {
            out.kind = Kind::ListAction;
            for o in items {
                out.list_items.push(ListActionItem {
                    title: jstr(o, "title"),
                    description: jstr(o, "description"),
                    thumb: jstr(o, "thumb"),
                    r#type: jstr(o, "type"),
                    action: jstr(o, "action"),
                    url: jstr(o, "href"),
                });
            }
            // text summary: tiêu đề item đầu (hoặc content) để hiện ở preview danh sách hội thoại.
            out.text = match out.list_items.first() {
                Some(first) if !first.title.is_empty() => first.title.clone(),
                _ => m.content.as_str().unwrap_or_default().to_string(),
            };
            return out;
        }
    }

    // 0b) Tin zinstant của OA (chat.webcontent): bài viết broadcast → card; tin khác → chữ thay thế.
    if ty.starts_with("chat.webcontent") {
        if let Some(parsed) = parse_webcontent(m) {
            return parsed;
        }
    }

    // 1) text thuần.
    if let Some(s) = m.content.as_str() {
        if s.is_empty() {
            out.kind = Kind::Empty;
            return out;
        }
        // Sticker dạng chuỗi "[^catId,id^]" (tin đồng bộ từ điện thoại / lịch sử cũ) → Sticker như dạng object.
        if let Some((cat, id)) = sticker_code(s) {
            out.kind = Kind::Sticker;
            out.sticker_cat_id = cat;
            out.sticker_id = id;
            return out;
        }
        // Một số tin hệ thống cũng là chuỗi (list.action/delete/undo).
        out.kind = if matches!(ty.as_str(), "chat.list.action" | "chat.delete" | "chat.undo" | "recalled" | "group.event") {
            Kind::System
        } else {
            Kind::Text
        };
        out.text = s.to_string();
        return out;
    }

    let obj = &m.content;
    let Some(map) = obj.as_object() else {
        out.kind = Kind::Empty;
        return out;
    };

    // Cuộc gọi: recommened.call/calltime/misscall/callback, hoặc description "Cuộc gọi".
    // Server đã chuẩn hoá (gộp action/params + cờ `outgoing`) để nhận diện ở đây.
    {
        let action = jstr(obj, "action");
        let desc = jstr(obj, "description");
        if desc == "Cuộc gọi" || action.contains("call") {
            out.kind = Kind::Call;
            let params = parse_params(obj);
            out.call_video = params.get("calltype").map(to_i64).unwrap_or(0) == 1;
            out.call_duration = params.get("duration").map(to_i64).unwrap_or(0) as i32;
            out.call_missed = action.contains("misscall") || out.call_duration <= 0;
            out.call_outgoing = jbool(obj, "outgoing");
            return out;
        }
    }

    // Nhắc hẹn: thực tế đến dưới dạng `chat.ecard` (action "show.profile") với dữ liệu nhắc hẹn
    // LỒNG 3 tầng: content.params(JSON) → actions[0].data(JSON) {act,data} → data(JSON) {reminderId,
    // startTime, repeat, emoji, params:{title}, ...}. act = "create_reminder11"/"remind_reminder11".
    if ty == "chat.ecard" {
        let p = parse_params(obj); // content.params
        let acts = jarr(&p, "actions");
        let act_data = acts.first().and_then(|a| a.get("data")).map(as_obj).unwrap_or(Value::Null);
        let act = jstr(&act_data, "act");
        let href = jstr(obj, "href");
        if act.contains("reminder") || href.contains("reminder") {
            out.kind = Kind::Reminder;
            let inner = act_data.get("data").map(as_obj).unwrap_or(Value::Null); // object nhắc hẹn
            let ip = inner.get("params").map(as_obj).unwrap_or(Value::Null);
            out.reminder_title = jstr(&ip, "title");
            if out.reminder_title.is_empty() {
                out.reminder_title = jstr(&p, "previewTxt");
            }
            let fnum = |k: &str| inner.get(k).and_then(Value::as_f64).unwrap_or(0.0) as i64;
            out.reminder_start = fnum("startTime");
            if out.reminder_start == 0 {
                out.reminder_start = fnum("editTime");
            }
            out.reminder_repeat = inner.get("repeat").and_then(Value::as_i64).unwrap_or(0) as i32;
            out.reminder_emoji = jstr(&inner, "emoji");
            out.reminder_id = jnum_str(&inner, "reminderId");
            if out.reminder_id.is_empty() {
                out.reminder_id = jnum_str(&inner, "topicId");
            }
            return out;
        }
        // Thiệp kết bạn: action "show.profile" + notifyTxt "Bạn vừa kết bạn với …" (+ nút gửi sticker chào).
        let notify = jstr(&p, "notifyTxt");
        let send_sticker = acts.iter().find(|a| jstr(a, "actionId").contains("sendsticker"));
        if jstr(obj, "action") == "show.profile" && (send_sticker.is_some() || notify.contains("kết bạn")) {
            out.kind = Kind::FriendCard;
            out.card_text = if notify.is_empty() { jstr(obj, "description") } else { notify };
            out.card_banner = jstr(obj, "href");
            out.card_avatar = jstr(obj, "thumb");
            if let Some(a) = send_sticker {
                out.card_button = jstr(a, "name");
                let data = a.get("data").map(as_obj).unwrap_or(Value::Null);
                out.card_sticker_id = jnum_str(&data, "id");
                out.card_sticker_cat = jnum_str(&data, "catId");
            }
            if out.card_button.is_empty() {
                out.card_button = "Gửi lời chào".into();
            }
            return out;
        }
        // ecard khác (không phải nhắc hẹn / thiệp kết bạn) → rơi xuống xử lý thường bên dưới.
    }

    // Sticker: content {catId/catId, id, type} — không có href.
    if ty == "chat.sticker" || (map.contains_key("id") && map.contains_key("catId")) {
        out.kind = Kind::Sticker;
        out.sticker_id = jnum_str(obj, "id");
        out.sticker_cat_id = jnum_str(obj, "catId");
        out.sticker_type = jnum_str(obj, "type");
        return out;
    }

    if map.is_empty() {
        out.kind = Kind::Empty;
        return out;
    }

    out.title = jstr(obj, "title");
    out.url = jstr(obj, "href");
    out.description = jstr(obj, "description");
    out.thumb_url = jstr(obj, "thumb");
    let action = jstr(obj, "action");
    let params = parse_params(obj);
    out.file_ext = jstr(&params, "fileExt");
    out.file_size = params.get("fileSize").map(to_i64).unwrap_or(0);
    let dim = |a: &str, b: &str| {
        let v = if is_null(params.get(a)) { params.get(b) } else { params.get(a) };
        v.map(to_i64).unwrap_or(0) as i32
    };
    out.width = dim("width", "video_width");
    out.height = dim("height", "video_height");

    // Phân loại theo type.
    if ty == "chat.photo" {
        out.kind = Kind::Photo;
        // Album: nhiều ảnh cùng group_layout_id.
        if params.get("is_group_layout").and_then(Value::as_i64) == Some(1)
            || params.get("group_layout_id").is_some()
        {
            out.album_id = params.get("group_layout_id").map(num_str).unwrap_or_default();
            out.album_index = params.get("id_in_group").map(to_i64).unwrap_or(0) as i32;
            out.album_total = params.get("total_item_in_group").map(to_i64).unwrap_or(0) as i32;
        }
        return out;
    }
    if ty == "chat.gif" {
        out.kind = Kind::Gif;
        return out;
    }
    if ty == "chat.video.msg" {
        out.kind = Kind::Video;
        return out;
    }
    if ty.contains("voice") || ty.contains("audio") {
        out.kind = Kind::Audio;
        return out;
    }
    if ty == "share.file" {
        out.kind = Kind::File;
        out.file_name = out.title.clone();
        if out.file_ext.is_empty() && !out.file_name.is_empty() {
            out.file_ext = file_suffix(&out.file_name);
        }
        return out;
    }
    // Danh thiếp (chia sẻ liên hệ): action "recommened.user" — title=tên, thumb=avatar, params=uid,
    // description là CHUỖI JSON lồng {phone, qrCodeUrl, gUid}. Render thành thẻ hồ sơ bấm được.
    if action == "recommened.user" || action == "recommended.user" {
        out.kind = Kind::Contact;
        out.contact_uid = jstr(obj, "params");
        let dd = as_obj(&Value::String(jstr(obj, "description")));
        if dd.is_object() {
            out.contact_phone = jstr(&dd, "phone");
            out.contact_qr = jstr(&dd, "qrCodeUrl");
        }
        out.text = out.title.clone(); // tên để hiện ở preview danh sách hội thoại
        return out;
    }
    if action.starts_with("recommened") || action.starts_with("recommended") || ty == "chat.recommended" {
        out.kind = Kind::Link;
        out.text = out.title.clone();
        let p = parse_params(obj);
        out.link_site = jstr(&p, "src");
        out.link_page_title = jstr(&p, "mediaTitle");
        return out;
    }
    // Thẻ tài khoản ngân hàng: dữ liệu (tên NH, STK, QR) nằm ở trang `pcItem.data_url` (item.data_url dự phòng).
    if action == "zinstant.bankcard" {
        let p = parse_params(obj);
        let url_of = |k: &str| p.get(k).and_then(|i| i.get("data_url")).and_then(Value::as_str).unwrap_or("").to_string();
        out.kind = Kind::BankCard;
        out.bank_data_url = {
            let pc = url_of("pcItem");
            if pc.is_empty() { url_of("item") } else { pc }
        };
        out.text = out.summary();
        return out;
    }
    // Thông báo hệ thống của nhóm (vd "👀 Chỉ trưởng/phó nhóm được gửi tin nhắn…"): type là "webchat"
    // nhưng content là object action="msginfo.*", text nằm ở `title` (hoặc `description`). Nhận diện
    // theo action để render kiểu system (canh giữa, mờ) thay vì như tin thường có avatar/tên.
    if ty.starts_with("chat.webcontent")
        || ty == "group.poll"
        || ty == "chat.list.action"
        || ty == "chat.delete"
        || action.starts_with("msginfo")
    {
        out.kind = Kind::System;
        out.text = if out.title.is_empty() { out.description.clone() } else { out.title.clone() };
        return out;
    }

    // Fallback: có href + ext → đoán ảnh/video/file; không thì Unknown.
    if !out.url.is_empty() || !out.file_ext.is_empty() {
        out.file_name = out.title.clone();
        out.kind = if is_video_ext(&out.file_ext) { Kind::Video } else { Kind::File };
        return out;
    }
    out.kind = Kind::Unknown;
    out.text = out.title.clone();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(ty: &str, content: Value) -> Message {
        Message { r#type: ty.into(), content, ..Default::default() }
    }

    #[test]
    fn text_and_system() {
        assert_eq!(parse_content(&msg("webchat", json!("xin chào"))).kind, Kind::Text);
        assert_eq!(parse_content(&msg("chat.undo", json!("x"))).kind, Kind::System);
        let ev = parse_content(&msg("group.event", json!("Tinozimo đã tham gia nhóm")));
        assert_eq!(ev.kind, Kind::System);
        assert_eq!(ev.text, "Tinozimo đã tham gia nhóm");
        assert_eq!(parse_content(&msg("webchat", json!(""))).kind, Kind::Empty);
    }

    #[test]
    fn photo_album_and_file() {
        let p = parse_content(&msg(
            "chat.photo",
            json!({"href":"h","thumb":"t","params":"{\"group_layout_id\":\"g1\",\"id_in_group\":2,\"total_item_in_group\":3,\"width\":\"10\"}"}),
        ));
        assert_eq!(p.kind, Kind::Photo);
        assert_eq!((p.album_id.as_str(), p.album_index, p.album_total, p.width), ("g1", 2, 3, 10));

        let f = parse_content(&msg("share.file", json!({"title":"a.PDF","href":"u","params":"{\"fileSize\":\"2048\"}"})));
        assert_eq!((f.kind, f.file_ext.as_str(), f.file_size), (Kind::File, "PDF", 2048));
    }

    #[test]
    fn msg_type_fallback_and_call() {
        let mut m = msg("", json!({"id": 5, "catId": 7, "type": 1}));
        m.msg_type = 10;
        let s = parse_content(&m);
        assert_eq!((s.kind, s.sticker_id.as_str(), s.sticker_cat_id.as_str()), (Kind::Sticker, "5", "7"));

        let c = parse_content(&msg(
            "chat.recommended",
            json!({"action":"recommened.calltime","params":"{\"calltype\":1,\"duration\":65}","outgoing":true}),
        ));
        assert_eq!(c.kind, Kind::Call);
        assert!(c.call_video && c.call_outgoing && !c.call_missed);
        assert_eq!(c.call_duration, 65);
    }

    #[test]
    fn oa_list_action_realtime_and_synced() {
        let items = json!([
            {"title":"Tiêu đề","description":"d","thumb":"t","href":"https://a","type":"l.a.header.only"},
            {"title":"Nâng cấp","href":"https://b","type":"l.a.child.full"},
        ]);
        let live = parse_content(&msg("chat.list.action", items.clone()));
        let mut m = msg("chat.list.action", json!("Tiêu đề"));
        m.attach_data = json!({ "attachs": items });
        for p in [live, parse_content(&m)] {
            assert_eq!((p.kind, p.list_items.len(), p.summary().as_str()), (Kind::ListAction, 2, "Tiêu đề"));
            assert_eq!(p.list_items[1].url, "https://b");
        }
    }

    #[test]
    fn oa_webcontent_post_and_text() {
        let bundle = json!({"post":{"title":"Bài","description":"d","thumbnail":"t","url":"https://p"},
                            "items":[{"title":"Con","thumbnail":"t2","url":"https://c"}]});
        let params = json!({"item":{"bundle_data": bundle.to_string()},"customMsg":{"msg":{"vi":"Bài"}}});
        let obj = json!({"action":"","title":"","description":"","params": params.to_string()});
        let live = parse_content(&msg("chat.webcontent", obj.clone()));
        let mut m = msg("chat.webcontent", json!("Bài"));
        m.attach_data = json!({ "attachs": [obj] });
        for p in [live, parse_content(&m)] {
            assert_eq!((p.kind, p.list_items.len(), p.summary().as_str()), (Kind::ListAction, 2, "Bài"));
            assert_eq!((p.list_items[0].thumb.as_str(), p.list_items[1].url.as_str()), ("t", "https://c"));
        }

        // Không phải bài viết → chữ thay thế trong customMsg.
        let params = json!({"item":{},"customMsg":{"msg":{"en":"Hi","vi":"Chào bạn"}}});
        let t = parse_content(&msg("chat.webcontent", json!({"title":"","params": params.to_string()})));
        assert_eq!((t.kind, t.text.as_str()), (Kind::Text, "Chào bạn"));

        // Thẻ ngân hàng và tin có title sẵn giữ nguyên cách xử lý cũ.
        let b = json!({"action":"zinstant.bankcard","params": params.to_string()});
        assert_eq!(parse_content(&msg("chat.webcontent", b)).kind, Kind::BankCard);
        let s = json!({"title":"Có title","params": params.to_string()});
        assert_eq!(parse_content(&msg("chat.webcontent", s)).kind, Kind::System);
    }

    #[test]
    fn reminder_ecard_nested() {
        let inner = json!({"reminderId":"r9","startTime":1700000000000i64,"repeat":2,"emoji":"⏰","params":"{\"title\":\"Họp\"}"});
        let act = json!({"act":"create_reminder11","data": inner.to_string()});
        let params = json!({"actions":[{"data": act.to_string()}]});
        let r = parse_content(&msg("chat.ecard", json!({"href":"x","params": params.to_string()})));
        assert_eq!(r.kind, Kind::Reminder);
        assert_eq!((r.reminder_id.as_str(), r.reminder_title.as_str(), r.reminder_repeat), ("r9", "Họp", 2));
        assert_eq!(r.reminder_start, 1700000000000);
    }
}

/// "[^10398,23037^]" → (catId, stickerId).
pub fn sticker_code(s: &str) -> Option<(String, String)> {
    let inner = s.trim().strip_prefix("[^")?.strip_suffix("^]")?;
    let (cat, id) = inner.split_once(',')?;
    let (cat, id) = (cat.trim(), id.trim());
    let num = |x: &str| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit());
    (num(cat) && num(id)).then(|| (cat.to_string(), id.to_string()))
}

/// Mã biểu cảm Zalo → emoji. Dùng cho cảm xúc (rIcon) và cho mã gõ trong tin chữ: nút "Like" của Zalo
/// gửi tin chữ "/-strong" (hiện thành 👍), các mặt cười gõ tắt ":>", ":-((", …
pub fn zalo_emoticon(code: &str) -> Option<&'static str> {
    Some(match code {
        "/-strong" => "👍",
        "/-heart" => "❤️",
        ":>" => "🤣",
        ":o" => "😮",
        ":-((" => "😢",
        ":-h" => "😡",
        "/-weak" => "👎",
        "/-ok" => "👌",
        "/-thanks" | "_()_" => "🙏",
        ";xx" => "😍",
        "b-)" => "😎",
        ":))" => "😆",
        "/-rose" => "🌹",
        "/-beer" => "🍺",
        "/-break" => "💔",
        ":-*" => "😘",
        ":')" => "😂",
        "/-shit" => "💩",
        "/-v" => "✌️",
        "/-punch" => "👊",
        "/-no" => "🙅",
        ":((" => "😭",
        // Mặt cười gõ tắt mà Zalo cũng tự đổi thành biểu tượng.
        ":)" => "🙂",
        ":(" => "🙁",
        ":D" | ":d" => "😀",
        ":P" | ":p" => "😛",
        ";p" | ";P" => "😜",
        ";)" | ";-)" => "😉",
        ":*" => "😘",
        ":z" => "😴",
        ":-s" => "😕",
        "/-flag" => "🚩",
        _ => return None,
    })
}

/// Thay các mã biểu cảm Zalo ĐỨNG RIÊNG (ngăn bởi khoảng trắng / đầu-cuối chuỗi) bằng emoji. Không
/// đụng mã nằm giữa chữ/URL (vd "http://a:o" giữ nguyên).
pub fn replace_emoticons(text: &str) -> String {
    if !text.contains(['/', ':', ';', '_', 'b']) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut token = String::new();
    let flush = |token: &mut String, out: &mut String| {
        match zalo_emoticon(token) {
            Some(e) => out.push_str(e),
            None => out.push_str(token),
        }
        token.clear();
    };
    for c in text.chars() {
        if c.is_whitespace() {
            flush(&mut token, &mut out);
            out.push(c);
        } else {
            token.push(c);
        }
    }
    flush(&mut token, &mut out);
    out
}

/// Tin chỉ gồm mã biểu cảm / emoji (≤ 6 cái, ngăn bởi khoảng trắng) → danh sách emoji để vẽ cỡ lớn
/// (kiểu Zalo/Discord). None = tin có chữ thường.
pub fn emoticon_only(text: &str) -> Option<Vec<String>> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 6 {
        return None;
    }
    tokens.iter().map(|t| zalo_emoticon(t).map(str::to_string)).collect()
}

#[cfg(test)]
mod emoticon_tests {
    use super::*;

    #[test]
    fn replaces_standalone_codes_only() {
        assert_eq!(replace_emoticons("/-strong"), "👍");
        assert_eq!(replace_emoticons("ok /-heart nhé"), "ok ❤️ nhé");
        assert_eq!(replace_emoticons("http://a.vn/x:o"), "http://a.vn/x:o");
        assert_eq!(replace_emoticons("bé:>"), "bé:>");
        assert_eq!(emoticon_only(" /-strong  /-heart\n"), Some(vec!["👍".to_string(), "❤️".to_string()]));
        assert_eq!(emoticon_only("/-strong nha"), None);
        assert_eq!(sticker_code("[^12002,46953^]"), Some(("12002".into(), "46953".into())));
        assert_eq!(sticker_code("[^a,1^]"), None);
    }
}
