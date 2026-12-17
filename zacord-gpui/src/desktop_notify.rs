// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thông báo ra NGOÀI app cho mỗi bong bóng thông báo mới (tin nhắn / đề cập / lời mời kết bạn):
//   - Âm báo "bubble pop" (mọi lúc, kể cả khi đang dùng Zacord) — cài đặt `notifySound`.
//   - Thông báo của HỆ THỐNG khi Zacord đang chạy nhưng không phải cửa sổ đang dùng (như Telegram) —
//     cài đặt `notifySystem`. Bấm vào thông báo → đưa Zacord lên trước + mở đúng tab Hộp thư đến.
//
// Âm thanh: assets/sounds/bubble-pop.wav (nhúng vào binary, ghi ra thư mục dữ liệu lần đầu dùng — WAV
// để mọi trình phát hệ thống đọc được, kể cả PlaySoundW). Phát bằng: Linux pw-play / paplay / aplay · macOS afplay · Windows PlaySoundW (winmm).
// Thông báo hệ thống: Linux org.freedesktop.Notifications (DBus) · macOS NSUserNotificationCenter ·
// Windows Toast qua PowerShell (AUMID của shortcut Start menu do bộ cài tạo).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

/// Khoá cấu hình (zacord-gpui.json).
pub const KEY_SOUND: &str = "notifySound";
pub const KEY_SYSTEM: &str = "notifySystem";

/// Hai âm báo gần nhau hơn ngần này → bỏ âm sau (tin dồn dập trong nhóm).
const SOUND_GAP: Duration = Duration::from_millis(1200);

static APP_ACTIVE: AtomicBool = AtomicBool::new(true);
static LAST_SOUND: Mutex<Option<Instant>> = Mutex::new(None);
/// Bấm vào thông báo hệ thống → gửi `tag` (do người gọi đặt) về luồng UI.
static CLICKS: OnceLock<(UnboundedSender<String>, Mutex<Option<UnboundedReceiver<String>>>)> = OnceLock::new();

fn clicks() -> &'static (UnboundedSender<String>, Mutex<Option<UnboundedReceiver<String>>>) {
    CLICKS.get_or_init(|| {
        let (tx, rx) = unbounded();
        (tx, Mutex::new(Some(rx)))
    })
}

/// Nhận luồng "đã bấm thông báo" (chỉ lấy được một lần — cửa sổ chính giữ).
pub fn take_click_receiver() -> Option<UnboundedReceiver<String>> {
    clicks().1.lock().unwrap().take()
}

/// Cửa sổ Zacord có đang là cửa sổ được dùng không (cửa sổ chính cập nhật khi đổi focus).
pub fn set_app_active(active: bool) {
    APP_ACTIVE.store(active, Ordering::Relaxed);
}

pub fn app_active() -> bool {
    APP_ACTIVE.load(Ordering::Relaxed)
}

/// Có thông báo mới (đã qua lọc tắt thông báo / hội thoại đang xem): phát âm + (khi app không được dùng)
/// hiện thông báo hệ thống. `tag` được trả lại qua [`take_click_receiver`] khi người dùng bấm vào.
pub fn notify(title: &str, body: &str, tag: &str) {
    if crate::settings::get_bool(KEY_SOUND, true) {
        play_sound();
    }
    if !app_active() && crate::settings::get_bool(KEY_SYSTEM, true) {
        let (title, body, tag) = (title.to_string(), body.to_string(), tag.to_string());
        // Gọi DBus / AppKit / PowerShell có thể chậm → không chặn UI (macOS: AppKit an toàn cho
        // NSUserNotificationCenter từ luồng phụ).
        std::thread::spawn(move || {
            if let Err(e) = system::show(&title, &body, &tag) {
                log::debug!("thông báo hệ thống lỗi: {e}");
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Âm thanh
// ---------------------------------------------------------------------------------------------

/// Phát âm báo (không chặn; bỏ qua nếu vừa phát).
pub fn play_sound() {
    {
        let mut last = LAST_SOUND.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < SOUND_GAP) {
            return;
        }
        *last = Some(Instant::now());
    }
    let Some(path) = sound_file() else { return };
    std::thread::spawn(move || {
        if !sound::play(&path) {
            log::debug!("không phát được âm báo ({})", path.display());
        }
    });
}

/// Âm báo mặc định: "Bubble pop" (mono 16-bit 44,1 kHz, đã cắt khoảng lặng, ~0,43 giây).
const SOUND_WAV: &[u8] = include_bytes!("../assets/sounds/bubble-pop.wav");

/// File WAV âm báo (ghi ra lần đầu). Đổi tên file khi đổi âm → bản cũ không bị dùng lại.
fn sound_file() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = crate::server_launch::data_dir();
        let path = dir.join("notify-bubble-pop.wav");
        if std::fs::metadata(&path).map(|m| m.len() != SOUND_WAV.len() as u64).unwrap_or(true) {
            std::fs::create_dir_all(&dir).ok()?;
            std::fs::write(&path, SOUND_WAV).ok()?;
        }
        let _ = std::fs::remove_file(dir.join("notify-v1.wav")); // âm "ting" cũ
        Some(path)
    })
    .clone()
}

#[cfg(target_os = "linux")]
mod sound {
    use std::path::Path;
    use std::process::{Command, Stdio};

    pub fn play(path: &Path) -> bool {
        // PipeWire → PulseAudio → ALSA.
        for (cmd, args) in [("pw-play", &[][..]), ("paplay", &[][..]), ("aplay", &["-q"][..])] {
            let status = Command::new(cmd)
                .args(args)
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) {
                return true;
            }
        }
        false
    }
}

#[cfg(target_os = "macos")]
mod sound {
    use std::path::Path;
    use std::process::{Command, Stdio};

    pub fn play(path: &Path) -> bool {
        Command::new("/usr/bin/afplay")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

#[cfg(windows)]
mod sound {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn PlaySoundW(sound: *const u16, module: *mut core::ffi::c_void, flags: u32) -> i32;
    }
    const SND_SYNC: u32 = 0x0000;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_FILENAME: u32 = 0x0002_0000;

    pub fn play(path: &Path) -> bool {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // Luồng riêng (notify() đã spawn) → phát đồng bộ cho chắc file còn đọc được.
        unsafe { PlaySoundW(wide.as_ptr(), std::ptr::null_mut(), SND_FILENAME | SND_NODEFAULT | SND_SYNC) != 0 }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod sound {
    pub fn play(_: &std::path::Path) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------------------------
// Thông báo hệ thống
// ---------------------------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod system {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    use zbus::blocking::Connection;
    use zbus::zvariant::Value;

    const DEST: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";

    /// Một kết nối session bus dùng chung + id thông báo → tag (để biết bấm vào cái nào).
    struct State {
        conn: Connection,
        tags: Mutex<HashMap<u32, String>>,
    }

    fn state() -> Option<&'static State> {
        static S: OnceLock<Option<State>> = OnceLock::new();
        S.get_or_init(|| {
            let conn = Connection::session().ok()?;
            let listen = conn.clone();
            // Nghe ActionInvoked (bấm vào thông báo) trên luồng riêng.
            std::thread::Builder::new()
                .name("notify-actions".into())
                .spawn(move || listen_actions(listen))
                .ok()?;
            Some(State { conn, tags: Mutex::new(HashMap::new()) })
        })
        .as_ref()
    }

    fn listen_actions(conn: Connection) {
        let Ok(proxy) = zbus::blocking::Proxy::new(&conn, DEST, PATH, DEST) else { return };
        let Ok(signals) = proxy.receive_signal("ActionInvoked") else { return };
        for msg in signals {
            let Ok((id, _action)) = msg.body().deserialize::<(u32, String)>() else { continue };
            let tag = state().and_then(|s| s.tags.lock().unwrap().remove(&id));
            if let Some(tag) = tag {
                let _ = super::clicks().0.unbounded_send(tag);
            }
        }
    }

    pub fn show(title: &str, body: &str, tag: &str) -> anyhow::Result<()> {
        let s = state().ok_or_else(|| anyhow::anyhow!("không có session bus"))?;
        let mut hints: HashMap<&str, Value> = HashMap::new();
        // desktop-entry: GNOME/KDE lấy tên + icon app từ zacord.desktop; âm thanh do Zacord tự phát.
        hints.insert("desktop-entry", Value::from("zacord"));
        hints.insert("category", Value::from("im.received"));
        hints.insert("suppress-sound", Value::from(true));
        hints.insert("urgency", Value::U8(1));
        let actions = vec!["default", "Mở"];
        let reply = s.conn.call_method(
            Some(DEST),
            PATH,
            Some(DEST),
            "Notify",
            &("Zacord", 0u32, "zacord", title, escape(body), actions, hints, -1i32),
        )?;
        let id: u32 = reply.body().deserialize()?;
        let mut tags = s.tags.lock().unwrap();
        if tags.len() > 200 {
            tags.clear();
        }
        tags.insert(id, tag.to_string());
        Ok(())
    }

    /// Body hỗ trợ markup kiểu HTML ở nhiều server thông báo → thoát ký tự đặc biệt.
    fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }
}

#[cfg(target_os = "macos")]
#[allow(unexpected_cfgs)] // macro msg_send! của objc 0.2 kiểm tra cfg cũ `cargo-clippy`
mod system {
    use objc::runtime::Object;
    use objc::{class, msg_send, sel, sel_impl};

    fn ns_string(s: &str) -> *mut Object {
        let c = std::ffi::CString::new(s.replace('\0', "")).unwrap_or_default();
        unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] }
    }

    /// NSUserNotificationCenter: hiện banner dưới tên + icon của Zacord.app (bundle vn.zacord.app);
    /// bấm vào → macOS tự đưa Zacord lên trước. Chỉ hoạt động khi chạy từ bundle .app.
    pub fn show(title: &str, body: &str, _tag: &str) -> anyhow::Result<()> {
        unsafe {
            let center: *mut Object = msg_send![class!(NSUserNotificationCenter), defaultUserNotificationCenter];
            if center.is_null() {
                anyhow::bail!("không có NSUserNotificationCenter (không chạy từ Zacord.app?)");
            }
            let n: *mut Object = msg_send![class!(NSUserNotification), new];
            let _: () = msg_send![n, setTitle: ns_string(title)];
            let _: () = msg_send![n, setInformativeText: ns_string(body)];
            let _: () = msg_send![center, deliverNotification: n];
            let _: () = msg_send![n, release];
        }
        Ok(())
    }
}

#[cfg(windows)]
mod system {
    use base64::Engine;
    use std::process::Command;

    /// AUMID gán cho shortcut Start menu trong packaging/windows/zacord.iss — toast hiện tên + icon Zacord.
    const AUMID: &str = "Zacord.Zacord";
    /// Bản portable (không có shortcut mang AUMID) → mượn AUMID của PowerShell để toast vẫn hiện.
    const AUMID_FALLBACK: &str = r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";

    fn installed() -> bool {
        std::env::var_os("APPDATA").is_some_and(|d| {
            std::path::Path::new(&d).join(r"Microsoft\Windows\Start Menu\Programs\Zacord.lnk").exists()
        })
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
    }

    pub fn show(title: &str, body: &str, _tag: &str) -> anyhow::Result<()> {
        let aumid = if installed() { AUMID } else { AUMID_FALLBACK };
        let xml = format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual>\
             <audio silent=\"true\"/></toast>",
            xml_escape(title),
            xml_escape(body)
        );
        let script = format!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;\
             [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;\
             $x = New-Object Windows.Data.Xml.Dom.XmlDocument; $x.LoadXml('{}');\
             [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{}').Show([Windows.UI.Notifications.ToastNotification]::new($x))",
            xml.replace('\'', "''"),
            aumid.replace('\'', "''"),
        );
        // -EncodedCommand (UTF-16LE base64) → không phải lo thoát dấu nháy / ký tự tiếng Việt.
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-EncodedCommand", &encoded]);
        crate::platform::no_console(&mut cmd);
        let status = cmd.status()?;
        anyhow::ensure!(status.success(), "powershell thoát mã {status}");
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod system {
    pub fn show(_: &str, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundled_sound_is_valid_wav() {
        let w = super::SOUND_WAV;
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        let data_len = u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize;
        assert_eq!(w.len(), 44 + data_len);
        assert!(data_len > 10_000);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod live_tests {
    /// Chạy tay: `cargo test desktop_notify::live -- --ignored` → nghe "bubble pop" + thấy thông báo hệ thống.
    #[test]
    #[ignore]
    fn live_sound_and_system_notification() {
        let path = super::sound_file().expect("tạo file âm báo");
        assert!(super::sound::play(&path), "không phát được âm báo");
        super::system::show("Toản", "Kiểm tra thông báo Zacord <b>&</b> âm báo", "unread").expect("Notify");
    }
}
