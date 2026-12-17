// SPDX-License-Identifier: GPL-3.0-or-later
//
// Những thứ khác nhau giữa Linux / macOS / Windows, gom một chỗ để phần còn lại của app khỏi rải cfg:
//   * IPC với mpv: unix socket (Linux/macOS) ↔ named pipe (Windows).
//   * Tiến trình con chết theo app (Linux: PR_SET_PDEATHSIG) + không bật cửa sổ console (Windows).
//   * Kiểm tra file thực thi trong PATH (bit x trên Unix, đuôi .exe trên Windows).
//   * Mở file / URL bằng ứng dụng mặc định, hiện file trong trình quản lý file.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// ---------------------------------------------------------------------------------- IPC (mpv)

#[cfg(unix)]
pub type IpcStream = std::os::unix::net::UnixStream;
#[cfg(windows)]
pub type IpcStream = std::fs::File;

/// Đường dẫn IPC cho `--input-ipc-server` của mpv, tên `name` (không đuôi).
pub fn ipc_path(name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\{name}"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("{name}.sock"))
    }
}

/// Nối tới IPC của mpv (Err nếu mpv chưa tạo xong socket / pipe).
pub fn ipc_connect(path: &Path) -> std::io::Result<IpcStream> {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(path)
    }
    #[cfg(windows)]
    {
        std::fs::OpenOptions::new().read(true).write(true).open(path)
    }
}

/// Đóng cả hai chiều IPC (luồng đọc đang chặn sẽ thoát). Windows: đóng handle khi drop là đủ.
pub fn ipc_shutdown(stream: &IpcStream) {
    #[cfg(unix)]
    {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
    #[cfg(windows)]
    {
        let _ = stream;
    }
}

/// Dọn file socket sau khi mpv thoát (named pipe của Windows tự mất, không cần xoá).
pub fn ipc_cleanup(path: &Path) {
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(path);
    }
    #[cfg(windows)]
    {
        let _ = path;
    }
}

// ---------------------------------------------------------------------------------- tiến trình con

/// App chết bất thường (crash / kill) → tiến trình con bị kết thúc theo (Linux: kernel gửi SIGTERM),
/// không để mpv phát tiếp mồ côi. macOS / Windows không có cơ chế tương đương rẻ → bỏ qua.
pub fn die_with_parent(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = command;
    }
}

/// Windows: chạy tiến trình con KHÔNG bật cửa sổ console (zca-server, mpv, 7z…). Nền khác: không làm gì.
pub fn no_console(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// `candidate` có phải file chạy được không (Unix: có bit x; Windows: file tồn tại).
pub fn is_executable(candidate: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(candidate) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Tên file thực thi theo nền tảng: "mpv" → "mpv.exe" trên Windows.
pub fn exe_name(name: &str) -> String {
    if cfg!(windows) && !name.ends_with(".exe") { format!("{name}.exe") } else { name.to_string() }
}

// ---------------------------------------------------------------------------------- mở file / thư mục

fn spawn_quiet(mut command: Command) {
    no_console(&mut command);
    if let Ok(mut child) = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        // Thu dọn ở nền (tránh zombie).
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Mở file / URL bằng ứng dụng mặc định của hệ thống (macOS `open`, Windows `start`, Linux `xdg-open`).
pub fn open_default(target: &std::ffi::OsStr) {
    #[cfg(target_os = "macos")]
    let command = {
        let mut c = Command::new("open");
        c.arg(target);
        c
    };
    #[cfg(windows)]
    let command = {
        // `start` cần tiêu đề rỗng ("") trước, không thì đối số có khoảng trắng bị hiểu là tiêu đề.
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]).arg(target);
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let command = {
        let mut c = Command::new("xdg-open");
        c.arg(target);
        c
    };
    spawn_quiet(command);
}

/// Hiện `path` trong trình quản lý file (chọn sẵn file) — macOS Finder / Windows Explorer.
/// (Linux có luồng riêng qua D-Bus FileManager1 trong ui::focus.)
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn reveal(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let mut c = Command::new("open");
        c.arg("-R").arg(path);
        spawn_quiet(c);
    }
    #[cfg(windows)]
    {
        let mut arg = std::ffi::OsString::from("/select,");
        arg.push(path);
        let mut c = Command::new("explorer");
        c.arg(arg);
        spawn_quiet(c);
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if let Some(dir) = path.parent() {
            open_default(dir.as_os_str());
        }
    }
}

/// Tên backend cửa sổ của GPUI ("Wayland" / "X11" trên Linux; tên hệ điều hành ở nơi khác).
pub fn compositor_name() -> String {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        gpui::guess_compositor().to_string()
    }
    #[cfg(target_os = "macos")]
    {
        "macOS".to_string()
    }
    #[cfg(windows)]
    {
        "Windows".to_string()
    }
}

// ---------------------------------------------------------------------------------- công cụ đi kèm

/// Thư mục công cụ đóng kèm gói cài (mpv, pdftoppm, 7z…): `tools/` cạnh file chạy (Windows / Linux
/// tarball) hoặc `Contents/Resources/tools` trong Zacord.app (macOS).
pub fn bundled_tools_dirs() -> Vec<PathBuf> {
    let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) else {
        return Vec::new();
    };
    [dir.join("tools"), dir.join("../Resources/tools")].into_iter().filter(|d| d.is_dir()).collect()
}

/// Đưa thư mục công cụ đi kèm lên ĐẦU `PATH` — cả app lẫn zca-server (tiến trình con thừa hưởng env)
/// tìm thấy mpv / pdftoppm / 7z mà người dùng không phải cài thêm. Gọi đầu `main`, trước khi tạo luồng.
pub fn use_bundled_tools() {
    let dirs = bundled_tools_dirs();
    if dirs.is_empty() {
        return;
    }
    let old = std::env::var_os("PATH").unwrap_or_default();
    let joined = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(&old)));
    if let Ok(path) = joined {
        // SAFETY: gọi đầu `main`, chưa có luồng nào khác đọc/ghi biến môi trường.
        unsafe { std::env::set_var("PATH", path) };
    }
}
