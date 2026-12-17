// SPDX-License-Identifier: GPL-3.0-or-later
//
// FileViewer — popup xem file đính kèm ngay trong app (cùng kiểu lightbox với ImageViewer):
//   - Ảnh (png/jpg/bmp/gif/webp…)  → hiện ảnh.
//   - PDF                            → render từng trang bằng `pdftoppm` (poppler-utils).
//   - Word/Excel/PowerPoint/ODF      → LibreOffice headless đổi sang PDF rồi render như PDF.
//   - Văn bản / mã nguồn             → khung chữ monospace.
//   - JSON                           → định dạng lại + tô màu; Postman Collection có nút "Nhập vào Postman".
//   - Excel/ODS (xlsx/xls/ods)       → lưới bảng tính đọc trực tiếp (calamine): tab sheet, cột A/B/C, số dòng.
//   - Markdown                       → HTML (CSS kiểu GitHub) rồi dựng như trang web; nút "Mã nguồn".
//   - HTML                           → dựng như trình duyệt (Chrome headless chụp toàn trang); nút "Mã nguồn".
//   - Âm thanh (mp3/wav/ogg…)        → nghe ngay trong app qua trình phát toàn cục (audio_player).
//   - Còn lại (video, zip…)          → thẻ thông tin + nút mở bằng ứng dụng mặc định / tải về.
// File được tải về thư mục cache (theo hash URL) nên mở lại không tải lại.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{
    Animation, AnimationExt, AnyElement, App, Context, Div, EventEmitter, FocusHandle, Focusable, FontWeight, Image,
    ObjectFit, ScrollHandle, SharedString, Size, Stateful, StyledText, Window, div, img, prelude::*, px, rgb,
};

use crate::settings;
use crate::theme;
use crate::ui::audio_player::{self, Track};
use crate::ui::json_view::{self, JsonLine, PostmanError};
use crate::ui::message_dialogs::{PromptDialog, PromptResult};
use crate::ui::minimap;
use crate::ui::sheet_view;
use crate::ui::{self, AppEvent, icons, images};

/// Khoá settings lưu Postman API key (chỉ trên máy này) cho "Nhập vào Postman".
const KEY_POSTMAN_API: &str = "postmanApiKey";
/// Ảnh chụp trang HTML: bề rộng khung nhìn + chiều cao tối đa + chiều cao mỗi lát (texture GPU có giới hạn).
const HTML_WIDTH: u32 = 1280;
const HTML_MAX_HEIGHT: u32 = 20000;
const HTML_SLICE: u32 = 4000;

fn is_html_ext(e: &str) -> bool {
    matches!(e, "html" | "htm" | "xhtml")
}

/// Khung nội dung + minimap bên phải.
fn with_minimap(main: AnyElement, map: AnyElement) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_row()
        .child(div().flex_1().min_w_0().h_full().child(main))
        .child(map)
        .into_any_element()
}

fn is_markdown_ext(e: &str) -> bool {
    matches!(e, "md" | "markdown" | "mdown" | "mkd")
}

/// Bề rộng cột số dòng + chiều cao mỗi dòng của lưới bảng tính.
const SHEET_ROWNUM_W: f32 = 48.0;
const SHEET_ROW_H: f32 = 24.0;

/// Trình duyệt Chromium-based để dựng HTML (headless).
fn find_chrome() -> Option<PathBuf> {
    ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge", "brave-browser"]
        .iter()
        .find_map(|n| find_executable(n))
}

/// Chạy `cmd` tối đa `secs` giây (quá hạn → kill). Trả stdout nếu thoát thành công.
fn run_with_timeout(mut cmd: Command, secs: u64) -> Option<Vec<u8>> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    status.filter(|s| s.success()).map(|_| out)
}

/// Dựng `html` như trình duyệt: (1) dump DOM sau khi chạy JS để đo chiều cao trang, (2) chụp ảnh toàn
/// trang ở bề rộng HTML_WIDTH, (3) cắt thành các lát ≤ HTML_SLICE px để hiển thị như các "trang".
fn render_html_pages(chrome: &Path, html: &Path, tmp: &Path) -> Option<Vec<Page>> {
    // Bản sao có thêm script đo chiều cao (đặt cạnh file gốc trong tmp; file Zalo là HTML đơn lẻ).
    let src = std::fs::read_to_string(html).unwrap_or_else(|_| String::from_utf8_lossy(&std::fs::read(html).unwrap_or_default()).into_owned());
    let probe = tmp.join("zacord-probe.html");
    let marker = "<script>addEventListener('load',()=>setTimeout(()=>document.documentElement.setAttribute('data-zacord-h',Math.max(document.documentElement.scrollHeight,document.body?document.body.scrollHeight:0)),300))</script>";
    std::fs::write(&probe, format!("{src}{marker}")).ok()?;
    let profile = tmp.join("chrome-profile");
    let base = |cmd: &mut Command| {
        cmd.arg("--headless=new")
            .arg("--disable-gpu")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--hide-scrollbars")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--virtual-time-budget=4000");
    };
    let mut dump = Command::new(chrome);
    base(&mut dump);
    dump.arg(format!("--window-size={HTML_WIDTH},900")).arg("--dump-dom").arg(file_url(&probe));
    let dom = String::from_utf8_lossy(&run_with_timeout(dump, 30)?).into_owned();
    let height = dom
        .split("data-zacord-h=\"")
        .nth(1)
        .and_then(|t| t.split('"').next())
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(900)
        .clamp(300, HTML_MAX_HEIGHT);
    let shot = tmp.join("zacord-html.png");
    let mut capture = Command::new(chrome);
    base(&mut capture);
    capture
        .arg(format!("--window-size={HTML_WIDTH},{height}"))
        .arg(format!("--screenshot={}", shot.display()))
        .arg(file_url(html));
    run_with_timeout(capture, 45)?;
    let decoded = image::open(&shot).ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    let mut pages = Vec::new();
    let mut y = 0;
    while y < h {
        let slice_h = HTML_SLICE.min(h - y);
        let part = decoded.crop_imm(0, y, w, slice_h);
        let mut png = std::io::Cursor::new(Vec::new());
        part.write_to(&mut png, image::ImageFormat::Png).ok()?;
        let image = images::image_from_bytes(png.into_inner())?;
        pages.push((image, Size { width: w, height: slice_h }));
        y += slice_h;
    }
    (!pages.is_empty()).then_some(pages)
}

const MAX_AUTO_PREVIEW: i64 = 100 * 1024 * 1024; // không tự tải file > 100 MB chỉ để xem trước
const MAX_PDF_PAGES: usize = 40;
// GPUI không có widget văn bản nhiều dòng (ảo hoá) → giới hạn phần văn bản hiển thị.
const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_TEXT_LINES: usize = 2000;
const PROGRESS_WIDTH: f32 = 320.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Image,
    Pdf,
    Office,
    Sheet,
    Text,
    Audio,
    Unknown,
    Other,
}

fn kind_for_ext(e: &str) -> Kind {
    const IMG: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp", "svg", "ico", "tif", "tiff"];
    const OFFICE: &[&str] = &["doc", "docx", "ppt", "pptx", "odt", "odp", "rtf"];
    const SHEET: &[&str] = &["xlsx", "xlsm", "xlsb", "xls", "ods"];
    const TEXT: &[&str] = &[
        "txt", "log", "md", "json", "xml", "csv", "tsv", "yml", "yaml", "ini", "conf", "toml", "html", "htm", "css",
        "js", "ts", "py", "rs", "c", "cpp", "h", "hpp", "java", "kt", "go", "sh", "sql", "srt",
    ];
    if e.is_empty() {
        Kind::Unknown
    } else if e == "pdf" {
        Kind::Pdf
    } else if IMG.contains(&e) {
        Kind::Image
    } else if SHEET.contains(&e) {
        Kind::Sheet
    } else if OFFICE.contains(&e) {
        Kind::Office
    } else if TEXT.contains(&e) {
        Kind::Text
    } else if audio_player::is_audio_ext(e) {
        Kind::Audio
    } else {
        Kind::Other
    }
}

/// Tên file an toàn để ghi đĩa (bỏ ký tự đường dẫn), đảm bảo có đuôi để app ngoài nhận đúng loại.
fn safe_file_name(name: &str, ext: &str) -> String {
    let mut name = name.replace(['/', '\\'], "_").trim().to_string();
    if name.is_empty() || name == "." || name == ".." {
        name = "file".into();
    }
    if !ext.is_empty() && !name.to_lowercase().ends_with(&format!(".{ext}")) {
        name.push('.');
        name.push_str(ext);
    }
    name
}

/// Thư mục cache của app: `$XDG_CACHE_HOME/zacord` hoặc `~/.cache/zacord`.
fn cache_root() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("zacord")
}

/// Hash URL (FNV-1a 64-bit, hex) làm tên thư mục cache — ổn định giữa các lần chạy.
/// Tải `url` về thư mục cache (theo hash URL, giữ tên file) — dùng chung cho "Mở file" (chọn ứng
/// dụng). Đã có trong cache thì trả ngay. Chạy BLOCKING → gọi ở luồng nền.
pub(crate) fn download_cached(url: &str, name: &str, ext: &str) -> Result<PathBuf, String> {
    if url.is_empty() || !url.starts_with("http") {
        return Err("File này không có đường dẫn tải.".into());
    }
    let dir = cache_root().join("files").join(url_hash(url));
    let path = dir.join(safe_file_name(if name.is_empty() { "file" } else { name }, &ext.to_lowercase()));
    if file_size(&path) > 0 {
        return Ok(path);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Không ghi được file tạm: {e}"))?;
    let (tx, _rx) = unbounded::<(u64, u64)>();
    download(url, &path, tx).map_err(|e| {
        if e.gone {
            "File không còn trên máy chủ Zalo (đã hết hạn lưu trữ).".to_string()
        } else {
            format!("Không tải được file: {}", e.message)
        }
    })?;
    Ok(path)
}

fn url_hash(url: &str) -> String {
    let h = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
    format!("{h:016x}")
}

/// Đường dẫn bản đã tải trong cache của `url` (nếu có) — trình phát âm thanh dùng để khỏi stream lại.
pub(crate) fn cached_path(url: &str, name: &str, ext: &str) -> Option<PathBuf> {
    let path = cache_root().join("files").join(url_hash(url)).join(safe_file_name(name, &ext.to_lowercase()));
    (file_size(&path) > 0).then_some(path)
}

/// Thư mục "Tải xuống" của người dùng: $XDG_DOWNLOAD_DIR → ~/.config/user-dirs.dirs → ~/Downloads → ~.
pub(crate) fn download_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs")) {
        for line in text.lines() {
            if let Some(value) = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=") {
                let value = value.trim().trim_matches('"');
                let dir = match value.strip_prefix("$HOME") {
                    Some(rest) => home.join(rest.trim_start_matches('/')),
                    None => PathBuf::from(value),
                };
                if dir.is_dir() {
                    return dir;
                }
            }
        }
    }
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }
}

/// Tìm file thực thi trong $PATH (QStandardPaths::findExecutable).
pub(crate) fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = crate::platform::exe_name(name);
    std::env::split_paths(&path).map(|dir| dir.join(&name)).find(|candidate| crate::platform::is_executable(candidate))
}

/// `file://` URL của một đường dẫn cục bộ (percent-encode các ký tự ngoài nhóm an toàn).
fn file_url(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Kích thước pixel của ảnh (đọc header, không decode toàn bộ). (0,0) nếu không đọc được.
fn dimensions(bytes: &[u8]) -> Size<u32> {
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .unwrap_or((0, 0));
    Size { width, height }
}

/// Một ảnh đã nạp (ảnh xem trước hoặc một trang PDF) + kích thước gốc.
type Page = (Arc<Image>, Size<u32>);

/// Đọc file ảnh cục bộ thành `Page`. Định dạng GPUI không nhận (tiff/ico…) thì thử decode bằng crate
/// `image` rồi mã hoá lại PNG.
fn load_image_file(path: &Path) -> Option<Page> {
    let bytes = std::fs::read(path).ok()?;
    if images::sniff_format(&bytes).is_some() {
        let size = dimensions(&bytes);
        return images::image_from_bytes(bytes).map(|image| (image, size));
    }
    let decoded = image::load_from_memory(&bytes).ok()?;
    let size = Size { width: decoded.width(), height: decoded.height() };
    let mut png = std::io::Cursor::new(Vec::new());
    decoded.write_to(&mut png, image::ImageFormat::Png).ok()?;
    images::image_from_bytes(png.into_inner()).map(|image| (image, size))
}

/// Lỗi tải file: `gone` = máy chủ trả 404/410 (file hết hạn lưu trữ).
struct DownloadError {
    gone: bool,
    message: String,
}

/// Tải `url` về `path` (ghi qua file tạm rồi rename — như QSaveFile). Báo tiến độ (đã tải, tổng) qua
/// `progress` khi biết tổng dung lượng.
fn download(url: &str, path: &Path, progress: UnboundedSender<(u64, u64)>) -> Result<(), DownloadError> {
    let fail = |message: String| DownloadError { gone: false, message };
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(60))
        .build();
    let resp = match agent.get(url).call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) => {
            return Err(DownloadError { gone: code == 404 || code == 410, message: format!("HTTP {code}") });
        }
        Err(e) => return Err(fail(e.to_string())),
    };
    let total = resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);

    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let result = (|| -> std::io::Result<u64> {
        let mut out = std::fs::File::create(&part)?;
        let mut reader = resp.into_reader();
        let mut buf = vec![0u8; 64 * 1024];
        let (mut got, mut last_permille) = (0u64, u64::MAX);
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
            got += n as u64;
            if total > 0 {
                let permille = got * 1000 / total;
                if permille != last_permille {
                    last_permille = permille;
                    let _ = progress.unbounded_send((got, total));
                }
            }
        }
        out.flush()?;
        Ok(got)
    })();
    match result {
        Ok(got) if got > 0 && (total == 0 || got >= total) && std::fs::rename(&part, path).is_ok() => Ok(()),
        Ok(0) => {
            let _ = std::fs::remove_file(&part);
            Err(fail("file rỗng".into()))
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&part);
            Err(fail("kết nối bị ngắt giữa chừng".into()))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(fail(e.to_string()))
        }
    }
}

/// Việc cần làm sau khi file đã có trên đĩa (tham số `then` của ensureDownloaded bản Qt).
#[derive(Clone, Copy)]
enum Then {
    Preview,
    OpenExternal,
    SaveAs,
}

/// Nội dung đang hiển thị (QStackedWidget của bản Qt).
enum View {
    /// Trang 0: trạng thái (đang tải / lỗi). `progress` = Some(0..=1) khi biết tổng dung lượng.
    Status { text: SharedString, busy: bool, progress: Option<f32> },
    /// Trang 1: một ảnh (fit khung).
    Image(Page),
    /// Trang 1: các trang PDF (cuộn dọc). `truncated` = chỉ hiện MAX_PDF_PAGES trang đầu.
    Pages { pages: Vec<Page>, truncated: bool },
    /// Trang 2: văn bản.
    Text { lines: Vec<SharedString>, truncated: Option<SharedString> },
    /// Bảng tính: các sheet + sheet đang xem + ô đang chọn (dòng, cột trong `rows`).
    Sheets { sheets: Vec<sheet_view::Sheet>, active: usize, selected: Option<(usize, usize)> },
    /// JSON đã định dạng + tô màu.
    Json { lines: Vec<JsonLine>, truncated: Option<SharedString> },
    /// Trang âm thanh: thẻ tên file + hàng điều khiển của trình phát toàn cục.
    Audio,
    /// Trang 3: không xem trước được.
    Info(SharedString),
}

pub struct FileViewer {
    focus_handle: FocusHandle,
    url: String,
    name: String,
    ext: String,
    size: i64,
    kind: Kind,
    local_path: Option<PathBuf>,
    downloading: bool,
    /// Thư mục tạm chứa trang PDF đã dựng / PDF chuyển từ Office — xoá khi viewer bị huỷ.
    tmp: Option<PathBuf>,
    view: View,
    /// HTML: đang xem MÃ NGUỒN thay vì trang đã dựng.
    html_source: bool,
    /// Cuộn dọc của khung nội dung (văn bản/JSON/trang) — dùng chung với minimap.
    scroll: ScrollHandle,
    minimap: minimap::MinimapState,
    /// Cuộn dọc của lưới bảng tính (uniform_list) — `base_handle` dùng cho minimap.
    sheet_scroll: gpui::UniformListScrollHandle,
    /// JSON là Postman Collection → nội dung (để "Nhập vào Postman").
    postman: Option<serde_json::Value>,
    postman_busy: bool,
    /// Dòng trạng thái của "Nhập vào Postman" (nội dung, là lỗi?).
    postman_status: Option<(SharedString, bool)>,
}

impl EventEmitter<AppEvent> for FileViewer {}

impl Focusable for FileViewer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for FileViewer {
    fn drop(&mut self) {
        if let Some(tmp) = self.tmp.take() {
            let _ = std::fs::remove_dir_all(tmp);
        }
    }
}

impl FileViewer {
    pub fn new(url: String, name: String, ext: String, size: i64, cx: &mut Context<Self>) -> Self {
        let ext = ext.to_lowercase();
        let kind = kind_for_ext(&ext);
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            url,
            name: if name.is_empty() { "Tệp".into() } else { name },
            ext,
            size,
            kind,
            local_path: None,
            downloading: false,
            tmp: None,
            view: View::Status { text: SharedString::default(), busy: false, progress: None },
            html_source: false,
            scroll: ScrollHandle::new(),
            sheet_scroll: gpui::UniformListScrollHandle::new(),
            minimap: minimap::MinimapState::default(),
            postman: None,
            postman_busy: false,
            postman_status: None,
        };
        if kind == Kind::Audio {
            // Không tải trước: mpv stream thẳng từ URL. Mở popup = nghe luôn, trừ khi đang có bài khác
            // phát dở (không cắt ngang danh sách phát chỉ vì người dùng mở popup để tải file).
            this.view = View::Audio;
            if !audio_player::player(cx).read(cx).is_playing() {
                this.play_audio(cx);
            }
        } else if kind == Kind::Other {
            this.show_info(format!("Không xem trước được định dạng {} trong ứng dụng.", this.ext.to_uppercase()));
        } else if size > MAX_AUTO_PREVIEW {
            this.show_info(format!("File lớn ({}) nên không tự tải để xem trước.", ui::human_size(size)));
        } else {
            this.ensure_downloaded(Then::Preview, cx);
        }
        this
    }

    /// Phát / tạm dừng file này bằng trình phát toàn cục (đóng popup vẫn phát tiếp).
    fn play_audio(&self, cx: &mut App) {
        if self.url.is_empty() || !self.url.starts_with("http") {
            return;
        }
        let track =
            Track { url: self.url.clone(), title: self.name.clone(), subtitle: String::new(), ext: self.ext.clone() };
        audio_player::player(cx).update(cx, |player, cx| player.play_single(track, cx));
    }

    fn show_status(&mut self, text: impl Into<SharedString>, busy: bool) {
        // busy: thanh tiến độ chạy vô định cho tới khi biết tổng dung lượng
        self.view = View::Status { text: text.into(), busy, progress: None };
    }

    /// Thẻ "không xem trước được" + nút hành động.
    fn show_info(&mut self, note: impl Into<SharedString>) {
        self.view = View::Info(note.into());
    }

    fn run_then(&mut self, then: Then, cx: &mut Context<Self>) {
        match then {
            Then::Preview => self.preview(cx),
            Then::OpenExternal => self.open_external(),
            Then::SaveAs => self.save_as(cx),
        }
        cx.notify();
    }

    /// Tải (nếu chưa có) rồi chạy `then`.
    fn ensure_downloaded(&mut self, then: Then, cx: &mut Context<Self>) {
        if self.local_path.as_deref().is_some_and(|p| file_size(p) > 0) {
            self.run_then(then, cx);
            return;
        }
        if self.downloading {
            return;
        }
        if self.url.is_empty() || !self.url.starts_with("http") {
            self.show_status("File này không có đường dẫn tải.", false);
            cx.notify();
            return;
        }
        // Cache theo hash URL: mở lại file cũ không tải lại.
        let dir = cache_root().join("files").join(url_hash(&self.url));
        let path = dir.join(safe_file_name(&self.name, &self.ext));
        if file_size(&path) > 0 {
            self.local_path = Some(path);
            self.run_then(then, cx);
            return;
        }
        if std::fs::create_dir_all(&dir).is_err() {
            self.show_status("Không ghi được file tạm để xem.", false);
            cx.notify();
            return;
        }

        self.downloading = true;
        self.show_status(format!("Đang tải {}…", self.name), true);
        cx.notify();

        let (tx, mut rx) = unbounded::<(u64, u64)>();
        let url = self.url.clone();
        let target = path.clone();
        let task = cx.background_spawn(async move { download(&url, &target, tx) });
        cx.spawn(async move |this, cx| {
            while let Some((got, total)) = rx.next().await {
                let updated = this.update(cx, |this, cx| {
                    if let View::Status { busy: true, progress, .. } = &mut this.view {
                        *progress = Some((got as f32 / total as f32).clamp(0.0, 1.0));
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
            let result = task.await;
            this.update(cx, |this, cx| {
                this.downloading = false;
                match result {
                    Ok(()) => {
                        this.local_path = Some(path);
                        this.run_then(then, cx);
                    }
                    Err(e) => {
                        this.show_status(
                            if e.gone {
                                "File không còn trên máy chủ Zalo (đã hết hạn lưu trữ).".to_string()
                            } else {
                                format!("Không tải được file: {}", e.message)
                            },
                            false,
                        );
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_external(&mut self) {
        if let Some(path) = &self.local_path {
            crate::platform::open_default(path.as_os_str());
        }
    }

    fn save_as(&mut self, cx: &mut Context<Self>) {
        let Some(src) = self.local_path.clone() else {
            return;
        };
        let suggested = src.file_name().map(|n| n.to_string_lossy().into_owned());
        let chosen = cx.prompt_for_new_path(&download_dir(), suggested.as_deref());
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(dst))) = chosen.await else {
                return;
            };
            cx.background_spawn(async move {
                if dst != src {
                    let _ = std::fs::remove_file(&dst);
                    let _ = std::fs::copy(&src, &dst);
                }
            })
            .await;
        })
        .detach();
    }

    /// Dựng nội dung theo `kind` (file đã ở `local_path`).
    fn preview(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.local_path.clone() else {
            return;
        };
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        let mut kind = self.kind;
        if kind == Kind::Unknown {
            // Không có đuôi → đoán theo nội dung: %PDF, ảnh decode được, hoặc văn bản (không có byte NUL).
            let mut head = Vec::new();
            if let Ok(f) = std::fs::File::open(&path) {
                let _ = f.take(4096).read_to_end(&mut head);
            }
            kind = if head.starts_with(b"%PDF") {
                Kind::Pdf
            } else if images::sniff_format(&head).is_some() || image::guess_format(&head).is_ok() {
                Kind::Image
            } else if !head.is_empty() && !head.contains(&0) {
                Kind::Text
            } else {
                Kind::Other
            };
        }
        match kind {
            Kind::Image => self.show_image(path, cx),
            Kind::Pdf => self.show_pdf(path, cx),
            Kind::Office => self.convert_office(path, cx),
            Kind::Sheet => self.show_sheets(path, cx),
            Kind::Text if is_html_ext(&self.ext) && !self.html_source => self.show_html(path, cx),
            Kind::Text if is_markdown_ext(&self.ext) && !self.html_source => self.show_markdown(path, cx),
            Kind::Text if !self.show_json(&path) => self.show_text(&path),
            Kind::Text => {}
            _ => self.show_info("Không xem trước được file này trong ứng dụng."),
        }
    }

    fn show_image(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.show_status("Đang mở ảnh…", true);
        ui::api(
            cx,
            move || load_image_file(&path),
            |this, page, cx| {
                match page {
                    Some(page) => this.view = View::Image(page),
                    None => this.show_info("Không giải mã được ảnh này trong ứng dụng."),
                }
                cx.notify();
            },
        );
    }

    /// Thư mục tạm của viewer (tạo khi cần lần đầu).
    fn tmp_dir(&mut self) -> Option<PathBuf> {
        if self.tmp.is_none() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("zacord-fv-{}-{nanos:x}", std::process::id()));
            std::fs::create_dir_all(&dir).ok()?;
            self.tmp = Some(dir);
        }
        self.tmp.clone()
    }

    fn show_pdf(&mut self, pdf: PathBuf, cx: &mut Context<Self>) {
        let Some(tool) = find_executable("pdftoppm") else {
            self.show_info("Cần cài poppler-utils (pdftoppm) để xem PDF trong ứng dụng.");
            return;
        };
        let Some(tmp) = self.tmp_dir() else {
            self.show_info("Không dựng được trang PDF.");
            return;
        };
        self.show_status("Đang dựng trang…", true);
        ui::api(
            cx,
            move || -> Option<Vec<Page>> {
                // -r 110: đủ nét ở bề rộng ~1000px; -l: giới hạn số trang để file dài không treo UI.
                let status = Command::new(tool)
                    .args(["-png", "-r", "110", "-l", &MAX_PDF_PAGES.to_string()])
                    .arg(&pdf)
                    .arg(tmp.join("page"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .ok()?;
                let mut files: Vec<PathBuf> = std::fs::read_dir(&tmp)
                    .ok()?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| {
                        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("page") && n.ends_with(".png"))
                    })
                    .collect();
                files.sort();
                if !status.success() || files.is_empty() {
                    return None;
                }
                Some(files.iter().filter_map(|f| load_image_file(f)).collect())
            },
            |this, pages, cx| {
                match pages {
                    Some(pages) if !pages.is_empty() => {
                        let truncated = pages.len() >= MAX_PDF_PAGES;
                        this.view = View::Pages { pages, truncated };
                    }
                    _ => this.show_info("Không dựng được trang PDF."),
                }
                cx.notify();
            },
        );
    }

    fn convert_office(&mut self, src: PathBuf, cx: &mut Context<Self>) {
        let Some(tool) = find_executable("soffice").or_else(|| find_executable("libreoffice")) else {
            self.show_info(format!("Cần LibreOffice để xem trước file {} trong ứng dụng.", self.ext.to_uppercase()));
            return;
        };
        let Some(out_dir) = self.tmp_dir() else {
            self.show_info("Không chuyển đổi được file để xem trước.");
            return;
        };
        self.show_status("Đang chuyển đổi để xem trước…", true);
        let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let pdf = out_dir.join(format!("{stem}.pdf"));
        ui::api(
            cx,
            move || {
                // Profile riêng: không đụng (và không bị chặn bởi) LibreOffice người dùng đang mở.
                let profile = file_url(&cache_root().join("lo-profile"));
                let _ = Command::new(tool)
                    .arg(format!("-env:UserInstallation={profile}"))
                    .args(["--headless", "--convert-to", "pdf", "--outdir"])
                    .arg(&out_dir)
                    .arg(&src)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                pdf.exists().then_some(pdf)
            },
            |this, pdf, cx| {
                match pdf {
                    Some(pdf) => this.show_pdf(pdf, cx),
                    None => this.show_info("Không chuyển đổi được file để xem trước."),
                }
                cx.notify();
            },
        );
    }

    /// HTML → dựng như trình duyệt bằng Chrome headless; không có Chrome / lỗi → hiện mã nguồn.
    fn show_html(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (Some(chrome), Some(tmp)) = (find_chrome(), self.tmp_dir()) else {
            self.html_source = true;
            self.show_text(&path);
            return;
        };
        self.show_status("Đang dựng trang web…", true);
        ui::api(
            cx,
            move || render_html_pages(&chrome, &path, &tmp).ok_or(path),
            |this, result, cx| {
                match result {
                    Ok(pages) => this.view = View::Pages { pages, truncated: false },
                    Err(path) => {
                        this.html_source = true;
                        this.show_text(&path);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Markdown → HTML (CSS kiểu GitHub) trong thư mục tạm → dựng như trang web.
    fn show_markdown(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(tmp) = self.tmp_dir() else {
            self.html_source = true;
            self.show_text(&path);
            return;
        };
        let md = String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).into_owned();
        let html = tmp.join("zacord-markdown.html");
        if std::fs::write(&html, sheet_view::markdown_to_html(&md, &self.name)).is_err() {
            self.html_source = true;
            self.show_text(&path);
            return;
        }
        self.show_html(html, cx);
    }

    /// Bảng tính → đọc ở nền bằng calamine; lỗi (file hỏng/định dạng lạ) → thử đường LibreOffice → PDF.
    fn show_sheets(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.show_status("Đang đọc bảng tính…", true);
        ui::api(
            cx,
            move || sheet_view::load(&path).map_err(|e| (e, path)),
            |this, result, cx| {
                match result {
                    Ok(sheets) => this.view = View::Sheets { sheets, active: 0, selected: None },
                    Err((_, path)) => this.convert_office(path, cx),
                }
                cx.notify();
            },
        );
    }

    fn select_sheet(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let View::Sheets { active, selected, sheets } = &mut self.view {
            if ix < sheets.len() {
                *active = ix;
                *selected = None;
                self.sheet_scroll.0.borrow().base_handle.set_offset(gpui::point(px(0.), px(0.)));
                cx.notify();
            }
        }
    }

    fn select_cell(&mut self, cell: (usize, usize), cx: &mut Context<Self>) {
        if let View::Sheets { selected, .. } = &mut self.view {
            *selected = Some(cell);
            cx.notify();
        }
    }

    /// Các dòng `range` của sheet đang xem (cho uniform_list — chỉ dựng phần đang hiện).
    fn render_sheet_rows(&self, range: std::ops::Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let View::Sheets { sheets, active, selected } = &self.view else { return Vec::new() };
        let Some(sheet) = sheets.get(*active) else { return Vec::new() };
        range
            .filter_map(|r| {
                let row = sheet.rows.get(r)?;
                let row_selected = selected.is_some_and(|(sr, _)| sr == r);
                let mut el = div().flex().flex_none().h(px(SHEET_ROW_H)).child(
                    div()
                        .w(px(SHEET_ROWNUM_W))
                        .h_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .pr(px(8.))
                        .border_r_1()
                        .border_b_1()
                        .border_color(rgb(theme::BORDER))
                        .bg(rgb(if row_selected { theme::BG_HOVER } else { theme::BG_PANEL }))
                        .text_color(rgb(if row_selected { theme::TEXT_BRIGHT } else { theme::TEXT_DIM }))
                        .text_size(px(11.))
                        .child(SharedString::from((sheet.origin.0 + r + 1).to_string())),
                );
                for (c, text) in row.iter().enumerate() {
                    let w = sheet.col_widths.get(c).copied().unwrap_or(80.0);
                    let is_sel = *selected == Some((r, c));
                    let numeric = !text.is_empty() && text.parse::<f64>().is_ok();
                    let shown: SharedString =
                        if text.contains('\n') { text.replace('\n', " ⏎ ").into() } else { text.clone() };
                    el = el.child(
                        div()
                            .id(("cell", r * sheet_view::MAX_COLS + c))
                            .w(px(w))
                            .h_full()
                            .flex_none()
                            .flex()
                            .items_center()
                            .when(numeric, |d| d.justify_end())
                            .px(px(6.))
                            .border_r_1()
                            .border_b_1()
                            .border_color(rgb(theme::BORDER))
                            .when(is_sel, |d| d.border_2().border_color(rgb(theme::GREEN)))
                            .overflow_hidden()
                            .child(div().truncate().child(shown))
                            .on_click(cx.listener(move |this, _, _, cx| this.select_cell((r, c), cx))),
                    );
                }
                Some(el.into_any_element())
            })
            .collect()
    }

    /// Lưới bảng tính: thanh ô đang chọn (tên ô + nội dung đầy đủ) · tiêu đề cột · các dòng · tab sheet.
    fn render_sheets(&self, cx: &mut Context<Self>) -> AnyElement {
        let View::Sheets { sheets, active, selected } = &self.view else { return div().into_any_element() };
        let Some(sheet) = sheets.get(*active) else { return div().into_any_element() };
        let total_w = SHEET_ROWNUM_W + sheet.col_widths.iter().sum::<f32>();
        let sel_col = selected.map(|(_, c)| c);

        // Thanh trên: "B5" | nội dung đầy đủ của ô (kể cả xuống dòng).
        let (cell_ref, cell_value) = match selected {
            Some((r, c)) => (
                format!("{}{}", sheet_view::col_name(sheet.origin.1 + c), sheet.origin.0 + r + 1),
                sheet.rows.get(*r).and_then(|row| row.get(*c)).cloned().unwrap_or_default(),
            ),
            None => (String::new(), SharedString::from("Bấm vào một ô để xem đầy đủ nội dung")),
        };
        let formula = div()
            .flex()
            .flex_none()
            .items_start()
            .gap(px(10.))
            .px(px(10.))
            .py(px(6.))
            .max_h(px(96.))
            .overflow_hidden()
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::BG_PANEL))
            .text_size(px(13.))
            .child(
                div()
                    .w(px(64.))
                    .flex_none()
                    .text_color(rgb(theme::TEXT_DIM))
                    .font_family(theme::FONT_MONO)
                    .child(SharedString::from(cell_ref)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(rgb(if selected.is_some() { theme::TEXT_BRIGHT } else { theme::TEXT_DIM }))
                    .child(cell_value),
            );

        let mut header = div().flex().flex_none().h(px(SHEET_ROW_H)).child(
            div()
                .w(px(SHEET_ROWNUM_W))
                .h_full()
                .flex_none()
                .border_r_1()
                .border_b_1()
                .border_color(rgb(theme::BORDER))
                .bg(rgb(theme::BG_PANEL)),
        );
        for (c, w) in sheet.col_widths.iter().enumerate() {
            let on = sel_col == Some(c);
            header = header.child(
                div()
                    .w(px(*w))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_r_1()
                    .border_b_1()
                    .border_color(rgb(theme::BORDER))
                    .bg(rgb(if on { theme::BG_HOVER } else { theme::BG_PANEL }))
                    .text_color(rgb(if on { theme::TEXT_BRIGHT } else { theme::TEXT_DIM }))
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(SharedString::from(sheet_view::col_name(sheet.origin.1 + c))),
            );
        }

        let grid = div()
            .id("fv-sheet-h")
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .overflow_x_scroll()
            .child(
                div()
                    .w(px(total_w.max(200.0)))
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(
                        gpui::uniform_list(
                            "fv-sheet-rows",
                            sheet.rows.len(),
                            cx.processor(|this, range: std::ops::Range<usize>, _window, cx| {
                                this.render_sheet_rows(range, cx)
                            }),
                        )
                        .track_scroll(&self.sheet_scroll)
                        .flex_1()
                        .min_h_0(),
                    ),
            );
        // Minimap: mỗi dòng một vạch, các ô liền nhau có dữ liệu gộp thành một đoạn (theo vị trí cột thật).
        let unit = (total_w / 110.0).max(1.0);
        let step = sheet.rows.len().div_ceil(1000).max(1);
        let map_lines: Vec<minimap::MapLine> = sheet
            .rows
            .iter()
            .step_by(step)
            .map(|row| {
                let mut segs: minimap::MapLine = Vec::new();
                let mut x = SHEET_ROWNUM_W;
                for (c, text) in row.iter().enumerate() {
                    let w = sheet.col_widths.get(c).copied().unwrap_or(80.0);
                    if !text.is_empty() {
                        let fill = (text.chars().count() as f32 * 7.4 + 12.0).min(w);
                        let (start, len) = ((x / unit) as usize, ((fill / unit).ceil() as usize).max(1));
                        match segs.last_mut() {
                            Some(last) if last.0 + last.1 + 1 >= start => last.1 = start + len - last.0,
                            _ => segs.push((start, len, theme::TEXT_MUTED)),
                        }
                    }
                    x += w;
                }
                segs
            })
            .collect();
        let sheet_map = minimap::lines(&self.minimap, &self.sheet_scroll.0.borrow().base_handle.clone(), map_lines);

        // Tab sheet (dưới cùng, như Excel) + ghi chú nếu bảng bị cắt bớt.
        let mut tabs = div()
            .id("fv-sheet-tabs")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .px(px(6.))
            .h(px(34.))
            .border_t_1()
            .border_color(rgb(theme::BORDER))
            .bg(rgb(theme::BG_PANEL))
            .overflow_x_scroll();
        for (ix, s) in sheets.iter().enumerate() {
            let on = ix == *active;
            tabs = tabs.child(
                div()
                    .id(("sheet-tab", ix))
                    .flex_none()
                    .px(px(12.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .text_size(px(13.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(rgb(theme::BG_SIDEBAR)).text_color(rgb(theme::GREEN)).font_weight(FontWeight::SEMIBOLD))
                    .when(!on, |d| d.text_color(rgb(theme::TEXT_MUTED)).hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .child(SharedString::from(s.name.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_sheet(ix, cx))),
            );
        }
        if sheet.truncated() {
            tabs = tabs.child(
                div().flex_none().pl(px(12.)).text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(
                    format!(
                        "Chỉ hiển thị {} × {} / {} dòng × {} cột",
                        sheet.rows.len(),
                        sheet.col_widths.len(),
                        sheet.total.0,
                        sheet.total.1
                    ),
                )),
            );
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_SIDEBAR))
            .text_color(rgb(theme::TEXT))
            .text_size(px(13.))
            .child(formula)
            .child(div().flex_1().min_h_0().flex().flex_row().child(grid).child(sheet_map))
            .child(tabs)
            .into_any_element()
    }

    /// Bật/tắt xem mã nguồn HTML.
    fn toggle_html_source(&mut self, cx: &mut Context<Self>) {
        self.html_source = !self.html_source;
        self.preview(cx);
        cx.notify();
    }

    /// JSON (đuôi .json hoặc nội dung parse được) → định dạng + tô màu. false = không phải JSON hợp lệ.
    fn show_json(&mut self, path: &Path) -> bool {
        let looks_json = self.ext == "json"
            || std::fs::read(path).ok().is_some_and(|b| {
                matches!(b.iter().find(|c| !c.is_ascii_whitespace()), Some(b'{') | Some(b'['))
            });
        if !looks_json || file_size(path) > MAX_TEXT_BYTES as u64 * 4 {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(path) else { return false };
        let text = text.trim_start_matches('\u{feff}');
        let Some((lines, cut)) = json_view::format(text, MAX_TEXT_LINES) else { return false };
        self.postman = serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .filter(json_view::is_postman_collection);
        let truncated = cut.then(|| SharedString::from(format!("… (đã cắt bớt — chỉ hiển thị {MAX_TEXT_LINES} dòng đầu)")));
        self.view = View::Json { lines, truncated };
        true
    }

    /// "Nhập vào Postman": có API key → nhập qua Postman API (desktop tự đồng bộ) rồi mở Postman; chưa
    /// có → hỏi key (bỏ trống = chép JSON vào clipboard + mở Postman để tự Import → dán).
    fn import_to_postman(&mut self, cx: &mut Context<Self>) {
        if self.postman.is_none() || self.postman_busy {
            return;
        }
        let key = settings::get_str(KEY_POSTMAN_API);
        if key.trim().is_empty() {
            self.ask_postman_key(None, cx);
        } else {
            self.import_with_key(key, cx);
        }
    }

    fn ask_postman_key(&mut self, note: Option<&str>, cx: &mut Context<Self>) {
        let hint = format!(
            "{}Dán Postman API key (Postman → ảnh đại diện → Settings → API keys → Generate API key). Key chỉ lưu trên máy này.\n\nBỏ trống để chép collection vào clipboard và mở Postman — bấm Import (Ctrl+O) rồi dán (Ctrl+V).",
            note.map(|n| format!("{n}\n\n")).unwrap_or_default()
        );
        let dialog = cx.new(|cx| PromptDialog::new("Nhập vào Postman", hint, "PMAK-…", "", "Nhập", cx));
        cx.subscribe(&dialog, |this, _, PromptResult(key): &PromptResult, cx| {
            let key = key.trim().to_string();
            if key.is_empty() {
                this.copy_postman_to_clipboard(cx);
            } else {
                settings::set(KEY_POSTMAN_API, serde_json::Value::String(key.clone()));
                this.import_with_key(key, cx);
            }
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    fn import_with_key(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(collection) = self.postman.clone() else { return };
        let name = json_view::collection_name(&collection);
        self.postman_busy = true;
        self.postman_status = Some((format!("Đang nhập \"{name}\" vào Postman…").into(), false));
        cx.notify();
        ui::api(
            cx,
            move || json_view::import_via_api(&key, &collection),
            move |this, result, cx| {
                this.postman_busy = false;
                match result {
                    Ok(created) => {
                        let shown = if created.is_empty() { name.clone() } else { created };
                        let opened = json_view::launch_postman();
                        this.postman_status = Some((
                            format!(
                                "Đã nhập \"{shown}\" vào Postman (workspace mặc định){}.",
                                if opened { " — đang mở Postman" } else { "" }
                            )
                            .into(),
                            false,
                        ));
                    }
                    Err(PostmanError::BadKey) => {
                        settings::set(KEY_POSTMAN_API, serde_json::Value::String(String::new()));
                        this.postman_status = Some(("Postman API key không hợp lệ hoặc đã hết hạn.".into(), true));
                        this.ask_postman_key(Some("API key cũ không hợp lệ hoặc đã hết hạn."), cx);
                    }
                    Err(PostmanError::Other(e)) => {
                        this.postman_status = Some((format!("Không nhập được vào Postman: {e}").into(), true));
                    }
                }
                cx.notify();
            },
        );
    }

    fn copy_postman_to_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(collection) = self.postman.as_ref() else { return };
        let text = serde_json::to_string_pretty(collection).unwrap_or_default();
        crate::clip_history::copy_text(text, cx);
        let opened = json_view::launch_postman();
        self.postman_status = Some((
            if opened {
                "Đã chép collection — trong Postman bấm Import (Ctrl+O) rồi dán (Ctrl+V).".into()
            } else {
                "Đã chép collection vào clipboard (không tìm thấy Postman desktop để mở).".into()
            },
            !opened,
        ));
        cx.notify();
    }

    fn show_text(&mut self, path: &Path) {
        let Ok(f) = std::fs::File::open(path) else {
            self.show_info("Không đọc được file.");
            return;
        };
        let mut bytes = Vec::new();
        if f.take(MAX_TEXT_BYTES as u64).read_to_end(&mut bytes).is_err() {
            self.show_info("Không đọc được file.");
            return;
        }
        let cut_bytes = file_size(path) > MAX_TEXT_BYTES as u64;
        let text = String::from_utf8_lossy(&bytes);
        let mut lines: Vec<SharedString> = text
            .lines()
            .take(MAX_TEXT_LINES + 1)
            .map(|l| SharedString::from(l.replace('\t', "    ")))
            .collect();
        let cut_lines = lines.len() > MAX_TEXT_LINES;
        lines.truncate(MAX_TEXT_LINES);
        let truncated = if cut_lines {
            Some(format!("… (đã cắt bớt — chỉ hiển thị {MAX_TEXT_LINES} dòng đầu)").into())
        } else if cut_bytes {
            Some(format!("… (đã cắt bớt — file dài hơn {} KB)", MAX_TEXT_BYTES / 1024).into())
        } else {
            None
        };
        self.view = View::Text { lines, truncated };
    }

    // ---- dựng giao diện ------------------------------------------------------------------

    /// Nút xám trên thanh tiêu đề (#FvBtn).
    fn top_button(id: &'static str, icon: &str, label: impl Into<SharedString>) -> Stateful<Div> {
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .px(px(12.))
            .py(px(6.))
            .rounded(px(4.))
            .bg(rgb(theme::GREY_BTN))
            .text_color(rgb(theme::WHITE))
            .text_size(px(13.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::GREY_BTN_HOVER)))
            .child(icons::icon(icon, 16.0, theme::WHITE))
            .child(label.into())
    }

    /// Thanh trên: tên + (EXT · dung lượng) | Tải về | Mở bằng ứng dụng khác | ✕
    fn render_top(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut meta = Vec::new();
        if !self.ext.is_empty() {
            meta.push(self.ext.to_uppercase());
        }
        if self.size > 0 {
            meta.push(ui::human_size(self.size));
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .pl(px(16.))
            .pr(px(10.))
            .py(px(10.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .truncate()
                            .child(self.name.clone()),
                    )
                    .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(meta.join(" · "))),
            )
            .when(self.postman.is_some(), |bar| {
                bar.child(
                    ui::primary_button(
                        "fv-postman",
                        if self.postman_busy { "Đang nhập…" } else { "Nhập vào Postman" },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.import_to_postman(cx))),
                )
            })
            .when((is_html_ext(&self.ext) || is_markdown_ext(&self.ext)) && self.local_path.is_some(), |bar| {
                bar.child(
                    Self::top_button("fv-html-src", "file", if self.html_source { "Xem trang" } else { "Mã nguồn" })
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_html_source(cx))),
                )
            })
            .child(
                Self::top_button("fv-save", "download", "Tải về")
                    .on_click(cx.listener(|this, _, _, cx| this.ensure_downloaded(Then::SaveAs, cx))),
            )
            // Mở trình quản lý file tại thư mục chứa file (bản đã tải để xem trước, kho media, hoặc tải tạm).
            .child(Self::top_button("fv-reveal", "folder", "Mở thư mục chứa").on_click(cx.listener(|this, _, _, _| {
                match &this.local_path {
                    Some(path) => super::focus::reveal_in_folder(path.clone()),
                    None => super::focus::reveal_media(this.url.clone(), this.name.to_string(), this.ext.clone()),
                }
            })))
            // Đã chọn "luôn mở file .xyz bằng …" → nút mở thẳng bằng ứng dụng đó.
            .when_some(super::open_with::saved_app(&self.ext), |bar, app| {
                bar.child(Self::top_button("fv-open-saved", "external", format!("Mở bằng {}", app.name)).on_click(
                    cx.listener(|this, _, _, cx| {
                        super::open_with::open_file(this.url.clone(), this.name.clone(), this.ext.clone(), false, cx)
                    }),
                ))
            })
            .child(
                Self::top_button("fv-open", "external", "Mở bằng ứng dụng khác").on_click(cx.listener(|this, _, _, cx| {
                    super::open_with::open_file(this.url.clone(), this.name.clone(), this.ext.clone(), true, cx)
                })),
            )
            .child(
                div()
                    .id("fv-close")
                    .size(px(32.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                    .child(icons::icon("close", 20.0, theme::TEXT))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
            )
    }

    /// Thanh tiến độ 320×6: vô định (khối trượt qua lại) hoặc theo tỉ lệ đã tải.
    fn progress_bar(progress: Option<f32>) -> AnyElement {
        let track = div()
            .relative()
            .w(px(PROGRESS_WIDTH))
            .h(px(6.))
            .flex_none()
            .rounded(px(3.))
            .bg(rgb(theme::BG_SIDEBAR))
            .overflow_hidden();
        let chunk = div().absolute().top_0().h_full().rounded(px(3.)).bg(rgb(theme::BLURPLE));
        match progress {
            Some(fraction) => track.child(chunk.left_0().w(px(PROGRESS_WIDTH * fraction))).into_any_element(),
            None => {
                const CHUNK: f32 = 96.0;
                track
                    .child(chunk.w(px(CHUNK)).with_animation(
                        "fv-indeterminate",
                        Animation::new(Duration::from_millis(1200)).repeat(),
                        |chunk, delta| chunk.left(px(delta * (PROGRESS_WIDTH + CHUNK) - CHUNK)),
                    ))
                    .into_any_element()
            }
        }
    }

    fn render_body(&self, width: f32, height: f32, cx: &mut Context<Self>) -> AnyElement {
        match &self.view {
            View::Status { text, busy, progress } => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .px(px(24.))
                .child(div().text_size(px(14.)).text_color(rgb(theme::TEXT)).text_center().child(text.clone()))
                .when(*busy, |d| d.child(Self::progress_bar(*progress)))
                .into_any_element(),

            View::Image((image, size)) => {
                // Trừ thanh tiêu đề + lề; không phóng to quá ảnh gốc.
                let (max_w, max_h) = ((width - 32.0).max(100.0), (height - 100.0).max(100.0));
                let (w, h) = if size.width == 0 || size.height == 0 {
                    (max_w, max_h)
                } else {
                    images::fit_size(*size, max_w, max_h)
                };
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(img(image.clone()).w(px(w)).h(px(h)).flex_none().object_fit(ObjectFit::Contain))
                    .into_any_element()
            }

            View::Pages { pages, truncated } => {
                let max_w = (width - 64.0).clamp(300.0, 1100.0);
                let map_pages: Vec<(Arc<Image>, f32)> = pages
                    .iter()
                    .map(|(image, size)| {
                        let aspect = if size.width == 0 { 1.414 } else { size.height as f32 / size.width as f32 };
                        (image.clone(), aspect)
                    })
                    .collect();
                let map = minimap::pages(&self.minimap, &self.scroll, map_pages, height - 80.0);
                let main = div()
                    .id("fv-pages")
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(12.))
                    .p(px(16.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(pages.iter().map(|(image, size)| {
                        let (w, h) = if size.width == 0 || size.height == 0 {
                            (max_w, max_w * 1.414)
                        } else {
                            images::fit_size(*size, max_w, f32::MAX)
                        };
                        img(image.clone()).w(px(w)).h(px(h)).flex_none().object_fit(ObjectFit::Contain)
                    }))
                    .when(*truncated, |d| {
                        d.child(div().flex_none().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(format!(
                            "Chỉ hiển thị {MAX_PDF_PAGES} trang đầu — bấm \"Mở bằng ứng dụng khác\" để xem toàn bộ."
                        )))
                    });
                with_minimap(main.into_any_element(), map)
            }

            View::Text { lines, truncated } => with_minimap(
                div()
                .id("fv-text")
                .size_full()
                .track_scroll(&self.scroll)
                .flex()
                .flex_col()
                .p(px(12.))
                .bg(rgb(theme::BG_SIDEBAR))
                .text_color(rgb(theme::TEXT))
                .text_size(px(13.))
                .line_height(px(19.))
                .font_family(theme::FONT_MONO)
                .overflow_y_scroll()
                .children(lines.iter().map(|line| div().flex_none().w_full().min_h(px(19.)).child(line.clone())))
                .when_some(truncated.clone(), |d, note| {
                    d.child(div().flex_none().pt(px(19.)).text_color(rgb(theme::TEXT_DIM)).child(note))
                })
                .into_any_element(),
                minimap::lines(
                    &self.minimap,
                    &self.scroll,
                    lines.iter().map(|l| minimap::plain_line(l, theme::TEXT_MUTED)).collect(),
                ),
            ),

            View::Sheets { .. } => self.render_sheets(cx),

            View::Json { lines, truncated } => {
                let gutter = lines.len().to_string().len();
                let map = minimap::lines(&self.minimap, &self.scroll, lines.iter().map(|l| l.map_segments()).collect());
                let main = div()
                    .id("fv-json")
                    .size_full()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .p(px(12.))
                    .bg(rgb(theme::BG_SIDEBAR))
                    .text_color(rgb(theme::TEXT))
                    .text_size(px(13.))
                    .line_height(px(19.))
                    .font_family(theme::FONT_MONO)
                    .overflow_y_scroll()
                    // Dòng trạng thái "Nhập vào Postman".
                    .when_some(self.postman_status.clone(), |d, (text, is_error)| {
                        d.child(
                            div()
                                .flex_none()
                                .mb(px(10.))
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(4.))
                                .font_family(theme::FONT_UI)
                                .bg(theme::alpha(if is_error { theme::RED } else { theme::BLURPLE }, 0.15))
                                .text_color(rgb(if is_error { theme::RED } else { theme::TEXT_BRIGHT }))
                                .child(text),
                        )
                    })
                    .children(lines.iter().enumerate().map(|(ix, line)| {
                        div()
                            .flex()
                            .flex_none()
                            .w_full()
                            .min_h(px(19.))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(gutter as f32 * 8.0 + 14.0))
                                    .pr(px(12.))
                                    .text_color(rgb(theme::TEXT_DISABLED))
                                    .child(SharedString::from(format!("{:>gutter$}", ix + 1))),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    StyledText::new(line.text.clone()).with_highlights(line.highlights()),
                                ),
                            )
                    }))
                    .when_some(truncated.clone(), |d, note| {
                        d.child(div().flex_none().pt(px(19.)).text_color(rgb(theme::TEXT_DIM)).child(note))
                    })
                    ;
                with_minimap(main.into_any_element(), map)
            }

            View::Audio => {
                let weak = cx.weak_entity();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(14.))
                    .px(px(24.))
                    .child(
                        div()
                            .size(px(96.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(10.))
                            .bg(rgb(theme::BLURPLE))
                            .child(icons::icon("music", 52.0, theme::WHITE)),
                    )
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .text_center()
                            .child(self.name.clone()),
                    )
                    .child(div().w(px(460.)).max_w_full().child(audio_player::inline_controls(
                        0,
                        &self.url,
                        move |_, cx| {
                            weak.update(cx, |this, cx| this.play_audio(cx)).ok();
                        },
                        cx,
                    )))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(theme::TEXT_DIM))
                            .text_center()
                            .child("Đóng cửa sổ này nhạc vẫn phát — điều khiển ở thanh phía trên khung chat."),
                    )
                    .into_any_element()
            }

            View::Info(note) => {
                let big = if self.ext.is_empty() {
                    "FILE".to_string()
                } else {
                    self.ext.chars().take(5).collect::<String>().to_uppercase()
                };
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(12.))
                    .px(px(24.))
                    .child(
                        div()
                            .size(px(96.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(10.))
                            .bg(rgb(theme::BLURPLE))
                            .text_color(rgb(theme::WHITE))
                            .text_size(px(22.))
                            .font_weight(FontWeight::BOLD)
                            .child(big),
                    )
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .text_center()
                            .child(self.name.clone()),
                    )
                    .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).text_center().child(note.clone()))
                    .child(
                        ui::primary_button("fv-open-default", "Mở bằng ứng dụng mặc định")
                            .font_weight(FontWeight::NORMAL)
                            .on_click(cx.listener(|this, _, _, cx| this.ensure_downloaded(Then::OpenExternal, cx))),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for FileViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Kích thước ~92% cửa sổ.
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) * 0.92).round();
        let height = (f32::from(viewport.height) * 0.92).round();

        div()
            .track_focus(&self.focus_handle)
            .w(px(width))
            .h(px(height))
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_RAIL))
            .rounded(px(8.))
            .shadow_lg()
            .overflow_hidden()
            .text_color(rgb(theme::TEXT))
            .text_size(px(14.))
            .occlude()
            .child(self.render_top(cx))
            .child(div().flex_1().min_h_0().w_full().child(self.render_body(width, height, cx)))
    }
}
