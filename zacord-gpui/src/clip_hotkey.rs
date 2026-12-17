// SPDX-License-Identifier: GPL-3.0-or-later
//
// Phím tắt TOÀN HỆ THỐNG (mặc định Ctrl+Shift+V, đổi được trong Cài đặt → Tiện ích) cho Clipboard Manager — X11.
//
//   * Luồng nền giữ passive grab tổ hợp phím trên root window (kèm biến thể NumLock / CapsLock).
//   * Nhấn ở ứng dụng khác → nhớ cửa sổ đích rồi báo UI mở popup tại vị trí con trỏ chuột (ui::clip_popup).
//     Popup NHẬN FOCUS (ô tìm kiếm gõ được tiếng Việt qua bộ gõ); nhấn lại phím tắt = xuống mục tiếp theo.
//     Luồng phụ theo dõi chuột: click ra ngoài popup → đóng.
//   * Chọn một mục → UI ghi clipboard, `paste()` trả focus cho cửa sổ đích rồi giả lập phím dán (XTest): Ctrl+V, hoặc
//     Ctrl+Shift+V nếu cửa sổ đích là terminal (tạm nhả grab của chính mình để phím đi tới terminal).
//   * Nhấn khi đang ở Zacord → mở Clipboard Manager trong app như cũ.
//
// Kết nối X dùng chung (RustConnection an toàn đa luồng): luồng nền chặn ở wait_for_event, UI gọi
// grab / ungrab / XTest trên cùng kết nối.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::protocol::Event;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, GrabMode, InputFocus, ModMask, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// Phím điều khiển popup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Enter,
    Escape,
    /// Ctrl+1–9 (hoặc 1–9 khi chưa gõ từ khoá): chọn nhanh mục thứ n (0-based).
    Pick(usize),
}

/// Tổ hợp phím mặc định mở clipboard.
pub const DEFAULT_HOTKEY: &str = "ctrl-shift-v";

const M_SHIFT: u16 = 1;
const M_CTRL: u16 = 4;
const M_ALT: u16 = 8;
const M_SUPER: u16 = 64;
const M_ALL: u16 = M_SHIFT | M_CTRL | M_ALT | M_SUPER;

/// Phím dùng ĐƠN LẺ (hoặc chỉ kèm Shift) làm phím tắt được vì không gõ ra chữ:
/// F1–F24, Pause/Break, Scroll Lock.
pub fn is_standalone_key(key: &str) -> bool {
    matches!(key, "pause" | "scroll_lock")
        || key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| (1..=24).contains(&n))
}

/// Tách "ctrl-shift-v" → (mặt nạ modifier, tên phím). Bắt buộc có Ctrl / Alt / Super, trừ phím chức năng
/// F1–F24 / Pause / Scroll Lock (dùng đơn lẻ được, vd "f9", "shift-f9", "pause", "scroll_lock").
pub fn parse(spec: &str) -> Result<(u16, String), String> {
    let (mut mods, mut key) = (0u16, None);
    // Phím "-" đứng cuối: "ctrl--" → phần cuối rỗng.
    let (head, last) = match spec.strip_suffix("--") {
        Some(h) => (h, "-"),
        None => spec.rsplit_once('-').unwrap_or(("", spec)),
    };
    for part in head.split('-').filter(|p| !p.is_empty()) {
        mods |= match part {
            "ctrl" => M_CTRL,
            "shift" => M_SHIFT,
            "alt" => M_ALT,
            "super" => M_SUPER,
            other => return Err(format!("Không hiểu phím bổ trợ “{other}”")),
        };
    }
    if !last.is_empty() {
        key = Some(last.to_string());
    }
    let key = key.ok_or("Thiếu phím chính")?;
    if mods & (M_CTRL | M_ALT | M_SUPER) == 0 && !is_standalone_key(&key) {
        return Err("Phím tắt cần kèm Ctrl, Alt hoặc Super (trừ F1–F24, Pause, Scroll Lock)".into());
    }
    if keysym_for(&key).is_none() {
        return Err(format!("Phím “{key}” chưa được hỗ trợ làm phím tắt"));
    }
    Ok((mods, key))
}

/// "ctrl-shift-v" → "Ctrl+Shift+V" (để hiển thị).
pub fn label(spec: &str) -> String {
    let Ok((mods, key)) = parse(spec) else { return spec.to_string() };
    let mut out = String::new();
    for (bit, name) in [(M_CTRL, "Ctrl"), (M_ALT, "Alt"), (M_SHIFT, "Shift"), (M_SUPER, "Super")] {
        if mods & bit != 0 {
            out.push_str(name);
            out.push('+');
        }
    }
    match key.as_str() {
        "scroll_lock" => return out + "Scroll Lock",
        "pause" => return out + "Pause",
        _ => {}
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => out.extend(c.to_uppercase()),
        (Some(c), Some(_)) => {
            out.extend(c.to_uppercase());
            out.push_str(&key[c.len_utf8()..]);
        }
        _ => {}
    }
    out
}

/// Ghép tổ hợp phím chuẩn hoá từ các modifier + tên phím (thứ tự cố định ctrl-alt-shift-super-phím).
pub fn spec_from(ctrl: bool, alt: bool, shift: bool, sup: bool, key: &str) -> String {
    let mut out = String::new();
    for (on, name) in [(ctrl, "ctrl-"), (alt, "alt-"), (shift, "shift-"), (sup, "super-")] {
        if on {
            out.push_str(name);
        }
    }
    out.push_str(&key.to_lowercase());
    out
}

/// Tên phím (kiểu gpui) → keysym X11.
fn keysym_for(key: &str) -> Option<u32> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let c = c.to_ascii_lowercase() as u32;
        return (0x21..=0x7e).contains(&c).then_some(c);
    }
    if let Some(n) = key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then(|| 0xffbe + n - 1);
    }
    Some(match key {
        "space" => 0x20,
        "tab" => 0xff09,
        "insert" => 0xff63,
        "pause" => 0xff13,
        "scroll_lock" => 0xff14,
        "delete" => 0xffff,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => KS_PAGE_UP,
        "pagedown" => KS_PAGE_DOWN,
        "up" => KS_UP,
        "down" => KS_DOWN,
        "left" => 0xff51,
        "right" => 0xff53,
        _ => return None,
    })
}

/// Tổ hợp phím đang dùng: mặt nạ modifier + keycode.
#[derive(Clone, Copy, PartialEq)]
struct Combo {
    mods: u16,
    key: u8,
}

#[derive(Clone, Debug)]
pub enum HotkeyEvent {
    /// Mở popup tại (x, y) — toạ độ màn hình (pixel vật lý): ngay dưới con trỏ gõ phím (caret) nếu lấy
    /// được, không thì vị trí chuột. Không đủ chỗ phía dưới → mở lên trên, đáy popup ở `top`
    /// (đỉnh dòng chứa caret) để không che chỗ đang gõ.
    Open { x: i32, y: i32, top: i32 },
    /// Nhấn khi Zacord đang được chọn → mở Clipboard Manager trong app.
    InApp,
    Key(Nav),
    /// Click chuột ra ngoài popup → đóng (không dán).
    ClickOutside,
}

const KS_V: u32 = 0x76;
const KS_UP: u32 = 0xff52;
const KS_DOWN: u32 = 0xff54;
const KS_PAGE_UP: u32 = 0xff55;
const KS_PAGE_DOWN: u32 = 0xff56;
const KS_CONTROL_L: u32 = 0xffe3;
const KS_SHIFT_L: u32 = 0xffe1;

/// Lớp WM_CLASS của các terminal phổ biến (dán bằng Ctrl+Shift+V).
const TERMINALS: &[&str] = &[
    "gnome-terminal",
    "kgx",
    "konsole",
    "xterm",
    "uxterm",
    "urxvt",
    "rxvt",
    "kitty",
    "alacritty",
    "wezterm",
    "tilix",
    "terminator",
    "xfce4-terminal",
    "mate-terminal",
    "lxterminal",
    "qterminal",
    "terminology",
    "st-256color",
    "foot",
    "ghostty",
    "cosmic-term",
    "blackbox",
    "guake",
    "tilda",
    "yakuake",
];

pub struct Hotkey {
    conn: Arc<RustConnection>,
    root: Window,
    key_v: u8,
    key_ctrl: u8,
    key_shift: u8,
    /// Phím tắt mở clipboard hiện hành.
    combo: Mutex<Combo>,
    /// keycode → keysym cột 0 (không Shift) và cột 1 (có Shift).
    keysyms: Vec<[u32; 2]>,
    enabled: AtomicBool,
    popup_open: AtomicBool,
    /// Cửa sổ đích (đang có focus lúc nhấn phím tắt) là terminal.
    target_terminal: AtomicBool,
    retrying: AtomicBool,
    /// Cửa sổ đích (có focus lúc nhấn phím tắt) — trả focus về đây khi popup đóng / trước khi dán.
    target: AtomicU32,
    /// Vùng popup trên màn hình (x, y, w, h) — click ngoài vùng này thì đóng popup.
    popup_rect: Mutex<Option<(i32, i32, i32, i32)>>,
    /// Sự kiện gửi UI (crate::clip_history nhận và xử lý).
    tx: UnboundedSender<HotkeyEvent>,
}

static HOTKEY: OnceLock<Arc<Hotkey>> = OnceLock::new();

pub fn get() -> Option<&'static Arc<Hotkey>> {
    HOTKEY.get()
}

/// Các tổ hợp modifier cần grab: modifier của phím tắt, cộng thêm NumLock (M2) / CapsLock (LOCK) nếu đang bật.
fn mod_variants(mods: u16) -> [ModMask; 4] {
    let base = ModMask::from(mods);
    [base, base | ModMask::M2, base | ModMask::LOCK, base | ModMask::M2 | ModMask::LOCK]
}

impl Hotkey {
    fn combo(&self) -> Combo {
        *self.combo.lock().unwrap()
    }

    /// "ctrl-shift-v" → Combo theo bảng phím hiện tại.
    fn resolve(&self, spec: &str) -> Result<Combo, String> {
        let (mods, key) = parse(spec)?;
        let ks = keysym_for(&key).ok_or("Phím chưa được hỗ trợ")?;
        let kc = self
            .keysyms
            .iter()
            .position(|cols| cols[0] == ks)
            .or_else(|| self.keysyms.iter().position(|cols| cols[1] == ks))
            .ok_or_else(|| format!("Bàn phím hiện tại không có phím “{key}”"))?;
        Ok(Combo { mods, key: kc as u8 })
    }

    /// Đổi phím tắt toàn hệ thống. Lỗi (tổ hợp đã bị ứng dụng khác giữ…) → giữ nguyên phím cũ.
    pub fn set_hotkey(&self, spec: &str) -> Result<(), String> {
        let new = self.resolve(spec)?;
        let old = self.combo();
        if new == old {
            return Ok(());
        }
        if !self.enabled.load(Ordering::SeqCst) {
            *self.combo.lock().unwrap() = new;
            return Ok(());
        }
        self.ungrab_hotkey();
        *self.combo.lock().unwrap() = new;
        if self.grab_hotkey() {
            return Ok(());
        }
        self.ungrab_hotkey();
        *self.combo.lock().unwrap() = old;
        self.grab_hotkey();
        Err(format!("Không giữ được {} — có thể ứng dụng khác đang dùng tổ hợp này", label(spec)))
    }

    fn grab_hotkey(&self) -> bool {
        let combo = self.combo();
        let mut ok = true;
        for m in mod_variants(combo.mods) {
            let res = self
                .conn
                .grab_key(false, self.root, m, combo.key, GrabMode::ASYNC, GrabMode::ASYNC)
                .map(|c| c.check());
            if !matches!(res, Ok(Ok(()))) {
                ok = false;
            }
        }
        let _ = self.conn.flush();
        ok
    }

    fn ungrab_hotkey(&self) {
        let combo = self.combo();
        for m in mod_variants(combo.mods) {
            let _ = self.conn.ungrab_key(combo.key, self.root, m);
        }
        let _ = self.conn.flush();
    }

    /// Bật / tắt phím tắt toàn hệ thống (tắt → tổ hợp phím trả lại cho ứng dụng khác).
    pub fn set_enabled(self: &Arc<Self>, on: bool) {
        if self.enabled.swap(on, Ordering::SeqCst) == on {
            return;
        }
        if on {
            if !self.grab_hotkey() {
                self.retry_grab();
            }
        } else {
            self.ungrab_hotkey();
        }
    }

    /// Tổ hợp đang bị client X khác giữ (thường là một cửa sổ Zacord cũ chưa tắt) → thử lại mỗi 2s
    /// cho tới khi giữ được hoặc người dùng tắt tính năng; không phải khởi động lại app.
    fn retry_grab(self: &Arc<Self>) {
        if self.retrying.swap(true, Ordering::SeqCst) {
            return;
        }
        log::warn!("Không giữ được phím tắt clipboard (ứng dụng khác / Zacord khác đang dùng?) — sẽ thử lại mỗi 2s");
        let this = self.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if !this.enabled.load(Ordering::SeqCst) {
                    break;
                }
                if this.grab_hotkey() {
                    log::info!("Đã giữ được phím tắt clipboard");
                    break;
                }
            }
            this.retrying.store(false, Ordering::SeqCst);
        });
    }

    /// Popup báo vùng của nó trên màn hình (để nhận biết click ra ngoài).
    pub fn set_popup_rect(&self, x: i32, y: i32, w: i32, h: i32) {
        *self.popup_rect.lock().unwrap() = Some((x, y, w, h));
    }

    /// Theo dõi chuột trong lúc popup mở: nút chuột vừa được nhấn ở ngoài popup → báo UI đóng popup.
    /// (Popup là cửa sổ override-redirect; WM không biết nó có focus, nên click vào chính cửa sổ đích
    /// có thể không sinh FocusOut — phải tự theo dõi.)
    fn watch_clicks(self: &Arc<Self>) {
        let this = self.clone();
        std::thread::spawn(move || {
            const BUTTONS: u16 = 0x100 | 0x200 | 0x400; // Button1–3
            let mut was_down = true; // bỏ qua nút đang giữ sẵn lúc mở
            while this.popup_open.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(30));
                let Some(p) = this.conn.query_pointer(this.root).ok().and_then(|c| c.reply().ok()) else { continue };
                let down = u16::from(p.mask) & BUTTONS != 0;
                if down && !was_down {
                    let (x, y) = (p.root_x as i32, p.root_y as i32);
                    let inside = this
                        .popup_rect
                        .lock()
                        .unwrap()
                        .is_some_and(|(rx, ry, rw, rh)| x >= rx && x < rx + rw && y >= ry && y < ry + rh);
                    if !inside {
                        this.push(HotkeyEvent::ClickOutside);
                        return;
                    }
                }
                was_down = down;
            }
        });
    }

    /// Trả focus bàn phím về cửa sổ đích (ứng dụng đang dùng lúc nhấn phím tắt).
    fn focus_target(&self) {
        let target = self.target.load(Ordering::SeqCst);
        if target == 0 {
            return;
        }
        let _ = self.conn.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME);
        if let Some(net_active) = atom(&self.conn, "_NET_ACTIVE_WINDOW") {
            // source = 2 (pager) — WM luôn chấp nhận, không bị chặn "focus stealing".
            let msg = ClientMessageEvent::new(32, target, net_active, [2, 0, 0, 0, 0]);
            let _ = self.conn.send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                msg,
            );
        }
        let _ = self.conn.flush();
    }

    /// Popup đóng mà không dán. `restore_focus`: trả focus về ứng dụng đích (Esc) — không trả khi người dùng
    /// đã click / chuyển sang cửa sổ khác.
    pub fn close_popup(&self, restore_focus: bool) {
        if self.popup_open.swap(false, Ordering::SeqCst) && restore_focus {
            self.focus_target();
        }
    }

    /// Popup đã chọn xong (clipboard đã ghi) → trả focus cho cửa sổ đích rồi giả lập phím dán.
    pub fn paste(self: &Arc<Self>) {
        self.popup_open.store(false, Ordering::SeqCst);
        let this = self.clone();
        std::thread::spawn(move || {
            this.focus_target();
            // Chờ cửa sổ đích nhận lại focus, người dùng nhả phím, chủ clipboard mới (Zacord) sẵn sàng.
            std::thread::sleep(Duration::from_millis(150));
            let terminal = this.target_terminal.load(Ordering::SeqCst);
            // Phím dán giả lập trùng đúng phím tắt của mình → tạm nhả grab, không thì nó lại mở popup.
            let paste_mods = if terminal { M_CTRL | M_SHIFT } else { M_CTRL };
            let ours = this.enabled.load(Ordering::SeqCst) && this.combo() == Combo { mods: paste_mods, key: this.key_v };
            if ours {
                this.ungrab_hotkey();
            }
            let keys: Vec<u8> = if terminal { vec![this.key_ctrl, this.key_shift, this.key_v] } else { vec![this.key_ctrl, this.key_v] };
            let fake = |ty: u8, key: u8| {
                let _ = this.conn.xtest_fake_input(ty, key, x11rb::CURRENT_TIME, this.root, 0, 0, 0);
            };
            for &k in &keys {
                fake(x11rb::protocol::xproto::KEY_PRESS_EVENT, k);
            }
            for &k in keys.iter().rev() {
                fake(x11rb::protocol::xproto::KEY_RELEASE_EVENT, k);
            }
            let _ = this.conn.flush();
            if ours {
                let _ = this.conn.sync();
                std::thread::sleep(Duration::from_millis(60));
                this.grab_hotkey();
            }
        });
    }

    fn push(&self, ev: HotkeyEvent) {
        let _ = self.tx.unbounded_send(ev);
    }
}

fn prop_u32(conn: &RustConnection, win: Window, atom: u32, ty: impl Into<u32>) -> Option<u32> {
    let reply = conn.get_property(false, win, atom, ty, 0, 1).ok()?.reply().ok()?;
    reply.value32()?.next()
}

/// Caret của cửa sổ đích (crate::caret, qua AT-SPI), chỉ nhận khi nằm trong cửa sổ đó. Một số ứng dụng
/// (GTK4…) trả toạ độ theo cửa sổ thay vì màn hình → thử cộng gốc cửa sổ.
fn caret_in_window(conn: &RustConnection, root: Window, win: Window, pid: Option<u32>) -> Option<(i32, i32, i32, i32)> {
    if win == 0 {
        return None;
    }
    let (x, y, w, h) = crate::caret::caret_rect(pid)?;
    let geo = conn.get_geometry(win).ok()?.reply().ok()?;
    let origin = conn.translate_coordinates(win, root, 0, 0).ok()?.reply().ok()?;
    let (wx, wy) = (origin.dst_x as i32, origin.dst_y as i32);
    let inside = |x: i32, y: i32| x >= wx && x <= wx + geo.width as i32 && y >= wy && y <= wy + geo.height as i32;
    if inside(x, y) {
        Some((x, y, w, h))
    } else if inside(x + wx, y + wy) {
        Some((x + wx, y + wy, w, h))
    } else {
        log::debug!("caret ({x},{y}) nằm ngoài cửa sổ đích — dùng vị trí chuột");
        None
    }
}

fn atom(conn: &RustConnection, name: &str) -> Option<u32> {
    Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
}

/// Bắt đầu nghe phím tắt (gọi một lần lúc mở app). None nếu không có X11.
pub fn start(enabled: bool, spec: &str) -> Option<UnboundedReceiver<HotkeyEvent>> {
    std::env::var_os("DISPLAY")?;
    let (conn, screen_num) = x11rb::connect(None).map_err(|e| log::warn!("clipboard hotkey: {e}")).ok()?;
    let conn = Arc::new(conn);
    let root = conn.setup().roots[screen_num].root;
    let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1).ok()?.reply().ok()?;
    let per = map.keysyms_per_keycode as usize;
    let keysym_of = |kc: u8, col: usize| map.keysyms.get((kc - min) as usize * per + col).copied().unwrap_or(0);
    let keycode_of = |ks: u32| (min..=max).find(|&kc| keysym_of(kc, 0) == ks);
    let (key_v, key_ctrl, key_shift) = (keycode_of(KS_V)?, keycode_of(KS_CONTROL_L)?, keycode_of(KS_SHIFT_L)?);
    // keycode → keysym (cột 0 / cột 1) cho các phím điều khiển popup và ký tự gõ tìm kiếm.
    let keysyms: Vec<[u32; 2]> = (0..=255u16)
        .map(|kc| if (min as u16..=max as u16).contains(&kc) { [keysym_of(kc as u8, 0), keysym_of(kc as u8, 1)] } else { [0, 0] })
        .collect();

    // Nghe focus / caret qua AT-SPI để mở popup tại chỗ đang gõ.
    crate::caret::start();
    let (tx, rx) = unbounded();
    let hk = Arc::new(Hotkey {
        conn: conn.clone(),
        root,
        key_v,
        key_ctrl,
        key_shift,
        combo: Mutex::new(Combo { mods: M_CTRL | M_SHIFT, key: key_v }),
        keysyms,
        enabled: AtomicBool::new(false),
        popup_open: AtomicBool::new(false),
        target_terminal: AtomicBool::new(false),
        retrying: AtomicBool::new(false),
        target: AtomicU32::new(0),
        popup_rect: Mutex::new(None),
        tx,
    });
    match hk.resolve(spec) {
        Ok(combo) => *hk.combo.lock().unwrap() = combo,
        Err(e) => log::warn!("Phím tắt clipboard “{spec}” không dùng được ({e}) → dùng mặc định"),
    }
    hk.set_enabled(enabled);
    let _ = HOTKEY.set(hk.clone());

    let net_active = atom(&conn, "_NET_ACTIVE_WINDOW")?;
    let net_pid = atom(&conn, "_NET_WM_PID")?;
    let my_pid = std::process::id();
    let worker = hk.clone();
    std::thread::Builder::new()
        .name("clipboard-hotkey".into())
        .spawn(move || {
            let hk = worker;
            loop {
                let ev = match hk.conn.wait_for_event() {
                    Ok(ev) => ev,
                    Err(e) => {
                        log::warn!("clipboard hotkey dừng: {e}");
                        return;
                    }
                };
                let Event::KeyPress(e) = ev else { continue };
                let state = u16::from(e.state);
                let combo = hk.combo();
                if hk.popup_open.load(Ordering::SeqCst) {
                    // Popup đang có focus và tự nhận phím; ở đây chỉ còn phím tắt (grab trên root):
                    // nhấn lại → chọn mục tiếp theo (như Alt+Tab).
                    if e.detail == combo.key && state & M_ALL == combo.mods {
                        hk.push(HotkeyEvent::Key(Nav::Down));
                    }
                    continue;
                }
                if e.detail != combo.key {
                    continue;
                }
                // Cửa sổ đang có focus: của Zacord → mở Clipboard Manager trong app.
                let active = prop_u32(&hk.conn, hk.root, net_active, AtomEnum::ANY).unwrap_or(0);
                let pid = if active != 0 { prop_u32(&hk.conn, active, net_pid, AtomEnum::ANY) } else { None };
                if pid == Some(my_pid) {
                    hk.push(HotkeyEvent::InApp);
                    continue;
                }
                let class = (active != 0)
                    .then(|| hk.conn.get_property(false, active, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 64).ok()?.reply().ok())
                    .flatten()
                    .map(|r| String::from_utf8_lossy(&r.value).to_lowercase())
                    .unwrap_or_default();
                let terminal = class.split('\0').any(|c| TERMINALS.iter().any(|t| c == *t || c.ends_with("terminal")));
                hk.target_terminal.store(terminal, Ordering::SeqCst);
                hk.target.store(active, Ordering::SeqCst);
                *hk.popup_rect.lock().unwrap() = None;
                hk.popup_open.store(true, Ordering::SeqCst);
                hk.watch_clicks();
                let (x, y, top) = match caret_in_window(&hk.conn, hk.root, active, pid) {
                    Some((cx_, cy, _, ch)) => (cx_, cy + ch + 2, cy - 2),
                    None => (e.root_x as i32, e.root_y as i32, e.root_y as i32),
                };
                hk.push(HotkeyEvent::Open { x, y, top });
            }
        })
        .ok()?;
    Some(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_label() {
        assert_eq!(parse("ctrl-shift-v").unwrap(), (M_CTRL | M_SHIFT, "v".to_string()));
        assert_eq!(parse("alt-super-f5").unwrap(), (M_ALT | M_SUPER, "f5".to_string()));
        assert_eq!(parse("ctrl--").unwrap(), (M_CTRL, "-".to_string()));
        assert_eq!(label("ctrl-shift-v"), "Ctrl+Shift+V");
        assert_eq!(label("ctrl-alt-space"), "Ctrl+Alt+Space");
        assert_eq!(label("super-f12"), "Super+F12");
        // Phím chức năng đơn lẻ / chỉ kèm Shift.
        assert_eq!(parse("f9").unwrap(), (0, "f9".to_string()));
        assert_eq!(parse("shift-f12").unwrap(), (M_SHIFT, "f12".to_string()));
        assert_eq!(parse("f24").unwrap(), (0, "f24".to_string()));
        assert_eq!(label("f9"), "F9");
        assert_eq!(parse("pause").unwrap(), (0, "pause".to_string()));
        assert_eq!(parse("scroll_lock").unwrap(), (0, "scroll_lock".to_string()));
        assert_eq!(label("scroll_lock"), "Scroll Lock");
        assert_eq!(label("shift-pause"), "Shift+Pause");
        assert_eq!(spec_from(false, false, false, false, "scroll_lock"), "scroll_lock");
        assert_eq!(spec_from(false, false, false, false, "F9"), "f9");
    }

    #[test]
    fn rejects_unsafe_or_unknown() {
        assert!(parse("v").is_err()); // không có modifier
        assert!(parse("escape").is_err());
        assert!(parse("f25").is_err());
        assert!(parse("shift-v").is_err()); // chỉ Shift → sẽ nuốt phím gõ chữ
        assert!(parse("ctrl-").is_err());
        assert!(parse("ctrl-escape").is_err());
        assert!(parse("hyper-v").is_err());
    }

    #[test]
    fn spec_round_trip() {
        let spec = spec_from(true, false, true, false, "V");
        assert_eq!(spec, "ctrl-shift-v");
        assert!(parse(&spec).is_ok());
        assert_eq!(spec_from(false, true, false, true, "f5"), "alt-super-f5");
    }
}
