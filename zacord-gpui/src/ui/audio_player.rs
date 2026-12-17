// SPDX-License-Identifier: GPL-3.0-or-later
//
// AudioPlayer — trình phát âm thanh TOÀN CỤC của app (kiểu Telegram): một danh sách phát + thanh mini
// nằm dưới header, tiếp tục phát khi chuyển hội thoại / đóng popup.
//
// Phát bằng `mpv` chạy nền (không cửa sổ), điều khiển qua JSON IPC trên unix socket:
//   → {"command":["loadfile",url,"replace"]} / ["seek",t,"absolute"] / ["set_property","pause",true]…
//   ← {"event":"property-change","name":"time-pos","data":12.3} / {"event":"end-file","reason":"eof"}…
// mpv tự stream thẳng từ URL (tua được nhờ HTTP range) nên không phải tải cả file trước khi nghe.
//
//   audio_player::init(cx)                        tạo player (MainWindow gọi 1 lần)
//   audio_player::player(cx)                      lấy entity player từ bất kỳ đâu
//   audio_player::inline_controls(key, url, …)    hàng [▶] 0:14 / 5:49 [thanh tua] [🔊] trong thẻ tin
//   impl Render for AudioPlayer                   thanh mini (ẩn khi danh sách phát rỗng)

use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use gpui::{
    App, Bounds, Context, Div, Entity, FontWeight, Global, MouseButton, Pixels, SharedString, Stateful, Window,
    canvas, div, prelude::*, px, relative, rgb,
};
use serde_json::{Value, json};

use crate::settings;
use crate::theme;
use crate::ui::{self, file_viewer, icons};

const AUDIO_EXTS: &[&str] = &[
    "mp3", "wav", "ogg", "oga", "opus", "m4a", "m4b", "aac", "flac", "wma", "amr", "aif", "aiff", "mka", "weba",
    "ac3", "ape", "mid", "midi",
];

/// Đuôi file (không phân biệt hoa thường) là định dạng âm thanh nghe được trong app?
pub fn is_audio_ext(ext: &str) -> bool {
    AUDIO_EXTS.contains(&ext.to_lowercase().as_str())
}

/// Một mục trong danh sách phát.
#[derive(Clone, Debug)]
pub struct Track {
    pub url: String,
    /// Tên file (hoặc "Tin nhắn thoại — …").
    pub title: String,
    /// Dòng phụ trên thanh mini (người gửi · hội thoại).
    pub subtitle: String,
    pub ext: String,
}

/// Tiến trình mpv + kênh gửi lệnh. Huỷ → mpv bị kill.
struct Mpv {
    child: Child,
    tx: mpsc::Sender<String>,
    socket: PathBuf,
}

impl Drop for Mpv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        crate::platform::ipc_cleanup(&self.socket);
    }
}

pub struct AudioPlayer {
    tracks: Vec<Track>,
    index: usize,
    /// mpv đang giữ file của bài hiện tại (false = chưa phát / đã phát hết / lỗi).
    loaded: bool,
    loading: bool,
    paused: bool,
    position: f64,
    duration: f64,
    notified_position: f64,
    volume: f32, // 0..=100
    muted: bool,
    error: Option<SharedString>,
    mpv: Option<Mpv>,
    generation: u64,
    /// `playlist_entry_id` của file mpv đang phát — để bỏ qua `end-file` của file cũ.
    entry_id: Option<i64>,
}

struct PlayerHandle(Entity<AudioPlayer>);

impl Global for PlayerHandle {}

/// Tạo player toàn cục (gọi một lần lúc dựng MainWindow).
pub fn init(cx: &mut App) -> Entity<AudioPlayer> {
    let player = cx.new(|_| AudioPlayer {
        tracks: Vec::new(),
        index: 0,
        loaded: false,
        loading: false,
        paused: false,
        position: 0.0,
        duration: 0.0,
        notified_position: 0.0,
        volume: settings::get_f32("audioVolume", 100.0).clamp(0.0, 100.0),
        muted: false,
        error: None,
        mpv: None,
        generation: 0,
        entry_id: None,
    });
    cx.set_global(PlayerHandle(player.clone()));
    player
}

pub fn player(cx: &App) -> Entity<AudioPlayer> {
    cx.global::<PlayerHandle>().0.clone()
}

/// Trạng thái phát của MỘT url (để vẽ hàng điều khiển trong thẻ tin).
#[derive(Clone, Default)]
pub struct TrackState {
    /// url này là bài hiện tại của player.
    pub current: bool,
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub muted: bool,
    pub error: Option<SharedString>,
}

pub fn state_of(url: &str, cx: &App) -> TrackState {
    let p = player(cx).read(cx);
    let current = p.current().is_some_and(|t| t.url == url);
    TrackState {
        current,
        playing: current && p.is_playing(),
        position: if current { p.position } else { 0.0 },
        duration: if current { p.duration } else { 0.0 },
        muted: p.muted,
        error: if current { p.error.clone() } else { None },
    }
}

/// "0:14", "1:02:03".
pub fn time_text(seconds: f64) -> String {
    let s = if seconds.is_finite() && seconds > 0.0 { seconds as u64 } else { 0 };
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}


impl AudioPlayer {
    pub fn current(&self) -> Option<&Track> {
        self.tracks.get(self.index)
    }

    pub fn is_playing(&self) -> bool {
        self.loaded && !self.paused
    }

    // ---- mpv -----------------------------------------------------------------------------

    fn send(&self, command: Value) {
        if let Some(mpv) = &self.mpv {
            let _ = mpv.tx.send(json!({ "command": command }).to_string());
        }
    }

    /// Khởi động mpv nếu chưa chạy. false (+ `error`) nếu không chạy được.
    fn ensure_mpv(&mut self, cx: &mut Context<Self>) -> bool {
        if self.mpv.is_some() {
            return true;
        }
        let Some(exe) = file_viewer::find_executable("mpv") else {
            self.error = Some("Cần cài mpv để nghe âm thanh trong ứng dụng (sudo apt install mpv).".into());
            return false;
        };
        self.generation += 1;
        let generation = self.generation;
        let socket = crate::platform::ipc_path(&format!("zacord-mpv-{}-{generation}", std::process::id()));
        crate::platform::ipc_cleanup(&socket);

        let mut command = Command::new(exe);
        command
            .args([
                "--idle=yes",
                "--no-video",
                "--no-terminal",
                "--no-config",
                "--load-scripts=no",
                "--ytdl=no",
                "--audio-display=no",
                "--force-window=no",
                "--audio-client-name=Zacord",
            ])
            .arg(format!("--volume={}", self.volume.round()))
            .arg(format!("--mute={}", if self.muted { "yes" } else { "no" }))
            .arg(format!("--input-ipc-server={}", socket.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // App chết bất thường (crash/kill) → mpv bị kết thúc theo, không để nhạc phát mồ côi.
        crate::platform::die_with_parent(&mut command);
        crate::platform::no_console(&mut command);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.error = Some(format!("Không khởi động được mpv: {e}").into());
                return false;
            }
        };

        let (tx, rx) = mpsc::channel::<String>();
        let (event_tx, mut event_rx) = unbounded::<Value>();
        let path = socket.clone();
        // Luồng ghi: chờ socket xuất hiện → nối → đẩy lệnh (lệnh gửi trước khi nối được xếp hàng trong
        // kênh). Luồng đọc: mỗi dòng JSON của mpv → `event_rx`. Kênh sự kiện đóng = mpv đã thoát.
        std::thread::spawn(move || {
            let mut stream = None;
            for _ in 0..100 {
                match crate::platform::ipc_connect(&path) {
                    Ok(s) => {
                        stream = Some(s);
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            let Some(mut stream) = stream else {
                return;
            };
            let Ok(reader) = stream.try_clone() else {
                return;
            };
            std::thread::spawn(move || {
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    if let Ok(value) = serde_json::from_str::<Value>(&line) {
                        if event_tx.unbounded_send(value).is_err() {
                            break;
                        }
                    }
                }
            });
            for line in rx {
                if stream.write_all(line.as_bytes()).is_err() || stream.write_all(b"\n").is_err() {
                    break;
                }
            }
            crate::platform::ipc_shutdown(&stream);
        });

        cx.spawn(async move |this, cx| {
            while let Some(event) = event_rx.next().await {
                if this.update(cx, |player, cx| player.on_event(generation, &event, cx)).is_err() {
                    return;
                }
            }
            this.update(cx, |player, cx| player.on_mpv_exit(generation, cx)).ok();
        })
        .detach();

        self.mpv = Some(Mpv { child, tx, socket });
        self.send(json!(["observe_property", 1, "time-pos"]));
        self.send(json!(["observe_property", 2, "duration"]));
        self.send(json!(["observe_property", 3, "pause"]));
        true
    }

    fn on_event(&mut self, generation: u64, event: &Value, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        match event.get("event").and_then(Value::as_str).unwrap_or_default() {
            "property-change" => {
                let data = event.get("data");
                match event.get("name").and_then(Value::as_str).unwrap_or_default() {
                    "time-pos" => {
                        if let Some(t) = data.and_then(Value::as_f64) {
                            self.position = t;
                            // mpv báo vị trí rất dày → chỉ vẽ lại ~4 lần/giây.
                            if (t - self.notified_position).abs() >= 0.25 {
                                self.notified_position = t;
                                cx.notify();
                            }
                        }
                    }
                    "duration" => {
                        self.duration = data.and_then(Value::as_f64).unwrap_or(0.0);
                        cx.notify();
                    }
                    "pause" => {
                        if let Some(paused) = data.and_then(Value::as_bool) {
                            self.paused = paused;
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            }
            "start-file" => self.entry_id = event.get("playlist_entry_id").and_then(Value::as_i64),
            "file-loaded" | "playback-restart" => {
                self.loading = false;
                cx.notify();
            }
            "end-file" => {
                // Chỉ xử lý kết thúc của file ĐANG phát (đổi bài giữa chừng cũng sinh end-file của bài cũ).
                let id = event.get("playlist_entry_id").and_then(Value::as_i64);
                if self.entry_id.is_none() || id != self.entry_id {
                    return;
                }
                self.entry_id = None;
                match event.get("reason").and_then(Value::as_str).unwrap_or_default() {
                    "eof" => self.advance(cx),
                    "error" => {
                        self.loaded = false;
                        self.loading = false;
                        self.error =
                            Some("Không phát được file này (định dạng lạ hoặc đã hết hạn trên máy chủ Zalo).".into());
                        cx.notify();
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn on_mpv_exit(&mut self, generation: u64, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.mpv = None;
        if self.loaded || self.loading {
            self.error = Some("Trình phát âm thanh (mpv) đã dừng đột ngột.".into());
        }
        self.loaded = false;
        self.loading = false;
        cx.notify();
    }

    // ---- điều khiển ----------------------------------------------------------------------

    fn load_current(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current().cloned() else {
            return;
        };
        self.error = None;
        self.position = 0.0;
        self.notified_position = 0.0;
        self.duration = 0.0;
        self.paused = false;
        self.entry_id = None;
        if !self.ensure_mpv(cx) {
            self.loaded = false;
            self.loading = false;
            cx.notify();
            return;
        }
        // File đã nằm trong cache của FileViewer → phát bản cục bộ; không thì stream thẳng từ URL.
        let source = file_viewer::cached_path(&track.url, &track.title, &track.ext)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| track.url.clone());
        self.send(json!(["loadfile", source, "replace"]));
        self.send(json!(["set_property", "pause", false]));
        self.loaded = true;
        self.loading = true;
        cx.notify();
    }

    /// Hết bài → bài kế; hết danh sách → dừng ở bài cuối (bấm ▶ phát lại).
    fn advance(&mut self, cx: &mut Context<Self>) {
        if self.index + 1 < self.tracks.len() {
            self.index += 1;
            self.load_current(cx);
        } else {
            self.loaded = false;
            self.loading = false;
            self.position = 0.0;
            cx.notify();
        }
    }

    /// Thay danh sách phát và phát từ `index`.
    pub fn play(&mut self, tracks: Vec<Track>, index: usize, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        self.index = index.min(tracks.len() - 1);
        self.tracks = tracks;
        self.load_current(cx);
    }

    /// Nút ▶/⏸ trên thẻ tin: nếu `tracks[index]` đang là bài hiện tại → tạm dừng/tiếp tục, không thì
    /// thay danh sách phát và phát bài đó.
    pub fn play_or_toggle(&mut self, tracks: Vec<Track>, index: usize, cx: &mut Context<Self>) {
        let same = match (tracks.get(index), self.current()) {
            (Some(wanted), Some(current)) => wanted.url == current.url,
            _ => false,
        };
        if same {
            // Giữ vị trí bài hiện tại nhưng cập nhật danh sách (hội thoại có thể vừa nạp thêm tin).
            self.tracks = tracks;
            self.index = index;
            self.toggle(cx);
        } else {
            self.play(tracks, index, cx);
        }
    }

    /// Phát MỘT file (FileViewer): nếu đã có trong danh sách phát thì nhảy tới, không thì thay danh sách.
    pub fn play_single(&mut self, track: Track, cx: &mut Context<Self>) {
        match self.tracks.iter().position(|t| t.url == track.url) {
            Some(ix) if ix == self.index => self.toggle(cx),
            Some(ix) => {
                self.index = ix;
                self.load_current(cx);
            }
            None => self.play(vec![track], 0, cx),
        }
    }

    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        if self.loaded {
            self.paused = !self.paused;
            self.send(json!(["set_property", "pause", self.paused]));
            cx.notify();
        } else {
            self.load_current(cx);
        }
    }

    pub fn next(&mut self, cx: &mut Context<Self>) {
        if self.index + 1 < self.tracks.len() {
            self.index += 1;
            self.load_current(cx);
        }
    }

    /// Đã nghe quá 3 giây → về đầu bài; không thì lùi về bài trước.
    pub fn prev(&mut self, cx: &mut Context<Self>) {
        if self.loaded && (self.position > 3.0 || self.index == 0) {
            self.seek(0.0, cx);
        } else if self.index > 0 {
            self.index -= 1;
            self.load_current(cx);
        }
    }

    /// Tua tới `fraction` (0..=1) của bài.
    pub fn seek(&mut self, fraction: f32, cx: &mut Context<Self>) {
        if !self.loaded || self.duration <= 0.0 {
            return;
        }
        let target = self.duration * fraction.clamp(0.0, 1.0) as f64;
        self.position = target;
        self.notified_position = target;
        self.send(json!(["seek", target, "absolute"]));
        cx.notify();
    }

    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0.0, 100.0).round();
        self.muted = false;
        self.send(json!(["set_property", "volume", self.volume]));
        self.send(json!(["set_property", "mute", false]));
        settings::set("audioVolume", self.volume.into());
        cx.notify();
    }

    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.muted = !self.muted;
        self.send(json!(["set_property", "mute", self.muted]));
        cx.notify();
    }

    /// Nút ✕ trên thanh mini: dừng hẳn, xoá danh sách phát, tắt mpv.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.tracks.clear();
        self.index = 0;
        self.loaded = false;
        self.loading = false;
        self.position = 0.0;
        self.duration = 0.0;
        self.error = None;
        self.mpv = None;
        cx.notify();
    }
}

// ---- widget dùng chung --------------------------------------------------------------------

/// Thanh trượt ngang (tua / âm lượng): bấm (và kéo nếu `drag`) → `on_change(tỉ lệ 0..=1)`.
/// Người gọi tự đặt bề rộng (`.flex_1()` / `.w(...)`).
pub fn slider(
    id: impl Into<gpui::ElementId>,
    fraction: f32,
    drag: bool,
    on_change: impl Fn(f32, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
    let on_change = Rc::new(on_change);
    let fraction_at = {
        let bounds = bounds.clone();
        move |x: Pixels| {
            let b = bounds.get();
            (b.size.width > px(0.)).then(|| ((x - b.origin.x) / b.size.width).clamp(0.0, 1.0))
        }
    };
    let fraction = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 };
    div()
        .id(id)
        .h(px(18.))
        .flex()
        .items_center()
        .cursor_pointer()
        .child(
            div()
                .relative()
                .w_full()
                .h(px(6.))
                .rounded(px(3.))
                .bg(rgb(theme::GREY_BTN))
                .child(canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {}).absolute().size_full())
                .child(div().h_full().rounded(px(3.)).bg(rgb(theme::BLURPLE)).w(relative(fraction))),
        )
        .on_mouse_down(MouseButton::Left, {
            let (fraction_at, on_change) = (fraction_at.clone(), on_change.clone());
            move |event, window, cx| {
                cx.stop_propagation();
                if let Some(f) = fraction_at(event.position.x) {
                    on_change(f, window, cx);
                }
            }
        })
        .when(drag, |d| {
            d.on_mouse_move(move |event, window, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    if let Some(f) = fraction_at(event.position.x) {
                        on_change(f, window, cx);
                    }
                }
            })
        })
}

/// Nút icon tròn nhỏ của trình phát.
fn control(id: impl Into<gpui::ElementId>, icon: &str, size: f32, color: u32) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(size))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded_full()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
        .child(icons::icon(icon, size * 0.62, color))
}

/// Hàng điều khiển kiểu Discord trong thẻ tin / FileViewer:  [▶/⏸]  0:14 / 5:49  [thanh tua]  [🔊]
/// `on_play` do người gọi quyết định (dựng danh sách phát rồi gọi player). Tua/tắt tiếng đi thẳng
/// vào player toàn cục (chỉ có tác dụng khi `url` là bài hiện tại).
pub fn inline_controls(
    key: usize,
    url: &str,
    on_play: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    let state = state_of(url, cx);
    let time = if state.current && state.duration > 0.0 {
        format!("{} / {}", time_text(state.position), time_text(state.duration))
    } else {
        time_text(state.position)
    };
    let fraction = if state.duration > 0.0 { (state.position / state.duration) as f32 } else { 0.0 };
    let current = state.current;
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(36.))
                .pl(px(4.))
                .pr(px(6.))
                .rounded(px(6.))
                .bg(rgb(theme::BG_MENU))
                .child(
                    control(("ac-play", key), if state.playing { "pause" } else { "play" }, 28.0, theme::TEXT_BRIGHT)
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_play(window, cx)
                        }),
                )
                .child(div().flex_none().text_size(px(12.)).text_color(rgb(theme::TEXT_MUTED)).child(time))
                .child(
                    slider(("ac-seek", key), fraction, false, move |f, _, cx| {
                        if current {
                            player(cx).update(cx, |p, cx| p.seek(f, cx));
                        }
                    })
                    .flex_1()
                    .min_w(px(40.)),
                )
                .child(
                    control(
                        ("ac-mute", key),
                        if state.muted { "volume-mute" } else { "volume" },
                        28.0,
                        theme::TEXT_MUTED,
                    )
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                        player(cx).update(cx, |p, cx| p.toggle_mute(cx));
                    }),
                ),
        )
        .when_some(state.error, |d, error| {
            d.child(div().text_size(px(12.)).text_color(rgb(theme::RED)).child(error))
        })
}

// ---- thanh mini (dưới header, tồn tại xuyên hội thoại) -------------------------------------

impl Render for AudioPlayer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(track) = self.current().cloned() else {
            return div();
        };
        let me = cx.entity();
        let count = self.tracks.len();
        let has_prev = self.index > 0 || self.loaded;
        let has_next = self.index + 1 < count;
        let fraction = if self.duration > 0.0 { (self.position / self.duration) as f32 } else { 0.0 };
        let dim = |enabled: bool| if enabled { theme::TEXT } else { theme::TEXT_DISABLED };
        let (subtitle, subtitle_color) = match &self.error {
            Some(error) => (error.clone(), theme::RED),
            None if self.loading => ("Đang tải…".into(), theme::TEXT_DIM),
            None => (SharedString::from(track.subtitle.clone()), theme::TEXT_DIM),
        };

        div()
            .flex_none()
            .h(px(44.))
            .flex()
            .items_center()
            .gap(px(4.))
            .px(px(10.))
            .bg(rgb(theme::BG_SIDEBAR))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .child(
                control("ap-prev", "prev", 30.0, dim(has_prev))
                    .tooltip(ui::tip("Bài trước"))
                    .on_click(cx.listener(|this, _, _, cx| this.prev(cx))),
            )
            .child(
                control("ap-toggle", if self.is_playing() { "pause" } else { "play" }, 32.0, theme::TEXT_BRIGHT)
                    .tooltip(ui::tip(if self.is_playing() { "Tạm dừng" } else { "Phát" }))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(cx))),
            )
            .child(
                control("ap-next", "next", 30.0, dim(has_next))
                    .tooltip(ui::tip("Bài tiếp"))
                    .on_click(cx.listener(|this, _, _, cx| this.next(cx))),
            )
            .child(
                div()
                    .ml(px(6.))
                    .w(px(220.))
                    .flex_shrink()
                    .min_w(px(80.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(track.title.clone()),
                    )
                    .when(!subtitle.is_empty(), |d| {
                        d.child(div().truncate().text_size(px(11.)).text_color(rgb(subtitle_color)).child(subtitle))
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .ml(px(6.))
                    .text_size(px(12.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(time_text(self.position)),
            )
            .child(
                slider("ap-seek", fraction, false, {
                    let me = me.clone();
                    move |f, _, cx| me.update(cx, |p, cx| p.seek(f, cx))
                })
                .flex_1()
                .min_w(px(60.))
                .mx(px(6.)),
            )
            .child(
                div()
                    .flex_none()
                    .mr(px(6.))
                    .text_size(px(12.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(time_text(self.duration)),
            )
            .when(count > 1, |d| {
                d.child(
                    div()
                        .flex_none()
                        .mr(px(4.))
                        .text_size(px(12.))
                        .text_color(rgb(theme::TEXT_DIM))
                        .child(format!("{}/{}", self.index + 1, count)),
                )
            })
            .child(
                control("ap-mute", if self.muted { "volume-mute" } else { "volume" }, 30.0, theme::TEXT_MUTED)
                    .tooltip(ui::tip(if self.muted { "Bật tiếng" } else { "Tắt tiếng" }))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx))),
            )
            .child(
                slider("ap-volume", if self.muted { 0.0 } else { self.volume / 100.0 }, true, move |f, _, cx| {
                    me.update(cx, |p, cx| p.set_volume(f * 100.0, cx))
                })
                .w(px(70.))
                .flex_none(),
            )
            .child(
                control("ap-close", "close", 30.0, theme::TEXT_MUTED)
                    .ml(px(4.))
                    .tooltip(ui::tip("Dừng phát"))
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
    }
}
