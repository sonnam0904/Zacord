// SPDX-License-Identifier: GPL-3.0-or-later
//
// Sao lưu lên / khôi phục từ Telegram (Tin nhắn đã lưu của tài khoản đang đăng nhập).
//   Sao lưu:   zca-server nén .7z ra thư mục tạm → telecord-server gửi lên → xoá tệp tạm.
//   Khôi phục: telecord-server tải bản .7z mới nhất về thư mục tạm → zca-server gộp vào dữ liệu → xoá tệp tạm.
//
// Chạy ở luồng riêng, không gắn với hộp Cài đặt: đóng hộp thoại thì vẫn chạy tiếp, mở lại thấy tiến độ. Tệp tạm nằm
// trong thư mục dữ liệu (không dùng /tmp: có máy để /tmp trong RAM, bản sao lưu có thể tới 2 GB).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use super::client::{ApiResult, ZcaClient};
use super::types::{jnum, jstr};

/// Giới hạn một tệp của Telegram (tài khoản thường) — khớp `FILE_MAX` ở telecord-server.
const MAX_SIZE: u64 = 2000 << 20;

/// Thư mục tạm, trong thư mục dữ liệu.
pub const WORK_DIR: &str = "telegram-backup";

#[derive(Clone, Default, Debug)]
pub struct Status {
    pub running: bool,
    pub message: String,
    pub error: bool,
    /// 0..=1; None = chưa đo được.
    pub progress: Option<f32>,
}

/// Bản sao lưu tìm thấy trên Telegram.
#[derive(Clone, Debug)]
pub struct Found {
    pub file_id: String,
    pub name: String,
    pub size: u64,
    pub date_ms: i64,
}

static STATUS: Mutex<Option<Status>> = Mutex::new(None);

/// Lượt sao lưu / khôi phục gần nhất; None = chưa có, hoặc đã `clear`.
pub fn status() -> Option<Status> {
    STATUS.lock().unwrap().clone()
}

pub fn running() -> bool {
    status().is_some_and(|s| s.running)
}

/// Bỏ kết quả của lượt đã xong (người dùng bắt đầu việc khác).
pub fn clear() {
    let mut s = STATUS.lock().unwrap();
    if !s.as_ref().is_some_and(|s| s.running) {
        *s = None;
    }
}

fn step(message: impl Into<String>, progress: Option<f32>) {
    *STATUS.lock().unwrap() = Some(Status { running: true, message: message.into(), error: false, progress });
}

/// Bản mới nhất trong Tin nhắn đã lưu; None = chưa có bản nào.
pub fn latest(telegram: &ZcaClient) -> ApiResult<Option<Found>> {
    let v = telegram.get_json("backup/latest")?;
    Ok((v["found"] == true).then(|| Found {
        file_id: jstr(&v, "fileId"),
        name: jstr(&v, "name"),
        size: jnum(&v, "size").max(0) as u64,
        date_ms: jnum(&v, "date"),
    }))
}

pub fn start_backup(zalo: ZcaClient, telegram: ZcaClient, password: Option<String>) {
    spawn("Sao lưu lên Telegram", move || {
        let now = chrono::Local::now();
        let name = file_name(now);
        let file = work_dir(None)?.join(&name);
        let result = (|| {
            step("Đang nén dữ liệu…", None);
            run_archive(&zalo, "export", &file, password.as_deref(), "Đang nén dữ liệu…")?;
            let size = std::fs::metadata(&file).map_err(|e| format!("không đọc được bản sao lưu: {e}"))?.len();
            if size > MAX_SIZE {
                return Err(format!("bản sao lưu nặng {}, Telegram chỉ nhận tệp tới 2 GB. Hãy dùng “Sao lưu (.7z)…” để lưu ra máy", mb(size)));
            }
            let caption = format!("Bản sao lưu Zacord · {}", now.format("%d/%m/%Y %H:%M"));
            let body = serde_json::json!({ "path": file.to_string_lossy(), "name": name, "caption": caption });
            telegram.post_json("backup/upload", body).map_err(|e| e.message)?;
            wait_transfer(&telegram, "Đang gửi lên Telegram")?;
            Ok(format!("Đã sao lưu lên Telegram (Tin nhắn đã lưu): {name} ({})", mb(size)))
        })();
        let _ = std::fs::remove_file(&file);
        result
    });
}

pub fn start_restore(zalo: ZcaClient, telegram: ZcaClient, found: Found, password: Option<String>) {
    spawn("Khôi phục từ Telegram", move || {
        let file = work_dir(Some(&found.name))?.join(&found.name);
        // Còn nguyên bản vừa tải (lần trước nhập sai mật khẩu) → khỏi tải lại.
        if !std::fs::metadata(&file).is_ok_and(|m| m.len() == found.size) {
            step("Đang tải từ Telegram…", None);
            let body = serde_json::json!({ "fileId": found.file_id, "path": file.to_string_lossy() });
            telegram.post_json("backup/download", body).map_err(|e| e.message)?;
            wait_transfer(&telegram, "Đang tải từ Telegram")?;
        }
        step("Đang khôi phục…", None);
        let done = run_archive(&zalo, "import", &file, password.as_deref(), "Đang khôi phục…")?;
        let _ = std::fs::remove_file(&file);
        Ok(format!("{done} (từ {})", found.name))
    });
}

fn spawn(what: &'static str, work: impl FnOnce() -> Result<String, String> + Send + 'static) {
    {
        let mut s = STATUS.lock().unwrap();
        if s.as_ref().is_some_and(|s| s.running) {
            return;
        }
        *s = Some(Status { running: true, message: "Đang chuẩn bị…".into(), ..Default::default() });
    }
    std::thread::spawn(move || {
        let result = work();
        let error = result.is_err();
        let message = result.unwrap_or_else(|e| format!("{what} không thành công: {e}"));
        if error {
            super::lota_mirror::notify_user(message.clone()); // hộp Cài đặt có thể đã đóng
        }
        *STATUS.lock().unwrap() = Some(Status { running: false, message, error, progress: None });
    });
}

/// "zacord-sao-luu-20261230-172005.7z" — cùng tiền tố với bản lưu ra máy; telecord-server tìm theo tiền tố này.
fn file_name(at: chrono::DateTime<chrono::Local>) -> String {
    format!("zacord-sao-luu-{}.7z", at.format("%Y%m%d-%H%M%S"))
}

/// Thư mục tạm riêng của người dùng, đã dọn tệp sót của lượt trước (trừ `keep`).
fn work_dir(keep: Option<&str>) -> Result<PathBuf, String> {
    let dir = crate::server_launch::data_dir().join(WORK_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| format!("không tạo được thư mục tạm: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    clean(&dir, keep);
    Ok(dir)
}

fn clean(dir: &Path, keep: Option<&str>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_str() != keep || keep.is_none() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Nén / giải nén ở zca-server và chờ xong → câu kết quả của nó.
fn run_archive(zalo: &ZcaClient, action: &str, file: &Path, password: Option<&str>, label: &str) -> Result<String, String> {
    zalo.media_library_action(action, &file.to_string_lossy(), password).map_err(|e| e.message)?;
    poll(|| {
        let job = zalo.media_library().map_err(|e| e.message)?["job"].clone();
        if job["running"] == true {
            step(label, fraction(&job));
            return Ok(None);
        }
        let message = jstr(&job, "message");
        if job["kind"] != action {
            return Ok(Some(Err("máy chủ Zacord vừa khởi động lại giữa chừng".into())));
        }
        Ok(Some(if job["error"] == true { Err(message) } else { Ok(message) }))
    })
}

fn wait_transfer(telegram: &ZcaClient, label: &str) -> Result<(), String> {
    poll(|| {
        let t = telegram.get_json("backup/status").map_err(|e| e.message)?;
        let (done, total) = (jnum(&t, "done").max(0) as u64, jnum(&t, "total").max(0) as u64);
        if t["running"] == true {
            step(format!("{label}: {} / {}", mb(done), mb(total)), fraction(&t));
            return Ok(None);
        }
        let error = jstr(&t, "error");
        if !error.is_empty() {
            return Ok(Some(Err(error)));
        }
        // `done` chưa đủ mà không báo lỗi = máy chủ khởi động lại, mất trạng thái.
        Ok(Some(if total > 0 && done >= total { Ok(()) } else { Err("kết nối tới Telegram bị ngắt giữa chừng".into()) }))
    })
}

/// Hỏi `check` mỗi giây tới khi có kết quả; máy chủ không trả lời 30 lần liền thì thôi.
fn poll<T>(mut check: impl FnMut() -> Result<Option<Result<T, String>>, String>) -> Result<T, String> {
    let mut silent = 0;
    loop {
        match check() {
            Ok(Some(result)) => return result,
            Ok(None) => silent = 0,
            Err(e) => {
                silent += 1;
                if silent >= 30 {
                    return Err(e);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn fraction(v: &Value) -> Option<f32> {
    let (done, total) = (jnum(v, "done") as f32, jnum(v, "total") as f32);
    (total > 0.0).then(|| (done / total).clamp(0.0, 1.0))
}

pub fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_carries_backup_time() {
        use chrono::TimeZone;
        let at = chrono::Local.with_ymd_and_hms(2026, 12, 30, 17, 20, 5).single().unwrap();
        assert_eq!(file_name(at), "zacord-sao-luu-20261230-172005.7z");
    }

    #[test]
    fn cleans_leftovers_but_keeps_the_wanted_file() {
        let dir = std::env::temp_dir().join(format!("zacord-tgbk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.7z", "b.7z.part"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        clean(&dir, Some("a.7z"));
        assert!(dir.join("a.7z").exists() && !dir.join("b.7z.part").exists());
        clean(&dir, None);
        assert!(!dir.join("a.7z").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn poll_returns_result_or_error() {
        assert_eq!(poll(|| Ok(Some(Ok(5)))), Ok(5));
        assert_eq!(poll::<()>(|| Ok(Some(Err("hỏng".into())))), Err("hỏng".to_string()));
    }
}
