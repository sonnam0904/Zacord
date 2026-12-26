// SPDX-License-Identifier: GPL-3.0-or-later
//
// Lịch hẹn của Telegram chỉ nằm trong Lịch của Zacord (Telegram không tự nhắc). Đã đăng nhập Lotus Chat → nhờ thêm
// Lota (trợ lý nhắc lịch của Lotus) nhắc đúng giờ, và báo lại mỗi khi lịch hẹn bị sửa / xoá.
//
// ZcaClient gọi vào đây sau khi telecord-server lưu xong, nên mọi chỗ tạo / sửa / xoá (menu tin nhắn, Lịch, Hộp thư
// đến) đều được báo dù hộp thoại đã đóng. Một luồng xử lý lần lượt: sửa / xoá không bao giờ tới Lota trước lệnh tạo.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use serde_json::{Value, json};

use super::client::{ApiResult, ZcaClient};
use super::types::jstr;

enum Job {
    Create { id: String, title: String, start: i64, repeat: i32 },
    Edit { id: String, title: String, start: i64, repeat: i32 },
    Delete { id: String },
}

/// Client Lotus Chat đang đăng nhập (None = chưa đăng nhập → không nhờ Lota).
static LOTUS: Mutex<Option<ZcaClient>> = Mutex::new(None);

pub fn set_lotus(client: Option<ZcaClient>) {
    *LOTUS.lock().unwrap() = client;
}

type Reports = (UnboundedSender<String>, Mutex<Option<UnboundedReceiver<String>>>);

fn reports() -> &'static Reports {
    static R: OnceLock<Reports> = OnceLock::new();
    R.get_or_init(|| {
        let (tx, rx) = unbounded();
        (tx, Mutex::new(Some(rx)))
    })
}

/// Các câu báo lỗi cho người dùng (cửa sổ chính nhận một lần, hiện dạng thông báo nhỏ).
pub fn take_report_receiver() -> Option<UnboundedReceiver<String>> {
    reports().1.lock().unwrap().take()
}

/// Đưa một câu báo cho người dùng (hiện dạng thông báo nhỏ khi cửa sổ chính sẵn sàng).
pub fn notify_user(note: String) {
    let _ = reports().0.unbounded_send(note);
}

/// Id bản ghi ở locord-server: tiền tố "tg-" để nó không hiện lần hai trong Lịch.
fn mirror_id(id: &str) -> String {
    format!("tg-{id}")
}

/// Nội dung gửi Lota: kèm nguồn để lúc nhắc biết là việc của hội thoại Telegram nào. Đổi ngoặc kép thành ngoặc đơn
/// (câu lệnh gửi Lota bọc nội dung trong ngoặc kép).
fn lota_title(title: &str, thread: &str) -> String {
    let clean = |s: &str| s.replace('"', "'").split_whitespace().collect::<Vec<_>>().join(" ");
    let (title, thread) = (clean(title), clean(thread));
    if thread.is_empty() { format!("{title} (từ Telegram)") } else { format!("{title} (từ Telegram: {thread})") }
}

fn create(lotus: &ZcaClient, id: &str, title: &str, start: i64, repeat: i32) -> ApiResult<Value> {
    lotus.post_json("reminder", json!({ "mirrorId": mirror_id(id), "title": title, "startTime": start, "repeat": repeat }))
}

fn run(lotus: &ZcaClient, job: &Job) -> Result<(), String> {
    match job {
        Job::Create { id, title, start, repeat } => create(lotus, id, title, *start, *repeat)
            .map(|_| ())
            .map_err(|e| format!("Đã lưu vào Lịch, nhưng chưa nhờ được Lota nhắc: {}", e.message)),
        Job::Edit { id, title, start, repeat } => {
            let body = json!({ "topicId": mirror_id(id), "title": title, "startTime": start, "repeat": repeat });
            let result = match lotus.send_json_verb("PUT", "reminder", body) {
                // Lota chưa biết lịch hẹn này (tạo lúc chưa đăng nhập Lotus) → nhờ mới.
                Err(e) if e.status == 404 => create(lotus, id, title, *start, *repeat),
                r => r,
            };
            result.map(|_| ()).map_err(|e| format!("Đã sửa trong Lịch, nhưng Lota có thể vẫn nhắc theo giờ cũ: {}", e.message))
        }
        Job::Delete { id } => match lotus.send_json_verb("DELETE", "reminder", json!({ "reminderId": mirror_id(id) })) {
            Err(e) if e.status != 404 => Err(format!("Đã xoá khỏi Lịch, nhưng Lota có thể vẫn nhắc: {}", e.message)),
            _ => Ok(()),
        },
    }
}

fn push(job: Job) {
    static QUEUE: OnceLock<Sender<Job>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::spawn(move || {
            for job in rx {
                let Some(lotus) = LOTUS.lock().unwrap().clone() else { continue };
                if let Err(note) = run(&lotus, &job) {
                    log::warn!("{note}");
                    let _ = reports().0.unbounded_send(note);
                }
            }
        });
        tx
    });
    let _ = queue.send(job);
}

/// `saved` = câu trả lời của telecord-server: {data: {reminderId, threadName}}.
fn saved_of(saved: &Value) -> Option<(String, String)> {
    let data = saved.get("data")?;
    let id = jstr(data, "reminderId");
    (!id.is_empty()).then(|| (id, jstr(data, "threadName")))
}

pub fn created(saved: &Value, title: &str, start: i64, repeat: i32) {
    if let Some((id, thread)) = saved_of(saved) {
        push(Job::Create { id, title: lota_title(title, &thread), start, repeat });
    }
}

pub fn edited(saved: &Value, title: &str, start: i64, repeat: i32) {
    if let Some((id, thread)) = saved_of(saved) {
        push(Job::Edit { id, title: lota_title(title, &thread), start, repeat });
    }
}

pub fn deleted(id: &str) {
    push(Job::Delete { id: id.to_string() });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lota_title_names_the_telegram_chat() {
        assert_eq!(lota_title("Gọi lại  khách", "An (Nhóm Kinh doanh)"), "Gọi lại khách (từ Telegram: An (Nhóm Kinh doanh))");
        assert_eq!(lota_title("Đặt lịch hẹn cho tin \"ok\"", ""), "Đặt lịch hẹn cho tin 'ok' (từ Telegram)");
    }

    #[test]
    fn reads_server_reply() {
        let v = json!({ "ok": true, "data": { "reminderId": "12", "threadName": "Tuấn" } });
        assert_eq!(saved_of(&v), Some(("12".into(), "Tuấn".into())));
        assert_eq!(saved_of(&json!({ "ok": true })), None);
    }
}
