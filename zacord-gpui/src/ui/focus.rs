// SPDX-License-Identifier: GPL-3.0-or-later
//
// Đưa cửa sổ ứng dụng vừa mở (trình duyệt khi bấm link, app chọn ở "Mở bằng…") LÊN TRƯỚC.
//
// GNOME/Mutter chặn "cướp focus": cửa sổ do tiến trình khác mở (hoặc tab mới trong trình duyệt đang
// chạy) không tự nổi lên → người dùng không biết link đã mở. Cách làm (X11): chụp danh sách cửa sổ
// trước khi mở → sau khi mở, dò cửa sổ của đúng ứng dụng đó (khớp WM_CLASS với gợi ý lấy từ file
// .desktop) — ưu tiên cửa sổ MỚI xuất hiện, không có thì cửa sổ cũ trên cùng của app (trình duyệt mở
// tab mới) — rồi gửi `_NET_ACTIVE_WINDOW` với nguồn = pager (2), loại yêu cầu WM luôn chấp nhận
// (như `xdotool windowactivate`).
//
// Wayland: dùng giao thức xdg-activation — app đang focus (Zacord) xin compositor một token rồi chuyển
// cho app được mở qua `XDG_ACTIVATION_TOKEN`; app đó dùng token để tự kích hoạt cửa sổ.
//   - Link: `cx.open_url` của GPUI đã tự làm việc này (portal OpenURI / xdg-open kèm token).
//   - "Mở bằng <app>": GPUI không cho lấy token cho lệnh tuỳ ý → "cầu nối" qua scheme riêng
//     `zacord-launch:<id>`: Zacord đăng ký chính mình làm handler (file .desktop ẩn), mở URI đó bằng
//     `cx.open_url` (GPUI xin token) → tiến trình `zacord-gpui --zacord-launch <uri>` nhận token trong
//     môi trường, đọc yêu cầu (app + file) từ file 0600 dùng-một-lần trong $XDG_RUNTIME_DIR theo `<id>`
//     ngẫu nhiên 128-bit, rồi chạy `gio launch` (kế thừa token) → app đích nổi lên. URI KHÔNG mang
//     đường dẫn nên trang web/app khác gọi `zacord-launch:` cũng không chạy được gì.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::App;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, Window};
use x11rb::rust_connection::RustConnection;

struct X {
    conn: RustConnection,
    root: Window,
    client_list: u32,
    stacking: u32,
    active: u32,
}

fn connect() -> Option<X> {
    if std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok().map(|r| r.atom);
    let client_list = atom("_NET_CLIENT_LIST")?;
    let stacking = atom("_NET_CLIENT_LIST_STACKING")?;
    let active = atom("_NET_ACTIVE_WINDOW")?;
    Some(X { conn, root, client_list, stacking, active })
}

impl X {
    fn windows(&self, prop: u32) -> Vec<Window> {
        self.conn
            .get_property(false, self.root, prop, AtomEnum::WINDOW, 0, 8192)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// WM_CLASS (instance, class) viết thường.
    fn wm_class(&self, w: Window) -> Vec<String> {
        self.conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| {
                r.value
                    .split(|b| *b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).to_lowercase())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn matches(&self, w: Window, hints: &[String]) -> bool {
        let classes = self.wm_class(w);
        classes.iter().any(|c| {
            hints.iter().any(|h| c == h || (h.len() >= 4 && (c.contains(h.as_str()) || h.contains(c.as_str()))))
        })
    }

    fn activate(&self, w: Window) {
        // data: [nguồn = 2 (pager), timestamp = 0 (CurrentTime), cửa sổ đang active của mình = 0]
        let event = ClientMessageEvent::new(32, w, self.active, [2u32, 0, 0, 0, 0]);
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = self.conn.flush();
    }
}

/// Gợi ý WM_CLASS cho một ứng dụng từ file .desktop: StartupWMClass, tên file (bỏ .desktop, tách theo
/// `_` cho bản snap "firefox_firefox"), tên lệnh trong Exec ("/snap/bin/firefox" → "firefox").
pub fn hints_from_desktop(desktop: &Path) -> Vec<String> {
    let mut hints = Vec::new();
    let stem = desktop.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !stem.is_empty() {
        hints.push(stem.clone());
        hints.extend(stem.split(['_', '.']).filter(|p| p.len() >= 4).map(str::to_string));
    }
    if let Ok(text) = std::fs::read_to_string(desktop) {
        let mut in_entry = false;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            if !in_entry {
                continue;
            }
            match k.trim() {
                "StartupWMClass" => hints.push(v.trim().to_lowercase()),
                "Exec" => {
                    // Bỏ "env VAR=…" ở đầu; lấy tên file của lệnh.
                    let cmd = v.split_whitespace().find(|t| *t != "env" && !t.contains('='));
                    if let Some(name) = cmd.and_then(|c| Path::new(c).file_name()) {
                        hints.push(name.to_string_lossy().to_lowercase());
                    }
                }
                _ => {}
            }
        }
    }
    hints.retain(|h| !h.is_empty());
    hints.sort();
    hints.dedup();
    hints
}

/// Gợi ý cho trình duyệt mặc định (mở link http/https).
pub fn default_browser_hints() -> Vec<String> {
    let out = std::process::Command::new("gio")
        .args(["mime", "x-scheme-handler/https"])
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let id = out
        .lines()
        .find(|l| l.starts_with("Default application"))
        .and_then(|l| l.rsplit(": ").next())
        .map(|s| s.trim().to_string());
    match id.and_then(|id| super::open_with::find_desktop_path(&id)) {
        Some(path) => hints_from_desktop(&path),
        None => ["firefox", "navigator", "google-chrome", "chromium", "microsoft-edge", "brave-browser"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
    }
}

/// Chạy `launch`, rồi (luồng nền) đưa cửa sổ của ứng dụng khớp `hints` lên trước.
pub fn launch_and_raise<T>(hints: Vec<String>, launch: impl FnOnce() -> T) -> T {
    let before: HashSet<Window> = connect().map(|x| x.windows(x.client_list).into_iter().collect()).unwrap_or_default();
    let result = launch();
    if !hints.is_empty() {
        std::thread::spawn(move || raise_when_ready(hints, before));
    }
    result
}

fn raise_when_ready(hints: Vec<String>, before: HashSet<Window>) {
    let Some(x) = connect() else { return };
    // Tối đa ~8s (app khởi động lạnh có thể chậm).
    for tick in 0..80 {
        std::thread::sleep(Duration::from_millis(100));
        let stacking = x.windows(x.stacking);
        let matching: Vec<Window> = stacking.iter().copied().filter(|w| x.matches(*w, &hints)).collect();
        // Cửa sổ MỚI của app → đợi một nhịp cho nó map xong rồi kích hoạt.
        if let Some(&w) = matching.iter().rev().find(|w| !before.contains(w)) {
            std::thread::sleep(Duration::from_millis(150));
            x.activate(w);
            return;
        }
        // Không có cửa sổ mới sau ~1.2s nhưng app đã chạy sẵn (vd trình duyệt mở tab mới trong cửa sổ cũ)
        // → đưa cửa sổ trên cùng của app lên.
        if tick >= 12 {
            if let Some(&w) = matching.last() {
                x.activate(w);
                return;
            }
        }
    }
}

/// GPUI đang chạy backend Wayland (thuần, không qua XWayland).
pub fn is_wayland() -> bool {
    crate::platform::compositor_name() == "Wayland"
}

/// Mở URL bằng ứng dụng mặc định rồi đưa cửa sổ trình duyệt lên trước (Wayland: token xdg-activation
/// qua GPUI; X11: kích hoạt cửa sổ sau khi mở).
pub fn open_url(url: &str, cx: &mut App) {
    if url.is_empty() {
        return;
    }
    // macOS / Windows: GPUI mở bằng ứng dụng mặc định và tự đưa lên trước.
    if is_wayland() || !cfg!(target_os = "linux") {
        cx.open_url(url);
        return;
    }
    let url = url.to_string();
    std::thread::spawn(move || {
        let web = url.starts_with("http://") || url.starts_with("https://");
        let hints = if web { default_browser_hints() } else { Vec::new() };
        launch_and_raise(hints, || {
            std::process::Command::new("xdg-open")
                .arg(&url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map(|mut c| {
                    // Thu dọn tiến trình xdg-open ở nền (tránh zombie).
                    std::thread::spawn(move || {
                        let _ = c.wait();
                    });
                })
        })
    });
}

/// "Mở thư mục chứa" cho file / ảnh / video của một tin: tìm bản trên máy theo thứ tự — kho media của
/// Zacord (đã lưu về) → bản tạm đã tải khi xem trước → chưa có thì tải về bản tạm (luồng nền) — rồi mở
/// trình quản lý file, chọn sẵn file đó.
pub fn reveal_media(url: String, name: String, ext: String) {
    if let Some(path) = crate::bridge::local_media::path_for(&url) {
        return reveal_in_folder(path);
    }
    if let Some(path) = super::file_viewer::cached_path(&url, &name, &ext) {
        return reveal_in_folder(path);
    }
    std::thread::spawn(move || match super::file_viewer::download_cached(&url, &name, &ext) {
        Ok(path) => reveal_in_folder(path),
        Err(e) => log::warn!("Mở thư mục chứa: {e}"),
    });
}

/// Tên + đuôi file suy ra từ URL media (ảnh/video Zalo thường không mang tên gốc).
pub fn media_name_from_url(url: &str, fallback_ext: &str) -> (String, String) {
    let last = url.split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
    let ext = last.rsplit_once('.').map(|(_, e)| e.to_lowercase()).filter(|e| e.len() <= 5 && !e.is_empty());
    let ext = ext.unwrap_or_else(|| fallback_ext.to_string());
    let stem = last.rsplit_once('.').map(|(s, _)| s).unwrap_or(last);
    let stem = if stem.is_empty() { "media" } else { stem };
    (format!("{stem}.{ext}"), ext)
}

/// Mở trình quản lý file tại thư mục chứa `path` và chọn sẵn file đó: D-Bus
/// `org.freedesktop.FileManager1.ShowItems` (Nautilus, Nemo, Dolphin, Thunar… đều hỗ trợ) → không có thì
/// `nautilus --select` → cuối cùng mở thư mục bằng xdg-open (không chọn được file).
pub fn reveal_in_folder(path: PathBuf) {
    if !cfg!(target_os = "linux") {
        crate::platform::reveal(&path);
        return;
    }
    std::thread::spawn(move || {
        let uri = file_uri(&path);
        let ok = |mut c: std::process::Command| {
            c.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let mut dbus = std::process::Command::new("gdbus");
        dbus.args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("['{uri}']"), // URI đã mã hoá %XX hết dấu nháy → không cần escape
            "",
        ]);
        if ok(dbus) {
            return;
        }
        let mut nautilus = std::process::Command::new("nautilus");
        nautilus.arg("--select").arg(&path);
        if ok(nautilus) {
            return;
        }
        if let Some(dir) = path.parent() {
            let mut open = std::process::Command::new("xdg-open");
            open.arg(dir);
            let _ = ok(open);
        }
    });
}

/// `file://` URI của đường dẫn tuyệt đối (mã hoá %XX mọi byte ngoài bộ ký tự an toàn).
fn file_uri(path: &std::path::Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod reveal_tests {
    #[test]
    fn file_uri_encodes_spaces_and_unicode() {
        let p = std::path::Path::new("/home/a/Thư mục/x'y.jpg");
        assert_eq!(super::file_uri(p), "file:///home/a/Th%C6%B0%20m%E1%BB%A5c/x%27y.jpg");
    }
}

// ---- Wayland: cầu nối `zacord-launch:` ------------------------------------------------------

const SCHEME: &str = "zacord-launch";
const HANDLER_ID: &str = "zacord-launch-handler.desktop";
const HELPER_ARG: &str = "--zacord-launch";

fn requests_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("zacord-launch")
}

fn applications_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut dirs = vec![
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")),
        home.join(".local/share/flatpak/exports/share"),
        PathBuf::from("/var/lib/flatpak/exports/share"),
        PathBuf::from("/var/lib/snapd/desktop"),
    ];
    let system = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.extend(system.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    dirs.into_iter().map(|d| d.join("applications")).collect()
}

/// Đăng ký Zacord làm handler của `zacord-launch:` (file .desktop ẩn + mặc định trong mimeapps.list).
/// Ghi lại mỗi phiên vì đường dẫn binary có thể đổi. false = không đăng ký được.
fn ensure_handler() -> bool {
    use std::sync::OnceLock;
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else { return false };
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let dir = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")).join("applications");
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let exe = exe.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Zacord (mở ứng dụng)\nExec=\"{exe}\" {HELPER_ARG} %u\nNoDisplay=true\nTerminal=false\nMimeType=x-scheme-handler/{SCHEME};\n"
        );
        let path = dir.join(HANDLER_ID);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(entry.as_str()) && std::fs::write(&path, &entry).is_err() {
            return false;
        }
        std::process::Command::new("xdg-mime")
            .args(["default", HANDLER_ID, &format!("x-scheme-handler/{SCHEME}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn random_id() -> Option<String> {
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf)).ok()?;
    Some(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Wayland: mở `file` bằng `app` (.desktop) qua cầu nối `zacord-launch:` để app nhận token kích hoạt.
/// false = không dùng được cầu nối (người gọi tự chạy thẳng).
pub fn launch_via_activation(app: &Path, file: &str, cx: &mut App) -> bool {
    if !ensure_handler() {
        return false;
    }
    let Some(id) = random_id() else { return false };
    let dir = requests_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let request = serde_json::json!({ "app": app, "file": file, "created": std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) });
    let path = dir.join(&id);
    let written = {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, request.to_string().as_bytes()))
    };
    if written.is_err() {
        return false;
    }
    cx.open_url(&format!("{SCHEME}:{id}"));
    true
}

/// Đọc + XOÁ yêu cầu `id` (dùng một lần, hết hạn sau 2 phút). Chỉ nhận app .desktop trong thư mục
/// applications chuẩn và đích là file đang tồn tại hoặc liên kết http(s).
fn take_request(id: &str) -> Option<(PathBuf, String)> {
    if id.len() != 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let path = requests_dir().join(id);
    let text = std::fs::read_to_string(&path).ok();
    let _ = std::fs::remove_file(&path);
    let v: serde_json::Value = serde_json::from_str(&text?).ok()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if now.saturating_sub(v.get("created")?.as_u64()?) > 120 {
        return None;
    }
    let app = PathBuf::from(v.get("app")?.as_str()?);
    let file = v.get("file")?.as_str()?.to_string();
    let app_ok = app.extension().is_some_and(|e| e == "desktop")
        && app.is_file()
        && applications_dirs().iter().any(|d| app.parent() == Some(d.as_path()));
    // Đích: file cục bộ đang tồn tại, hoặc liên kết http(s).
    let file_ok = file.starts_with("https://") || file.starts_with("http://") || Path::new(&file).exists();
    (app_ok && file_ok).then_some((app, file))
}

/// Gọi ĐẦU `main`: chạy ở chế độ cầu nối (`zacord-gpui --zacord-launch zacord-launch:<id>`) thì mở
/// app rồi trả mã thoát; không phải thì None (chạy app bình thường).
pub fn run_launch_helper_from_args() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(HELPER_ARG) {
        return None;
    }
    let uri = args.next().unwrap_or_default();
    let id = uri.strip_prefix(&format!("{SCHEME}:")).unwrap_or("").trim_start_matches('/').trim_end_matches('/');
    let Some((app, file)) = take_request(id) else { return Some(2) };
    let mut cmd = std::process::Command::new("gio");
    cmd.arg("launch").arg(&app).arg(&file);
    // Token xdg-activation (portal/xdg-open đặt vào môi trường) — chép thêm sang DESKTOP_STARTUP_ID cho
    // app chạy qua XWayland / chỉ hiểu startup-notification.
    // (Ghi đè: DESKTOP_STARTUP_ID thừa hưởng từ môi trường có thể là id cũ của app khác.)
    if let Ok(token) = std::env::var("XDG_ACTIVATION_TOKEN").map(|t| t.trim().to_string()) {
        if !token.is_empty() {
            cmd.env("DESKTOP_STARTUP_ID", token);
        }
    }
    let ok = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    Some(if ok { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_hints() {
        let dir = std::env::temp_dir().join(format!("zacord-focus-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("firefox_firefox.desktop");
        std::fs::write(&p, "[Desktop Entry]\nType=Application\nName=Firefox\nExec=env BAMF_DESKTOP_FILE_HINT=x /snap/bin/firefox %u\nStartupWMClass=Navigator\n").unwrap();
        let hints = hints_from_desktop(&p);
        assert!(hints.contains(&"firefox".to_string()));
        assert!(hints.contains(&"navigator".to_string()));
        assert!(hints.contains(&"firefox_firefox".to_string()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// CHỈ ĐỌC (không kích hoạt gì): liệt kê cửa sổ + WM_CLASS, đánh dấu cửa sổ khớp trình duyệt mặc định.
    /// `cargo test focus::tests::list_windows -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn list_windows() {
        let x = connect().expect("X11");
        let hints = default_browser_hints();
        println!("browser hints = {hints:?}");
        for w in x.windows(x.stacking) {
            println!("{w:#x} {:?} match={}", x.wm_class(w), x.matches(w, &hints));
        }
    }
}

#[cfg(test)]
mod media_name_tests {
    use super::media_name_from_url;

    #[test]
    fn media_names_from_zalo_urls() {
        assert_eq!(
            media_name_from_url("https://f20-zpc.zdn.vn/49/af35627b16e696b8cff7.jpg", "jpg"),
            ("af35627b16e696b8cff7.jpg".into(), "jpg".into())
        );
        // URL không có đuôi (video/file Zalo) → dùng đuôi mặc định.
        assert_eq!(
            media_name_from_url("https://ot146.dlfl.vn/6b92373942a4c2fa9bb5/7017801649954480886", "mp4"),
            ("7017801649954480886.mp4".into(), "mp4".into())
        );
        assert_eq!(media_name_from_url("https://x.vn/a/clip.MP4?x=1#t", "mp4"), ("clip.mp4".into(), "mp4".into()));
    }
}
