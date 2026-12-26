// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thẻ "Tài khoản ngân hàng" của Zalo (tin `chat.webcontent`, action `zinstant.bankcard`). Tin nhắn chỉ
// mang `params.pcItem.data_url` — trang HTML (zinstant template) trên CDN Zalo chứa: tên ngân hàng, số
// tài khoản, logo + ảnh nền ngân hàng, ẢNH QR chuyển khoản và chuỗi VietQR (EMVCo) trong link
// "bankcard-action.zalo.me?action=transfer&content=…". Thẻ KHÔNG chứa tên chủ tài khoản (người gửi
// thường ghi kèm ở tin chữ — KHÔNG tin được) → tra cứu tên thật qua NAPAS (api.vietqr.io) → `lookup_holder`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BankCard {
    pub bank_name: String,
    pub account: String,
    pub logo: String,
    pub background: String,
    pub qr_image: String,
    /// Chuỗi VietQR (quét được bằng mọi app ngân hàng).
    pub vietqr: String,
    pub bin: String,
    /// Số tiền / nội dung chuyển khoản nếu QR có kèm.
    pub amount: String,
    pub purpose: String,
}

/// Bóc text trong một đoạn HTML (bỏ thẻ, bỏ phần dịch <i18n>…</i18n>, gộp khoảng trắng).
fn inner_text(html: &str) -> String {
    let mut s = html.to_string();
    while let (Some(a), Some(b)) = (s.find("<i18n>"), s.find("</i18n>")) {
        if b < a {
            break;
        }
        s.replace_range(a..b + "</i18n>".len(), "");
    }
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ").replace("&amp;", "&")
}

/// URL đầu tiên trong `html` bắt đầu bằng `prefix` (và chứa `must`).
fn find_url(html: &str, prefix: &str, must: &str) -> String {
    let mut from = 0;
    while let Some(pos) = html[from..].find(prefix) {
        let start = from + pos;
        let end = html[start..].find(|c: char| c == '"' || c == '\'' || c == ')' || c.is_whitespace()).map(|e| start + e).unwrap_or(html.len());
        let url = &html[start..end];
        if url.contains(must) {
            return url.replace("&amp;", "&");
        }
        from = end;
    }
    String::new()
}

/// Đọc TLV EMVCo (2 ký tự tag + 2 ký tự độ dài + giá trị).
fn tlv(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    let b = s.as_bytes();
    while i + 4 <= b.len() {
        let tag = &s[i..i + 2];
        let Ok(len) = s[i + 2..i + 4].parse::<usize>() else { break };
        if i + 4 + len > b.len() {
            break;
        }
        out.push((tag.to_string(), s[i + 4..i + 4 + len].to_string()));
        i += 4 + len;
    }
    out
}

/// Giải VietQR: (bin, số tài khoản, số tiền, nội dung).
pub fn parse_vietqr(qr: &str) -> (String, String, String, String) {
    let (mut bin, mut acc, mut amount, mut purpose) = Default::default();
    for (tag, val) in tlv(qr) {
        match tag.as_str() {
            "38" => {
                for (t, v) in tlv(&val) {
                    if t == "01" {
                        for (t2, v2) in tlv(&v) {
                            match t2.as_str() {
                                "00" => bin = v2,
                                "01" => acc = v2,
                                _ => {}
                            }
                        }
                    }
                }
            }
            "54" => amount = val,
            "62" => {
                for (t, v) in tlv(&val) {
                    if t == "08" {
                        purpose = v;
                    }
                }
            }
            _ => {}
        }
    }
    (bin, acc, amount, purpose)
}

/// Đọc trang HTML của thẻ.
pub fn parse_html(html: &str) -> Option<BankCard> {
    let mut card = BankCard {
        logo: find_url(html, "https://res-zalo.zadn.vn/", "_LOGO_"),
        background: find_url(html, "https://res-zalo.zadn.vn/", "_BG_"),
        qr_image: find_url(html, "https://group-qr.zdn.vn/", ""),
        ..Default::default()
    };
    let link = find_url(html, "https://bankcard-action.zalo.me", "content=");
    if let Some(pos) = link.find("content=") {
        let rest = &link[pos + "content=".len()..];
        card.vietqr = rest.split('&').next().unwrap_or("").to_string();
        let (bin, acc, amount, purpose) = parse_vietqr(&card.vietqr);
        card.bin = bin;
        card.account = acc;
        card.amount = amount;
        card.purpose = purpose;
    }
    // Tên ngân hàng + số TK: các <p> đầu tiên trong khối id="vw_card".
    if let Some(start) = html.find("id=\"vw_card\"") {
        let seg = &html[start..];
        let mut texts = Vec::new();
        let mut from = 0;
        while let Some(p) = seg[from..].find("<p") {
            let a = from + p;
            let Some(b) = seg[a..].find("</p>") else { break };
            let t = inner_text(&seg[a..a + b]);
            if !t.is_empty() {
                texts.push(t);
            }
            from = a + b + 4;
            if texts.len() >= 2 {
                break;
            }
        }
        if let Some(name) = texts.first() {
            card.bank_name = name.clone();
        }
        if card.account.is_empty() {
            if let Some(acc) = texts.get(1).filter(|t| t.chars().all(|c| c.is_ascii_digit() || c == ' ')) {
                card.account = acc.replace(' ', "");
            }
        }
    }
    (!card.account.is_empty() || !card.qr_image.is_empty()).then_some(card)
}

fn cache() -> &'static Mutex<HashMap<String, Option<BankCard>>> {
    static C: OnceLock<Mutex<HashMap<String, Option<BankCard>>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Thẻ đã tải (Some(None) = đã thử nhưng lỗi). None = chưa tải.
pub fn cached(data_url: &str) -> Option<Option<BankCard>> {
    cache().lock().ok()?.get(data_url).cloned()
}

/// Tải + đọc thẻ (CHẠY Ở LUỒNG NỀN). Kết quả được cache theo URL.
pub fn fetch(data_url: &str) -> Option<BankCard> {
    if let Some(hit) = cached(data_url) {
        return hit;
    }
    let url = if data_url.contains("data=html") {
        data_url.to_string()
    } else if data_url.contains('?') {
        format!("{data_url}&data=html")
    } else {
        format!("{data_url}?data=html")
    };
    let card = ureq::get(&url)
        .timeout(std::time::Duration::from_secs(20))
        .call()
        .ok()
        .and_then(|r| r.into_string().ok())
        .and_then(|html| parse_html(&html));
    if let Ok(mut c) = cache().lock() {
        c.insert(data_url.to_string(), card.clone());
    }
    card
}

/// Tìm tên chủ tài khoản trong tin chữ đi kèm: dòng "CTK: …", "Chủ TK: …", "Chủ tài khoản: …",
/// "Tên TK: …", "Tên tài khoản: …", "Account name: …".
pub fn holder_from_text(text: &str) -> Option<String> {
    const KEYS: [&str; 7] = ["ctk", "chu tk", "chu tai khoan", "ten tk", "ten tai khoan", "account name", "acc name"];
    for line in text.lines() {
        let Some((k, v)) = line.split_once([':', '：']) else { continue };
        let key = crate::ui::fold_vn(k.trim().trim_start_matches(['-', '+', '*', '•', ' ']));
        if KEYS.iter().any(|kk| key == *kk) {
            let v = v.trim().trim_end_matches(['.', ',']);
            if !v.is_empty() && v.chars().count() <= 60 {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Kết quả tra cứu tên chủ tài khoản (NAPAS name-enquiry qua api.vietqr.io).
#[derive(Clone, Debug, PartialEq)]
pub enum HolderLookup {
    /// Chưa cấu hình Client ID / API Key VietQR (Cài đặt → Tra cứu tài khoản).
    NoKey,
    /// Tên chủ tài khoản do ngân hàng trả về.
    Found(String),
    /// Ngân hàng / dịch vụ báo lỗi (sai STK, hết lượt, sai key…).
    Failed(String),
}

const LOOKUP_URL: &str = "https://api.vietqr.io/v2/lookup";
/// Cache bền (settings) các tên đã tra được: {"<bin>:<stk>": "TEN CHU TK"} — đỡ tốn lượt tra cứu.
const KEY_HOLDERS: &str = "bank_holders";
pub const KEY_CLIENT_ID: &str = "vietqr_client_id";
pub const KEY_API_KEY: &str = "vietqr_api_key";

/// (Client ID, API Key) của VietQR.io: biến môi trường VIETQR_CLIENT_ID / VIETQR_API_KEY hoặc Cài đặt.
pub fn lookup_keys() -> Option<(String, String)> {
    let pick = |env: &str, key: &str| {
        std::env::var(env).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| crate::settings::get_str(key))
    };
    let (id, key) = (pick("VIETQR_CLIENT_ID", KEY_CLIENT_ID), pick("VIETQR_API_KEY", KEY_API_KEY));
    (!id.trim().is_empty() && !key.trim().is_empty()).then(|| (id.trim().to_string(), key.trim().to_string()))
}

fn holder_cache() -> &'static Mutex<HashMap<String, HolderLookup>> {
    static C: OnceLock<Mutex<HashMap<String, HolderLookup>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

fn holder_key(bin: &str, account: &str) -> String {
    format!("{bin}:{account}")
}

/// Kết quả đã có (bộ nhớ hoặc cache bền). None = chưa tra.
pub fn cached_holder(bin: &str, account: &str) -> Option<HolderLookup> {
    let k = holder_key(bin, account);
    if let Some(hit) = holder_cache().lock().ok()?.get(&k).cloned() {
        return Some(hit);
    }
    let name = crate::settings::get(KEY_HOLDERS)?.get(&k)?.as_str()?.to_string();
    Some(HolderLookup::Found(name))
}

/// Xoá kết quả lỗi / chưa có key trong bộ nhớ (sau khi đổi key) để tra lại.
pub fn clear_failed_lookups() {
    if let Ok(mut c) = holder_cache().lock() {
        c.retain(|_, v| matches!(v, HolderLookup::Found(_)));
    }
}

/// Đọc phản hồi `{"code":"00","desc":…,"data":{"accountName":…}}`.
fn parse_lookup(v: &serde_json::Value) -> HolderLookup {
    let name = v.pointer("/data/accountName").and_then(|n| n.as_str()).unwrap_or("").trim();
    let code = v.get("code").and_then(|c| c.as_str().map(str::to_string).or_else(|| c.as_i64().map(|n| n.to_string())));
    if code.as_deref() == Some("00") && !name.is_empty() {
        return HolderLookup::Found(name.to_string());
    }
    let desc = v.get("desc").and_then(|d| d.as_str()).unwrap_or("Không tìm thấy tài khoản");
    HolderLookup::Failed(desc.to_string())
}

/// Kiểm tra key bằng một lượt tra STK giả: lỗi xác thực (401/403) → Err, còn lại (kể cả "không tìm
/// thấy tài khoản") → key dùng được.
pub fn check_keys(client_id: &str, api_key: &str) -> Result<String, String> {
    let resp = ureq::post(LOOKUP_URL)
        .timeout(std::time::Duration::from_secs(20))
        .set("x-client-id", client_id)
        .set("x-api-key", api_key)
        .send_json(serde_json::json!({ "bin": "970436", "accountNumber": "0000000000" }));
    match resp {
        Ok(r) => {
            let v = r.into_json::<serde_json::Value>().unwrap_or_default();
            let code = v.get("code").map(|c| c.to_string().trim_matches('"').to_string()).unwrap_or_default();
            if code == "401" || code == "403" {
                Err(v.get("desc").and_then(|d| d.as_str()).unwrap_or("Sai key").to_string())
            } else {
                Ok("Key hợp lệ.".into())
            }
        }
        Err(ureq::Error::Status(code @ (401 | 403), r)) => Err(r
            .into_json::<serde_json::Value>()
            .ok()
            .and_then(|v| v.get("desc").and_then(|d| d.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {code}"))),
        Err(ureq::Error::Status(_, _)) => Ok("Key hợp lệ.".into()),
        Err(e) => Err(format!("Lỗi mạng: {e}")),
    }
}

/// Tra cứu tên chủ tài khoản theo BIN + số tài khoản (CHẠY Ở LUỒNG NỀN). Kết quả được cache.
pub fn lookup_holder(bin: &str, account: &str) -> HolderLookup {
    if let Some(hit) = cached_holder(bin, account) {
        return hit;
    }
    let result = match lookup_keys() {
        None => HolderLookup::NoKey,
        Some(_) if bin.is_empty() || account.is_empty() => HolderLookup::Failed("Thiếu BIN hoặc số tài khoản".into()),
        Some((client_id, api_key)) => {
            let resp = ureq::post(LOOKUP_URL)
                .timeout(std::time::Duration::from_secs(20))
                .set("x-client-id", &client_id)
                .set("x-api-key", &api_key)
                .send_json(serde_json::json!({ "bin": bin, "accountNumber": account }));
            match resp {
                Ok(r) => r.into_json::<serde_json::Value>().map(|v| parse_lookup(&v)).unwrap_or_else(|e| HolderLookup::Failed(e.to_string())),
                // 4xx/5xx vẫn có body JSON {code, desc}.
                Err(ureq::Error::Status(code, r)) => r
                    .into_json::<serde_json::Value>()
                    .map(|v| parse_lookup(&v))
                    .unwrap_or_else(|_| HolderLookup::Failed(format!("HTTP {code}"))),
                Err(e) => HolderLookup::Failed(format!("Lỗi mạng: {e}")),
            }
        }
    };
    let k = holder_key(bin, account);
    if let HolderLookup::Found(name) = &result {
        let mut all = crate::settings::get(KEY_HOLDERS).filter(|v| v.is_object()).unwrap_or_else(|| serde_json::json!({}));
        all[k.as_str()] = serde_json::Value::String(name.clone());
        crate::settings::set(KEY_HOLDERS, all);
    }
    if let Ok(mut c) = holder_cache().lock() {
        c.insert(k, result.clone());
    }
    result
}

/// Danh sách ngân hàng / ví hỗ trợ VietQR (NAPAS 247): (BIN, tên ngắn, tên đầy đủ).
pub const BANKS: &[(&str, &str, &str)] = &[
    ("970436", "Vietcombank", "Ngân hàng TMCP Ngoại thương Việt Nam"),
    ("970415", "VietinBank", "Ngân hàng TMCP Công thương Việt Nam"),
    ("970418", "BIDV", "Ngân hàng TMCP Đầu tư và Phát triển Việt Nam"),
    ("970405", "Agribank", "Ngân hàng Nông nghiệp và Phát triển Nông thôn"),
    ("970422", "MB Bank", "Ngân hàng TMCP Quân đội"),
    ("970407", "Techcombank", "Ngân hàng TMCP Kỹ thương Việt Nam"),
    ("970416", "ACB", "Ngân hàng TMCP Á Châu"),
    ("970432", "VPBank", "Ngân hàng TMCP Việt Nam Thịnh Vượng"),
    ("970423", "TPBank", "Ngân hàng TMCP Tiên Phong"),
    ("970403", "Sacombank", "Ngân hàng TMCP Sài Gòn Thương Tín"),
    ("970437", "HDBank", "Ngân hàng TMCP Phát triển TP.HCM"),
    ("970441", "VIB", "Ngân hàng TMCP Quốc tế Việt Nam"),
    ("970443", "SHB", "Ngân hàng TMCP Sài Gòn – Hà Nội"),
    ("970431", "Eximbank", "Ngân hàng TMCP Xuất Nhập khẩu Việt Nam"),
    ("970426", "MSB", "Ngân hàng TMCP Hàng Hải"),
    ("970448", "OCB", "Ngân hàng TMCP Phương Đông"),
    ("970454", "Viet Capital Bank", "Ngân hàng TMCP Bản Việt"),
    ("970429", "SCB", "Ngân hàng TMCP Sài Gòn"),
    ("970440", "SeABank", "Ngân hàng TMCP Đông Nam Á"),
    ("970425", "ABBANK", "Ngân hàng TMCP An Bình"),
    ("970427", "VietABank", "Ngân hàng TMCP Việt Á"),
    ("970452", "KienlongBank", "Ngân hàng TMCP Kiên Long"),
    ("970449", "LPBank", "Ngân hàng TMCP Lộc Phát Việt Nam"),
    ("970409", "BacABank", "Ngân hàng TMCP Bắc Á"),
    ("970430", "PG Bank", "Ngân hàng TMCP Thịnh vượng và Phát triển"),
    ("970412", "PVcomBank", "Ngân hàng TMCP Đại Chúng Việt Nam"),
    ("970433", "VietBank", "Ngân hàng TMCP Việt Nam Thương Tín"),
    ("970419", "NCB", "Ngân hàng TMCP Quốc Dân"),
    ("970438", "BaoViet Bank", "Ngân hàng TMCP Bảo Việt"),
    ("970400", "Saigonbank", "Ngân hàng TMCP Sài Gòn Công Thương"),
    ("970428", "Nam A Bank", "Ngân hàng TMCP Nam Á"),
    ("970406", "DongA Bank", "Ngân hàng TMCP Đông Á"),
    ("970414", "OceanBank", "Ngân hàng TM TNHH MTV Đại Dương"),
    ("970439", "Public Bank", "Ngân hàng TNHH MTV Public Việt Nam"),
    ("970424", "Shinhan Bank", "Ngân hàng TNHH MTV Shinhan Việt Nam"),
    ("970457", "Woori Bank", "Ngân hàng TNHH MTV Woori Việt Nam"),
    ("970458", "UOB", "Ngân hàng TNHH MTV United Overseas Bank"),
    ("970410", "Standard Chartered", "Ngân hàng TNHH MTV Standard Chartered"),
    ("963388", "Timo", "Timo by Bản Việt"),
    ("971005", "Viettel Money", "Viettel Money"),
    ("971011", "VNPT Money", "VNPT Money"),
];

/// Tên viết tắt ngân hàng theo BIN (dùng khi trang thẻ không có tên).
pub fn short_name(bin: &str) -> &'static str {
    BANKS.iter().find(|(b, _, _)| *b == bin).map(|(_, s, _)| *s).unwrap_or("")
}

/// CRC16-CCITT (poly 0x1021, init 0xFFFF) — trường 63 của EMVCo QR.
fn crc16(data: &str) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for b in data.bytes() {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn field(tag: &str, value: &str) -> String {
    format!("{tag}{:02}{value}", value.len())
}

/// Bỏ dấu tiếng Việt + ký tự lạ (nội dung chuyển khoản trong QR nên là ASCII).
pub fn ascii_purpose(s: &str) -> String {
    let folded: String = s
        .chars()
        .map(|c| {
            let lower = crate::ui::fold_vn(&c.to_string());
            let base = lower.chars().next().unwrap_or(c);
            if c.is_uppercase() { base.to_ascii_uppercase() } else { base }
        })
        .collect();
    folded.chars().filter(|c| c.is_ascii_alphanumeric() || " .,-_/".contains(*c)).take(50).collect()
}

/// Chuỗi VietQR chuyển khoản tới tài khoản (chuẩn NAPAS 247 / EMVCo). `amount` rỗng = QR tĩnh (người
/// chuyển tự nhập số tiền); có số tiền → QR động.
pub fn napas_qr(bin: &str, account: &str, amount: &str, purpose: &str) -> String {
    let amount: String = amount.chars().filter(|c| c.is_ascii_digit()).collect();
    let amount = amount.trim_start_matches('0').to_string();
    let purpose = ascii_purpose(purpose);
    let beneficiary = field("00", bin) + &field("01", account);
    let merchant = field("00", "A000000727") + &field("01", &beneficiary) + &field("02", "QRIBFTTA");
    let mut s = field("00", "01") + &field("01", if amount.is_empty() { "11" } else { "12" }) + &field("38", &merchant);
    s += &field("53", "704");
    if !amount.is_empty() {
        s += &field("54", &amount);
    }
    s += &field("58", "VN");
    if !purpose.trim().is_empty() {
        s += &field("62", &field("08", purpose.trim()));
    }
    s += "6304";
    let crc = crc16(&s);
    s + &format!("{crc:04X}")
}

/// Tài khoản đã lưu trong Ví QR (ví chung của máy, ở zca-server).
#[derive(Clone, Debug, Default)]
pub struct SavedAccount {
    pub id: i64,
    pub conv_id: String,
    pub bin: String,
    pub bank_name: String,
    pub account: String,
    pub holder: String,
    pub amount: String,
    pub purpose: String,
    pub vietqr: String,
    pub logo: String,
    pub label: String,
    pub msg_id: String,
    pub cli_msg_id: String,
    pub created_at: i64,
    /// Kênh của hội thoại nguồn (`conv_id` rỗng = tự tạo, không thuộc kênh nào).
    pub kind: crate::bridge::AccountKind,
}

impl SavedAccount {
    pub fn from_json(v: &serde_json::Value) -> Self {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let mut a = SavedAccount {
            id: v.get("id").and_then(|x| x.as_i64()).unwrap_or(0),
            conv_id: s("convId"),
            bin: s("bin"),
            bank_name: s("bankName"),
            account: s("account"),
            holder: s("holder"),
            amount: s("amount"),
            purpose: s("purpose"),
            vietqr: s("vietqr"),
            logo: s("logo"),
            label: s("label"),
            msg_id: s("msgId"),
            cli_msg_id: s("cliMsgId"),
            created_at: v.get("createdAt").and_then(|x| x.as_i64()).unwrap_or(0),
            kind: crate::bridge::AccountKind::from_slug(&s("kind")).unwrap_or_default(),
        };
        if a.vietqr.is_empty() && !a.bin.is_empty() {
            a.vietqr = napas_qr(&a.bin, &a.account, &a.amount, &a.purpose);
        }
        a
    }

    /// Tên ngân hàng để hiển thị.
    /// Thông tin chuyển khoản dạng chữ (để dán / gửi cho người khác).
    pub fn share_text(&self) -> String {
        let full = BANKS.iter().find(|(b, _, _)| *b == self.bin).map(|(_, _, f)| *f).unwrap_or("");
        let short = self.bank_label();
        let bank = match (short.is_empty(), full.is_empty() || full == short) {
            (true, _) => self.bank_name.clone(),
            (false, true) => short,
            (false, false) => format!("{short} ({full})"),
        };
        let mut lines = vec![format!("Ngân hàng: {bank}"), format!("Số tài khoản: {}", self.account)];
        if !self.holder.is_empty() {
            lines.push(format!("Chủ tài khoản: {}", self.holder));
        }
        if !self.amount.is_empty() {
            lines.push(format!("Số tiền: {} VND", self.amount));
        }
        if !self.purpose.is_empty() {
            lines.push(format!("Nội dung: {}", self.purpose));
        }
        lines.join("\n")
    }

    pub fn bank_label(&self) -> String {
        let short = short_name(&self.bin);
        if !short.is_empty() {
            short.to_string()
        } else if !self.bank_name.is_empty() {
            self.bank_name.clone()
        } else {
            format!("BIN {}", self.bin)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vietqr() {
        let qr = "00020101021138540010A00000072701240006970436011099629406450208QRIBFTTA53037045802VN80300012com.vng.zalo0110ZABANKCARD63048722";
        let (bin, acc, amount, purpose) = parse_vietqr(qr);
        assert_eq!((bin.as_str(), acc.as_str(), amount.as_str(), purpose.as_str()), ("970436", "9962940645", "", ""));
        assert_eq!(short_name(&bin), "Vietcombank");
    }

    #[test]
    fn parses_html_card() {
        let html = r#"<img src="https://res-zalo.zadn.vn/upload/media/x/970436_LOGO_1.png"/>
            <div style="background:url(https://res-zalo.zadn.vn/upload/media/x/970436_BG_2.png)"></div>
            <div id="vw_card"><div><img><div><p class="a">Ngân hàng Vietcombank</p></div></div>
            <div><div><p>9962940645</p><p>Quét để chuyển khoản nhanh <i18n>Scan</i18n></p></div>
            <div><img src="https://group-qr.zdn.vn/d/1/220/abc/8/1"></div></div></div>
            <a data-click-data="https://bankcard-action.zalo.me?action=transfer&amp;content=00020101021138540010A00000072701240006970436011099629406450208QRIBFTTA53037045802VN&amp;ctxt=x">"#;
        let c = parse_html(html).unwrap();
        assert_eq!(c.bank_name, "Ngân hàng Vietcombank");
        assert_eq!(c.account, "9962940645");
        assert_eq!(c.bin, "970436");
        assert!(c.logo.ends_with("_LOGO_1.png"));
        assert!(c.background.ends_with("_BG_2.png"));
        assert_eq!(c.qr_image, "https://group-qr.zdn.vn/d/1/220/abc/8/1");
    }

    #[test]
    fn builds_napas_qr_matching_zalo() {
        // Chuỗi Zalo kèm tag 80 riêng → so phần CRC bằng chuỗi gốc.
        let zalo = "00020101021138540010A00000072701240006970436011099629406450208QRIBFTTA53037045802VN80300012com.vng.zalo0110ZABANKCARD6304";
        assert_eq!(format!("{:04X}", crc16(zalo)), "8722");
        let qr = napas_qr("970436", "9962940645", "", "");
        assert_eq!(
            qr,
            format!("00020101021138540010A00000072701240006970436011099629406450208QRIBFTTA53037045802VN6304{:04X}",
                crc16("00020101021138540010A00000072701240006970436011099629406450208QRIBFTTA53037045802VN6304"))
        );
        let (bin, acc, amount, purpose) = parse_vietqr(&napas_qr("970422", "0123", "445.000", "Tham quan trải nghiệm"));
        assert_eq!((bin.as_str(), acc.as_str(), amount.as_str(), purpose.as_str()), ("970422", "0123", "445000", "Tham quan trai nghiem"));
    }

    #[test]
    fn parses_lookup_response() {
        let ok = serde_json::json!({"code":"00","desc":"success","data":{"accountNumber":"1","accountName":"NGUYEN VAN A"}});
        assert_eq!(parse_lookup(&ok), HolderLookup::Found("NGUYEN VAN A".into()));
        let bad = serde_json::json!({"code":"401","desc":"Missing API Key"});
        assert_eq!(parse_lookup(&bad), HolderLookup::Failed("Missing API Key".into()));
    }

    #[test]
    fn share_text_lists_bank_account_holder() {
        let a = SavedAccount {
            bin: "970436".into(),
            bank_name: "Ngân hàng Vietcombank".into(),
            account: "9962940645".into(),
            holder: "NGI THI THANH TAM".into(),
            ..Default::default()
        };
        assert_eq!(
            a.share_text(),
            "Ngân hàng: Vietcombank (Ngân hàng TMCP Ngoại thương Việt Nam)\nSố tài khoản: 9962940645\nChủ tài khoản: NGI THI THANH TAM"
        );
    }

    #[test]
    fn finds_holder() {
        let t = "STK: 9962940645\nNgân hàng: VCB\nCTK: NGI THI THANH TAM\nNội dung: x";
        assert_eq!(holder_from_text(t).as_deref(), Some("NGI THI THANH TAM"));
        assert_eq!(holder_from_text("- Chủ tài khoản: Nguyễn Văn A").as_deref(), Some("Nguyễn Văn A"));
        assert_eq!(holder_from_text("không có"), None);
    }
}
