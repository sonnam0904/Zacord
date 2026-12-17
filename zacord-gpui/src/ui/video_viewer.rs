// SPDX-License-Identifier: GPL-3.0-or-later
//
// VideoViewer — lightbox PHÁT VIDEO ngay trong app (cùng kiểu với ImageViewer).
//
// GPUI không có widget video → nhúng `mpv` vào một cửa sổ con X11 đặt đúng vùng khung video của
// popup (`mpv --wid=<cửa sổ con>`): mpv tự giải mã (hwdec), phát tiếng, và vẽ thanh điều khiển OSC
// (play/pause, tua, âm lượng) — bấm chuột thẳng lên video được. Cửa sổ con bám theo khung mỗi lần vẽ
// (đổi cỡ cửa sổ app). Phím: Space = dừng/phát, ←/→ = tua 5s, ↑/↓ = âm lượng (gửi qua IPC của mpv);
// Esc đóng popup như mọi modal. Đóng popup → kill mpv + huỷ cửa sổ con.
//
// Wayland (không nhúng được cửa sổ con) → mpv mở cửa sổ riêng.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use gpui::{
    App, Bounds, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Pixels, SharedString, Window, canvas,
    div, prelude::*, px, rgb, rgba,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, Window as XWindow, WindowClass};
use x11rb::rust_connection::RustConnection;

use crate::theme;
use crate::ui::{self, AppEvent, icons, images};

/// Cửa sổ con X11 chứa mpv.
struct Embed {
    conn: RustConnection,
    window: u32,
    /// Vùng (pixel thật) đang đặt — chỉ cấu hình lại khi đổi.
    rect: (i32, i32, u32, u32),
}

pub struct VideoViewer {
    focus_handle: FocusHandle,
    url: String,
    poster: String,
    title: SharedString,
    embed: Option<Embed>,
    mpv: Option<Child>,
    socket: PathBuf,
    /// Đã thử khởi động (thành công hay không) — không thử lại mỗi khung hình.
    started: bool,
    /// mpv chạy cửa sổ riêng (Wayland / không nhúng được).
    external: bool,
    error: Option<SharedString>,
}

impl EventEmitter<AppEvent> for VideoViewer {}

impl Focusable for VideoViewer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for VideoViewer {
    fn drop(&mut self) {
        if let Some(mut child) = self.mpv.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(e) = self.embed.take() {
            let _ = e.conn.destroy_window(e.window);
            let _ = e.conn.flush();
        }
        crate::platform::ipc_cleanup(&self.socket);
    }
}

/// Cửa sổ top-level X11 của chính tiến trình này (theo _NET_WM_PID), ưu tiên cửa sổ có cỡ = `want`.
fn find_own_window(conn: &RustConnection, screen: usize, want: (u32, u32)) -> Option<XWindow> {
    let root = conn.setup().roots.get(screen)?.root;
    let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok().map(|r| r.atom);
    let (list_atom, pid_atom) = (atom("_NET_CLIENT_LIST")?, atom("_NET_WM_PID")?);
    let list = conn.get_property(false, root, list_atom, AtomEnum::WINDOW, 0, 4096).ok()?.reply().ok()?;
    let pid = std::process::id();
    let mut best: Option<(XWindow, u64)> = None;
    for w in list.value32()? {
        let Some(p) = conn
            .get_property(false, w, pid_atom, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
        else {
            continue;
        };
        if p != pid {
            continue;
        }
        let Some(geo) = conn.get_geometry(w).ok().and_then(|c| c.reply().ok()) else { continue };
        let (gw, gh) = (geo.width as u32, geo.height as u32);
        // Khớp cỡ viewport → điểm cao nhất; còn lại theo diện tích.
        let score = if gw.abs_diff(want.0) <= 2 && gh.abs_diff(want.1) <= 2 { u64::MAX } else { gw as u64 * gh as u64 };
        if best.is_none_or(|(_, s)| score > s) {
            best = Some((w, score));
        }
    }
    best.map(|(w, _)| w)
}


impl VideoViewer {
    pub fn new(url: String, poster: String, title: String, cx: &mut Context<Self>) -> Self {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Theo dõi mpv: thoát vì lỗi (link hết hạn / không đọc được) → gỡ khung nhúng + báo lỗi;
        // thoát bình thường (bấm q trong mpv) → đóng popup.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(500)).await;
                let Ok(done) = this.update(cx, |v, cx| v.poll_mpv(cx)) else { break };
                if done {
                    break;
                }
            }
        })
        .detach();
        VideoViewer {
            focus_handle: cx.focus_handle(),
            url,
            poster,
            title: if title.is_empty() { "Video".into() } else { title.into() },
            embed: None,
            mpv: None,
            socket: crate::platform::ipc_path(&format!("zacord-video-{}-{n}", std::process::id())),
            started: false,
            external: false,
            error: None,
        }
    }

    /// mpv đã thoát chưa? `true` = thôi theo dõi (đã xử lý xong / không có mpv để theo dõi nữa).
    fn poll_mpv(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(child) = self.mpv.as_mut() else {
            // Chưa khởi động (chờ lần vẽ đầu) → theo dõi tiếp; lỗi khởi động → thôi.
            return self.started;
        };
        let Ok(Some(status)) = child.try_wait() else { return false };
        self.mpv = None;
        if let Some(e) = self.embed.take() {
            let _ = e.conn.destroy_window(e.window);
            let _ = e.conn.flush();
        }
        if status.success() {
            cx.emit(AppEvent::CloseModal);
        } else {
            self.external = false;
            self.error = Some(
                if self.url.starts_with("http") {
                    "Không phát được video — link trên Zalo đã hết hạn hoặc không còn (Zalo chỉ giữ ảnh / video một thời gian)."
                } else {
                    "Không phát được video — file trên máy bị lỗi hoặc không đọc được."
                }
                .into(),
            );
            cx.notify();
        }
        true
    }

    /// Gửi lệnh tới mpv qua IPC (bỏ qua nếu chưa sẵn sàng).
    fn command(&self, args: serde_json::Value) {
        if let Ok(mut s) = crate::platform::ipc_connect(&self.socket) {
            let _ = writeln!(s, "{}", serde_json::json!({ "command": args }));
        }
    }

    fn spawn_mpv(&mut self, wid: Option<u32>) {
        let Some(exe) = super::file_viewer::find_executable("mpv") else {
            self.error = Some("Cần cài mpv để xem video trong ứng dụng (sudo apt install mpv).".into());
            return;
        };
        crate::platform::ipc_cleanup(&self.socket);
        let mut command = Command::new(exe);
        command
            .args([
                "--no-terminal",
                "--no-config",
                "--ytdl=no",
                "--keep-open=yes",
                "--osc=yes",
                "--force-window=immediate",
                "--hwdec=auto-safe",
                "--cursor-autohide=1500",
                "--input-default-bindings=yes",
                "--audio-client-name=Zacord",
                "--title=Zacord — Video",
            ])
            .arg(format!("--input-ipc-server={}", self.socket.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Chạy thử tự động (dev) → không phát tiếng.
        if std::env::var_os("ZACORD_TEST_MUTE").is_some() {
            command.arg("--mute=yes");
        }
        if let Some(wid) = wid {
            command.arg(format!("--wid={wid}"));
        }
        command.arg("--").arg(&self.url);
        // App chết bất thường → mpv bị kết thúc theo (không để video phát mồ côi).
        crate::platform::die_with_parent(&mut command);
        crate::platform::no_console(&mut command);
        match command.spawn() {
            Ok(child) => self.mpv = Some(child),
            Err(e) => self.error = Some(format!("Không khởi động được mpv: {e}").into()),
        }
    }

    /// Gọi mỗi lần vẽ với vùng khung video: lần đầu tạo cửa sổ con + chạy mpv, sau đó bám theo vùng.
    fn sync(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        let scale = window.scale_factor();
        let rect = (
            (f32::from(bounds.origin.x) * scale).round() as i32,
            (f32::from(bounds.origin.y) * scale).round() as i32,
            ((f32::from(bounds.size.width) * scale).round() as u32).max(1),
            ((f32::from(bounds.size.height) * scale).round() as u32).max(1),
        );
        if let Some(e) = &mut self.embed {
            if e.rect != rect {
                e.rect = rect;
                let aux = ConfigureWindowAux::new().x(rect.0).y(rect.1).width(rect.2).height(rect.3);
                let _ = e.conn.configure_window(e.window, &aux);
                let _ = e.conn.flush();
            }
            return;
        }
        if self.started {
            return;
        }
        self.started = true;
        if self.url.is_empty() {
            self.error = Some("Video không có đường dẫn để phát.".into());
            return;
        }
        // GPUI (bản đang dùng) chưa cài raw-window-handle cho X11 → tự tìm cửa sổ của app qua
        // _NET_WM_PID, chọn cửa sổ khớp cỡ viewport (app có thể có nhiều cửa sổ).
        let viewport = window.viewport_size();
        let want = (
            (f32::from(viewport.width) * scale).round() as u32,
            (f32::from(viewport.height) * scale).round() as u32,
        );
        let embed = x11rb::connect(None).ok().and_then(|(conn, screen)| {
            let parent = find_own_window(&conn, screen, want)?;
            let id = conn.generate_id().ok()?;
            // Nền ĐEN ĐẶC: cửa sổ GPUI là ARGB 32-bit → pixel 0 = trong suốt hoàn toàn, mpv chưa/không
            // vẽ (đang tải, link hết hạn…) là nhìn xuyên xuống app bên dưới.
            let depth = conn.get_geometry(parent).ok()?.reply().ok()?.depth;
            let aux = CreateWindowAux::new().background_pixel(if depth == 32 { 0xFF00_0000 } else { 0 });
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                parent,
                rect.0 as i16,
                rect.1 as i16,
                rect.2 as u16,
                rect.3 as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &aux,
            )
            .ok()?;
            conn.map_window(id).ok()?;
            conn.flush().ok()?;
            Some(Embed { conn, window: id, rect })
        });
        match embed {
            Some(e) => {
                let wid = e.window;
                self.embed = Some(e);
                self.spawn_mpv(Some(wid));
            }
            None => {
                self.external = true;
                self.spawn_mpv(None);
            }
        }
    }

    fn on_key(&mut self, e: &KeyDownEvent) {
        use serde_json::json;
        match e.keystroke.key.as_str() {
            "space" => self.command(json!(["cycle", "pause"])),
            "left" => self.command(json!(["seek", -5])),
            "right" => self.command(json!(["seek", 5])),
            "up" => self.command(json!(["add", "volume", 5])),
            "down" => self.command(json!(["add", "volume", -5])),
            "m" => self.command(json!(["cycle", "mute"])),
            _ => {}
        }
    }
}

impl Render for VideoViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) * 0.92).round();
        let height = (f32::from(viewport.height) * 0.92).round();
        let url = self.url.clone();
        let this = cx.entity().downgrade();

        let stage: gpui::AnyElement = if let Some(err) = self.error.clone() {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .child(icons::icon("video", 48.0, theme::TEXT_DIM))
                .child(div().text_size(px(15.)).text_color(rgb(theme::TEXT_BRIGHT)).child(err))
                .into_any_element()
        } else if self.external {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .when(!self.poster.is_empty(), |d| d.child(images::contain(&self.poster, 480.0, 300.0, cx)))
                .child(div().text_size(px(14.)).text_color(rgb(theme::TEXT_MUTED)).child("Video đang phát trong cửa sổ mpv."))
                .into_any_element()
        } else {
            // Khung video: nền đen; cửa sổ con mpv được đặt chồng đúng vùng này.
            div()
                .size_full()
                .bg(rgb(0x000000))
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, cx| {
                            if let Some(this) = this.upgrade() {
                                this.update(cx, |v, _| v.sync(bounds, window));
                            }
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        };

        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, _| this.on_key(e)))
            .w(px(width))
            .h(px(height))
            .flex()
            .flex_col()
            .bg(rgba(0x000000eb))
            .rounded(px(8.))
            .overflow_hidden()
            .occlude()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .pl(px(16.))
                    .pr(px(8.))
                    .py(px(8.))
                    .child(icons::icon("video", 18.0, theme::TEXT_MUTED))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(14.))
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(self.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(theme::TEXT_DIM))
                            .child("Space: dừng/phát · ←/→: tua 5s · ↑/↓: âm lượng · M: tắt tiếng"),
                    )
                    .child(ui::secondary_button("vv-reveal", "Mở thư mục chứa").on_click(cx.listener({
                        let url = url.clone();
                        let title = self.title.to_string();
                        move |_, _, _, _| {
                            let (from_url, ext) = super::focus::media_name_from_url(&url, "mp4");
                            // Tiêu đề là tên file (vd "clip.mp4") → giữ; không thì tên suy từ URL.
                            let name = if title.to_lowercase().ends_with(&format!(".{ext}")) { title.clone() } else { from_url };
                            super::focus::reveal_media(url.clone(), name, ext);
                        }
                    })))
                    .child(ui::secondary_button("vv-external", "Mở bằng trình phát ngoài").on_click(cx.listener(
                        move |_, _, _, cx| {
                            super::focus::open_url(&url, cx);
                            cx.emit(AppEvent::CloseModal);
                        },
                    )))
                    .child(
                        div()
                            .id("vv-close")
                            .size(px(32.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(0xffffff1f)))
                            .child(icons::icon("close", 20.0, theme::WHITE))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                    ),
            )
            .child(div().flex_1().min_h_0().mx(px(12.)).mb(px(12.)).child(stage))
    }
}
