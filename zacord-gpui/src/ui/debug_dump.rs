// SPDX-License-Identifier: GPL-3.0-or-later
//
// "Debug dump" (Cài đặt → Debug): gộp mọi thứ cần để debug ở máy khác vào MỘT file văn bản `.dump`:
//   1. Thông tin hệ thống (OS, phiên X11/Wayland, desktop, locale…) + phiên bản app.
//   2. Trạng thái server (healthz, phiên đăng nhập) + các tiến trình zca-server đang chạy
//      (phát hiện chạy trùng — hai server tranh nhau một phiên Zalo).
//   3. Cấu hình app (khoá nhạy cảm như cookie / imei / token / API key được che).
//   4. Log zacord-gpui (lần chạy trước + hiện tại) và log zca-server (qua `GET /debug/logs`).

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Map, Value};

use crate::bridge::ZcaClient;
use crate::debug_log;

/// Tối đa mỗi file log app đưa vào dump (lấy phần CUỐI).
const MAX_APP_LOG: u64 = 16 * 1024 * 1024;

fn section(out: &mut String, title: &str) {
    let _ = write!(out, "\n\n==================== {title} ====================\n");
}

fn read_tail(path: &Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return "(không có)\n".to_string() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start > 0 { format!("…(bỏ {start} byte đầu)…\n{text}") } else { text }
}

/// Khoá cấu hình chứa bí mật (hoặc ghi chú riêng tư — không cần cho debug) → che giá trị.
fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    ["cookie", "imei", "token", "secret", "password", "apikey", "api_key", "credential", "client_id", "bank_holders", "zpw", "enk", "note"]
        .iter()
        .any(|s| k.contains(s))
}

fn redact(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if is_secret_key(k) {
                        let len = match v {
                            Value::String(s) => s.chars().count(),
                            other => other.to_string().len(),
                        };
                        Value::String(format!("<đã ẩn, {len} ký tự>"))
                    } else {
                        redact(v)
                    };
                    (k.clone(), v)
                })
                .collect::<Map<_, _>>(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        other => other.clone(),
    }
}

fn os_release() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string()))
        })
        .unwrap_or_else(|| "?".to_string())
}

fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Các tiến trình zca-server / zacord-gpui đang chạy (pid + dòng lệnh) — đọc /proc.
fn processes() -> String {
    let mut out = String::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return out };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|s| s.chars().all(|c| c.is_ascii_digit())) else { continue };
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else { continue };
        let parts: Vec<String> = raw.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
        // So theo TÊN CHƯƠNG TRÌNH (argv[0]), không theo cả dòng lệnh (shell có chứa chữ đó cũng khớp).
        let exe = parts.first().map(|a| a.rsplit('/').next().unwrap_or(a).to_string()).unwrap_or_default();
        if exe == "zca-server" || exe == "zacord-gpui" {
            let cmd = parts.join(" ");
            let _ = writeln!(out, "  pid {pid}: {cmd}");
        }
    }
    if out.is_empty() { "  (không thấy)\n".to_string() } else { out }
}

fn http_get(url: &str) -> String {
    match ureq::get(url).set(crate::bridge::client::API_TOKEN_HEADER, crate::bridge::client::api_token()).timeout(std::time::Duration::from_secs(20)).call() {
        Ok(resp) => resp.into_string().unwrap_or_else(|e| format!("(lỗi đọc: {e})")),
        Err(ureq::Error::Status(code, resp)) => format!("(HTTP {code}) {}", resp.into_string().unwrap_or_default()),
        Err(e) => format!("(không kết nối được: {e})"),
    }
}

/// Dựng toàn bộ nội dung dump (chạy ở luồng nền — có gọi HTTP).
pub fn build(client: &ZcaClient, compositor: &str) -> String {
    let mut out = String::new();
    let now = chrono::Local::now();
    let _ = writeln!(out, "ZACORD DEBUG DUMP");
    let _ = writeln!(out, "Tạo lúc: {}", now.format("%Y-%m-%d %H:%M:%S %z"));
    let _ = writeln!(out, "Ứng dụng: zacord-gpui {} (build {})", crate::version::full(), crate::version::BUILD_DATE);

    section(&mut out, "HỆ THỐNG");
    let _ = writeln!(out, "OS: {} (kernel {}, {})", os_release(), kernel(), std::env::consts::ARCH);
    let _ = writeln!(out, "Hiển thị (gpui): {compositor}");
    for var in [
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "DESKTOP_SESSION",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "LANG",
        "LC_ALL",
        "GDK_SCALE",
        "QT_SCALE_FACTOR",
    ] {
        let _ = writeln!(out, "{var}={}", std::env::var(var).unwrap_or_default());
    }

    section(&mut out, "SERVER");
    let base = client.base_url().to_string();
    let _ = writeln!(out, "Địa chỉ: {base}");
    let _ = writeln!(out, "healthz: {}", http_get(&format!("{base}/healthz")).trim());
    let sid = client.session_id();
    if sid.is_empty() {
        let _ = writeln!(out, "Phiên: (chưa đăng nhập)");
    } else {
        let _ = writeln!(out, "Phiên {sid}: {}", http_get(&format!("{base}/session/{sid}")).trim());
    }
    let _ = writeln!(out, "Tiến trình đang chạy:\n{}", processes());

    section(&mut out, "CẤU HÌNH APP");
    let _ = writeln!(out, "File: {}", crate::settings::path().display());
    let settings = redact(&Value::Object(crate::settings::snapshot()));
    let _ = writeln!(out, "{}", serde_json::to_string_pretty(&settings).unwrap_or_default());

    section(&mut out, "LOG ZACORD-GPUI");
    let current = debug_log::log_path();
    let previous = current.with_extension("log.1");
    for (label, path) in [("LẦN CHẠY TRƯỚC", &previous), ("LẦN CHẠY HIỆN TẠI", &current)] {
        let _ = writeln!(out, "----- zacord-gpui: {label} ({}) -----", path.display());
        out.push_str(&read_tail(path, MAX_APP_LOG));
        out.push('\n');
    }

    section(&mut out, "LOG ZCA-SERVER");
    out.push_str(&http_get(&format!("{base}/debug/logs")));
    out.push('\n');
    out
}

/// Tên file gợi ý: zacord-debug-YYYYmmdd-HHMMSS.dump
pub fn suggested_name() -> String {
    format!("zacord-debug-{}.dump", chrono::Local::now().format("%Y%m%d-%H%M%S"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets() {
        let v = serde_json::json!({"cookie": "abc", "imei": "x", "postmanApiKey": "k", "sidebarWidth": 240, "nested": {"secretKey": "s"}});
        let r = redact(&v);
        assert_eq!(r["cookie"], "<đã ẩn, 3 ký tự>");
        assert!(r["imei"].as_str().unwrap().starts_with("<đã ẩn"));
        assert!(r["postmanApiKey"].as_str().unwrap().starts_with("<đã ẩn"));
        assert!(r["nested"]["secretKey"].as_str().unwrap().starts_with("<đã ẩn"));
        assert_eq!(r["sidebarWidth"], 240);
    }
}
