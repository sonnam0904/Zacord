#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")] // không bật console
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Zacord — Zalo + Discord. Frontend GPUI (UI clone Discord) trên backend zca-rs.
// Bản chuyển đổi từ frontend Qt6 (../zacord).
//
//   zacord-gpui [base_url] [lotus_url] [telegram_url]
//     base_url      zca-server (Zalo)              mặc định http://localhost:29467
//     lotus_url     locord-server (Lotus Chat)     mặc định http://127.0.0.1:3003 (hoặc $ZACORD_LOTUS_URL)
//     telegram_url  telecord-server (Telegram)     mặc định http://127.0.0.1:3004 (hoặc $ZACORD_TELEGRAM_URL)

mod bridge;
mod clip_history;
mod lunar;
mod window_state;
mod version;
mod platform;
mod server_launch;
mod badge;
mod caret;
mod desktop_notify;
mod clip_hotkey;
mod debug_log;
mod settings;
mod theme;
mod ui;

use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};

use ui::main_window::MainWindow;

fn main() {
    // Công cụ đi kèm gói cài (mpv, pdftoppm, 7z — bản macOS / Windows) lên đầu PATH.
    platform::use_bundled_tools();
    // Windows không có $HOME → dùng hồ sơ người dùng để các đường dẫn ~/.config, ~/.cache… hoạt động.
    #[cfg(windows)]
    if std::env::var_os("HOME").is_none() {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            // SAFETY: gọi đầu `main`, trước khi tạo bất kỳ luồng nào.
            unsafe { std::env::set_var("HOME", profile) };
        }
    }
    // Chế độ cầu nối "Mở bằng <app>" trên Wayland (xem ui::focus) — chạy xong thoát, không mở UI.
    if let Some(code) = ui::focus::run_launch_helper_from_args() {
        std::process::exit(code);
    }
    // `zacord-gpui --debug-dump [file.dump] [base_url]`: xuất debug dump rồi thoát, không mở UI (dùng
    // khi app không mở được giao diện trên máy cần debug).
    let args: Vec<String> = std::env::args().collect();
    if matches!(args.get(1).map(String::as_str), Some("--version" | "-V")) {
        println!("zacord-gpui {} (build {})", version::full(), version::BUILD_DATE);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--debug-dump") {
        let path = args.get(2).cloned().unwrap_or_else(ui::debug_dump::suggested_name);
        let base = args.get(3).cloned().unwrap_or_else(|| "http://localhost:29467".to_string());
        let client = bridge::ZcaClient::new(base);
        client.set_session_id(settings::get_str("sessionId"));
        let text = ui::debug_dump::build(&client, "(không mở UI)");
        match std::fs::write(&path, text) {
            Ok(()) => println!("Đã xuất {path}"),
            Err(e) => {
                eprintln!("Không ghi được {path}: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    debug_log::init();
    // Khoá của Zacord nằm trong kho khoá của hệ điều hành; không mở được / máy không có kho → báo người dùng.
    match zacord_keystore::get() {
        Err(e) => {
            log::error!("kho khoá: {e}");
            bridge::lota_mirror::notify_user(e);
        }
        Ok(store) => {
            log::info!("kho khoá: {:?}", store.backend());
            let forced = std::env::var_os("ZACORD_KEYSTORE").is_some();
            if *store.backend() == zacord_keystore::Backend::File && !forced && !settings::get_bool("keystoreFileWarned", false) {
                settings::set("keystoreFileWarned", true.into());
                bridge::lota_mirror::notify_user(
                    "Máy này không có kho khoá (GNOME Keyring / KWallet) nên khoá đăng nhập của Zacord đang nằm trong một tệp thường. Hãy cài và bật kho khoá để an toàn hơn."
                        .into(),
                );
            }
        }
    }
    // Không truyền base_url: bản macOS / Windows tự bật zca-server đi kèm (chọn cổng trống);
    // .deb (launcher bash truyền base_url); `cargo run` bản dev → bật server đã build trong repo (:29467).
    let base_url = match std::env::args().nth(1) {
        Some(url) => url,
        None => match server_launch::ensure_server() {
            Some(Ok(url)) => url,
            Some(Err(e)) => {
                log::error!("{e}");
                "http://localhost:29467".to_string()
            }
            None => "http://localhost:29467".to_string(),
        },
    };
    // Backend Lotus Chat (locord-server): tham số thứ 2 > $ZACORD_LOTUS_URL > server đi kèm > mặc định.
    let lotus_url = std::env::args()
        .nth(2)
        .or_else(|| std::env::var("ZACORD_LOTUS_URL").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| match server_launch::ensure_lotus_server() {
            Some(Ok(url)) => url,
            Some(Err(e)) => {
                log::warn!("{e}");
                format!("http://127.0.0.1:{}", server_launch::LOTUS_DEFAULT_PORT)
            }
            None => format!("http://127.0.0.1:{}", server_launch::LOTUS_DEFAULT_PORT),
        });
    // Backend Telegram (telecord-server): tham số thứ 3 > $ZACORD_TELEGRAM_URL > server đi kèm > mặc định.
    let telegram_url = std::env::args()
        .nth(3)
        .or_else(|| std::env::var("ZACORD_TELEGRAM_URL").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| match server_launch::ensure_telegram_server() {
            Some(Ok(url)) => url,
            Some(Err(e)) => {
                log::warn!("{e}");
                format!("http://127.0.0.1:{}", server_launch::TELEGRAM_DEFAULT_PORT)
            }
            None => format!("http://127.0.0.1:{}", server_launch::TELEGRAM_DEFAULT_PORT),
        });

    gpui_platform::application().with_assets(ui::icons::Assets).run(move |cx: &mut App| {
        ui::text_input::bind_keys(cx);
        cx.on_app_quit(|_| async { server_launch::shutdown() }).detach();
        ui::bind_global_keys(cx);
        bridge::ZcaClient::set_wallet_server(&base_url);
        clip_history::init(bridge::ZcaClient::new(base_url.clone()), cx);

        // Dev: `ZACORD_WINDOW=1700x950` đặt cỡ cửa sổ ban đầu (mặc định 1100×720).
        let forced = std::env::var("ZACORD_WINDOW")
            .ok()
            .and_then(|v| v.split_once('x').and_then(|(w, h)| Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?))));
        // Mở lại đúng vị trí / kích thước / trạng thái (phóng to, toàn màn hình) của lần trước.
        let saved = if forced.is_some() { None } else { window_state::load(cx) };
        let default = WindowBounds::Windowed(Bounds::centered(None, size(px(1100.), px(720.)), cx));
        // X11: mở ở dạng thường với khung đã lưu, rồi `restore_x11` dời về đúng chỗ + phóng to / toàn màn hình
        // (WM bỏ qua toạ độ lúc tạo cửa sổ). Wayland: gpui tự áp trạng thái (vị trí do compositor quyết định).
        let on_x11 = std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty());
        let window_bounds = match (forced, saved) {
            (Some((w, h)), _) => WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx)),
            (None, Some(s)) if on_x11 => WindowBounds::Windowed(s.get_bounds()),
            (None, Some(s)) => s,
            (None, None) => default,
        };
        let options = WindowOptions {
            window_bounds: Some(window_bounds),
            // Tự vẽ thanh tiêu đề (có ô tìm kiếm ở giữa, kiểu Discord) — xem MainWindow::render_frame.
            titlebar: Some(TitlebarOptions { title: Some("Zacord".into()), appears_transparent: true, ..Default::default() }),
            window_decorations: Some(gpui::WindowDecorations::Client),
            // Khớp zacord.desktop → icon đúng trên taskbar.
            app_id: Some("zacord".to_string()),
            window_min_size: Some(size(px(760.), px(480.))),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            if let Some(saved) = saved.filter(|_| on_x11) {
                window_state::restore_x11(saved, window.scale_factor());
            }
            cx.new(|cx| MainWindow::new(base_url.clone(), lotus_url.clone(), telegram_url.clone(), window, cx))
        })
            .expect("không mở được cửa sổ chính");

        // Đóng cửa sổ cuối cùng → thoát app.
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
