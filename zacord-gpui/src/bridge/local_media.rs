// SPDX-License-Identifier: GPL-3.0-or-later
//
// Bản lưu trên máy của ảnh / video / file (thư viện do zca-server tự tải về — services::media_library).
// `/messages` gắn `localFile: {path, kind}` cho tin đã có bản lưu; khi nạp tin, mọi URL của tin đó
// (href, thumb, hd — kể cả dạng .jxl→.jpg) được ánh xạ sang file trên máy → ảnh/video vẫn xem được khi
// link Zalo đã hết hạn, và tải nhanh hơn.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

fn map() -> &'static Mutex<HashMap<String, PathBuf>> {
    static M: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Dạng chuẩn của URL để so khớp (bỏ khác biệt .jxl/.jpg).
fn norm(url: &str) -> String {
    crate::ui::images::jxl_to_jpg(url)
}

/// Ghi nhận bản lưu của tin `o` (JSON tin từ server) nếu có.
pub fn register(o: &Value, content: &Value) {
    let Some(path) = o.pointer("/localFile/path").and_then(Value::as_str).filter(|p| !p.is_empty()) else {
        return;
    };
    // content có thể là object hoặc chuỗi JSON.
    let parsed;
    let content = match content {
        Value::String(s) => {
            parsed = serde_json::from_str::<Value>(s).unwrap_or(Value::Null);
            &parsed
        }
        v => v,
    };
    let params: Value = match content.get("params") {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(v) => v.clone(),
        None => Value::Null,
    };
    // Bản lưu là ẢNH ("photo") → mọi URL của tin (cả ảnh thu nhỏ) dùng được file đó. Video / file:
    // file trên máy là .mp4 / tài liệu → CHỈ thay link tải (href); ảnh bìa (`thumb`) vẫn tải từ Zalo,
    // không thì ô video hiện "ảnh lỗi" vì đọc .mp4 như ảnh.
    let is_photo = o.pointer("/localFile/kind").and_then(Value::as_str).is_none_or(|k| k == "photo");
    let urls = if is_photo {
        vec![content.get("href"), content.get("thumb"), params.get("hd"), params.get("rawUrl")]
    } else {
        vec![content.get("href")]
    };
    let Ok(mut m) = map().lock() else { return };
    for url in urls.into_iter().flatten().filter_map(Value::as_str).filter(|u| u.starts_with("http")) {
        m.insert(norm(url), PathBuf::from(path));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn video_thumb_not_mapped_to_mp4() {
        let content = json!({ "href": "https://v.example/vid", "thumb": "https://p.example/vid-thumb.jpg" });
        let o = json!({ "localFile": { "path": "/tmp/zacord-test-video.mp4", "kind": "video" } });
        super::register(&o, &content);
        let m = super::map().lock().unwrap();
        assert!(m.contains_key("https://v.example/vid"));
        assert!(!m.contains_key("https://p.example/vid-thumb.jpg"));
        drop(m);

        let content = json!({ "href": "https://p.example/photo.jpg", "thumb": "https://p.example/photo-small.jpg" });
        let o = json!({ "localFile": { "path": "/tmp/zacord-test-photo.jpg", "kind": "photo" } });
        super::register(&o, &content);
        assert!(super::map().lock().unwrap().contains_key("https://p.example/photo-small.jpg"));
    }
}

/// File trên máy của `url` (nếu thư viện đã có và file còn đó).
pub fn path_for(url: &str) -> Option<PathBuf> {
    let p = map().lock().ok()?.get(&norm(url)).cloned()?;
    p.is_file().then_some(p)
}
