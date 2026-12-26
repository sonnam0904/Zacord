// SPDX-License-Identifier: GPL-3.0-or-later
//
// telecord-server — backend Telegram của Zacord. Nói cùng bề mặt REST + SSE mà GUI (zacord-gpui
// src/bridge/client.rs) gọi tới zca-server (Zalo) và locord-server (Lotus Chat), phía sau là máy chủ Telegram
// qua MTProto (src/telegram/: đăng nhập QR + mật khẩu hai lớp, hội thoại, lịch sử, gửi tin / ảnh / tệp,
// tin mới realtime, tải ảnh / tệp về).
//
//   telecord-server [--port 3004]
//
// `api_id` / `api_hash`: có sẵn trong ứng dụng; biến môi trường TELEGRAM_API_ID / TELEGRAM_API_HASH để dùng cặp khác.

mod crypto;
mod telegram;
mod tl;

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

// ---- HTTP tối giản ---------------------------------------------------------------------------

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Value,
    /// Header `Range: bytes=a-b` (trình phát video tua) → (a, b).
    pub range: Option<(u64, Option<u64>)>,
    /// Request do trình duyệt gửi từ một trang web (xem `is_foreign`) → từ chối.
    pub foreign: bool,
    /// Header `X-Zacord-Token` (mã của ứng dụng Zacord).
    pub token: String,
}

/// Header cho thấy request đến từ một trang web chứ không phải từ Zacord. Trang web bất kỳ có thể bắn POST tới
/// 127.0.0.1 (request "đơn giản", không cần xin phép trước) và nhắn tin bằng tài khoản đang đăng nhập:
///   - `Origin` / `Sec-Fetch-Site`: chỉ trình duyệt mới gửi, Zacord và mpv không gửi;
///   - `Host` khác máy này: tên miền lạ trỏ về 127.0.0.1 (DNS rebinding).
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

pub fn pct_decode(s: &str, plus_is_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 3 <= b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) => {
                match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' if plus_is_space => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let (start, end) = v.trim().strip_prefix("bytes=")?.split(',').next()?.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()))
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut len = 0usize;
    let mut range = None;
    let mut foreign = false;
    let mut token = String::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).ok()? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            foreign |= is_foreign(k, v);
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("range") {
                range = parse_range(v);
            } else if k.eq_ignore_ascii_case("x-zacord-token") {
                token = v.trim().to_string();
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
            (pct_decode(k, true), pct_decode(v, true))
        })
        .collect();
    Some(Request { method, path: path.to_string(), query, body, range, foreign, token })
}

pub fn respond(mut stream: &TcpStream, status: &str, body: &Value) {
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

pub fn sse_head(mut stream: &TcpStream) -> bool {
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n")
        .is_ok()
}

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// Request nào phải mang mã của Zacord. Miễn: `/healthz` (dò máy chủ còn sống) và tải ảnh / tệp (`GET /media/…`) —
/// trình phát video ngoài (mpv) không gửi được header; đường dẫn đã chứa id 64 bit của tệp, không đoán được.
fn needs_token(method: &str, path: &str) -> bool {
    let path = path.trim_start_matches('/');
    !(method == "GET" && (path == "healthz" || path.starts_with("media/")))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port = args.iter().position(|a| a == "--port").and_then(|i| args.get(i + 1)).and_then(|p| p.parse::<u16>().ok()).unwrap_or(3004);
    // Chỉ nghe trên máy này: ai gọi được cổng này là dùng được tài khoản Telegram đang đăng nhập.
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("telecord-server: không mở được cổng {port}: {e}");
            std::process::exit(1);
        }
    };
    // Khoá chính trong kho khoá của hệ điều hành: mã hoá tệp phiên + mã mà giao diện phải gửi kèm mọi request.
    let api_token = match zacord_keystore::get() {
        Ok(k) => k.api_token(),
        Err(e) => {
            eprintln!("telecord-server: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("telecord-server (TELEGRAM, layer {}) đang nghe http://127.0.0.1:{port}", tl::schema().layer);
    let bridge = telegram::bridge::Telegram::new(format!("http://127.0.0.1:{port}"));
    for stream in listener.incoming().flatten() {
        let bridge = bridge.clone();
        let api_token = api_token.clone();
        std::thread::spawn(move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            if let Some(req) = read_request(&stream) {
                let _ = stream.set_read_timeout(None);
                if req.foreign {
                    return respond(&stream, "403 Forbidden", &serde_json::json!({ "error": "Chỉ ứng dụng Zacord được gọi máy chủ này." }));
                }
                if needs_token(&req.method, &req.path) && !zacord_keystore::same_token(&req.token, &api_token) {
                    return respond(&stream, "401 Unauthorized", &serde_json::json!({ "error": "Chỉ ứng dụng Zacord được gọi máy chủ này." }));
                }
                // Chẩn đoán: TELEGRAM_REQ_LOG=1 → ghi thời gian xử lý từng request.
                let log = std::env::var_os("TELEGRAM_REQ_LOG").is_some() && !req.path.ends_with("/events");
                let (t0, what) = (now_ms(), format!("{} {}", req.method, req.path));
                bridge.handle(stream, req);
                if log {
                    eprintln!("req {what} +{}ms", now_ms() - t0);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_pages_are_rejected() {
        assert!(is_foreign("Origin", " https://evil.example"));
        assert!(is_foreign("origin", " null"));
        assert!(is_foreign("Sec-Fetch-Site", " cross-site"));
        assert!(!is_foreign("Sec-Fetch-Site", " none"));
        assert!(is_foreign("Host", " evil.example:3004"));
        assert!(is_foreign("Host", " 127.0.0.1.evil.example"));
        assert!(!is_foreign("Host", " 127.0.0.1:3004") && !is_foreign("host", " localhost:3004"));
        assert!(!is_foreign("Content-Type", " application/json"));
    }

    #[test]
    fn only_health_and_media_skip_the_token() {
        assert!(!needs_token("GET", "/healthz") && !needs_token("GET", "/media/doc/7/a.mp4"));
        assert!(needs_token("POST", "/media/doc/7/a.mp4") && needs_token("GET", "/session/x/conversations"));
        assert!(needs_token("GET", "/config") && needs_token("GET", "/session/x/media"));
    }

    #[test]
    fn ranges_and_percent_decoding() {
        assert_eq!(parse_range(" bytes=0-"), Some((0, None)));
        assert_eq!(parse_range("bytes=100-199"), Some((100, Some(199))));
        assert_eq!(parse_range("bytes=-500"), None);
        assert_eq!(parse_range("items=1-2"), None);
        assert_eq!(pct_decode("B%E1%BA%A3ng%20gi%C3%A1+1.pdf", false), "Bảng giá+1.pdf");
        assert_eq!(pct_decode("a+b%2", true), "a b%2");
        assert_eq!(pct_decode("%", true), "%");
    }
}
