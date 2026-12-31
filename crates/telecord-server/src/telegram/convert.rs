// SPDX-License-Identifier: GPL-3.0-or-later
//
// Đổi dữ liệu Telegram (JSON giải mã theo schema) sang định dạng phẳng mà GUI Zacord hiểu — cùng định dạng
// locord-server phát cho Lotus Chat (zacord-gpui/src/bridge/lotus_content.rs): `type` là một từ, `content` là
// chuỗi hoặc object {url, thumb, width, height, name, size…}.
//
// Telegram không có URL công khai cho ảnh / tệp: mọi thứ tải qua MTProto (upload.getFile). Nên URL trong
// `content` trỏ về chính telecord-server (`<base>/media/…`) và mỗi ảnh / tệp gặp trong tin được ghi vào sổ
// (`FileRef`) để lúc GUI xin URL đó server biết tải gì, ở DC nào.

use serde_json::{json, Value};

use crate::tl::i64v;

pub enum ConvRef {
    User(i64),
    Chat(i64),
    Channel(i64),
}

/// Mã hội thoại của GUI: user → "<id>", nhóm thường → "-<id>", channel / siêu nhóm → "-100<id>".
pub fn parse_conv(conv: &str) -> Option<ConvRef> {
    if let Some(rest) = conv.strip_prefix("-100") {
        return rest.parse().ok().filter(|&id: &i64| id > 0).map(ConvRef::Channel);
    }
    if let Some(rest) = conv.strip_prefix('-') {
        return rest.parse().ok().filter(|&id: &i64| id > 0).map(ConvRef::Chat);
    }
    conv.parse().ok().filter(|&id: &i64| id > 0).map(ConvRef::User)
}

/// peerUser / peerChat / peerChannel → convId của GUI.
pub fn conv_of_peer(p: &Value) -> Option<String> {
    Some(match p["_"].as_str()? {
        "peerUser" => i64v(&p["user_id"]).to_string(),
        "peerChat" => format!("-{}", i64v(&p["chat_id"])),
        "peerChannel" => format!("-100{}", i64v(&p["channel_id"])),
        _ => return None,
    })
}

/// InputPeer (trong thư mục hội thoại) → convId của GUI.
fn conv_of_input_peer(p: &Value, me: i64) -> Option<String> {
    Some(match p["_"].as_str()? {
        "inputPeerSelf" => me.to_string(),
        "inputPeerUser" => i64v(&p["user_id"]).to_string(),
        "inputPeerChat" => format!("-{}", i64v(&p["chat_id"])),
        "inputPeerChannel" => format!("-100{}", i64v(&p["channel_id"])),
        _ => return None,
    })
}

/// Icon thư mục của GUI gần nhất với emoji thư mục của Telegram.
fn folder_icon(emoticon: &str) -> &'static str {
    match emoticon.trim_end_matches('\u{fe0f}') {
        "💬" => "bubble",
        "👤" => "person",
        "👥" | "👪" => "members",
        "⭐" | "🌟" => "star",
        "❤" | "💖" => "heart",
        "💼" | "📁" => "briefcase",
        "🏠" | "🏡" => "home",
        "📚" | "📕" | "📖" => "book",
        "🎓" => "school",
        "🎮" => "gamepad",
        "🎵" | "🎶" => "music",
        "🔔" => "bell",
        "📢" | "📣" => "megaphone",
        "💰" | "💵" => "wallet",
        "🎁" => "gift",
        "🔖" => "bookmark",
        "🤖" | "⚙" => "gear",
        _ => "folder",
    }
}

/// Thêm / bỏ hội thoại `conv` trong một thư mục Telegram (sửa thẳng `dialogFilter…` máy chủ trả về, giữ nguyên mọi phần
/// khác). `exclude` = bỏ mà hội thoại vẫn lọt vào nhờ LOẠI của thư mục → phải loại trừ đích danh.
pub fn edit_folder(f: &mut Value, conv: &str, peer: Value, me: i64, member: bool, exclude: bool) -> Result<(), &'static str> {
    let drop_from = |f: &mut Value, key: &str| {
        if let Some(list) = f[key].as_array_mut() {
            list.retain(|p| conv_of_input_peer(p, me).as_deref() != Some(conv));
        }
    };
    let has = |f: &Value, key: &str| f[key].as_array().into_iter().flatten().any(|p| conv_of_input_peer(p, me).as_deref() == Some(conv));
    if member {
        drop_from(f, "exclude_peers");
        if !has(f, "include_peers") && !has(f, "pinned_peers") {
            f["include_peers"].as_array_mut().ok_or("thư mục này không cho thêm hội thoại")?.push(peer);
        }
        return Ok(());
    }
    drop_from(f, "include_peers");
    drop_from(f, "pinned_peers");
    if exclude && !has(f, "exclude_peers") {
        f["exclude_peers"].as_array_mut().ok_or("thư mục này không cho loại trừ hội thoại")?.push(peer);
    }
    let empty = |key: &str| f[key].as_array().is_none_or(|l| l.is_empty());
    let typed = ["contacts", "non_contacts", "groups", "broadcasts", "bots"].iter().any(|k| f[*k] == true);
    if empty("include_peers") && empty("pinned_peers") && !typed {
        return Err("đây là hội thoại cuối cùng — Telegram không cho để thư mục trống. Hãy xoá thư mục trong app Telegram");
    }
    Ok(())
}

/// `dialogFilter` / `dialogFilterChatlist` → thư mục của GUI. `dialogFilterDefault` ("Tất cả") → None.
/// Loại hội thoại: contacts / non_contacts / groups như GUI sẵn có; thêm channels (kênh phát tin) và bots.
pub fn folder_json(f: &Value, me: i64) -> Option<Value> {
    if !matches!(f["_"].as_str(), Some("dialogFilter" | "dialogFilterChatlist")) {
        return None;
    }
    let peers = |key: &str| -> Vec<String> { f[key].as_array().into_iter().flatten().filter_map(|p| conv_of_input_peer(p, me)).collect() };
    let mut include = peers("pinned_peers");
    for conv in peers("include_peers") {
        if !include.contains(&conv) {
            include.push(conv);
        }
    }
    let flags = |pairs: &[(&str, &'static str)]| -> Vec<&'static str> { pairs.iter().filter(|(flag, _)| f[*flag] == true).map(|(_, ty)| *ty).collect() };
    let types = flags(&[("contacts", "contacts"), ("non_contacts", "non_contacts"), ("groups", "groups"), ("broadcasts", "channels"), ("bots", "bots")]);
    let exclude_types = flags(&[("exclude_muted", "muted"), ("exclude_read", "read"), ("exclude_archived", "archived")]);
    let title = f["title"]["text"].as_str().or(f["title"].as_str()).unwrap_or("").trim();
    Some(json!({
        "id": format!("tg-{}", i64v(&f["id"])),
        "name": if title.is_empty() { "Thư mục" } else { title },
        "icon": folder_icon(f["emoticon"].as_str().unwrap_or("")),
        // Màu nhãn thư mục của Telegram (0..6) → cùng chỉ số trong bảng màu của GUI.
        "color": f["color"].as_i64().filter(|c| (0..7).contains(c)),
        "include": include, "exclude": peers("exclude_peers"), "types": types, "excludeTypes": exclude_types,
    }))
}

/// Ảnh / tệp đã gặp trong tin: đủ thông tin để tải qua upload.getFile.
#[derive(Clone, Debug, Default)]
pub struct FileRef {
    pub photo: bool,
    pub id: i64,
    pub access_hash: i64,
    /// Hex. Hết hạn (FILE_REFERENCE_EXPIRED) → đọc lại tin `msg_id` của `conv` để lấy bản mới.
    pub file_reference: String,
    pub dc: i32,
    pub size: u64,
    pub mime: String,
    pub conv: String,
    pub msg_id: i64,
    /// Sticker: (id, access_hash) của bộ chứa nó — nơi lấy lại file_reference khi không có tin nguồn. (0, 0) = không có.
    pub set: (i64, i64),
}

impl FileRef {
    pub fn key(&self) -> String {
        format!("{}{}", if self.photo { 'p' } else { 'd' }, self.id)
    }
}

fn attr<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    doc["attributes"].as_array()?.iter().find(|x| x["_"] == name)
}

pub fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 5 => ext.to_string(),
        _ => String::new(),
    }
}

/// Mã hoá một đoạn đường dẫn URL (tên tệp).
pub fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Các cỡ tải được của một ảnh / ảnh thu nhỏ của tệp: (type, rộng, cao), nhỏ → lớn.
fn sizes_of(list: &Value) -> Vec<(String, i64, i64)> {
    let mut out: Vec<(String, i64, i64)> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| matches!(s["_"].as_str(), Some("photoSize" | "photoSizeProgressive")))
        .filter_map(|s| Some((s["type"].as_str()?.to_string(), s["w"].as_i64()?, s["h"].as_i64()?)))
        .filter(|(t, w, h)| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric()) && *w > 0 && *h > 0)
        .collect();
    out.sort_by_key(|s| s.1 * s.2);
    out
}

/// Cỡ vừa đủ để xem trong khung chat (cạnh dài ≥ 320) — không có thì cỡ lớn nhất.
fn preview_size(sizes: &[(String, i64, i64)]) -> Option<&(String, i64, i64)> {
    sizes.iter().find(|s| s.1.max(s.2) >= 320).or(sizes.last())
}

/// Ảnh → (url đầy đủ, url xem trước, rộng, cao) + ghi sổ.
fn photo_urls(p: &Value, base: &str, origin: (&str, i64), reg: &mut Vec<FileRef>) -> Option<(String, String, i64, i64)> {
    if p["_"] != "photo" {
        return None;
    }
    let sizes = sizes_of(&p["sizes"]);
    let (full, thumb) = (sizes.last()?, preview_size(&sizes)?);
    let id = i64v(&p["id"]);
    reg.push(FileRef {
        photo: true,
        id,
        access_hash: i64v(&p["access_hash"]),
        file_reference: p["file_reference"].as_str().unwrap_or("").to_string(),
        dc: p["dc_id"].as_i64().unwrap_or(0) as i32,
        size: 0,
        mime: "image/jpeg".into(),
        conv: origin.0.to_string(),
        msg_id: origin.1,
        set: (0, 0),
    });
    let url = |t: &str| format!("{base}/media/photo/{id}/{t}.jpg");
    Some((url(&full.0), url(&thumb.0), full.1, full.2))
}

/// Tên tệp: thuộc tính tên của Telegram, không có thì đặt theo loại.
pub fn doc_name(d: &Value) -> String {
    if let Some(n) = attr(d, "documentAttributeFilename").and_then(|a| a["file_name"].as_str()).filter(|n| !n.trim().is_empty()) {
        // Tên do người gửi đặt: bỏ ký tự phân cách đường dẫn.
        return n.chars().map(|c| if matches!(c, '/' | '\\') || c.is_control() { '_' } else { c }).collect();
    }
    let mime = d["mime_type"].as_str().unwrap_or("");
    let ext = match mime {
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "image/webp" => "webp",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "application/pdf" => "pdf",
        "application/x-tgsticker" => "tgs",
        _ => "bin",
    };
    let stem = if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else if mime.starts_with("image/") {
        "image"
    } else {
        "file"
    };
    format!("{stem}.{ext}")
}

/// Tệp → (url, url ảnh thu nhỏ hoặc "", tên) + ghi sổ.
fn doc_urls(d: &Value, base: &str, origin: (&str, i64), reg: &mut Vec<FileRef>) -> Option<(String, String, String)> {
    if d["_"] != "document" {
        return None;
    }
    let id = i64v(&d["id"]);
    let name = doc_name(d);
    reg.push(FileRef {
        photo: false,
        id,
        access_hash: i64v(&d["access_hash"]),
        file_reference: d["file_reference"].as_str().unwrap_or("").to_string(),
        dc: d["dc_id"].as_i64().unwrap_or(0) as i32,
        size: i64v(&d["size"]).max(0) as u64,
        mime: d["mime_type"].as_str().unwrap_or("").to_string(),
        conv: origin.0.to_string(),
        msg_id: origin.1,
        set: sticker_set_of(d),
    });
    let sizes = sizes_of(&d["thumbs"]);
    let thumb = preview_size(&sizes).map(|s| format!("{base}/media/doc/{id}/thumb/{}.jpg", s.0)).unwrap_or_default();
    Some((format!("{base}/media/doc/{id}/{}", pct_encode(&name)), thumb, name))
}

fn is_moving(mime: &str) -> bool {
    matches!(mime, "application/x-tgsticker" | "video/webm")
}

fn sticker_set_of(d: &Value) -> (i64, i64) {
    let set = attr(d, "documentAttributeSticker").map(|a| &a["stickerset"]).unwrap_or(&Value::Null);
    (i64v(&set["id"]), i64v(&set["access_hash"]))
}

/// Sticker → mục trong bảng chọn của GUI: {id, cateId: "<id bộ>:<access_hash>", type, stickerUrl, animUrl} + ghi sổ.
/// `stickerUrl` = ảnh tĩnh, `animUrl` = tệp .tgs / .webm của sticker động; không có cái nào → bỏ qua.
pub fn sticker_json(d: &Value, base: &str, reg: &mut Vec<FileRef>) -> Option<Value> {
    attr(d, "documentAttributeSticker")?;
    let mut own = Vec::new();
    let (url, thumb, _) = doc_urls(d, base, ("", 0), &mut own)?;
    let mime = d["mime_type"].as_str().unwrap_or("");
    let anim = if is_moving(mime) { url.clone() } else { String::new() };
    let shown = if !thumb.is_empty() { thumb } else if mime == "image/webp" { url } else { String::new() };
    if shown.is_empty() && anim.is_empty() {
        return None;
    }
    reg.append(&mut own);
    let (id, hash) = sticker_set_of(d);
    Some(json!({ "id": i64v(&d["id"]).to_string(), "cateId": format!("{id}:{hash}"), "type": mime, "stickerUrl": shown, "animUrl": anim }))
}

/// Ảnh động (Telegram lưu dạng MP4 không tiếng) → mục trong bảng chọn của GUI, cùng dạng kho GIF của Zalo:
/// {id, normal: {url, width, height}, preview: {url}} + ghi sổ để tải và gửi lại theo id.
pub fn gif_json(d: &Value, base: &str, reg: &mut Vec<FileRef>) -> Option<Value> {
    let (url, thumb, _) = doc_urls(d, base, ("", 0), reg)?;
    let size = attr(d, "documentAttributeVideo").or(attr(d, "documentAttributeImageSize"));
    let dim = |k: &str| size.map(|s| i64v(&s[k])).unwrap_or(0);
    Some(json!({
        "id": i64v(&d["id"]).to_string(),
        "normal": { "url": url, "width": dim("w"), "height": dim("h") },
        "preview": { "url": thumb },
    }))
}

/// Nội dung tin thường theo media → (type, content). `text` = chữ kèm theo (chú thích ảnh / tệp…).
/// `origin` = (convId, id tin) — ghi vào sổ để làm mới file_reference khi hết hạn.
pub fn media_content(media: &Value, text: &str, origin: (&str, i64), grouped_id: &Value, base: &str, reg: &mut Vec<FileRef>) -> (String, Value) {
    let plain = |label: &str| {
        let t = if text.is_empty() {
            label.to_string()
        } else if label.is_empty() {
            text.to_string()
        } else {
            format!("{label} {text}")
        };
        ("text".to_string(), json!(t))
    };
    match media["_"].as_str().unwrap_or("messageMediaEmpty") {
        "messageMediaEmpty" => plain(""),
        "messageMediaPhoto" => {
            let Some((url, thumb, w, h)) = photo_urls(&media["photo"], base, origin, reg) else {
                // Ảnh tự huỷ đã hết hạn / ảnh không còn.
                return plain("[Ảnh]");
            };
            let mut c = json!({ "url": url, "thumb": thumb, "width": w, "height": h, "caption": text });
            // Album (nhiều ảnh gửi cùng lúc): cùng grouped_id; thứ tự theo id tin.
            if let Some(g) = grouped_id.as_str().filter(|g| !g.is_empty() && *g != "0") {
                c["album"] = json!({ "id": g, "index": origin.1, "total": 0 });
            }
            ("photo".into(), c)
        }
        "messageMediaDocument" => {
            let d = &media["document"];
            let Some((url, thumb, name)) = doc_urls(d, base, origin, reg) else { return plain("[Tệp]") };
            let mime = d["mime_type"].as_str().unwrap_or("");
            let size = attr(d, "documentAttributeImageSize");
            let dims = |s: Option<&Value>| s.map(|s| (s["w"].clone(), s["h"].clone())).unwrap_or((json!(0), json!(0)));
            if let Some(st) = attr(d, "documentAttributeSticker").or(attr(d, "documentAttributeCustomEmoji")) {
                // Sticker tĩnh (WebP) hiện như ảnh; sticker động (Lottie .tgs / video .webm): GUI chạy tệp ở `anim`,
                // ảnh thu nhỏ hiện trong lúc chờ.
                let alt = st["alt"].as_str().unwrap_or("");
                let shown = if mime == "image/webp" { &url } else { &thumb };
                let anim = if is_moving(mime) { url.as_str() } else { "" };
                if shown.is_empty() && anim.is_empty() {
                    return plain(&format!("[Sticker {alt}]"));
                }
                let (w, h) = dims(size.or(attr(d, "documentAttributeVideo")));
                // Sticker gốc 512px — hiện cỡ vừa phải như các app chat.
                let fit = |v: &Value| json!((v.as_i64().unwrap_or(512).max(1) as f64 * 160.0 / 512.0).round().max(48.0) as i64);
                return ("photo".into(), json!({ "url": shown, "thumb": shown, "width": fit(&w), "height": fit(&h), "caption": "", "sticker": true, "anim": anim }));
            }
            if let Some(v) = attr(d, "documentAttributeVideo") {
                let duration = v["duration"].as_f64().unwrap_or(0.0).round() as i64;
                return (
                    "video".into(),
                    json!({ "url": url, "thumb": thumb, "width": v["w"], "height": v["h"], "duration": duration, "caption": text, "name": name }),
                );
            }
            if let Some(a) = attr(d, "documentAttributeAudio") {
                if a["voice"] == true {
                    return ("audio".into(), json!({ "url": url, "duration": a["duration"] }));
                }
            }
            if mime == "image/gif" {
                let (w, h) = dims(size);
                return ("gif".into(), json!({ "url": url, "thumb": if thumb.is_empty() { &url } else { &thumb }, "width": w, "height": h }));
            }
            // Ảnh gửi dạng tệp (có kích thước ảnh) → hiện như ảnh, vẫn giữ tên / dung lượng.
            if matches!(mime, "image/jpeg" | "image/png" | "image/webp" | "image/bmp") && size.is_some() && i64v(&d["size"]) <= 20 << 20 {
                let (w, h) = dims(size);
                return (
                    "photo".into(),
                    json!({ "url": url, "thumb": if thumb.is_empty() { &url } else { &thumb }, "width": w, "height": h, "caption": text,
                            "name": name, "size": i64v(&d["size"]), "ext": ext_of(&name) }),
                );
            }
            ("file".into(), json!({ "url": url, "name": name, "size": i64v(&d["size"]), "ext": ext_of(&name), "caption": text }))
        }
        "messageMediaWebPage" => {
            let wp = &media["webpage"];
            let url = wp["url"].as_str().unwrap_or("");
            if wp["_"] != "webPage" || url.is_empty() {
                return plain("");
            }
            let host = url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("").trim_start_matches("www.");
            let site = wp["site_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(host);
            let thumb = photo_urls(&wp["photo"], base, origin, reg).map(|p| p.1).unwrap_or_default();
            (
                "link".into(),
                json!({
                    "url": url, "title": wp["title"].as_str().unwrap_or(""), "description": wp["description"].as_str().unwrap_or(""),
                    "thumb": thumb, "site": site, "text": text,
                }),
            )
        }
        "messageMediaContact" => {
            let name = format!("{} {}", media["first_name"].as_str().unwrap_or(""), media["last_name"].as_str().unwrap_or(""));
            let uid = i64v(&media["user_id"]);
            (
                "contact".into(),
                json!({ "userId": if uid > 0 { uid.to_string() } else { String::new() }, "name": name.trim(), "phone": media["phone_number"], "avatar": "" }),
            )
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
        "messageMediaPoll" => plain(&format!("📊 Bình chọn: {}", media["poll"]["question"]["text"].as_str().unwrap_or(""))),
        "messageMediaDice" => plain(media["emoticon"].as_str().unwrap_or("🎲")),
        "messageMediaGame" => plain(&format!("🎮 {}", media["game"]["title"].as_str().unwrap_or("Trò chơi"))),
        "messageMediaInvoice" => plain(&format!("🧾 {}", media["title"].as_str().unwrap_or("Hoá đơn"))),
        "messageMediaStory" => plain("[Tin (story)]"),
        "messageMediaGiveaway" | "messageMediaGiveawayResults" => plain("🎁 [Quà tặng]"),
        "messageMediaToDo" => plain(&format!("☑ {}", media["todo"]["title"]["text"].as_str().unwrap_or("Danh sách việc"))),
        "messageMediaUnsupported" => plain("[Tin nhắn này cần xem trên ứng dụng Telegram]"),
        _ => plain("[Đính kèm]"),
    }
}

/// Tin hệ thống (vào / rời nhóm, đổi tên, cuộc gọi…) → ("service", chuỗi) hoặc ("call", {...}).
/// `who(id)` trả tên hiển thị ("Bạn" nếu là mình); `actor` = người gây ra sự kiện; `me` = id của mình.
pub fn service_content(
    a: &Value,
    actor_id: i64,
    actor: &str,
    broadcast: bool,
    out: bool,
    who: &dyn Fn(i64) -> String,
    base: &str,
    origin: (&str, i64),
    reg: &mut Vec<FileRef>,
) -> (String, Value) {
    let place = if broadcast { "kênh" } else { "nhóm" };
    let title = a["title"].as_str().unwrap_or("");
    let text = match a["_"].as_str().unwrap_or("") {
        "messageActionPhoneCall" => {
            let duration = a["duration"].as_i64().unwrap_or(0);
            return ("call".into(), json!({ "video": a["video"] == true, "duration": duration, "outgoing": out, "missed": duration <= 0 }));
        }
        "messageActionChatCreate" => format!("{actor} đã tạo nhóm “{title}”"),
        "messageActionChannelCreate" => format!("Đã tạo {place} “{title}”"),
        "messageActionChatEditTitle" => format!("{actor} đã đổi tên {place} thành “{title}”"),
        "messageActionChatEditPhoto" => {
            let photo = photo_urls(&a["photo"], base, origin, reg).map(|p| p.1).unwrap_or_default();
            return ("service".into(), json!({ "text": format!("{actor} đã thay đổi ảnh {place}"), "photo": photo }));
        }
        "messageActionChatDeletePhoto" => format!("{actor} đã xoá ảnh {place}"),
        "messageActionChatAddUser" => {
            let users: Vec<i64> = a["users"].as_array().map(|v| v.iter().map(i64v).collect()).unwrap_or_default();
            if users == [actor_id] {
                format!("{actor} đã tham gia {place}")
            } else {
                let names: Vec<String> = users.iter().map(|&u| who(u)).collect();
                format!("{actor} đã thêm {} vào {place}", names.join(", "))
            }
        }
        "messageActionChatDeleteUser" => {
            let uid = i64v(&a["user_id"]);
            if uid == actor_id { format!("{actor} đã rời {place}") } else { format!("{actor} đã xoá {} khỏi {place}", who(uid)) }
        }
        "messageActionChatJoinedByLink" => format!("{actor} tham gia {place} thông qua liên kết mời"),
        "messageActionChatJoinedByRequest" => format!("{actor} đã được duyệt vào {place}"),
        "messageActionContactSignUp" => format!("{actor} vừa tham gia Telegram"),
        "messageActionPinMessage" => format!("{actor} đã ghim một tin nhắn"),
        "messageActionHistoryClear" => "Lịch sử trò chuyện đã được xoá".into(),
        "messageActionChatMigrateTo" => "Nhóm đã được nâng cấp thành siêu nhóm".into(),
        "messageActionChannelMigrateFrom" => format!("Nhóm “{title}” đã được nâng cấp thành siêu nhóm"),
        "messageActionScreenshotTaken" => format!("{actor} đã chụp màn hình"),
        "messageActionGroupCall" => match a["duration"].as_i64() {
            Some(d) => format!("Cuộc gọi nhóm đã kết thúc ({} phút)", (d + 59) / 60),
            None => format!("{actor} đã bắt đầu cuộc gọi nhóm"),
        },
        "messageActionInviteToGroupCall" => format!("{actor} đã mời tham gia cuộc gọi nhóm"),
        "messageActionTopicCreate" => format!("{actor} đã tạo chủ đề “{title}”"),
        "messageActionTopicEdit" => format!("{actor} đã sửa chủ đề"),
        "messageActionSetMessagesTTL" => format!("{actor} đã đổi thời gian tự xoá tin nhắn"),
        "messageActionSetChatTheme" => format!("{actor} đã đổi giao diện cuộc trò chuyện"),
        "messageActionSetChatWallPaper" => format!("{actor} đã đổi hình nền cuộc trò chuyện"),
        "messageActionGameScore" => format!("{actor} đạt {} điểm", a["score"].as_i64().unwrap_or(0)),
        "messageActionBotAllowed" => "Bạn đã cho phép bot này nhắn tin cho bạn".into(),
        "messageActionCustomAction" => a["message"].as_str().unwrap_or("").to_string(),
        "messageActionGiftPremium" | "messageActionGiftStars" | "messageActionStarGift" | "messageActionStarGiftUnique" => {
            format!("{actor} đã gửi một món quà")
        }
        "messageActionBoostApply" => format!("{actor} đã tăng cường {place}"),
        other => {
            // Hành động chưa có câu riêng: không lộ tên kỹ thuật ra giao diện.
            if std::env::var_os("TELEGRAM_DEBUG").is_some() {
                eprintln!("telegram: chưa có câu cho {other}");
            }
            format!("{actor} đã cập nhật {place}")
        }
    };
    ("service".into(), json!(text))
}

/// Tóm tắt một tin (khối trích dẫn khi trả lời, kết quả tìm kiếm).
pub fn summary_of(ty: &str, c: &Value) -> String {
    let caption = c["caption"].as_str().filter(|t| !t.is_empty());
    match ty {
        "text" => c.as_str().unwrap_or("").to_string(),
        "service" => c.as_str().or(c["text"].as_str()).unwrap_or("").to_string(),
        "photo" if c["sticker"] == true => "Sticker".into(),
        "photo" => caption.map(|t| format!("🖼 {t}")).unwrap_or_else(|| "🖼 Hình ảnh".into()),
        "gif" => "🖼 GIF".into(),
        "video" => caption.map(|t| format!("🎬 {t}")).unwrap_or_else(|| "🎬 Video".into()),
        "audio" => "🎤 Tin nhắn thoại".into(),
        "file" => format!("📎 {}", c["name"].as_str().unwrap_or("Tệp")),
        "link" => c["text"].as_str().filter(|t| !t.is_empty()).or(c["url"].as_str()).unwrap_or("").to_string(),
        "contact" => format!("👤 {}", c["name"].as_str().unwrap_or("Danh thiếp")),
        "call" => "📞 Cuộc gọi".into(),
        _ => String::new(),
    }
}

/// Thực thể tag người → [{uid, pos, len, text}]; pos / len theo UTF-16 như máy chủ, `text` = đoạn tên trong
/// tin để GUI dò lại vị trí. `@username` (messageEntityMention) tra qua `by_username`.
pub fn mentions_json(text: &str, entities: &Value, by_username: &dyn Fn(&str) -> Option<i64>) -> Vec<Value> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entities.as_array().into_iter().flatten() {
        let (pos, len) = (e["offset"].as_i64().unwrap_or(-1), e["length"].as_i64().unwrap_or(0));
        if pos < 0 || len <= 0 || pos as usize + len as usize > units.len() {
            continue;
        }
        let part = String::from_utf16_lossy(&units[pos as usize..(pos + len) as usize]);
        let uid = match e["_"].as_str() {
            Some("messageEntityMentionName") => i64v(&e["user_id"]),
            Some("messageEntityMention") => by_username(part.trim().trim_start_matches('@')).unwrap_or(0),
            _ => continue,
        };
        if uid == 0 || !seen.insert(pos) {
            continue;
        }
        out.push(json!({ "uid": uid.to_string(), "pos": pos, "len": len, "text": part.trim() }));
    }
    out.sort_by_key(|m| m["pos"].as_i64());
    out
}

/// Link gắn vào chữ (messageEntityTextUrl) và link trần (messageEntityUrl) → [{text, url, nth}] theo thứ tự
/// trong tin. GUI tìm lại vị trí bằng "lần xuất hiện thứ `nth` (từ 0) của `text`".
pub fn links_json(text: &str, entities: &Value) -> Vec<Value> {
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
pub fn web_url(raw: &str) -> Option<String> {
    let low = raw.to_lowercase();
    if ["http://", "https://", "mailto:"].iter().any(|p| low.starts_with(p)) {
        return Some(raw.to_string());
    }
    let host = raw.split(['/', '?', '#']).next().unwrap_or("");
    let port_ok = host.split_once(':').is_none_or(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    (host.contains('.') && port_ok && !raw.contains(char::is_whitespace)).then(|| format!("https://{raw}"))
}

/// Cảm xúc Telegram (emoji) ↔ mã cảm xúc Zalo mà GUI dùng để vẽ + bật / tắt. Emoji ngoài bảng giữ nguyên.
const REACTIONS: [(&str, &str); 14] = [
    ("👍", "/-strong"),
    ("❤", "/-heart"),
    ("🤣", ":>"),
    ("😢", ":-(("),
    ("😡", ":-h"),
    ("👎", "/-weak"),
    ("👌", "/-ok"),
    ("🙏", "/-thanks"),
    ("😍", ";xx"),
    ("😎", "b-)"),
    ("💔", "/-break"),
    ("😘", ":-*"),
    ("💩", "/-shit"),
    ("😭", ":(("),
];

fn bare(emoji: &str) -> String {
    emoji.chars().filter(|&c| c != '\u{fe0f}').collect()
}

/// Emoji cảm xúc của Telegram → mã GUI.
pub fn reaction_code(emoticon: &str) -> String {
    let e = bare(emoticon);
    REACTIONS.iter().find(|r| r.0 == e).map(|r| r.1.to_string()).unwrap_or_else(|| emoticon.to_string())
}

/// Mã GUI gửi lên → emoji cảm xúc của Telegram. Mã không có cảm xúc tương đương → None.
pub fn reaction_emoji(code: &str) -> Option<String> {
    // Các mặt cười / ngạc nhiên của bảng chọn Zacord không có trong bộ cảm xúc Telegram → cái gần nhất.
    let near = match code {
        ":')" => Some("🤣"),
        ":))" => Some("😁"),
        ":o" => Some("😱"),
        _ => None,
    };
    if let Some(e) = near.or_else(|| REACTIONS.iter().find(|r| r.1 == code).map(|r| r.0)) {
        return Some(e.to_string());
    }
    // GUI gửi thẳng emoji.
    (!code.is_empty() && !code.is_ascii()).then(|| bare(code))
}

/// Kết quả messages.createChat (`messages.invitedUsers`) → (convId nhóm mới, id những người không thêm được).
pub fn created_group(res: &Value) -> Option<(String, Vec<String>)> {
    let conv = res["updates"]["chats"].as_array()?.iter().find_map(|c| match c["_"].as_str()? {
        "chat" => Some(format!("-{}", i64v(&c["id"]))),
        "channel" => Some(format!("-100{}", i64v(&c["id"]))),
        _ => None,
    })?;
    let missing = res["missing_invitees"].as_array().into_iter().flatten().map(|m| i64v(&m["user_id"]).to_string()).collect();
    Some((conv, missing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_group_id_and_missing_people() {
        use serde_json::json;
        let res = json!({ "_": "messages.invitedUsers",
            "updates": { "_": "updates", "chats": [{ "_": "chat", "id": "77", "title": "A" }], "updates": [] },
            "missing_invitees": [{ "_": "missingInvitee", "user_id": "9" }] });
        assert_eq!(super::created_group(&res), Some(("-77".into(), vec!["9".into()])));
        assert_eq!(super::created_group(&json!({ "updates": { "chats": [] } })), None);
    }

    const BASE: &str = "http://127.0.0.1:1";

    fn photo() -> Value {
        json!({"_": "photo", "id": "77", "access_hash": "-3", "file_reference": "0a0b", "dc_id": 5, "sizes": [
            {"_": "photoStrippedSize", "type": "i", "bytes": "00"},
            {"_": "photoSize", "type": "m", "w": 320, "h": 180, "size": 1000},
            {"_": "photoSizeProgressive", "type": "y", "w": 1280, "h": 720, "sizes": [1, 2]},
            {"_": "photoSize", "type": "x", "w": 800, "h": 450, "size": 5000},
        ]})
    }

    #[test]
    fn conv_ids() {
        assert!(matches!(parse_conv("42"), Some(ConvRef::User(42))));
        assert!(matches!(parse_conv("-42"), Some(ConvRef::Chat(42))));
        assert!(matches!(parse_conv("-1001234"), Some(ConvRef::Channel(1234))));
        assert!(parse_conv("abc").is_none() && parse_conv("-100").is_none() && parse_conv("0").is_none());
        assert_eq!(conv_of_peer(&json!({"_": "peerChannel", "channel_id": "9"})).as_deref(), Some("-1009"));
        assert_eq!(conv_of_peer(&json!({"_": "peerUser", "user_id": "5000000001"})).as_deref(), Some("5000000001"));
    }

    #[test]
    fn telegram_folders_become_gui_folders() {
        let f = json!({"_": "dialogFilter", "id": 5, "title": {"_": "textWithEntities", "text": "Hunter", "entities": []}, "emoticon": "💼",
            "groups": true, "broadcasts": true, "exclude_muted": true, "color": 3,
            "pinned_peers": [{"_": "inputPeerChannel", "channel_id": "9", "access_hash": "1"}],
            "include_peers": [{"_": "inputPeerUser", "user_id": "7", "access_hash": "1"}, {"_": "inputPeerSelf"}, {"_": "inputPeerChannel", "channel_id": "9", "access_hash": "1"}],
            "exclude_peers": [{"_": "inputPeerChat", "chat_id": "4"}]});
        assert_eq!(folder_json(&f, 1), Some(json!({
            "id": "tg-5", "name": "Hunter", "icon": "briefcase", "color": 3, "include": ["-1009", "7", "1"], "exclude": ["-4"],
            "types": ["groups", "channels"], "excludeTypes": ["muted"],
        })));
        let shared = json!({"_": "dialogFilterChatlist", "id": 8, "title": {"text": "RD"}, "pinned_peers": [], "include_peers": [{"_": "inputPeerChat", "chat_id": "2"}]});
        let v = folder_json(&shared, 1).unwrap();
        assert_eq!((v["id"].as_str(), v["icon"].as_str(), &v["include"], &v["color"]), (Some("tg-8"), Some("folder"), &json!(["-2"]), &json!(null)));
        assert_eq!(folder_json(&json!({"_": "dialogFilterDefault"}), 1), None);
    }

    #[test]
    fn folder_members_are_edited_in_place() {
        let user = |id: &str| json!({"_": "inputPeerUser", "user_id": id, "access_hash": "1"});
        let base = json!({"_": "dialogFilter", "id": 5, "title": {"_": "textWithEntities", "text": "HCNS", "entities": []}, "emoticon": "💼", "color": 3,
            "contacts": true, "exclude_muted": true, "pinned_peers": [user("9")], "include_peers": [user("7")], "exclude_peers": [user("8")]});
        // Thêm: bỏ khỏi danh sách loại trừ, không thêm trùng; phần còn lại giữ nguyên và ghi lại được theo schema.
        let mut f = base.clone();
        edit_folder(&mut f, "8", user("8"), 1, true, false).unwrap();
        edit_folder(&mut f, "8", user("8"), 1, true, false).unwrap();
        edit_folder(&mut f, "9", user("9"), 1, true, false).unwrap();
        assert_eq!((&f["include_peers"], &f["exclude_peers"]), (&json!([user("7"), user("8")]), &json!([])));
        assert_eq!((&f["color"], &f["exclude_muted"], &f["title"]), (&base["color"], &base["exclude_muted"], &base["title"]));
        assert!(crate::tl::encode(&json!({"_": "messages.updateDialogFilter", "id": 5, "filter": f})).is_ok());
        // Bỏ: gỡ cả khi đang ghim; còn khớp theo loại thì loại trừ đích danh.
        let mut f = base.clone();
        edit_folder(&mut f, "9", user("9"), 1, false, true).unwrap();
        assert_eq!((&f["pinned_peers"], &f["exclude_peers"]), (&json!([]), &json!([user("8"), user("9")])));
        // Thư mục chia sẻ: không có danh sách loại trừ; không được để trống.
        let mut shared = json!({"_": "dialogFilterChatlist", "id": 8, "title": {"_": "textWithEntities", "text": "RD", "entities": []},
            "pinned_peers": [], "include_peers": [user("7"), {"_": "inputPeerSelf"}]});
        edit_folder(&mut shared, "1", json!({"_": "inputPeerSelf"}), 1, false, false).unwrap();
        assert!(crate::tl::encode(&json!({"_": "messages.updateDialogFilter", "id": 8, "filter": shared})).is_ok());
        assert!(edit_folder(&mut shared, "7", user("7"), 1, false, false).is_err());
    }

    #[test]
    fn photo_picks_sizes_and_registers() {
        let mut reg = Vec::new();
        let media = json!({"_": "messageMediaPhoto", "photo": photo()});
        let (t, c) = media_content(&media, "chú thích", ("-1009", 12), &json!("555"), BASE, &mut reg);
        assert_eq!(t, "photo");
        assert_eq!(c["url"], format!("{BASE}/media/photo/77/y.jpg"));
        assert_eq!(c["thumb"], format!("{BASE}/media/photo/77/m.jpg"));
        assert_eq!((c["width"].as_i64(), c["height"].as_i64(), c["caption"].as_str()), (Some(1280), Some(720), Some("chú thích")));
        assert_eq!(c["album"]["id"], "555");
        assert_eq!(reg.len(), 1);
        assert_eq!((reg[0].key().as_str(), reg[0].dc, reg[0].conv.as_str(), reg[0].msg_id), ("p77", 5, "-1009", 12));
        // Ảnh tự huỷ đã hết hạn.
        assert_eq!(media_content(&json!({"_": "messageMediaPhoto"}), "", ("1", 1), &json!(null), BASE, &mut reg).1, json!("[Ảnh]"));
    }

    #[test]
    fn documents_map_by_attributes() {
        let doc = |attrs: Value, mime: &str, thumbs: Value| {
            json!({"_": "messageMediaDocument", "document": {"_": "document", "id": "9", "access_hash": "1", "file_reference": "",
                "dc_id": 2, "mime_type": mime, "size": "249318", "attributes": attrs, "thumbs": thumbs}})
        };
        let thumbs = json!([{"_": "photoSize", "type": "m", "w": 320, "h": 200, "size": 1}]);
        let mut reg = Vec::new();
        let mut run = |m: &Value, text: &str| media_content(m, text, ("5", 3), &json!(null), BASE, &mut reg);

        let (t, c) = run(&doc(json!([{"_": "documentAttributeFilename", "file_name": "Bảng giá.pdf"}]), "application/pdf", json!([])), "nhờ e");
        assert_eq!((t.as_str(), c["name"].as_str(), c["ext"].as_str(), c["size"].as_i64()), ("file", Some("Bảng giá.pdf"), Some("pdf"), Some(249318)));
        assert_eq!(c["url"], format!("{BASE}/media/doc/9/B%E1%BA%A3ng%20gi%C3%A1.pdf"));

        let video = doc(json!([{"_": "documentAttributeVideo", "duration": 8.4, "w": 1920, "h": 1080}]), "video/mp4", thumbs.clone());
        let (t, c) = run(&video, "");
        assert_eq!((t.as_str(), c["duration"].as_i64(), c["name"].as_str()), ("video", Some(8), Some("video.mp4")));
        assert_eq!(c["thumb"], format!("{BASE}/media/doc/9/thumb/m.jpg"));

        let voice = doc(json!([{"_": "documentAttributeAudio", "voice": true, "duration": 5}]), "audio/ogg", json!([]));
        assert_eq!(run(&voice, "").0, "audio");
        let song = doc(json!([{"_": "documentAttributeAudio", "duration": 200}, {"_": "documentAttributeFilename", "file_name": "a.mp3"}]), "audio/mpeg", json!([]));
        assert_eq!(run(&song, "").0, "file");

        let sticker = doc(json!([{"_": "documentAttributeSticker", "alt": "😀"}, {"_": "documentAttributeImageSize", "w": 512, "h": 256}]), "image/webp", thumbs.clone());
        let (t, c) = run(&sticker, "");
        assert_eq!((t.as_str(), c["width"].as_i64(), c["height"].as_i64()), ("photo", Some(160), Some(80)));
        let animated = doc(json!([{"_": "documentAttributeSticker", "alt": "😀"}]), "application/x-tgsticker", json!([]));
        let c = run(&animated, "").1;
        assert!(c["anim"].as_str().unwrap().ends_with(".tgs") && c["url"] == "" && c["sticker"] == true, "{c}");

        // Tên tệp do người gửi đặt không được mang dấu phân cách đường dẫn.
        let evil = doc(json!([{"_": "documentAttributeFilename", "file_name": "../../x.txt"}]), "text/plain", json!([]));
        assert_eq!(run(&evil, "").1["name"], ".._.._x.txt");
    }

    #[test]
    fn gifs_become_picker_items() {
        let doc = json!({ "_": "document", "id": "77", "access_hash": "5", "file_reference": "ab", "dc_id": 4, "size": "9000", "mime_type": "video/mp4",
            "attributes": [{ "_": "documentAttributeVideo", "w": 320, "h": 180, "duration": 2.0 }, { "_": "documentAttributeAnimated" }],
            "thumbs": [{ "_": "photoSize", "type": "m", "w": 320, "h": 180, "size": 900 }] });
        let mut reg = Vec::new();
        let g = gif_json(&doc, "http://h", &mut reg).unwrap();
        assert_eq!(g["id"], "77");
        assert_eq!(g["normal"], json!({ "url": "http://h/media/doc/77/video.mp4", "width": 320, "height": 180 }));
        assert_eq!(g["preview"]["url"], "http://h/media/doc/77/thumb/m.jpg");
        assert_eq!((reg[0].key().as_str(), reg[0].access_hash), ("d77", 5));
        assert!(gif_json(&json!({ "_": "documentEmpty", "id": "1" }), "http://h", &mut reg).is_none());
    }

    #[test]
    fn service_sentences() {
        let who = |id: i64| format!("U{id}");
        let mut reg = Vec::new();
        let mut say = |a: Value, broadcast: bool| service_content(&a, 7, "An", broadcast, false, &who, BASE, ("-1", 1), &mut reg).1;
        assert_eq!(say(json!({"_": "messageActionChatAddUser", "users": ["7"]}), false), json!("An đã tham gia nhóm"));
        assert_eq!(say(json!({"_": "messageActionChatAddUser", "users": ["8", "9"]}), false), json!("An đã thêm U8, U9 vào nhóm"));
        assert_eq!(say(json!({"_": "messageActionChatDeleteUser", "user_id": "7"}), true), json!("An đã rời kênh"));
        assert_eq!(say(json!({"_": "messageActionSomethingNew"}), false), json!("An đã cập nhật nhóm"));
        let call = service_content(&json!({"_": "messageActionPhoneCall", "video": true, "duration": 65}), 7, "An", false, true, &who, BASE, ("7", 1), &mut reg);
        assert_eq!(call, ("call".to_string(), json!({"video": true, "duration": 65, "outgoing": true, "missed": false})));
    }

    #[test]
    fn mentions_links_reactions() {
        let text = "😀 @binh và Trần An xem vnexpress.net";
        let at = |s: &str| text.find(s).map(|i| text[..i].encode_utf16().count()).unwrap();
        let ents = json!([
            {"_": "messageEntityMention", "offset": at("@binh"), "length": 5},
            {"_": "messageEntityMentionName", "offset": at("Trần An"), "length": 7, "user_id": "1000002"},
            {"_": "messageEntityUrl", "offset": at("vnexpress"), "length": 13},
            {"_": "messageEntityTextUrl", "offset": 0, "length": 2, "url": "file:///etc/passwd"},
            {"_": "messageEntityMentionName", "offset": 90, "length": 9, "user_id": "1"},
        ]);
        let lookup = |u: &str| (u == "binh").then_some(55);
        let m = mentions_json(text, &ents, &lookup);
        assert_eq!(json!(m), json!([
            {"uid": "55", "pos": at("@binh"), "len": 5, "text": "@binh"},
            {"uid": "1000002", "pos": at("Trần An"), "len": 7, "text": "Trần An"},
        ]));
        assert_eq!(json!(links_json(text, &ents)), json!([{"text": "vnexpress.net", "url": "https://vnexpress.net", "nth": 0}]));
        assert_eq!(web_url("javascript:alert(1)"), None);

        assert_eq!(reaction_code("❤\u{fe0f}"), "/-heart");
        assert_eq!(reaction_code("🔥"), "🔥");
        assert_eq!(reaction_emoji("/-heart").as_deref(), Some("❤"));
        assert_eq!(reaction_emoji(":o").as_deref(), Some("😱"));
        assert_eq!(reaction_emoji("🔥").as_deref(), Some("🔥"));
        assert_eq!(reaction_emoji("/-rose"), None);
    }
}
