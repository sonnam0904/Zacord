// SPDX-License-Identifier: GPL-3.0-or-later
//
// Ghi log của Zacord (GPUI) ra file để xuất "debug dump" (Cài đặt → Debug):
//   - stderr của tiến trình (mọi `eprintln!`, thông báo panic) được TEE: vẫn in ra terminal như cũ,
//     đồng thời ghi vào `$XDG_STATE_HOME/zacord/zacord-gpui.log` (mặc định ~/.local/state/zacord/),
//     mỗi dòng kèm giờ. Log lần chạy trước giữ ở `zacord-gpui.log.1`.
//   - log nội bộ của gpui (crate `log`, mức Info trở lên; crate khác chỉ Warn) cũng đi qua stderr.

use std::io::Write;
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::fd::FromRawFd;
use std::path::PathBuf;

pub fn log_dir() -> PathBuf {
    // Windows: %LOCALAPPDATA%\zacord ; macOS: ~/Library/Logs/zacord ; Linux: $XDG_STATE_HOME/zacord.
    if cfg!(windows) {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            return dir.join("zacord");
        }
    }
    if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Library/Logs/zacord");
        }
    }
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("zacord")
}

pub fn log_path() -> PathBuf {
    log_dir().join("zacord-gpui.log")
}

struct StderrLogger;

#[cfg(not(unix))]
static LOG_FILE: std::sync::OnceLock<std::sync::Mutex<std::fs::File>> = std::sync::OnceLock::new();

impl log::Log for StderrLogger {
    fn enabled(&self, meta: &log::Metadata) -> bool {
        let ours = meta.target().starts_with("zacord");
        meta.level() <= if ours { log::Level::Info } else { log::Level::Warn }
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let line = format!("[{} {}] {}", record.level(), record.target(), record.args());
            eprintln!("{line}");
            // Không có pipe tee stderr (Windows) → ghi thẳng vào file log.
            #[cfg(not(unix))]
            if let Some(file) = LOG_FILE.get() {
                let ts = chrono::Local::now().format("%H:%M:%S%.3f");
                let _ = writeln!(file.lock().unwrap(), "{ts} {line}");
            }
        }
    }

    fn flush(&self) {}
}

/// Gọi một lần đầu `main`. Lỗi gì (không tạo được file/pipe) thì bỏ qua — app vẫn chạy bình thường.
pub fn init() {
    let _ = log::set_boxed_logger(Box::new(StderrLogger)).map(|_| log::set_max_level(log::LevelFilter::Info));
    let dir = log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = log_path();
    let _ = std::fs::rename(&path, dir.join("zacord-gpui.log.1"));
    let Ok(mut file) = std::fs::File::create(&path) else { return };
    let _ = writeln!(
        file,
        "===== zacord-gpui {} khởi động lúc {} (pid {}) =====",
        crate::version::full(),
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %z"),
        std::process::id()
    );
    #[cfg(not(unix))]
    {
        let _ = LOG_FILE.set(std::sync::Mutex::new(file));
    }
    // stderr → pipe; luồng nền đọc pipe, chép ra stderr gốc + file.
    #[cfg(unix)]
    unsafe {
        let mut fds = [0i32; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        let orig = libc::dup(2);
        if orig < 0 || libc::dup2(fds[1], 2) < 0 {
            libc::close(fds[0]);
            libc::close(fds[1]);
            return;
        }
        libc::close(fds[1]);
        let reader = std::fs::File::from_raw_fd(fds[0]);
        let mut terminal = std::fs::File::from_raw_fd(orig);
        std::thread::Builder::new()
            .name("zacord-log-tee".into())
            .spawn(move || {
                let mut reader = BufReader::new(reader);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let _ = terminal.write_all(&line);
                            let ts = chrono::Local::now().format("%H:%M:%S%.3f");
                            let _ = write!(file, "{ts} ");
                            let _ = file.write_all(&line);
                            let _ = file.flush();
                        }
                    }
                }
            })
            .ok();
    }
}
