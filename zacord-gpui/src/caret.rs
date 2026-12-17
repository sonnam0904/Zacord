// SPDX-License-Identifier: GPL-3.0-or-later
//
// Vị trí CON TRỎ GÕ PHÍM (caret) trong ứng dụng khác — để mở popup clipboard ngay chỗ đang gõ.
//
// X11 không có API chung cho caret; nguồn duy nhất là bus trợ năng AT-SPI (org.a11y.Bus):
//   * Luồng nền nghe sự kiện `object:state-changed:focused` và `object:text-caret-moved` → nhớ đối tượng
//     (bus name + path) vừa nhận focus / vừa di chuyển caret.
//   * Khi nhấn phím tắt: hỏi đối tượng đó Text.CaretOffset + GetCharacterExtents (toạ độ màn hình).
//     Kiểm tra cùng PID với cửa sổ đang active (tránh dùng nhầm focus cũ của ứng dụng khác).
//
// Ứng dụng GTK / VTE (gnome-terminal…) / LibreOffice / Firefox luôn hỗ trợ. Chrome, Electron (VS Code…),
// Qt chỉ hỗ trợ khi trợ năng hệ thống được bật. Không lấy được → None (popup mở ở vị trí chuột).

use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MsgType;
use zbus::zvariant::OwnedValue;
use zbus::MatchRule;

/// Hỏi caret quá thời gian này → bỏ (ứng dụng treo không được làm chậm popup).
const QUERY_TIMEOUT: Duration = Duration::from_millis(250);

struct Focused {
    sender: String,
    path: String,
}

struct State {
    conn: Connection,
    last: Mutex<Option<Focused>>,
}

static STATE: OnceLock<State> = OnceLock::new();

/// Kết nối bus trợ năng + bắt đầu nghe sự kiện focus / caret (gọi một lần, không chặn).
pub fn start() {
    std::thread::Builder::new()
        .name("atspi-caret".into())
        .spawn(|| {
            if let Err(e) = run() {
                log::info!("AT-SPI không dùng được ({e}) — popup clipboard mở ở vị trí chuột");
            }
        })
        .ok();
}

fn run() -> zbus::Result<()> {
    let session = Connection::session()?;
    let addr: String = session
        .call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &())?
        .body()
        .deserialize()?;
    let conn = zbus::blocking::connection::Builder::address(addr.as_str())?.build()?;
    // Đăng ký sự kiện với registry (ứng dụng chỉ phát sự kiện có người nghe). Chữ ký RegisterEvent khác
    // nhau giữa các bản at-spi2-core: mới (s, as, s), cũ (s).
    for ev in ["object:state-changed:focused", "object:text-caret-moved"] {
        let reg = |body: &dyn Fn() -> zbus::Result<zbus::Message>| body().is_ok();
        let ok = reg(&|| {
            conn.call_method(
                Some("org.a11y.atspi.Registry"),
                "/org/a11y/atspi/registry",
                Some("org.a11y.atspi.Registry"),
                "RegisterEvent",
                &(ev, Vec::<String>::new(), ""),
            )
        }) || reg(&|| {
            conn.call_method(
                Some("org.a11y.atspi.Registry"),
                "/org/a11y/atspi/registry",
                Some("org.a11y.atspi.Registry"),
                "RegisterEvent",
                &(ev,),
            )
        });
        if !ok {
            log::debug!("AT-SPI RegisterEvent {ev} thất bại");
        }
    }
    let rule = MatchRule::builder().msg_type(MsgType::Signal).interface("org.a11y.atspi.Event.Object")?.build();
    let iter = MessageIterator::for_match_rule(rule, &conn, Some(256))?;
    let state = STATE.get_or_init(|| State { conn: conn.clone(), last: Mutex::new(None) });
    for msg in iter {
        let Ok(msg) = msg else { continue };
        let hdr = msg.header();
        let (Some(sender), Some(path), Some(member)) = (hdr.sender(), hdr.path(), hdr.member()) else { continue };
        // Thân sự kiện: (s kind, i detail1, i detail2, v data, …) — chỉ cần 3 trường đầu.
        let Ok((kind, detail1, _)) = msg.body().deserialize_unchecked::<(String, i32, i32)>() else { continue };
        let take = match member.as_str() {
            "StateChanged" => kind == "focused" && detail1 == 1,
            "TextCaretMoved" => true,
            _ => false,
        };
        if take {
            *state.last.lock().unwrap() = Some(Focused { sender: sender.to_string(), path: path.to_string() });
        }
    }
    Ok(())
}

/// Hình chữ nhật caret trên màn hình (x, y, w, h) — chỉ khi đối tượng đang focus thuộc tiến trình `pid`.
/// Chặn tối đa QUERY_TIMEOUT.
pub fn caret_rect(pid: Option<u32>) -> Option<(i32, i32, i32, i32)> {
    let state = STATE.get()?;
    let (sender, path) = {
        let last = state.last.lock().unwrap();
        let f = last.as_ref()?;
        (f.sender.clone(), f.path.clone())
    };
    let conn = state.conn.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(query(&conn, &sender, &path, pid));
    });
    rx.recv_timeout(QUERY_TIMEOUT).ok().flatten()
}

fn query(conn: &Connection, sender: &str, path: &str, pid: Option<u32>) -> Option<(i32, i32, i32, i32)> {
    if let Some(pid) = pid {
        let owner: u32 = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &(sender,),
            )
            .ok()?
            .body()
            .deserialize()
            .ok()?;
        if owner != pid {
            return None;
        }
    }
    let call = |iface: &str, method: &str, body: &(i32, u32)| -> Option<(i32, i32, i32, i32)> {
        conn.call_method(Some(sender), path, Some(iface), method, body).ok()?.body().deserialize().ok()
    };
    let offset: i32 = conn
        .call_method(
            Some(sender),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Text", "CaretOffset"),
        )
        .ok()
        .and_then(|m| m.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(-1);
    if offset >= 0 {
        // coord_type 0 = toạ độ màn hình.
        let r = call("org.a11y.atspi.Text", "GetCharacterExtents", &(offset, 0));
        if let Some(r @ (_, _, _, h)) = r
            && h > 0
        {
            return Some(r);
        }
        // Caret ở cuối dòng / cuối văn bản: không có ký tự tại đó → lấy ký tự trước rồi dời sang phải.
        if offset > 0
            && let Some((x, y, w, h)) = call("org.a11y.atspi.Text", "GetCharacterExtents", &(offset - 1, 0))
            && h > 0
        {
            return Some((x + w, y, 1, h));
        }
    }
    // Không có caret (ô rỗng…) → mép trái-dưới của chính ô nhập.
    let (x, y, w, h) = conn
        .call_method(Some(sender), path, Some("org.a11y.atspi.Component"), "GetExtents", &(0u32,))
        .ok()?
        .body()
        .deserialize::<(i32, i32, i32, i32)>()
        .ok()?;
    // Ô quá lớn (cả vùng soạn thảo) → không biết dòng nào, để chuột quyết định.
    (w > 0 && h > 0 && h <= 80).then_some((x, y, 1, h))
}
