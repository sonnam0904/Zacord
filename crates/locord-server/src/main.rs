// SPDX-License-Identifier: GPL-3.0-or-later
//
// locord-server — backend của Locord. Nói cùng bề mặt REST + SSE mà GUI (src/bridge/client.rs) gọi.
//
// Mặc định nói chuyện với MÁY CHỦ LOTUS CHAT THẬT qua MTProto (src/lotus/: đăng nhập QR, hội thoại,
// lịch sử, gửi tin văn bản, tin mới realtime). `--demo` = dữ liệu mẫu trong RAM như trước (không mạng).
//
//   locord-server [--port 3003] [--demo]

mod lotus;
mod vault;

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ME: &str = "1000";

struct Conv {
    id: String,
    group: bool,
    name: String,
    members: Vec<String>, // nhóm: uid thành viên (gồm cả mình)
    messages: Vec<Value>, // cũ → mới
    unread: i64,
    last_read_ts: i64,
}

#[derive(Default)]
struct State {
    convs: Vec<Conv>,
    users: Vec<(String, String, String)>, // (uid, tên, sđt)
    pinned: HashSet<String>,
    /// Tin ghim của từng hội thoại (msgId, ghim sau đứng trước). Chưa có mục → bộ ghim mẫu (xem `msg_pins`).
    msg_pins: HashMap<String, Vec<String>>,
    vault: vault::Vault,
    /// Phiên mở kho bảo mật: (token, hết hạn lúc). Cấp bởi /secure-folder/unlock.
    vault_tokens: Vec<(String, i64)>,
    subscribers: Vec<Sender<String>>,
    next_id: u64,
}

type Shared = Arc<Mutex<State>>;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl State {
    fn user_name(&self, uid: &str) -> String {
        if uid == ME {
            return "Bạn (demo)".into();
        }
        self.users.iter().find(|u| u.0 == uid).map(|u| u.1.clone()).unwrap_or_else(|| format!("Người dùng {uid}"))
    }

    fn make_msg(&mut self, conv: &str, group: bool, from: &str, text: &str, ts: i64) -> Value {
        self.next_id += 1;
        json!({
            "convId": conv, "threadType": if group { 1 } else { 0 },
            "msgId": self.next_id.to_string(), "cliMsgId": format!("c{}", self.next_id),
            "fromId": from, "type": "text", "content": text, "ts": ts,
            "name": self.user_name(from), "avatar": "", "reactions": [],
        })
    }

    /// msgId các tin đang ghim của hội thoại. Demo: mặc định coi tin thứ ba và tin cũ nhất là tin ghim.
    fn msg_pins(&mut self, conv: &str) -> &mut Vec<String> {
        if !self.msg_pins.contains_key(conv) {
            let seed: Vec<String> = self
                .convs
                .iter()
                .find(|c| c.id == conv)
                .map(|c| [2, 0].iter().filter_map(|i| c.messages.get(*i)?["msgId"].as_str().map(String::from)).collect())
                .unwrap_or_default();
            self.msg_pins.insert(conv.to_string(), seed);
        }
        self.msg_pins.get_mut(conv).unwrap()
    }

    fn push(&mut self, conv: &str, from: &str, text: &str, ts: i64) -> Option<Value> {
        let group = self.convs.iter().find(|c| c.id == conv)?.group;
        let msg = self.make_msg(conv, group, from, text, ts);
        let c = self.convs.iter_mut().find(|c| c.id == conv)?;
        c.messages.push(msg.clone());
        if from == ME {
            c.last_read_ts = ts;
            c.unread = 0;
        } else {
            c.unread += 1;
        }
        Some(msg)
    }

    fn broadcast(&mut self, event: &str, data: &Value) {
        let frame = format!("event: {event}\ndata: {data}\n\n");
        self.subscribers.retain(|tx| tx.send(frame.clone()).is_ok());
    }

    /// Token phiên kho (header `X-Vault-Token`) còn hiệu lực?
    fn vault_open(&mut self, token: &str, now: i64) -> bool {
        self.vault_tokens.retain(|t| t.1 > now);
        !token.is_empty() && self.vault_tokens.iter().any(|t| t.0 == token)
    }

    fn find_msg(&mut self, conv: &str, msg_id: &str, cli: &str) -> Option<&mut Value> {
        self.convs.iter_mut().find(|c| c.id == conv)?.messages.iter_mut().find(|m| {
            (!msg_id.is_empty() && m["msgId"] == msg_id) || (!cli.is_empty() && m["cliMsgId"] == cli)
        })
    }
}

fn demo_state() -> State {
    let mut s = State::default();
    let users = [
        ("2001", "Hoàng Anh", "0912345601"),
        ("2002", "Thẩm Phương Trang", "0912345602"),
        ("2003", "Ngô Thanh Tâm", "0912345603"),
        ("2004", "Du Nguyên", "0912345604"),
        ("2005", "Lưu Lan", "0912345605"),
        ("2006", "Huy Phạm", "0912345606"),
        ("2007", "Kim Duyên", "0912345607"),
    ];
    s.users = users.iter().map(|u| (u.0.into(), u.1.into(), u.2.into())).collect();
    let all: Vec<String> = std::iter::once(ME.to_string()).chain(users.iter().map(|u| u.0.to_string())).collect();
    let conv = |id: &str, group: bool, name: &str, members: &[String]| Conv {
        id: id.into(),
        group,
        name: name.into(),
        members: members.to_vec(),
        messages: vec![],
        unread: 0,
        last_read_ts: 0,
    };
    s.convs = vec![
        conv("2001", false, "Hoàng Anh", &[]),
        conv("9001", true, "Nhóm Locord · thử nghiệm", &all),
        conv("2002", false, "Thẩm Phương Trang", &[]),
        conv("9002", true, "Lotus Chat · Kỹ thuật", &all[..3]),
        conv("2003", false, "Ngô Thanh Tâm", &[]),
    ];
    let now = now_ms();
    let min = 60_000;
    let script: &[(&str, &str, &str, i64)] = &[
        ("2001", "2001", "Chào bạn, đây là dữ liệu mẫu của Locord.", 300),
        ("2001", ME, "Ok, mình đang thử giao diện kiểu Discord.", 298),
        ("2001", "2001", "Gõ một tin bất kỳ, server demo sẽ trả lời lại.", 297),
        ("9001", "2004", "Mọi người vào nhóm thử nghiệm Locord nhé 👋", 200),
        ("9001", "2005", "Giao diện tối nhìn ổn đấy.", 190),
        ("9001", ME, "Phần kết nối Lotus Chat thật thì chưa có, mới là demo.", 180),
        ("9001", "2007", "Thư mục, ghim, tìm kiếm, lịch đều dùng được chứ?", 60),
        ("2002", "2002", "Mai họp lúc 9h nhé.", 1500),
        ("2002", ME, "Vâng ạ.", 1490),
        ("9002", "2006", "DC của Lotus: 45.124.92.190–193, cổng 443.", 2900),
        ("9002", "2003", "Schema TL bị sửa nhiều, đăng nhập dùng auth.loginNative.", 2890),
        ("2003", "2003", "Cuối tuần đi cà phê không?", 4300),
    ];
    for (conv, from, text, ago) in script {
        s.push(conv, from, text, now - ago * min);
    }
    for c in &mut s.convs {
        c.unread = if c.id == "9001" { 1 } else { 0 };
        c.last_read_ts = if c.id == "9001" { now - 100 * min } else { now };
    }
    s
}

// ---- HTTP tối giản ---------------------------------------------------------------------------

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    body: Value,
    vault_token: String,
    /// Header `X-Zacord-Token` (mã của ứng dụng Zacord).
    token: String,
    /// Request do trình duyệt gửi từ một trang web (xem `is_foreign`) → từ chối.
    foreign: bool,
}

/// Header cho thấy request đến từ một trang web chứ không phải từ Zacord: `Origin` / `Sec-Fetch-Site` chỉ trình duyệt mới
/// gửi; `Host` khác máy này = tên miền lạ trỏ về 127.0.0.1 (DNS rebinding).
fn is_foreign(name: &str, value: &str) -> bool {
    let value = value.trim();
    match name.trim().to_ascii_lowercase().as_str() {
        "origin" => true,
        "sec-fetch-site" => value != "none",
        "host" => {
            let host = value.rsplit_once(':').map_or(value, |(h, _)| h);
            host != "127.0.0.1" && !host.eq_ignore_ascii_case("localhost")
        }
        _ => false,
    }
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) => {
                match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut len = 0usize;
    let mut vault_token = String::new();
    let (mut token, mut foreign) = (String::new(), false);
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).ok()? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            foreign |= is_foreign(k, v);
            if k.eq_ignore_ascii_case("x-zacord-token") {
                token = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("x-vault-token") {
                vault_token = v.trim().to_string();
            }
        }
    }
    let mut raw = vec![0u8; len.min(16 << 20)];
    reader.read_exact(&mut raw).ok()?;
    let body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    let (path, qs) = target.split_once('?').unwrap_or((&target, ""));
    let query = qs
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect();
    Some(Request { method, path: path.to_string(), query, body, vault_token, token, foreign })
}

fn respond(mut stream: &TcpStream, status: &str, body: &Value) {
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

/// Sticker động mẫu (Lottie): ô vuông vừa chạy ngang vừa xoay.
fn demo_sticker_lottie() -> Value {
    let still = |v: Value| json!({ "a": 0, "k": v });
    let ease = json!({ "x": [0.5], "y": [0.5] });
    let key = |t: i32, s: Value| json!({ "t": t, "s": s, "i": ease, "o": ease });
    json!({ "v": "5.5.2", "fr": 60, "ip": 0, "op": 120, "w": 512, "h": 512, "layers": [{ "ty": 4, "ip": 0, "op": 120, "st": 0,
        "ks": { "o": still(json!(100)), "r": { "a": 1, "k": [key(0, json!([0])), key(120, json!([360]))] },
                "p": { "a": 1, "k": [key(0, json!([130, 256])), key(60, json!([380, 256])), key(120, json!([130, 256]))] },
                "a": still(json!([0, 0])), "s": still(json!([100, 100])) },
        "shapes": [{ "ty": "gr", "it": [
            { "ty": "rc", "p": still(json!([0, 0])), "s": still(json!([180, 180])), "r": still(json!(30)) },
            { "ty": "fl", "c": still(json!([0.35, 0.4, 0.95, 1])), "o": still(json!(100)) },
            { "ty": "tr", "p": still(json!([0, 0])), "a": still(json!([0, 0])), "s": still(json!([100, 100])), "r": still(json!(0)), "o": still(json!(100)) }] }] }] })
}

/// Sticker mẫu của bản demo: hình tròn màu theo số thứ tự, nền trong suốt.
fn demo_sticker_png(mut stream: &TcpStream, n: u32) {
    let color = [(n * 67 % 200 + 55) as u8, (n * 131 % 200 + 55) as u8, (n * 37 % 200 + 55) as u8, 255];
    let img = image::RgbaImage::from_fn(128, 128, |x, y| {
        let d = (x as i32 - 64).pow(2) + (y as i32 - 64).pow(2);
        image::Rgba(if d < 60 * 60 { color } else { [0; 4] })
    });
    let mut png = std::io::Cursor::new(Vec::new());
    let _ = img.write_to(&mut png, image::ImageFormat::Png);
    let body = png.into_inner();
    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = stream.write_all(&body);
}

fn sse_head(mut stream: &TcpStream) -> bool {
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n")
        .is_ok()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn conv_json(st: &State, c: &Conv) -> Value {
    let mut o = c.messages.last().cloned().unwrap_or_else(|| {
        json!({ "convId": c.id, "threadType": if c.group { 1 } else { 0 }, "ts": 0, "content": "", "type": "text" })
    });
    o["messageCount"] = json!(c.messages.len());
    o["name"] = json!(c.name);
    o["avatar"] = json!("");
    o["unread"] = json!(c.unread);
    o["lastReadTs"] = json!(c.last_read_ts);
    o["isOa"] = json!(false);
    o["isStranger"] = json!(false);
    let _ = st;
    o
}

fn profile(st: &State, uid: &str) -> Value {
    let phone = st.users.iter().find(|u| u.0 == uid).map(|u| u.2.clone()).unwrap_or_else(|| "0900000000".into());
    let name = st.user_name(uid);
    json!({ "userId": uid, "displayName": name, "avatar": "", "phoneNumber": phone })
}

fn handle(stream: TcpStream, state: Shared) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let Some(req) = read_request(&stream) else { return };
    let segs: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    let q = |k: &str| req.query.iter().find(|p| p.0 == k).map(|p| p.1.clone()).unwrap_or_default();

    match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["healthz"]) => respond(&stream, "200 OK", &json!({ "ok": true, "mode": "demo" })),
        ("GET", ["demo-sticker", "anim"]) => respond(&stream, "200 OK", &demo_sticker_lottie()),
        ("GET", ["demo-sticker", n]) => demo_sticker_png(&stream, n.parse().unwrap_or(0)),
        // Đăng nhập: bản demo cấp phiên ngay (bản thật sẽ là auth.loginNative / QR của Lotus).
        ("GET", ["session", "register"]) => {
            if sse_head(&stream) {
                std::thread::sleep(Duration::from_millis(600));
                let _ = (&stream).write_all(b"event: success\ndata: {\"sessionId\":\"demo\"}\n\n");
            }
        }
        ("GET", ["session", _]) => respond(&stream, "200 OK", &json!({ "isLoggedIn": true })),
        // Bản demo không có phiên thật → đăng xuất chỉ cần trả OK (GUI tự dọn trạng thái).
        ("DELETE", ["session", _]) => respond(&stream, "200 OK", &json!({ "message": "Đã đăng xuất" })),
        (_, ["session", _, rest @ ..]) => route(&stream, &state, &req, rest, &q),
        // Các endpoint không theo phiên (clipboard, media-library…): chưa hỗ trợ → rỗng.
        _ => respond(&stream, "200 OK", &json!({})),
    }
}

fn route(stream: &TcpStream, state: &Shared, req: &Request, rest: &[&str], q: &dyn Fn(&str) -> String) {
    let b = &req.body;
    let mut st = state.lock().unwrap();
    let out = match (req.method.as_str(), rest) {
        ("GET", ["events"]) => {
            let (tx, rx) = channel::<String>();
            st.subscribers.push(tx);
            drop(st);
            if !sse_head(stream) {
                return;
            }
            let mut w = stream;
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
        ("GET", ["conversations"]) => {
            // Hội thoại trong kho bảo mật không bao giờ lộ ở danh sách chính.
            let mut list: Vec<Value> =
                st.convs.iter().filter(|c| !st.vault.hidden.contains(&c.id)).map(|c| conv_json(&st, c)).collect();
            list.sort_by_key(|c| -c["ts"].as_i64().unwrap_or(0));
            json!({ "conversations": list })
        }
        ("GET", ["contacts"]) => json!({
            "contacts": st.users.iter().map(|u| json!({ "userId": u.0, "displayName": u.1, "avatar": "", "phone": u.2 })).collect::<Vec<_>>()
        }),
        ("GET", ["messages"]) => {
            let limit = q("limit").parse::<usize>().unwrap_or(50);
            let before = q("beforeTs").parse::<i64>().unwrap_or(0);
            // Demo chỉ có tin văn bản → bộ lọc `types` (ảnh/video) luôn rỗng.
            let tid = q("threadId");
            let locked = st.vault.hidden.contains(&tid) && !st.vault_open(&req.vault_token, now_ms());
            let msgs: Vec<Value> = if locked {
                drop(st);
                return respond(stream, "403 Forbidden", &json!({ "error": "Hội thoại nằm trong kho bảo mật — cần mở khóa." }));
            } else if !q("types").is_empty() {
                vec![]
            } else {
                st.convs
                    .iter()
                    .find(|c| c.id == q("threadId"))
                    .map(|c| {
                        c.messages
                            .iter()
                            .rev()
                            .filter(|m| before <= 0 || m["ts"].as_i64().unwrap_or(0) < before)
                            .take(limit)
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            };
            json!({ "total": msgs.len(), "messages": msgs })
        }
        ("GET", ["pinned-messages"]) => {
            let tid = q("threadId");
            let ids = st.msg_pins(&tid).clone();
            let msgs: Vec<Value> = st
                .convs
                .iter()
                .find(|c| c.id == tid && !st.vault.hidden.contains(&c.id))
                .map(|c| ids.iter().filter_map(|id| c.messages.iter().find(|m| m["msgId"] == id.as_str()).cloned()).collect())
                .unwrap_or_default();
            json!({ "messages": msgs })
        }
        ("POST", ["pin-message"]) => {
            let (tid, id) = (s(b, "threadId").to_string(), s(b, "msgId").to_string());
            let pin = b["pin"].as_bool().unwrap_or(true);
            let pins = st.msg_pins(&tid);
            pins.retain(|x| *x != id);
            if pin {
                pins.insert(0, id);
            }
            st.broadcast("pinned_messages", &json!({ "convId": tid }));
            json!({ "ok": true, "pinned": pin })
        }
        ("GET", ["info"]) => json!({ "data": { "profile": {
            "userId": ME, "displayName": "Bạn (demo)", "phoneNumber": "0900000000", "avatar": "" } } }),
        ("GET", ["me"]) => json!({ "ids": [ME], "userId": ME, "displayName": "Bạn (demo)" }),
        ("GET", ["pinned-conversations"]) => json!({ "pinned": st.pinned.iter().collect::<Vec<_>>() }),
        ("GET", ["groups", id]) | ("GET", ["group", id, "members"]) => match st.convs.iter().find(|c| c.id == *id && c.group) {
            Some(c) => json!({
                "groupId": c.id, "name": c.name, "avt": "", "memberIds": c.members, "totalMember": c.members.len(),
                "creatorId": c.members.first(),
                "members": c.members.iter().map(|m| profile(&st, m)).collect::<Vec<_>>(),
            }),
            None => json!({}),
        },
        // Demo: người có số cuối 7 ("Kim Duyên") từ chối bị thêm vào nhóm → thử được cảnh báo ở GUI.
        ("POST", ["group", "create"]) => {
            let ids: Vec<String> = b["members"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            let (refused, joined): (Vec<String>, Vec<String>) = ids.into_iter().partition(|id| id.ends_with('7'));
            let id = format!("{}", 9000 + st.convs.len() + 1);
            let members = std::iter::once(ME.to_string()).chain(joined).collect();
            let name = s(b, "name").to_string();
            st.convs.push(Conv { id: id.clone(), group: true, name: name.clone(), members, messages: vec![], unread: 0, last_read_ts: now_ms() });
            if let Some(msg) = st.push(&id, ME, &format!("Bạn đã tạo nhóm “{name}”"), now_ms()) {
                st.broadcast("message", &msg);
            }
            json!({ "success": true, "data": { "groupId": id, "errorMembers": refused } })
        }
        ("POST", ["group-member", "add"]) => {
            let ids: Vec<String> = b["memberIds"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            if let Some(c) = st.convs.iter_mut().find(|c| c.id == s(b, "groupId") && c.group) {
                c.members.extend(ids);
            }
            json!({ "ok": true })
        }
        ("GET", ["mutual-groups", uid]) => json!({ "groups": st.convs.iter().filter(|c| c.group && c.members.iter().any(|m| m == uid))
            .map(|c| json!({ "groupId": c.id, "name": c.name, "avatar": "" })).collect::<Vec<_>>() }),
        ("POST", ["user-info"]) => profile(&st, s(b, "userId")),
        ("POST", ["group-members"]) => {
            let ids: Vec<String> = b["memberIds"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            json!({ "members": ids.iter().map(|m| profile(&st, m)).collect::<Vec<_>>() })
        }
        ("POST", ["read"]) => {
            let tid = s(b, "threadId").to_string();
            if let Some(c) = st.convs.iter_mut().find(|c| c.id == tid) {
                c.unread = 0;
                c.last_read_ts = now_ms();
            }
            json!({ "ok": true })
        }
        ("POST", ["read-all"]) => {
            let now = now_ms();
            for c in &mut st.convs {
                c.unread = 0;
                c.last_read_ts = now;
            }
            json!({ "ok": true })
        }
        ("POST", ["pin-conversation"]) => {
            let tid = s(b, "threadId").to_string();
            if b["pin"].as_bool().unwrap_or(true) {
                st.pinned.insert(tid);
            } else {
                st.pinned.remove(&tid);
            }
            st.broadcast("pin_changed", &json!({}));
            json!({ "ok": true })
        }
        ("POST", ["send"]) => {
            let tid = s(b, "threadId").to_string();
            let text = s(b, "message").to_string();
            if st.vault.hidden.contains(&tid) && !st.vault_open(&req.vault_token, now_ms()) {
                drop(st);
                return respond(stream, "403 Forbidden", &json!({ "error": "Bạn không thể trò chuyện trong mạch chat bảo mật bị ẩn." }));
            }
            if text.trim().is_empty() {
                // File/ảnh cần lớp upload của Lotus (upload.tokenCdn…) — chưa có.
                drop(st);
                return respond(stream, "501 Not Implemented", &json!({ "error": "Bản demo chỉ gửi được tin văn bản." }));
            }
            match st.push(&tid, ME, &text, now_ms()) {
                Some(mut msg) => {
                    if b["quote"].is_object() {
                        msg["quote"] = b["quote"].clone();
                        let id = msg["msgId"].clone();
                        if let Some(m) = st.find_msg(&tid, id.as_str().unwrap_or(""), "") {
                            *m = msg.clone();
                        }
                    }
                    st.broadcast("message", &msg);
                    schedule_reply(state.clone(), tid, text);
                    json!({ "ok": true, "msgId": msg["msgId"], "cliMsgId": msg["cliMsgId"] })
                }
                None => {
                    drop(st);
                    return respond(stream, "404 Not Found", &json!({ "error": "Không tìm thấy hội thoại." }));
                }
            }
        }
        ("POST", ["forward-message"]) => {
            // Lotus / Telegram gửi `messages` + `fromThreadId`; Zalo gửi thẳng chữ ở `message`.
            let sources: Vec<(Value, String)> = match b["messages"].as_array() {
                Some(list) => list
                    .iter()
                    .filter_map(|m| st.find_msg(s(b, "fromThreadId"), s(m, "msgId"), "").map(|m| m.clone()))
                    .map(|m| (m["name"].clone(), m["content"].as_str().unwrap_or("").to_string()))
                    .collect(),
                None => vec![(Value::Null, s(b, "message").to_string())],
            };
            let targets: Vec<String> = b["threadIds"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
            let mut errors = Vec::new();
            for to in &targets {
                for (name, text) in &sources {
                    let Some(mut msg) = st.push(to, ME, text, now_ms()) else {
                        errors.push(format!("{to}: không tìm thấy hội thoại"));
                        break;
                    };
                    if name.is_string() {
                        msg["forwardFrom"] = name.clone();
                        let id = msg["msgId"].as_str().unwrap_or("").to_string();
                        if let Some(m) = st.find_msg(to, &id, "") {
                            *m = msg.clone();
                        }
                    }
                    st.broadcast("message", &msg);
                }
            }
            if errors.len() == targets.len() {
                drop(st);
                return respond(stream, "404 Not Found", &json!({ "error": errors.join("; ") }));
            }
            json!({ "ok": true, "errors": errors })
        }
        ("POST", ["send-reaction"]) => {
            let (tid, mid, cid) = (s(b, "threadId").to_string(), s(b, "msgId").to_string(), s(b, "cliMsgId").to_string());
            let reactions = if b["remove"].as_bool().unwrap_or(false) {
                json!([])
            } else {
                json!([{ "icon": s(b, "icon"), "count": 1, "mine": true, "users": [ME], "names": ["Bạn"] }])
            };
            let found = st.find_msg(&tid, &mid, &cid).map(|m| {
                m["reactions"] = reactions.clone();
                (m["msgId"].clone(), m["cliMsgId"].clone())
            });
            if let Some((msg_id, cli)) = found {
                st.broadcast("reaction", &json!({ "convId": tid, "msgId": msg_id, "cliMsgId": cli, "reactions": reactions }));
            }
            json!({ "ok": true })
        }
        ("POST", ["edit-message"]) => {
            let (tid, mid, text) = (s(b, "threadId").to_string(), s(b, "msgId").to_string(), s(b, "message").to_string());
            // Demo: bản sửa có chữ "fail" bị từ chối → thử được thông báo ở GUI.
            let edited = st.find_msg(&tid, &mid, "").filter(|m| m["fromId"] == ME && !text.contains("fail")).map(|m| {
                m["content"] = json!(text);
                m["edited"] = json!(true);
                m.clone()
            });
            let Some(edited) = edited else {
                drop(st);
                return respond(stream, "502 Bad Gateway", &json!({ "error": "MESSAGE_EDIT_TIME_EXPIRED" }));
            };
            st.broadcast("edited", &edited);
            json!({ "ok": true })
        }
        // Hai bộ sticker mẫu (ảnh vẽ tại chỗ); bộ thứ hai không có ảnh đại diện.
        ("POST", ["media"]) if s(b, "kind").starts_with("sticker") => {
            let base = stream.local_addr().map(|a| format!("http://{a}")).unwrap_or_default();
            let pick = |ids: std::ops::Range<u32>, set: &str| -> Vec<Value> {
                ids.map(|n| json!({ "id": n.to_string(), "cateId": set, "type": "1", "stickerUrl": format!("{base}/demo-sticker/{n}"),
                    "animUrl": if n % 2 == 0 { format!("{base}/demo-sticker/anim") } else { String::new() } })).collect()
            };
            json!({ "data": match (s(b, "kind"), s(b, "id")) {
                ("stickerCategories", _) => json!([{ "id": "1:1", "name": "Bộ mẫu A", "iconUrl": format!("{base}/demo-sticker/1") }, { "id": "2:1", "name": "Bộ mẫu B", "iconUrl": "" }]),
                ("stickerCategory", "2:1") => json!(pick(20..26, "2:1")),
                ("stickerRecent", _) => json!(pick(3..5, "1:1")),
                _ => json!(pick(1..13, "1:1")),
            } })
        }
        ("POST", ["send-sticker"]) => {
            let url = stream.local_addr().map(|a| format!("http://{a}/demo-sticker/{}", s(b, "stickerId"))).unwrap_or_default();
            let tid = s(b, "threadId").to_string();
            let Some(mut msg) = st.push(&tid, ME, "", now_ms()) else {
                drop(st);
                return respond(stream, "404 Not Found", &json!({ "error": "Không tìm thấy hội thoại." }));
            };
            msg["type"] = json!("photo");
            let anim = if s(b, "stickerId").parse().is_ok_and(|n: u32| n % 2 == 0) { format!("{}/anim", url.rsplit_once('/').map_or("", |u| u.0)) } else { String::new() };
            msg["content"] = json!({ "url": url, "thumb": url, "width": 160, "height": 160, "caption": "", "sticker": true, "anim": anim });
            let id = msg["msgId"].as_str().unwrap_or("").to_string();
            if let Some(m) = st.find_msg(&tid, &id, "") {
                *m = msg.clone();
            }
            st.broadcast("message", &msg);
            json!({ "ok": true, "msgId": id, "cliMsgId": msg["cliMsgId"] })
        }
        ("POST", ["undo-message"]) => {
            let (tid, mid, cid) = (s(b, "threadId").to_string(), s(b, "msgId").to_string(), s(b, "cliMsgId").to_string());
            if let Some(c) = st.convs.iter_mut().find(|c| c.id == tid) {
                c.messages.retain(|m| !(m["msgId"] == mid.as_str() || m["cliMsgId"] == cid.as_str()));
            }
            st.broadcast("undo", &json!({ "convId": tid, "msgId": mid, "cliMsgId": cid }));
            json!({ "ok": true })
        }
        (_, ["secure-folder", ..]) => {
            let (status, body) = secure_folder(&mut st, req, rest);
            if status.starts_with("200") {
                body
            } else {
                drop(st);
                return respond(stream, status, &body);
            }
        }
        // Chưa hỗ trợ ở bản demo: đọc → rỗng (UI hiện trạng thái trống), ghi → báo rõ là chưa có.
        ("GET", _) => json!({}),
        (_, ["typing"]) | (_, ["backfill"]) | (_, ["unread-mark"]) => json!({ "ok": true }),
        _ => {
            drop(st);
            return respond(stream, "501 Not Implemented", &json!({ "error": "Tính năng này chưa có ở locord-server bản demo." }));
        }
    };
    drop(st);
    respond(stream, "200 OK", &out);
}

/// Kho bảo mật — các RPC `messages.*SecureFolderPassword`, `messages.setSecretArchived`,
/// `getDialogSecretArchive` của Lotus Chat, nói qua REST. Trả (dòng trạng thái HTTP, body).
///
///   GET  secure-folder                    {hasPassword, hiddenIds, lockedUntil}
///   POST secure-folder/password           {password}            đặt mã lần đầu
///   POST secure-folder/password/change    {current, password}
///   POST secure-folder/password/delete    {current}             bỏ mã → trả mọi hội thoại về danh sách
///   POST secure-folder/otp                {}                    "Quên mã khóa?" (demo: OTP in ra log)
///   POST secure-folder/password/reset     {otp, password}
///   POST secure-folder/unlock             {password}            → {token, expiresAt, conversations}
///   POST secure-folder/lock               {}                    huỷ token (header X-Vault-Token)
///   POST secure-folder/hide               {threadId, hide}      bỏ ra cần token còn hạn
fn secure_folder(st: &mut State, req: &Request, rest: &[&str]) -> (&'static str, Value) {
    const TOKEN_TTL_MS: i64 = 15 * 60_000;
    let b = &req.body;
    let now = now_ms();
    let err = |e: vault::VaultError| {
        let (status, msg) = e.http();
        (status, json!({ "error": msg }))
    };
    let changed = |st: &mut State| st.broadcast("secure_folder_changed", &json!({}));
    let ok = json!({ "ok": true });
    match (req.method.as_str(), rest) {
        ("GET", ["secure-folder"]) => (
            "200 OK",
            json!({
                "hasPassword": st.vault.has_pin(),
                "hiddenIds": st.vault.hidden.iter().collect::<Vec<_>>(),
                "lockedUntil": st.vault.locked_until(now),
                "pinLength": vault::PIN_LEN,
            }),
        ),
        ("POST", ["secure-folder", "password"]) => match st.vault.set(s(b, "password")) {
            Ok(()) => {
                changed(st);
                ("200 OK", ok)
            }
            Err(e) => err(e),
        },
        ("POST", ["secure-folder", "password", "change"]) => {
            match st.vault.change(s(b, "current"), s(b, "password"), now) {
                Ok(()) => {
                    st.vault_tokens.clear(); // đổi mã → mọi phiên đang mở phải mở lại
                    changed(st);
                    ("200 OK", ok)
                }
                Err(e) => err(e),
            }
        }
        ("POST", ["secure-folder", "password", "delete"]) => match st.vault.delete(s(b, "current"), now) {
            Ok(released) => {
                st.vault_tokens.clear();
                changed(st);
                ("200 OK", json!({ "ok": true, "released": released }))
            }
            Err(e) => err(e),
        },
        ("POST", ["secure-folder", "otp"]) => match st.vault.issue_otp(now) {
            Ok(code) => {
                // Bản thật: Lotus gửi SMS về số đăng ký. Demo: in ra log server.
                eprintln!("locord-server: OTP đặt lại mã khóa kho bảo mật = {code} (hết hạn sau 5 phút)");
                ("200 OK", json!({ "ok": true, "sentTo": "số điện thoại đăng ký (demo: xem log locord-server)" }))
            }
            Err(e) => err(e),
        },
        ("POST", ["secure-folder", "password", "reset"]) => match st.vault.reset(s(b, "otp"), s(b, "password"), now) {
            Ok(()) => {
                st.vault_tokens.clear();
                changed(st);
                ("200 OK", ok)
            }
            Err(e) => err(e),
        },
        ("POST", ["secure-folder", "unlock"]) => match st.vault.verify(s(b, "password"), now) {
            Ok(()) => {
                let token: String = vault::sha256(format!("{now}:{}:{}", st.next_id, st.vault_tokens.len()).as_bytes())
                    .iter()
                    .chain(&random_token())
                    .map(|x| format!("{x:02x}"))
                    .collect();
                let token = token[..48].to_string();
                st.vault_tokens.retain(|t| t.1 > now);
                st.vault_tokens.push((token.clone(), now + TOKEN_TTL_MS));
                let mut list: Vec<Value> =
                    st.convs.iter().filter(|c| st.vault.hidden.contains(&c.id)).map(|c| conv_json(st, c)).collect();
                list.sort_by_key(|c| -c["ts"].as_i64().unwrap_or(0));
                ("200 OK", json!({ "token": token, "expiresAt": now + TOKEN_TTL_MS, "conversations": list }))
            }
            Err(e) => err(e),
        },
        ("POST", ["secure-folder", "lock"]) => {
            let token = req.vault_token.clone();
            st.vault_tokens.retain(|t| t.0 != token);
            ("200 OK", ok)
        }
        ("POST", ["secure-folder", "hide"]) => {
            let tid = s(b, "threadId").to_string();
            let hide = b["hide"].as_bool().unwrap_or(true);
            if !st.vault.has_pin() {
                return err(vault::VaultError::NoPin);
            }
            if !st.convs.iter().any(|c| c.id == tid) {
                return ("404 Not Found", json!({ "error": "Không tìm thấy hội thoại." }));
            }
            // Ẩn vào kho thì ai cũng làm được; lấy ra phải đang mở kho.
            if !hide && !st.vault_open(&req.vault_token, now) {
                return ("403 Forbidden", json!({ "error": "Cần mở khóa kho bảo mật trước." }));
            }
            if hide {
                st.vault.hidden.insert(tid);
            } else {
                st.vault.hidden.remove(&tid);
            }
            changed(st);
            ("200 OK", ok)
        }
        _ => ("404 Not Found", json!({ "error": "Không có endpoint này." })),
    }
}

fn random_token() -> [u8; 16] {
    let mut out = [0u8; 16];
    let _ = getrandom::getrandom(&mut out);
    out
}

/// Demo realtime: sau ~1,2 giây "người bên kia" trả lời lại tin vừa gửi.
fn schedule_reply(state: Shared, conv: String, text: String) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1200));
        let mut st = state.lock().unwrap();
        let Some(c) = st.convs.iter().find(|c| c.id == conv) else { return };
        let from = if c.group {
            let others: Vec<&String> = c.members.iter().filter(|m| m.as_str() != ME).collect();
            match others.get(text.len() % others.len().max(1)) {
                Some(m) => m.to_string(),
                None => return,
            }
        } else {
            conv.clone()
        };
        let reply = format!("(demo) đã nhận: “{}”", text.chars().take(80).collect::<String>());
        if let Some(msg) = st.push(&conv, &from, &reply, now_ms()) {
            st.broadcast("message", &msg);
        }
    });
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port = args.iter().position(|a| a == "--port").and_then(|i| args.get(i + 1)).and_then(|p| p.parse::<u16>().ok()).unwrap_or(3003);
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("locord-server: không mở được cổng {port}: {e}");
            std::process::exit(1);
        }
    };
    if !args.iter().any(|a| a == "--demo") {
        eprintln!("locord-server (LOTUS) đang nghe http://127.0.0.1:{port} — máy chủ {}:{}", lotus::BUILT_IN_DCS[1].1, lotus::BUILT_IN_DCS[1].2);
        // Khoá chính trong kho khoá của hệ điều hành: mã hoá tệp phiên + mã mà giao diện phải gửi kèm mọi request.
        let api_token = match zacord_keystore::get() {
            Ok(k) => k.api_token(),
            Err(e) => {
                eprintln!("locord-server: {e}");
                std::process::exit(1);
            }
        };
        let bridge = lotus::bridge::Lotus::new();
        for stream in listener.incoming().flatten() {
            let bridge = bridge.clone();
            let api_token = api_token.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                if let Some(req) = read_request(&stream) {
                    let _ = stream.set_read_timeout(None);
                    let refuse = |status: &str| respond(&stream, status, &json!({ "error": "Chỉ ứng dụng Zacord được gọi máy chủ này." }));
                    if req.foreign {
                        return refuse("403 Forbidden");
                    }
                    // Mọi request trừ /healthz (dò máy chủ còn sống) phải mang mã của Zacord.
                    if req.path.trim_matches('/') != "healthz" && !zacord_keystore::same_token(&req.token, &api_token) {
                        return refuse("401 Unauthorized");
                    }
                    // Chẩn đoán: LOTUS_REQ_LOG=1 → ghi mốc bắt đầu / thời gian xử lý từng request.
                    let log = std::env::var_os("LOTUS_REQ_LOG").is_some() && !req.path.ends_with("/events");
                    let (t0, what) = (now_ms(), format!("{} {}", req.method, req.path));
                    let q: Vec<String> = req.query.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    if log {
                        eprintln!("req {} start {what}?{}", t0 % 100_000, q.join("&"));
                    }
                    bridge.handle(stream, req);
                    if log {
                        eprintln!("req {} done  {what} +{}ms", now_ms() % 100_000, now_ms() - t0);
                    }
                }
            });
        }
        return;
    }
    eprintln!("locord-server (DEMO) đang nghe http://127.0.0.1:{port}");
    let state: Shared = Arc::new(Mutex::new(demo_state()));
    for stream in listener.incoming().flatten() {
        let state = state.clone();
        std::thread::spawn(move || handle(stream, state));
    }
}
