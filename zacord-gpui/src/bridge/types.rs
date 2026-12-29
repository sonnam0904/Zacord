// SPDX-License-Identifier: GPL-3.0-or-later
//
// zca-bridge — mô hình dữ liệu của Zacord cho dữ liệu Zalo.
//
// Đây là các struct "thuần Zalo" mà ZcaClient trả về sau khi parse JSON từ zca-server; UI
// (ConversationList / MessageView) dựng trực tiếp từ chúng.

use serde_json::Value;

/// threadType: 0 = hội thoại 1-1 (user), 1 = nhóm (group). Khớp cột thread_type của SQLite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ThreadType {
    #[default]
    User = 0,
    Group = 1,
}

impl ThreadType {
    /// Chuỗi `type` mà mọi endpoint của zca-server nhận ("user" | "group").
    pub fn as_str(self) -> &'static str {
        match self {
            ThreadType::Group => "group",
            ThreadType::User => "user",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s == "group" { ThreadType::Group } else { ThreadType::User }
    }

    pub fn is_group(self) -> bool {
        self == ThreadType::Group
    }
}

// ---- helpers đọc JSON lỏng (server đôi chỗ trả số dạng string và ngược lại) -----------------

/// Chuỗi tại `key` ("" nếu không phải string).
pub fn jstr(o: &Value, key: &str) -> String {
    o.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Số nguyên từ một Value: number hoặc string số; còn lại → 0.
pub fn to_i64(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Số nguyên tại `key` (number hoặc string số).
pub fn jnum(o: &Value, key: &str) -> i64 {
    o.get(key).map(to_i64).unwrap_or(0)
}

pub fn jbool(o: &Value, key: &str) -> bool {
    o.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// id/cateId/type có thể là number hoặc string → luôn trả chuỗi.
pub fn num_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n
            .as_i64()
            .map(|i| i.to_string())
            .unwrap_or_else(|| (n.as_f64().unwrap_or(0.0) as i64).to_string()),
        _ => String::new(),
    }
}

pub fn jnum_str(o: &Value, key: &str) -> String {
    o.get(key).map(num_str).unwrap_or_default()
}

/// Mảng tại `key` (rỗng nếu không phải array).
pub fn jarr<'a>(o: &'a Value, key: &str) -> &'a [Value] {
    o.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// Một Value có thể là object, hoặc CHUỖI JSON lồng → trả object (Null nếu không parse được).
pub fn as_obj(v: &Value) -> Value {
    match v {
        Value::Object(_) => v.clone(),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(o @ Value::Object(_)) => o,
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

/// Một nhóm cảm xúc trên tin: mã Zalo (`/-heart`, `:>`…) + số người + có phải của mình không.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reaction {
    pub icon: String,
    pub count: i64,
    pub mine: bool,
    pub users: Vec<String>, // uid người bày tỏ (mình đứng đầu)
    pub names: Vec<String>, // tên tương ứng ("Bạn" = mình, "" = server chưa biết tên)
}

impl Reaction {
    pub fn from_json(o: &Value) -> Self {
        let strs = |k: &str| -> Vec<String> {
            jarr(o, k).iter().map(|v| v.as_str().unwrap_or_default().to_string()).collect()
        };
        Reaction {
            icon: jstr(o, "icon"),
            count: jnum(o, "count").max(1),
            mine: jbool(o, "mine"),
            users: strs("users"),
            names: strs("names"),
        }
    }

    /// Danh sách cảm xúc trong khoá `reactions` (bỏ mục rỗng).
    pub fn list(o: &Value) -> Vec<Reaction> {
        jarr(o, "reactions").iter().map(Reaction::from_json).filter(|r| !r.icon.is_empty()).collect()
    }
}

/// Một tin nhắn — khớp phần tử trong mảng `messages[]` của GET /messages,
/// và payload `data` của SSE event `message`.
#[derive(Clone, Debug, Default)]
pub struct Message {
    pub conv_id: String,     // thread (userId hoặc groupId)
    pub thread_type: ThreadType,
    pub msg_id: String,      // global message id
    pub cli_msg_id: String,  // client message id (khoá dedupe cùng convId)
    pub from_id: String,     // uid người gửi
    pub msg_type: i64,       // phân loại nội dung (text/ảnh/file/sticker...)
    pub r#type: String,      // nhãn msgType dạng chuỗi
    pub content: Value,      // string HOẶC object (ảnh/file/sticker) — phân loại theo msgType
    pub attach_data: Value,  // payload phụ (OA list.action: attachs[]; cuộc gọi…) — đã parse hoặc null
    pub quote: Value,        // trích dẫn (reply): {ownerId, cliMsgId, cliMsgType, ts, msg,…}; Null = không
    pub ttl: i64,
    pub ts: i64,             // epoch ms — dùng để sắp xếp & phân trang (beforeTs)
    pub sender_name: String, // tên người gửi (server resolve từ profiles; "" nếu chưa biết)
    pub sender_avatar: String, // URL avatar người gửi ("" nếu chưa biết)
    pub reactions: Vec<Reaction>, // cảm xúc đã gộp (server lưu từ sự kiện Zalo)
    /// Id chuẩn (id dài) của người gửi để tô màu tên — `from_id` có thể là uid ngắn hoặc id dài tuỳ
    /// nguồn tin; server quy về một dạng để cùng người luôn cùng màu (khung chat ↔ sidebar).
    pub color_id: String,
    /// Tin của tài khoản Lotus Chat (nội dung theo định dạng phẳng của locord-server — xem
    /// `bridge::lotus_content`). Client gắn cờ lúc parse; mặc định false = Zalo. Telegram (telecord-server)
    /// phát cùng định dạng nên cũng mang cờ này — phân biệt kênh bằng `account`.
    pub lotus: bool,
    /// Kênh chat của tin (client gắn lúc parse).
    pub account: super::AccountKind,
    /// Tin chuyển tiếp: tên người gửi gốc (Lotus `forwardFrom`; "" = không phải tin chuyển tiếp).
    pub forward_from: String,
    /// Tag người do server chỉ rõ (Lotus `mentions[]`: {uid, text}) — (đoạn tên trong tin, uid), theo
    /// thứ tự xuất hiện. Rỗng → GUI tự dò "@Tên" theo danh sách thành viên (Zalo).
    pub mentions: Vec<(String, String)>,
    /// Link gắn vào chữ (Lotus `links[]`: {text, url, nth}) — (chữ, url, lần xuất hiện thứ mấy trong tin, từ 0).
    pub links: Vec<(String, String, usize)>,
    /// Tin ghim: tôi ghim riêng cho mình (server báo `pinOnlyMe`, hoặc ghim riêng lưu trên máy — `ui::local_pins`).
    pub pin_only_me: bool,
    /// Tin đã được người gửi sửa (Lotus / Telegram).
    pub edited: bool,
}

impl Message {
    pub fn from_json(o: &Value) -> Self {
        // attachData: server gửi dạng CHUỖI JSON thô (cột attach_data) → parse về object/array.
        let attach_data = match o.get("attachData") {
            Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
                _ => Value::Null,
            },
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let quote = match o.get("quote") {
            Some(q @ Value::Object(m)) if !m.is_empty() => q.clone(),
            _ => Value::Null,
        };
        if o.get("localFile").is_some() {
            super::local_media::register(o, o.get("content").unwrap_or(&Value::Null));
        }
        Message {
            conv_id: jstr(o, "convId"),
            thread_type: if jnum(o, "threadType") == 1 { ThreadType::Group } else { ThreadType::User },
            msg_id: jstr(o, "msgId"),
            cli_msg_id: jstr(o, "cliMsgId"),
            from_id: jstr(o, "fromId"),
            msg_type: jnum(o, "msgType"),
            r#type: jstr(o, "type"),
            content: o.get("content").cloned().unwrap_or(Value::Null),
            attach_data,
            quote,
            ttl: jnum(o, "ttl"),
            ts: jnum(o, "ts"),
            sender_name: jstr(o, "name"), // server enrich từ profiles
            sender_avatar: jstr(o, "avatar"),
            reactions: Reaction::list(o),
            color_id: match jstr(o, "colorId") {
                c if c.is_empty() => jstr(o, "fromId"),
                c => c,
            },
            lotus: false,
            account: super::AccountKind::Zalo,
            forward_from: jstr(o, "forwardFrom"),
            mentions: jarr(o, "mentions")
                .iter()
                .map(|m| (jstr(m, "text"), jstr(m, "uid")))
                .filter(|(t, u)| !t.is_empty() && !u.is_empty())
                .collect(),
            links: jarr(o, "links")
                .iter()
                .map(|l| (jstr(l, "text"), jstr(l, "url"), jnum(l, "nth").max(0) as usize))
                .filter(|(t, u, _)| !t.is_empty() && !u.is_empty())
                .collect(),
            pin_only_me: jbool(o, "pinOnlyMe"),
            edited: jbool(o, "edited"),
        }
    }

    pub fn has_quote(&self) -> bool {
        self.quote.is_object()
    }
}

/// Một hội thoại trong danh sách dialogs — khớp phần tử `conversations[]` của GET /conversations.
/// Gồm tin mới nhất (các trường như Message) + tổng số tin + tên/avatar đã resolve.
#[derive(Clone, Debug, Default)]
pub struct Conversation {
    pub latest: Message,
    pub message_count: i64,
    pub name: String,   // tên user/nhóm (server resolve; "" nếu chưa có → UI fallback id)
    pub avatar: String, // URL avatar user/nhóm ("" nếu chưa có → UI fallback chữ cái)
    pub unread: i64,        // số tin chưa đọc
    pub last_read_ts: i64,  // mốc đã đọc (để dựng vạch "MỚI")
    pub is_oa: bool,        // true nếu là Official Account (OA/doanh nghiệp) → UI hiện nhãn
    pub is_stranger: bool,  // true nếu DM với người CHƯA kết bạn → UI hiện nhãn "Người lạ"
    pub is_ignored: bool,   // Lotus: hội thoại ở tab "Mặc kệ" (Không làm phiền) → nhãn xám "Mặc kệ"
    pub is_convo: bool,     // Lotus: hội thoại dạng Convo (tab Convo; ở "tất cả" mang nhãn thư mục Convo)
    /// Telegram: mốc hết tắt thông báo theo máy chủ (ms; 0 = đang bật, -1 = tắt tới khi bật lại / nằm trong Lưu
    /// trữ) → tin chưa đọc tính vào nhóm "tắt âm" (badge xám), không thông báo.
    pub muted_until: i64,
    /// Telegram: kênh phát tin / bot / người ngoài danh bạ / nằm trong Lưu trữ — thư mục đồng bộ từ Telegram
    /// lọc theo các loại này.
    pub is_channel: bool,
    pub is_bot: bool,
    pub is_non_contact: bool,
    pub is_archived: bool,
    /// Nhóm: tên người gửi tin cuối (`senderName`; "" = chưa biết) / tin cuối là của mình (`senderIsMe`).
    pub sender_name: String,
    pub sender_is_me: bool,
}

impl Conversation {
    pub fn from_json(o: &Value) -> Self {
        // GET /conversations trả các trường tin-mới-nhất ngang hàng + messageCount + name/avatar.
        Conversation {
            latest: Message::from_json(o),
            message_count: jnum(o, "messageCount"),
            name: jstr(o, "name"),
            avatar: jstr(o, "avatar"),
            unread: jnum(o, "unread"),
            last_read_ts: jnum(o, "lastReadTs"),
            is_oa: jbool(o, "isOa"),
            is_stranger: jbool(o, "isStranger"),
            is_ignored: jbool(o, "isIgnored"),
            is_convo: jbool(o, "isConvo"),
            muted_until: jnum(o, "mutedUntil"),
            is_channel: jbool(o, "isChannel"),
            is_bot: jbool(o, "isBot"),
            is_non_contact: jbool(o, "isNonContact"),
            is_archived: jbool(o, "isArchived"),
            sender_name: jstr(o, "senderName"),
            sender_is_me: jbool(o, "senderIsMe"),
        }
    }
}

/// Một sticker (sau khi suggest → lấy detail). `url` để hiển thị, bộ (id,cateId,type) để gửi.
#[derive(Clone, Debug, Default)]
pub struct StickerInfo {
    pub id: String,
    pub cate_id: String,
    pub r#type: String,
    pub url: String,
    /// Sticker động: sprite PNG ngang (các khung vuông nối nhau) + thời gian mỗi khung (ms).
    /// `frame_ms == 0` = sticker tĩnh.
    pub sprite_url: String,
    pub frame_ms: u32,
    /// Sticker động của Lotus / Telegram: tệp gốc (.tgs Lottie hoặc .webm). "" = không động.
    pub anim_url: String,
}

impl StickerInfo {
    pub fn from_json(o: &Value) -> Self {
        let mut id = jnum_str(o, "id");
        if id.is_empty() {
            id = jnum_str(o, "stickerId");
        }
        let mut url = jstr(o, "stickerUrl");
        if url.is_empty() {
            url = jstr(o, "stickerSpriteUrl");
        }
        if url.is_empty() {
            url = jstr(o, "url");
        }
        let sprite_url = jstr(o, "stickerSpriteUrl");
        let frames = o.get("totalFrames").and_then(Value::as_i64).unwrap_or(0);
        let duration = o.get("duration").and_then(Value::as_i64).unwrap_or(0);
        let frame_ms = if frames > 1 && !sprite_url.is_empty() {
            (if duration > 0 { duration } else { 100 }).clamp(20, 2000) as u32
        } else {
            0
        };
        StickerInfo { id, cate_id: jnum_str(o, "cateId"), r#type: jnum_str(o, "type"), url, sprite_url, frame_ms, anim_url: jstr(o, "animUrl") }
    }
}

/// Một người trong danh bạ bạn bè — khớp phần tử `contacts[]` của GET /contacts.
#[derive(Clone, Debug, Default)]
pub struct Contact {
    pub user_id: String,
    pub display_name: String,
    pub avatar: String,
    pub phone: String,
}

impl Contact {
    pub fn from_json(o: &Value) -> Self {
        Contact {
            user_id: jstr(o, "userId"),
            display_name: jstr(o, "displayName"),
            avatar: jstr(o, "avatar"),
            phone: jstr(o, "phone"),
        }
    }
}

/// Thông tin user — rút gọn từ POST /user-info (cấu trúc đầy đủ phụ thuộc Zalo).
#[derive(Clone, Debug, Default)]
pub struct UserInfo {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: String,
    pub phone: String,
    pub raw: Value, // giữ nguyên JSON gốc cho các trường chưa map
}

impl UserInfo {
    pub fn from_json(o: &Value) -> Self {
        // Response /user-info: { data: { changed_profiles: { "<uid>_0": {profile} } } }. Bóc profile
        // đầu tiên. Cũng chấp nhận object profile phẳng (khi được gọi trực tiếp).
        let mut prof = o.clone();
        if let Some(changed) = o
            .get("data")
            .and_then(|d| d.get("changed_profiles"))
            .and_then(Value::as_object)
        {
            if let Some((_, first)) = changed.iter().next() {
                prof = first.clone();
            }
        }
        let mut display_name = jstr(&prof, "displayName");
        if display_name.is_empty() {
            display_name = jstr(&prof, "zaloName");
        }
        UserInfo {
            user_id: jstr(&prof, "userId"),
            display_name,
            avatar_url: jstr(&prof, "avatar"),
            phone: jstr(&prof, "phoneNumber"),
            raw: prof,
        }
    }
}

/// Thông tin nhóm — rút gọn từ GET /groups/:groupId.
#[derive(Clone, Debug, Default)]
pub struct GroupInfo {
    pub group_id: String,
    pub name: String,
    pub avatar_url: String,
    pub member_ids: Vec<String>,
    pub raw: Value,
}

impl GroupInfo {
    pub fn from_json(o: &Value) -> Self {
        GroupInfo {
            group_id: jstr(o, "groupId"),
            name: jstr(o, "name"),
            avatar_url: jstr(o, "avt"),
            member_ids: jarr(o, "memberIds")
                .iter()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect(),
            raw: o.clone(),
        }
    }
}

/// Một bộ sticker trong kho của Zalo.
#[derive(Clone, Debug, Default)]
pub struct StickerPack {
    pub id: String,
    pub name: String,
    pub icon: String,
}

impl StickerPack {
    pub fn from_json(o: &Value) -> Self {
        let mut icon = jstr(o, "iconUrl");
        if icon.is_empty() {
            icon = jstr(o, "thumbImg");
        }
        StickerPack { id: jnum_str(o, "id"), name: jstr(o, "name"), icon }
    }
}

/// Một người đã đọc tin (`at` = lúc đọc, ms; 0 = không rõ).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reader {
    pub id: String,
    pub name: String,
    pub avatar: String,
    pub at: i64,
}

/// Tin của tôi trong một hội thoại đã được người khác đọc tới đâu. Lotus / Telegram: theo id tin; Zalo: theo thời điểm.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReadState {
    /// Hội thoại có khái niệm "đã đọc" (kênh phát tin, tin nhắn đã lưu… thì không).
    pub supported: bool,
    pub max_id: i64,
    pub max_ts: i64,
}

impl ReadState {
    pub fn covers(&self, m: &Message) -> bool {
        self.supported && ((self.max_ts > 0 && m.ts <= self.max_ts) || m.msg_id.parse::<i64>().is_ok_and(|id| self.max_id > 0 && id <= self.max_id))
    }
}

/// Một GIF từ kho tìm kiếm của Zalo: `url` = ảnh động gửi đi, `preview` = ảnh tĩnh xem trước.
#[derive(Clone, Debug, Default)]
pub struct GifInfo {
    pub id: String,
    pub url: String,
    pub preview: String,
    pub width: i64,
    pub height: i64,
}

impl GifInfo {
    pub fn from_json(o: &Value) -> Self {
        let pick = |keys: &[&str]| keys.iter().filter_map(|k| o.get(*k)).find(|v| !jstr(v, "url").is_empty()).cloned();
        let main = pick(&["normal", "original", "hd"]).unwrap_or(Value::Null);
        let preview = pick(&["preview"]).map(|p| jstr(&p, "url")).unwrap_or_default();
        GifInfo {
            id: jnum_str(o, "id"),
            url: jstr(&main, "url"),
            preview,
            width: main.get("width").and_then(Value::as_i64).unwrap_or(0),
            height: main.get("height").and_then(Value::as_i64).unwrap_or(0),
        }
    }
}

/// NGUỒN của lời mời kết bạn — nơi mình thấy người đó (Zalo PC `FRIEND_REQUEST_SRC_*`). Người nhận có
/// thể chỉ nhận lời mời từ một số nguồn (vd chỉ từ nhóm chung / qua SĐT); gửi đúng nguồn như Zalo PC.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FriendSource {
    /// Từ cuộc trò chuyện 1-1 / danh sách hội thoại (30).
    #[default]
    Chat,
    /// Từ nhóm chung (31) — id nhóm.
    Group(String),
    /// Từ danh thiếp gửi trong hội thoại (32) — id hội thoại chứa danh thiếp.
    ECard(String),
    /// Dialog "Thêm bạn" tìm qua SĐT (40).
    FindFriendForm,
    /// Ô tìm kiếm chung, gõ SĐT (85).
    GlobalPhone,
    /// Link zalo.me/<SĐT> (91).
    ZaloMePhone,
    /// Link zalo.me/<username> (92).
    ZaloMeUsername,
}

impl FriendSource {
    pub fn code(&self) -> i64 {
        match self {
            FriendSource::Chat => 30,
            FriendSource::Group(_) => 31,
            FriendSource::ECard(_) => 32,
            FriendSource::FindFriendForm => 40,
            FriendSource::GlobalPhone => 85,
            FriendSource::ZaloMePhone => 91,
            FriendSource::ZaloMeUsername => 92,
        }
    }

    /// `srcParams` kèm nguồn (Zalo PC: nhóm → {groupId}, trò chuyện / danh thiếp → {uidTo}).
    pub fn params(&self, user_id: &str) -> Value {
        match self {
            FriendSource::Chat => serde_json::json!({ "uidTo": user_id }),
            FriendSource::Group(gid) => serde_json::json!({ "groupId": gid.trim_start_matches('g') }),
            FriendSource::ECard(conv) => serde_json::json!({ "uidTo": conv }),
            _ => Value::Null,
        }
    }

    /// Nguồn theo kết quả tra cứu `find-user-by-link` (`source`), và chuỗi đó đến từ đâu.
    pub fn from_lookup(source: &str, from_add_friend: bool) -> Self {
        match source {
            "zalo_me_phone" => FriendSource::ZaloMePhone,
            "username" => FriendSource::ZaloMeUsername,
            _ if from_add_friend => FriendSource::FindFriendForm,
            _ => FriendSource::GlobalPhone,
        }
    }
}

#[cfg(test)]
mod friend_source_tests {
    use super::FriendSource;
    use serde_json::json;

    #[test]
    fn codes_and_params_match_zalo_pc() {
        assert_eq!(FriendSource::Chat.code(), 30);
        assert_eq!(FriendSource::Chat.params("123"), json!({ "uidTo": "123" }));
        assert_eq!(FriendSource::Group("g456".into()).code(), 31);
        assert_eq!(FriendSource::Group("g456".into()).params("123"), json!({ "groupId": "456" }));
        assert_eq!(FriendSource::ECard("789".into()).code(), 32);
        assert_eq!(FriendSource::FindFriendForm.code(), 40);
        assert_eq!(FriendSource::GlobalPhone.code(), 85);
        assert!(FriendSource::GlobalPhone.params("123").is_null());
        assert_eq!(FriendSource::from_lookup("zalo_me_phone", false), FriendSource::ZaloMePhone);
        assert_eq!(FriendSource::from_lookup("username", true), FriendSource::ZaloMeUsername);
        assert_eq!(FriendSource::from_lookup("phone", true), FriendSource::FindFriendForm);
        assert_eq!(FriendSource::from_lookup("phone", false), FriendSource::GlobalPhone);
    }
}
