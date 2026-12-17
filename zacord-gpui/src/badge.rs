// SPDX-License-Identifier: GPL-3.0-or-later
//
// Số đếm trên icon ứng dụng ở dock / taskbar = số trên nút Hộp thư đến (`InboxCounts::badge`).
//
// Linux: chuẩn Unity LauncherEntry — phát signal DBus `com.canonical.Unity.LauncherEntry.Update`
// ("application://zacord.desktop", {count, count-visible}) trên session bus. Được hỗ trợ bởi Ubuntu
// Dock / Dash to Dock, KDE Plasma (task manager), Plank, Latte, COSMIC… Dash mặc định của GNOME
// không vẽ badge. Dock giữ số theo tên bus của người gửi → giữ MỘT kết nối suốt đời app (luồng nền),
// thoát app thì dock tự xoá badge.
// macOS: `NSApp.dockTile.badgeLabel` (số đỏ trên icon Dock như Mail/Slack) — gọi trực tiếp trên luồng
// UI (set() được gọi lúc vẽ, vốn ở main thread như AppKit yêu cầu).
// Windows: chưa hỗ trợ (no-op).

#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};

/// Tên file .desktop đã cài (packaging/zacord.desktop → /usr/share/applications/zacord.desktop).
#[cfg(target_os = "linux")]
const APP_URI: &str = "application://zacord.desktop";

static TX: OnceLock<Mutex<Option<Sender<i64>>>> = OnceLock::new();
static LAST: Mutex<Option<i64>> = Mutex::new(None);

/// Đặt số đếm (0 = ẩn badge). Gọi thoải mái mỗi lần vẽ: chỉ gửi khi số đổi, không chặn UI.
pub fn set(count: usize) {
    let count = count as i64;
    {
        let mut last = LAST.lock().unwrap();
        if *last == Some(count) {
            return;
        }
        *last = Some(count);
    }
    #[cfg(target_os = "macos")]
    {
        mac::set_dock_badge(count);
        return;
    }
    #[allow(unreachable_code)]
    let tx = TX.get_or_init(|| Mutex::new(spawn()));
    if let Some(tx) = tx.lock().unwrap().as_ref() {
        let _ = tx.send(count);
    }
}

#[cfg(target_os = "linux")]
fn spawn() -> Option<Sender<i64>> {
    let (tx, rx) = mpsc::channel::<i64>();
    std::thread::Builder::new()
        .name("dock-badge".into())
        .spawn(move || {
            let conn = match zbus::blocking::Connection::session() {
                Ok(c) => c,
                Err(e) => {
                    log::debug!("badge: không mở được session bus: {e}");
                    return;
                }
            };
            for count in rx {
                if let Err(e) = emit(&conn, count) {
                    log::debug!("badge: gửi LauncherEntry lỗi: {e}");
                }
            }
        })
        .ok()?;
    Some(tx)
}

#[cfg(target_os = "linux")]
fn emit(conn: &zbus::blocking::Connection, count: i64) -> zbus::Result<()> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;
    let mut props: HashMap<&str, Value> = HashMap::new();
    props.insert("count", Value::I64(count));
    props.insert("count-visible", Value::Bool(count > 0));
    conn.emit_signal(
        None::<&str>,
        "/com/zacord/LauncherEntry",
        "com.canonical.Unity.LauncherEntry",
        "Update",
        &(APP_URI, props),
    )
}

#[cfg(not(target_os = "linux"))]
fn spawn() -> Option<Sender<i64>> {
    None
}

#[cfg(target_os = "macos")]
#[allow(unexpected_cfgs)] // macro msg_send! của objc 0.2 kiểm tra cfg cũ `cargo-clippy`
mod mac {
    use objc::runtime::Object;
    use objc::{class, msg_send, sel, sel_impl};

    /// `[[NSApp dockTile] setBadgeLabel:@"N"]`; 0 → nil (ẩn badge). Hơn 99 hiện "99+" như nút hộp thư.
    pub fn set_dock_badge(count: i64) {
        let label = if count > 99 { "99+".to_string() } else { count.to_string() };
        let label = std::ffi::CString::new(label).unwrap_or_default();
        unsafe {
            let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
            if app.is_null() {
                return;
            }
            let tile: *mut Object = msg_send![app, dockTile];
            if tile.is_null() {
                return;
            }
            let text: *mut Object = if count > 0 {
                msg_send![class!(NSString), stringWithUTF8String: label.as_ptr()]
            } else {
                std::ptr::null_mut()
            };
            let _: () = msg_send![tile, setBadgeLabel: text];
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// Chạy tay (cần session bus): `cargo test badge -- --ignored` + `dbus-monitor --session
    /// "interface='com.canonical.Unity.LauncherEntry'"` → thấy Update count=7 rồi count=0.
    #[test]
    #[ignore]
    fn emits_launcher_entry() {
        super::set(7);
        super::set(7); // trùng → không gửi lại
        std::thread::sleep(std::time::Duration::from_millis(300));
        super::set(0);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
