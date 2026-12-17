// SPDX-License-Identifier: GPL-3.0-or-later
//
// Cấu hình bền của app (thay cho QSettings("Zacord","Zacord") của bản Qt): một file JSON phẳng tại
// ~/.config/Zacord/zacord-gpui.json. Lần chạy đầu, nếu chưa có file thì NHẬP các khoá đăng nhập từ
// bản Qt (~/.config/Zacord/Zacord.conf) để khỏi phải quét QR lại.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Zacord")
}

fn file_path() -> PathBuf {
    config_dir().join("zacord-gpui.json")
}

/// Đọc các khoá đăng nhập từ file INI của bản Qt (chỉ những khoá vô hướng cần thiết).
fn import_from_qt() -> Map<String, Value> {
    let mut out = Map::new();
    let Ok(text) = std::fs::read_to_string(config_dir().join("Zacord.conf")) else {
        return out;
    };
    for line in text.lines() {
        let Some((key, val)) = line.split_once('=') else { continue };
        let (key, val) = (key.trim(), val.trim().trim_matches('"'));
        match key {
            "sessionId" if !val.is_empty() => {
                out.insert(key.into(), Value::String(val.into()));
            }
            "baselined" | "initialSynced" | "infoPanelOpen" => {
                out.insert(key.into(), Value::Bool(val == "true"));
            }
            _ => {}
        }
    }
    out
}

fn store() -> &'static Mutex<Map<String, Value>> {
    static STORE: OnceLock<Mutex<Map<String, Value>>> = OnceLock::new();
    STORE.get_or_init(|| {
        let map = match std::fs::read_to_string(file_path()) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            },
            Err(_) => import_from_qt(),
        };
        Mutex::new(map)
    })
}

fn save(map: &Map<String, Value>) {
    let path = file_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(map) {
        let _ = std::fs::write(path, text);
    }
}

/// Toàn bộ cấu hình (bản sao) — dùng cho file debug dump (đã che khoá nhạy cảm ở nơi gọi).
pub fn snapshot() -> Map<String, Value> {
    store().lock().unwrap().clone()
}

/// Đường dẫn file cấu hình (ghi vào debug dump).
pub fn path() -> PathBuf {
    file_path()
}

pub fn get(key: &str) -> Option<Value> {
    store().lock().unwrap().get(key).cloned()
}

pub fn set(key: &str, value: Value) {
    let mut map = store().lock().unwrap();
    if map.get(key) == Some(&value) {
        return;
    }
    map.insert(key.to_string(), value);
    save(&map);
}

pub fn get_str(key: &str) -> String {
    get(key).and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

pub fn get_bool(key: &str, default: bool) -> bool {
    get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

pub fn get_f32(key: &str, default: f32) -> f32 {
    get(key).and_then(|v| v.as_f64()).map(|f| f as f32).unwrap_or(default)
}

pub fn get_string_list(key: &str) -> Vec<String> {
    get(key)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

pub fn set_string_list(key: &str, list: impl IntoIterator<Item = String>) {
    set(key, Value::Array(list.into_iter().map(Value::String).collect()));
}
