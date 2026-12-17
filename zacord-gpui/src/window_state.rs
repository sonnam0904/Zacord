// SPDX-License-Identifier: GPL-3.0-or-later
//
// Nhớ vị trí / kích thước / trạng thái (thường · phóng to · toàn màn hình) của cửa sổ chính giữa các lần mở.
// Lưu trong settings khoá `windowBounds`: {"mode": "windowed|maximized|fullscreen", "x","y","w","h"} — x,y,w,h
// là khung cửa sổ ở trạng thái thường (để bỏ phóng to thì về đúng chỗ cũ).

use gpui::{App, Bounds, Pixels, WindowBounds, point, px, size};
use serde_json::{Value, json};

use crate::settings;

const KEY: &str = "windowBounds";
/// Cửa sổ phải còn lộ ít nhất chừng này trên một màn hình mới coi là dùng được (màn hình đã rút → bỏ).
const MIN_VISIBLE: f32 = 120.;

pub fn to_json(bounds: WindowBounds) -> Value {
    let (mode, b) = match bounds {
        WindowBounds::Windowed(b) => ("windowed", b),
        WindowBounds::Maximized(b) => ("maximized", b),
        WindowBounds::Fullscreen(b) => ("fullscreen", b),
    };
    json!({
        "mode": mode,
        "x": f32::from(b.origin.x).round(),
        "y": f32::from(b.origin.y).round(),
        "w": f32::from(b.size.width).round(),
        "h": f32::from(b.size.height).round(),
    })
}

pub fn from_json(v: &Value) -> Option<WindowBounds> {
    let n = |k: &str| v.get(k).and_then(Value::as_f64).map(|x| x as f32);
    let (x, y, w, h) = (n("x")?, n("y")?, n("w")?, n("h")?);
    if w < 200. || h < 200. {
        return None;
    }
    let b: Bounds<Pixels> = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
    Some(match v.get("mode").and_then(Value::as_str)? {
        "maximized" => WindowBounds::Maximized(b),
        "fullscreen" => WindowBounds::Fullscreen(b),
        "windowed" => WindowBounds::Windowed(b),
        _ => return None,
    })
}

/// Lưu trạng thái. Khi đang phóng to / toàn màn hình, giữ lại khung "thường" đã lưu trước đó (để bỏ phóng
/// to thì về đúng chỗ cũ, và để lần sau phóng to trên đúng màn hình đó).
pub fn save(bounds: WindowBounds, fullscreen: bool) {
    let mut v = to_json(bounds);
    if fullscreen {
        v["mode"] = json!("fullscreen");
    }
    if v["mode"] != "windowed"
        && let Some(prev) = settings::get(KEY).filter(|p| from_json(p).is_some())
    {
        for k in ["x", "y", "w", "h"] {
            v[k] = prev[k].clone();
        }
    }
    settings::set(KEY, v);
}

/// X11: trình quản lý cửa sổ tự chọn vị trí cho cửa sổ mới (bỏ qua toạ độ lúc tạo) → sau khi cửa sổ hiện,
/// tự yêu cầu dời về khung đã lưu rồi mới phóng to / toàn màn hình (đúng màn hình cũ). Không chặn.
pub fn restore_x11(saved: WindowBounds, scale: f32) {
    std::thread::Builder::new()
        .name("window-restore".into())
        .spawn(move || {
            if x11_apply(saved, scale).is_none() {
                log::debug!("không khôi phục được vị trí cửa sổ qua X11");
            }
        })
        .ok();
}

fn x11_apply(saved: WindowBounds, scale: f32) -> Option<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask};

    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let atom = |name: &str| Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom);
    let (client_list, wm_pid) = (atom("_NET_CLIENT_LIST")?, atom("_NET_WM_PID")?);
    let pid = std::process::id();
    // Chờ WM nhận quản lý cửa sổ của mình (tối đa ~3s).
    let mut window = None;
    for _ in 0..100 {
        let list = conn.get_property(false, root, client_list, AtomEnum::WINDOW, 0, 4096).ok()?.reply().ok()?;
        window = list.value32().into_iter().flatten().find(|&w| {
            conn.get_property(false, w, wm_pid, AtomEnum::CARDINAL, 0, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().and_then(|mut v| v.next()))
                == Some(pid)
        });
        if window.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let window = window?;
    let send = |ty: u32, data: [u32; 5]| {
        let msg = ClientMessageEvent::new(32, window, ty, data);
        let _ = conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, msg);
    };
    let b = saved.get_bounds();
    let dev = |v: Pixels| (f32::from(v) * scale).round() as i32 as u32;
    // gravity NorthWest (1) | có x,y,w,h (bit 8–11) | nguồn = ứng dụng (bit 12).
    send(atom("_NET_MOVERESIZE_WINDOW")?, [1 | (0xF << 8) | (1 << 12), dev(b.origin.x), dev(b.origin.y), dev(b.size.width), dev(b.size.height)]);
    let state = atom("_NET_WM_STATE")?;
    // Để WM dời cửa sổ xong (sang đúng màn hình) rồi mới đổi trạng thái.
    conn.flush().ok()?;
    std::thread::sleep(std::time::Duration::from_millis(150));
    match saved {
        WindowBounds::Maximized(_) => {
            send(state, [1, atom("_NET_WM_STATE_MAXIMIZED_VERT")?, atom("_NET_WM_STATE_MAXIMIZED_HORZ")?, 1, 0]);
        }
        WindowBounds::Fullscreen(_) => send(state, [1, atom("_NET_WM_STATE_FULLSCREEN")?, 0, 1, 0]),
        WindowBounds::Windowed(_) => {}
    }
    conn.flush().ok()
}

/// Trạng thái đã lưu — chỉ khi khung cửa sổ còn nằm trên một màn hình đang cắm.
pub fn load(cx: &App) -> Option<WindowBounds> {
    let saved = from_json(&settings::get(KEY)?)?;
    let b = saved.get_bounds();
    let visible = cx.displays().iter().any(|d| {
        let i = d.bounds().intersect(&b);
        f32::from(i.size.width) >= MIN_VISIBLE && f32::from(i.size.height) >= MIN_VISIBLE
    });
    visible.then_some(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let b = Bounds::new(point(px(960.), px(0.)), size(px(960.), px(1050.)));
        for wb in [WindowBounds::Windowed(b), WindowBounds::Maximized(b), WindowBounds::Fullscreen(b)] {
            let back = from_json(&to_json(wb)).unwrap();
            assert_eq!(to_json(back), to_json(wb));
        }
        assert!(from_json(&json!({"mode": "windowed", "x": 0, "y": 0, "w": 10, "h": 10})).is_none());
        assert!(from_json(&json!({"mode": "weird", "x": 0, "y": 0, "w": 800, "h": 600})).is_none());
    }
}
