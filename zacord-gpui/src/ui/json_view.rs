// SPDX-License-Identifier: GPL-3.0-or-later
//
// Xem JSON trong FileViewer: định dạng lại (thụt lề 2 dấu cách, GIỮ thứ tự khoá như file gốc) + tô màu
// theo loại token (khoá / chuỗi / số / true-false-null / dấu câu). Kèm nhận diện Postman Collection
// và "Nhập vào Postman" qua Postman API (POST /collections) — bản desktop tự đồng bộ collection mới.

use std::ops::Range;

use gpui::{HighlightStyle, SharedString, rgb};
use serde_json::Value;

use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tok {
    Key,
    Str,
    Num,
    Lit, // true / false / null
    Punct,
}

impl Tok {
    pub fn color(self) -> u32 {
        match self {
            Tok::Key => 0x8ab4f8,
            Tok::Str => 0x98c379,
            Tok::Num => 0xf0a868,
            Tok::Lit => 0xc678dd,
            Tok::Punct => theme::TEXT_DIM,
        }
    }
}

/// Một dòng JSON đã định dạng: chữ + các đoạn cần tô màu (byte range trong `text`).
pub struct JsonLine {
    pub text: SharedString,
    pub spans: Vec<(Range<usize>, Tok)>,
}

impl JsonLine {
    pub fn highlights(&self) -> Vec<(Range<usize>, HighlightStyle)> {
        self.spans
            .iter()
            .map(|(range, tok)| (range.clone(), HighlightStyle { color: Some(rgb(tok.color()).into()), ..Default::default() }))
            .collect()
    }

    /// Các đoạn màu cho minimap: (cột ký tự bắt đầu, số ký tự, màu).
    pub fn map_segments(&self) -> Vec<(usize, usize, u32)> {
        self.spans
            .iter()
            .map(|(r, tok)| {
                let start = self.text[..r.start].chars().count();
                (start, self.text[r.clone()].chars().count(), tok.color())
            })
            .collect()
    }
}

struct Builder {
    lines: Vec<JsonLine>,
    text: String,
    spans: Vec<(Range<usize>, Tok)>,
    max_lines: usize,
}

impl Builder {
    fn push(&mut self, s: &str, tok: Tok) {
        let start = self.text.len();
        self.text.push_str(s);
        self.spans.push((start..self.text.len(), tok));
    }

    /// Kết thúc dòng hiện tại, mở dòng mới thụt `indent` mức. false = đã đủ `max_lines` dòng.
    fn newline(&mut self, indent: usize) -> bool {
        let text = std::mem::take(&mut self.text);
        let spans = std::mem::take(&mut self.spans);
        self.lines.push(JsonLine { text: text.into(), spans });
        self.text = "  ".repeat(indent);
        self.lines.len() < self.max_lines
    }
}

fn next_non_ws(chars: &[char], mut i: usize) -> Option<char> {
    while i < chars.len() {
        if !chars[i].is_whitespace() {
            return Some(chars[i]);
        }
        i += 1;
    }
    None
}

/// Định dạng `src` (phải là JSON hợp lệ, nếu không trả None). Trả (các dòng, có bị cắt bớt không).
pub fn format(src: &str, max_lines: usize) -> Option<(Vec<JsonLine>, bool)> {
    serde_json::from_str::<Value>(src).ok()?;
    let chars: Vec<char> = src.chars().collect();
    let mut b = Builder { lines: Vec::new(), text: String::new(), spans: Vec::new(), max_lines };
    let mut indent = 0usize;
    let mut i = 0;
    let mut truncated = false;
    while i < chars.len() {
        let c = chars[i];
        let keep_going = match c {
            c if c.is_whitespace() => {
                i += 1;
                true
            }
            '{' | '[' => {
                let close = if c == '{' { '}' } else { ']' };
                b.push(&c.to_string(), Tok::Punct);
                // Đối tượng/mảng rỗng → viết liền "{}" / "[]".
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if j < chars.len() && chars[j] == close {
                    b.push(&close.to_string(), Tok::Punct);
                    i = j + 1;
                    true
                } else {
                    indent += 1;
                    i += 1;
                    b.newline(indent)
                }
            }
            '}' | ']' => {
                indent = indent.saturating_sub(1);
                let ok = b.newline(indent);
                b.push(&c.to_string(), Tok::Punct);
                i += 1;
                ok
            }
            ',' => {
                b.push(",", Tok::Punct);
                i += 1;
                b.newline(indent)
            }
            ':' => {
                b.push(": ", Tok::Punct);
                i += 1;
                true
            }
            '"' => {
                let mut j = i + 1;
                while j < chars.len() {
                    match chars[j] {
                        '\\' => j += 2,
                        '"' => break,
                        _ => j += 1,
                    }
                }
                let end = j.min(chars.len() - 1);
                let s: String = chars[i..=end].iter().collect();
                let tok = if next_non_ws(&chars, end + 1) == Some(':') { Tok::Key } else { Tok::Str };
                b.push(&s, tok);
                i = end + 1;
                true
            }
            _ => {
                let mut j = i;
                while j < chars.len() && !chars[j].is_whitespace() && !matches!(chars[j], ',' | ':' | ']' | '}') {
                    j += 1;
                }
                let s: String = chars[i..j].iter().collect();
                let tok = if s.starts_with(|c: char| c == '-' || c.is_ascii_digit()) { Tok::Num } else { Tok::Lit };
                b.push(&s, tok);
                i = j.max(i + 1);
                true
            }
        };
        if !keep_going {
            truncated = i < chars.len();
            break;
        }
    }
    if !b.text.trim().is_empty() && b.lines.len() < max_lines {
        b.newline(0);
    }
    Some((b.lines, truncated))
}

/// File JSON là Postman Collection (v2.x): `info._postman_id` hoặc `info.schema` trỏ getpostman.com.
pub fn is_postman_collection(v: &Value) -> bool {
    let Some(info) = v.get("info") else { return false };
    info.get("_postman_id").is_some()
        || info.get("schema").and_then(Value::as_str).is_some_and(|s| s.contains("getpostman.com"))
}

/// Tên collection (info.name) để hiển thị.
pub fn collection_name(v: &Value) -> String {
    v.get("info").and_then(|i| i.get("name")).and_then(Value::as_str).unwrap_or("Collection").to_string()
}

/// Lỗi khi nhập qua Postman API.
pub enum PostmanError {
    /// API key sai/hết hạn (401/403) → cần nhập lại.
    BadKey,
    Other(String),
}

/// Nhập collection vào workspace mặc định của tài khoản Postman (Postman API `POST /collections`).
/// Postman desktop đang đăng nhập cùng tài khoản sẽ tự đồng bộ và hiện collection mới.
pub fn import_via_api(api_key: &str, collection: &Value) -> Result<String, PostmanError> {
    // `_postman_id` cũ có thể trùng collection đã có → bỏ để Postman cấp id mới (nhập như bản sao).
    let mut collection = collection.clone();
    if let Some(info) = collection.get_mut("info").and_then(Value::as_object_mut) {
        info.remove("_postman_id");
    }
    let resp = ureq::post("https://api.getpostman.com/collections")
        .set("X-Api-Key", api_key)
        .timeout(std::time::Duration::from_secs(60))
        .send_json(serde_json::json!({ "collection": collection }));
    match resp {
        Ok(resp) => {
            let body: Value = resp.into_json().unwrap_or(Value::Null);
            Ok(body.get("collection").and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or("").to_string())
        }
        Err(ureq::Error::Status(401 | 403, _)) => Err(PostmanError::BadKey),
        Err(ureq::Error::Status(code, resp)) => {
            let body: Value = resp.into_json().unwrap_or(Value::Null);
            let msg = body
                .get("error")
                .and_then(|e| e.get("message").or_else(|| e.get("name")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Err(PostmanError::Other(if msg.is_empty() { format!("HTTP {code}") } else { format!("HTTP {code}: {msg}") }))
        }
        Err(e) => Err(PostmanError::Other(e.to_string())),
    }
}

/// Mở (hoặc đưa lên trước, vì Postman chỉ chạy một phiên) Postman desktop. false = không tìm thấy.
pub fn launch_postman() -> bool {
    use std::process::{Command, Stdio};
    let candidates = ["/usr/local/bin/postman", "/opt/Postman/Postman", "/snap/bin/postman"];
    let spawn = |cmd: &str, args: &[&str]| {
        Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok()
    };
    candidates.iter().any(|p| std::path::Path::new(p).exists() && spawn(p, &[]))
        || spawn("gtk-launch", &["postman"])
        || spawn("flatpak", &["run", "com.getpostman.Postman"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_tags_tokens() {
        let (lines, truncated) = format(r#"{"a":1,"b":[true,null,"x"],"c":{}}"#, 100).unwrap();
        assert!(!truncated);
        let text: Vec<&str> = lines.iter().map(|l| l.text.as_ref()).collect();
        assert_eq!(
            text,
            vec!["{", "  \"a\": 1,", "  \"b\": [", "    true,", "    null,", "    \"x\"", "  ],", "  \"c\": {}", "}"]
        );
        // "a" là khoá, 1 là số.
        let line = &lines[1];
        assert!(line.spans.iter().any(|(r, t)| *t == Tok::Key && &line.text[r.clone()] == "\"a\""));
        assert!(line.spans.iter().any(|(r, t)| *t == Tok::Num && &line.text[r.clone()] == "1"));
        // Chuỗi có dấu nháy thoát + ký tự tiếng Việt vẫn đúng range byte.
        let (lines, _) = format(r#"{"tên":"a\"b ở"}"#, 100).unwrap();
        let l = &lines[1];
        assert!(l.spans.iter().any(|(r, t)| *t == Tok::Str && &l.text[r.clone()] == "\"a\\\"b ở\""));
        assert!(format("{bad", 10).is_none());
    }

    #[test]
    fn truncates() {
        let (lines, truncated) = format("[1,2,3,4,5,6,7,8]", 4).unwrap();
        assert!(truncated);
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn detects_postman() {
        let v: Value = serde_json::from_str(
            r#"{"info":{"_postman_id":"x","name":"API","schema":"https://schema.getpostman.com/json/collection/v2.1.0/collection.json"},"item":[]}"#,
        )
        .unwrap();
        assert!(is_postman_collection(&v));
        assert_eq!(collection_name(&v), "API");
        assert!(!is_postman_collection(&serde_json::json!({"info": {"name": "x"}})));
    }
}
