// SPDX-License-Identifier: GPL-3.0-or-later
//
// `POST /session/:id/find-user-by-link {link}` — tìm tài khoản Zalo từ thứ người dùng dán vào ô tìm:
//   * SĐT:                    0912345678, +84 912 345 678, 84912345678
//   * link cá nhân / OA:      https://zalo.me/<số>  (zaloapp.com, có/không https://, www.)
//   * link username:          https://zalo.me/<username>
//   * custom protocol:        zalo://phone/<số>, zalo://username/<tên>, zalo://conversation?phone=…
//
// `zalo.me/<số>` mơ hồ: có thể là SĐT (Zalo PC coi mọi `zalo.me/<số>` là SĐT) hoặc id công khai của
// Official Account (19 chữ số — Zalo trả "Số điện thoại không hợp lệ" nếu tra như SĐT). Số ngắn kiểu SĐT
// → thử SĐT trước, còn lại → thử OA (`oa/convertid` → uid → profile) trước, cái kia làm dự phòng.
//
// Trả về một dạng chung: {uid, display_name, zalo_name, avatar, isOA, source}.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::Response;
use axum::Json;
use serde_json::{json, Value};

use crate::error::{bad_request, not_found};
use crate::routes::session::{api_err, body_or_empty, get_str, ok, require_session};
use crate::services::directory;
use crate::session::AppState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserLink {
    /// SĐT (chỉ chữ số; "+84…" → "84…").
    Phone(String),
    /// Username (`zalo.me/<username>`).
    Username(String),
    /// `zalo.me/<số>`: SĐT hoặc id OA.
    ZaloId(String),
}

/// Các đường dẫn `zalo.me/<x>` KHÔNG phải tài khoản (nhóm, trang tải app, đăng nhập…).
const RESERVED: &[&str] = &[
    "g", "s", "sl", "l", "pc", "app", "download", "account", "jr", "api", "docs", "zalo", "about", "privacy", "help",
];

fn phone_like(d: &str) -> bool {
    d.chars().all(|c| c.is_ascii_digit())
        && match d.len() {
            9 => true, // thiếu số 0 đầu: 912345678
            10 | 11 => d.starts_with('0') || d.starts_with("84"),
            12 => d.starts_with("84"),
            _ => false,
        }
}

fn digits_of(s: &str) -> Option<String> {
    let s = s.strip_prefix('+').unwrap_or(s);
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_digit())).then(|| s.to_string())
}

fn username_of(s: &str) -> Option<String> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && s.chars().any(|c| c.is_ascii_alphabetic());
    ok.then(|| s.to_string())
}

/// Phân tích chuỗi người dùng nhập → loại tra cứu. `None` = không phải SĐT / link tài khoản Zalo.
pub fn parse(input: &str) -> Option<UserLink> {
    let s = input.trim().trim_end_matches(['/', '.', ',', ';']);
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();

    // zalo://… (zalo:// hoặc zalo:/ /…)
    if let Some(rest) = lower.strip_prefix("zalo://").or_else(|| lower.strip_prefix("zalo//")) {
        let orig = &s[s.len() - rest.len()..];
        if let Some(q) = rest.strip_prefix("conversation?") {
            let (key, val) = q.split_once('=')?;
            let val = orig[orig.len() - val.len()..].split(['&', '#']).next()?;
            return match key {
                "phone" => digits_of(&val.replace(|c: char| !c.is_ascii_digit() && c != '+', "")).map(UserLink::Phone),
                "username" => username_of(val).map(UserLink::Username),
                "id" => digits_of(val).map(UserLink::ZaloId),
                _ => None,
            };
        }
        if let Some(p) = rest.strip_prefix("phone/") {
            return digits_of(p).map(UserLink::Phone);
        }
        if rest.starts_with("username/") {
            return username_of(&orig["username/".len()..]).map(UserLink::Username);
        }
        return None;
    }

    // http(s)://[www.]zalo.me/<x> hoặc zaloapp.com/<x>
    let no_scheme = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")).unwrap_or(&lower);
    let no_www = no_scheme.strip_prefix("www.").unwrap_or(no_scheme);
    for host in ["zalo.me/", "zaloapp.com/"] {
        if let Some(path_l) = no_www.strip_prefix(host) {
            let path = &s[s.len() - path_l.len()..]; // giữ hoa/thường gốc cho username
            let path = path.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
            if path.is_empty() || path.contains('/') {
                return None;
            }
            if RESERVED.contains(&path.to_ascii_lowercase().as_str()) {
                return None;
            }
            if let Some(d) = digits_of(path) {
                return Some(UserLink::ZaloId(d));
            }
            return username_of(path).map(UserLink::Username);
        }
    }

    // SĐT trần: cho phép khoảng trắng / . / - / ( ).
    let compact: String = s.chars().filter(|c| !matches!(c, ' ' | '.' | '-' | '(' | ')')).collect();
    let digits = digits_of(&compact)?;
    phone_like(&digits).then_some(UserLink::Phone(digits))
}

/// Một tài khoản đã tìm thấy (dạng chung trả về client).
struct Found {
    uid: String,
    display_name: String,
    zalo_name: String,
    avatar: String,
    is_oa: bool,
    source: &'static str,
}

fn str_of(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Profile kiểu `UserBasic` (find_user / find_user_by_username) → Found.
fn from_basic(v: &Value, source: &'static str) -> Option<Found> {
    let uid = str_of(v, "uid");
    if uid.is_empty() {
        return None;
    }
    Some(Found {
        uid,
        display_name: str_of(v, "display_name"),
        zalo_name: str_of(v, "zalo_name"),
        avatar: str_of(v, "avatar"),
        is_oa: false,
        source,
    })
}

/// `convertid` → `{<oaId>: <uid>}` (Zalo PC: `convertOAIds([id]).then(e => e[id])`). Dò cả trường hợp
/// giá trị là object `{uid}` / bọc trong `data`.
fn uid_from_convert(res: &Value, oa_id: &str) -> Option<String> {
    let map = res.get("data").filter(|d| d.is_object()).unwrap_or(res);
    let pick = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Object(_) => Some(str_of(v, "uid")).filter(|s| !s.is_empty()).or_else(|| Some(str_of(v, "id")).filter(|s| !s.is_empty())),
        _ => None,
    };
    if let Some(v) = map.get(oa_id) {
        return pick(v);
    }
    match map.as_object() {
        Some(o) if o.len() == 1 => o.values().next().and_then(pick),
        _ => None,
    }
}

async fn by_phone(api: &zca::API, phone: &str) -> Result<Option<Found>, zca::errors::Error> {
    // SĐT quốc tế tối đa 15 chữ số (E.164) — dài hơn chắc chắn không phải SĐT.
    if phone.len() > 15 {
        return Ok(None);
    }
    match api.find_user(phone).await {
        Ok(v) => Ok(from_basic(&v, "phone")),
        // 219 = "Số điện thoại không hợp lệ" → coi như không thấy (để thử OA).
        Err(e) if matches!(crate::error::zca_error_code(&e), Some(216 | 219)) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn by_oa(state: &AppState, api: &zca::API, oa_id: &str) -> Result<Option<Found>, zca::errors::Error> {
    let res = api.convert_oa_ids(&[oa_id.to_string()]).await?;
    tracing::debug!("oa/convertid {oa_id} → {res}");
    let Some(uid) = uid_from_convert(&res, oa_id) else { return Ok(None) };
    let uid = uid.split('_').next().unwrap_or(&uid).to_string();
    // Lấy tên/avatar (v1 resolve được OA; lỗi thì vẫn trả uid để chat được).
    let prof = match api.get_profiles_v1(std::slice::from_ref(&uid)).await {
        Ok(p) => {
            if p.as_object().is_some_and(|m| !m.is_empty()) {
                directory::store_user_info(&state.store, &p).await;
            }
            p.as_object()
                .and_then(|m| m.iter().find(|(k, _)| k.split('_').next() == Some(uid.as_str())).or_else(|| m.iter().next()))
                .map(|(_, v)| v.clone())
                .unwrap_or(Value::Null)
        }
        Err(e) => {
            tracing::warn!("profile OA {uid}: {e}");
            Value::Null
        }
    };
    Ok(Some(Found {
        display_name: directory::best_name(&prof),
        zalo_name: str_of(&prof, "zaloName"),
        avatar: directory::best_avatar(&prof),
        uid,
        is_oa: true,
        source: "oa",
    }))
}

pub async fn find_user_by_link(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    body: Option<Json<Value>>,
) -> Response {
    let b = body_or_empty(body);
    let session = match require_session(&state, &session_id).await {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(link) = get_str(&b, "link") else { return bad_request("Missing required parameter: link") };
    let Some(parsed) = parse(&link) else { return bad_request("Không phải số điện thoại hoặc link zalo.me hợp lệ") };
    let api = session.api.as_ref();

    let mut first_err: Option<zca::errors::Error> = None;
    let mut keep = |r: Result<Option<Found>, zca::errors::Error>| match r {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("find-user-by-link {link}: {e}");
            first_err.get_or_insert(e);
            None
        }
    };
    let found = match &parsed {
        UserLink::Phone(p) => keep(by_phone(api, p).await),
        UserLink::Username(u) => keep(api.find_user_by_username(u).await.map(|v| from_basic(&v, "username"))),
        UserLink::ZaloId(d) if phone_like(d) => match keep(by_phone(api, d).await) {
            Some(f) => Some(Found { source: "zalo_me_phone", ..f }),
            None => keep(by_oa(&state, api, d).await),
        },
        UserLink::ZaloId(d) => match keep(by_oa(&state, api, d).await) {
            Some(f) => Some(f),
            None => keep(by_phone(api, d).await).map(|f| Found { source: "zalo_me_phone", ..f }),
        },
    };
    match found {
        Some(f) => ok(json!({
            "success": true,
            "message": "User found successfully",
            "data": {
                "uid": f.uid,
                "display_name": f.display_name,
                "zalo_name": f.zalo_name,
                "avatar": f.avatar,
                "isOA": f.is_oa,
                "source": f.source,
            }
        })),
        None => match first_err {
            // Chỉ báo lỗi khi KHÔNG phải kiểu "không có tài khoản" (mất mạng, phiên hết hạn…).
            Some(e) if !matches!(crate::error::zca_error_code(&e), Some(114 | 216 | 219)) => api_err(e),
            _ => not_found("Không tìm thấy tài khoản Zalo"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_links_and_phones() {
        use UserLink::*;
        let id = "2906956084883563862";
        assert_eq!(parse("https://zalo.me/2906956084883563862"), Some(ZaloId(id.into())));
        assert_eq!(parse("zalo.me/2906956084883563862/"), Some(ZaloId(id.into())));
        assert_eq!(parse("  HTTP://www.Zalo.me/2906956084883563862?src=qr "), Some(ZaloId(id.into())));
        assert_eq!(parse("https://zaloapp.com/+84912345678"), Some(ZaloId("84912345678".into())));
        assert_eq!(parse("https://zalo.me/Shop.MeCaMap"), Some(Username("Shop.MeCaMap".into())));
        assert_eq!(parse("https://zalo.me/g/abcdef"), None);
        assert_eq!(parse("https://zalo.me/pc"), None);
        assert_eq!(parse("https://zalo.me/"), None);
        assert_eq!(parse("zalo://phone/+84912345678"), Some(Phone("84912345678".into())));
        assert_eq!(parse("zalo://username/AbcDef"), Some(Username("AbcDef".into())));
        assert_eq!(parse("zalo://conversation?phone=+84 912 345 678"), Some(Phone("84912345678".into())));
        assert_eq!(parse("zalo://conversation?id=123456"), Some(ZaloId("123456".into())));
        assert_eq!(parse("0912 345 678"), Some(Phone("0912345678".into())));
        assert_eq!(parse("+84.912.345.678"), Some(Phone("84912345678".into())));
        assert_eq!(parse("2024"), None);
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("https://example.com/123"), None);
    }

    #[test]
    fn convert_response_shapes() {
        let id = "2906956084883563862";
        assert_eq!(uid_from_convert(&json!({ id: "111" }), id), Some("111".into()));
        assert_eq!(uid_from_convert(&json!({ "data": { id: 222 } }), id), Some("222".into()));
        assert_eq!(uid_from_convert(&json!({ id: { "uid": "333" } }), id), Some("333".into()));
        assert_eq!(uid_from_convert(&json!({ "other": "444" }), id), Some("444".into()));
        assert_eq!(uid_from_convert(&json!({}), id), None);
    }
}
