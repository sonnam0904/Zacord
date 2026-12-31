// SPDX-License-Identifier: GPL-3.0-or-later
//
// Tự khởi động backend `zca-server` ĐI KÈM app (bản macOS .app / Windows) — tương đương
// packaging/zacord-launcher.sh của bản Linux, viết bằng Rust để chạy được mọi nền tảng:
//   * Chỉ chạy khi KHÔNG truyền base_url và có `zca-server[.exe]` cạnh file chạy của app.
//   * Server Zacord còn sống (server.port trong thư mục dữ liệu + /healthz trả lời) → dùng lại.
//   * Không thì dò cổng trống từ 29467 (ZACORD_PORT để đổi), khởi động server ở đó (SQLITE_PATH +
//     log trong thư mục dữ liệu), chờ /healthz; server thoát sớm (cổng vừa bị giành) → thử cổng kế.
//   * App thoát → tắt server do chính nó khởi động.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 29467;
const PORT_TRIES: u16 = 50;

static CHILD: Mutex<Option<Child>> = Mutex::new(None);
/// `locord-server` (backend Lotus Chat) do app khởi động.
static LOTUS_CHILD: Mutex<Option<Child>> = Mutex::new(None);
/// `telecord-server` (backend Telegram) do app khởi động.
static TELEGRAM_CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// Cổng mặc định của locord-server (backend Lotus Chat).
pub const LOTUS_DEFAULT_PORT: u16 = 3003;
/// Cổng mặc định của telecord-server (backend Telegram).
pub const TELEGRAM_DEFAULT_PORT: u16 = 3004;

/// Thư mục dữ liệu của backend (DB, log, server.port).
pub fn data_dir() -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    if cfg!(windows) {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(dir).join("Zacord");
        }
    }
    if cfg!(target_os = "macos") {
        return home().join("Library/Application Support/Zacord");
    }
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/share"))
        .join("zacord")
}

/// `zca-server` đi kèm: cạnh file chạy (Windows / Linux tarball) hoặc trong `Contents/MacOS` của .app.
fn bundled_server() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let name = crate::platform::exe_name("zca-server");
    [dir.join(&name), dir.join("../Resources").join(&name)].into_iter().find(|p| crate::platform::is_executable(p))
}

fn healthy(port: u16) -> bool {
    ureq::get(&format!("http://127.0.0.1:{port}/healthz"))
        .timeout(Duration::from_millis(800))
        .call()
        .is_ok_and(|r| r.status() == 200)
}

/// Cổng `port` còn trống? (thử giữ cả 0.0.0.0 — server lắng nghe mọi địa chỉ — lẫn 127.0.0.1).
fn port_free(port: u16) -> bool {
    TcpListener::bind(("0.0.0.0", port)).is_ok() && TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn spawn(server: &Path, port: u16, dir: &Path) -> std::io::Result<Child> {
    let log = std::fs::File::create(dir.join("server.log"))?;
    let mut command = Command::new(server);
    command
        .arg("--port")
        .arg(port.to_string())
        .env("SQLITE_PATH", dir.join("zca.db"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    crate::platform::no_console(&mut command);
    command.spawn()
}

/// Có `zca-server` đi kèm → bảo đảm server đang chạy và trả base_url của nó. `None` = không có server
/// đi kèm (bản dev / .deb: launcher bash lo) → dùng base_url mặc định.
pub fn ensure_server() -> Option<Result<String, String>> {
    if std::env::var_os("ZACORD_NO_SPAWN").is_some() {
        return None;
    }
    let Some(server) = bundled_server() else {
        return dev_server("zca-server", DEFAULT_PORT, true);
    };
    let dir = data_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Some(Err(format!("Không tạo được thư mục dữ liệu {}: {e}", dir.display())));
    }
    let port_file = dir.join("server.port");

    // 1) Server Zacord đang chạy (cửa sổ khác / lần chạy trước chưa tắt) → dùng lại.
    if let Some(port) = std::fs::read_to_string(&port_file).ok().and_then(|s| s.trim().parse::<u16>().ok()) {
        if healthy(port) {
            return Some(Ok(format!("http://127.0.0.1:{port}")));
        }
    }

    // 2) Khởi động ở cổng trống đầu tiên.
    let base: u16 = std::env::var("ZACORD_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let mut last_err = String::from("không tìm được cổng trống");
    for port in base..base.saturating_add(PORT_TRIES) {
        if !port_free(port) {
            continue;
        }
        let mut child = match spawn(&server, port, &dir) {
            Ok(c) => c,
            Err(e) => return Some(Err(format!("Không chạy được {}: {e}", server.display()))),
        };
        let started = Instant::now();
        let ready = loop {
            if healthy(port) {
                break true;
            }
            if child.try_wait().ok().flatten().is_some() || started.elapsed() > Duration::from_secs(30) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        if ready {
            let _ = std::fs::write(&port_file, port.to_string());
            if port != base {
                log::warn!("zacord: cổng {base} đang bận → dùng cổng {port}");
            }
            *CHILD.lock().unwrap() = Some(child);
            return Some(Ok(format!("http://127.0.0.1:{port}")));
        }
        if child.try_wait().ok().flatten().is_none() {
            // Còn sống mà không trả /healthz → treo: dừng, không thử tiếp kẻo mở nhiều server.
            let _ = child.kill();
            return Some(Err(format!("zca-server không phản hồi, xem {}", dir.join("server.log").display())));
        }
        last_err = format!("zca-server thoát sớm ở cổng {port}, xem {}", dir.join("server.log").display());
    }
    Some(Err(last_err))
}

/// Backend Lotus Chat: `locord-server` đi kèm (cạnh file chạy) → bảo đảm nó đang chạy và trả base_url.
/// `None` = không có server đi kèm (bản dev: run.sh lo) → dùng base_url mặc định.
pub fn ensure_lotus_server() -> Option<Result<String, String>> {
    ensure_side_server("locord-server", LOTUS_DEFAULT_PORT, "ZACORD_LOTUS_PORT", "lotus-server.log", &LOTUS_CHILD)
}

/// Backend Telegram: `telecord-server` đi kèm — như [`ensure_lotus_server`].
pub fn ensure_telegram_server() -> Option<Result<String, String>> {
    ensure_side_server("telecord-server", TELEGRAM_DEFAULT_PORT, "ZACORD_TELEGRAM_PORT", "telegram-server.log", &TELEGRAM_CHILD)
}

/// Một backend phụ đi kèm app (`locord-server`, `telecord-server`): đang chạy sẵn ở cổng gốc → dùng lại; không
/// thì khởi động ở cổng trống đầu tiên từ cổng gốc (biến `port_env` để đổi), log vào thư mục dữ liệu.
fn ensure_side_server(
    name: &str,
    default_port: u16,
    port_env: &str,
    log_name: &str,
    slot: &Mutex<Option<Child>>,
) -> Option<Result<String, String>> {
    if std::env::var_os("ZACORD_NO_SPAWN").is_some() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let file = crate::platform::exe_name(name);
    let Some(server) = [dir.join(&file), dir.join("../Resources").join(&file)]
        .into_iter()
        .find(|p| crate::platform::is_executable(p))
    else {
        return dev_server(name, default_port, false);
    };
    let base: u16 = std::env::var(port_env).ok().and_then(|p| p.parse().ok()).unwrap_or(default_port);
    // Còn sót server của bản CŨ (app từng sập hoặc vừa nâng cấp) → tắt, không thì app mới cứ dùng mãi máy chủ cũ.
    stop_replaced(&server, base);
    // Đang chạy sẵn (lần chạy trước / cửa sổ khác) → dùng lại.
    if healthy(base) {
        return Some(Ok(format!("http://127.0.0.1:{base}")));
    }
    let data = data_dir();
    let _ = std::fs::create_dir_all(&data);
    for port in base..base.saturating_add(10) {
        if !port_free(port) {
            continue;
        }
        let log = match std::fs::File::create(data.join(log_name)) {
            Ok(f) => f,
            Err(e) => return Some(Err(format!("Không ghi được log {name}: {e}"))),
        };
        let mut command = Command::new(&server);
        command.arg("--port").arg(port.to_string()).current_dir(&data).stdin(Stdio::null());
        if let Ok(err) = log.try_clone() {
            command.stdout(log).stderr(err);
        }
        crate::platform::no_console(&mut command);
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => return Some(Err(format!("Không chạy được {}: {e}", server.display()))),
        };
        // Không chờ server sẵn sàng: việc đó để client làm ở luồng nền (ZcaClient::wait_ready), cửa sổ mở ngay. Chỉ nán
        // lại một nhịp để biết server có thoát liền không (cổng vừa bị giành) → thử cổng kế.
        std::thread::sleep(Duration::from_millis(100));
        if child.try_wait().ok().flatten().is_none() {
            *slot.lock().unwrap() = Some(child);
            return Some(Ok(format!("http://127.0.0.1:{port}")));
        }
    }
    Some(Err(format!("{name} không khởi động được")))
}

/// Tắt server `server` đang giữ cổng `port` nếu tệp chạy của nó đã bị thay bằng bản khác (cài gói mới đè lên). Chỉ Linux:
/// ở đó tệp đang chạy vẫn bị thay được và /proc cho biết điều này. (zca-server của gói .deb: launcher bash lo.)
#[cfg(target_os = "linux")]
fn stop_replaced(server: &Path, port: u16) {
    let alive = |pid: u32| replaced_servers(server, port).contains(&pid);
    for pid in replaced_servers(server, port) {
        log::warn!("zacord: tắt {} của phiên bản cũ (pid {pid})", server.display());
        for signal in ["-TERM", "-KILL"] {
            let _ = Command::new("kill").arg(signal).arg(pid.to_string()).stderr(Stdio::null()).status();
            let asked = Instant::now();
            while alive(pid) && asked.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !alive(pid) {
                break;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn stop_replaced(_: &Path, _: u16) {}

/// pid các tiến trình chạy từ đúng đường dẫn `server` với `--port <port>` mà tệp chạy đã bị xoá / thay.
#[cfg(target_os = "linux")]
fn replaced_servers(server: &Path, port: u16) -> Vec<u32> {
    let path = server.canonicalize().unwrap_or_else(|_| server.to_path_buf());
    let gone = PathBuf::from(format!("{} (deleted)", path.display()));
    let port = port.to_string();
    let on_port = |dir: &Path| {
        let args = std::fs::read(dir.join("cmdline")).unwrap_or_default();
        let args: Vec<&[u8]> = args.split(|b| *b == 0).collect();
        args.windows(2).any(|w| w[0] == b"--port" && w[1] == port.as_bytes())
    };
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.parse::<u32>().ok()?, e.path())))
        // Tiến trình của người dùng khác: không đọc được `exe` → tự bị loại.
        .filter(|(_, dir)| std::fs::read_link(dir.join("exe")).is_ok_and(|exe| exe == gone) && on_port(dir))
        .map(|(pid, _)| pid)
        .collect()
}

/// Bản dev (`cargo run` không tham số, không có server đi kèm): dùng server đã build trong repo, giống
/// run.sh — `zca-server` chạy từ gốc zca-rs (DB `./data/zca.db`) ở :29467, `locord-server` ở :3003,
/// `telecord-server` ở :3004. Đang
/// chạy sẵn → dùng lại; không thì khởi động (log ở /tmp/zacord-server.log, /tmp/locord-server.log) và để
/// nó chạy tiếp sau khi app thoát, như run.sh. Chưa build server → `None` (dùng URL mặc định).
/// `wait` = chờ server trả lời rồi mới về (Lotus / Telegram: không chờ, xem `ensure_side_server`).
fn dev_server(name: &str, port: u16, wait: bool) -> Option<Result<String, String>> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let url = format!("http://127.0.0.1:{port}");
    if healthy(port) {
        return Some(Ok(url));
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.to_path_buf();
    let target = if name == "zca-server" { root.join("target") } else { root.join("crates").join(name).join("target") };
    let exe = crate::platform::exe_name(name);
    let server = ["debug", "release"].iter().map(|p| target.join(p).join(&exe)).find(|p| crate::platform::is_executable(p));
    let Some(server) = server else {
        return Some(Err(format!("Chưa build {name} (chạy zacord-gpui/run.sh hoặc cargo build cho {name})")));
    };
    let log_path = std::env::temp_dir().join(format!("{}.log", if name == "zca-server" { "zacord-server" } else { name }));
    let log = match std::fs::File::create(&log_path) {
        Ok(f) => f,
        Err(e) => return Some(Err(format!("Không ghi được {}: {e}", log_path.display()))),
    };
    let mut command = Command::new(&server);
    command.arg("--port").arg(port.to_string()).current_dir(&root).stdin(Stdio::null());
    if let Ok(err) = log.try_clone() {
        command.stdout(log).stderr(err);
    }
    crate::platform::no_console(&mut command);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => return Some(Err(format!("Không chạy được {}: {e}", server.display()))),
    };
    if !wait {
        return Some(Ok(url));
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(30) {
        if healthy(port) {
            log::info!("zacord: đã bật {} ở :{port} (log {})", server.display(), log_path.display());
            return Some(Ok(url));
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Some(Err(format!("{name} không khởi động được, xem {}", log_path.display())))
}

/// Tắt server do app khởi động (gọi khi app thoát).
pub fn shutdown() {
    for slot in [&LOTUS_CHILD, &TELEGRAM_CHILD] {
        if let Some(mut child) = slot.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    if let Some(mut child) = CHILD.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(data_dir().join("server.port"));
    }
}

#[cfg(test)]
mod tests {
    /// Server còn chạy từ tệp đã bị thay → tắt; server đúng bản hiện tại, hoặc ở cổng khác → để yên.
    #[test]
    #[cfg(target_os = "linux")]
    fn stops_only_replaced_servers() {
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("zacord-stale-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = dir.join("locord-server");
        let install = || {
            let _ = std::fs::remove_file(&server);
            std::fs::copy("/bin/sh", &server).unwrap();
        };
        // `read` chờ mãi ở stdin → giả làm server đang chạy.
        let run = |port: &str| {
            Command::new(&server).args(["-c", "read x", "sh", "--port", port]).stdin(Stdio::piped()).spawn().unwrap()
        };
        install();
        let (mut old, mut other_port) = (run("39991"), run("39992"));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(super::replaced_servers(&server, 39991).is_empty(), "chưa thay tệp");
        install();
        let mut new = run("39991");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(super::replaced_servers(&server, 39991), [old.id()]);
        super::stop_replaced(&server, 39991);
        assert!(old.try_wait().unwrap().is_some());
        assert!(new.try_wait().unwrap().is_none() && other_port.try_wait().unwrap().is_none());
        for child in [&mut new, &mut other_port] {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Chạy thật: `ZACORD_TEST_SERVER=<đường dẫn zca-server> cargo test server_launch -- --ignored`.
    /// Chép server cạnh file test, chiếm sẵn cổng gốc → phải tự sang cổng kế, rồi dùng lại, rồi tắt.
    #[test]
    #[ignore]
    fn spawns_on_free_port_and_reuses() {
        let Some(src) = std::env::var_os("ZACORD_TEST_SERVER") else { return };
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        std::fs::copy(&src, exe_dir.join(crate::platform::exe_name("zca-server"))).unwrap();
        let data = std::env::temp_dir().join(format!("zacord-launch-test-{}", std::process::id()));
        // SAFETY: test chạy đơn luồng ở đây.
        unsafe {
            std::env::set_var("XDG_DATA_HOME", &data);
            std::env::set_var("ZACORD_PORT", "3071");
            std::env::set_var("ZCA_NO_AUTO_RECONNECT", "1");
        }
        let _busy = std::net::TcpListener::bind(("127.0.0.1", 3071)).unwrap();
        let url = super::ensure_server().unwrap().unwrap();
        assert_eq!(url, "http://127.0.0.1:3072");
        assert_eq!(super::ensure_server().unwrap().unwrap(), url); // lần 2: dùng lại
        super::shutdown();
        assert!(!super::healthy(3072));
        let _ = std::fs::remove_file(exe_dir.join(crate::platform::exe_name("zca-server")));
        let _ = std::fs::remove_dir_all(data);
    }
}
