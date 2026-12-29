// ui/forward.rs — chuyển tiếp một / nhiều tin tới nhiều hội thoại (phần gửi, không dính giao diện).
//   - Lotus Chat / Telegram: máy chủ tự chép các tin gốc theo id, một lệnh cho mỗi nơi nhận.
//   - Zalo: gửi lần lượt từng tin (chữ → mforward, ảnh / tệp → gửi lại từ URL, sticker → gửi sticker).
use serde_json::json;

use crate::bridge::{ThreadType, ZcaClient};
use crate::ui::message_dialogs::PickItem;

/// Số tin chuyển tiếp tối đa một lượt (Telegram nhận tối đa 100 id mỗi lệnh).
pub const MAX_FORWARD: usize = 100;

/// Thứ tự gửi = thứ tự trong hội thoại: (giờ gửi, id dạng số, id).
pub type SelectKey = (i64, i64, String);

/// Một tin sẽ chuyển tiếp. Album ảnh = một mục, nhiều id / nhiều tệp.
#[derive(Clone, Debug, Default)]
pub struct ForwardItem {
    pub ids: Vec<String>,
    pub ts: i64,
    /// Chữ của tin ("" = tin không có chữ). Lotus: chỉ dùng khi máy chủ không nhận lệnh chuyển tiếp.
    pub text: String,
    /// Ảnh / video / tệp cần gửi lại: (url, tên gốc).
    pub files: Vec<(String, String)>,
    /// Sticker Zalo: (id, bộ, loại).
    pub sticker: Option<(String, String, String)>,
}

/// Gửi `items` tới từng nơi trong `targets` → (nơi gửi đủ, nơi có lỗi kèm lý do).
pub fn send_all(client: &ZcaClient, from: &str, items: &[ForwardItem], targets: &[PickItem]) -> (Vec<String>, Vec<String>) {
    // Lỗi của từng nơi nhận, cùng thứ tự với `targets`.
    let mut errors: Vec<Vec<String>> = vec![Vec::new(); targets.len()];
    if client.is_mtproto() {
        let messages: Vec<_> = items
            .iter()
            .flat_map(|i| i.ids.iter().enumerate().map(|(n, id)| json!({ "msgId": id, "text": if n == 0 { i.text.as_str() } else { "" } })))
            .collect();
        for (t, errs) in targets.iter().zip(&mut errors) {
            for part in messages.chunks(MAX_FORWARD) {
                if let Err(e) = client.forward_original(&t.id, t.ty, from, part) {
                    errs.push(reason(&e.message));
                }
            }
        }
    } else {
        for item in items {
            send_zalo(client, item, targets, &mut errors);
        }
    }
    let (mut ok, mut failed) = (Vec::new(), Vec::new());
    for (t, errs) in targets.iter().zip(errors) {
        match errs.first() {
            None => ok.push(t.label.clone()),
            Some(e) if errs.len() > 1 => failed.push(format!("{} ({} lỗi, đầu tiên: {e})", t.label, errs.len())),
            Some(e) => failed.push(format!("{} ({e})", t.label)),
        }
    }
    (ok, failed)
}

fn send_zalo(client: &ZcaClient, item: &ForwardItem, targets: &[PickItem], errors: &mut [Vec<String>]) {
    for (t, errs) in targets.iter().zip(errors.iter_mut()) {
        let res = if let Some((id, cate, kind)) = &item.sticker {
            client.send_sticker(&t.id, t.ty, id, cate, kind)
        } else if !item.files.is_empty() {
            client.send_named_attachments(&t.id, t.ty, &item.files)
        } else {
            continue;
        };
        if let Err(e) = res {
            errs.push(reason(&e.message));
        }
    }
    if item.text.is_empty() {
        return;
    }
    // reference → đánh dấu tin nguồn (Zalo hiển thị nhãn "đã chuyển tiếp").
    let reference = match item.ids.first() {
        Some(id) => json!({ "id": id, "ts": item.ts, "logSrcType": 1, "fwLvl": 1 }),
        None => serde_json::Value::Null,
    };
    // Một lệnh cho mọi người nhận, một lệnh cho mọi nhóm.
    for ty in [ThreadType::User, ThreadType::Group] {
        let ids: Vec<String> = targets.iter().filter(|t| t.ty == ty).map(|t| t.id.clone()).collect();
        if ids.is_empty() {
            continue;
        }
        if let Err(e) = client.forward_message(&ids, ty, &item.text, &reference) {
            for (_, errs) in targets.iter().zip(errors.iter_mut()).filter(|(t, _)| t.ty == ty) {
                errs.push(reason(&e.message));
            }
        }
    }
}

fn reason(message: &str) -> String {
    if message.contains("FORWARDS_RESTRICTED") {
        return "hội thoại gốc không cho chuyển tiếp".into();
    }
    message.to_string()
}

/// Câu báo kết quả, vd "Đã chuyển tiếp 3 tin tới A, B".
pub fn result_text(count: usize, ok: &[String], failed: &[String]) -> String {
    let what = if count > 1 { format!("{count} tin ") } else { String::new() };
    let done = (!ok.is_empty()).then(|| format!("Đã chuyển tiếp {what}tới {}", ok.join(", ")));
    let not = (!failed.is_empty()).then(|| format!("Chưa chuyển tiếp đủ tới {}", failed.join("; ")));
    done.into_iter().chain(not).collect::<Vec<_>>().join(". ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_each_target() {
        assert_eq!(result_text(1, &["A".into(), "B".into()], &[]), "Đã chuyển tiếp tới A, B");
        assert_eq!(result_text(3, &["A".into()], &["C (lỗi)".into()]), "Đã chuyển tiếp 3 tin tới A. Chưa chuyển tiếp đủ tới C (lỗi)");
        assert_eq!(reason("Telegram: CHAT_FORWARDS_RESTRICTED"), "hội thoại gốc không cho chuyển tiếp");
    }

    #[test]
    fn keys_sort_like_the_chat() {
        let mut keys: Vec<SelectKey> = vec![(5, 10, "10".into()), (5, 9, "9".into()), (4, 99, "99".into())];
        keys.sort();
        assert_eq!(keys.iter().map(|k| k.1).collect::<Vec<_>>(), [99, 9, 10]);
    }
}
