// SPDX-License-Identifier: GPL-3.0-or-later
//
// "Mở file" → chọn ứng dụng để mở (kiểu hộp thoại "Open With" của hệ thống):
//   - Tải file về cache (như FileViewer) rồi hỏi hệ thống loại MIME (`xdg-mime query filetype`).
//   - Liệt kê ứng dụng đăng ký cho loại đó (`gio mime`) — ứng dụng mặc định của hệ thống lên đầu; nút
//     "Hiện tất cả ứng dụng" để chọn app bất kỳ.
//   - Ô "Luôn mở file .xyz bằng ứng dụng này": lưu lựa chọn (settings `openWithDefaults`, theo đuôi file)
//     → lần sau "Mở file" mở thẳng, không hỏi nữa. "Mở bằng…" luôn hiện hộp chọn (đổi lựa chọn đã lưu).
//   - Mở bằng `gio launch <file .desktop> <file>` (đúng Exec/Terminal của ứng dụng).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, ObjectFit, SharedString, Window, div,
    img, prelude::*, px, rgb,
};
use serde_json::Value;

use crate::settings;
use crate::theme;
use crate::ui::file_viewer::download_cached;
use crate::ui::{self, AppEvent, icons, images};

const KEY_DEFAULTS: &str = "openWithDefaults"; // đuôi file → đường dẫn file .desktop

/// Một ứng dụng (từ file .desktop).
#[derive(Clone, Debug)]
pub struct AppEntry {
    pub desktop: PathBuf, // đường dẫn file .desktop (để `gio launch`)
    pub id: String,       // vd "libreoffice-calc.desktop"
    pub name: String,
    pub icon: Option<PathBuf>,
}

fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut dirs = vec![
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")),
        home.join(".local/share/flatpak/exports/share"),
    ];
    let system = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.extend(system.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop"));
    dirs.dedup();
    dirs
}

/// Đường dẫn file .desktop theo id (vd "org.gnome.Nautilus.desktop"), theo thứ tự ưu tiên XDG.
fn find_desktop(id: &str) -> Option<PathBuf> {
    data_dirs().into_iter().map(|d| d.join("applications").join(id)).find(|p| p.is_file())
}

/// Đọc nhóm [Desktop Entry]: Name (ưu tiên Name[vi]), Icon, NoDisplay/Hidden, Type, có Exec không.
fn parse_desktop(path: &Path) -> Option<AppEntry> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let (mut name, mut name_vi, mut icon, mut hidden, mut is_app, mut has_exec) =
        (String::new(), String::new(), String::new(), false, false, false);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "Name" => name = v.trim().to_string(),
            "Name[vi]" => name_vi = v.trim().to_string(),
            "Icon" => icon = v.trim().to_string(),
            "NoDisplay" | "Hidden" => hidden |= v.trim() == "true",
            "Type" => is_app = v.trim() == "Application",
            "Exec" => has_exec = !v.trim().is_empty(),
            _ => {}
        }
    }
    if !is_app || !has_exec || hidden {
        return None;
    }
    let id = path.file_name()?.to_string_lossy().into_owned();
    let name = if !name_vi.is_empty() { name_vi } else if !name.is_empty() { name } else { id.trim_end_matches(".desktop").to_string() };
    Some(AppEntry { desktop: path.to_path_buf(), id, name, icon: resolve_icon(&icon) })
}

/// Tìm file ảnh của icon theo tên (theme hicolor + pixmaps); đường dẫn tuyệt đối thì dùng luôn.
fn resolve_icon(icon: &str) -> Option<PathBuf> {
    if icon.is_empty() {
        return None;
    }
    let p = Path::new(icon);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    const SIZES: [&str; 7] = ["48x48", "64x64", "128x128", "256x256", "32x32", "512x512", "scalable"];
    for dir in data_dirs() {
        for size in SIZES {
            for ext in ["png", "svg"] {
                let candidate = dir.join("icons/hicolor").join(size).join("apps").join(format!("{icon}.{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        for ext in ["png", "svg"] {
            let candidate = dir.join("pixmaps").join(format!("{icon}.{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Loại MIME của file (hệ thống quyết định theo đuôi + nội dung).
fn mime_of(path: &Path) -> String {
    Command::new("xdg-mime")
        .args(["query", "filetype"])
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "application/octet-stream".into())
}

/// Ứng dụng cho loại `mime`: (id mặc định của hệ thống, danh sách — mặc định đứng đầu).
fn apps_for_mime(mime: &str) -> (Option<String>, Vec<AppEntry>) {
    let out = Command::new("gio")
        .args(["mime", mime])
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut default = None;
    let mut ids: Vec<String> = Vec::new();
    for line in out.lines() {
        if let Some((_, tail)) = line.split_once("”: ").or_else(|| line.split_once("\": ")) {
            if line.starts_with("Default application") {
                default = Some(tail.trim().to_string());
                ids.push(tail.trim().to_string());
            }
        } else if line.starts_with('\t') || line.starts_with("  ") {
            let id = line.trim().to_string();
            if id.ends_with(".desktop") && !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let apps = dedupe(ids.iter().filter_map(|id| find_desktop(id)).filter_map(|p| parse_desktop(&p)).collect());
    (default, apps)
}

/// Mọi ứng dụng hiển thị được (NoDisplay=false), sắp theo tên.
fn all_apps() -> Vec<AppEntry> {
    let mut seen: HashMap<String, AppEntry> = HashMap::new();
    for dir in data_dirs() {
        let Ok(entries) = std::fs::read_dir(dir.join("applications")) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            let id = e.file_name().to_string_lossy().into_owned();
            if !id.ends_with(".desktop") || seen.contains_key(&id) {
                continue; // thư mục đứng trước (người dùng) ưu tiên
            }
            if let Some(app) = parse_desktop(&path) {
                seen.insert(id, app);
            }
        }
    }
    let mut apps: Vec<AppEntry> = seen.into_values().collect();
    apps.sort_by_key(|a| ui::fold_vn(&a.name));
    dedupe(apps)
}

/// Bỏ ứng dụng trùng TÊN (cùng app cài 2 kiểu: deb + snap/flatpak, vd 2 dòng "Firefox"), giữ bản đầu.
fn dedupe(apps: Vec<AppEntry>) -> Vec<AppEntry> {
    let mut seen = std::collections::HashSet::new();
    apps.into_iter().filter(|a| seen.insert(ui::fold_vn(&a.name))).collect()
}

/// Đường dẫn file .desktop theo id (dùng cho focus: trình duyệt mặc định).
pub fn find_desktop_path(id: &str) -> Option<PathBuf> {
    find_desktop(id)
}

/// Mở `file` bằng ứng dụng `app` (.desktop) rồi đưa cửa sổ của nó lên trước (xem `focus`): Wayland →
/// cầu nối xdg-activation; X11 (hoặc cầu nối không dùng được) → chạy thẳng + kích hoạt cửa sổ.
/// `target` = đường dẫn file cục bộ HOẶC URL (liên kết).
fn launch(app: &Path, target: &str, cx: &mut App) -> Result<(), String> {
    if super::focus::is_wayland() && super::focus::launch_via_activation(app, target, cx) {
        return Ok(());
    }
    super::focus::launch_and_raise(super::focus::hints_from_desktop(app), || spawn_gio(app, target))
}

fn spawn_gio(app: &Path, file: &str) -> Result<(), String> {
    Command::new("gio")
        .arg("launch")
        .arg(app)
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Không mở được ứng dụng: {e}"))
}

fn ext_key(ext: &str) -> String {
    let e = ext.trim().trim_start_matches('.').to_lowercase();
    if e.is_empty() { "*".into() } else { e }
}

/// Ứng dụng đã lưu "luôn mở bằng" cho đuôi `ext` (nếu file .desktop vẫn còn).
fn saved_default(ext: &str) -> Option<PathBuf> {
    settings::get(KEY_DEFAULTS)
        .and_then(|v| v.get(ext_key(ext)).and_then(Value::as_str).map(PathBuf::from))
        .filter(|p| p.is_file())
}

/// Ứng dụng đã lưu "luôn mở bằng" cho đuôi `ext` (tên + icon, để hiện nút "Mở bằng Firefox").
/// Cache theo đường dẫn .desktop — gọi được trong `render` mỗi khung hình.
pub fn saved_app(ext: &str) -> Option<AppEntry> {
    use std::sync::{LazyLock, Mutex};
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, Option<AppEntry>>>> = LazyLock::new(Default::default);
    let path = saved_default(ext)?;
    let mut cache = CACHE.lock().ok()?;
    cache.entry(path.clone()).or_insert_with(|| parse_desktop(&path)).clone()
}

fn save_default(ext: &str, app: Option<&Path>) {
    let mut map = settings::get(KEY_DEFAULTS).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    match app {
        Some(app) => map.insert(ext_key(ext), Value::String(app.to_string_lossy().into_owned())),
        None => map.remove(&ext_key(ext)),
    };
    settings::set(KEY_DEFAULTS, Value::Object(map));
}

/// Khoá "luôn mở bằng" dành cho LIÊN KẾT (thay cho đuôi file).
pub const LINK_KEY: &str = "@link";

/// "Mở liên kết": đã lưu trình duyệt/ứng dụng cho liên kết (và `!force_chooser`) → mở thẳng; ngược lại hộp chọn.
pub fn open_link(url: String, title: String, force_chooser: bool, cx: &mut App) {
    open_file(url, title, LINK_KEY.to_string(), force_chooser, cx);
}

/// "Mở file": đã lưu ứng dụng cho loại này (và `!force_chooser`) → tải + mở thẳng; ngược lại hiện hộp chọn.
pub fn open_file(url: String, name: String, ext: String, force_chooser: bool, cx: &mut App) {
    let dialog = cx.new(|cx| OpenWithDialog::new(url, name, ext, force_chooser, cx));
    ui::open_modal(dialog, cx);
}

enum Phase {
    Loading(SharedString),
    Ready,
    Error(SharedString),
}

pub struct OpenWithDialog {
    focus_handle: FocusHandle,
    name: String,
    ext: String,
    is_link: bool,
    target: Option<String>, // file đã tải (đường dẫn) hoặc URL liên kết
    mime: String,
    phase: Phase,
    apps: Vec<AppEntry>,       // ứng dụng cho loại file này
    all: Option<Vec<AppEntry>>, // "Hiện tất cả ứng dụng" (nạp khi cần)
    show_all: bool,
    selected: Option<PathBuf>, // file .desktop đang chọn
    remember: bool,
    has_saved: bool,
}

impl EventEmitter<AppEvent> for OpenWithDialog {}

impl Focusable for OpenWithDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OpenWithDialog {
    fn new(url: String, name: String, ext: String, force_chooser: bool, cx: &mut Context<Self>) -> Self {
        let saved = saved_default(&ext);
        let has_saved = saved.is_some();
        let direct = if force_chooser { None } else { saved.clone() };
        let (n, e) = (name.clone(), ext.clone());
        let is_link = ext == LINK_KEY;
        ui::api(
            cx,
            move || {
                // Liên kết: không tải gì; ứng dụng = những app nhận x-scheme-handler (trình duyệt…).
                let (target, mime) = if is_link {
                    let scheme = url.split(':').next().unwrap_or("https").to_lowercase();
                    (url.clone(), format!("x-scheme-handler/{scheme}"))
                } else {
                    let path = download_cached(&url, &n, &e)?;
                    let mime = if direct.is_some() { String::new() } else { mime_of(&path) };
                    (path.to_string_lossy().into_owned(), mime)
                };
                if direct.is_some() {
                    return Ok((target, String::new(), None, Vec::new()));
                }
                let (default, apps) = apps_for_mime(&mime);
                Ok::<_, String>((target, mime, default, apps))
            },
            move |this: &mut Self, result, cx| {
                match result {
                    Err(e) => this.phase = Phase::Error(e.into()),
                    Ok((path, mime, default, apps)) => {
                        let path: String = path;
                        // Đã lưu lựa chọn → mở thẳng rồi đóng hộp thoại.
                        if let (Some(app), false) = (saved.as_ref(), force_chooser) {
                            match launch(app, &path, cx) {
                                Ok(()) => {
                                    cx.emit(AppEvent::CloseModal);
                                    return;
                                }
                                Err(e) => this.phase = Phase::Error(e.into()),
                            }
                        } else {
                            // Chọn sẵn: ứng dụng đã lưu → mặc định hệ thống → ứng dụng đầu tiên.
                            this.selected = saved
                                .clone()
                                .filter(|s| apps.iter().any(|a| &a.desktop == s))
                                .or_else(|| default.and_then(|d| apps.iter().find(|a| a.id == d)).map(|a| a.desktop.clone()))
                                .or_else(|| apps.first().map(|a| a.desktop.clone()));
                            this.show_all = apps.is_empty();
                            if this.show_all {
                                this.all = Some(all_apps());
                            }
                            this.apps = apps;
                            this.mime = mime;
                            this.phase = Phase::Ready;
                        }
                        this.target = Some(path);
                    }
                }
                cx.notify();
            },
        );
        Self {
            focus_handle: cx.focus_handle(),
            name,
            ext,
            is_link,
            target: None,
            mime: String::new(),
            phase: Phase::Loading(if is_link { "Đang tìm ứng dụng…".into() } else { "Đang tải file…".into() }),
            apps: Vec::new(),
            all: None,
            show_all: false,
            selected: None,
            // Đã lưu lựa chọn cho loại file này → ô "Luôn mở…" tick sẵn (bỏ tick + Mở = xoá lựa chọn).
            remember: has_saved,
            has_saved,
        }
    }

    fn toggle_all(&mut self, cx: &mut Context<Self>) {
        self.show_all = !self.show_all;
        if self.show_all && self.all.is_none() {
            self.all = Some(all_apps());
        }
        cx.notify();
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        let (Some(app), Some(path)) = (self.selected.clone(), self.target.clone()) else { return };
        if self.remember {
            save_default(&self.ext, Some(&app));
        } else if self.has_saved {
            save_default(&self.ext, None);
        }
        match launch(&app, &path, cx) {
            Ok(()) => cx.emit(AppEvent::CloseModal),
            Err(e) => {
                self.phase = Phase::Error(e.into());
                cx.notify();
            }
        }
    }

    fn forget_saved(&mut self, cx: &mut Context<Self>) {
        save_default(&self.ext, None);
        self.has_saved = false;
        self.remember = false;
        cx.notify();
    }

    fn app_row(&self, ix: usize, app: &AppEntry, cx: &mut Context<Self>) -> AnyElement {
        let on = self.selected.as_ref() == Some(&app.desktop);
        let icon: AnyElement = match &app.icon {
            Some(path) => img(path.clone()).size(px(32.)).flex_none().object_fit(ObjectFit::Contain).into_any_element(),
            None => images::avatar("", &app.name, 32.0, cx),
        };
        let desktop = app.desktop.clone();
        div()
            .id(("open-with-app", ix))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(12.))
            .px(px(10.))
            .py(px(7.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(on, |d| d.bg(theme::alpha(theme::BLURPLE, 0.28)))
            .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
            .child(icon)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(if on { theme::WHITE } else { theme::TEXT }))
                    .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                    .child(SharedString::from(app.name.clone())),
            )
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                this.selected = Some(desktop.clone());
                cx.notify();
                // Bấm đúp = mở luôn.
                if event.click_count() >= 2 {
                    this.confirm(cx);
                }
            }))
            .into_any_element()
    }
}

impl Render for OpenWithDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ext_label = if self.ext.is_empty() { "này".to_string() } else { format!(".{}", self.ext.to_lowercase()) };
        let remember_label = if self.is_link {
            "Luôn mở liên kết bằng ứng dụng này".to_string()
        } else {
            format!("Luôn mở file {ext_label} bằng ứng dụng này")
        };
        let mut list = div().id("open-with-list").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(2.)).p(px(8.));
        match &self.phase {
            Phase::Loading(text) => {
                list = list.child(div().p(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(text.clone()));
            }
            Phase::Error(text) => {
                list = list.child(div().p(px(12.)).text_color(rgb(theme::RED)).child(text.clone()));
            }
            Phase::Ready => {
                let source: Vec<AppEntry> =
                    if self.show_all { self.all.clone().unwrap_or_default() } else { self.apps.clone() };
                if source.is_empty() {
                    list = list.child(div().p(px(12.)).text_color(rgb(theme::TEXT_DIM)).child("Không tìm thấy ứng dụng nào."));
                }
                for (ix, app) in source.iter().enumerate() {
                    list = list.child(self.app_row(ix, app, cx));
                }
            }
        }
        let ready = matches!(self.phase, Phase::Ready);
        let can_open = ready && self.selected.is_some();
        let remember = self.remember;

        ui::dialog_card(440.)
            .h(px(560.))
            .bg(rgb(theme::BG_SIDEBAR))
            .track_focus(&self.focus_handle)
            .child(ui::dialog_header("Mở bằng ứng dụng", cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(px(2.))
                    .px(px(16.))
                    .pt(px(10.))
                    .child(
                        div()
                            .truncate()
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(self.name.clone())),
                    )
                    .when(!self.mime.is_empty(), |d| {
                        d.child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(self.mime.clone())))
                    }),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(px(10.))
                    .p(px(12.))
                    .border_t_1()
                    .border_color(rgb(theme::BORDER))
                    // Luôn mở loại file này bằng ứng dụng đã chọn.
                    .child(
                        div()
                            .id("open-with-remember")
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .cursor_pointer()
                            .child(
                                div()
                                    .size(px(18.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(4.))
                                    .border_1()
                                    .map(|d| {
                                        if remember {
                                            d.bg(rgb(theme::BLURPLE))
                                                .border_color(rgb(theme::BLURPLE))
                                                .child(icons::icon("check", 14.0, theme::WHITE))
                                        } else {
                                            d.border_color(rgb(theme::TEXT_FAINT))
                                        }
                                    }),
                            )
                            .child(
                                div()
                                    .text_color(rgb(theme::TEXT))
                                    .child(SharedString::from(remember_label)),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.remember = !this.remember;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                ui::ghost_button(
                                    "open-with-all",
                                    if self.show_all { "Chỉ ứng dụng phù hợp" } else { "Hiện tất cả ứng dụng" },
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx))),
                            )
                            .when(self.has_saved, |d| {
                                d.child(
                                    ui::ghost_button("open-with-forget", "Bỏ lựa chọn đã lưu")
                                        .on_click(cx.listener(|this, _, _, cx| this.forget_saved(cx))),
                                )
                            }),
                    )
                    // Hàng nút chính riêng → "Mở" không bao giờ bị đẩy ra ngoài khung.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                ui::ghost_button("open-with-cancel", "Huỷ")
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                            )
                            .child(
                                ui::primary_button("open-with-ok", "Mở")
                                    .when(!can_open, |b| b.opacity(0.5))
                                    .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_keys() {
        assert_eq!(ext_key(".XLSX"), "xlsx");
        assert_eq!(ext_key(""), "*");
    }

    /// Chạy trên máy có gio: `cargo test open_with -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn lists_apps_for_spreadsheet() {
        let (default, apps) = apps_for_mime("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet");
        println!("default={default:?}");
        for a in &apps {
            println!("{} | {} | icon={:?}", a.id, a.name, a.icon);
        }
        assert!(!apps.is_empty());
        println!("all apps: {}", all_apps().len());
    }
}
